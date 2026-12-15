#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integration tests.
//!
//! These check the properties that hold *across* modules: that the shipped
//! configuration stays valid, that the five modes fit together, and that a
//! plugin is treated exactly like a built-in mode.

use keysteer::api::{
    Appearance, Binding, Command, Direction, HostContext, KeyChord, Mode, ModeEvent, ModeId, Point,
    Rect, Screen, UiScanStrategy,
};
use keysteer::app::runtime::Engine;
use keysteer::config::Config;

fn screens() -> Vec<Screen> {
    vec![Screen {
        bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
        work_area: Rect::new(0.0, 0.0, 1920.0, 1055.0),
        is_primary: true,
        scale: 2.0,
        name: Some("built-in".into()),
    }]
}

fn shipped() -> Config {
    Config::parse(include_str!("../../keysteer.default.toml"))
        .expect("keysteer.default.toml should parse")
}

fn shipped_document() -> toml::Value {
    toml::from_str(include_str!("../../keysteer.default.toml"))
        .expect("keysteer.default.toml should be valid TOML")
}

#[test]
fn the_shipped_config_matches_defaults_with_explicit_temporary_triggers() {
    let mut expected = Config::default();
    // The shipped document explicitly opts in; omitted user fields stay empty.
    // Parsed triggers use the configured platform alias, just like bindings.
    let primary = expected
        .resolved_key_aliases()
        .get("primary")
        .map_or("primary", String::as_str)
        .to_owned();
    for keys in [
        &mut expected.grid.temporary_mode_keys,
        &mut expected.bisect.temporary_mode_keys,
        &mut expected.recursive_grid.temporary_mode_keys,
        &mut expected.ui_hint.temporary_mode_keys,
        &mut expected.window.temporary_mode_keys,
        &mut expected.window_quick.temporary_mode_keys,
        &mut expected.window_editor.temporary_mode_keys,
        &mut expected.window_restore.temporary_mode_keys,
        &mut expected.window_tab.temporary_mode_keys,
    ] {
        *keys = vec![primary.clone()];
    }
    assert_eq!(shipped(), expected);
}

#[test]
fn the_macos_bridge_does_not_require_clang_availability_runtime() {
    let bridge = include_str!("../../src/platform/macos/vision/vision_bridge.m");
    assert!(
        !bridge.contains("if (@available"),
        "@available introduces __isPlatformVersionAtLeast, which Rust's -nodefaultlibs link omits"
    );
}

#[test]
fn macos_autostart_registers_the_keysteer_bundle_instead_of_open() {
    let bridge = include_str!("../../src/platform/macos/autostart_bridge.m");
    let rust = include_str!("../../src/platform/macos/autostart.rs");
    assert!(bridge.contains("SMAppService.mainAppService"));
    assert!(bridge.contains("registerAndReturnError"));
    assert!(!rust.contains("<string>/usr/bin/open</string>"));
    assert!(!rust.contains("document_for_executable"));
    assert!(!bridge.contains("/usr/bin/open"));
}

