use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use exif::{Field, In, Rational, Reader, Tag, Value};
use img_parts::ImageEXIF;
use img_parts::jpeg::Jpeg;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use tempfile::TempDir;

use iv::config::{Config, ExportFormat, ExportPreset, LibraryRoot};
use iv::decode::{decode_photo_file, read_exif_header};
use iv::model::{AspectPreset, CropRect, EditParams, Mark, apply_aspect_preset};
use iv::shoot::execute::execute_shoot;
use iv::shoot::library::{DriveStatus, scan_library};
use iv::shoot::manifest::MANIFEST_FILENAME;
use iv::shoot::open_shoot;
use iv::ui::IvApp;
use iv::ui::keymap::{Filter, KeyEvent, Mode};

fn make_portrait_exif_jpeg(w: u16, h: u16, dt: &str) -> Vec<u8> {
    let mut rgb = vec![60u8; usize::from(w) * usize::from(h) * 3];
    // Mark top-left corner bright red in sensor space; Orientation 6 rotates it to top-right.
    for y in 0..16u16.min(h) {
        for x in 0..16u16.min(w) {
            let idx = (usize::from(y) * usize::from(w) + usize::from(x)) * 3;
            rgb[idx..idx + 3].copy_from_slice(&[235, 25, 25]);
        }
    }

    let mut jpeg_bytes = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg_bytes, 95);
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder.encode(&rgb, w, h, ColorType::Rgb).unwrap();

    let fields = vec![
        Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![6]),
        },
        Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"FUJIFILM".to_vec()]),
        },
        Field {
            tag: Tag::Model,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"X-T5".to_vec()]),
        },
        Field {
            tag: Tag::LensModel,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"XF35mmF1.4 R".to_vec()]),
        },
        Field {
            tag: Tag::FocalLength,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![Rational::from((35, 1))]),
        },
        Field {
            tag: Tag::FNumber,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![Rational::from((20, 10))]),
        },
        Field {
            tag: Tag::ExposureTime,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![Rational::from((1, 500))]),
        },
        Field {
            tag: Tag::PhotographicSensitivity,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![320]),
        },
        Field {
            tag: Tag::DateTimeOriginal,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
        },
        Field {
            tag: Tag::GPSLatitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"N".to_vec()]),
        },
        Field {
            tag: Tag::GPSLatitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![
                Rational::from((35, 1)),
                Rational::from((40, 1)),
                Rational::from((12, 1)),
            ]),
        },
        Field {
            tag: Tag::GPSLongitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"E".to_vec()]),
        },
        Field {
            tag: Tag::GPSLongitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![
                Rational::from((139, 1)),
                Rational::from((45, 1)),
                Rational::from((30, 1)),
            ]),
        },
    ];

    let mut writer = exif::experimental::Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut exif_cur = std::io::Cursor::new(Vec::new());
    writer.write(&mut exif_cur, true).unwrap();

    let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
    jpeg.set_exif(Some(exif_cur.into_inner().into()));
    let mut out = Vec::new();
    jpeg.encoder().write_to(&mut out).unwrap();
    out
}

fn make_grayscale_ricoh_jpeg(w: u16, h: u16, dt: &str) -> Vec<u8> {
    let luma: Vec<u8> = (0..(usize::from(w) * usize::from(h)))
        .map(|i| ((i * 3 + 40) % 256) as u8)
        .collect();
    let mut jpeg_bytes = Vec::new();
    let encoder = Encoder::new(&mut jpeg_bytes, 92);
    encoder.encode(&luma, w, h, ColorType::Luma).unwrap();

    let fields = vec![
        Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![1]),
        },
        Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"RICOH IMAGING COMPANY, LTD.".to_vec()]),
        },
        Field {
            tag: Tag::Model,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"RICOH GR IV Monochrome".to_vec()]),
        },
        Field {
            tag: Tag::DateTimeOriginal,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
        },
    ];
    let mut writer = exif::experimental::Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut exif_cur = std::io::Cursor::new(Vec::new());
    writer.write(&mut exif_cur, true).unwrap();

    let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
    jpeg.set_exif(Some(exif_cur.into_inner().into()));
    let mut out = Vec::new();
    jpeg.encoder().write_to(&mut out).unwrap();
    out
}

fn make_simple_rgb_jpeg(w: u16, h: u16, dt: &str) -> Vec<u8> {
    let rgb = vec![110u8; usize::from(w) * usize::from(h) * 3];
    let mut jpeg_bytes = Vec::new();
    let encoder = Encoder::new(&mut jpeg_bytes, 90);
    encoder.encode(&rgb, w, h, ColorType::Rgb).unwrap();

    let mut writer = exif::experimental::Writer::new();
    let dt_field = Field {
        tag: Tag::DateTimeOriginal,
        ifd_num: In::PRIMARY,
        value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
    };
    writer.push_field(&dt_field);
    let mut exif_cur = std::io::Cursor::new(Vec::new());
    writer.write(&mut exif_cur, true).unwrap();

    let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
    jpeg.set_exif(Some(exif_cur.into_inner().into()));
    let mut out = Vec::new();
    jpeg.encoder().write_to(&mut out).unwrap();
    out
}

