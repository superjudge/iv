use std::path::Path;
use std::time::{Duration, Instant};

use exif::{Field, In, Tag, Value};
use img_parts::ImageEXIF;
use img_parts::jpeg::Jpeg;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use tempfile::TempDir;

use iv::config::{Config, LibraryRoot};
use iv::shoot::manifest::MANIFEST_FILENAME;
use iv::ui::IvApp;
use iv::ui::keymap::{KeyEvent, Mode};
use iv::ui::session::WidgetEvent;

fn make_exif_jpeg(w: u16, h: u16, dt: &str) -> Vec<u8> {
    let rgb = vec![110u8; usize::from(w) * usize::from(h) * 3];
    let mut jpeg_bytes = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg_bytes, 90);
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder.encode(&rgb, w, h, ColorType::Rgb).unwrap();

    if dt.is_empty() {
        return jpeg_bytes;
    }

    let field = Field {
        tag: Tag::DateTimeOriginal,
        ifd_num: In::PRIMARY,
        value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
    };
    let mut writer = exif::experimental::Writer::new();
    writer.push_field(&field);
    let mut tiff = std::io::Cursor::new(Vec::new());
    writer.write(&mut tiff, true).unwrap();

    let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
    jpeg.set_exif(Some(tiff.into_inner().into()));
    jpeg.encoder().bytes().to_vec()
}

fn make_minimal_fuji_raf(embedded_jpeg: &[u8]) -> Vec<u8> {
    let jpeg_offset = 0x100u32;
    let mut raf = vec![0u8; jpeg_offset as usize + embedded_jpeg.len()];
    raf[..15].copy_from_slice(b"FUJIFILMCCD-RAW");
    raf[0x54..0x58].copy_from_slice(&jpeg_offset.to_be_bytes());
    raf[0x58..0x5C].copy_from_slice(&(embedded_jpeg.len() as u32).to_be_bytes());
    raf[jpeg_offset as usize..].copy_from_slice(embedded_jpeg);
    raf
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn key(k: &str) -> KeyEvent {
    KeyEvent {
        key: k.to_string(),
        ctrl: false,
        alt: false,
        shift: false,
    }
}

#[test]
fn headless_iv_app_ingests_dcim_card_with_collision_and_opens_result_shoot() {
    let dir = TempDir::new().unwrap();
    let card = dir.path().join("SD_CARD");
    let lib_archive = dir.path().join("archive");
    let lib_current = dir.path().join("current");
    std::fs::create_dir_all(&lib_archive).unwrap();
    std::fs::create_dir_all(&lib_current).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let jpg_1 = make_exif_jpeg(16, 16, "2026:12:22 08:15:00");
    let raf_1 = make_minimal_fuji_raf(&jpg_1);
    let jpg_2 = make_exif_jpeg(24, 16, "2026:12:22 09:30:00");
    let jpg_no_exif = make_exif_jpeg(16, 16, "");

    write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_1);
    write_file(&card.join("DCIM/100_FUJI/DSCF0001.RAF"), &raf_1);
    write_file(&card.join("DCIM/101_FUJI/DSCF0001.JPG"), &jpg_2);
    write_file(&card.join("DCIM/100_FUJI/NOEXIF.JPG"), &jpg_no_exif);
    write_file(&card.join("DCIM/100_FUJI/CLIP01.MOV"), b"video-bytes");

    let cfg = Config {
        library_roots: vec![
            LibraryRoot {
                name: "Archive".to_string(),
                path: lib_archive,
                ingest_default: false,
            },
            LibraryRoot {
                name: "Current".to_string(),
                path: lib_current.clone(),
                ingest_default: true,
            },
        ],
        ..Default::default()
    };

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);

    // Trigger :ingest <card> via Vi Command Mode
    app.handle_key_event(key(":"));
    assert_eq!(app.mode(), Mode::Command);
    let cmd = format!("ingest {}", card.display());
    for ch in cmd.chars() {
        app.handle_key_event(key(&ch.to_string()));
    }
    app.handle_key_event(key("Enter"));
    assert_eq!(app.mode(), Mode::Normal);
    assert!(app.ingest_open());

    // Render one frame to confirm UI draws cleanly with video warning and plan.
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();

    let state = app.ingest_state().unwrap();
    assert_eq!(state.selected_root().unwrap().name, "Current");
    let scan = state.scan.as_ref().unwrap();
    assert_eq!(scan.video_count, 1);
    assert_eq!(scan.items.len(), 3);

    let plan = state.plan.as_ref().unwrap();
    assert!(plan.is_executable());
    assert_eq!(plan.renames.len(), 1);
    assert_eq!(plan.renames[0].resolved_stem, "DSCF0001_2");
    assert_eq!(plan.mtime_fallback_count, 1);

    // Open dry-run plan modal via widget event, render, and confirm execution.
    app.apply_widget(WidgetEvent::IngestOpenPlanModal);
    assert!(app.ingest_state().unwrap().plan_modal_open);
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();

    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.ingest_state().is_some_and(|s| s.executing) && Instant::now() < deadline {
        app.poll_background();
        std::thread::sleep(Duration::from_millis(10));
    }

    let summary = app
        .ingest_state()
        .unwrap()
        .last_summary
        .clone()
        .expect("expected ingest completion summary");
    assert!(summary.errors.is_empty());
    assert_eq!(summary.items_copied, 3);
    assert_eq!(summary.files_copied, 4);
    assert_eq!(summary.renamed, 1);

    // Verify source card remained strictly untouched and video was not copied.
    let shoot_dir = lib_current.join("2026/2026-12-22");
    assert_eq!(
        std::fs::read(shoot_dir.join("DSCF0001.JPG")).unwrap(),
        jpg_1
    );
    assert_eq!(
        std::fs::read(shoot_dir.join("DSCF0001.RAF")).unwrap(),
        raf_1
    );
    assert_eq!(
        std::fs::read(shoot_dir.join("DSCF0001_2.JPG")).unwrap(),
        jpg_2
    );
    assert!(!shoot_dir.join("CLIP01.MOV").exists());
    assert!(!shoot_dir.join(MANIFEST_FILENAME).exists());
    assert!(!card.join(MANIFEST_FILENAME).exists());
    assert!(card.join("DCIM/100_FUJI/CLIP01.MOV").exists());

    // Open the ingested shoot directly from the completion summary.
    app.apply_widget(WidgetEvent::IngestOpenResultShoot(shoot_dir.clone()));
    assert!(!app.ingest_open());
    assert_eq!(app.shoot().unwrap().root, shoot_dir);
    assert_eq!(app.shoot().unwrap().photos.len(), 3);
}
