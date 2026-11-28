//! The render contract between modes and platform backends.
//!
//! A mode never talks to a native drawing API. It builds an [`OverlayScene`]
//! out of primitives whose styling is **already fully resolved** to concrete
//! colors and sizes. The backend is therefore a dumb renderer: it needs no
//! knowledge of themes, configuration, grids or hints.
//!
//! This is what lets a plugin draw its own grid or full-screen mode with
//! exactly the fidelity of the built-in modes — it has the same primitives.

use std::{
    borrow::Borrow,
    fmt,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::SmallVec;

use super::geometry::{Point, Rect};

/// Straight RGBA, 8 bits per channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parse the configuration's canonical `#RRGGBBAA` representation.
    pub fn parse(hex: &str) -> Option<Self> {
        let hex = hex.trim().trim_start_matches('#');
        // `str::get` also rejects non-UTF-8 boundaries, so malformed Unicode
        // configuration cannot panic despite having an eight-byte length.
        let byte = |i: usize| {
            hex.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        };
        match hex.len() {
            8 => Some(Self::rgba(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
            _ => None,
        }
    }

    /// Parse strictly as `#RRGGBBAA`.
    pub fn parse_rgba(hex: &str) -> Option<Self> {
        Self::parse(hex)
    }

    /// Same color at a fraction of its current opacity.
    pub fn with_opacity(self, factor: f64) -> Self {
        Self {
            a: (self.a as f64 * factor.clamp(0.0, 1.0)).round() as u8,
            ..self
        }
    }

    pub fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    pub fn is_transparent(&self) -> bool {
        self.a == 0
    }

    /// Premultiplied channels, as layered-window and Direct2D targets expect.
    pub fn premultiplied(&self) -> [u8; 4] {
        let a = self.a as u32;
        let p = |c: u8| ((c as u32 * a) / 255) as u8;
        [p(self.r), p(self.g), p(self.b), self.a]
    }

    /// Relative luminance, for picking readable foregrounds.
    pub fn luminance(&self) -> f64 {
        let c = |v: u8| {
            let v = v as f64 / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * c(self.r) + 0.7152 * c(self.g) + 0.0722 * c(self.b)
    }

    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
    }
}

/// Where a label sits relative to the element it annotates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Top,
    Center,
    #[default]
    Bottom,
}

impl Placement {
    /// Position a label of the given size against `element`.
    pub fn place(&self, element: &Rect, width: f64, height: f64) -> Rect {
        let x = element.center().x - width / 2.0;
        let y = match self {
            Placement::Top => element.top() - height,
            Placement::Center => element.center().y - height / 2.0,
            Placement::Bottom => element.bottom(),
        };
        Rect::new(x, y, width, height)
    }
}

/// Horizontal text placement within a label's rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlignment {
    Left,
    #[default]
    Center,
    Right,
}

impl TextAlignment {
    pub(crate) fn offset(self, container: f64, text: f64) -> f64 {
        match self {
            Self::Left => 0.0,
            Self::Center => (container - text) / 2.0,
            Self::Right => container - text,
        }
    }
}

/// Fully-resolved visual style for a text label. No theme lookups remain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabelStyle {
    #[serde(default)]
    pub text_alignment: TextAlignment,
    /// Lay out prose within the label rectangle using native font metrics.
    /// Wrapped labels are top-aligned and clipped/ellipsized at the lower edge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrap: bool,
    pub background: Color,
    pub text_color: Color,
    /// Color of the already-typed prefix, so users see their progress.
    pub matched_text_color: Color,
    pub border_color: Color,
    pub border_width: f64,
    pub border_radius: f64,
    pub padding_x: f64,
    pub padding_y: f64,
    pub font_size: f64,
    /// Empty means the platform default UI font.
    pub font_family: String,
    pub bold: bool,
}

impl Default for LabelStyle {
    fn default() -> Self {
        Self {
            text_alignment: TextAlignment::Center,
            wrap: false,
            background: Color::rgba(0x0A, 0x13, 0x38, 0xF2),
            text_color: Color::rgb(0xE8, 0xEE, 0xFF),
            matched_text_color: Color::rgb(0x8F, 0xA2, 0xF0),
            border_color: Color::rgb(0x6E, 0x82, 0xD6),
            border_width: 1.0,
            border_radius: 4.0,
            padding_x: 4.0,
            padding_y: 2.0,
            font_size: 10.0,
            font_family: String::new(),
            bold: true,
        }
    }
}

impl LabelStyle {
    /// Scale text and its surrounding metrics to occupy at most 80% of `rect`.
    /// The estimate deliberately matches the cross-platform label layout used
    /// by the overlay backends, so nested grid labels remain inside their cell.
    pub fn fit_scale(&self, text: &str, rect: Rect) -> f64 {
        let characters = text.chars().count().max(1) as f64;
        let width = self.font_size * 0.75 * characters + self.padding_x * 2.0;
        let height = self.font_size * 1.4 + self.padding_y * 2.0;
        ((rect.width * 0.8 / width.max(1.0)).min(rect.height * 0.8 / height.max(1.0)))
            .clamp(0.0, 1.0)
    }

    pub fn scaled(&self, scale: f64) -> Self {
        let scale = scale.clamp(0.0, 1.0);
        Self {
            font_size: (self.font_size * scale).max(1.0),
            border_width: self.border_width * scale,
            border_radius: self.border_radius * scale,
            padding_x: self.padding_x * scale,
            padding_y: self.padding_y * scale,
            ..self.clone()
        }
    }