#[test]
fn macos_top_status_item_stays_inside_the_backend() {
    let status_item = include_str!("../../src/platform/macos/status_item.rs");
    let backend = include_str!("../../src/platform/macos/mod.rs");
    let bootstrap = include_str!("../../src/app/bootstrap.rs");
    let runtime = include_str!("../../src/app/runtime/mod.rs");
    let event_loop = include_str!("../../src/platform/macos/event_loop.rs");
    let build = include_str!("../../build.rs");

    assert!(bootstrap.contains("platform::backend_for_ui_scan"));
    assert!(bootstrap.contains("engine.run(backend.as_mut())"));
    assert!(!bootstrap.contains("run_application"));
    assert!(!runtime.contains("RuntimeTurn"));
    assert!(!runtime.contains("runtime_next_deadline"));
    assert!(!build.contains("app_runtime_bridge.m"));
    assert!(
        !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/platform/macos/app_runtime.rs")
            .exists()
    );
    assert!(
        !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/platform/macos/app_runtime_bridge.m")
            .exists()
    );

    assert!(status_item.contains("NSSquareStatusItemLength"));
    assert!(!status_item.contains("NSVariableStatusItemLength"));
    assert!(status_item.contains("pub(super) fn prepare_application"));
    assert!(status_item.contains("finishLaunching"));
    assert!(backend.contains("status_item: Some(status_item)"));
    assert!(!backend.contains("fn install_status_item"));
    assert!(event_loop.contains("MAX_APP_EVENTS_PER_POLL"));
    assert!(event_loop.contains("nextEventMatchingMask_untilDate_inMode_dequeue"));
    assert!(event_loop.contains("pump_app_events();"));
    assert!(!status_item.contains("button.window()"));
    assert!(!status_item.contains("rebuild_native_item"));
    assert!(!status_item.contains("setAutosaveName"));
    assert!(!status_item.contains("next_maintenance_deadline"));
    assert!(!status_item.contains("maintain_button_configuration"));
    assert!(!status_item.contains("setMainMenu"));
    assert!(status_item.contains("NSStatusBar::systemStatusBar()"));
    assert!(status_item.contains("statusItemWithLength(NSSquareStatusItemLength)"));
    assert!(status_item.contains("NSCellImagePosition::ImageOnly"));
    assert!(!status_item.contains("item.setVisible("));
    assert!(status_item.contains("let icon = status_icon(STATUS_ICON_SIZE);"));
    assert!(status_item.contains("include_bytes!(\"../../../assets/icons/keysteer-icon.png\")"));
    assert!(status_item.contains("image.setTemplate(false)"));
    assert!(!status_item.contains("NSApplicationActivationPolicy::Regular"));
    assert_eq!(status_item.matches("removeStatusItem").count(), 1);
    let native_item = status_item
        .split_once("fn create_native_item(")
        .map(|(_, body)| body)
        .expect("native status-item constructor must remain inspectable");
    let menu = native_item.find("item.setMenu").unwrap();
    let button = native_item.find("item.button(mtm)").unwrap();
    assert!(menu < button);

    let prepare = backend
        .find("status_item::prepare_application(mtm)?")
        .unwrap();
    let create = backend
        .find("status_item::StatusItem::new(mtm, event_tx.clone())")
        .unwrap();
    let first_pump = backend.find("event_loop::pump_app_events()").unwrap();
    let permission_check = backend.find("permissions::is_trusted()").unwrap();
    assert!(prepare < create);
    assert!(create < first_pump);
    assert!(first_pump < permission_check);
}

#[test]
fn macos_shutdown_releases_input_before_waiting_for_workers() {
    let backend = include_str!("../../src/platform/macos/mod.rs");
    let shutdown = backend
        .split_once("fn shutdown_resources(&mut self)")
        .map(|(_, body)| body)
        .and_then(|body| body.split_once("impl Drop for MacOsBackend"))
        .map(|(body, _)| body)
        .expect("macOS shutdown must remain inspectable");
    let release_input = shutdown.find("self.stop_input_capture()").unwrap();
    let stop_input = backend
        .split_once("fn stop_input_capture(&mut self)")
        .and_then(|(_, body)| body.split_once("fn shutdown(&mut self)"))
        .map(|(body, _)| body)
        .expect("macOS input shutdown must remain inspectable");
    assert!(stop_input.contains("hook.request_stop()"));
    let remove_status_item = shutdown.find("self.status_item.take()").unwrap();
    let stop_scan = shutdown.find("self.scan_worker.request_stop()").unwrap();
    let join_hook = shutdown.find("hook.stop_until(deadline)").unwrap();
    let join_scan = shutdown
        .find("self.scan_worker.shutdown_until(deadline)")
        .unwrap();
    assert!(release_input < remove_status_item);
    assert!(release_input < join_hook);
    assert!(release_input < join_scan);
    assert!(stop_scan < join_hook);
    assert!(stop_scan < join_scan);
    assert!(backend.contains("self.shutdown_complete || self.shutdown_attempted"));
}