fn make_minimal_fuji_raf(embedded_jpeg: &[u8]) -> Vec<u8> {
    let jpeg_offset: u32 = 0x90;
    let jpeg_length: u32 = embedded_jpeg.len() as u32;
    let mut raf = vec![0u8; jpeg_offset as usize];
    let magic = b"FUJIFILMCCD-RAW ";
    raf[0..magic.len()].copy_from_slice(magic);
    raf[0x54..0x58].copy_from_slice(&jpeg_offset.to_be_bytes());
    raf[0x58..0x5C].copy_from_slice(&jpeg_length.to_be_bytes());
    raf.extend_from_slice(embedded_jpeg);
    raf
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn test_presets() -> Vec<ExportPreset> {
    vec![
        ExportPreset {
            name: "social".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        },
        ExportPreset {
            name: "web".to_string(),
            format: ExportFormat::Webp,
            max_long_edge: 2560,
            quality: 90,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        },
    ]
}

fn key(k: &str) -> KeyEvent {
    KeyEvent {
        key: k.to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    }
}

#[test]
fn end_to_end_shoot_workflow_presets_idempotency_and_offline_usb() {
    let cache_dir = TempDir::new().unwrap();
    let cache_path = cache_dir.path().join("library_cache.json");

    let usb_dir = TempDir::new().unwrap();
    let usb_root = usb_dir.path().to_path_buf();
    let shoot_dir = usb_root.join("2026/2026-12-13");

    // 1. Portrait EXIF Orientation 6 Fuji JPEG + paired .RAF
    let dscf0001_jpg = make_portrait_exif_jpeg(120, 80, "2026:12:13 09:00:01");
    let dscf0001_raf = make_minimal_fuji_raf(&dscf0001_jpg);
    write_file(&shoot_dir.join("DSCF0001.JPG"), &dscf0001_jpg);
    write_file(&shoot_dir.join("DSCF0001.RAF"), &dscf0001_raf);

    // 2. Grayscale Ricoh GR IV Monochrome JPEG
    let ricoh_jpg = make_grayscale_ricoh_jpeg(96, 64, "2026:12:13 09:00:02");
    write_file(&shoot_dir.join("R0000001.JPG"), &ricoh_jpg);

    // 3. Another JPEG to reject
    let dscf0002_jpg = make_simple_rgb_jpeg(80, 60, "2026:12:13 09:00:03");
    write_file(&shoot_dir.join("DSCF0002.JPG"), &dscf0002_jpg);

    // 4. RAW-only .RAF to trash
    let dscf0003_raf = make_minimal_fuji_raf(&make_simple_rgb_jpeg(64, 48, "2026:12:13 09:00:04"));
    write_file(&shoot_dir.join("DSCF0003.RAF"), &dscf0003_raf);

    let roots = vec![LibraryRoot {
        name: "USB-2026".to_string(),
        path: usb_root.clone(),
        ingest_default: false,
    }];

    // Scan via scan_library: verify online counts (unhandled == 4) and no .iv.json created
    let online_states = scan_library(&roots, &cache_path);
    assert_eq!(online_states.len(), 1);
    assert_eq!(online_states[0].status, DriveStatus::Online);
    assert_eq!(online_states[0].shoots.len(), 1);
    assert_eq!(online_states[0].shoots[0].rel_path, "2026/2026-12-13");
    assert_eq!(online_states[0].shoots[0].counts.total, 4);
    assert_eq!(online_states[0].shoots[0].counts.unhandled, 4);
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());

    // Open shoot read-only -> .iv.json still absent
    let mut shoot = open_shoot(&shoot_dir).unwrap();
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());
    assert_eq!(shoot.photos.len(), 4);

    let idx_0001 = shoot
        .photos
        .iter()
        .position(|p| p.stem == "DSCF0001")
        .unwrap();
    let idx_ricoh = shoot
        .photos
        .iter()
        .position(|p| p.stem == "R0000001")
        .unwrap();
    let idx_0002 = shoot
        .photos
        .iter()
        .position(|p| p.stem == "DSCF0002")
        .unwrap();
    let idx_0003 = shoot
        .photos
        .iter()
        .position(|p| p.stem == "DSCF0003")
        .unwrap();

    // DSCF0001 is upright 80x120 (portrait aspect = 80 / 120)
    let decoded_0001 = decode_photo_file(&shoot_dir.join("DSCF0001.JPG")).unwrap();
    assert_eq!((decoded_0001.width, decoded_0001.height), (80, 120));
    let aspect_0001 = decoded_0001.width as f32 / decoded_0001.height as f32;
    let crop_4x5 = apply_aspect_preset(
        CropRect::full(),
        AspectPreset::Ratio4x5,
        true,
        aspect_0001,
        3.0,
    );

    shoot.set_mark(idx_0001, Mark::Keep);
    shoot.set_edit(
        idx_0001,
        EditParams {
            rotate_90: 0,
            straighten_deg: 3.0,
            crop: crop_4x5,
            aspect: AspectPreset::Ratio4x5,
            aspect_portrait: true,
            exposure_ev: 0.5,
            ..Default::default()
        },
    );
    shoot.set_mark(idx_ricoh, Mark::Keep);
    shoot.set_mark(idx_0002, Mark::Reject);
    shoot.set_mark(idx_0003, Mark::Trash);

    shoot.save_if_dirty().unwrap();
    assert!(shoot_dir.join(MANIFEST_FILENAME).is_file());
    let leftover_tmp: Vec<_> = std::fs::read_dir(&shoot_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftover_tmp.is_empty());

    // Execute with social (JPEG) + web (WebP) presets
    let presets = test_presets();
    let summary1 = execute_shoot(&mut shoot, &presets, None).unwrap();
    assert_eq!(summary1.moved, 4);
    assert_eq!(summary1.exported, 4);
    assert_eq!(summary1.skipped, 0);
    assert!(summary1.conflicts.is_empty());
    assert!(summary1.errors.is_empty());

    assert!(shoot_dir.join("selected/DSCF0001.JPG").is_file());
    assert!(shoot_dir.join("selected/DSCF0001.RAF").is_file());
    assert!(shoot_dir.join("selected/R0000001.JPG").is_file());
    assert!(shoot_dir.join("rejected/DSCF0002.JPG").is_file());
    assert!(shoot_dir.join("trash/DSCF0003.RAF").is_file());

    assert!(!shoot_dir.join("DSCF0001.JPG").exists());
    assert!(!shoot_dir.join("DSCF0001.RAF").exists());
    assert!(!shoot_dir.join("R0000001.JPG").exists());
    assert!(!shoot_dir.join("DSCF0002.JPG").exists());
    assert!(!shoot_dir.join("DSCF0003.RAF").exists());

    let exp_0001_jpg = shoot_dir.join("exported/social/DSCF0001.jpg");
    let exp_ricoh_jpg = shoot_dir.join("exported/social/R0000001.jpg");
    let exp_0001_webp = shoot_dir.join("exported/web/DSCF0001.webp");
    let exp_ricoh_webp = shoot_dir.join("exported/web/R0000001.webp");
    assert!(exp_0001_jpg.is_file());
    assert!(exp_ricoh_jpg.is_file());
    assert!(exp_0001_webp.is_file());
    assert!(exp_ricoh_webp.is_file());

    // Verify exported DSCF0001.jpg is upright (Orientation == 1), 4:5 portrait, and GPS stripped
    let exp_header = read_exif_header(&exp_0001_jpg);
    assert_eq!(exp_header.orientation, 1);
    assert_eq!(exp_header.summary.make.as_deref(), Some("FUJIFILM"));
    assert_eq!(exp_header.summary.model.as_deref(), Some("X-T5"));

    let raw_jpg = std::fs::read(&exp_0001_jpg).unwrap();
    let exif_parsed = Reader::new()
        .read_from_container(&mut std::io::Cursor::new(&raw_jpg))
        .unwrap();
    assert_eq!(
        exif_parsed
            .get_field(Tag::Orientation, In::PRIMARY)
            .and_then(|f| f.value.get_uint(0)),
        Some(1)
    );
    assert!(
        exif_parsed
            .get_field(Tag::GPSLatitude, In::PRIMARY)
            .is_none()
    );
    assert!(
        exif_parsed
            .get_field(Tag::GPSLongitude, In::PRIMARY)
            .is_none()
    );
    assert!(
        exif_parsed
            .get_field(Tag::GPSLatitudeRef, In::PRIMARY)
            .is_none()
    );
    assert!(
        exif_parsed
            .get_field(Tag::GPSLongitudeRef, In::PRIMARY)
            .is_none()
    );
    assert!(
        exif_parsed
            .get_field(Tag::GPSInfoIFDPointer, In::PRIMARY)
            .is_none()
    );

    let decoded_exp_jpg = decode_photo_file(&exp_0001_jpg).unwrap();
    assert!(decoded_exp_jpg.height > decoded_exp_jpg.width);
    let exp_ratio = decoded_exp_jpg.width as f32 / decoded_exp_jpg.height as f32;
    assert!(
        (exp_ratio - 0.8).abs() < 0.05,
        "expected ~4:5, got {exp_ratio}"
    );

    // Verify R0000001.webp decodes cleanly
    let webp_bytes = std::fs::read(&exp_ricoh_webp).unwrap();
    let (webp_rgba, ww, wh) = zenwebp::oneshot::decode_rgba(&webp_bytes).unwrap();
    assert_eq!((ww, wh), (96, 64));
    assert_eq!(webp_rgba.len(), 96 * 64 * 4);

    // Run execute_shoot a second time -> idempotent (moved == 0, exported == 0, skipped == 4)
    let summary2 = execute_shoot(&mut shoot, &presets, None).unwrap();
    assert_eq!(summary2.moved, 0);
    assert_eq!(summary2.exported, 0);
    assert_eq!(summary2.skipped, 4);
    assert_eq!(summary2.removed_exports, 0);
    assert!(summary2.conflicts.is_empty());
    assert!(summary2.errors.is_empty());

    // Refresh online cache with post-execute counts, then simulate unmounting USB drive
    let updated_online = scan_library(&roots, &cache_path);
    assert_eq!(updated_online[0].shoots[0].counts.kept, 2);
    assert_eq!(updated_online[0].shoots[0].counts.rejected, 1);
    assert_eq!(updated_online[0].shoots[0].counts.trashed, 1);
    assert_eq!(updated_online[0].shoots[0].counts.unhandled, 0);

    drop(usb_dir);
    assert!(!usb_root.exists());

    let offline_states = scan_library(&roots, &cache_path);
    assert_eq!(offline_states.len(), 1);
    assert_eq!(offline_states[0].status, DriveStatus::Offline);
    assert_eq!(offline_states[0].shoots.len(), 1);
    assert_eq!(offline_states[0].shoots[0].counts.total, 4);
    assert_eq!(offline_states[0].shoots[0].counts.kept, 2);
    assert_eq!(offline_states[0].shoots[0].counts.rejected, 1);
    assert_eq!(offline_states[0].shoots[0].counts.trashed, 1);
    assert_eq!(offline_states[0].shoots[0].counts.unhandled, 0);
}

