//! Typed AppKit/Core Animation overlay renderer.
//!
//! The main thread owns a panel and reusable CALayer tree per display.
//! There are no raw Objective-C object pointers or manual retain/release calls
//! in this module; `Retained<T>` and Core Foundation retained wrappers encode
//! every native lifetime.

use std::collections::HashMap;
use std::sync::Arc;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBaselineOffsetAttributeName, NSColor, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSKernAttributeName, NSLigatureAttributeName, NSPanel,
    NSScreen, NSScreenSaverWindowLevel, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::{CGColor, CGMutablePath};
use objc2_core_text::{CTFont, CTFontSymbolicTraits, CTFontUIFontType, CTLine};
use objc2_foundation::{
    NSAttributedString, NSMutableAttributedString, NSNumber, NSPoint, NSRange, NSRect, NSSize,
    NSString, ns_string,
};
use objc2_quartz_core::{CALayer, CAShapeLayer, CATextLayer, CATransaction};
use smallvec::SmallVec;

use crate::api::geometry::{Point, Rect, Screen};
use crate::api::overlay::{
    Color, CursorMarker, Indicator, LabelStyle, LabelTextAnalysis, OverlayLabel, OverlayScene,
    OverlayShape,
};

use crate::platform::common::display_target::DisplayTargetCache;
use crate::platform::common::overlay_geometry::{indicator_layout, pixel_aligned_rect};
use crate::platform::common::overlay_reconcile::{matched_previous_indices, reorder_matched_slots};

const MAX_CACHED_COLORS: usize = 64;

// Panels use exact display intersections, including negative desktop coordinates.
// AppKit must not constrain them to the work area (menu bar / Dock).
define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "KeySteerOverlayPanel"]
    struct OverlayPanel;
    impl OverlayPanel {
        #[unsafe(method(constrainFrameRect:toScreen:))]
        fn constrain_frame(&self, frame: NSRect, _screen: Option<&NSScreen>) -> NSRect {
            frame
        }
    }
);

/// A separate panel on every intersecting display also works when displays have
/// separate Spaces. A single virtual-desktop panel cannot provide that guarantee.
#[derive(Default)]
pub struct Overlay {
    surfaces: Vec<Surface>,
    source_point: Option<Point>,
    display_target: DisplayTargetCache,
}

impl Overlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn present(&mut self, scene: Arc<OverlayScene>, screens: &[Screen]) -> Result<(), String> {
        self.present_inner(scene, screens, false)
    }

    /// Native display changes can leave the logical scene and panel area equal.
    /// Reapply placement/scale without waiting for a mode to produce new content.
    pub fn refresh_screens(&mut self, screens: &[Screen]) -> Result<(), String> {
        let Some(surface) = self.surfaces.first() else {
            return Ok(());
        };
        let Some(scene) = surface.scene.as_ref() else {
            return Ok(());
        };
        let mut scene = scene.as_ref().clone();
        if let (Some(marker), Some(center)) = (&mut scene.cursor_marker, surface.positions.0) {
            marker.center = center;
        }
        if let (Some(indicator), Some(position)) = (&mut scene.indicator, surface.positions.1) {
            indicator.position = position;
        }
        self.present_inner(Arc::new(scene), screens, true)
    }

    fn present_inner(
        &mut self,
        scene: Arc<OverlayScene>,
        screens: &[Screen],
        display_changed: bool,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let areas = display_areas(scene.clip, screens);
            if areas.is_empty() {
                self.dismiss()?;
                return Ok(());
            }
            // Retain unchanged panels and their text/shape caches across submissions.
            for surface in &mut self.surfaces {
                if !surface.area.is_some_and(|area| areas.contains(&area)) {
                    surface.dismiss()?;
                }
            }
            self.surfaces.retain(|surface| surface.visible);
            for area in areas {
                if let Some(surface) = self.surfaces.iter_mut().find(|s| s.area == Some(area)) {
                    surface.present_inner(scene.clone(), area, display_changed)?;
                } else {
                    let mut surface = Surface::new();
                    surface.present_inner(scene.clone(), area, display_changed)?;
                    self.surfaces.push(surface);
                }
            }
            self.source_point = scene
                .cursor_marker
                .as_ref()
                .map(|m| m.center)
                .or_else(|| scene.indicator.as_ref().map(|i| i.position));
            self.display_target.replace(
                self.surfaces
                    .iter()
                    .map(|surface| surface.area.unwrap_or_default()),
            );
            Ok(())
        })
    }

    pub fn update_positions(
        &mut self,
        cursor: Option<Point>,
        indicator: Option<Point>,
    ) -> Result<bool, String> {
        if self.surfaces.is_empty() {
            return Ok(false);
        }
        for surface in &mut self.surfaces {
            if !surface.update_positions(cursor, indicator)? {
                return Ok(false);
            }
        }
        self.source_point = cursor.or(indicator).or(self.source_point);
        Ok(true)
    }

    pub fn dismiss(&mut self) -> Result<(), String> {
        for surface in &mut self.surfaces {
            surface.dismiss()?;
        }
        self.surfaces.clear();
        self.source_point = None;
        self.display_target.replace([]);
        Ok(())
    }

    pub fn display_link_source(&self) -> Result<&NSView, String> {
        self.display_target
            .select(self.source_point)
            .and_then(|index| self.surfaces.get(index))
            .ok_or("macOS overlay has no display surface")?
            .display_link_source()
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.surfaces.iter().any(|surface| surface.visible)
    }
}

fn display_areas(clip: Option<Rect>, screens: &[Screen]) -> SmallVec<Rect, 4> {
    screens
        .iter()
        .filter_map(|screen| {
            let area = match clip.filter(|clip| !clip.is_empty()) {
                Some(clip) => screen.bounds.intersect(&clip)?,
                None => screen.bounds,
            };
            (!area.is_empty()).then_some(area)
        })
        .collect()
}

/// Native objects are created lazily, keeping logic tests independent of AppKit.
struct Surface {
    scene: Option<Arc<OverlayScene>>,
    // Position-only updates do not mutate/copy the shared complete scene.
    positions: (Option<Point>, Option<Point>),
    area: Option<Rect>,
    visible: bool,
    content: Option<WindowContent>,
    static_updates: u64,
}

struct WindowContent {
    foreground_labels: Vec<LabelLayers>,
    foreground_shapes: Vec<Retained<CAShapeLayer>>,
    window: Retained<OverlayPanel>,
    root_view: Retained<NSView>,
    root_layer: Retained<CALayer>,
    shapes: Vec<Retained<CAShapeLayer>>,
    labels: Vec<LabelLayers>,
    cursor: Retained<CALayer>,
    indicator_root: Retained<CALayer>,
    indicator_labels: Vec<LabelLayers>,
    indicator_size: (f64, f64),
    colors: HashMap<u32, CachedColor>,
    fonts: Vec<FontEntry>,
    scale: f64,
}

struct LabelLayers {
    base: Retained<CATextLayer>,
    matched_clip: Retained<CALayer>,
    matched: Retained<CATextLayer>,
    metrics: LabelTextMetrics,
    configured: bool,
    edit_layers: Option<(Retained<CALayer>, Retained<CALayer>)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PrefixOffset {
    utf16_len: u32,
    x: f32,
}

#[derive(Debug, Default)]
struct LabelTextMetrics {
    width: f32,
    query_end: f32,
    prefix_offsets: SmallVec<PrefixOffset, 4>,
}

impl LabelTextMetrics {
    fn insertion_x(&self, text: &str, byte: usize) -> f64 {
        if byte == 0 {
            return 0.0;
        }
        if byte >= text.len() {
            return f64::from(self.width);
        }
        let units = text.get(..byte).unwrap_or(text).encode_utf16().count();
        self.prefix_offsets
            .iter()
            .find(|offset| offset.utf16_len as usize == units)
            .map_or(f64::from(self.width), |offset| f64::from(offset.x))
    }
}

#[derive(Clone)]
struct CachedColor {
    cocoa: Retained<NSColor>,
    core_graphics: Retained<CGColor>,
}

struct FontEntry {
    family: String,
    size_bits: u64,
    bold: bool,
    font: CFRetained<CTFont>,
}

struct LabelSpec<'a> {
    text: &'a str,
    rect: Rect,
    style: &'a LabelStyle,
    analysis: LabelTextAnalysis,
    fixed_bounds: bool,
    edit: Option<crate::api::text_edit::Selection>,
    scroll_to_cursor: bool,
    trailing_text_len: u8,
    z_index: i32,
}