#[test]
fn macos_tcc_fail_open_adds_no_per_event_stop_poll() {
    let hook = include_str!("../../src/platform/macos/input/hook.rs");
    let callback = hook
        .split_once("fn handle_event(")
        .map(|(_, tail)| tail)
        .and_then(|tail| tail.split_once("fn mouse_button_input"))
        .map(|(body, _)| body)
        .expect("the macOS event-tap callback must remain inspectable");
    assert!(!callback.contains("stop.load"));
    assert!(callback.contains("signal_capture_loss"));
    assert!(hook.contains("CFRunLoop::run_current();"));
    assert!(!hook.contains("RUN_LOOP_HEALTH_INTERVAL"));
    assert!(!hook.contains("event_tap_is_healthy"));
    assert!(hook.contains("event_tap_invalidated"));
}

#[test]
fn the_shipped_config_launchers_are_platform_neutral() {
    // Regression: `alt+e` never fired on macOS, because Option+E types a
    // dead-key accent that the OS consumes before we see it.
    // Inspect the portable source spelling: Config parsing intentionally
    // resolves `primary` to the current platform's concrete modifier.
    let document = shipped_document();
    let hotkeys = document["hotkeys"].as_table().unwrap();
    for chord in hotkeys.keys() {
        // Window explicitly uses physical Alt+W; unlike Option+E, W is not a
        // dead-key launcher. Its physical chord is consumed before injection.
        if chord == "alt+w" && hotkeys[chord].as_str() == Some("window") {
            continue;
        }
        assert!(
            chord.contains("primary"),
            "launcher {chord:?} should use `primary` so one file works everywhere"
        );
    }
}

#[test]
fn the_shipped_config_has_no_macos_option_letter_chords() {
    // The specific trap: a bare Option/Alt plus a letter.
    let document = shipped_document();
    let tables = [
        document["hotkeys"].as_table().unwrap(),
        document["normal"]["bindings"].as_table().unwrap(),
    ];
    for table in tables {
        for chord in table.keys() {
            if chord == "alt+w" && table[chord].as_str() == Some("window") {
                continue;
            }
            let lower = chord.to_lowercase();
            let uses_alt = lower.contains("alt") || lower.contains("option");
            if !uses_alt {
                continue;
            }
            // Alt is only safe when combined with cmd/ctrl, which stops macOS
            // from treating it as text composition.
            assert!(
                lower.contains("primary") || lower.contains("cmd") || lower.contains("ctrl"),
                "{chord:?} uses a bare Alt+letter, which composes text on macOS"
            );
        }
    }
}

#[test]
fn the_shipped_config_validates_with_the_expected_platform_advisories() {
    let (config, warnings) =
        Config::parse_with_warnings(include_str!("../../keysteer.default.toml"))
            .expect("keysteer.default.toml should parse");
    config
        .validate()
        .expect("keysteer.default.toml should validate");
    assert_eq!(config.ui_hint.strategy, UiScanStrategy::Hybrid);
    assert_eq!(config.ui_hint.ui.font_size, 17);
    assert_eq!(config.ui_hint.ui.padding_x, -1);
    assert_eq!(config.ui_hint.ui.padding_y, -1);
    assert_eq!(config.ui_hint.label_y_offset, -8);
    // The default-warning unit test checks the sole intentional macOS Alt+C
    // advisory. The shipped document must preserve exactly that diagnostic set.
    assert_eq!(
        config.platform_warnings(),
        Config::default().platform_warnings()
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    for chord in config.hotkeys.keys().chain(config.normal.bindings.keys()) {
        let parsed = KeyChord::parse(chord).expect("shipped chords must parse");
        assert!(
            !parsed.keys().is_empty(),
            "{chord:?} resolved to an empty chord"
        );
    }
}

#[test]
fn the_shipped_targeting_modes_bind_primary_q_to_normal() {
    let document = shipped_document();
    for mode in ["grid", "recursive_grid", "bisect", "ui_hint"] {
        let table = document[mode]["bindings"].as_table().unwrap();
        assert_eq!(table["primary+q"].as_str(), Some("normal"));
    }
}

#[test]
fn the_shipped_config_uses_no_action_prefix() {
    // The whole point of the binding vocabulary: verbs stand alone.
    let text = include_str!("../../keysteer.default.toml");
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        assert!(
            !line.contains("\"action "),
            "keysteer.default.toml should not use an `action` prefix: {line}"
        );
    }
}

