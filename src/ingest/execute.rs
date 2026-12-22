use std::path::{Path, PathBuf};

use crate::fs_atomic::{
    LockError, PathLock, TargetLeafKind, acquire_path_lock_with_fallback,
    ensure_no_symlink_components, is_fatal_storage_error,
};

use super::plan::IngestPlan;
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
    pub renamed: usize,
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
    if !plan.refusals.is_empty() {
        return Err(IngestError::InvalidPlan(format!(
            "plan contains {} refusal(s)",
            plan.refusals.len()
        )));
    }

    let mut summary = IngestSummary {
        skipped_existing: plan.already_present_count,
        renamed: plan.renames.len(),
        ..Default::default()
    };

    let total_files = plan.total_files_to_copy;
    let mut completed_files = 0usize;

    for shoot in &plan.shoots {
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
                        summary.errors.push(format!(
                            "destination already exists: {}",
                            file.dest_path.display()
                        ));
                    }
                    Err(IngestError::Io(io_err))
                        if is_fatal_storage_error(&plan.target_root_path, &io_err) =>
                    {
                        return Err(IngestError::Io(io_err));
                    }
                    Err(err) => {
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
            }
        }

        if shoot_copied_any {
            summary.shoots_touched.push(shoot.shoot_abs_path.clone());
        }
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
}