#[derive(Clone, Copy)]
enum LabelSlot {
    Static(usize),
    Foreground(usize),
    Indicator(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WindowChanges {
    created: bool,
    geometry: bool,
    scale: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SceneChanges {
    static_content: bool,
    cursor_content: bool,
    cursor_position: bool,
    indicator_content: bool,
    indicator_position: bool,
}

impl Surface {
    pub fn new() -> Self {
        Self {
            scene: None,
            positions: (None, None),
            area: None,
            visible: false,
            content: None,
            static_updates: 0,
        }
    }

    /// Move existing dynamic layers without rebuilding text, paths or colors.
    pub fn update_positions(
        &mut self,
        cursor: Option<Point>,
        indicator: Option<Point>,
    ) -> Result<bool, String> {
        autoreleasepool(|_| self.update_positions_inner(cursor, indicator))
    }

    fn update_positions_inner(
        &mut self,
        cursor: Option<Point>,
        indicator: Option<Point>,
    ) -> Result<bool, String> {
        if !self.visible {
            return Ok(false);
        }
        let area = self.area.ok_or("macOS overlay area is unavailable")?;
        let scene = self
            .scene
            .as_deref()
            .ok_or("macOS overlay scene is unavailable")?;
        if cursor.is_some() && scene.cursor_marker.is_none() {
            return Err("macOS cursor layer has no complete scene".into());
        }
        if indicator.is_some() && scene.indicator.is_none() {
            return Err("macOS indicator layer has no complete scene".into());
        }
        if !cfg!(test) {
            let content = self
                .content
                .as_mut()
                .ok_or("macOS overlay layer tree is unavailable")?;
            let _transaction = DisabledActions::begin();
            if let Some(center) = cursor {
                let marker = scene
                    .cursor_marker
                    .as_ref()
                    .ok_or("macOS cursor layer has no complete scene")?;
                content.cursor.setFrame(to_window_rect(
                    Rect::new(
                        center.x - marker.radius,
                        center.y - marker.radius,
                        marker.radius * 2.0,
                        marker.radius * 2.0,
                    ),
                    area,
                ));
            }
            if let Some(position) = indicator {
                content.position_indicator(position, area);
            }
        }
        self.positions.0 = cursor.or(self.positions.0);
        self.positions.1 = indicator.or(self.positions.1);
        Ok(true)
    }

    fn present_inner(
        &mut self,
        scene: Arc<OverlayScene>,
        area: Rect,
        display_changed: bool,
    ) -> Result<(), String> {
        let area_changed = self.area != Some(area) || display_changed;
        let window_changes = if cfg!(test) {
            WindowChanges::default()
        } else {
            self.ensure_window(area, area_changed)?
        };
        let positions = (
            scene.cursor_marker.as_ref().map(|marker| marker.center),
            scene.indicator.as_ref().map(|indicator| indicator.position),
        );
        if self.visible
            && !area_changed
            && window_changes == WindowChanges::default()
            && self.positions == positions
            && self.scene.as_ref() == Some(&scene)
        {
            return Ok(());
        }
        let mut changes = scene_changes(self.scene.as_deref(), scene.as_ref());
        changes.static_content |= area_changed;
        changes.cursor_position = area_changed || self.positions.0 != positions.0;
        changes.indicator_position = area_changed || self.positions.1 != positions.1;
        let was_visible = self.visible;

        if !cfg!(test) {
            changes.static_content |= window_changes.created || window_changes.scale;
            changes.cursor_content |= window_changes.created || window_changes.scale;
            changes.cursor_position |= window_changes.created || window_changes.geometry;
            changes.indicator_content |= window_changes.created || window_changes.scale;
            changes.indicator_position |= window_changes.created || window_changes.geometry;
            let content = self
                .content
                .as_mut()
                .ok_or("macOS overlay window was not retained after creation")?;
            let _transaction = DisabledActions::begin();
            if changes.static_content {
                content.update_static(
                    self.scene.as_deref(),
                    scene.as_ref(),
                    area,
                    area_changed || window_changes.created || window_changes.scale,
                );
            }
            content.update_dynamic(scene.as_ref(), area, changes);
            if !was_visible {
                content.window.orderFrontRegardless();
            }
        }
        if changes.static_content {
            self.static_updates = self.static_updates.wrapping_add(1);
        }
        self.area = Some(area);
        self.positions = positions;
        self.scene = Some(scene);
        self.visible = true;
        Ok(())
    }

    pub fn dismiss(&mut self) -> Result<(), String> {
        autoreleasepool(|_| self.dismiss_inner())
    }

    fn dismiss_inner(&mut self) -> Result<(), String> {
        if let Some(mut content) = self.content.take() {
            {
                let _transaction = DisabledActions::begin();
                content.teardown();
            }
            // Keep the typed owners alive until the detach transaction has
            // committed; dropping `content` after this point releases them.
        }
        self.scene = None;
        self.positions = (None, None);
        self.area = None;
        self.visible = false;
        Ok(())
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// The root view is a stable, typed display-link source for the lifetime
    /// of the visible overlay.
    pub fn display_link_source(&self) -> Result<&NSView, String> {
        self.content
            .as_ref()
            .map(|content| content.root_view.as_ref())
            .ok_or_else(|| "macOS overlay layer tree is not initialized".to_string())
    }

    fn ensure_window(&mut self, area: Rect, area_changed: bool) -> Result<WindowChanges, String> {
        if let Some(content) = self.content.as_mut() {
            // Reassert the WindowServer-level click-through invariant whenever
            // a retained panel is reused. This does not depend on AppKit
            // dispatching a hit-test message while the main thread is busy.
            content.window.setIgnoresMouseEvents(true);
            if area_changed {
                let frame = cocoa_frame(area)?;
                let view_frame = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
                content.window.setFrame_display(frame, false);
                content.root_view.setFrame(view_frame);
                content.root_layer.setFrame(view_frame);
            }
            let scale = content.window.backingScaleFactor().max(1.0);
            let scale_changed = content.scale.to_bits() != scale.to_bits();
            content.scale = scale;
            return Ok(WindowChanges {
                created: false,
                geometry: area_changed,
                scale: scale_changed,
            });
        }

        let frame = cocoa_frame(area)?;
        let view_frame = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| "macOS overlay must be created on the main thread".to_string())?;
        let allocated = OverlayPanel::alloc(mtm).set_ivars(());
        // SAFETY: initializes our retained NSPanel subclass on the AppKit main
        // thread with the exact superclass initializer signature and owned frame.
        let window: Retained<OverlayPanel> = unsafe {
            msg_send![super(allocated), initWithContentRect: frame,
                styleMask: NSWindowStyleMask::NonactivatingPanel,
                backing: NSBackingStoreType::Buffered, defer: false]
        };
        // Initial placement may be adjusted by AppKit. Reapply the virtual
        // desktop frame after initialization before installing local layers.
        window.setFrame_display(frame, false);
        if window.isReleasedWhenClosed() {
            return Err(
                "macOS overlay NSPanel unexpectedly releases itself when closed; refusing ambiguous ownership"
                    .into(),
            );
        }
        let root_view = NSView::initWithFrame(NSView::alloc(mtm), view_frame);
        let root_layer = CALayer::new();
        root_layer.setFrame(view_frame);
        root_layer.setMasksToBounds(true);
        root_view.setWantsLayer(true);
        root_view.setLayer(Some(&root_layer));

        let clear = NSColor::clearColor();
        window.setOpaque(false);
        window.setBackgroundColor(Some(&clear));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setHidesOnDeactivate(false);
        window.setLevel(NSScreenSaverWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        window.setContentView(Some(&root_view));

        let cursor = CALayer::new();
        cursor.setHidden(true);
        root_layer.addSublayer(&cursor);
        let indicator_root = CALayer::new();
        indicator_root.setHidden(true);
        indicator_root.setZPosition(20_001.0);
        root_layer.addSublayer(&indicator_root);
        let scale = window.backingScaleFactor().max(1.0);
        self.content = Some(WindowContent {
            foreground_labels: Vec::new(),
            foreground_shapes: Vec::new(),
            window,
            root_view,
            root_layer,
            shapes: Vec::new(),
            labels: Vec::new(),
            cursor,
            indicator_root,
            indicator_labels: Vec::with_capacity(2),
            indicator_size: (0.0, 0.0),
            colors: HashMap::with_capacity(16),
            fonts: Vec::with_capacity(8),
            scale,
        });
        Ok(WindowChanges {
            created: true,
            geometry: true,
            scale: true,
        })
    }
}

impl Default for Surface {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowContent {
    fn update_static(
        &mut self,
        previous: Option<&OverlayScene>,
        scene: &OverlayScene,
        area: Rect,
        force: bool,
    ) {
        if let Some(retained) = &scene.retained {
            let same = !force
                && previous
                    .and_then(|previous| previous.retained.as_ref())
                    .is_some_and(|old| Arc::ptr_eq(&old.scene, &retained.scene));
            let promoted = !force
                && previous.is_some_and(|old| {
                    old.retained.is_none() && scene.retains_static_content_from(old)
                });
            // The preceding plain frame already owns these native slots.
            // Keep `same` false for promotion: its shapes/labels are background,
            // not a previous foreground that could validate unconfigured slots.
            if !same && !promoted {
                let old_base = previous.map(|old| {
                    old.retained
                        .as_ref()
                        .map_or(old, |retained| retained.scene.as_ref())
                });
                self.update_flat_static(old_base, &retained.scene, area, force);
            } else if let Some(index) = previous
                .and_then(|old| old.retained.as_ref())
                .and_then(|old| old.omitted_label)
                && let Some(label) = self.labels.get(index).filter(|label| label.configured)
            {
                label.base.setHidden(false);
            }
            if !same || previous.is_none_or(|old| old.backdrop != scene.backdrop) {
                let backdrop = scene.backdrop.map(|color| self.color(color));
                self.root_layer.setBackgroundColor(
                    backdrop.as_ref().map(|color| color.core_graphics.as_ref()),
                );
            }
            if let Some(index) = retained.omitted_label
                && let Some(label) = self.labels.get(index)
            {
                label.base.setHidden(true);
            }
            while self.foreground_shapes.len() < scene.shapes.len() {
                let layer = CAShapeLayer::layer();
                self.root_layer.addSublayer(&layer);
                self.foreground_shapes.push(layer);
            }
            for (index, shape) in scene.shapes.iter().enumerate() {
                if !same || previous.and_then(|old| old.shapes.get(index)) != Some(shape) {
                    self.configure_shape_layer(self.foreground_shapes[index].clone(), shape, area);
                }
            }
            for shape in self.foreground_shapes.iter().skip(scene.shapes.len()) {
                shape.setHidden(true);
            }
            while self.foreground_labels.len() < scene.labels.len() {
                self.foreground_labels
                    .push(LabelLayers::new(&self.root_layer, self.scale));
            }
            for (index, label) in scene.labels.iter().enumerate() {
                let old = same
                    .then(|| previous.and_then(|old| old.labels.get(index)))
                    .flatten();
                if old == Some(label) {
                    continue;
                }
                let rebuild = old.is_none_or(|old| !label_text_content_eq(old, label));
                let spec = LabelSpec {
                    text: &label.text,
                    rect: effective_label_rect(label),
                    style: &label.style,
                    analysis: label.text_analysis(),
                    fixed_bounds: label.fixed_bounds,
                    edit: label.edit.map(Into::into),
                    scroll_to_cursor: label.scroll_to_cursor,
                    trailing_text_len: label.trailing_text_len,
                    z_index: label.z_index,
                };
                self.configure_label(LabelSlot::Foreground(index), spec, area, rebuild);
            }
            for label in self.foreground_labels.iter().skip(scene.labels.len()) {
                label.base.setHidden(true);
            }
        } else {
            // Leaving search releases its compact foreground pool. Existing
            // ordinary label slots are reconciled with the retained base.
            for label in self.foreground_labels.drain(..) {
                label.detach();
            }
            for shape in self.foreground_shapes.drain(..) {
                shape.removeFromSuperlayer();
            }
            let old = previous.map(|old| {
                old.retained
                    .as_ref()
                    .map_or(old, |retained| retained.scene.as_ref())
            });
            self.update_flat_static(old, scene, area, force);
        }
    }

    fn update_flat_static(
        &mut self,
        previous: Option<&OverlayScene>,
        scene: &OverlayScene,
        area: Rect,
        force: bool,
    ) {
        let backdrop = scene.backdrop.map(|color| self.color(color));
        self.root_layer
            .setBackgroundColor(backdrop.as_ref().map(|color| color.core_graphics.as_ref()));
        self.trim_shapes(scene.shapes.len());
        self.ensure_shapes(scene.shapes.len());
        for (index, shape) in scene.shapes.iter().enumerate() {
            // These slots keep their index across label-only changes. Reuse
            // native paths and properties unless geometry/scale forced a refresh.
            if force || previous.and_then(|old| old.shapes.get(index)) != Some(shape) {
                self.configure_shape_layer(self.shapes[index].clone(), shape, area);
            }
        }

        let previous_labels = previous.map_or(&[][..], |scene| scene.labels.as_slice());
        let previous_indices = self.reconcile_labels(previous_labels, scene.labels.as_slice());
        for (index, label) in scene.labels.iter().enumerate() {
            let previous = previous_indices[index]
                .and_then(|previous_index| previous_labels.get(previous_index));
            if self.labels[index].reuse_unchanged(previous, label, force) {
                continue;
            }
            let rebuild_text =
                previous.is_none_or(|previous| !label_text_content_eq(previous, label));
            let spec = LabelSpec {
                text: &label.text,
                rect: effective_label_rect(label),
                style: &label.style,
                analysis: label.text_analysis(),
                fixed_bounds: label.fixed_bounds,
                edit: label.edit.map(Into::into),
                scroll_to_cursor: label.scroll_to_cursor,
                trailing_text_len: label.trailing_text_len,
                z_index: label.z_index,
            };
            self.configure_label(LabelSlot::Static(index), spec, area, rebuild_text);
        }
    }

    fn update_dynamic(&mut self, scene: &OverlayScene, area: Rect, changes: SceneChanges) {
        if changes.cursor_content || changes.cursor_position {
            self.configure_cursor(scene.cursor_marker.as_ref(), area, changes.cursor_content);
        }

        if changes.indicator_content || changes.indicator_position {
            self.configure_indicator(scene.indicator.as_ref(), area, changes.indicator_content);
        }
    }

    fn ensure_shapes(&mut self, count: usize) {
        while self.shapes.len() < count {
            let layer = CAShapeLayer::layer();
            layer.setContentsScale(self.scale);
            layer.setHidden(true);
            self.root_layer.addSublayer(&layer);
            self.shapes.push(layer);
        }
    }

    fn trim_shapes(&mut self, count: usize) {
        trim_pool(&mut self.shapes, count, |shape| {
            shape.removeFromSuperlayer()
        });
    }

    fn ensure_labels(&mut self, count: usize) {
        while self.labels.len() < count {
            self.labels
                .push(LabelLayers::new(&self.root_layer, self.scale));
        }
    }

    fn trim_labels(&mut self, count: usize) {
        trim_pool(&mut self.labels, count, LabelLayers::detach);
    }

    fn ensure_indicator_labels(&mut self, count: usize) {
        while self.indicator_labels.len() < count {
            let label = LabelLayers::new(&self.indicator_root, self.scale);
            self.indicator_labels.push(label);
        }
    }

    /// Keep a native text layer attached to the same logical label when the
    /// portable scene is reordered by z-index (for example while Shift holds
    /// an overlapping UI Hint above its siblings). Prefix filtering can also
    /// remove arbitrary labels, so surviving slots are compacted in place.
    fn reconcile_labels(
        &mut self,
        previous: &[OverlayLabel],
        current: &[OverlayLabel],
    ) -> SmallVec<Option<usize>, 128> {
        let old_count = self.labels.len();
        let previous_indices = matched_previous_indices(previous, current, old_count);
        self.ensure_labels(current.len());
        reorder_matched_slots(&mut self.labels, &previous_indices);
        self.trim_labels(current.len());
        previous_indices
    }

    fn trim_indicator_labels(&mut self, count: usize) {
        trim_pool(&mut self.indicator_labels, count, LabelLayers::detach);
    }

    fn teardown(&mut self) {
        for label in self.foreground_labels.drain(..) {
            label.detach();
        }
        for shape in self.foreground_shapes.drain(..) {
            shape.removeFromSuperlayer();
        }
        self.window.orderOut(None);
        self.trim_shapes(0);
        self.trim_labels(0);
        self.trim_indicator_labels(0);
        self.cursor.removeFromSuperlayer();
        self.indicator_root.removeFromSuperlayer();
        self.root_layer.setBackgroundColor(None);
        self.root_view.setLayer(None);
        self.window.setContentView(None);
        self.colors.clear();
        self.fonts.clear();
        // NSPanel defaults to releasedWhenClosed=false, which is also
        // explicitly validated at construction. Retained<NSPanel> remains the
        // sole release owner after AppKit closes its WindowServer resources.
        self.window.close();
    }

    fn configure_shape_layer(
        &mut self,
        layer: Retained<CAShapeLayer>,
        shape: &OverlayShape,
        area: Rect,
    ) {
        layer.setContentsScale(self.scale);
        layer.setHidden(false);
        match shape {
            OverlayShape::Rect {
                rect,
                fill,
                stroke,
                stroke_width,
                corner_radius,
                z_index,
            } => {
                let fill = (!fill.is_transparent()).then(|| self.color(*fill));
                let stroke =
                    (!stroke.is_transparent() && *stroke_width > 0.0).then(|| self.color(*stroke));
                layer.setPath(None);
                layer.setFrame(to_window_rect(*rect, area));
                layer.setBackgroundColor(fill.as_ref().map(|color| color.core_graphics.as_ref()));
                layer.setBorderColor(stroke.as_ref().map(|color| color.core_graphics.as_ref()));
                layer.setBorderWidth(if stroke.is_some() {
                    stroke_width.max(0.0)
                } else {
                    0.0
                });
                layer.setCornerRadius(corner_radius.max(0.0));
                layer.setFillColor(None);
                layer.setStrokeColor(None);
                layer.setZPosition(f64::from(*z_index) * 2.0);
            }
            OverlayShape::Line {
                from,
                to,
                color,
                width,
                z_index,
                ..
            } => {
                if color.is_transparent() || *width <= 0.0 {
                    layer.setHidden(true);
                    return;
                }
                let stroke = self.color(*color);
                let from = to_window_point(*from, area);
                let to = to_window_point(*to, area);
                let path = CGMutablePath::new();
                // SAFETY: a null transform means identity; `path` is a live
                // mutable Core Graphics path for both calls.
                unsafe {
                    CGMutablePath::move_to_point(Some(&path), std::ptr::null(), from.x, from.y);
                    CGMutablePath::add_line_to_point(Some(&path), std::ptr::null(), to.x, to.y);
                }
                layer.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    self.root_layer.frame().size,
                ));
                layer.setBackgroundColor(None);
                layer.setBorderColor(None);
                layer.setBorderWidth(0.0);
                layer.setCornerRadius(0.0);
                layer.setFillColor(None);
                layer.setStrokeColor(Some(&stroke.core_graphics));
                layer.setLineWidth(width.max(0.0));
                layer.setPath(Some(&path));
                layer.setZPosition(f64::from(*z_index) * 2.0);
            }
        }
    }

    fn configure_label(
        &mut self,
        slot: LabelSlot,
        spec: LabelSpec<'_>,
        area: Rect,
        rebuild_text: bool,
    ) {
        if let LabelSlot::Static(index) = slot
            && spec
                .rect
                .inset(
                    -spec.style.border_width.max(0.0) - 2.0,
                    -spec.style.border_width.max(0.0) - 2.0,
                )
                .intersect(&area)
                .is_none()
        {
            let layer = &mut self.labels[index];
            layer.base.setHidden(true);
            // Keep native sibling order, but rebuild text if this slot returns.
            layer.configured = false;
            return;
        }
        let frame = pixel_aligned_text_frame(to_window_rect(spec.rect, area), self.scale);
        let layer = match slot {
            LabelSlot::Static(index) => &self.labels[index],
            LabelSlot::Foreground(index) => &self.foreground_labels[index],
            LabelSlot::Indicator(index) => &self.indicator_labels[index],
        };
        // Entering read-only Point mode can keep an editor's existing offsets.
        // Rebuild on return only if the current text was laid out without them.
        let rebuild_text = rebuild_text
            || !layer.configured
            || (spec.fixed_bounds && layer.base.bounds().size.height != frame.size.height)
            || (spec.edit.is_some()
                && !spec.text.is_empty()
                && layer.metrics.prefix_offsets.is_empty());
        let background =
            (!spec.style.background.is_transparent()).then(|| self.color(spec.style.background));
        let border = (!spec.style.border_color.is_transparent() && spec.style.border_width > 0.0)
            .then(|| self.color(spec.style.border_color));
        let attributed = rebuild_text.then(|| {
            let foreground = self.color(spec.style.text_color);
            let matched_foreground = self.color(spec.style.matched_text_color);
            let font = self.font(spec.style);
            attributed_label_text_pair(
                spec.text,
                spec.style,
                spec.analysis,
                &font,
                &foreground.cocoa,
                &matched_foreground.cocoa,
                (
                    spec.fixed_bounds.then_some(if spec.style.wrap {
                        spec.style.font_size * 1.4
                    } else {
                        frame.size.height
                    }),
                    spec.trailing_text_len,
                    spec.edit.is_some() || !spec.scroll_to_cursor,
                ),
            )
        });
        let edit_colors = spec.edit.map(|_| {
            (
                self.color(spec.style.text_color),
                self.color(spec.style.matched_text_color.with_opacity(0.25)),
            )
        });
        let layer = match slot {
            LabelSlot::Static(index) => &mut self.labels[index],
            LabelSlot::Foreground(index) => &mut self.foreground_labels[index],
            LabelSlot::Indicator(index) => &mut self.indicator_labels[index],
        };
        let alignment = match spec.style.text_alignment {
            crate::api::overlay::TextAlignment::Left => ns_string!("left"),
            crate::api::overlay::TextAlignment::Center => ns_string!("center"),
            crate::api::overlay::TextAlignment::Right => ns_string!("right"),
        };
        layer.base.setAlignmentMode(if spec.trailing_text_len > 0 {
            ns_string!("right")
        } else {
            alignment
        });
        layer.matched.setAlignmentMode(alignment);
        layer.base.setWrapped(spec.style.wrap);
        layer.base.setTruncationMode(if spec.style.wrap {
            ns_string!("end")
        } else {
            ns_string!("none")
        });
        layer.base.setHidden(false);
        layer.base.setFrame(frame);
        layer.base.setBackgroundColor(
            background
                .as_ref()
                .map(|color| color.core_graphics.as_ref()),
        );
        layer
            .base
            .setBorderColor(border.as_ref().map(|color| color.core_graphics.as_ref()));
        layer.base.setBorderWidth(if border.is_some() {
            spec.style.border_width.max(0.0)
        } else {
            0.0
        });
        layer
            .base
            .setCornerRadius(spec.style.border_radius.max(0.0));
        layer.set_scale(self.scale);
        layer.base.setZPosition(f64::from(spec.z_index) * 2.0 + 1.0);
        if let Some((base, matched, metrics)) = attributed {
            // SAFETY: NSMutableAttributedString is a documented CATextLayer
            // string type. Both setters copy before the autorelease pool
            // releases the temporary builders.
            unsafe {
                // Clear recycled backing images without synchronously invoking
                // AppKit drawing on the keyboard/engine thread. None is a valid
                // CALayer contents value; the transaction redraws the new text.
                layer.base.setContents(None);
                layer.matched.setContents(None);
                if spec.scroll_to_cursor {
                    // Reuse the existing clipped text child as the viewport.
                    layer.base.setString(if spec.trailing_text_len > 0 {
                        Some(&matched)
                    } else {
                        None
                    });
                    layer.matched.setString(Some(&base));
                } else {
                    layer.base.setString(Some(&base));
                    layer.matched.setString(Some(&matched));
                }
            }
            layer.metrics = metrics;
            layer.base.setNeedsDisplay();
            layer.matched.setNeedsDisplay();
        }
        let left = spec
            .style
            .text_alignment
            .offset(frame.size.width, f64::from(layer.metrics.width));
        let (query, _) =
            crate::api::overlay::split_trailing_text(spec.text, spec.trailing_text_len);
        let query_end = f64::from(layer.metrics.query_end);
        let trailing_width = f64::from(layer.metrics.width) - query_end;
        let query_width = crate::api::text_edit::query_width(
            frame.size.width,
            spec.style.font_size,
            trailing_width,
        );
        let offsets = (spec.edit.is_some() || spec.scroll_to_cursor).then(|| {
            let cursor = spec.edit.map_or(query.len(), |edit| edit.cursor);
            let cursor_x = left
                + if cursor == query.len() {
                    query_end
                } else {
                    layer.metrics.insertion_x(spec.text, cursor)
                };
            let anchor_x = spec.edit.map_or(cursor_x, |edit| {
                if edit.anchor == cursor {
                    cursor_x
                } else {
                    left + layer.metrics.insertion_x(spec.text, edit.anchor)
                }
            });
            (cursor_x, anchor_x)
        });
        let scroll = if spec.scroll_to_cursor {
            let offset = crate::api::text_edit::scroll_offset(
                query_width,
                spec.style.font_size,
                offsets.map_or(0.0, |(cursor, _)| cursor),
            );
            (offset * self.scale).round() / self.scale
        } else {
            0.0
        };
        if spec.scroll_to_cursor {
            layer.matched_clip.setHidden(false);
            layer.matched_clip.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(query_width, frame.size.height),
            ));
            layer.matched.setFrame(pixel_aligned_text_frame(
                NSRect::new(
                    NSPoint::new(-scroll, 0.0),
                    NSSize::new(
                        frame.size.width.max(f64::from(layer.metrics.width)),
                        frame.size.height,
                    ),
                ),
                self.scale,
            ));
        } else {
            layer
                .matched
                .setFrame(NSRect::new(NSPoint::new(0.0, 0.0), frame.size));
            layer.update_matched_prefix(
                spec.analysis.matched_utf16_len,
                frame.size,
                spec.style.text_alignment,
            );
        }
        if let (Some(_), Some((caret_color, selection_color))) = (spec.edit, edit_colors) {
            let (caret_layer, selection_layer) = layer.edit_layers.get_or_insert_with(|| {
                let caret = CALayer::new();
                let selection = CALayer::new();
                layer.base.addSublayer(&selection);
                layer.base.addSublayer(&caret);
                (caret, selection)
            });
            let (cursor, anchor) = offsets.unwrap_or_default();
            let local = Rect::new(0.0, 0.0, query_width, frame.size.height);
            let (caret, selection) = crate::api::text_edit::decoration_rects(
                local,
                spec.style.font_size,
                cursor - scroll,
                anchor - scroll,
            );
            caret_layer.setFrame(to_window_rect(caret, local));
            caret_layer.setBackgroundColor(Some(&caret_color.core_graphics));
            caret_layer.setHidden(false);
            selection_layer.setHidden(selection.is_none());
            if let Some(selection) = selection {
                selection_layer.setFrame(to_window_rect(selection, local));
                selection_layer.setBackgroundColor(Some(&selection_color.core_graphics));
            }
        } else if let Some((caret, selection)) = layer.edit_layers.take() {
            // Reconciled slots can become ordinary labels. Do not accumulate
            // hidden editor children across repeated search/filter cycles.
            caret.removeFromSuperlayer();
            selection.removeFromSuperlayer();
        }

        layer.configured = true;
    }

    fn configure_cursor(
        &mut self,
        marker: Option<&CursorMarker>,
        area: Rect,
        content_changed: bool,
    ) {
        let Some(marker) = marker else {
            self.cursor.setHidden(true);
            return;
        };
        let rect = Rect::new(
            marker.center.x - marker.radius,
            marker.center.y - marker.radius,
            marker.radius * 2.0,
            marker.radius * 2.0,
        );
        self.cursor.setFrame(to_window_rect(rect, area));
        if content_changed {
            self.cursor.setHidden(false);
            let fill = (!marker.fill.is_transparent()).then(|| self.color(marker.fill));
            let stroke = (!marker.stroke.is_transparent() && marker.stroke_width > 0.0)
                .then(|| self.color(marker.stroke));
            self.cursor
                .setBackgroundColor(fill.as_ref().map(|color| color.core_graphics.as_ref()));
            self.cursor
                .setBorderColor(stroke.as_ref().map(|color| color.core_graphics.as_ref()));
            self.cursor.setBorderWidth(if stroke.is_some() {
                marker.stroke_width.max(0.0)
            } else {
                0.0
            });
            self.cursor.setCornerRadius(marker.radius.max(0.0));
            self.cursor.setZPosition(20_000.0);
            self.cursor.setContentsScale(self.scale);
        }
    }

    fn configure_indicator(
        &mut self,
        indicator: Option<&Indicator>,
        area: Rect,
        content_changed: bool,
    ) {
        let Some(indicator) = indicator else {
            self.indicator_root.setHidden(true);
            if content_changed {
                self.trim_indicator_labels(0);
                self.indicator_size = (0.0, 0.0);
            }
            return;
        };

        if content_changed {
            let layout = indicator_layout(indicator, Point::default(), self.scale);
            self.indicator_size = (layout.bounds.width, layout.bounds.height);
            let required = 1 + usize::from(layout.held.is_some());
            self.trim_indicator_labels(required);
            self.ensure_indicator_labels(required);
            let local_area = layout.bounds;
            self.configure_label(
                LabelSlot::Indicator(0),
                LabelSpec {
                    text: &indicator.text,
                    rect: layout.main,
                    style: &indicator.style,
                    analysis: LabelTextAnalysis::analyze(&indicator.text, 0),
                    // Badge height includes padding; center the font's line
                    // within it instead of using the compact Hint offset.
                    fixed_bounds: true,
                    edit: None,
                    scroll_to_cursor: false,
                    trailing_text_len: 0,
                    z_index: 0,
                },
                local_area,
                true,
            );
            if let (Some(text), Some(rect)) = (&indicator.held_text, layout.held) {
                self.configure_label(
                    LabelSlot::Indicator(1),
                    LabelSpec {
                        text,
                        rect,
                        style: &indicator.style,
                        analysis: LabelTextAnalysis::analyze(text, 0),
                        fixed_bounds: true,
                        edit: None,
                        scroll_to_cursor: false,
                        trailing_text_len: 0,
                        z_index: 1,
                    },
                    local_area,
                    true,
                );
            }
            self.indicator_root.setContentsScale(self.scale);
            self.indicator_root.setHidden(false);
        }

        self.position_indicator(indicator.position, area);
    }

    fn position_indicator(&self, position: Point, area: Rect) {
        let (width, height) = self.indicator_size;
        let frame = Rect::new(position.x - width, position.y, width, height);
        self.indicator_root.setFrame(pixel_aligned_text_frame(
            to_window_rect(frame, area),
            self.scale,
        ));
    }

    fn color(&mut self, color: Color) -> CachedColor {
        let key = u32::from_be_bytes([color.r, color.g, color.b, color.a]);
        if let Some(cached) = self.colors.get(&key) {
            return cached.clone();
        }
        if self.colors.len() >= MAX_CACHED_COLORS {
            self.colors.clear();
        }
        let cocoa = NSColor::colorWithSRGBRed_green_blue_alpha(
            f64::from(color.r) / 255.0,
            f64::from(color.g) / 255.0,
            f64::from(color.b) / 255.0,
            f64::from(color.a) / 255.0,
        );
        let cached = CachedColor {
            core_graphics: cocoa.CGColor(),
            cocoa,
        };
        self.colors.insert(key, cached.clone());
        cached
    }

    fn font(&mut self, style: &LabelStyle) -> CFRetained<CTFont> {
        let size_bits = style.font_size.to_bits();
        if let Some(entry) = self.fonts.iter().find(|entry| {
            entry.family == style.font_family
                && entry.size_bits == size_bits
                && entry.bold == style.bold
        }) {
            return entry.font.clone();
        }
        if self.fonts.len() >= 32 {
            self.fonts.clear();
        }
        let size = style.font_size.max(1.0);
        // SAFETY: every optional transform is null (identity), language is
        // absent, and Core Text returns an owned font. The UI-font request is
        // preferred for an empty family so bold follows the system typeface.
        let font = unsafe {
            if style.font_family.is_empty() {
                CTFont::new_ui_font_for_language(
                    if style.bold {
                        CTFontUIFontType::EmphasizedSystem
                    } else {
                        CTFontUIFontType::System
                    },
                    size,
                    None,
                )
                .unwrap_or_else(|| {
                    CTFont::with_name(&CFString::from_str("Helvetica"), size, std::ptr::null())
                })
            } else {
                let base = CTFont::with_name(
                    &CFString::from_str(&style.font_family),
                    size,
                    std::ptr::null(),
                );
                if style.bold {
                    base.copy_with_symbolic_traits(
                        size,
                        std::ptr::null(),
                        CTFontSymbolicTraits::TraitBold,
                        CTFontSymbolicTraits::TraitBold,
                    )
                    .unwrap_or(base)
                } else {
                    base
                }
            }
        };
        self.fonts.push(FontEntry {
            family: style.font_family.clone(),
            size_bits,
            bold: style.bold,
            font: font.clone(),
        });
        font
    }
}

impl LabelLayers {
    fn reuse_unchanged(
        &self,
        previous: Option<&OverlayLabel>,
        current: &OverlayLabel,
        force: bool,
    ) -> bool {
        if force || previous != Some(current) {
            return false;
        }
        // Leaving a retained scene restores its omitted label. Offscreen slots
        // were never configured and must stay hidden until a geometry refresh.
        self.base.setHidden(!self.configured);
        true
    }

