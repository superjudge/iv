use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate, TimeZone};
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
    let noexif_path = card.join("DCIM/100_FUJI/NOEXIF.JPG");
    write_file(&noexif_path, &jpg_no_exif);
    let fixed_mtime: std::time::SystemTime = Local
        .from_local_datetime(
            &NaiveDate::from_ymd_opt(2026, 12, 22)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
        )
        .earliest()
        .unwrap()
        .into();
    std::fs::File::options()
        .write(true)
        .open(&noexif_path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(fixed_mtime))
        .unwrap();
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

#[test]
fn headless_iv_app_pre_culls_edits_skips_trash_writes_lazy_manifest_and_guards_discard() {
    use iv::model::{FolderSlot, Mark};
    use iv::shoot::manifest::load_manifest;
    use iv::ui::command::Action;

    let dir = TempDir::new().unwrap();
    let card = dir.path().join("SD_CARD");
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    // Day 1: 3 JPEGs + 1 RAW-only
    write_file(
        &card.join("DCIM/100_FUJI/IMG1.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 08:00:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/IMG2.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 08:01:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/IMG3.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 08:02:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/IMG4.RAF"),
        &make_minimal_fuji_raf(&make_exif_jpeg(16, 16, "2026:12:20 08:03:00")),
    );

    // Day 2: 2 JPEGs (marks only -> must NOT write .iv.json)
    write_file(
        &card.join("DCIM/100_FUJI/DAY2_1.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:21 09:00:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/DAY2_2.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:21 09:01:00"),
    );

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".to_string(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    app.open_ingest(Some(card.clone()));

    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();

    // IMG1: edit exposure +0.5 EV, rotate CW, mark Keep (auto-advances to IMG2).
    assert_eq!(app.active_photo().unwrap().stem, "IMG1");
    app.apply_action(Action::EnterCrop);
    assert_eq!(app.mode(), Mode::Crop);
    app.apply_action(Action::AdjustExposure(0.5));
    app.apply_action(Action::RotateCw);
    app.apply_action(Action::SetMark(Mark::Keep));

    // IMG2: mark Reject (auto-advances to IMG3).
    assert_eq!(app.active_photo().unwrap().stem, "IMG2");
    app.apply_action(Action::SetMark(Mark::Reject));

    // IMG3: edit exposure (must be discarded!) and mark Trash (auto-advances to IMG4).
    assert_eq!(app.active_photo().unwrap().stem, "IMG3");
    app.apply_action(Action::AdjustExposure(1.5));
    app.apply_action(Action::SetMark(Mark::Trash));

    // IMG4 (RAW-only): verify Crop blocked, mark Keep (auto-advances to DAY2_1).
    assert_eq!(app.active_photo().unwrap().stem, "IMG4");
    app.apply_action(Action::EnterCrop);
    assert_eq!(app.mode(), Mode::Normal);
    app.apply_action(Action::SetMark(Mark::Keep));

    // DAY2_1: Keep (no edit). DAY2_2: Trash.
    assert_eq!(app.active_photo().unwrap().stem, "DAY2_1");
    app.apply_action(Action::SetMark(Mark::Keep));
    assert_eq!(app.active_photo().unwrap().stem, "DAY2_2");
    app.apply_action(Action::SetMark(Mark::Trash));

    // Leaving Ingest with un-executed marks/edits triggers discard modal; Escape cancels cleanly.
    app.apply_widget(WidgetEvent::IngestClose);
    assert!(app.ingest_state().unwrap().pending_discard.is_some());
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    app.apply_action(Action::ExitToNormal);
    assert!(app.ingest_state().unwrap().pending_discard.is_none());
    assert!(app.ingest_open());

    // Execute triggers replan with drafts and opens modal.
    app.apply_action(Action::Execute);
    assert!(app.ingest_state().unwrap().plan_modal_open);
    let plan = app.ingest_state().unwrap().plan.as_ref().unwrap();
    assert_eq!(plan.trash_skipped_count, 2);
    assert_eq!(plan.total_files_to_copy, 4);
    assert!(plan.shoots[0].will_write_manifest);
    assert!(!plan.shoots[1].will_write_manifest);

    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.ingest_state().is_some_and(|s| s.executing) && Instant::now() < deadline {
        app.poll_background();
        std::thread::sleep(Duration::from_millis(10));
    }

    let summary = app.ingest_state().unwrap().last_summary.clone().unwrap();
    assert!(summary.errors.is_empty());
    assert_eq!(summary.files_copied, 4);
    assert_eq!(summary.trash_skipped, 2);
    assert_eq!(summary.manifests_written, 1);

    let day1 = lib.join("2026/2026-12-20");
    assert!(day1.join("selected/IMG1.JPG").exists());
    assert!(day1.join("rejected/IMG2.JPG").exists());
    assert!(!day1.join("IMG3.JPG").exists());
    assert!(day1.join("selected/IMG4.RAF").exists());
    let m1 = load_manifest(&day1).unwrap().unwrap();
    assert_eq!(m1.photos.len(), 1);
    assert_eq!(m1.photos["img1"].edit.exposure_ev, 0.5);
    assert_eq!(m1.photos["img1"].edit.rotate_90, 1);
    assert_eq!(
        m1.photos["img1"].last_executed_folder,
        Some(FolderSlot::Selected)
    );
    assert!(!m1.photos.contains_key("img3"));

    let day2 = lib.join("2026/2026-12-21");
    assert!(day2.join("selected/DAY2_1.JPG").exists());
    assert!(!day2.join("DAY2_2.JPG").exists());
    assert!(!day2.join(MANIFEST_FILENAME).exists());

    // Source card remains strictly untouched.
    assert!(!card.join(MANIFEST_FILENAME).exists());
    assert!(card.join("DCIM/100_FUJI/IMG3.JPG").exists());

    // Clean completion cleared unexecuted dirty state -> opening Day 1 proceeds without discard prompt.
    app.apply_widget(WidgetEvent::IngestOpenResultShoot(day1.clone()));
    assert!(!app.ingest_open());
    assert_eq!(app.shoot().unwrap().root, day1);
    let img1 = app
        .shoot()
        .unwrap()
        .photos
        .iter()
        .find(|p| p.stem == "IMG1")
        .unwrap();
    assert_eq!(img1.mark, Mark::Keep);
    assert_eq!(img1.edit.exposure_ev, 0.5);
}