    pub fn fit_to(&self, text: &str, rect: Rect) -> Self {
        self.scaled(self.fit_scale(text, rect))
    }
}

/// UTF-8 overlay text stored inline for common short labels.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OverlayText(SmallVec<[u8; 16]>);

impl OverlayText {
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }
    pub fn push(&mut self, character: char) {
        let mut encoded = [0; 4];
        self.0
            .extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
    }
    pub fn push_str(&mut self, text: &str) {
        self.0.extend_from_slice(text.as_bytes());
    }
    pub fn pop(&mut self) -> Option<char> {
        let character = self.as_str().chars().next_back()?;
        self.0.truncate(self.0.len() - character.len_utf8());
        Some(character)
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[cfg(test)]
    fn is_inline(&self) -> bool {
        !self.0.spilled()
    }
}

impl From<&str> for OverlayText {
    fn from(value: &str) -> Self {
        Self(SmallVec::from_slice(value.as_bytes()))
    }
}
impl From<String> for OverlayText {
    fn from(value: String) -> Self {
        Self(SmallVec::from_vec(value.into_bytes()))
    }
}
impl From<char> for OverlayText {
    fn from(value: char) -> Self {
        let mut text = Self::default();
        text.push(value);
        text
    }
}
impl Deref for OverlayText {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<str> for OverlayText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}
impl Borrow<str> for OverlayText {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}
impl fmt::Debug for OverlayText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}
impl fmt::Display for OverlayText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl PartialEq<str> for OverlayText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for OverlayText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl Serialize for OverlayText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for OverlayText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// Cheap COW value semantics for label styles shared across a scene.
#[derive(Clone)]
pub struct SharedLabelStyle(Arc<LabelStyle>);
impl SharedLabelStyle {
    pub fn make_mut(&mut self) -> &mut LabelStyle {
        Arc::make_mut(&mut self.0)
    }
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}
impl Default for SharedLabelStyle {
    fn default() -> Self {
        Self::from(LabelStyle::default())
    }
}
impl Deref for SharedLabelStyle {
    type Target = LabelStyle;
    fn deref(&self) -> &LabelStyle {
        &self.0
    }
}
impl AsRef<LabelStyle> for SharedLabelStyle {
    fn as_ref(&self) -> &LabelStyle {
        &self.0
    }
}
impl From<LabelStyle> for SharedLabelStyle {
    fn from(value: LabelStyle) -> Self {
        Self(Arc::new(value))
    }
}
impl From<Arc<LabelStyle>> for SharedLabelStyle {
    fn from(value: Arc<LabelStyle>) -> Self {
        Self(value)
    }
}
impl PartialEq for SharedLabelStyle {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || self.0 == other.0
    }
}
impl fmt::Debug for SharedLabelStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl Serialize for SharedLabelStyle {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for SharedLabelStyle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        LabelStyle::deserialize(deserializer).map(Self::from)
    }
}

/// Allocation-free text facts shared by native overlay renderers.
///
/// The public prefix length is measured in Unicode scalar values, while both
/// DirectWrite and attributed Cocoa text use UTF-16 ranges. Keeping this
/// conversion here prevents platform implementations from drifting apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LabelTextAnalysis {
    pub(crate) utf16_len: usize,
    pub(crate) matched_utf16_len: usize,
    pub(crate) has_descender: bool,
}

impl LabelTextAnalysis {
    pub(crate) const REFERENCE_FONT_SIZE: f64 = 17.0;

    #[inline]
    pub(crate) fn analyze(text: &str, matched_prefix_len: usize) -> Self {
        if text.is_ascii() {
            return Self {
                utf16_len: text.len(),
                matched_utf16_len: matched_prefix_len.min(text.len()),
                has_descender: text
                    .bytes()
                    .any(|character| matches!(character, b'g' | b'j' | b'p' | b'q' | b'y')),
            };
        }

        let mut utf16_len = 0usize;
        let mut matched_utf16_len = 0usize;
        let mut has_descender = false;
        for (index, character) in text.chars().enumerate() {
            let character_len = character.len_utf16();
            utf16_len += character_len;
            if index < matched_prefix_len {
                matched_utf16_len += character_len;
            }
            has_descender |= matches!(character, 'g' | 'j' | 'p' | 'q' | 'y');
        }
        Self {
            utf16_len,
            matched_utf16_len,
            has_descender,
        }
    }

    #[inline]
    pub(crate) fn scaled_units(self, font_size: f64, units: f64) -> f64 {
        font_size * units / Self::REFERENCE_FONT_SIZE
    }
}