#[test]
fn headless_iv_app_drives_vi_culling_edits_execute_and_flush() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("drive2026");
    let shoot_dir = root.join("2026/2026-12-13");
    let cache_path = dir.path().join("cache/library_cache.json");

    let img_a = make_portrait_exif_jpeg(64, 48, "2026:12:13 10:00:01");
    let img_b = make_grayscale_ricoh_jpeg(64, 48, "2026:12:13 10:00:02");
    write_file(&shoot_dir.join("DSCF0001.JPG"), &img_a);
    write_file(
        &shoot_dir.join("DSCF0001.RAF"),
        &make_minimal_fuji_raf(&img_a),
    );
    write_file(&shoot_dir.join("R0000001.JPG"), &img_b);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "2026".to_string(),
            path: root.clone(),
            ingest_default: false,
        }],
        presets: test_presets(),
        ..Default::default()
    };

    // Launch in library mode: sidebar visible, online drive discovered, no manifest created yet
    let mut app = IvApp::new_headless(None, cfg.clone(), None, cache_path.clone());
    assert!(app.sidebar_open());
    assert_eq!(app.drives().len(), 1);
    assert_eq!(app.drives()[0].status, DriveStatus::Online);
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());

    // Open shoot via :open <path> command mode
    app.handle_key_event(key(":"));
    assert_eq!(app.mode(), Mode::Command);
    let open_cmd = format!("open {}", shoot_dir.display());
    for ch in open_cmd.chars() {
        app.handle_key_event(key(&ch.to_string()));
    }
    app.handle_key_event(key("Enter"));
    assert_eq!(app.mode(), Mode::Normal);
    assert!(app.shoot().is_some());
    assert_eq!(app.active_photo().unwrap().stem, "DSCF0001");
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());

    // Mark first photo Keep ('a') -> auto-advances to R0000001; go back ('h'), edit directly, and test Crop mode ('c')
    app.handle_key_event(key("a"));
    assert_eq!(app.active_photo().unwrap().stem, "R0000001");
    app.handle_key_event(key("x"));
    app.handle_key_event(key("h"));
    assert_eq!(app.active_photo().unwrap().stem, "DSCF0001");

    // Direct Normal-mode edits work without entering a mode
    app.handle_key_event(key("r")); // rotate 90° CW
    app.handle_key_event(key("+")); // +0.1 EV
    app.handle_key_event(key("]")); // +0.5° straighten

    // Enter Crop mode ('c'), cycle aspect to Original, exit via Escape
    app.handle_key_event(key("c"));
    assert_eq!(app.mode(), Mode::Crop);
    app.handle_key_event(key("c")); // aspect Original
    app.handle_key_event(key("Escape"));
    assert_eq!(app.mode(), Mode::Normal);

    let p0 = app.active_photo().unwrap();
    assert_eq!(p0.mark, Mark::Keep);
    assert_eq!(p0.edit.rotate_90, 1);
    assert!((p0.edit.exposure_ev - 0.1).abs() < 1e-4);
    assert!((p0.edit.straighten_deg - 0.5).abs() < 1e-4);
    assert_eq!(p0.edit.aspect, AspectPreset::Original);

    // Flush dirty manifest cleanly
    app.flush_if_dirty();
    assert!(shoot_dir.join(MANIFEST_FILENAME).is_file());

    // Toggle grid view ('v') and filter (<leader>fk)
    app.handle_key_event(key("v"));
    assert!(app.grid_view());
    app.handle_key_event(key(" "));
    app.handle_key_event(key("f"));
    app.handle_key_event(key("k"));
    assert_eq!(app.filter(), Filter::Kept);

    // Execute via <leader>x and wait for background completion
    app.handle_key_event(key(" "));
    app.handle_key_event(key("x"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.execute_in_flight() {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for execute");
        std::thread::sleep(Duration::from_millis(10));
    }

    let summary = app.last_execute_summary().unwrap();
    assert_eq!(summary.moved, 2);
    assert_eq!(summary.exported, 2);
    assert!(shoot_dir.join("selected/DSCF0001.JPG").is_file());
    assert!(shoot_dir.join("selected/DSCF0001.RAF").is_file());
    assert!(shoot_dir.join("rejected/R0000001.JPG").is_file());
    assert!(shoot_dir.join("exported/social/DSCF0001.jpg").is_file());
    assert!(shoot_dir.join("exported/web/DSCF0001.webp").is_file());
    let _: PathBuf = shoot_dir;
}

#[test]
fn headless_iv_app_sidebar_tree_navigation_offline_notice_and_fuzzy_jump() {
    let tmp = TempDir::new().unwrap();
    let cache_path = tmp.path().join("library_cache.json");

    let online_root = tmp.path().join("online_lib");
    let shoot_2020 = online_root.join("2020/2020-05-01");
    let shoot_lofoten = online_root.join("2026/2026-12-22-lofoten");
    write_file(
        &shoot_2020.join("A.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2020:05:01 10:00:00"),
    );
    write_file(
        &shoot_lofoten.join("B.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2026:12:22 10:00:00"),
    );

    // Populate cache for an offline archive drive, then remove the folder to simulate disconnect.
    let offline_root = tmp.path().join("archive_offline");
    let shoot_2019 = offline_root.join("2019/2019-08-01-alps");
    write_file(
        &shoot_2019.join("C.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2019:08:01 10:00:00"),
    );

    let cfg = Config {
        library_roots: vec![
            LibraryRoot {
                name: "MainLib".into(),
                path: online_root.clone(),
                ingest_default: false,
            },
            LibraryRoot {
                name: "ArchiveOffline".into(),
                path: offline_root.clone(),
                ingest_default: false,
            },
        ],
        ..Default::default()
    };

    // Prime library_cache.json while both roots are mounted, then disconnect ArchiveOffline.
    let _ = scan_library(&cfg.library_roots, &cache_path);
    std::fs::remove_dir_all(&offline_root).unwrap();

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    let ctx = egui::Context::default();
    let collect_texts = |app: &mut IvApp| -> String {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| app.show_ui(ui),
        );
        let texts = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" | ");
        out.textures_delta.clear();
        texts
    };

    // Initial state: online root expanded 1 level (2020/, 2026/), offline root collapsed.
    let initial = collect_texts(&mut app);
    assert!(initial.contains("MainLib"), "initial={initial}");
    assert!(initial.contains("2020/"), "initial={initial}");
    assert!(initial.contains("2026/"), "initial={initial}");
    assert!(initial.contains("ArchiveOffline"), "initial={initial}");
    assert!(initial.contains("[offline]"), "initial={initial}");
    assert!(!initial.contains("2026-12-22-lofoten"), "initial={initial}");
    assert!(!initial.contains("2019/"), "initial={initial}");

    // Vi navigation: j -> 2020/, j -> 2026/, l -> expand 2026/, l -> select leaf, Enter -> open.
    app.handle_key_event(key("j"));
    app.handle_key_event(key("j"));
    app.handle_key_event(key("l"));
    app.handle_key_event(key("l"));
    assert_eq!(app.sidebar_selected_path(), Some(shoot_lofoten.as_path()));
    app.handle_key_event(key("Enter"));
    assert_eq!(app.active_photo().unwrap().stem, "B");
    assert!(!app.sidebar_open());

    // Fuzzy jump '/' -> "2019" -> Enter jumps to offline shoot and shows read-only notice.
    app.handle_key_event(key("/"));
    for ch in ["2", "0", "1", "9"] {
        app.handle_key_event(key(ch));
    }
    app.handle_key_event(key("Enter"));
    let notice = app
        .offline_shoot_notice()
        .expect("offline shoot notice should be shown");
    assert_eq!(notice.drive_name, "ArchiveOffline");
    assert_eq!(notice.abs_path, shoot_2019);

    let offline_view = collect_texts(&mut app);
    assert!(
        offline_view.contains("OFFLINE SHOOT"),
        "offline_view={offline_view}"
    );
    assert!(
        offline_view.contains("ArchiveOffline"),
        "offline_view={offline_view}"
    );

    // Fuzzy jump back to online shoot using slug.
    app.handle_key_event(key("/"));
    for ch in ["l", "o", "f"] {
        app.handle_key_event(key(ch));
    }
    app.handle_key_event(key("Enter"));
    assert!(app.offline_shoot_notice().is_none());
    assert_eq!(app.active_photo().unwrap().stem, "B");
}