#[test]
fn headless_iv_app_reinsert_dedup_counter_rollover_reveal_and_cleared_cache_fallback() {
    use iv::ingest::history::{
        IngestDisposition, ingest_history_path_for_cache, load_ingest_history,
    };
    use iv::model::Mark;
    use iv::ui::command::Action;

    let dir = TempDir::new().unwrap();
    let card = dir.path().join("SD_CARD");
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("cache/library_cache.json");
    let history_path = ingest_history_path_for_cache(&cache_path);

    let img1 = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
    let img2 = make_exif_jpeg(16, 16, "2026:12:22 08:01:00");
    let img3 = make_exif_jpeg(16, 16, "2026:12:22 08:02:00");
    let img4 = make_exif_jpeg(16, 16, "2026:12:22 08:03:00");

    write_file(&card.join("DCIM/100_FUJI/IMG1.JPG"), &img1);
    write_file(&card.join("DCIM/100_FUJI/IMG2.JPG"), &img2);
    write_file(&card.join("DCIM/100_FUJI/IMG3.JPG"), &img3);
    write_file(&card.join("DCIM/100_FUJI/IMG4.JPG"), &img4);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".to_string(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let wait_exec = |app: &mut IvApp| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.ingest_state().is_some_and(|s| s.executing) && Instant::now() < deadline {
            app.poll_background();
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // Session 1: Keep IMG1, Reject IMG2, Trash IMG3, leave IMG4 Unmarked.
    let mut app = IvApp::new_headless(None, cfg.clone(), None, cache_path.clone());
    app.open_ingest(Some(card.clone()));
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::SetMark(Mark::Reject));
    app.apply_action(Action::SetMark(Mark::Trash));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    wait_exec(&mut app);

    let summary1 = app.ingest_state().unwrap().last_summary.clone().unwrap();
    assert!(summary1.errors.is_empty());
    assert_eq!(summary1.files_copied, 3);
    assert_eq!(summary1.trash_skipped, 1);
    assert!(history_path.exists());
    let hist1 = load_ingest_history(&history_path);
    assert_eq!(hist1.entries.len(), 4);
    assert_eq!(
        hist1
            .entries
            .values()
            .filter(|e| e.disposition == IngestDisposition::SkippedTrash)
            .count(),
        1
    );

    // Add 2 new photos: IMG5 and a counter-rollover IMG1 with DISTINCT content.
    let img5 = make_exif_jpeg(16, 16, "2026:12:22 09:00:00");
    let img1_rollover = make_exif_jpeg(32, 16, "2026:12:22 09:01:00");
    write_file(&card.join("DCIM/100_FUJI/IMG5.JPG"), &img5);
    write_file(&card.join("DCIM/101_FUJI/IMG1.JPG"), &img1_rollover);

    // Session 2: re-open unformatted card -> only 2 new photos shown by default!
    let mut app2 = IvApp::new_headless(None, cfg.clone(), None, cache_path.clone());
    app2.open_ingest(Some(card.clone()));
    let state2 = app2.ingest_state().unwrap();
    assert_eq!(state2.handled_count(), 4);
    assert_eq!(state2.plan.as_ref().unwrap().excluded_handled_count, 4);
    assert_eq!(state2.plan.as_ref().unwrap().total_items_to_copy, 2);
    assert_eq!(state2.plan.as_ref().unwrap().renames.len(), 1);
    assert_eq!(
        state2.plan.as_ref().unwrap().renames[0].resolved_stem,
        "IMG1_2"
    );

    // Reveal handled items, verify IMG3 is Mark::Trash, re-mark IMG3 as Keep and execute!
    app2.apply_widget(WidgetEvent::IngestToggleShowHandled);
    let idx_img3 = app2
        .ingest_state()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.stem == "IMG3")
        .unwrap();
    assert_eq!(
        app2.ingest_state().unwrap().photos[idx_img3].mark,
        Mark::Trash
    );
    app2.apply_widget(WidgetEvent::GridClickPhoto(idx_img3));
    app2.apply_action(Action::SetMark(Mark::Keep));
    app2.apply_action(Action::Execute);
    app2.apply_widget(WidgetEvent::IngestConfirmExecute);
    wait_exec(&mut app2);

    let shoot_dir = lib.join("2026/2026-12-22");
    assert!(shoot_dir.join("selected/IMG1.JPG").exists());
    assert!(shoot_dir.join("selected/IMG3.JPG").exists());
    assert!(shoot_dir.join("rejected/IMG2.JPG").exists());
    assert!(shoot_dir.join("IMG4.JPG").exists());
    assert!(shoot_dir.join("IMG5.JPG").exists());
    assert!(shoot_dir.join("IMG1_2.JPG").exists());
    assert_eq!(
        std::fs::read(shoot_dir.join("IMG1_2.JPG")).unwrap(),
        img1_rollover
    );

    // Session 3: wipe ingest_history.json completely and add a rollover IMG2 colliding with rejected/IMG2.JPG.
    std::fs::remove_file(&history_path).unwrap();
    let img2_rollover = make_exif_jpeg(40, 16, "2026:12:22 10:00:00");
    write_file(&card.join("DCIM/102_FUJI/IMG2.JPG"), &img2_rollover);

    let mut app3 = IvApp::new_headless(None, cfg, None, cache_path);
    app3.open_ingest(Some(card));
    let plan3 = app3.ingest_state().unwrap().plan.as_ref().unwrap();
    // On-disk 4-slot check recognizes all 6 existing photos (including IMG1_2.JPG!) as already_present!
    assert_eq!(plan3.excluded_handled_count, 0);
    assert_eq!(plan3.already_present_count, 6);
    assert_eq!(plan3.total_items_to_copy, 1);
    assert_eq!(plan3.renames.len(), 1);
    assert_eq!(plan3.renames[0].resolved_stem, "IMG2_2");
}