    fn new(parent: &CALayer, scale: f64) -> Self {
        let base = CATextLayer::layer();
        let matched_clip = CALayer::new();
        let matched = CATextLayer::layer();
        // CAAlignmentMode is an NSString extensible enum. The static literal
        // has the exact documented value without reading a foreign global.
        let center = ns_string!("center");
        base.setAlignmentMode(center);
        matched.setAlignmentMode(center);
        base.setWrapped(false);
        matched.setWrapped(false);
        // Resizing a cached text bitmap must rerasterize it, not stretch it.
        base.setNeedsDisplayOnBoundsChange(true);
        matched.setNeedsDisplayOnBoundsChange(true);
        base.setContentsScale(scale);
        matched.setContentsScale(scale);
        matched.setBackgroundColor(None);
        matched_clip.setMasksToBounds(true);
        matched_clip.setBackgroundColor(None);
        matched_clip.addSublayer(&matched);
        base.addSublayer(&matched_clip);
        base.setHidden(true);
        parent.addSublayer(&base);
        Self {
            base,
            matched_clip,
            matched,
            metrics: LabelTextMetrics::default(),
            configured: false,
            edit_layers: None,
        }
    }

    fn set_scale(&self, scale: f64) {
        if self.base.contentsScale() != scale {
            self.base.setContentsScale(scale);
            self.matched.setContentsScale(scale);
            // The attributed string and its metrics can remain cached when
            // only the display density changes; the bitmap cannot.
            self.base.setNeedsDisplay();
            self.matched.setNeedsDisplay();
        }
    }

