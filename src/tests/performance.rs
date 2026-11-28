use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use keysteer::api::hint::assign_compact_into;
use keysteer::api::{
    Appearance, Binding, Command, CommandBatch, Direction, HostContext, KeyState, LabelDirection,
    Mode, Rect, Screen, SemanticRole, UiScanResult, UiScanStatus, UiTarget,
};
use keysteer::api::{Key, ModeEvent, Point};
use keysteer::config::Config;
use stats_alloc::Region;

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn empty_overlay_scenes_do_not_allocate() {
    let region = Region::new(keysteer::TEST_ALLOCATOR);
    for _ in 0..10_000 {
        let scene = black_box(crate::api::OverlayScene::new());
        black_box(scene.clone());
        black_box(scene.is_empty());
    }
    let change = region.change();
    println!("empty overlay scenes: {change:?}");
    assert_eq!(change.allocations + change.reallocations, 0, "{change:?}");
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn owned_screen_primitives_move_without_allocating() {
    use crate::api::overlay::{LabelStyle, OverlayLabel, OverlayScene, OverlayShape};

    let mut scene = OverlayScene::with_capacity(1, 1);
    let mut other = OverlayScene::with_capacity(1, 1);
    other.push_label(OverlayLabel::new(
        "A window title longer than the inline label buffer",
        Rect::default(),
        LabelStyle::default(),
    ));
    other.push_shape(OverlayShape::fill(
        Rect::default(),
        crate::api::Color::default(),
    ));
    let text = other.labels[0].text.as_ptr();
    let region = Region::new(keysteer::TEST_ALLOCATOR);
    scene.append_primitives(other);
    let change = region.change();
    println!("owned screen primitives: {change:?}");
    assert_eq!(change.allocations + change.reallocations, 0, "{change:?}");
    assert_eq!(scene.labels[0].text.as_ptr(), text);
    assert_eq!(scene.shapes.len(), 1);
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn startup_allocation_profile() {
    let mut region = Region::new(keysteer::TEST_ALLOCATOR);
    let config = Config::default();
    let defaults = region.change_and_reset();
    let plan = crate::app::configuration::compile(&config).unwrap();
    let compilation = region.change_and_reset();
    let engine = crate::app::runtime::Engine::from_plan(plan, Appearance::Dark).unwrap();
    let assembly = region.change();
    black_box(&engine);
    println!("startup defaults={defaults:?} compile={compilation:?} assembly={assembly:?}");
    #[cfg(target_os = "windows")]
    {
        let allocations = defaults.allocations + compilation.allocations + assembly.allocations;
        let bytes =
            defaults.bytes_allocated + compilation.bytes_allocated + assembly.bytes_allocated;
        assert!(
            allocations <= 2800,
            "startup allocations grew to {allocations}"
        );
        assert!(bytes <= 210_000, "startup allocated bytes grew to {bytes}");
    }
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn steady_normal_frames_do_not_allocate() {
    let config = Config::default();
    let palette = config.palette(Appearance::Dark);
    let context = HostContext {
        presenter: &crate::presentation::COMPOSER,
        screens: &[],
        cursor: Point::default(),
        focused_app: None,
        palette: &palette,
    };
    let mut mode = keysteer::app::mode_catalog::normal(&config);
    let key = Key::new("l").unwrap();
    let _ = mode.handle(
        &ModeEvent::Binding {
            binding: Arc::new(Binding::Move(Direction::Right)),
            state: KeyState::Down,
            key,
        },
        &context,
    );

    // Warm every lazily initialised branch before opening the allocation
    // region. The gate covers the steady display-frame path users feel.
    let _ = mode.handle(
        &ModeEvent::Frame {
            elapsed: Duration::from_micros(8_333),
        },
        &context,
    );

    let region = Region::new(keysteer::TEST_ALLOCATOR);
    for _ in 0..10_000 {
        black_box(mode.handle(
            &ModeEvent::Frame {
                elapsed: Duration::from_micros(8_333),
            },
            &context,
        ));
    }
    let change = region.change();
    assert_eq!(change.allocations, 0, "steady frames allocated: {change:?}");
    assert_eq!(change.deallocations, 0, "steady frames freed: {change:?}");
    assert_eq!(
        change.bytes_allocated, 0,
        "steady frames allocated bytes: {change:?}"
    );
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn inline_command_batches_do_not_allocate() {
    let region = Region::new(keysteer::TEST_ALLOCATOR);
    for _ in 0..10_000 {
        let mut batch = CommandBatch::new();
        batch.push(Command::HideOverlay);
        batch.push(Command::ReloadConfig);
        black_box(batch);
    }
    let change = region.change();
    assert_eq!(
        change.allocations, 0,
        "inline batches allocated: {change:?}"
    );
    assert_eq!(
        change.bytes_allocated, 0,
        "inline batches allocated bytes: {change:?}"
    );
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn warmed_compact_hint_assignment_reuses_two_thousand_labels() {
    const TARGETS: usize = 2_000;
    let alphabet: Vec<char> = "arstneioqwfpjluy".chars().collect();
    let targets = (0..TARGETS).map(|index| {
        (
            Rect::new((index % 100) as f64, (index / 100) as f64, 8.0, 8.0),
            index,
        )
    });
    let mut output = Vec::new();
    assert!(
        assign_compact_into(
            &mut output,
            targets.clone(),
            &alphabet,
            LabelDirection::Normal,
        )
        .is_ok(),
        "valid hint alphabet must assign"
    );

    let region = Region::new(keysteer::TEST_ALLOCATOR);
    for _ in 0..100 {
        assert!(
            assign_compact_into(
                &mut output,
                targets.clone(),
                &alphabet,
                LabelDirection::Normal,
            )
            .is_ok(),
            "valid hint alphabet must assign"
        );
        black_box(&output);
    }
    let change = region.change();
    assert_eq!(change.allocations, 0, "hint relabel allocated: {change:?}");
    assert_eq!(
        change.bytes_allocated, 0,
        "hint relabel allocated bytes: {change:?}"
    );
}

#[test]
#[ignore = "run alone with --test-threads=1 so other tests cannot pollute allocator counts"]
fn owned_hint_delivery_stays_within_allocation_budget() {
    const TARGETS: usize = 2_000;
    const MAX_ALLOCATIONS: usize = 15;
    // Window-specific annotations must not enlarge ordinary Hint labels.
    const MAX_BYTES: usize = 632_920;
    assert!(std::mem::size_of::<crate::api::OverlayLabel>() <= 80);

    let config = Config::default();
    let palette = config.palette(Appearance::Dark);
    let screens = [Screen {
        bounds: Rect::new(0.0, 0.0, 4_000.0, 4_000.0),
        work_area: Rect::new(0.0, 0.0, 4_000.0, 4_000.0),
        is_primary: true,
        scale: 1.0,
        name: None,
    }];
    let context = HostContext {
        presenter: &crate::presentation::COMPOSER,
        screens: &screens,
        cursor: Point::default(),
        focused_app: None,
        palette: &palette,
    };
    let targets = (0..TARGETS)
        .map(|index| UiTarget {
            details: None,
            rect: Rect::new(
                (index % 50) as f64 * 70.0,
                (index / 50) as f64 * 30.0,
                64.0,
                24.0,
            ),
            name: format!("Control {index} 设置"),
            role: SemanticRole::Button,
        })
        .collect();
    let mut mode = keysteer::app::mode_catalog::hint(&config);
    black_box(mode.handle(&ModeEvent::Activated { previous: None }, &context));

    let region = Region::new(keysteer::TEST_ALLOCATOR);
    let commands = mode.handle_owned(
        ModeEvent::UiScanned(UiScanResult {
            retired: Vec::new(),
            id: 1,
            targets,
            status: UiScanStatus::Partial,
        }),
        &context,
    );
    black_box(&commands);
    let change = region.change();
    assert!(
        change.allocations <= MAX_ALLOCATIONS,
        "owned Hint delivery exceeded {MAX_ALLOCATIONS} allocations: {change:?}"
    );
    assert!(
        change.bytes_allocated <= MAX_BYTES,
        "owned Hint delivery exceeded {MAX_BYTES} allocated bytes: {change:?}"
    );
    println!(
        "owned Hint delivery: {} allocations, {} bytes (budget {MAX_BYTES})",
        change.allocations, change.bytes_allocated
    );
}