#[test]
fn headless_iv_app_mixed_day_batch_selection_named_shoot_and_incremental_merge() {
    use iv::model::Mark;
    use iv::shoot::manifest::load_manifest;
    use iv::ui::command::Action;

    let dir = TempDir::new().unwrap();
    let card = dir.path().join("SD_CARD");
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("cache/library_cache.json");

    // Mixed 2-day card: Dec 20 has private + 2 trip frames (1 missed in batch 1); Dec 21 has trip + private.
    write_file(
        &card.join("DCIM/100_FUJI/PRIV_1.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 07:00:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/TRIP_1.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 08:00:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/TRIP_2.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:20 08:30:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/TRIP_3.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:21 09:00:00"),
    );
    write_file(
        &card.join("DCIM/100_FUJI/PRIV_2.JPG"),
        &make_exif_jpeg(16, 16, "2026:12:21 10:00:00"),
    );

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".to_string(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let wait_exec = |app: &mut IvApp| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.ingest_state().is_some_and(|s| s.executing) && Instant::now() < deadline {
            app.poll_background();
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    app.open_ingest(Some(card));

    // Render once so Named Shoot controls & grid selection code paths are exercised.
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();

    // Batch 1: select TRIP_1 (index 1) and TRIP_3 (index 3), edit TRIP_1 (+0.5 EV), mark Keep,
    // ingest as Named Shoot "lofoten".
    app.apply_action(Action::MoveNext(1)); // TRIP_1
    assert_eq!(app.active_photo().unwrap().stem, "TRIP_1");
    app.handle_key_event(key("m"));
    app.apply_action(Action::AdjustExposure(0.5));
    app.apply_action(Action::SetMark(Mark::Keep)); // auto-advances to TRIP_2
    app.apply_action(Action::MoveNext(1)); // TRIP_3
    assert_eq!(app.active_photo().unwrap().stem, "TRIP_3");
    app.handle_key_event(key("m"));
    app.apply_action(Action::SetIngestNamedShoot(Some("lofoten".into())));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    wait_exec(&mut app);

    let named_dir = lib.join("2026/2026-12-20-lofoten");
    assert!(named_dir.join("selected/TRIP_1.JPG").exists());
    assert!(named_dir.join("TRIP_3.JPG").exists());
    assert!(!named_dir.join("PRIV_1.JPG").exists());
    assert!(!named_dir.join("TRIP_2.JPG").exists());
    assert!(!named_dir.join("PRIV_2.JPG").exists());
    let m1 = load_manifest(&named_dir).unwrap().unwrap();
    assert_eq!(m1.photos["trip_1"].edit.exposure_ev, 0.5);

    // Completed batch items drop out immediately leaving PRIV_1, TRIP_2, PRIV_2, and slug resets.
    assert_eq!(app.ingest_state().unwrap().selected_count(), 0);
    assert_eq!(app.ingest_state().unwrap().handled_count(), 2);
    assert_eq!(
        app.ingest_state().unwrap().target_mode,
        iv::ingest::plan::IngestTargetMode::ByDate
    );
    assert!(app.ingest_state().unwrap().slug_input.is_empty());

    // Batch 2: select missed frame TRIP_2, edit (-0.25 EV), mark Keep, merge into SAME Named Shoot!
    let idx_trip2 = app
        .ingest_state()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.stem == "TRIP_2")
        .unwrap();
    app.apply_widget(WidgetEvent::GridClickPhoto(idx_trip2));
    app.handle_key_event(key("m"));
    app.apply_action(Action::AdjustExposure(-0.25));
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::SetIngestNamedShoot(Some("lofoten".into())));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    wait_exec(&mut app);

    assert!(named_dir.join("selected/TRIP_2.JPG").exists());
    let m2 = load_manifest(&named_dir).unwrap().unwrap();
    assert_eq!(m2.photos["trip_1"].edit.exposure_ev, 0.5);
    assert_eq!(m2.photos["trip_2"].edit.exposure_ev, -0.25);

    // Batch 3: switch back to By Date with zero selection -> remaining PRIV_1 & PRIV_2 land in date shoots.
    app.apply_action(Action::SetIngestNamedShoot(None));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    wait_exec(&mut app);

    assert!(lib.join("2026/2026-12-20/PRIV_1.JPG").exists());
    assert!(lib.join("2026/2026-12-21/PRIV_2.JPG").exists());
    assert!(!lib.join("2026/2026-12-20").join(MANIFEST_FILENAME).exists());
    assert!(!lib.join("2026/2026-12-21").join(MANIFEST_FILENAME).exists());
}