#[test]
fn headless_iv_app_offline_cache_browsing_filters_readonly_guards_and_cache_wipe() {
    use iv::shoot::offline_cache::{load_offline_shoot, photo_preview_filename, shoot_cache_id};

    let tmp = TempDir::new().unwrap();
    let cache_path = tmp.path().join("library_cache.json");
    let drive_root = tmp.path().join("travel_ssd");
    let shoot_dir = drive_root.join("2026/2026-12-22-trip");

    write_file(
        &shoot_dir.join("KEEP.JPG"),
        &make_simple_rgb_jpeg(64, 48, "2026:12:22 09:00:00"),
    );
    write_file(
        &shoot_dir.join("REJ.JPG"),
        &make_simple_rgb_jpeg(64, 48, "2026:12:22 09:05:00"),
    );
    write_file(
        &shoot_dir.join("RAW.RAF"),
        &make_minimal_fuji_raf(&make_simple_rgb_jpeg(48, 36, "2026:12:22 09:10:00")),
    );

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "TravelSSD".into(),
            path: drive_root.clone(),
            ingest_default: false,
        }],
        ..Default::default()
    };

    let _ = scan_library(&cfg.library_roots, &cache_path);
    let mut app = IvApp::new_headless(
        Some(shoot_dir.clone()),
        cfg.clone(),
        None,
        cache_path.clone(),
    );
    assert!(!app.is_offline_read_only());

    // Passive caching generated WebP previews for all 3 photos (including RAW-only).
    let cache_dir = app.offline_cache_dir().to_path_buf();
    let previews_dir = cache_dir
        .join("shoots")
        .join(shoot_cache_id(&shoot_dir))
        .join("previews");
    let keep_webp = previews_dir.join(photo_preview_filename("keep"));
    assert!(keep_webp.is_file());
    assert!(previews_dir.join(photo_preview_filename("rej")).is_file());
    assert!(previews_dir.join(photo_preview_filename("raw")).is_file());

    let webp_bytes_before = std::fs::read(&keep_webp).unwrap();
    let webp_mtime_before = std::fs::metadata(&keep_webp).unwrap().modified().unwrap();

    // Mark KEEP (+0.8 EV) and REJ (Reject), flush manifest -> metadata synced WITHOUT re-encoding WebP.
    let idx_keep = app
        .shoot()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.stem == "KEEP")
        .unwrap();
    app.apply_widget(iv::ui::session::WidgetEvent::GridClickPhoto(idx_keep));
    app.apply_action(iv::ui::keymap::Action::AdjustExposure(0.8));
    app.apply_action(iv::ui::keymap::Action::SetMark(Mark::Keep));
    let idx_rej = app
        .shoot()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.stem == "REJ")
        .unwrap();
    app.apply_widget(iv::ui::session::WidgetEvent::GridClickPhoto(idx_rej));
    app.apply_action(iv::ui::keymap::Action::SetMark(Mark::Reject));
    app.flush_if_dirty();

    assert_eq!(std::fs::read(&keep_webp).unwrap(), webp_bytes_before);
    assert_eq!(
        std::fs::metadata(&keep_webp).unwrap().modified().unwrap(),
        webp_mtime_before
    );
    drop(app);

    // Disconnect TravelSSD and reopen iv in library mode.
    std::fs::remove_dir_all(&drive_root).unwrap();
    let mut offline_app = IvApp::new_headless(None, cfg, None, cache_path);

    let ctx = egui::Context::default();
    let collect_texts = |app: &mut IvApp| -> String {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 640.0),
                )),
                ..Default::default()
            },
            |ui| app.show_ui(ui),
        );
        let texts = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" | ");
        out.textures_delta.clear();
        texts
    };

    // Jump to the offline shoot via '/' fuzzy jump.
    offline_app.handle_key_event(key("/"));
    for ch in ["t", "r", "i", "p"] {
        offline_app.handle_key_event(key(ch));
    }
    offline_app.handle_key_event(key("Enter"));

    assert!(offline_app.is_offline_read_only());
    assert!(offline_app.offline_shoot_notice().is_none());
    assert_eq!(offline_app.shoot().unwrap().photos.len(), 3);

    // Render single + grid views with offline banner.
    let single_texts = collect_texts(&mut offline_app);
    assert!(
        single_texts.contains("OFFLINE (READ-ONLY)"),
        "single_texts={single_texts}"
    );
    assert!(
        single_texts.contains("TravelSSD"),
        "single_texts={single_texts}"
    );
    offline_app.handle_key_event(key("v"));
    let _ = collect_texts(&mut offline_app);
    offline_app.handle_key_event(key("v"));

    // All 5 filters work offline; KEEP retains +0.8 EV cached edit.
    offline_app.apply_action(iv::ui::keymap::Action::SetFilter(Filter::Kept));
    let kept = offline_app.active_photo().unwrap();
    assert_eq!(kept.stem, "KEEP");
    assert!((kept.edit.exposure_ev - 0.8).abs() < 1e-4);
    offline_app.apply_action(iv::ui::keymap::Action::SetFilter(Filter::Rejected));
    assert_eq!(offline_app.active_photo().unwrap().stem, "REJ");
    offline_app.apply_action(iv::ui::keymap::Action::SetFilter(Filter::Unhandled));
    assert_eq!(offline_app.active_photo().unwrap().stem, "RAW");
    offline_app.apply_action(iv::ui::keymap::Action::SetFilter(Filter::Trash));
    assert!(offline_app.active_photo().is_none());
    offline_app.apply_action(iv::ui::keymap::Action::SetFilter(Filter::Kept));

    // Mutating operations are blocked cleanly offline and never write .iv.json.
    offline_app.handle_key_event(key("x"));
    offline_app.handle_key_event(key("+"));
    offline_app.handle_key_event(key("c"));
    offline_app.handle_key_event(key(" "));
    offline_app.handle_key_event(key("x"));
    offline_app.flush_if_dirty();
    assert_eq!(offline_app.mode(), Mode::Normal);
    assert_eq!(offline_app.active_photo().unwrap().mark, Mark::Keep);
    assert!((offline_app.active_photo().unwrap().edit.exposure_ev - 0.8).abs() < 1e-4);
    assert!(!drive_root.exists());

    // Delete the entire offline cache directory; reopening shows uncached placeholder cleanly.
    std::fs::remove_dir_all(&cache_dir).unwrap();
    assert!(load_offline_shoot(&cache_dir, &shoot_dir).is_none());
    offline_app.handle_key_event(key("/"));
    for ch in ["t", "r", "i", "p"] {
        offline_app.handle_key_event(key(ch));
    }
    offline_app.handle_key_event(key("Enter"));
    assert!(!offline_app.is_offline_read_only());
    let notice = offline_app
        .offline_shoot_notice()
        .expect("uncached placeholder notice expected");
    assert_eq!(notice.drive_name, "TravelSSD");
    let placeholder_texts = collect_texts(&mut offline_app);
    assert!(
        placeholder_texts.contains(":cache-drive"),
        "placeholder_texts={placeholder_texts}"
    );
}