/// How a label participates in one movable annotation. Paint order is independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelPlacementRole {
    /// The annotation's physical footprint; does not scale around its center.
    Background,
    /// Text that moves with its background and retains its width and font size.
    Fixed,
    /// Text columns may narrow and elide when available space is limited.
    Flexible,
    /// An independent label, whose footprint follows normal label DPI geometry.
    Standalone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelPlacement {
    /// Nonzero scene-local identity shared by all parts and their connector.
    pub group: u32,
    pub role: LabelPlacementRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LabelConnectorStyle {
    pub width: f64,
    pub color: Color,
}

/// Compact optional caret/anchor offsets, keeping ordinary labels within their
/// existing memory budget. Search's 4096-character limit fits UTF-8 in u16.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "super::text_edit::Selection",
    into = "super::text_edit::Selection"
)]
pub struct LabelEdit(std::num::NonZeroU32);
impl TryFrom<super::text_edit::Selection> for LabelEdit {
    type Error = &'static str;
    fn try_from(value: super::text_edit::Selection) -> Result<Self, Self::Error> {
        let cursor = u16::try_from(
            value
                .cursor
                .checked_add(1)
                .ok_or("caret exceeds label capacity")?,
        )
        .map_err(|_| "caret exceeds label capacity")?;
        let anchor = u16::try_from(value.anchor).map_err(|_| "anchor exceeds label capacity")?;
        std::num::NonZeroU32::new(u32::from(cursor) | (u32::from(anchor) << 16))
            .map(Self)
            .ok_or("invalid caret")
    }
}
impl From<LabelEdit> for super::text_edit::Selection {
    fn from(value: LabelEdit) -> Self {
        Self {
            cursor: (value.0.get() & 0xffff) as usize - 1,
            anchor: (value.0.get() >> 16) as usize,
        }
    }
}

/// A text label to draw — a hint code, a grid cell key, a status badge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayLabel {
    pub text: OverlayText,
    /// Where to draw. Use [`Placement::place`] to derive it from an element.
    pub rect: Rect,
    pub style: SharedLabelStyle,
    /// Length of the leading substring of `text` already typed by the user;
    /// the backend paints it with `style.matched_text_color`.
    pub matched_prefix_len: u32,
    /// Higher draws later (on top).
    pub z_index: i32,
    /// When false the backend centers text in `rect` without growing it.
    pub fit_to_text: bool,
    /// Panel text uses an already resolved physical layout; DPI scales typography only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed_bounds: bool,
    /// UTF-8 insertion offsets in this label; native renderers measure glyph advances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<LabelEdit>,
    /// Keep the caret (or the end of non-editable text) inside a left-aligned
    /// viewport using the renderer's existing glyph advances.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scroll_to_cursor: bool,
    /// UTF-8 length of a right-anchored suffix, painted with matched_text_color.
    /// Its measured width shares the viewport's existing native text layout.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub trailing_text_len: u8,
}

fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}

pub(crate) fn split_trailing_text(text: &str, length: u8) -> (&str, &str) {
    text.len()
        .checked_sub(usize::from(length))
        .and_then(|offset| text.get(..offset).zip(text.get(offset..)))
        .unwrap_or((text, ""))
}

impl OverlayLabel {
    pub fn new(
        text: impl Into<OverlayText>,
        rect: Rect,
        style: impl Into<SharedLabelStyle>,
    ) -> Self {
        Self {
            text: text.into(),
            rect,
            style: style.into(),
            matched_prefix_len: 0,
            z_index: 0,
            fit_to_text: false,
            fixed_bounds: false,
            edit: None,
            scroll_to_cursor: false,
            trailing_text_len: 0,
        }
    }

    pub fn style_mut(&mut self) -> &mut LabelStyle {
        self.style.make_mut()
    }

    pub fn with_fixed_bounds(mut self) -> Self {
        self.fixed_bounds = true;
        self
    }

    pub fn with_matched_prefix(mut self, len: usize) -> Self {
        self.matched_prefix_len = len.min(self.text.chars().count()).min(u32::MAX as usize) as u32;
        self
    }

    #[inline]
    pub(crate) fn text_analysis(&self) -> LabelTextAnalysis {
        LabelTextAnalysis::analyze(&self.text, self.matched_prefix_len as usize)
    }

    pub fn with_z_index(mut self, z: i32) -> Self {
        self.z_index = z;
        self
    }

    pub fn with_placement(self, group: u32, role: LabelPlacementRole) -> SceneLabel {
        SceneLabel {
            label: self,
            placement: Some(LabelPlacement { group, role }),
        }
    }

    pub fn fitted(mut self) -> Self {
        self.fit_to_text = true;
        self
    }
}

/// Transient builder; window-only data is stored separately when inserted.
pub struct SceneLabel {
    label: OverlayLabel,
    placement: Option<LabelPlacement>,
}
impl From<OverlayLabel> for SceneLabel {
    fn from(label: OverlayLabel) -> Self {
        Self {
            label,
            placement: None,
        }
    }
}
impl SceneLabel {
    pub fn with_z_index(mut self, z: i32) -> Self {
        self.label.z_index = z;
        self
    }
}

/// Sparse, scene-owned window annotations. Plain Hint/Grid labels carry none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowAnnotations {
    placements: Vec<(usize, LabelPlacement)>,
    guide_line: Option<LabelConnectorStyle>,
}