#[test]
fn headless_iv_app_auto_detects_dcim_sources_activates_and_handles_disconnect() {
    let dir = TempDir::new().unwrap();
    let card = dir.path().join("FUJI_SD");
    let plain_mount = dir.path().join("DATA_DISK");
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&plain_mount).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let jpg_1 = make_exif_jpeg(16, 16, "2026:12:22 10:00:00");
    let raf_1 = make_minimal_fuji_raf(&jpg_1);
    write_file(&card.join("DCIM/100_FUJI/IMG1.JPG"), &jpg_1);
    write_file(&card.join("DCIM/100_FUJI/IMG1.RAF"), &raf_1);
    write_file(&card.join("DCIM/100_FUJI/CLIP.MOV"), b"video");
    write_file(&plain_mount.join("readme.txt"), b"not a camera card");

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".to_string(),
            path: lib,
            ingest_default: true,
        }],
        ..Default::default()
    };

    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    app.set_ingest_source_candidates(vec![plain_mount.clone(), card.clone()]);

    let detected = app.detected_sources();
    assert_eq!(detected.len(), 1);
    assert_eq!(detected[0].label, "FUJI_SD");
    assert_eq!(detected[0].root_path, card);
    assert_eq!(detected[0].photo_count, 1);
    assert_eq!(detected[0].video_count, 1);

    // Render sidebar with the detected source visible and focused.
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    let texts: String = out
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ");
    out.textures_delta.clear();
    assert!(texts.contains("SOURCES"), "texts={texts}");
    assert!(texts.contains("FUJI_SD"), "texts={texts}");
    assert!(texts.contains("1 +V"), "texts={texts}");

    // Jump to the top sidebar row (FUJI_SD under SOURCES) and press Enter to open it in Ingest.
    app.handle_key_event(key("g"));
    app.handle_key_event(key("g"));
    app.handle_key_event(key("Enter"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.ingest_state().is_some_and(|s| s.scanning) && Instant::now() < deadline {
        app.poll_background();
        std::thread::sleep(Duration::from_millis(10));
    }
    let ing = app.ingest_state().expect("ingest view should open");
    assert_eq!(ing.source_path.as_deref(), Some(card.as_path()));
    assert_eq!(ing.photos.len(), 1);
    assert_eq!(ing.scan.as_ref().unwrap().video_count, 1);

    // Close Ingest, simulate disconnecting the card, focus sidebar, press 'r' to refresh.
    app.apply_widget(WidgetEvent::IngestClose);
    assert!(app.ingest_state().is_none());
    std::fs::remove_dir_all(&card).unwrap();

    app.handle_key_event(key("s"));
    app.handle_key_event(key("r"));
    assert!(app.detected_sources().is_empty());

    // Rendering again after disconnect must not panic or show stale source.
    let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    let texts2: String = out2
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ");
    out2.textures_delta.clear();
    assert!(!texts2.contains("FUJI_SD"), "texts2={texts2}");
}

#[test]
fn headless_iv_app_ingest_passively_caches_offline_previews_for_disconnected_root() {
    use iv::model::Mark;
    use iv::ui::keymap::Action;

    let dir = TempDir::new().unwrap();
    let card = dir.path().join("CARD");
    let external_root = dir.path().join("external_2026");
    std::fs::create_dir_all(&external_root).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let jpg = make_exif_jpeg(64, 48, "2026:12:22 11:00:00");
    let raf = make_minimal_fuji_raf(&make_exif_jpeg(48, 36, "2026:12:22 11:05:00"));
    write_file(&card.join("DCIM/100_FUJI/KEEP_ME.JPG"), &jpg);
    write_file(&card.join("DCIM/100_FUJI/RAW_ONLY.RAF"), &raf);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "External2026".into(),
            path: external_root.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let mut app = IvApp::new_headless(None, cfg.clone(), None, cache_path.clone());
    app.open_ingest(Some(card));

    // Pre-cull KEEP_ME (+0.5 EV, Keep), leave RAW_ONLY unhandled, then execute ingest.
    let idx_keep = app
        .ingest_state()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.stem == "KEEP_ME")
        .unwrap();
    app.apply_widget(WidgetEvent::GridClickPhoto(idx_keep));
    app.apply_action(Action::AdjustExposure(0.5));
    app.apply_action(Action::SetMark(Mark::Keep));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.ingest_state().is_some_and(|s| s.executing) && Instant::now() < deadline {
        app.poll_background();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        app.ingest_state().is_some_and(|s| s.last_summary.is_some()),
        "ingest summary should appear right when copy finishes"
    );
    assert!(
        external_root
            .join("2026/2026-12-22/selected/KEEP_ME.JPG")
            .is_file()
    );
    assert!(external_root.join("2026/2026-12-22/RAW_ONLY.RAF").is_file());
    let cache_deadline = Instant::now() + Duration::from_secs(5);
    while app.has_active_background_jobs() && Instant::now() < cache_deadline {
        app.poll_background();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !app.has_active_background_jobs(),
        "post-ingest offline cache job timed out"
    );
    drop(app);

    // Wait nothing — immediately disconnect External2026 without ever opening the shoot online.
    std::fs::remove_dir_all(&external_root).unwrap();
    let mut offline_app = IvApp::new_headless(None, cfg, None, cache_path);

    // Jump straight to the ingested shoot offline.
    offline_app.handle_key_event(key("/"));
    for ch in ["2", "0", "2", "6", "-", "1", "2", "-", "2", "2"] {
        offline_app.handle_key_event(key(ch));
    }
    offline_app.handle_key_event(key("Enter"));

    assert!(offline_app.is_offline_read_only());
    let shoot = offline_app.shoot().expect("ingested shoot cached offline");
    assert_eq!(shoot.photos.len(), 2);
    let kept = shoot.photos.iter().find(|p| p.stem == "KEEP_ME").unwrap();
    assert_eq!(kept.mark, Mark::Keep);
    assert!((kept.edit.exposure_ev - 0.5).abs() < 1e-4);
    assert!(kept.jpeg_path.is_some());
    let raw = shoot.photos.iter().find(|p| p.stem == "RAW_ONLY").unwrap();
    assert!(raw.jpeg_path.is_none());
    assert!(raw.raw_path.is_some());
}