#[test]
fn headless_iv_app_cache_drive_non_eviction_online_prune_and_cache_prune() {
    use iv::shoot::offline_cache::{CachePruneMode, load_offline_shoot};
    use iv::ui::keymap::Action;

    let tmp = TempDir::new().unwrap();
    let cache_path = tmp.path().join("library_cache.json");

    let drive_a = tmp.path().join("drive_a");
    let a1 = drive_a.join("2025/2025-05-01");
    let a2 = drive_a.join("2025/2025-05-02");
    write_file(
        &a1.join("A1.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2025:05:01 10:00:00"),
    );
    write_file(
        &a2.join("A2.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2025:05:02 10:00:00"),
    );

    let drive_b = tmp.path().join("drive_b");
    let b1 = drive_b.join("2026/2026-06-01");
    let b2 = drive_b.join("2026/2026-06-02");
    write_file(
        &b1.join("B1.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2026:06:01 10:00:00"),
    );
    write_file(
        &b1.join("B2.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2026:06:01 10:05:00"),
    );
    write_file(
        &b2.join("B3.JPG"),
        &make_simple_rgb_jpeg(32, 24, "2026:06:02 10:00:00"),
    );

    let cfg = Config {
        library_roots: vec![
            LibraryRoot {
                name: "DriveA".into(),
                path: drive_a.clone(),
                ingest_default: false,
            },
            LibraryRoot {
                name: "DriveB".into(),
                path: drive_b.clone(),
                ingest_default: false,
            },
        ],
        ..Default::default()
    };

    let wait_cache = |app: &mut IvApp| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.drive_cache_in_flight() && Instant::now() < deadline {
            app.poll_background();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.drive_cache_in_flight(), "drive cache timed out");
    };

    let wait_scan = |app: &mut IvApp| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.library_scanning() && Instant::now() < deadline {
            app.poll_background();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.library_scanning(), "library scan timed out");
    };

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    let cache_dir = app.offline_cache_dir().to_path_buf();

    // Startup must NOT auto-crawl newly mounted drives.
    assert!(load_offline_shoot(&cache_dir, &a1).is_none());
    assert!(load_offline_shoot(&cache_dir, &b1).is_none());

    // :cache-drive DriveA indexes both shoots on DriveA.
    app.apply_action(Action::CacheDrive(Some("DriveA".into())));
    wait_cache(&mut app);
    assert!(load_offline_shoot(&cache_dir, &a1).is_some());
    assert!(load_offline_shoot(&cache_dir, &a2).is_some());
    assert!(
        app.status_message().unwrap_or("").contains("DriveA"),
        "status={:?}",
        app.status_message()
    );

    // Disconnect DriveA and cache DriveB -> DriveA MUST remain cached (no LRU eviction).
    std::fs::remove_dir_all(&drive_a).unwrap();
    app.apply_action(Action::CacheDrive(Some("DriveB".into())));
    wait_cache(&mut app);
    assert!(load_offline_shoot(&cache_dir, &a1).is_some());
    assert!(load_offline_shoot(&cache_dir, &a2).is_some());
    assert!(load_offline_shoot(&cache_dir, &b1).is_some());
    assert!(load_offline_shoot(&cache_dir, &b2).is_some());

    // Delete B2.JPG and entire b2 shoot on online DriveB, then :reload -> auto-prunes DriveB only.
    std::fs::remove_file(b1.join("B2.JPG")).unwrap();
    std::fs::remove_dir_all(&b2).unwrap();
    app.apply_action(Action::Reload);
    wait_scan(&mut app);
    assert!(load_offline_shoot(&cache_dir, &a1).is_some());
    assert!(load_offline_shoot(&cache_dir, &a2).is_some());
    assert!(load_offline_shoot(&cache_dir, &b2).is_none());
    assert_eq!(load_offline_shoot(&cache_dir, &b1).unwrap().photos.len(), 1);

    // :cache-prune all reclaims everything with clear summary status.
    app.apply_action(Action::CachePrune(CachePruneMode::All));
    assert!(!cache_dir.exists());
    assert!(
        app.status_message()
            .unwrap_or("")
            .contains("Cleared offline cache"),
        "status={:?}",
        app.status_message()
    );
}

