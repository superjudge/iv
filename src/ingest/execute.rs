use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::fs_atomic::{
    LockError, PathLock, TargetLeafKind, acquire_path_lock_with_fallback,
    ensure_no_symlink_components, is_fatal_storage_error,
};
use crate::shoot::manifest::{MANIFEST_FILENAME, PhotoRecord, load_manifest, save_manifest_atomic};

use super::history::{IngestDisposition, IngestHistoryEntry, record_ingest_outcomes};
use super::plan::{IngestPlan, PlannedIngestItem};
use super::{IngestCopyOutcome, IngestError, IngestSource};

/// Progress event emitted while executing an [`IngestPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestProgress {
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}

/// Summary returned after executing an [`IngestPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IngestSummary {
    pub shoots_touched: Vec<PathBuf>,
    pub items_copied: usize,
    pub files_copied: usize,
    pub bytes_copied: u64,
    pub skipped_existing: usize,
    pub trash_skipped: usize,
    pub renamed: usize,
    pub manifests_written: usize,
    pub recorded_outcomes: Vec<(String, IngestHistoryEntry)>,
    pub errors: Vec<String>,
}

fn default_lock_dir() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.cache_dir().join("locks")
    } else {
        fallback_temp_lock_dir()
    }
}

fn fallback_temp_lock_dir() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: `libc::geteuid()` is always safe and cannot fail.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("iv-locks-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("iv-locks")
    }
}

fn acquire_shoot_lock(shoot_root: &Path) -> Result<PathLock, IngestError> {
    acquire_path_lock_with_fallback(&default_lock_dir(), &fallback_temp_lock_dir(), shoot_root)
        .map_err(|err| match err {
            LockError::AlreadyLocked(p) => IngestError::TargetLocked(p),
            LockError::Io(io) => IngestError::Io(io),
        })
}

fn emit_progress(
    tx: &Option<crossbeam_channel::Sender<IngestProgress>>,
    stage: &str,
    completed: usize,
    total: usize,
) {
    if let Some(sender) = tx {
        let _ = sender.send(IngestProgress {
            stage: stage.to_string(),
            completed,
            total,
        });
    }
}

/// Executes a safety-validated [`IngestPlan`] by copying files atomically from `source`.
///
/// The **Ingest Source** is opened strictly read-only and never modified.
pub fn execute_ingest(
    source: &dyn IngestSource,
    plan: &IngestPlan,
    progress_tx: Option<crossbeam_channel::Sender<IngestProgress>>,
) -> Result<IngestSummary, IngestError> {
    execute_ingest_with_history(source, plan, progress_tx, None)
}