#[test]
fn headless_iv_app_fifo_multi_batch_ingest_hud_continue_browsing_and_decoupled_cache() {
    use iv::ui::keymap::Action;

    let dir = TempDir::new().unwrap();
    let card = dir.path().join("CARD");
    let lib = dir.path().join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let jpg_a = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
    let jpg_b = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
    let jpg_c = make_exif_jpeg(16, 16, "2026:12:22 10:00:00");
    let jpg_d = make_exif_jpeg(16, 16, "2026:12:22 11:00:00");
    write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_a);
    write_file(&card.join("DCIM/101_FUJI/DSCF0001.JPG"), &jpg_b);
    write_file(&card.join("DCIM/100_FUJI/DSCF0002.JPG"), &jpg_c);
    write_file(&card.join("DCIM/100_FUJI/DSCF0003.JPG"), &jpg_d);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };
    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    app.open_ingest(Some(card));
    assert_eq!(app.ingest_state().unwrap().photos.len(), 4);

    // Queue batch 1 (DCIM/100_FUJI/DSCF0001.JPG) -> hides immediately, leaves 3 remaining.
    let idx_1 = app
        .ingest_state()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.key == "dcim/100_fuji/dscf0001")
        .unwrap();
    app.apply_widget(WidgetEvent::GridClickPhoto(idx_1));
    app.handle_key_event(key("m"));
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    assert_eq!(app.ingest_state().unwrap().selected_count(), 0);
    assert_eq!(
        app.ingest_state().unwrap().target_mode,
        iv::ingest::plan::IngestTargetMode::ByDate
    );

    // Queue batch 2 immediately (DCIM/101_FUJI/DSCF0001.JPG) -> reservation sees _2 rename!
    let idx_2 = app
        .ingest_state()
        .unwrap()
        .photos
        .iter()
        .position(|p| p.key == "dcim/101_fuji/dscf0001")
        .unwrap();
    app.apply_widget(WidgetEvent::GridClickPhoto(idx_2));
    app.handle_key_event(key("m"));
    app.apply_action(Action::Execute);
    let plan2 = app
        .ingest_state()
        .unwrap()
        .plan
        .as_ref()
        .expect("batch 2 plan");
    assert_eq!(plan2.renames.len(), 1);
    assert_eq!(plan2.renames[0].resolved_stem, "DSCF0001_2");
    app.apply_widget(WidgetEvent::IngestConfirmExecute);

    // Wait for all queued ingest + decoupled cache jobs to finish and drain their events.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        let has_cache_summary = app.job_summaries().iter().any(|c| {
            matches!(
                c.payload,
                iv::ui::session::JobSummaryPayload::OfflineCacheShoots { .. }
            )
        });
        if !app.has_active_background_jobs() && app.job_summaries().len() >= 2 && has_cache_summary
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ingest and decoupled cache jobs (summaries={:?})",
            app.job_summaries()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let shoot_dir = lib.join("2026/2026-12-22");
    assert_eq!(
        std::fs::read(shoot_dir.join("DSCF0001.JPG")).unwrap(),
        jpg_a
    );
    assert_eq!(
        std::fs::read(shoot_dir.join("DSCF0001_2.JPG")).unwrap(),
        jpg_b
    );

    // Stacked HUD summaries render cleanly, and Esc dismisses them.
    assert!(app.job_summaries().len() >= 2);
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    app.apply_action(Action::ExitToNormal);
    assert!(app.job_summaries().is_empty());
}