/// Resolve the geometry Windows uses when rasterising a label at monitor DPI.
///
/// Kept in the platform-neutral render contract so producers that reason about
/// final visual overlap can use exactly the same allocation-free calculation
/// as the native renderer. Calling it does not imply that a backend must scale
/// its logical geometry.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn scaled_label_geometry(
    text: &str,
    mut rect: Rect,
    style: &LabelStyle,
    scale: f64,
) -> (Rect, f64) {
    let scale = normalized_label_scale(scale);
    let characters = text.chars().count().max(1) as f64;
    let expected_width = style.font_size * 0.75 * characters + style.padding_x * 2.0;
    let expected_height = style.font_size * 1.4 + style.padding_y * 2.0;
    let compact = rect.width <= expected_width * 1.75 && rect.height <= expected_height * 1.75;
    let effective = if compact {
        rect = scaled_compact_label_rect(rect, scale);
        scale
    } else {
        scale.min(
            (rect.width * 0.8 / expected_width.max(1.0))
                .min(rect.height * 0.8 / expected_height.max(1.0))
                .max(1.0),
        )
    };
    (rect, effective)
}

/// Scale a known compact label around its centre using renderer rounding.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn scaled_compact_label_rect(mut rect: Rect, scale: f64) -> Rect {
    let scale = normalized_label_scale(scale);
    let center = rect.center();
    rect.width = (rect.width * scale).round().max(1.0);
    rect.height = (rect.height * scale).round().max(1.0);
    rect.x = (center.x - rect.width / 2.0).round();
    rect.y = (center.y - rect.height / 2.0).round();
    rect
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn normalized_label_scale(scale: f64) -> f64 {
    if scale.is_finite() {
        scale.max(1.0)
    } else {
        1.0
    }
}

/// A non-text primitive: grid lines, cell fills, element outlines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum OverlayShape {
    /// Filled and/or stroked rectangle.
    Rect {
        rect: Rect,
        fill: Color,
        stroke: Color,
        stroke_width: f64,
        corner_radius: f64,
        z_index: i32,
    },
    /// Straight line, used for recursive-grid rulings.
    Line {
        from: Point,
        to: Point,
        color: Color,
        width: f64,
        z_index: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placement_group: Option<u32>,
    },
}

impl OverlayShape {
    pub fn outline(rect: Rect, stroke: Color, stroke_width: f64) -> Self {
        Self::Rect {
            rect,
            fill: Color::TRANSPARENT,
            stroke,
            stroke_width,
            corner_radius: 0.0,
            z_index: -1,
        }
    }

    pub fn fill(rect: Rect, fill: Color) -> Self {
        Self::Rect {
            rect,
            fill,
            stroke: Color::TRANSPARENT,
            stroke_width: 0.0,
            corner_radius: 0.0,
            z_index: -1,
        }
    }

    pub fn line(from: Point, to: Point, color: Color, width: f64) -> Self {
        Self::Line {
            from,
            to,
            color,
            width,
            z_index: 0,
            placement_group: None,
        }
    }

    pub fn label_connector(from: Point, to: Point, color: Color, width: f64, group: u32) -> Self {
        Self::Line {
            from,
            to,
            color,
            width,
            z_index: 0,
            placement_group: Some(group),
        }
    }

    pub fn z_index(&self) -> i32 {
        match self {
            Self::Rect { z_index, .. } | Self::Line { z_index, .. } => *z_index,
        }
    }
}

/// A lightweight marker pinned to the current cursor position.
///
/// Backends may put this on a separate native layer so pointer movement never
/// invalidates a full-screen grid or hint bitmap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorMarker {
    pub center: Point,
    pub radius: f64,
    pub fill: Color,
    pub stroke: Color,
    pub stroke_width: f64,
}

/// A badge pinned near the cursor showing the active mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Indicator {
    pub text: String,
    /// Optional second badge listing synthetic keys/buttons currently held by
    /// `press` or `toggle` actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_text: Option<String>,
    /// Anchor point with `x` as the shared right edge of both badges and `y`
    /// as the first badge's top edge; cursor offsets are already applied.
    pub position: Point,
    pub style: LabelStyle,
}

impl Indicator {
    /// Shared badge metrics. Backends must not apply another DPI layout scale.
    pub fn label_size(character_count: usize, style: &LabelStyle) -> (f64, f64) {
        (
            (character_count as f64 * style.font_size * 0.7 + style.padding_x * 2.0)
                .max(style.font_size * 2.0),
            style.font_size + style.padding_y * 2.0,
        )
    }
}

/// Copy-on-write storage for the static primitives in an overlay scene.
///
/// Overlay scenes are cloned whenever the cursor marker or mode indicator
/// moves. Sharing the usually much larger shape and label arrays keeps that
/// operation constant-time; mutation still behaves like a `Vec` and detaches
/// the storage only when necessary. Unallocated empty arrays need neither an
/// Arc nor reference-count updates; explicitly reserved capacity is preserved.
#[derive(Debug, Clone)]
pub struct OverlayItems<T>(Option<Arc<Vec<T>>>);

impl<T> OverlayItems<T> {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self::from(Vec::with_capacity(capacity))
    }

    pub(crate) fn shares_storage_with(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
    }
}

impl<T> Default for OverlayItems<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> From<Vec<T>> for OverlayItems<T> {
    fn from(items: Vec<T>) -> Self {
        if items.capacity() == 0 {
            Self::new()
        } else {
            Self(Some(Arc::new(items)))
        }
    }
}

impl<T> Deref for OverlayItems<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Self::Target {
        self.0.as_deref().unwrap_or(const { &Vec::new() })
    }
}

impl<T: Clone> DerefMut for OverlayItems<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(self.0.get_or_insert_with(|| Arc::new(Vec::new())))
    }
}

impl<'a, T> IntoIterator for &'a OverlayItems<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T: Clone> IntoIterator for &'a mut OverlayItems<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.deref_mut().iter_mut()
    }
}