/// Executes a safety-validated [`IngestPlan`] and optionally records copied and `Trash`-skipped
/// fingerprints into the disposable local ingest history log at `history_path`.
pub fn execute_ingest_with_history(
    source: &dyn IngestSource,
    plan: &IngestPlan,
    progress_tx: Option<crossbeam_channel::Sender<IngestProgress>>,
    history_path: Option<&Path>,
) -> Result<IngestSummary, IngestError> {
    if !plan.refusals.is_empty() {
        return Err(IngestError::InvalidPlan(format!(
            "plan contains {} refusal(s)",
            plan.refusals.len()
        )));
    }

    let mut summary = IngestSummary {
        skipped_existing: plan.already_present_count,
        trash_skipped: plan.trash_skipped_count,
        renamed: plan.renames.len(),
        ..Default::default()
    };

    let total_files = plan.total_files_to_copy;
    let mut completed_files = 0usize;

    for shoot in &plan.shoots {
        // Record Trash-skipped and already-present outcomes even when nothing needs copying,
        // without creating empty target shoot directories.
        for item in &shoot.items {
            if item.skipped_trash {
                summary.recorded_outcomes.push((
                    item.fingerprint.clone(),
                    IngestHistoryEntry {
                        disposition: IngestDisposition::SkippedTrash,
                        target_shoot: None,
                        resolved_stem: None,
                    },
                ));
            } else if item.already_present {
                summary.recorded_outcomes.push((
                    item.fingerprint.clone(),
                    IngestHistoryEntry {
                        disposition: IngestDisposition::Copied,
                        target_shoot: Some(shoot.shoot_abs_path.clone()),
                        resolved_stem: Some(item.resolved_stem.clone()),
                    },
                ));
            }
        }

        let has_work = shoot.items.iter().any(|i| !i.files_to_copy.is_empty());
        if !has_work {
            continue;
        }

        let rel_parts: Vec<&str> = shoot
            .shoot_rel_path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        ensure_no_symlink_components(&plan.target_root_path, &rel_parts, TargetLeafKind::Dir)
            .map_err(|e| IngestError::UnsafePath(format!("{}: {e}", shoot.shoot_rel_path)))?;

        std::fs::create_dir_all(&shoot.shoot_abs_path)?;
        let _lock = acquire_shoot_lock(&shoot.shoot_abs_path)?;

        let mut shoot_copied_any = false;
        let mut copied_items: Vec<&PlannedIngestItem> = Vec::new();
        for item in &shoot.items {
            if item.files_to_copy.is_empty() {
                continue;
            }
            if let Some(slot_sub) = item.slot.subdir_name() {
                ensure_no_symlink_components(
                    &shoot.shoot_abs_path,
                    &[slot_sub],
                    TargetLeafKind::Dir,
                )
                .map_err(|e| {
                    IngestError::UnsafePath(format!("{}/{slot_sub}: {e}", shoot.shoot_rel_path))
                })?;
            }

            let mut item_copied_any = false;
            let mut item_all_ok = true;
            for file in &item.files_to_copy {
                emit_progress(
                    &progress_tx,
                    &format!("Copying {}", file.dest_file_name),
                    completed_files,
                    total_files,
                );
                match source.copy_file_to(&file.source, &file.dest_path) {
                    Ok(IngestCopyOutcome::Copied(bytes)) => {
                        summary.files_copied += 1;
                        summary.bytes_copied += bytes;
                        item_copied_any = true;
                        shoot_copied_any = true;
                    }
                    Ok(IngestCopyOutcome::Collision) => {
                        item_all_ok = false;
                        summary.errors.push(format!(
                            "destination already exists: {}",
                            file.dest_path.display()
                        ));
                    }
                    Err(IngestError::SourceNotFound(path)) => {
                        return Err(IngestError::SourceNotFound(path));
                    }
                    Err(IngestError::Io(io_err))
                        if is_fatal_storage_error(&plan.target_root_path, &io_err) =>
                    {
                        return Err(IngestError::Io(io_err));
                    }
                    Err(err) => {
                        item_all_ok = false;
                        summary.errors.push(format!(
                            "failed to copy {} -> {}: {err}",
                            file.source.file_name,
                            file.dest_path.display()
                        ));
                    }
                }
                completed_files += 1;
                emit_progress(
                    &progress_tx,
                    &format!("Copied {}", file.dest_file_name),
                    completed_files,
                    total_files,
                );
            }
            if item_copied_any {
                summary.items_copied += 1;
                copied_items.push(item);
            }
            if item_all_ok && item_copied_any {
                summary.recorded_outcomes.push((
                    item.fingerprint.clone(),
                    IngestHistoryEntry {
                        disposition: IngestDisposition::Copied,
                        target_shoot: Some(shoot.shoot_abs_path.clone()),
                        resolved_stem: Some(item.resolved_stem.clone()),
                    },
                ));
            }
        }

        if shoot_copied_any {
            summary.shoots_touched.push(shoot.shoot_abs_path.clone());
            // Write or merge destination `.iv.json` lazily only when at least one copied photo
            // has non-default preview edits; otherwise filesystem Slots alone carry the cull.
            let edited_items: Vec<&PlannedIngestItem> = copied_items
                .into_iter()
                .filter(|item| !item.edit.is_identity())
                .collect();
            if !edited_items.is_empty() {
                if let Err(err) = ensure_no_symlink_components(
                    &shoot.shoot_abs_path,
                    &[MANIFEST_FILENAME],
                    TargetLeafKind::RegularFile,
                ) {
                    summary.errors.push(format!(
                        "unsafe manifest path in {}: {err}",
                        shoot.shoot_rel_path
                    ));
                } else {
                    match load_manifest(&shoot.shoot_abs_path) {
                        Ok(existing) => {
                            let mut manifest = existing.unwrap_or_default();
                            for item in edited_items {
                                let key = item.resolved_stem.to_ascii_lowercase();
                                manifest.photos.insert(
                                    key,
                                    PhotoRecord {
                                        stem: item.resolved_stem.clone(),
                                        mark: item.mark,
                                        last_executed_folder: Some(item.slot),
                                        mark_dirty: false,
                                        capture_time: item.capture_time,
                                        exif: item.exif.clone(),
                                        edit: item.edit,
                                        exports: BTreeMap::new(),
                                        variants: Vec::new(),
                                        next_variant_id: 0,
                                    },
                                );
                            }
                            if let Err(err) = save_manifest_atomic(&shoot.shoot_abs_path, &manifest)
                            {
                                summary.errors.push(format!(
                                    "failed to save manifest in {}: {err}",
                                    shoot.shoot_rel_path
                                ));
                            } else {
                                summary.manifests_written += 1;
                            }
                        }
                        Err(err) => {
                            summary.errors.push(format!(
                                "skipped manifest merge in {} (unreadable existing .iv.json): {err}",
                                shoot.shoot_rel_path
                            ));
                        }
                    }
                }
            }
        }
    }

    if let Some(path) = history_path
        && !summary.recorded_outcomes.is_empty()
        && let Err(err) = record_ingest_outcomes(path, &summary.recorded_outcomes)
    {
        summary
            .errors
            .push(format!("failed to update ingest history cache: {err}"));
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::MountedIngestSource;
    use crate::ingest::plan::plan_ingest_with_options;
    use crate::ingest::tests::{make_exif_jpeg, make_minimal_fuji_raf};
    use chrono::NaiveDate;
    use tempfile::TempDir;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn end_to_end_mounted_ingest_copies_atomically_disambiguates_and_leaves_source_untouched() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("SD_CARD");
        let lib = dir.path().join("LIBRARY");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_1 = make_exif_jpeg(16, 16, "2026:12:20 08:30:00");
        let raf_1 = make_minimal_fuji_raf(&jpg_1);
        let jpg_2 = make_exif_jpeg(24, 16, "2026:12:20 09:45:00");
        let jpg_no_exif = make_exif_jpeg(16, 16, "");

        write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_1);
        write_file(&card.join("DCIM/100_FUJI/DSCF0001.RAF"), &raf_1);
        write_file(&card.join("DCIM/101_FUJI/DSCF0001.JPG"), &jpg_2);
        write_file(&card.join("DCIM/100_FUJI/NOEXIF.JPG"), &jpg_no_exif);
        write_file(&card.join("DCIM/100_FUJI/CLIP.MOV"), b"video-data");

        let source = MountedIngestSource::new(card.clone());
        let scan = source.scan().unwrap();
        assert_eq!(scan.video_count, 1);

        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_options(&scan, "Main", &lib, fallback, Some(100_000_000));
        assert!(plan.is_executable());
        assert_eq!(plan.renames.len(), 1);
        assert_eq!(plan.mtime_fallback_count, 1);

        let (tx, rx) = crossbeam_channel::unbounded();
        let summary = execute_ingest(&source, &plan, Some(tx)).unwrap();
        let progress_events: Vec<_> = rx.try_iter().collect();

        assert!(summary.errors.is_empty());
        assert_eq!(summary.items_copied, 3);
        assert_eq!(summary.files_copied, 4);
        assert_eq!(summary.renamed, 1);
        assert!(!progress_events.is_empty());

        let day1 = lib.join("2026/2026-12-20");
        assert_eq!(std::fs::read(day1.join("DSCF0001.JPG")).unwrap(), jpg_1);
        assert_eq!(std::fs::read(day1.join("DSCF0001.RAF")).unwrap(), raf_1);
        assert_eq!(std::fs::read(day1.join("DSCF0001_2.JPG")).unwrap(), jpg_2);
        assert!(!day1.join("CLIP.MOV").exists());

        // No temporary files or unwanted .iv.json left behind.
        assert!(!day1.join(".iv.json").exists());
        assert!(!card.join(".iv.json").exists());
        assert!(card.join("DCIM/100_FUJI/DSCF0001.JPG").exists());
        assert!(card.join("DCIM/100_FUJI/CLIP.MOV").exists());

        let leftovers: Vec<_> = std::fs::read_dir(&day1)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".ingtmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn re_running_plan_and_execute_skips_identical_files() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();
        let jpg = make_exif_jpeg(16, 16, "2026:12:22 10:00:00");
        write_file(&card.join("DCIM/100_FUJI/IMG_1.JPG"), &jpg);

        let source = MountedIngestSource::new(card);
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();

        let scan1 = source.scan().unwrap();
        let plan1 = plan_ingest_with_options(&scan1, "Main", &lib, fallback, Some(100_000_000));
        assert_eq!(plan1.total_files_to_copy, 1);
        execute_ingest(&source, &plan1, None).unwrap();

        let scan2 = source.scan().unwrap();
        let plan2 = plan_ingest_with_options(&scan2, "Main", &lib, fallback, Some(100_000_000));
        assert_eq!(plan2.total_files_to_copy, 0);
        assert_eq!(plan2.already_present_count, 1);
        assert!(!plan2.is_executable());
    }

    #[test]
    fn executes_mark_routing_skips_trash_and_writes_manifest_lazily_with_merge() {
        use crate::ingest::plan::{IngestItemDraft, plan_ingest_with_drafts_and_options};
        use crate::model::{EditParams, FolderSlot, Mark};
        use crate::shoot::manifest::Manifest;
        use crate::shoot::open_shoot;

        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        // Day 1: culling only (+ edit on Trash photo which must be discarded) -> NO .iv.json
        let d1_keep = make_exif_jpeg(16, 16, "2026:12:20 08:00:00");
        let d1_rej = make_exif_jpeg(16, 16, "2026:12:20 08:01:00");
        let d1_root = make_exif_jpeg(16, 16, "2026:12:20 08:02:00");
        let d1_trash = make_exif_jpeg(16, 16, "2026:12:20 08:03:00");
        write_file(&card.join("DCIM/100_FUJI/D1_KEEP.JPG"), &d1_keep);
        write_file(&card.join("DCIM/100_FUJI/D1_REJ.JPG"), &d1_rej);
        write_file(&card.join("DCIM/100_FUJI/D1_ROOT.JPG"), &d1_root);
        write_file(&card.join("DCIM/100_FUJI/D1_TRASH.JPG"), &d1_trash);

        // Day 2: edited JPEG + pre-existing edited shoot manifest to test merge
        let day2_dir = lib.join("2026/2026-12-21");
        std::fs::create_dir_all(day2_dir.join("selected")).unwrap();
        let existing_jpg = make_exif_jpeg(16, 16, "2026:12:21 07:00:00");
        write_file(&day2_dir.join("selected/OLD.JPG"), &existing_jpg);
        let mut existing_manifest = Manifest::default();
        existing_manifest.photos.insert(
            "old".to_string(),
            PhotoRecord {
                stem: "OLD".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                mark_dirty: false,
                edit: EditParams {
                    exposure_ev: -0.25,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        save_manifest_atomic(&day2_dir, &existing_manifest).unwrap();

        let d2_new = make_exif_jpeg(24, 16, "2026:12:21 09:00:00");
        write_file(&card.join("DCIM/100_FUJI/OLD.JPG"), &d2_new); // collides -> OLD_2!

        let source = MountedIngestSource::new(card);
        let scan = source.scan().unwrap();
        let mut drafts = BTreeMap::new();
        drafts.insert(
            "dcim/100_fuji/d1_keep".into(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams::default(),
            },
        );
        drafts.insert(
            "dcim/100_fuji/d1_rej".into(),
            IngestItemDraft {
                mark: Mark::Reject,
                edit: EditParams::default(),
            },
        );
        drafts.insert(
            "dcim/100_fuji/d1_trash".into(),
            IngestItemDraft {
                mark: Mark::Trash,
                edit: EditParams {
                    exposure_ev: 2.0,
                    ..Default::default()
                },
            },
        );
        drafts.insert(
            "dcim/100_fuji/old".into(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams {
                    exposure_ev: 0.75,
                    rotate_90: 1,
                    ..Default::default()
                },
            },
        );

        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_drafts_and_options(
            &scan,
            "Main",
            &lib,
            &drafts,
            fallback,
            Some(100_000_000),
        );
        let summary = execute_ingest(&source, &plan, None).unwrap();

        assert!(summary.errors.is_empty());
        assert_eq!(summary.items_copied, 4);
        assert_eq!(summary.trash_skipped, 1);
        assert_eq!(summary.manifests_written, 1);

        // Day 1: slots carry marks, no .iv.json created, trashed file absent.
        let day1_dir = lib.join("2026/2026-12-20");
        assert!(day1_dir.join("selected/D1_KEEP.JPG").exists());
        assert!(day1_dir.join("rejected/D1_REJ.JPG").exists());
        assert!(day1_dir.join("D1_ROOT.JPG").exists());
        assert!(!day1_dir.join("D1_TRASH.JPG").exists());
        assert!(!day1_dir.join("trash/D1_TRASH.JPG").exists());
        assert!(!day1_dir.join(MANIFEST_FILENAME).exists());

        let day1_shoot = open_shoot(&day1_dir).unwrap();
        assert_eq!(
            day1_shoot
                .photos
                .iter()
                .find(|p| p.stem == "D1_KEEP")
                .unwrap()
                .mark,
            Mark::Keep
        );
        assert_eq!(
            day1_shoot
                .photos
                .iter()
                .find(|p| p.stem == "D1_REJ")
                .unwrap()
                .mark,
            Mark::Reject
        );
        assert_eq!(
            day1_shoot
                .photos
                .iter()
                .find(|p| p.stem == "D1_ROOT")
                .unwrap()
                .mark,
            Mark::Unmarked
        );

        // Day 2: manifest merged cleanly preserving OLD and adding OLD_2 with its edits.
        assert!(day2_dir.join("selected/OLD_2.JPG").exists());
        let merged = load_manifest(&day2_dir).unwrap().unwrap();
        assert_eq!(merged.photos.len(), 2);
        assert_eq!(merged.photos["old"].edit.exposure_ev, -0.25);
        assert_eq!(merged.photos["old_2"].stem, "OLD_2");
        assert_eq!(merged.photos["old_2"].edit.exposure_ev, 0.75);
        assert_eq!(merged.photos["old_2"].edit.rotate_90, 1);
        assert_eq!(
            merged.photos["old_2"].last_executed_folder,
            Some(FolderSlot::Selected)
        );
        assert!(!merged.photos["old_2"].mark_dirty);
    }

    #[test]
    fn records_copied_and_trash_skipped_fingerprints_without_creating_empty_trash_shoot() {
        use crate::ingest::history::{load_ingest_history, match_scan_history};
        use crate::ingest::plan::{IngestItemDraft, plan_ingest_with_drafts_and_options};
        use crate::model::{EditParams, Mark};

        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        let history_path = dir.path().join("cache/ingest_history.json");
        std::fs::create_dir_all(&lib).unwrap();

        write_file(
            &card.join("DCIM/100_FUJI/KEEP.JPG"),
            &make_exif_jpeg(16, 16, "2026:12:20 08:00:00"),
        );
        write_file(
            &card.join("DCIM/100_FUJI/ONLY_TRASH.JPG"),
            &make_exif_jpeg(16, 16, "2026:12:21 09:00:00"),
        );

        let source = MountedIngestSource::new(card);
        let scan = source.scan().unwrap();
        let mut drafts = BTreeMap::new();
        drafts.insert(
            "dcim/100_fuji/keep".into(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams::default(),
            },
        );
        drafts.insert(
            "dcim/100_fuji/only_trash".into(),
            IngestItemDraft {
                mark: Mark::Trash,
                edit: EditParams::default(),
            },
        );
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_drafts_and_options(
            &scan,
            "Main",
            &lib,
            &drafts,
            fallback,
            Some(100_000_000),
        );
        let summary =
            execute_ingest_with_history(&source, &plan, None, Some(&history_path)).unwrap();

        assert!(summary.errors.is_empty());
        assert_eq!(summary.recorded_outcomes.len(), 2);
        // Shoot containing only Trash-skipped photo was never created on disk!
        assert!(!lib.join("2026/2026-12-21").exists());

        let hist = load_ingest_history(&history_path);
        let matched = match_scan_history(&scan, &hist);
        assert_eq!(matched["dcim/100_fuji/keep"], IngestDisposition::Copied);
        assert_eq!(
            matched["dcim/100_fuji/only_trash"],
            IngestDisposition::SkippedTrash
        );
    }
}