#[test]
fn headless_iv_app_non_blocking_execute_switch_busy_refusal_and_hud_summary() {
    use iv::ui::keymap::Action;
    use iv::ui::session::WidgetEvent;

    let dir = TempDir::new().unwrap();
    let lib = dir.path().join("lib");
    let shoot_a = lib.join("2026/shoot-a");
    let shoot_b = lib.join("2026/shoot-b");
    std::fs::create_dir_all(&shoot_a).unwrap();
    std::fs::create_dir_all(&shoot_b).unwrap();
    std::fs::write(
        shoot_a.join("A1.JPG"),
        make_simple_rgb_jpeg(32, 24, "2026:12:22 10:00:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_b.join("B1.JPG"),
        make_simple_rgb_jpeg(32, 24, "2026:12:22 10:05:00"),
    )
    .unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let mut app = IvApp::new_headless(Some(shoot_a.clone()), cfg, None, cache_path);
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::Execute);

    // Immediately switch to shoot-b non-blockingly and queue :execute on shoot-b too.
    app.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_b.clone()));
    assert_eq!(app.shoot().unwrap().root, shoot_b);
    app.apply_action(Action::SetMark(Mark::Reject));
    app.apply_action(Action::Execute);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && app.job_summaries().len() == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for execute jobs (summaries={:?})",
            app.job_summaries()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(shoot_a.join("selected/A1.JPG").is_file());
    assert!(shoot_b.join("rejected/B1.JPG").is_file());
    assert_eq!(app.job_summaries().len(), 2);

    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
}

#[test]
fn execute_moves_companion_sidecars_and_leaves_unrelated_files() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    std::fs::write(
        root.join("DSCF0001.JPG"),
        make_simple_rgb_jpeg(48, 32, "2026:12:22 10:00:00"),
    )
    .unwrap();
    std::fs::write(root.join("DSCF0001.RAF"), b"RAW-1").unwrap();
    std::fs::write(root.join("DSCF0001.xmp"), b"stem-xmp").unwrap();
    std::fs::write(root.join("DSCF0001.RAF.gcd"), b"greycard").unwrap();
    std::fs::write(root.join("DSCF0001_01.RAF.xmp"), b"dt-dup").unwrap();
    std::fs::write(root.join("notes.txt"), b"unrelated").unwrap();
    std::fs::write(root.join("DSCF0002.xmp"), b"orphan-sidecar").unwrap();

    let presets = test_presets();
    let mut shoot = open_shoot(root).unwrap();
    shoot.set_mark(0, Mark::Keep);

    let summary = execute_shoot(&mut shoot, &presets, None).unwrap();
    assert_eq!(summary.moved, 1);
    assert_eq!(summary.exported, 2);
    assert!(summary.conflicts.is_empty());
    assert!(summary.errors.is_empty());

    for name in [
        "DSCF0001.JPG",
        "DSCF0001.RAF",
        "DSCF0001.xmp",
        "DSCF0001.RAF.gcd",
        "DSCF0001_01.RAF.xmp",
    ] {
        assert!(root.join("selected").join(name).is_file(), "missing {name}");
        assert!(!root.join(name).exists(), "stray {name}");
    }
    assert!(root.join("exported/social/DSCF0001.jpg").is_file());
    assert!(root.join("exported/web/DSCF0001.webp").is_file());
    assert!(root.join("notes.txt").is_file());
    assert!(root.join("DSCF0002.xmp").is_file());
}

