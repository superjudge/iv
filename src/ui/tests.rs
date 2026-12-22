use egui::Modifiers;

use super::grid::show_grid_view;
use super::*;
use crate::model::AspectPreset;
use crate::test_fixtures::{encode_rgb_jpeg, encode_rgb_jpeg_with_exif, write_solid_jpeg};
use tempfile::TempDir;

#[test]
fn show_ui_renders_modes_debounces_manifest_and_never_writes_on_view_only() {
    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    for name in ["A.JPG", "B.JPG"] {
        write_solid_jpeg(&shoot_dir.join(name), 32, 24, [128, 128, 128]);
    }
    let cache_path = dir.path().join("cache.json");

    let mut app = IvApp::new_headless(
        Some(shoot_dir.clone()),
        Config::default(),
        Some("Test config error banner".to_string()),
        cache_path,
    );
    let ctx = egui::Context::default();
    fn step(ctx: &egui::Context, app: &mut IvApp, events: Vec<egui::Event>) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.show_ui(ui));
        out.textures_delta.clear();
    }

    // 1. View-only navigation (l, h, v, Enter, ?) never creates .iv.json
    step(&ctx, &mut app, vec![egui::Event::Text("l".to_string())]);
    assert_eq!(app.active_photo().unwrap().stem, "B");
    assert!(!shoot_dir.join(".iv.json").exists());

    // Toggle grid with 'v', return with 'Enter'
    step(&ctx, &mut app, vec![egui::Event::Text("v".to_string())]);
    assert!(app.grid_view());
    step(
        &ctx,
        &mut app,
        vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(!app.grid_view());

    // Open help with '?', enter Crop with 'c' (closes help), exit Crop with Escape
    step(&ctx, &mut app, vec![egui::Event::Text("?".to_string())]);
    assert!(app.session.help_open());
    step(&ctx, &mut app, vec![egui::Event::Text("c".to_string())]);
    assert!(!app.session.help_open());
    assert_eq!(app.mode(), Mode::Crop);
    step(
        &ctx,
        &mut app,
        vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert_eq!(app.mode(), Mode::Normal);
    assert!(!shoot_dir.join(".iv.json").exists());

    // 2. Mark Keep ('a') and wait past 300ms debounce -> show_ui auto-saves .iv.json
    step(&ctx, &mut app, vec![egui::Event::Text("a".to_string())]);
    assert!(!shoot_dir.join(".iv.json").exists());
    std::thread::sleep(Duration::from_millis(320));
    step(&ctx, &mut app, Vec::new());
    assert!(shoot_dir.join(".iv.json").is_file());
}

#[test]
fn rotate_90_in_crop_mode_reapplies_aspect_and_clamps_crop_to_rotated_bounds() {
    use crate::model::{CropRect, NormalizedTransform};

    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    let img_path = shoot_dir.join("LANDSCAPE.JPG");
    write_solid_jpeg(&img_path, 300, 200, [128, 128, 128]);

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.decode_cache.get_full(&img_path).is_none() {
        app.poll_background();
        assert!(
            Instant::now() < deadline,
            "timed out decoding 300x200 image"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Case A: 16:9 locked crop + 8° straighten on 3:2 -> rotate 90° CW ('r')
    app.handle_key_event(KeyEvent {
        key: "c".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.mode(), Mode::Crop);
    app.apply_action(Action::SetAspect(AspectPreset::Ratio16x9));
    app.apply_action(Action::AdjustStraighten(8.0));
    app.handle_key_event(KeyEvent {
        key: "r".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });

    let edit_a = app.active_photo().unwrap().edit;
    assert_eq!(edit_a.rotate_90, 1);
    let rot_aspect_a = 200.0_f32 / 300.0_f32;
    let actual_ratio = (edit_a.crop.w * rot_aspect_a) / edit_a.crop.h;
    assert!(
        (actual_ratio - 16.0 / 9.0).abs() < 1e-3,
        "expected 16:9 after 90° CW rotation, got {actual_ratio}"
    );
    let tf_a = NormalizedTransform::from_edit(300, 200, &edit_a);
    for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let [su, sv] = tf_a.output_uv_to_source_uv(u, v);
        assert!(
            (-1e-4..=1.0 + 1e-4).contains(&su) && (-1e-4..=1.0 + 1e-4).contains(&sv),
            "rotated 16:9 corner ({u}, {v}) escaped bounds: ({su}, {sv})"
        );
    }

    // Case B: Free wide crop + 10° straighten on 3:2 -> rotate 90° CCW ('R') back to 0° then 3
    app.apply_action(Action::ResetEdits);
    app.apply_widget(WidgetEvent::SetEdit(EditParams {
        rotate_90: 0,
        straighten_deg: 10.0,
        crop: CropRect {
            cx: 0.72,
            cy: 0.5,
            w: 0.50,
            h: 0.35,
        },
        aspect: AspectPreset::Free,
        aspect_portrait: false,
        exposure_ev: 0.0,
        ..Default::default()
    }));
    app.handle_key_event(KeyEvent {
        key: "R".to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    });
    let edit_b = app.active_photo().unwrap().edit;
    assert_eq!(edit_b.rotate_90, 3);
    let tf_b = NormalizedTransform::from_edit(300, 200, &edit_b);
    for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let [su, sv] = tf_b.output_uv_to_source_uv(u, v);
        assert!(
            (-1e-4..=1.0 + 1e-4).contains(&su) && (-1e-4..=1.0 + 1e-4).contains(&sv),
            "rotated Free corner ({u}, {v}) escaped bounds: ({su}, {sv})"
        );
    }
}

#[test]
fn corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin() {
    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    std::fs::create_dir_all(&shoot_dir).unwrap();
    let bad_path = shoot_dir.join("CORRUPT.JPG");
    std::fs::write(&bad_path, b"corrupt-jpeg-data").unwrap();

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );

    let ctx = egui::Context::default();
    let step_out = |ctx: &egui::Context, app: &mut IvApp, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.show_ui(ui));
        out.textures_delta.clear();
        out
    };

    // Wait for single-view full decode failure and worker quiescence
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.decode_cache.get_full_error(&bad_path).is_none()
        || app.decode_cache.has_pending_work()
    {
        app.poll_background();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for full error"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let has_preview_unavailable = |out: &egui::FullOutput| {
        out.shapes.iter().any(|clipped| {
            matches!(
                &clipped.shape,
                egui::epaint::Shape::Text(ts) if ts.galley.text().contains("Preview unavailable")
            )
        })
    };

    // Warm up initial egui panel sizing passes, then verify steady-state does NOT request 60Hz repaint
    for _ in 0..4 {
        let _ = step_out(&ctx, &mut app, Vec::new());
    }
    let out_single = step_out(&ctx, &mut app, Vec::new());
    assert!(has_preview_unavailable(&out_single));
    let delay_single = out_single
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(Duration::MAX, |v| v.repaint_delay);
    assert!(
        delay_single > Duration::from_secs(1),
        "single view kept spinning after decode error: delay={delay_single:?}"
    );

    // Switch to grid view ('v'), render once to queue thumbnail, wait for failure
    let _ = step_out(&ctx, &mut app, vec![egui::Event::Text("v".to_string())]);
    assert!(app.grid_view());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app
        .decode_cache
        .is_thumb_failed(&bad_path, grid::THUMB_REQUEST_EDGE)
        || app.decode_cache.has_pending_work()
    {
        app.poll_background();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for thumb failure"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Draining/sizing frames then steady-state frame must NOT request 30Hz repaint or re-queue
    for _ in 0..4 {
        let _ = step_out(&ctx, &mut app, Vec::new());
    }
    let out_grid = step_out(&ctx, &mut app, Vec::new());
    assert!(has_preview_unavailable(&out_grid));
    let delay_grid = out_grid
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(Duration::MAX, |v| v.repaint_delay);
    assert!(
        delay_grid > Duration::from_secs(1),
        "grid view kept spinning after thumb error: delay={delay_grid:?}"
    );
}