#[test]
fn defaults_and_shipped_config_agree_on_mode_availability() {
    let ids: Vec<ModeId> = keysteer::app::mode_catalog::built_in(&shipped())
        .iter()
        .map(|m| m.id())
        .collect();
    assert_eq!(
        ids.len(),
        ModeId::BUILT_IN.len(),
        "expected every built-in mode: {ids:?}"
    );
}

#[test]
fn idle_and_default_normal_let_unbound_keys_reach_the_focused_app() {
    for mode in keysteer::app::mode_catalog::built_in(&Config::default()) {
        let expected = !matches!(mode.id().as_str(), "idle" | "normal" | "text_input");
        assert_eq!(
            mode.captures_keyboard(),
            expected,
            "{} has the wrong capture policy",
            mode.id()
        );
    }
}

#[test]
fn plugins_register_through_the_same_path_as_built_ins() {
    let config = Config::default();
    let mut engine = Engine::new(config.clone(), Appearance::Dark);
    for mode in keysteer::app::mode_catalog::built_in(&config) {
        engine.register(mode);
    }
    for plugin in keysteer::app::mode_catalog::bundled_plugins(&config).unwrap() {
        engine.register_plugin_dyn(plugin).unwrap();
    }

    let ids: Vec<String> = engine.registered_modes().map(|i| i.to_string()).collect();
    for expected in [
        "idle",
        "normal",
        "grid",
        "plugin:screen-selector",
        "plugin:window-mover",
    ] {
        assert!(
            ids.contains(&expected.to_string()),
            "{expected} missing from {ids:?}"
        );
    }
}

#[test]
fn a_plugin_chord_is_bound_in_normal_like_any_other_mode() {
    // A plugin's suggested chord must land in the table the user works in.
    let config = Config::default();
    let mut engine = Engine::new(config.clone(), Appearance::Dark);
    for mode in keysteer::app::mode_catalog::built_in(&config) {
        engine.register(mode);
    }
    for plugin in keysteer::app::mode_catalog::bundled_plugins(&config).unwrap() {
        engine.register_plugin_dyn(plugin).unwrap();
    }

    let bound = engine.bindings_in(&ModeId::normal());
    assert!(
        bound.iter().any(|(_, binding)| {
            matches!(
                binding,
                Binding::Invoke { verb, args }
                    if verb == "screen" && args == &["next"]
            )
        }),
        "the plugin chord should invoke its exported verb from normal: {bound:?}"
    );
}

#[test]
fn a_users_binding_beats_a_plugins_suggestion() {
    // Config always wins, so a plugin can never steal a key the user assigned.
    let mut config = Config::default();
    config
        .normal
        .bindings
        .insert("alt+s".into(), Binding::parse("move_left").unwrap());

    let mut engine = Engine::new(config.clone(), Appearance::Dark);
    for mode in keysteer::app::mode_catalog::built_in(&config) {
        engine.register(mode);
    }
    for plugin in keysteer::app::mode_catalog::bundled_plugins(&config).unwrap() {
        engine.register_plugin_dyn(plugin).unwrap();
    }

    let bound = engine.bindings_in(&ModeId::normal());
    let alt_s: Vec<&Binding> = bound
        .iter()
        .filter(|(chord, _)| chord == "alt+s")
        .map(|(_, b)| b)
        .collect();
    assert_eq!(alt_s, vec![&Binding::Move(Direction::Left)]);
}

#[test]
fn every_targeting_mode_returns_to_idle_on_escape() {
    let config = Config::default();
    let screens = screens();
    let palette = config.palette(Appearance::Dark);

    for mut mode in keysteer::app::mode_catalog::built_in(&config) {
        // Quick Switch returns to its previous mode; it does not finish targeting.
        if matches!(
            mode.id().as_str(),
            "idle" | "normal" | "text_input" | "quick_switch"
        ) || mode.id().is_window()
        {
            continue;
        }
        let ctx = HostContext {
            presenter: &crate::presentation::COMPOSER,
            screens: &screens,
            cursor: Point::new(960.0, 540.0),
            focused_app: None,
            palette: &palette,
        };

        mode.handle(&ModeEvent::Activated { previous: None }, &ctx);
        let out = mode.handle(
            &ModeEvent::Binding {
                key: "esc".parse().unwrap(),
                state: keysteer::api::KeyState::Down,
                binding: Binding::SelectionCancel.into(),
            },
            &ctx,
        );
        assert!(
            out.contains(&Command::SwitchMode(ModeId::idle())),
            "{} does not return to idle on escape: {out:?}",
            mode.id()
        );
    }
}