    fn update_matched_prefix(
        &self,
        matched_utf16_len: usize,
        frame: NSSize,
        alignment: crate::api::overlay::TextAlignment,
    ) {
        self.matched_clip.setHidden(matched_utf16_len == 0);
        if matched_utf16_len == 0 {
            return;
        }
        let prefix_x = self
            .metrics
            .prefix_offsets
            .iter()
            .find(|offset| usize::try_from(offset.utf16_len) == Ok(matched_utf16_len))
            .map_or(f64::from(self.metrics.width), |offset| f64::from(offset.x));
        let text_origin = alignment.offset(frame.width, f64::from(self.metrics.width));
        let clip_width = (text_origin + prefix_x).clamp(0.0, frame.width);
        self.matched_clip.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(clip_width, frame.height),
        ));
    }

    fn detach(self) {
        if let Some((caret, selection)) = self.edit_layers {
            caret.removeFromSuperlayer();
            selection.removeFromSuperlayer();
        }
        self.matched.removeFromSuperlayer();
        self.matched_clip.removeFromSuperlayer();
        self.base.removeFromSuperlayer();
    }
}

fn trim_pool<T>(items: &mut Vec<T>, count: usize, mut detach: impl FnMut(T)) {
    let keep = count.min(items.len());
    for item in items.drain(keep..) {
        detach(item);
    }
}