#[test]
fn headless_iv_app_browses_delivered_and_exported_read_only_galleries() {
    use iv::ui::keymap::{Action, GalleryTarget};

    let dir = TempDir::new().unwrap();
    let lib = dir.path().join("lib");
    let shoot_dir = lib.join("2025/2025-08-02-wedding");
    std::fs::create_dir_all(shoot_dir.join("delivered/edited-by-juliana/HIGHRES")).unwrap();
    std::fs::create_dir_all(shoot_dir.join("delivered/edited-by-juliana/lowres")).unwrap();
    std::fs::write(
        shoot_dir.join("OWN_01.JPG"),
        make_simple_rgb_jpeg(32, 24, "2025:08:02 10:00:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("delivered/edited-by-juliana/HIGHRES/001.JPG"),
        make_simple_rgb_jpeg(32, 24, "2025:08:02 12:00:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("delivered/edited-by-juliana/HIGHRES/002.JPG"),
        make_simple_rgb_jpeg(32, 24, "2025:08:02 12:01:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("delivered/edited-by-juliana/HIGHRES/gallery.zip"),
        b"ZIP",
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("delivered/edited-by-juliana/lowres/001.JPG"),
        make_simple_rgb_jpeg(16, 12, "2025:08:02 12:00:00"),
    )
    .unwrap();

    let cache_path = dir.path().join("library_cache.json");
    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: false,
        }],
        presets: test_presets(),
        ..Default::default()
    };

    // Library scanner discovers ONLY the parent Shoot (never delivered/...).
    let drives = scan_library(&cfg.library_roots, &cache_path);
    assert_eq!(drives[0].shoots.len(), 1);
    assert_eq!(drives[0].shoots[0].rel_path, "2025/2025-08-02-wedding");
    assert_eq!(drives[0].shoots[0].counts.total, 1);

    // Opening and browsing a fresh shoot's delivered gallery writes ZERO .iv.json.
    let mut app = IvApp::new_headless(Some(shoot_dir.clone()), cfg, None, cache_path);
    assert_eq!(app.galleries().len(), 2);
    assert!(app.active_gallery_rel_path().is_none());

    app.handle_key_event(key(" "));
    app.handle_key_event(key("g"));
    assert_eq!(
        app.active_gallery_rel_path(),
        Some("delivered/edited-by-juliana/HIGHRES")
    );
    assert!(app.is_view_read_only());
    app.apply_action(Action::MoveNext(1));
    assert_eq!(app.active_photo().unwrap().key, "002.jpg");
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::EnterCrop);
    app.apply_action(Action::AdjustExposure(0.5));
    app.flush_if_dirty();
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());

    // Render frame with gallery bar visible, grid, and histogram open.
    app.apply_action(Action::ToggleHistogram);
    app.apply_action(Action::ToggleGrid);
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    app.apply_action(Action::ToggleGrid);

    // Switch back to Shoot, mark Keep, execute -> newly exported galleries appear immediately.
    app.apply_action(Action::SwitchGallery(GalleryTarget::Shoot));
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::Execute);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && app.galleries().len() == 4 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for execute gallery refresh (galleries={:?})",
            app.galleries()
                .iter()
                .map(|g| &g.rel_path)
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let rels: Vec<&str> = app
        .galleries()
        .iter()
        .map(|g| g.rel_path.as_str())
        .collect();
    assert_eq!(
        rels,
        vec![
            "delivered/edited-by-juliana/HIGHRES",
            "delivered/edited-by-juliana/lowres",
            "exported/social",
            "exported/web",
        ]
    );

    // Remembered position inside HIGHRES is still 002.jpg.
    app.apply_action(Action::SwitchGallery(GalleryTarget::Named(
        "HIGHRES".into(),
    )));
    assert_eq!(app.active_photo().unwrap().key, "002.jpg");
}

#[test]
fn headless_iv_app_opens_delivered_only_shoot_and_direct_gallery_path() {
    use iv::ui::keymap::{Action, GalleryTarget};

    let dir = TempDir::new().unwrap();
    let lib = dir.path().join("lib");
    let del_shoot = lib.join("2026/2026-06-01-collab");
    let highres = del_shoot.join("delivered/edited-by-anna/HIGHRES");
    std::fs::create_dir_all(&highres).unwrap();
    std::fs::write(
        highres.join("001.JPG"),
        make_simple_rgb_jpeg(24, 16, "2026:06:01 10:00:00"),
    )
    .unwrap();
    std::fs::write(
        highres.join("002.JPG"),
        make_simple_rgb_jpeg(24, 16, "2026:06:01 10:05:00"),
    )
    .unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: false,
        }],
        ..Default::default()
    };

    // Delivered-only shoot is discovered by scan_library and auto-opens first delivered gallery.
    let drives = scan_library(&cfg.library_roots, &cache_path);
    assert_eq!(drives[0].shoots.len(), 1);
    assert_eq!(drives[0].shoots[0].rel_path, "2026/2026-06-01-collab");

    let app_auto = IvApp::new_headless(
        Some(del_shoot.clone()),
        cfg.clone(),
        None,
        cache_path.clone(),
    );
    assert_eq!(
        app_auto.active_gallery_rel_path(),
        Some("delivered/edited-by-anna/HIGHRES")
    );
    assert_eq!(app_auto.active_photo().unwrap().key, "001.jpg");

    // Opening a specific file inside delivered/ resolves to parent Shoot and selects that file.
    let target_file = highres.join("002.JPG");
    let mut app_direct = IvApp::new_headless(Some(target_file), cfg, None, cache_path);
    assert_eq!(app_direct.shoot().unwrap().root, del_shoot);
    assert_eq!(
        app_direct.active_gallery_rel_path(),
        Some("delivered/edited-by-anna/HIGHRES")
    );
    assert_eq!(app_direct.active_photo().unwrap().key, "002.jpg");
    assert!(!del_shoot.join(MANIFEST_FILENAME).exists());

    app_direct.apply_action(Action::SwitchGallery(GalleryTarget::Shoot));
    assert!(app_direct.active_gallery_rel_path().is_none());
}