impl<T: Clone> IntoIterator for OverlayItems<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0
            .map_or_else(Vec::new, Arc::unwrap_or_clone)
            .into_iter()
    }
}

impl<T: Clone> Extend<T> for OverlayItems<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        self.deref_mut().extend(iter);
    }
}

impl<T> FromIterator<T> for OverlayItems<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self::from(iter.into_iter().collect::<Vec<_>>())
    }
}

impl<T: PartialEq> PartialEq for OverlayItems<T> {
    fn eq(&self, other: &Self) -> bool {
        self.shares_storage_with(other) || **self == **other
    }
}

impl<T: Serialize> Serialize for OverlayItems<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.deref().serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OverlayItems<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::deserialize(deserializer).map(Self::from)
    }
}

fn serialize_annotations<S: Serializer>(
    value: &Option<Arc<WindowAnnotations>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.as_deref().serialize(serializer)
}
fn deserialize_annotations<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Arc<WindowAnnotations>>, D::Error> {
    Option::<WindowAnnotations>::deserialize(deserializer).map(|data| {
        data.map(|mut data| {
            data.placements.sort_unstable_by_key(|(index, _)| *index);
            Arc::new(data)
        })
    })
}

/// One complete frame for the backend to present.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OverlayScene {
    /// Immutable primitives below this frame's changing foreground. The
    /// optional omitted label is replaced by a foreground label, so transparent
    /// styles do not blend with the old label underneath.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained: Option<RetainedOverlay>,
    /// Shapes are drawn beneath labels of equal z-index.
    pub shapes: OverlayItems<OverlayShape>,
    pub labels: OverlayItems<OverlayLabel>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_annotations",
        deserialize_with = "deserialize_annotations"
    )]
    pub window_annotations: Option<Arc<WindowAnnotations>>,
    pub cursor_marker: Option<CursorMarker>,
    pub indicator: Option<Indicator>,
    /// Dim the whole desktop before drawing, e.g. for grid modes.
    pub backdrop: Option<Color>,
    /// Region the scene occupies; `None` means the whole virtual desktop.
    pub clip: Option<Rect>,
}

impl OverlayScene {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a scene with exact primitive capacity for allocation-sensitive
    /// mode rendering.
    pub fn with_capacity(shapes: usize, labels: usize) -> Self {
        Self {
            retained: None,
            shapes: OverlayItems::with_capacity(shapes),
            labels: OverlayItems::with_capacity(labels),
            window_annotations: None,
            cursor_marker: None,
            indicator: None,
            backdrop: None,
            clip: None,
        }
    }

    pub fn with_backdrop(mut self, color: Color) -> Self {
        self.backdrop = Some(color);
        self
    }

    pub fn push_label(&mut self, label: impl Into<SceneLabel>) -> &mut Self {
        let label = label.into();
        if let Some(placement) = label.placement {
            self.set_label_placement(self.labels.len(), placement);
        }
        self.labels.push(label.label);
        self
    }

    pub fn label_placement(&self, index: usize) -> Option<LabelPlacement> {
        let placements = &self.window_annotations.as_ref()?.placements;
        placements
            .binary_search_by_key(&index, |(index, _)| *index)
            .ok()
            .map(|i| placements[i].1)
    }

    pub fn set_label_placement(&mut self, index: usize, placement: LabelPlacement) {
        let data = Arc::make_mut(
            self.window_annotations
                .get_or_insert_with(|| Arc::new(WindowAnnotations::default())),
        );
        match data
            .placements
            .binary_search_by_key(&index, |(index, _)| *index)
        {
            Ok(i) => data.placements[i].1 = placement,
            Err(i) => data.placements.insert(i, (index, placement)),
        }
    }

    /// Set once for a window scene; every identity card shares this style.
    pub fn set_connector_style(&mut self, style: LabelConnectorStyle) {
        Arc::make_mut(
            self.window_annotations
                .get_or_insert_with(|| Arc::new(WindowAnnotations::default())),
        )
        .guide_line = Some(style);
    }

    pub fn connector_style(&self) -> Option<LabelConnectorStyle> {
        self.window_annotations.as_ref()?.guide_line
    }

    /// Move another screen's primitives, preserving annotation identities.
    /// The caller owns the combined clip and dynamic decorations.
    pub fn append_primitives(&mut self, other: Self) {
        let offset = self.labels.len();
        if !other.labels.is_empty() {
            self.labels.extend(other.labels);
        }
        if !other.shapes.is_empty() {
            self.shapes.extend(other.shapes);
        }
        if let Some(data) = other.window_annotations {
            for &(index, placement) in &data.placements {
                self.set_label_placement(offset + index, placement);
            }
            if let Some(style) = data.guide_line {
                self.set_connector_style(style);
            }
        }
    }

    pub fn push_shape(&mut self, shape: OverlayShape) -> &mut Self {
        self.shapes.push(shape);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.retained.is_none()
            && self.labels.is_empty()
            && self.shapes.is_empty()
            && self.cursor_marker.is_none()
            && self.indicator.is_none()
    }