#[test]
fn legacy_manifest_lazily_populates_active_exif_without_dirtying_disk() {
    use chrono::NaiveDate;
    use exif::{Field, In, Rational, Tag, Value};

    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    std::fs::create_dir_all(&shoot_dir).unwrap();

    let fields = vec![
        Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"RICOH".to_vec()]),
        },
        Field {
            tag: Tag::Model,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"GR III".to_vec()]),
        },
        Field {
            tag: Tag::FocalLength,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![Rational::from((183, 10))]),
        },
        Field {
            tag: Tag::PhotographicSensitivity,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![400]),
        },
    ];
    let out = encode_rgb_jpeg_with_exif(16, 16, &[100u8; 16 * 16 * 3], &fields);
    std::fs::write(shoot_dir.join("R0001.JPG"), out).unwrap();

    // Simulate older .iv.json with capture_time: Some(...) and NO exif field
    let legacy_json = r#"{
  "version": 1,
  "photos": {
    "r0001": {
      "stem": "R0001",
      "mark": "Unmarked",
      "last_executed_folder": "Root",
      "mark_dirty": false,
      "capture_time": "2026-12-13T10:00:00",
      "edit": {},
      "exports": {}
    }
  }
}"#;
    let manifest_path = shoot_dir.join(".iv.json");
    std::fs::write(&manifest_path, legacy_json).unwrap();
    let _ = NaiveDate::from_ymd_opt(2026, 12, 13);

    let app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );

    let active = app.active_photo().unwrap();
    assert_eq!(active.exif.make.as_deref(), Some("RICOH"));
    assert_eq!(active.exif.model.as_deref(), Some("GR III"));
    assert_eq!(active.exif.iso, Some(400));
    assert!(!app.shoot().unwrap().manifest_dirty);
    assert_eq!(
        std::fs::read_to_string(&manifest_path).unwrap(),
        legacy_json
    );
}