struct DisabledActions;

impl DisabledActions {
    fn begin() -> Self {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        Self
    }
}

impl Drop for DisabledActions {
    fn drop(&mut self) {
        CATransaction::commit();
    }
}

fn static_scene_eq(left: &OverlayScene, right: &OverlayScene) -> bool {
    left.backdrop == right.backdrop
        && left.retained == right.retained
        && left.clip == right.clip
        && left.shapes == right.shapes
        && left.labels == right.labels
}

fn cursor_content_eq(left: Option<&CursorMarker>, right: Option<&CursorMarker>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.radius == right.radius
                && left.fill == right.fill
                && left.stroke == right.stroke
                && left.stroke_width == right.stroke_width
        }
        _ => false,
    }
}

fn indicator_content_eq(left: Option<&Indicator>, right: Option<&Indicator>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.text == right.text
                && left.held_text == right.held_text
                && left.style == right.style
        }
        _ => false,
    }
}

fn scene_changes(previous: Option<&OverlayScene>, current: &OverlayScene) -> SceneChanges {
    let Some(previous) = previous else {
        return SceneChanges {
            static_content: true,
            cursor_content: true,
            cursor_position: true,
            indicator_content: true,
            indicator_position: true,
        };
    };
    SceneChanges {
        static_content: !static_scene_eq(previous, current),
        cursor_content: !cursor_content_eq(
            previous.cursor_marker.as_ref(),
            current.cursor_marker.as_ref(),
        ),
        cursor_position: previous.cursor_marker.as_ref().map(|cursor| cursor.center)
            != current.cursor_marker.as_ref().map(|cursor| cursor.center),
        indicator_content: !indicator_content_eq(
            previous.indicator.as_ref(),
            current.indicator.as_ref(),
        ),
        indicator_position: previous
            .indicator
            .as_ref()
            .map(|indicator| indicator.position)
            != current
                .indicator
                .as_ref()
                .map(|indicator| indicator.position),
    }
}