#[test]
fn a_grid_overlay_covers_the_active_screen_at_any_scale() {
    let config = Config::default();
    let screens = screens();
    let palette = config.palette(Appearance::Dark);
    let ctx = HostContext {
        presenter: &crate::presentation::COMPOSER,
        screens: &screens,
        cursor: Point::new(960.0, 540.0),
        focused_app: None,
        palette: &palette,
    };

    let mut grid = keysteer::app::mode_catalog::grid(&config);
    let out = grid.handle(&ModeEvent::Activated { previous: None }, &ctx);

    let scene = out
        .iter()
        .find_map(|c| match c {
            Command::ShowOverlay(s) => Some(s),
            _ => None,
        })
        .expect("grid should draw on activation");

    // Cells must span the display, not a fraction of it. Subdivision
    // accumulates floating-point error, so compare within a pixel.
    let covered = scene
        .shapes
        .iter()
        .filter_map(|s| match s {
            keysteer::api::OverlayShape::Rect { rect, .. } => Some(*rect),
            _ => None,
        })
        .reduce(|a, b| a.union(&b))
        .expect("grid should draw cells");

    let expected = screens[0].bounds;
    for (label, got, want) in [
        ("x", covered.x, expected.x),
        ("y", covered.y, expected.y),
        ("width", covered.width, expected.width),
        ("height", covered.height, expected.height),
    ] {
        assert!(
            (got - want).abs() < 1.0,
            "{label}: got {got}, expected {want}"
        );
    }
}

#[test]
fn every_mode_has_a_binding_table_including_plugins() {
    // Uniform configuration is what makes plugins first-class.
    let mut config = Config::default();
    config.plugin_modes.insert(
        "plugin:screen-selector".into(),
        keysteer::config::PluginModeConfig {
            bindings: [("esc".to_string(), Binding::Escape)].into_iter().collect(),
            ..Default::default()
        },
    );

    let plan = keysteer::app::configuration::compile(&config).unwrap();
    for mode in [
        "idle",
        "normal",
        "grid",
        "recursive_grid",
        "bisect",
        "ui_hint",
    ] {
        let id = ModeId::new(mode).unwrap();
        assert!(plan.route(&id).is_some(), "{mode} has no table");
    }
    let plugin = ModeId::new("plugin:screen-selector").unwrap();
    assert!(plan.route(&plugin).is_some());
    config.validate().unwrap();
}

#[test]
fn windows_visual_capture_keeps_one_barrier_and_an_unscaled_copy_path() {
    let gpu = include_str!("../../src/platform/windows/display/gpu_overlay.rs");
    let worker = include_str!("../../src/platform/windows/display/overlay_worker.rs");
    let native = include_str!("../../src/platform/windows/native/gdi.rs");

    assert!(
        !gpu.contains("WaitForCommitCompletion"),
        "ordinary overlay dismiss must not wait for the compositor"
    );
    let render_loop = worker
        .split("fn render_loop(")
        .nth(1)
        .unwrap()
        .split("enum Renderer")
        .next()
        .unwrap();
    let hidden_capture = worker
        .split("fn dismiss_for_capture(")
        .nth(1)
        .unwrap()
        .split("mod point_sample_tests")
        .next()
        .unwrap();
    for path in [render_loop, hidden_capture] {
        assert_eq!(
            path.matches("native::wait_for_dwm_frame()").count(),
            1,
            "point sampling and hidden OCR capture each have one compositor barrier"
        );
    }
    assert!(
        native.contains("BitBlt(") && native.contains("StretchBlt("),
        "capture must retain separate unscaled and scaled GDI paths"
    );
    assert!(
        native.contains("source_width == self.dimensions.width_i32()")
            && native.contains("source_height == self.dimensions.height_i32()"),
        "the BitBlt path must be restricted to exact-size copies"
    );
}