#[test]
fn zoom_toggle_routes_hjkl_and_arrows_to_pan_without_switching_photos() {
    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    for name in ["A.JPG", "B.JPG"] {
        write_solid_jpeg(&shoot_dir.join(name), 32, 24, [128, 128, 128]);
    }

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );
    assert_eq!(app.active_photo().unwrap().stem, "A");

    // Enter 100% zoom with 'z'
    app.handle_key_event(KeyEvent {
        key: "z".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!(app.viewport.zoom_toggle);
    assert_eq!(app.viewport.pan, [0.0, 0.0]);

    // h/j/k/l must pan instead of switching to B.JPG
    app.handle_key_event(KeyEvent {
        key: "l".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().stem, "A");
    assert!(
        app.viewport.pan[0] < 0.0,
        "expected pan right (pan[0] < 0), got {:?}",
        app.viewport.pan
    );

    app.handle_key_event(KeyEvent {
        key: "h".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!((app.viewport.pan[0]).abs() < 1e-5);

    app.handle_key_event(KeyEvent {
        key: "j".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().stem, "A");
    assert!(
        app.viewport.pan[1] < 0.0,
        "expected pan down (pan[1] < 0), got {:?}",
        app.viewport.pan
    );

    app.handle_key_event(KeyEvent {
        key: "k".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!((app.viewport.pan[1]).abs() < 1e-5);

    // Count prefix + clamping at [-0.5, 0.5]
    app.handle_key_event(KeyEvent {
        key: "9".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    app.handle_key_event(KeyEvent {
        key: "Left".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.viewport.pan[0], 0.5);

    // Esc exits 100% zoom and resets pan, then l switches photo again
    app.handle_key_event(KeyEvent {
        key: "Escape".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!(!app.viewport.zoom_toggle);
    assert_eq!(app.viewport.pan, [0.0, 0.0]);
    app.handle_key_event(KeyEvent {
        key: "l".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().stem, "B");
}

#[test]
fn toggling_sidebar_in_direct_mode_triggers_library_scan() {
    use crate::config::LibraryRoot;

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("library");
    let shoot_dir = root.join("2026/05_trip");
    write_solid_jpeg(&shoot_dir.join("IMG_1.JPG"), 16, 16, [100, 100, 100]);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "2026".to_string(),
            path: root,
            ingest_default: false,
        }],
        ..Default::default()
    };

    // Direct shoot mode: sidebar initially closed and drives not scanned yet
    let mut app = IvApp::new_headless(
        Some(shoot_dir.clone()),
        cfg,
        None,
        dir.path().join("cache.json"),
    );
    assert!(!app.sidebar_open());
    assert!(app.drives().is_empty());

    // Toggling sidebar on via <leader>s triggers initial library scan
    app.handle_key_event(KeyEvent {
        key: " ".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    app.handle_key_event(KeyEvent {
        key: "s".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!(app.sidebar_open());
    assert!(app.session.library_scanning());

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.session.library_scanning() {
        app.poll_background();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for library scan"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.drives().len(), 1);
    assert_eq!(app.drives()[0].shoots.len(), 1);
    assert_eq!(app.drives()[0].shoots[0].abs_path, shoot_dir);
}

#[test]
fn reload_reloads_config_presets_and_surfaces_malformed_toml() {
    let dir = TempDir::new().unwrap();
    let config_path = dir.path().join("config.toml");
    let shoot_dir = dir.path().join("shoot");
    write_solid_jpeg(
        &shoot_dir.join("selected/IMG_1.JPG"),
        16,
        16,
        [120, 120, 120],
    );

    // Write initial config with one preset and run execute so pending_count == 0
    std::fs::write(
        &config_path,
        r#"
[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 2048
quality = 88
enabled = true
"#,
    )
    .unwrap();

    let mut app = IvApp::new_headless_with_config(
        Some(shoot_dir),
        config_path.clone(),
        dir.path().join("cache.json"),
    );
    app.apply_action(Action::Execute);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.execute_in_flight() {
        app.poll_background();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.session.execute_pending_count(), 0);

    // Edit preset quality in config.toml and run :reload
    std::fs::write(
        &config_path,
        r#"
[ux]
leader = ";"

[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 1024
quality = 72
enabled = true
"#,
    )
    .unwrap();
    app.apply_action(Action::Reload);
    assert!(app.session.config_error().is_none());
    assert_eq!(app.session.config().presets[0].quality, 72);
    assert_eq!(app.session.config().presets[0].max_long_edge, 1024);
    assert_eq!(app.session.config().ux.leader, ";");
    assert!(app.session.execute_pending_count() > 0);
    // Leader updated to ';': pressing ';' then 's' (<leader>s) toggles sidebar open.
    assert!(!app.sidebar_open());
    app.handle_key_event(KeyEvent {
        key: ";".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    app.handle_key_event(KeyEvent {
        key: "s".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!(app.sidebar_open());

    // Malformed TOML on :reload surfaces error banner without crashing
    std::fs::write(&config_path, "[[presets]\nbroken = [").unwrap();
    app.apply_action(Action::Reload);
    assert!(app.session.config_error().is_some());
}

#[test]
fn open_target_opens_immediately_and_hydrates_exif_in_background_preserving_active_photo() {
    use exif::{Field, In, Tag, Value};

    let make_exif_jpeg = |dt: &str, make: &str, model: &str| -> Vec<u8> {
        let fields = [
            Field {
                tag: Tag::DateTimeOriginal,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
            },
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![make.as_bytes().to_vec()]),
            },
            Field {
                tag: Tag::Model,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![model.as_bytes().to_vec()]),
            },
        ];
        encode_rgb_jpeg_with_exif(16, 16, &[100u8; 16 * 16 * 3], &fields)
    };

    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    std::fs::create_dir_all(&shoot_dir).unwrap();
    // Filename order: A_LATE < B_EARLY; EXIF order: B_EARLY (08:00) < A_LATE (12:00)
    std::fs::write(
        shoot_dir.join("A_LATE.JPG"),
        make_exif_jpeg("2026:12:13 12:00:00", "FUJIFILM", "X-T5"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("B_EARLY.JPG"),
        make_exif_jpeg("2026:12:13 08:00:00", "RICOH", "GR IV"),
    )
    .unwrap();

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );
    // Immediately after open_target, active photo #0 is A_LATE (filename order) with EXIF + capture_time
    assert_eq!(app.active_photo().unwrap().stem, "A_LATE");
    assert_eq!(
        app.active_photo().unwrap().exif.make.as_deref(),
        Some("FUJIFILM")
    );
    assert!(app.active_photo().unwrap().capture_time.is_some());

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.exif_scan_rx.is_some() {
        app.poll_background();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    // After background hydration, shoot sorted chronologically (B_EARLY at 0, A_LATE at 1),
    // and active_idx followed A_LATE so the user's current frame did not jump!
    assert_eq!(app.shoot().unwrap().photos[0].stem, "B_EARLY");
    assert_eq!(app.shoot().unwrap().photos[1].stem, "A_LATE");
    assert_eq!(app.active_photo().unwrap().stem, "A_LATE");
    assert_eq!(app.session.active_idx(), Some(1));
}

#[test]
fn histogram_levels_auto_levels_and_hold_backslash_peek_work_end_to_end() {
    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    std::fs::create_dir_all(&shoot_dir).unwrap();

    let mut rgb = Vec::with_capacity(32 * 32 * 3);
    for y in 0..32 {
        for x in 0..32 {
            let v = 40 + (((x + y) * 170) / 62) as u8;
            rgb.extend_from_slice(&[v, v, v]);
        }
    }
    let jpg = encode_rgb_jpeg(32, 32, &rgb, 95);
    std::fs::write(shoot_dir.join("IMG_0.JPG"), &jpg).unwrap();

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );

    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app
        .active_photo()
        .and_then(|p| p.display_path().map(Path::to_path_buf))
        .and_then(|p| app.decode_cache.get_full(&p))
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for JPEG decode"
        );
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
        out.textures_delta.clear();
        std::thread::sleep(Duration::from_millis(10));
    }

    // 'H' toggles floating histogram overlay in Normal mode
    assert!(!app.histogram_open());
    app.handle_key_event(KeyEvent {
        key: "H".to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    });
    assert!(app.histogram_open());
    let mut out_hist = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 900.0),
            )),
            ..Default::default()
        },
        |ui| app.show_ui(ui),
    );
    out_hist.textures_delta.clear();

    // Directly in Normal mode (modeless!): test b/B, w/W, ,h (mode switch), A (Auto Levels), and bare 0 does not reset
    assert_eq!(app.mode(), Mode::Normal);

    app.handle_key_event(KeyEvent {
        key: "b".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().edit.black_level_u8(), 2);
    app.handle_key_event(KeyEvent {
        key: "B".to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().edit.black_level_u8(), 0);

    app.handle_key_event(KeyEvent {
        key: "w".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().edit.white_level_u8(), 253);
    app.handle_key_event(KeyEvent {
        key: "W".to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().edit.white_level_u8(), 255);

    assert_eq!(app.histogram_mode(), HistogramMode::RgbLuma);
    app.handle_key_event(KeyEvent {
        key: ",".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    app.handle_key_event(KeyEvent {
        key: "h".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.histogram_mode(), HistogramMode::LumaOnly);

    app.handle_key_event(KeyEvent {
        key: "A".to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    });
    let after_auto = app.active_photo().unwrap().edit;
    assert!(
        after_auto.black_level_u8() >= 30 && after_auto.white_level_u8() <= 220,
        "expected auto levels to snap inward, got ({}, {})",
        after_auto.black_level_u8(),
        after_auto.white_level_u8()
    );

    // Bare '0' does not wipe edits (only :reset clears everything)
    app.handle_key_event(KeyEvent {
        key: "0".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert_eq!(app.active_photo().unwrap().edit, after_auto);

    // Hold '\' peeks original without modifying stored edit
    let saved_edit = app.active_photo().unwrap().edit;
    let mut out_peek = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 900.0),
            )),
            events: vec![egui::Event::Key {
                key: Key::Backslash,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| app.show_ui(ui),
    );
    out_peek.textures_delta.clear();
    assert_eq!(app.active_photo().unwrap().edit, saved_edit);

    // ':reset' clears edits
    app.handle_key_event(KeyEvent {
        key: ":".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    for ch in "reset".chars() {
        app.handle_key_event(KeyEvent {
            key: ch.to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
    }
    app.handle_key_event(KeyEvent {
        key: "Enter".to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    });
    assert!(app.active_photo().unwrap().edit.is_identity());
}

// CR-0001 INV-6, EDGE-15
#[test]
fn grid_view_survives_external_deletion_rescan_and_smaller_shoot_switch() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("lib");
    let shoot_a = root.join("2026/shoot-a");
    let shoot_b = root.join("2026/shoot-b");
    for i in 1..=5 {
        write_solid_jpeg(&shoot_a.join(format!("A{i}.JPG")), 8, 8, [140, 140, 140]);
    }
    write_solid_jpeg(&shoot_b.join("B1.JPG"), 8, 8, [140, 140, 140]);

    let cfg = Config {
        library_roots: vec![crate::config::LibraryRoot {
            name: "Lib".to_string(),
            path: root,
            ingest_default: false,
        }],
        ..Default::default()
    };
    let mut app = IvApp::new_headless(
        Some(shoot_a.clone()),
        cfg,
        None,
        dir.path().join("cache.json"),
    );
    app.apply_action(Action::ToggleGrid);
    assert!(app.grid_view());

    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();

    // Delete 4 of 5 files externally while in grid view and trigger reload (sidebar Rescan).
    for i in 2..=5 {
        std::fs::remove_file(shoot_a.join(format!("A{i}.JPG"))).unwrap();
    }
    app.apply_action(Action::Reload);
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    assert_eq!(app.shoot().unwrap().photos.len(), 1);

    // Also test show_grid_view directly against stale out-of-bounds indices.
    let shoot_photos = &app.session.shoot().unwrap().photos;
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        show_grid_view(
            ui,
            &mut app.grid,
            &app.decode_cache,
            shoot_photos,
            &[0, 4, 99],
            Some(0),
            false,
        );
    });
    out.textures_delta.clear();

    // Switching to a smaller shoot while in grid_view resets cleanly without panic.
    app.apply_action(Action::OpenPath(shoot_b.clone()));
    assert_eq!(
        app.shoot().map(|s| s.root.as_path()),
        Some(shoot_b.as_path())
    );
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
}

// CR-0001 EDGE-16, INV-8, EDGE-17
#[test]
fn active_upright_dims_uses_cached_thumbnail_and_reload_redecodes_modified_file() {
    let dir = TempDir::new().unwrap();
    let shoot_dir = dir.path().join("shoot");
    let img_path = shoot_dir.join("IMG.JPG");
    write_solid_jpeg(&img_path, 12, 18, [240, 10, 10]);

    let mut app = IvApp::new_headless(
        Some(shoot_dir),
        Config::default(),
        None,
        dir.path().join("cache.json"),
    );

    // EDGE-16: before full decode finishes, cached portrait thumbnail provides dims (12, 18).
    app.decode_cache.clear_all();
    app.decode_cache.request_thumbnail(img_path.clone(), 320);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.decode_cache.get_thumbnail(&img_path).is_none() {
        assert!(Instant::now() < deadline, "timed out waiting for thumb");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.decode_cache.get_full(&img_path).is_none());
    assert_eq!(app.active_upright_dims(), (12, 18));

    // Ensure full frame is decoded with red pixels first.
    app.request_decode_window();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.decode_cache.get_full(&img_path).is_none() {
        assert!(Instant::now() < deadline, "timed out waiting for full");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.decode_cache.get_full(&img_path).unwrap().rgba[0] > 180);

    // Overwrite file with blue pixels and :reload; new pixels must be decoded fresh.
    write_solid_jpeg(&img_path, 12, 18, [10, 20, 245]);

    app.apply_action(Action::Reload);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.decode_cache.get_full(&img_path).is_none()
        || app.decode_cache.get_thumbnail(&img_path).is_none()
    {
        if app.decode_cache.get_thumbnail(&img_path).is_none() {
            app.decode_cache.request_thumbnail(img_path.clone(), 320);
        }
        assert!(Instant::now() < deadline, "timed out after reload");
        std::thread::sleep(Duration::from_millis(5));
    }
    let reloaded_full = app.decode_cache.get_full(&img_path).unwrap();
    assert!(reloaded_full.rgba[2] > 180 && reloaded_full.rgba[0] < 60);

    // EDGE-17: reload with no shoot open does not desync DecodeCache current_generation.
    let mut empty_app = IvApp::new_headless(
        None,
        Config::default(),
        None,
        dir.path().join("cache_empty.json"),
    );
    let gen_before = empty_app.decode_generation;
    empty_app.apply_action(Action::Reload);
    empty_app.apply_action(Action::Reload);
    assert_eq!(empty_app.decode_generation, gen_before);
}