#[test]
fn headless_iv_app_ingest_undo_redo_and_enqueue_boundary() {
    use iv::model::Mark;
    use iv::ui::keymap::Action;

    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("CARD");
    let lib = dir.path().join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let jpg_a = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
    let jpg_b = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
    write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_a);
    write_file(&card.join("DCIM/100_FUJI/DSCF0002.JPG"), &jpg_b);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib,
            ingest_default: true,
        }],
        ..Default::default()
    };
    let mut app = IvApp::new_headless(None, cfg, None, cache_path);
    app.open_ingest(Some(card));
    assert_eq!(app.ingest_state().unwrap().photos.len(), 2);
    assert!(!app.can_undo());

    let ctrl_r = KeyEvent {
        key: "r".to_string(),
        ctrl: true,
        shift: false,
        alt: false,
    };

    // Pre-ingest edit & mark support undo/redo via u and C-r.
    app.handle_key_event(key("+"));
    app.handle_key_event(key("a"));
    assert!(app.can_undo());
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Keep);
    assert!((app.ingest_state().unwrap().photos[0].edit.exposure_ev - 0.1).abs() < 1e-4);

    app.handle_key_event(key("u"));
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Unmarked);
    app.handle_key_event(key("u"));
    assert!((app.ingest_state().unwrap().photos[0].edit.exposure_ev - 0.0).abs() < 1e-4);
    assert!(app.can_redo());

    app.handle_key_event(ctrl_r.clone());
    app.handle_key_event(ctrl_r);
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Keep);
    assert!((app.ingest_state().unwrap().photos[0].edit.exposure_ev - 0.1).abs() < 1e-4);

    // Enqueuing an ingest batch is a hard boundary clearing ingest undo/redo history.
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    assert!(!app.can_undo());
    assert!(!app.can_redo());

    // Drain background ingest + cache jobs cleanly before tempdir drop.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && !app.job_summaries().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for ingest");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn headless_iv_app_mtp_ingest_dual_storage_gvfs_retry_previews_exif_and_fifo_copy() {
    use std::sync::Arc;

    use iv::ingest::detect::IngestSourceKind;
    use iv::ingest::mtp::{
        MockMtpBackend, MockMtpDevice, MockMtpStorage, MtpDeviceDescriptor, MtpObjectMeta,
        MtpStorageInfo, parse_mtp_datetime,
    };
    use iv::model::Mark;
    use iv::ui::keymap::Action;
    use iv::ui::session::PendingIngestDiscard;

    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let cache_path = dir.path().join("library_cache.json");

    let dt = parse_mtp_datetime("20270102T093000").unwrap();
    let jpg_1 = make_exif_jpeg(24, 16, "2027:01:02 09:30:00");
    let jpg_2 = make_exif_jpeg(24, 16, "2027:01:02 09:35:00");
    let dng_1 = b"fake-dng-monochrome-bytes".to_vec();
    let thumb_1 = make_exif_jpeg(8, 6, "2027:01:02 09:30:00");

    let backend = Arc::new(MockMtpBackend::new(vec![MockMtpDevice {
        descriptor: MtpDeviceDescriptor {
            device_key: "GR4-MONO-001".into(),
            label: "RICOH GR IV Monochrome".into(),
            manufacturer: "RICOH".into(),
            model: "GR IV Monochrome".into(),
            serial: Some("GR4-MONO-001".into()),
            location_id: 9,
            vendor_id: 0x05ca,
            product_id: 0x0401,
        },
        storages: vec![
            MockMtpStorage {
                info: MtpStorageInfo {
                    id: 1,
                    label: "Internal Memory".into(),
                    free_bytes: 40_000_000_000,
                    total_bytes: 53_000_000_000,
                    has_dcim: true,
                },
                objects: vec![
                    (
                        MtpObjectMeta {
                            handle: 101,
                            parent_handle: 10,
                            storage_id: 1,
                            file_name: "R0000001.JPG".into(),
                            rel_dir: PathBuf::from("DCIM/100RICOH"),
                            is_folder: false,
                            size_bytes: jpg_1.len() as u64,
                            capture_time: Some(dt),
                        },
                        jpg_1.clone(),
                        Some(thumb_1.clone()),
                    ),
                    (
                        MtpObjectMeta {
                            handle: 102,
                            parent_handle: 10,
                            storage_id: 1,
                            file_name: "R0000001.DNG".into(),
                            rel_dir: PathBuf::from("DCIM/100RICOH"),
                            is_folder: false,
                            size_bytes: dng_1.len() as u64,
                            capture_time: Some(dt),
                        },
                        dng_1.clone(),
                        None,
                    ),
                    (
                        MtpObjectMeta {
                            handle: 103,
                            parent_handle: 10,
                            storage_id: 1,
                            file_name: "R0000002.JPG".into(),
                            rel_dir: PathBuf::from("DCIM/100RICOH"),
                            is_folder: false,
                            size_bytes: jpg_2.len() as u64,
                            capture_time: Some(dt),
                        },
                        jpg_2.clone(),
                        Some(thumb_1),
                    ),
                ],
            },
            MockMtpStorage {
                info: MtpStorageInfo {
                    id: 2,
                    label: "microSD".into(),
                    free_bytes: 100_000_000_000,
                    total_bytes: 128_000_000_000,
                    has_dcim: false,
                },
                objects: Vec::new(),
            },
        ],
    }]));
    backend.set_busy_gvfs_uris(vec!["mtp://RICOH_GR_IV_MONO_001/".into()]);

    let cfg = Config {
        library_roots: vec![LibraryRoot {
            name: "Main".into(),
            path: lib.clone(),
            ingest_default: true,
        }],
        ..Default::default()
    };

    let mut app = IvApp::new_headless_with_mtp(None, cfg, None, cache_path, backend.clone());
    app.refresh_ingest_sources();
    assert_eq!(app.detected_sources().len(), 1);
    assert_eq!(app.detected_sources()[0].kind, IngestSourceKind::Mtp);
    assert_eq!(app.detected_sources()[0].label, "RICOH GR IV Monochrome");

    // First open via :ingest mtp hits simulated GVFS EBUSY.
    app.open_ingest(Some(PathBuf::from("mtp")));
    assert!(app.ingest_state().unwrap().scan_busy);
    assert_eq!(
        app.ingest_state().unwrap().scan_busy_gvfs_uris,
        vec!["mtp://RICOH_GR_IV_MONO_001/"]
    );

    // Release GVFS & retry -> auto-selects Internal Memory (has DCIM) without downloading RAW files.
    // (Active-photo preview download for handle 101 starts immediately via RequestDecodeWindow.)
    app.apply_widget(WidgetEvent::IngestReleaseGvfsAndRetry);
    assert_eq!(backend.release_gvfs_calls(), 1);
    assert!(!app.ingest_state().unwrap().scan_busy);
    assert_eq!(app.ingest_state().unwrap().active_mtp_storage_id, Some(1));
    assert_eq!(app.ingest_state().unwrap().photos.len(), 2);
    assert!(app.ingest_state().unwrap().photos[0].jpeg_path.is_some());
    assert!(app.ingest_state().unwrap().photos[0].raw_path.is_some());
    assert_eq!(backend.download_calls_for(102), 0);

    // Render single-photo view & grid -> triggers full preview + GetThumb.
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out.textures_delta.clear();
    let deadline_prev = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if backend.download_calls_for(101) == 1
            && app.ingest_state().unwrap().photos[0]
                .jpeg_path
                .as_deref()
                .is_some_and(Path::is_file)
        {
            break;
        }
        assert!(
            Instant::now() < deadline_prev,
            "timed out waiting for MTP preview download"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(backend.download_calls_for(101), 1);

    app.apply_action(Action::ToggleGrid);
    let mut out_grid = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
    out_grid.textures_delta.clear();
    let deadline_thumb = Instant::now() + Duration::from_secs(5);
    while backend.get_thumb_calls() == 0 {
        app.poll_background();
        assert!(
            Instant::now() < deadline_thumb,
            "timed out waiting for MTP GetThumb"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    app.apply_action(Action::ToggleGrid);

    // Pre-ingest mark + storage switch triggers discard confirmation; cancel keeps state.
    app.handle_key_event(key("a"));
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Keep);
    assert!(app.can_undo());
    app.apply_widget(WidgetEvent::IngestSelectMtpStorage(2));
    assert_eq!(
        app.ingest_state().unwrap().pending_discard,
        Some(PendingIngestDiscard::SwitchMtpStorage(2))
    );
    app.apply_widget(WidgetEvent::IngestCancelDiscard);
    assert_eq!(app.ingest_state().unwrap().active_mtp_storage_id, Some(1));

    // Undo and redo mark on camera item.
    app.handle_key_event(key("u"));
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Unmarked);
    app.handle_key_event(KeyEvent {
        key: "r".into(),
        ctrl: true,
        shift: false,
        alt: false,
    });
    assert_eq!(app.ingest_state().unwrap().photos[0].mark, Mark::Keep);

    // Confirm ingest -> copies R0000001.JPG (reusing cached preview: STILL 1 USB download!)
    // plus R0000001.DNG and R0000002.JPG.
    app.apply_action(Action::Execute);
    app.apply_widget(WidgetEvent::IngestConfirmExecute);
    let deadline_copy = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if !app.has_active_background_jobs() && !app.job_summaries().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline_copy,
            "timed out waiting for MTP ingest copy"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(backend.download_calls_for(101), 1);
    assert_eq!(backend.download_calls_for(102), 1);
    assert_eq!(backend.download_calls_for(103), 1);

    let shoot_dir = lib.join("2027/2027-01-02");
    assert_eq!(
        std::fs::read(shoot_dir.join("selected/R0000001.JPG")).unwrap(),
        jpg_1
    );
    assert_eq!(
        std::fs::read(shoot_dir.join("selected/R0000001.DNG")).unwrap(),
        dng_1
    );
    assert_eq!(
        std::fs::read(shoot_dir.join("R0000002.JPG")).unwrap(),
        jpg_2
    );

    // Re-opening camera hides already-ingested items via zero-download metadata fingerprints!
    // (`app.show_ui` populated `egui_ctx`, so re-open scans asynchronously on `iv-mtp-scan`.)
    app.open_ingest(Some(PathBuf::from("mtp://GR4-MONO-001")));
    let deadline_rescan = Instant::now() + Duration::from_secs(5);
    loop {
        app.poll_background();
        if app
            .ingest_state()
            .is_some_and(|s| !s.scanning && s.scan.is_some())
        {
            break;
        }
        assert!(
            Instant::now() < deadline_rescan,
            "timed out waiting for MTP re-open scan"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.ingest_state().unwrap().handled_count(), 2);
    assert_eq!(backend.total_download_calls(), 3);
}