#[test]
fn headless_iv_app_creates_edits_exports_caches_and_deletes_photo_variants() {
    use iv::shoot::manifest::{MANIFEST_VERSION_VARIANTS, load_manifest};
    use iv::shoot::offline_cache::load_offline_shoot;
    use iv::ui::keymap::{Action, VariantAction};

    let dir = TempDir::new().unwrap();
    let lib = dir.path().join("lib");
    let shoot_dir = lib.join("2026/2026-12-30-variants");
    std::fs::create_dir_all(&shoot_dir).unwrap();
    std::fs::write(
        shoot_dir.join("A.JPG"),
        make_simple_rgb_jpeg(64, 48, "2026:12:30 10:00:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("B.JPG"),
        make_simple_rgb_jpeg(64, 48, "2026:12:30 10:05:00"),
    )
    .unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: false,
        }],
        presets: test_presets(),
        ..Default::default()
    };

    let mut app = IvApp::new_headless(Some(shoot_dir.clone()), cfg, None, cache_path);
    // Edit Primary A, create duplicated variant (<leader>vd) and original variant (<leader>vo).
    app.apply_action(Action::AdjustExposure(0.4));
    app.handle_key_event(key(" "));
    app.handle_key_event(key("v"));
    app.handle_key_event(key("d"));
    assert_eq!(app.active_photo().unwrap().variant_id, Some(1));
    assert!((app.active_photo().unwrap().edit.exposure_ev - 0.4).abs() < 1e-4);
    app.apply_action(Action::SetAspect(AspectPreset::Ratio1x1));

    app.handle_key_event(key(" "));
    app.handle_key_event(key("v"));
    app.handle_key_event(key("o"));
    assert_eq!(app.active_photo().unwrap().variant_id, Some(2));
    assert!(app.active_photo().unwrap().edit.is_identity());
    app.apply_action(Action::SetAspect(AspectPreset::Ratio16x9));

    assert_eq!(app.shoot().unwrap().photos.len(), 4);
    assert_eq!(app.shoot().unwrap().counts().total, 2);

    // Render Grid and Status Bar cleanly with variants.
    app.apply_action(Action::ToggleGrid);
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    app.apply_action(Action::ToggleGrid);

    // Jump to Primary A, mark Keep -> shared mark across all siblings, auto-advances to B.
    app.apply_action(Action::JumpFirst);
    app.apply_action(Action::SetMark(Mark::Keep));
    assert_eq!(app.active_photo().unwrap().stem, "B");
    assert!(
        app.shoot().unwrap().photos[..3]
            .iter()
            .all(|p| p.mark == Mark::Keep)
    );

    // Execute -> moves A.JPG once, exports A, A_01, A_02 for both presets (6 exports), writes v2 manifest.
    app.apply_action(Action::Execute);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && !app.job_summaries().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for execute");
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(shoot_dir.join("selected/A.JPG").is_file());
    for stem in ["A", "A_01", "A_02"] {
        assert!(
            shoot_dir
                .join(format!("exported/social/{stem}.jpg"))
                .is_file()
        );
        assert!(
            shoot_dir
                .join(format!("exported/web/{stem}.webp"))
                .is_file()
        );
    }
    let manifest = load_manifest(&shoot_dir).unwrap().unwrap();
    assert_eq!(manifest.version, MANIFEST_VERSION_VARIANTS);

    // Offline cache preserves all 3 items with distinct edits.
    let offline = load_offline_shoot(app.offline_cache_dir(), &shoot_dir).unwrap();
    assert_eq!(offline.photos.len(), 4);
    assert_eq!(offline.photos[1].edit.aspect, AspectPreset::Ratio1x1);
    assert_eq!(offline.photos[2].edit.aspect, AspectPreset::Ratio16x9);

    // Primary delete is refused; deleting _01 (<leader>vx) cleans A_01 exports on next execute.
    app.apply_action(Action::JumpFirst);
    app.apply_action(Action::Variant(VariantAction::Delete));
    assert_eq!(app.shoot().unwrap().photos.len(), 4);

    app.apply_action(Action::MoveNext(1));
    app.handle_key_event(key(" "));
    app.handle_key_event(key("v"));
    app.handle_key_event(key("x"));
    assert_eq!(app.shoot().unwrap().photos.len(), 3);

    app.apply_action(Action::Execute);
    let deadline2 = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && app.job_summaries().len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "timed out waiting for cleanup execute"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(shoot_dir.join("exported/social/A.jpg").is_file());
    assert!(!shoot_dir.join("exported/social/A_01.jpg").exists());
    assert!(!shoot_dir.join("exported/web/A_01.webp").exists());
    assert!(shoot_dir.join("exported/social/A_02.jpg").is_file());
}

#[test]
fn headless_iv_app_undo_redo_across_marks_edits_variants_and_execute_boundary() {
    use iv::ui::keymap::Action;

    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    let shoot_dir = lib.join("2026/2026-12-30");
    std::fs::create_dir_all(&shoot_dir).unwrap();
    std::fs::write(
        shoot_dir.join("A.JPG"),
        make_simple_rgb_jpeg(64, 48, "2026:12:30 10:00:00"),
    )
    .unwrap();
    std::fs::write(
        shoot_dir.join("B.JPG"),
        make_simple_rgb_jpeg(64, 48, "2026:12:30 10:05:00"),
    )
    .unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib,
            ingest_default: false,
        }],
        presets: test_presets(),
        ..Default::default()
    };

    let ctrl_key = |k: &str| KeyEvent {
        key: k.to_string(),
        ctrl: true,
        shift: false,
        alt: false,
    };
    let ctrl_shift_key = |k: &str| KeyEvent {
        key: k.to_string(),
        ctrl: true,
        shift: true,
        alt: false,
    };
    let shift_key = |k: &str| KeyEvent {
        key: k.to_string(),
        ctrl: false,
        shift: true,
        alt: false,
    };

    let mut app = IvApp::new_headless(Some(shoot_dir.clone()), cfg, None, cache_path);
    assert!(!app.can_undo());
    assert!(!app.can_redo());

    // Mark Keep with 'a', undo with 'u', redo with 'C-r', unmark with 'U', undo 'C-z', redo 'C-S-z'.
    app.handle_key_event(key("a"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Keep);
    assert!(app.can_undo());

    app.handle_key_event(key("u"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Unmarked);
    assert!(app.can_redo());

    app.handle_key_event(ctrl_key("r"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Keep);

    app.handle_key_event(shift_key("U"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Unmarked);

    app.handle_key_event(ctrl_key("z"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Keep);

    app.handle_key_event(ctrl_shift_key("z"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Unmarked);

    // Edit in Crop mode: C-z and C-S-z undo/redo while staying in Crop mode.
    app.handle_key_event(key("c"));
    assert_eq!(app.mode(), Mode::Crop);
    app.handle_key_event(key("+"));
    assert!((app.active_photo().unwrap().edit.exposure_ev - 0.1).abs() < 1e-4);
    app.handle_key_event(ctrl_key("z"));
    assert_eq!(app.mode(), Mode::Crop);
    assert!((app.active_photo().unwrap().edit.exposure_ev - 0.0).abs() < 1e-4);
    app.handle_key_event(ctrl_shift_key("z"));
    assert_eq!(app.mode(), Mode::Crop);
    assert!((app.active_photo().unwrap().edit.exposure_ev - 0.1).abs() < 1e-4);
    app.handle_key_event(key("Escape"));
    assert_eq!(app.mode(), Mode::Normal);

    // Variant create & delete via commands, then :undo 2 and :redo 2.
    app.apply_action(iv::ui::keymap::parse_command(":variant duplicate").unwrap());
    assert_eq!(app.shoot().unwrap().photos.len(), 3);
    app.apply_action(iv::ui::keymap::parse_command(":variant delete").unwrap());
    assert_eq!(app.shoot().unwrap().photos.len(), 2);

    app.apply_action(iv::ui::keymap::parse_command(":undo 2").unwrap());
    assert_eq!(app.shoot().unwrap().photos.len(), 2);
    assert_eq!(app.active_photo().unwrap().stem, "A");

    app.apply_action(iv::ui::keymap::parse_command(":redo 1").unwrap());
    assert_eq!(app.shoot().unwrap().photos.len(), 3);

    // History survives flushing .iv.json, and undo re-dirties the manifest.
    app.apply_action(Action::JumpFirst);
    app.handle_key_event(key("a"));
    app.flush_if_dirty();
    assert!(!app.shoot().unwrap().manifest_dirty);
    assert!(app.can_undo());
    app.handle_key_event(key("u"));
    assert!(app.shoot().unwrap().manifest_dirty);
    app.handle_key_event(ctrl_key("r"));
    assert_eq!(app.shoot().unwrap().photos[0].mark, Mark::Keep);

    // Executing the shoot is a hard boundary clearing undo & redo history.
    app.apply_action(Action::Execute);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && !app.job_summaries().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for execute");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.can_undo());
    assert!(!app.can_redo());
    assert!(shoot_dir.join("selected/A.JPG").is_file());
}