    /// Whether the already-rendered static background can serve this retained
    /// frame. Backends must separately invalidate for surface geometry or DPI.
    pub(crate) fn retains_static_content_from(&self, previous: &Self) -> bool {
        let Some(base) = &self.retained else {
            return false;
        };
        base.scene.retained.is_none()
            && match &previous.retained {
                Some(previous_base) => Arc::ptr_eq(&previous_base.scene, &base.scene),
                None => {
                    previous.shapes.shares_storage_with(&base.scene.shapes)
                        && previous.labels.shares_storage_with(&base.scene.labels)
                }
            }
            && previous.clip == self.clip
            && previous.backdrop == self.backdrop
    }

    /// Materialize for consumers without retained-layer support. Native fast
    /// paths keep the immutable source shared instead of calling this.
    pub fn materialized(&self) -> Self {
        let Some(retained) = &self.retained else {
            return self.clone();
        };
        let mut result = retained.scene.materialized();
        if let Some(index) = retained.omitted_label.filter(|&i| i < result.labels.len()) {
            result.labels.remove(index);
        }
        // An empty foreground must not clone an entire shared retained layer.
        if !self.shapes.is_empty() {
            result.shapes.extend(self.shapes.iter().cloned());
        }
        if !self.labels.is_empty() {
            result.labels.extend(self.labels.iter().cloned());
        }
        result.clip = self.clip;
        result.backdrop = self.backdrop;
        result.cursor_marker = self.cursor_marker.clone();
        result.indicator = self.indicator.clone();
        result.sort_in_place();
        result
    }

    /// Sort primitives by z-index so backends may draw them in order.
    pub fn sorted(mut self) -> Self {
        self.sort_in_place();
        self
    }

    pub(crate) fn is_sorted(&self) -> bool {
        self.shapes.is_sorted_by_key(OverlayShape::z_index)
            && self.labels.is_sorted_by_key(|label| label.z_index)
    }