fn label_text_content_eq(previous: &OverlayLabel, current: &OverlayLabel) -> bool {
    previous.text == current.text
        && previous.style.wrap == current.style.wrap
        && previous.scroll_to_cursor == current.scroll_to_cursor
        && previous.trailing_text_len == current.trailing_text_len
        && previous.fixed_bounds == current.fixed_bounds
        && (!current.fixed_bounds || previous.rect.height == current.rect.height)
        && previous.style.font_size.to_bits() == current.style.font_size.to_bits()
        && previous.style.font_family == current.style.font_family
        && previous.style.bold == current.style.bold
        && previous.style.text_color == current.style.text_color
        && previous.style.matched_text_color == current.style.matched_text_color
}

fn attributed_label_text_pair(
    text: &str,
    style: &LabelStyle,
    analysis: LabelTextAnalysis,
    font: &CTFont,
    foreground: &NSColor,
    matched_foreground: &NSColor,
    (fixed_height, trailing_text_len, measure_prefixes): (Option<f64>, u8, bool),
) -> (
    Retained<NSMutableAttributedString>,
    Retained<NSMutableAttributedString>,
    LabelTextMetrics,
) {
    let string = NSString::from_str(text);
    let attributed = NSMutableAttributedString::from_nsstring(&string);
    if analysis.utf16_len == 0 {
        let immutable: &NSAttributedString = &attributed;
        let matched = NSMutableAttributedString::initWithAttributedString(
            NSMutableAttributedString::alloc(),
            immutable,
        );
        return (attributed, matched, LabelTextMetrics::default());
    }

    let full_range = NSRange::new(0, analysis.utf16_len);
    let cocoa_font: &NSFont = font.as_ref();
    let offset = fixed_height.map_or_else(
        || macos_text_baseline_offset(style, analysis),
        |height| {
            let line_height = cocoa_font.ascender() - cocoa_font.descender() + cocoa_font.leading();
            -((height - line_height) / 2.0).max(0.0)
        },
    );
    let baseline = NSNumber::numberWithDouble(offset);
    let zero = NSNumber::numberWithInteger(0);
    let font_object: &AnyObject = cocoa_font.as_ref();
    let foreground_object: &AnyObject = foreground.as_ref();
    let matched_foreground_object: &AnyObject = matched_foreground.as_ref();
    let baseline_number: &NSNumber = &baseline;
    let baseline_object: &AnyObject = baseline_number.as_ref();
    let zero_number: &NSNumber = &zero;
    let zero_object: &AnyObject = zero_number.as_ref();
    let (_, trailing) = crate::api::overlay::split_trailing_text(text, trailing_text_len);
    let trailing_len = trailing.encode_utf16().count();
    let query_len = analysis.utf16_len - trailing_len;
    // SAFETY: every AppKit attribute receives its documented object type and
    // all ranges were derived from this exact string's UTF-16 length. The
    // mutable copy is created after the shared layout attributes are applied,
    // then only its foreground color is replaced. CoreText borrows this same
    // toll-free bridged string; indices are UTF-16 boundaries, and optional
    // metric output pointers are null. The owned line is dropped after measuring.
    let (matched, metrics) = unsafe {
        attributed.addAttribute_value_range(NSFontAttributeName, font_object, full_range);
        attributed.addAttribute_value_range(
            NSForegroundColorAttributeName,
            foreground_object,
            full_range,
        );
        attributed.addAttribute_value_range(
            NSBaselineOffsetAttributeName,
            baseline_object,
            full_range,
        );
        // Hint codes are key sequences rather than prose. Disabling ligature
        // and kerning substitutions makes every UTF-16 prefix a stable glyph
        // boundary shared by the full text and its measured substring.
        attributed.addAttribute_value_range(NSLigatureAttributeName, zero_object, full_range);
        attributed.addAttribute_value_range(NSKernAttributeName, zero_object, full_range);
        let immutable: &NSAttributedString = &attributed;
        let matched = NSMutableAttributedString::initWithAttributedString(
            NSMutableAttributedString::alloc(),
            immutable,
        );
        matched.addAttribute_value_range(
            NSForegroundColorAttributeName,
            matched_foreground_object,
            full_range,
        );
        // Shape once, then read insertion offsets from that line. Measuring
        // every attributed substring repeated shaping and temporary allocation
        // quadratically for long OCR previews and pasted queries.
        let line = CTLine::with_attributed_string(immutable.as_ref());
        let width = line
            .typographic_bounds(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
            .max(0.0) as f32;
        let mut prefix_offsets = SmallVec::new();
        // Read-only scrolling text only needs its end position. Keep all
        // insertion offsets for editors and prefix-highlighted hint labels.
        if measure_prefixes {
            let mut utf16_len = 0usize;
            for character in text.chars() {
                utf16_len += character.len_utf16();
                let Ok(compact_len) = u32::try_from(utf16_len) else {
                    break;
                };
                let x = line
                    .offset_for_string_index(utf16_len as isize, std::ptr::null_mut())
                    .max(0.0) as f32;
                prefix_offsets.push(PrefixOffset {
                    utf16_len: compact_len,
                    x,
                });
            }
        }
        let query_end = if trailing_text_len == 0 {
            width
        } else if query_len == 0 {
            0.0
        } else {
            line.offset_for_string_index(query_len as isize, std::ptr::null_mut())
                .max(0.0) as f32
        };
        (
            matched,
            LabelTextMetrics {
                width,
                query_end,
                prefix_offsets,
            },
        )
    };
    if trailing_text_len > 0 {
        attributed.deleteCharactersInRange(NSRange::new(query_len, trailing_len));
        matched.deleteCharactersInRange(NSRange::new(0, query_len));
    }
    (attributed, matched, metrics)
}

#[inline]
fn macos_text_baseline_offset(style: &LabelStyle, analysis: LabelTextAnalysis) -> f64 {
    let units = if analysis.has_descender { -1.0 } else { -2.0 };
    analysis.scaled_units(style.font_size.max(1.0), units)
}

fn effective_label_rect(label: &OverlayLabel) -> Rect {
    if !label.fit_to_text {
        return label.rect;
    }
    let width = (label.text.chars().count().max(1) as f64 * label.style.font_size * 0.75
        + label.style.padding_x.max(0.0) * 2.0)
        .min(label.rect.width)
        .max(1.0);
    let height = (label.style.font_size * 1.4 + label.style.padding_y.max(0.0) * 2.0)
        .min(label.rect.height)
        .max(1.0);
    Rect::new(
        label.rect.center().x - width / 2.0,
        label.rect.center().y - height / 2.0,
        width,
        height,
    )
}

/// Convert top-left virtual desktop coordinates into AppKit's bottom-left
/// global window coordinates.
fn cocoa_frame(area: Rect) -> Result<NSRect, String> {
    let screens = super::list_screens()?;
    let primary = Screen::primary(&screens)
        .ok_or_else(|| "macOS reports no primary display for overlay rendering".to_string())?;
    Ok(cocoa_frame_at(area, primary.bounds.bottom()))
}

fn cocoa_frame_at(area: Rect, primary_bottom: f64) -> NSRect {
    rect(
        area.x,
        primary_bottom - area.bottom(),
        area.width,
        area.height,
    )
}

fn to_window_rect(value: Rect, area: Rect) -> NSRect {
    rect(
        value.x - area.x,
        area.height - (value.y - area.y) - value.height,
        value.width,
        value.height,
    )
}

/// Our layer trees have no transforms and use the panel's local point space.
/// Align the bitmap's origin and size to that panel's backing pixels, including
/// ancestors of text layers. Fractional translations resample otherwise sharp
/// glyphs, especially on 1x displays. Round size outward to avoid clipping and
/// independently of origin to preserve the bitmap during position-only moves.
fn pixel_aligned_text_frame(frame: NSRect, scale: f64) -> NSRect {
    let aligned = pixel_aligned_rect(
        Rect::new(
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
        ),
        scale,
    );
    rect(aligned.x, aligned.y, aligned.width, aligned.height)
}

fn to_window_point(value: Point, area: Rect) -> Point {
    Point::new(value.x - area.x, area.height - (value.y - area.y))
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(x, y),
        NSSize::new(width.max(0.0), height.max(0.0)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "native Core Animation backing stores; run on macOS"]
    fn native_text_bitmaps_redraw_for_density_and_size_but_not_position() {
        autoreleasepool(|_| {
            let _transaction = DisabledActions::begin();
            let root = CALayer::new();
            let mut layers = LabelLayers::new(&root, 1.0);
            let text = NSString::from_str("Normal");
            for layer in [&layers.base, &layers.matched] {
                layer.setFrame(rect(0.0, 0.0, 55.0, 15.0));
                // SAFETY: NSString is a documented CATextLayer string type;
                // the setter copies it before this pool releases it.
                unsafe { layer.setString(Some(&text)) };
                layer.displayIfNeeded();
                assert!(!layer.needsDisplay());
            }
            for scale in [2.0, 1.0] {
                layers.set_scale(scale);
                for layer in [&layers.base, &layers.matched] {
                    assert!(
                        layer.needsDisplay(),
                        "density changes invalidate old pixels"
                    );
                    layer.displayIfNeeded();
                    assert!(!layer.needsDisplay());
                }
            }
            for layer in [&layers.base, &layers.matched] {
                layer.setFrame(rect(0.0, 0.0, 61.0, 16.0));
                assert!(
                    layer.needsDisplay(),
                    "new bounds require fresh glyph rasterization"
                );
                layer.displayIfNeeded();
                layer.setFrame(rect(3.0, 5.0, 61.0, 16.0));
                assert!(
                    !layer.needsDisplay(),
                    "position changes must reuse the bitmap"
                );
            }

            let label = OverlayLabel::new(
                "Normal",
                Rect::new(3.0, 5.0, 61.0, 16.0),
                LabelStyle::default(),
            );
            layers.configured = true;
            // Returning from search must restore an omitted background label
            // without invalidating either of its already rasterized bitmaps.
            layers.base.setHidden(true);
            assert!(layers.reuse_unchanged(Some(&label), &label, false));
            assert!(!layers.base.isHidden());
            assert!(!layers.base.needsDisplay());
            assert!(!layers.matched.needsDisplay());
            assert!(!layers.reuse_unchanged(Some(&label), &label, true));
            assert!(!layers.reuse_unchanged(None, &label, false));
            let mut highlighted = label.clone();
            highlighted.matched_prefix_len = 1;
            assert!(!layers.reuse_unchanged(Some(&label), &highlighted, false));
            highlighted = label.clone();
            highlighted.style.make_mut().background = Color::rgb(1, 2, 3);
            assert!(!layers.reuse_unchanged(Some(&label), &highlighted, false));

            // A matching offscreen slot has no valid text yet. Restoring it
            // must keep it hidden; a later geometry/scale refresh configures it.
            layers.configured = false;
            layers.base.setHidden(true);
            assert!(layers.reuse_unchanged(Some(&label), &label, false));
            assert!(layers.base.isHidden());
            assert!(!layers.reuse_unchanged(Some(&label), &label, true));
        });
    }

    #[test]
    #[ignore = "native CoreText font metrics; run on macOS"]
    fn shaped_line_metrics_cover_unicode_insertion_boundaries() {
        autoreleasepool(|_| {
            let style = LabelStyle::default();
            let cocoa_font = NSFont::systemFontOfSize(style.font_size);
            let font: &CTFont = cocoa_font.as_ref();
            let color = NSColor::blackColor();
            for text in ["", "iii", "WWW", "复制🦀 iii WWW"] {
                let (_, _, metrics) = attributed_label_text_pair(
                    text,
                    &style,
                    LabelTextAnalysis::analyze(text, 0),
                    font,
                    &color,
                    &color,
                    (None, 0, true),
                );
                assert_eq!(metrics.prefix_offsets.len(), text.chars().count());
                if let Some(end) = metrics.prefix_offsets.last() {
                    assert_eq!(end.utf16_len as usize, text.encode_utf16().count());
                    assert!((end.x - metrics.width).abs() < 0.5);
                    assert!(metrics.width > 0.0);
                } else {
                    assert_eq!(metrics.width, 0.0);
                }
            }
            for (text, suffix_len) in [
                ("", 0),
                ("复制🦀 iii WWW", 0),
                ("复制🦀 iii WWW 2/3", 4),
                ("2/3", 3),
                ("复制🦀 计数", 7),
                ("复制🦀", 1), // Invalid UTF-8 suffix boundary uses the full query.
                ("مرحبا 2/3", 4),
                ("مرحبا", 1),
            ] {
                let layout = |measure_prefixes| {
                    attributed_label_text_pair(
                        text,
                        &style,
                        LabelTextAnalysis::analyze(text, 0),
                        font,
                        &color,
                        &color,
                        (Some(30.0), suffix_len, measure_prefixes),
                    )
                };
                let (base, matched, full) = layout(true);
                let (readonly_base, readonly_matched, readonly) = layout(false);
                assert!(readonly.prefix_offsets.is_empty());
                assert_eq!(readonly.width, full.width);
                assert_eq!(readonly.query_end, full.query_end);
                let (query, trailing) = crate::api::overlay::split_trailing_text(text, suffix_len);
                let expected_end = if suffix_len == 0 {
                    full.width
                } else {
                    let query_units = query.encode_utf16().count();
                    full.prefix_offsets
                        .iter()
                        .find(|offset| offset.utf16_len as usize == query_units)
                        .map_or(0.0, |offset| offset.x)
                };
                assert_eq!(readonly.query_end, expected_end);
                assert_eq!(base.string().to_string(), query);
                assert_eq!(readonly_base.string(), base.string());
                assert_eq!(readonly_matched.string(), matched.string());
                if suffix_len > 0 {
                    assert_eq!(matched.string().to_string(), trailing);
                }
            }
        });
    }

    fn displays() -> [Screen; 3] {
        [
            (Rect::new(0.0, 0.0, 1512.0, 982.0), 2.0),
            (Rect::new(-1920.0, -200.0, 1920.0, 1080.0), 1.0),
            (Rect::new(200.0, -1200.0, 1920.0, 1080.0), 1.5),
        ]
        .map(|(bounds, scale)| Screen {
            bounds,
            work_area: bounds,
            scale,
            is_primary: bounds.x == 0.0,
            name: None,
        })
    }

    #[test]
    fn all_displays_have_separate_local_origins_without_retina_coordinate_scaling() {
        let screens = displays();
        let areas = display_areas(Some(Screen::virtual_bounds(&screens)), &screens);
        assert_eq!(
            areas.as_slice(),
            screens.each_ref().map(|screen| screen.bounds)
        );
        for (area, screen) in areas.iter().zip(&screens) {
            let global = Rect::new(screen.bounds.x + 100.0, screen.bounds.y + 80.0, 90.0, 30.0);
            let local = to_window_rect(global, *area);
            assert_eq!(local.origin.x, 100.0);
            assert_eq!(local.origin.y, area.height - 110.0);
            assert_eq!(local.size.width, 90.0);
            // Converting the local label back through the panel's global frame
            // must recover the original window, for every display arrangement.
            let frame = cocoa_frame_at(*area, screens[0].bounds.bottom());
            assert_eq!(frame.origin.x + local.origin.x, global.x);
            assert_eq!(
                screens[0].bounds.bottom() - frame.origin.y - local.origin.y - local.size.height,
                global.y
            );
        }
    }

    #[test]
    fn indicator_parent_and_children_align_to_each_displays_pixels() {
        let mut indicator = Indicator {
            text: "Normal".into(),
            held_text: None,
            position: Point::new(-900.3, 81.7),
            style: LabelStyle {
                font_size: 11.0,
                padding_x: 4.0,
                padding_y: 2.0,
                ..LabelStyle::default()
            },
        };
        // The shipped 11-point badge has a fractional 54.2-point width.
        assert_eq!(
            indicator_layout(&indicator, Point::default(), 1.0)
                .bounds
                .width,
            55.0
        );
        assert_eq!(
            indicator_layout(&indicator, Point::default(), 2.0)
                .bounds
                .width,
            54.5
        );
        indicator.held_text = Some("HELD: SHIFT".into());
        for screen in displays() {
            let layout = indicator_layout(&indicator, Point::default(), screen.scale);
            let (width, height) = (layout.bounds.width, layout.bounds.height);
            let parent = pixel_aligned_text_frame(
                to_window_rect(
                    Rect::new(
                        indicator.position.x - width,
                        indicator.position.y,
                        width,
                        height,
                    ),
                    screen.bounds,
                ),
                screen.scale,
            );
            let area = layout.bounds;
            let held = layout.held.unwrap();
            assert!(held.y >= layout.main.bottom() + 4.0);
            for badge in [layout.main, held] {
                let child = pixel_aligned_text_frame(to_window_rect(badge, area), screen.scale);
                let right = parent.origin.x + child.origin.x + child.size.width;
                assert!((right - (parent.origin.x + parent.size.width)).abs() < 1e-9);
                for edge in [
                    parent.origin.x + child.origin.x,
                    parent.origin.y + child.origin.y,
                    right,
                ] {
                    assert!((edge * screen.scale - (edge * screen.scale).round()).abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn display_panels_follow_all_current_and_unplug_without_rebuilding_retained_content() {
        let screens = displays();
        let mut scene = OverlayScene::new();
        scene.clip = Some(Screen::virtual_bounds(&screens));
        let mut overlay = Overlay::new();
        overlay.present(Arc::new(scene.clone()), &screens).unwrap();
        assert!(overlay.is_visible());
        assert_eq!(overlay.surfaces.len(), 3);
        overlay.present(Arc::new(scene.clone()), &screens).unwrap();
        assert!(
            overlay
                .surfaces
                .iter()
                .all(|surface| surface.static_updates == 1)
        );
        // Same scene after unplugging a display still removes its native panel.
        overlay
            .present(Arc::new(scene.clone()), &screens[..2])
            .unwrap();
        assert_eq!(overlay.surfaces.len(), 2);
        scene.clip = Some(screens[1].bounds);
        overlay.present(Arc::new(scene), &screens).unwrap();
        assert_eq!(overlay.surfaces.len(), 1);
        assert_eq!(overlay.surfaces[0].area, Some(screens[1].bounds));
        overlay.dismiss().unwrap();
        assert!(!overlay.is_visible());
        assert!(overlay.surfaces.is_empty());
    }

    #[test]
    fn clipped_scene_uses_only_each_display_intersection() {
        let screens = displays();
        assert_eq!(display_areas(None, &screens).len(), 3);
        let clip = Rect::new(-100.0, 100.0, 200.0, 100.0);
        assert_eq!(
            display_areas(Some(clip), &screens).as_slice(),
            [
                Rect::new(0.0, 100.0, 100.0, 100.0),
                Rect::new(-100.0, 100.0, 100.0, 100.0),
            ]
        );
        assert!(display_areas(Some(Rect::new(8000.0, 8000.0, 100.0, 100.0)), &screens).is_empty());
    }

    fn scene() -> Arc<OverlayScene> {
        Arc::new(OverlayScene::new())
    }

    #[test]
    fn tracks_visibility_across_present_and_dismiss() {
        let mut overlay = Surface::new();
        assert!(!overlay.is_visible());
        overlay
            .present_inner(scene(), Rect::new(0.0, 0.0, 1920.0, 1080.0), false)
            .unwrap();
        assert!(overlay.is_visible());
        overlay.dismiss().unwrap();
        assert!(!overlay.is_visible());
        assert!(overlay.scene.is_none());
        assert!(overlay.area.is_none());
        assert!(overlay.content.is_none());
    }

    #[test]
    fn trimming_a_native_pool_detaches_only_surplus_slots() {
        let mut slots = vec![0, 1, 2, 3];
        let mut detached = Vec::new();

        trim_pool(&mut slots, 2, |slot| detached.push(slot));
        assert_eq!(slots, [0, 1]);
        assert_eq!(detached, [2, 3]);

        trim_pool(&mut slots, 8, |slot| detached.push(slot));
        assert_eq!(slots, [0, 1]);
        assert_eq!(detached, [2, 3]);

        trim_pool(&mut slots, 0, |slot| detached.push(slot));
        assert!(slots.is_empty());
        assert_eq!(detached, [2, 3, 0, 1]);
    }

    #[test]
    fn converts_top_left_scene_coordinates_to_window_coordinates() {
        let area = Rect::new(-100.0, -50.0, 2000.0, 1200.0);
        assert_eq!(
            to_window_rect(Rect::new(0.0, 0.0, 200.0, 100.0), area)
                .origin
                .y,
            1050.0
        );
        assert_eq!(to_window_point(Point::new(0.0, 0.0), area).y, 1150.0);
    }

    #[test]
    fn pointer_only_changes_do_not_rebuild_static_layers() {
        let mut overlay = Surface::new();
        let mut first = OverlayScene::new();
        first.shapes.push(OverlayShape::fill(
            Rect::new(0.0, 0.0, 100.0, 100.0),
            Color::rgb(1, 2, 3),
        ));
        first.cursor_marker = Some(CursorMarker {
            center: Point::new(8.0, 9.0),
            radius: 13.0,
            fill: Color::rgb(4, 5, 6),
            stroke: Color::rgb(7, 8, 9),
            stroke_width: 2.0,
        });
        let mut second = first.clone();
        second.cursor_marker.as_mut().unwrap().center = Point::new(30.0, 40.0);
        overlay
            .present_inner(Arc::new(first), Rect::new(0.0, 0.0, 1920.0, 1080.0), false)
            .unwrap();
        overlay
            .present_inner(Arc::new(second), Rect::new(0.0, 0.0, 1920.0, 1080.0), false)
            .unwrap();
        assert_eq!(overlay.static_updates, 1);
    }

    #[test]
    fn display_refresh_keeps_live_positions_and_static_storage() {
        let mut screens = displays();
        let mut scene = OverlayScene::new();
        scene.labels.push(OverlayLabel::new(
            "AA",
            Rect::new(10.0, 10.0, 25.0, 20.0),
            LabelStyle::default(),
        ));
        scene.cursor_marker = Some(CursorMarker {
            center: Point::new(8.0, 9.0),
            radius: 13.0,
            fill: Color::rgb(4, 5, 6),
            stroke: Color::rgb(7, 8, 9),
            stroke_width: 2.0,
        });
        scene.indicator = Some(Indicator {
            text: "Normal".into(),
            held_text: None,
            position: Point::new(10.0, 20.0),
            style: Default::default(),
        });
        let scene = Arc::new(scene);
        let original = (
            scene.cursor_marker.as_ref().map(|marker| marker.center),
            scene.indicator.as_ref().map(|indicator| indicator.position),
        );
        let moved = (Some(Point::new(50.0, 60.0)), Some(Point::new(70.0, 80.0)));
        let mut overlay = Overlay::new();
        overlay.present(scene.clone(), &screens).unwrap();
        overlay.update_positions(moved.0, moved.1).unwrap();
        // Reusing the same complete scene must undo the intervening fast move.
        overlay.present(scene.clone(), &screens).unwrap();
        assert!(
            overlay
                .surfaces
                .iter()
                .all(|surface| surface.positions == original)
        );
        overlay.update_positions(moved.0, moved.1).unwrap();
        // Same logical rectangles, new Retina scale: repaint without resetting
        // the live marker or copying/replacing the static scene storage.
        screens[0].scale = 1.0;
        overlay.refresh_screens(&screens).unwrap();
        for surface in &overlay.surfaces {
            assert_eq!(surface.positions, moved);
            assert_eq!(surface.static_updates, 2);
            assert!(
                surface
                    .scene
                    .as_ref()
                    .unwrap()
                    .labels
                    .shares_storage_with(&scene.labels)
            );
        }
        // Even equal snapshots can represent an AppKit display reconfiguration.
        overlay.refresh_screens(&screens).unwrap();
        assert!(
            overlay
                .surfaces
                .iter()
                .all(|surface| surface.static_updates == 3)
        );
        overlay.refresh_screens(&screens[..1]).unwrap();
        assert_eq!(overlay.surfaces.len(), 1);
        assert_eq!(overlay.surfaces[0].positions, moved);
    }

    #[test]
    fn position_only_changes_do_not_dirty_dynamic_contents() {
        let mut first = OverlayScene::new();
        first.cursor_marker = Some(CursorMarker {
            center: Point::new(8.0, 9.0),
            radius: 13.0,
            fill: Color::rgb(4, 5, 6),
            stroke: Color::rgb(7, 8, 9),
            stroke_width: 2.0,
        });
        first.indicator = Some(Indicator {
            text: "Normal".into(),
            held_text: Some("HELD: SHIFT".into()),
            position: Point::new(10.0, 20.0),
            style: Default::default(),
        });
        let mut second = first.clone();
        second.cursor_marker.as_mut().unwrap().center = Point::new(30.0, 40.0);
        second.indicator.as_mut().unwrap().position = Point::new(50.0, 60.0);

        assert_eq!(
            scene_changes(Some(&first), &second),
            SceneChanges {
                cursor_position: true,
                indicator_position: true,
                ..SceneChanges::default()
            }
        );
    }

    #[test]
    fn dynamic_style_and_text_changes_dirty_contents() {
        let mut first = OverlayScene::new();
        first.cursor_marker = Some(CursorMarker {
            center: Point::new(8.0, 9.0),
            radius: 13.0,
            fill: Color::rgb(4, 5, 6),
            stroke: Color::rgb(7, 8, 9),
            stroke_width: 2.0,
        });
        first.indicator = Some(Indicator {
            text: "Normal".into(),
            held_text: None,
            position: Point::new(10.0, 20.0),
            style: Default::default(),
        });
        let mut second = first.clone();
        second.cursor_marker.as_mut().unwrap().fill = Color::rgb(1, 2, 3);
        second.indicator.as_mut().unwrap().text = "Grid".into();

        let changes = scene_changes(Some(&first), &second);
        assert!(changes.cursor_content);
        assert!(changes.indicator_content);
        assert!(!changes.cursor_position);
        assert!(!changes.indicator_position);
        assert!(!changes.static_content);
    }

    #[test]
    fn macos_baseline_moves_plain_text_down_two_units_and_descenders_one() {
        let style = LabelStyle {
            font_size: 17.0,
            ..LabelStyle::default()
        };
        assert_eq!(
            macos_text_baseline_offset(&style, LabelTextAnalysis::analyze("asa", 0)),
            -2.0
        );
        assert_eq!(
            macos_text_baseline_offset(&style, LabelTextAnalysis::analyze("aag", 0)),
            -1.0
        );

        let large = LabelStyle {
            font_size: 34.0,
            ..style
        };
        assert_eq!(
            macos_text_baseline_offset(&large, LabelTextAnalysis::analyze("ssj", 0)),
            -2.0
        );
    }

    #[test]
    fn label_text_cache_ignores_prefix_geometry_and_z_but_tracks_paint_changes() {
        let first = OverlayLabel::new(
            "aff",
            Rect::new(0.0, 0.0, 30.0, 20.0),
            LabelStyle::default(),
        );
        let mut moved = first.clone();
        moved.rect.x = 100.0;
        moved.style.make_mut().background = Color::rgb(1, 2, 3);
        assert!(label_text_content_eq(&first, &moved));

        moved.matched_prefix_len = 1;
        moved.z_index = 99;
        assert!(label_text_content_eq(&first, &moved));

        moved.style.make_mut().matched_text_color = Color::rgb(9, 8, 7);
        assert!(!label_text_content_eq(&first, &moved));

        let mut readonly = first.clone();
        readonly.scroll_to_cursor = true;
        let mut editing = readonly.clone();
        editing.edit = Some(
            crate::api::overlay::LabelEdit::try_from(crate::api::text_edit::Selection {
                cursor: 1,
                anchor: 0,
            })
            .unwrap(),
        );
        // State transitions alone preserve text; configure_label checks whether
        // this slot already has insertion offsets before entering an editor.
        assert!(label_text_content_eq(&readonly, &editing));
        assert!(label_text_content_eq(&editing, &readonly));
        let mut moved_cursor = editing.clone();
        moved_cursor.edit = Some(
            crate::api::overlay::LabelEdit::try_from(crate::api::text_edit::Selection {
                cursor: 2,
                anchor: 2,
            })
            .unwrap(),
        );
        assert!(label_text_content_eq(&editing, &moved_cursor));
    }
}