    pub(crate) fn sort_in_place(&mut self) {
        if !self.shapes.is_sorted_by_key(OverlayShape::z_index) {
            self.shapes.sort_by_key(OverlayShape::z_index);
        }
        if !self.labels.is_sorted_by_key(|label| label.z_index) {
            if let Some(data) = &mut self.window_annotations {
                // Only Window scenes need an index permutation. Plain-label sorting
                // and pointer-only updates keep their original allocation behavior.
                let mut order: Vec<_> = (0..self.labels.len()).collect();
                order.sort_unstable_by_key(|i| (self.labels[*i].z_index, *i));
                let mut destinations = vec![0; order.len()];
                for (new, old) in order.into_iter().enumerate() {
                    destinations[old] = new;
                }
                let data = Arc::make_mut(data);
                data.placements.retain_mut(|(index, _)| {
                    if let Some(destination) = destinations.get(*index) {
                        *index = *destination;
                        true
                    } else {
                        false
                    }
                });
                data.placements.sort_unstable_by_key(|(index, _)| *index);
                // The annotation permutation already describes the stable
                // label order. Apply it instead of sorting the labels again.
                let labels = &mut *self.labels;
                for index in 0..destinations.len() {
                    while destinations[index] != index {
                        let destination = destinations[index];
                        labels.swap(index, destination);
                        destinations.swap(index, destination);
                    }
                }
            } else {
                self.labels.sort_by_key(|label| label.z_index);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetainedOverlay {
    #[serde(
        serialize_with = "serialize_retained_scene",
        deserialize_with = "deserialize_retained_scene"
    )]
    pub scene: Arc<OverlayScene>,
    pub omitted_label: Option<usize>,
}

impl PartialEq for RetainedOverlay {
    fn eq(&self, other: &Self) -> bool {
        self.omitted_label == other.omitted_label
            && (Arc::ptr_eq(&self.scene, &other.scene) || self.scene == other.scene)
    }
}
fn serialize_retained_scene<S: Serializer>(
    scene: &Arc<OverlayScene>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    scene.as_ref().serialize(serializer)
}
fn deserialize_retained_scene<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Arc<OverlayScene>, D::Error> {
    OverlayScene::deserialize(deserializer).map(Arc::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_annotations_are_sparse_shared_and_follow_sorted_merged_labels() {
        let mut plain = OverlayScene::with_capacity(0, 1);
        plain.push_label(OverlayLabel::new(
            "hint",
            Rect::default(),
            LabelStyle::default(),
        ));
        let guide = LabelConnectorStyle {
            width: 2.0,
            color: Color::rgb(1, 2, 3),
        };
        assert!(plain.window_annotations.is_none());
        let mut window = OverlayScene::new();
        window.push_label(
            OverlayLabel::new("card", Rect::default(), LabelStyle::default())
                .with_z_index(20)
                .with_placement(1, LabelPlacementRole::Background),
        );
        window.push_label(
            OverlayLabel::new("number", Rect::default(), LabelStyle::default())
                .with_z_index(-1)
                .with_placement(1, LabelPlacementRole::Fixed),
        );
        assert!(window.connector_style().is_none());
        window.set_connector_style(guide);
        let original = window.clone();
        assert!(Arc::ptr_eq(
            window.window_annotations.as_ref().unwrap(),
            original.window_annotations.as_ref().unwrap()
        ));
        plain.append_primitives(window.clone());
        plain.sort_in_place();
        assert_eq!(plain.labels[0].text, "number");
        assert_eq!(
            plain.label_placement(0).unwrap().role,
            LabelPlacementRole::Fixed
        );
        assert_eq!(plain.labels[1].text, "hint");
        assert_eq!(plain.label_placement(1), None);
        assert_eq!(plain.labels[2].text, "card");
        assert_eq!(
            plain.label_placement(2).unwrap().role,
            LabelPlacementRole::Background
        );
        assert_eq!(plain.connector_style(), window.connector_style());
        window.sort_in_place();
        assert_eq!(original.labels[0].text, "card");
        assert_eq!(
            original.label_placement(0).unwrap().role,
            LabelPlacementRole::Background
        );
        assert_eq!(window.labels[0].text, "number");
        let decoded: OverlayScene =
            serde_json::from_str(&serde_json::to_string(&plain).unwrap()).unwrap();
        assert_eq!(decoded, plain);

        for depths in [[2, 1, 0, 1, 2, 0], [1, 2, 3, 4, 5, 0], [5, 4, 3, 2, 1, 0]] {
            let mut scene = OverlayScene::new();
            for (index, depth) in depths.into_iter().enumerate() {
                scene.push_label(
                    OverlayLabel::new(index.to_string(), Rect::default(), LabelStyle::default())
                        .with_z_index(depth),
                );
                if index % 2 == 0 {
                    scene.set_label_placement(
                        index,
                        LabelPlacement {
                            group: index as u32,
                            role: LabelPlacementRole::Fixed,
                        },
                    );
                }
            }
            let original = scene.clone();
            let mut expected = scene.labels.to_vec();
            expected.sort_by_key(|label| label.z_index);
            assert!(!scene.is_sorted());
            scene.sort_in_place();
            assert!(scene.is_sorted());
            assert_eq!(scene.labels.as_slice(), expected);
            for (index, label) in scene.labels.iter().enumerate() {
                let old = label.text.parse::<usize>().unwrap();
                assert_eq!(scene.label_placement(index), original.label_placement(old));
            }
            assert_eq!(original.labels[0].z_index, depths[0]);
        }
    }

    #[test]
    fn parses_only_canonical_rgba() {
        assert!(Color::parse("#F00").is_none());
        assert!(Color::parse("#FF0000").is_none());
        assert_eq!(
            Color::parse_rgba("#FF000080").unwrap(),
            Color::rgba(255, 0, 0, 0x80)
        );
        assert_eq!(Color::rgba(255, 0, 0, 0x80).to_hex(), "#FF000080");
        assert!(Color::parse("a€aaaa").is_none());
    }

    #[test]
    fn short_overlay_text_is_inline_and_unicode_edits_remain_valid() {
        let mut text = OverlayText::from("1234567890123456");
        assert!(text.is_inline());
        text.push('界');
        assert!(!text.is_inline());
        assert_eq!(text.pop(), Some('界'));
        assert_eq!(text.as_str(), "1234567890123456");
    }

    #[test]
    fn overlay_label_keeps_the_existing_json_shape_and_cow_style() {
        let label = OverlayLabel::new("abc", Rect::new(1.0, 2.0, 3.0, 4.0), LabelStyle::default());
        let value = serde_json::to_value(&label).unwrap();
        assert_eq!(value["text"], "abc");
        assert!(value["style"].is_object());
        let decoded: OverlayLabel = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
        let mut clone = label.clone();
        assert!(label.style.ptr_eq(&clone.style));
        clone.style_mut().bold = false;
        assert!(!label.style.ptr_eq(&clone.style));
        assert!(label.style.bold);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn compact_overlay_layout_stays_within_budget() {
        assert_eq!(std::mem::size_of::<OverlayText>(), 24);
        assert_eq!(std::mem::size_of::<SharedLabelStyle>(), 8);
        let label_size = std::mem::size_of::<OverlayLabel>();
        assert!(
            label_size <= 80,
            "OverlayLabel is {label_size} bytes (budget: 80)"
        );
        println!(
            "overlay_label_size_candidate={} label_style_size_candidate={}",
            std::mem::size_of::<OverlayLabel>(),
            std::mem::size_of::<LabelStyle>(),
        );
    }

    #[test]
    fn opacity_matches_alpha_reference() {
        let c = Color::rgb(0, 0, 0);
        assert_eq!(c.with_opacity(0.95).a, 0xF2);
        assert_eq!(c.with_opacity(0.70).a, 0xB3);
        assert_eq!(c.with_opacity(0.60).a, 0x99);
        assert_eq!(c.with_opacity(0.30).a, 0x4D);
    }

    #[test]
    fn placement_positions_label_against_element() {
        let el = Rect::new(100.0, 100.0, 50.0, 20.0);
        assert_eq!(
            Placement::Bottom.place(&el, 10.0, 6.0),
            Rect::new(120.0, 120.0, 10.0, 6.0)
        );
        assert_eq!(
            Placement::Top.place(&el, 10.0, 6.0),
            Rect::new(120.0, 94.0, 10.0, 6.0)
        );
    }

    #[test]
    fn label_style_scales_font_and_padding_to_fit_a_small_cell() {
        let style = LabelStyle {
            font_size: 20.0,
            padding_x: 8.0,
            padding_y: 4.0,
            ..Default::default()
        };
        let rect = Rect::new(0.0, 0.0, 8.0, 10.0);
        let fitted = style.fit_to("a", rect);
        let width = fitted.font_size * 0.75 + fitted.padding_x * 2.0;
        let height = fitted.font_size * 1.4 + fitted.padding_y * 2.0;

        assert!(fitted.font_size < style.font_size);
        assert!(width <= rect.width * 0.8 + f64::EPSILON);
        assert!(height <= rect.height * 0.8 + f64::EPSILON);
    }

    #[test]
    fn compact_label_geometry_uses_monitor_scale_without_allocating_text() {
        let style = LabelStyle {
            font_size: 17.0,
            padding_x: 2.0,
            padding_y: 1.0,
            ..Default::default()
        };
        let rect = Rect::new(40.0, 80.0, 42.25, 25.8);
        let (scaled, effective) = scaled_label_geometry("ajh", rect, &style, 1.5);

        assert_eq!(effective, 1.5);
        assert_eq!(scaled.width, 63.0);
        assert_eq!(scaled.height, 39.0);
        assert!((scaled.center().x - rect.center().x).abs() <= 0.5);
        assert!((scaled.center().y - rect.center().y).abs() <= 0.5);
    }

    #[test]
    fn label_text_analysis_uses_exact_utf16_ranges_without_allocating() {
        assert_eq!(
            LabelTextAnalysis::analyze("aag", 2),
            LabelTextAnalysis {
                utf16_len: 3,
                matched_utf16_len: 2,
                has_descender: true,
            }
        );
        assert_eq!(
            LabelTextAnalysis::analyze("中😀y", 2),
            LabelTextAnalysis {
                utf16_len: 4,
                matched_utf16_len: 3,
                has_descender: true,
            }
        );
        assert_eq!(
            LabelTextAnalysis::analyze("中文", usize::MAX),
            LabelTextAnalysis {
                utf16_len: 2,
                matched_utf16_len: 2,
                has_descender: false,
            }
        );
        for descender in ["g", "j", "p", "q", "y"] {
            assert!(LabelTextAnalysis::analyze(descender, 0).has_descender);
        }

        let analysis = LabelTextAnalysis::analyze("ssj", 0);
        assert!((analysis.scaled_units(80.0, 2.0) - 160.0 / 17.0).abs() < f64::EPSILON);
    }

    #[test]
    fn premultiply_scales_channels_by_alpha() {
        assert_eq!(
            Color::rgba(255, 128, 0, 128).premultiplied(),
            [128, 64, 0, 128]
        );
    }

    #[test]
    fn cloned_scene_items_share_storage_until_mutated() {
        let mut scene = OverlayScene::with_capacity(1, 1);
        scene.push_label(OverlayLabel::new(
            "a",
            Rect::new(0.0, 0.0, 10.0, 10.0),
            LabelStyle::default(),
        ));
        let mut clone = scene.clone();

        assert!(scene.labels.shares_storage_with(&clone.labels));
        clone.append_primitives(OverlayScene::new());
        assert!(scene.labels.shares_storage_with(&clone.labels));
        clone.labels[0].text.push('b');

        assert!(!scene.labels.shares_storage_with(&clone.labels));
        assert_eq!(scene.labels[0].text, "a");
        assert_eq!(clone.labels[0].text, "ab");

        scene.push_shape(OverlayShape::outline(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Color::rgb(20, 30, 40),
            1.0,
        ));
        let retained = OverlayScene {
            retained: Some(RetainedOverlay {
                scene: Arc::new(scene.clone()),
                omitted_label: None,
            }),
            ..OverlayScene::new()
        };
        let flat = retained.materialized();
        assert!(scene.labels.shares_storage_with(&flat.labels));
        assert!(scene.shapes.shares_storage_with(&flat.shapes));
    }

    #[test]
    fn shared_items_keep_the_plain_array_serialization_format() {
        let items = OverlayItems::from(vec!["a".to_owned(), "b".to_owned()]);
        let encoded = toml::Value::try_from(&items).unwrap();
        assert_eq!(encoded, toml::Value::Array(vec!["a".into(), "b".into()]));

        let decoded: OverlayItems<String> = encoded.try_into().unwrap();
        assert_eq!(&*decoded, &["a".to_owned(), "b".to_owned()]);

        let empty: OverlayItems<String> = toml::Value::Array(Vec::new()).try_into().unwrap();
        assert_eq!(empty, OverlayItems::new());
        assert_eq!(
            toml::Value::try_from(&empty).unwrap(),
            toml::Value::Array(Vec::new())
        );
    }

    #[test]
    fn empty_items_initialize_on_mutation_and_preserve_reserved_capacity() {
        let empty = OverlayItems::<u32>::new();
        let mut clone = empty.clone();
        assert_eq!(empty.capacity(), 0);
        assert!(empty.shares_storage_with(&clone));
        clone.push(7);
        assert!(empty.is_empty());
        assert_eq!(&*clone, &[7]);
        assert_eq!(clone.into_iter().collect::<Vec<_>>(), [7]);
        assert_eq!(empty.into_iter().count(), 0);

        let mut reserved = OverlayItems::<u32>::from(Vec::with_capacity(8));
        let capacity = reserved.capacity();
        reserved.extend([1, 2]);
        for value in &mut reserved {
            *value *= 2;
        }
        assert_eq!(reserved.capacity(), capacity);
        assert_eq!((&reserved).into_iter().copied().collect::<Vec<_>>(), [2, 4]);
        assert!(OverlayItems::<u32>::with_capacity(8).capacity() >= 8);
    }
}
