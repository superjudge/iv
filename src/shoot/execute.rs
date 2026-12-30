use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::config::ExportPreset;
use crate::export::{ExportError, export_photo_atomic};
use crate::fs_atomic::{
    LockError, MoveOutcome, PathLock, acquire_path_lock_with_fallback, is_fatal_storage_error,
    move_file_no_overwrite,
};
use crate::model::{EditParams, FolderSlot};
use crate::shoot::plan::{
    CleanupPlan, ExportPlan, FileMove, FileRole, MoveConflict, PlanRefusal, ShootPlan,
    ensure_root_accessible,
};
use crate::shoot::{Shoot, ShootError, path_folder_slot, reconcile_shoot_in_place};

/// Progress event emitted during `execute_shoot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteProgress {
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}

/// Non-fatal file collision encountered while moving a photo into its target folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteConflict {
    pub stem: String,
    pub reason: String,
}

/// Aggregate result summary returned by `execute_shoot`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecuteSummary {
    pub moved: usize,
    pub exported: usize,
    pub skipped: usize,
    pub removed_exports: usize,
    pub conflicts: Vec<ExecuteConflict>,
    pub errors: Vec<String>,
}

fn emit_progress(
    sender: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
    stage: &str,
    completed: usize,
    total: usize,
) {
    if let Some(tx) = sender {
        let _ = tx.send(ExecuteProgress {
            stage: stage.to_string(),
            completed,
            total,
        });
    }
}

/// Returns the primary per-user cache lock directory (`<cache_dir>/iv/locks`), falling back to a private temp dir.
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

/// Acquires the single-writer shoot execution lock under the user cache directory (with private temp fallback).
fn acquire_execute_lock(root: &Path) -> Result<PathLock, ShootError> {
    acquire_path_lock_with_fallback(&default_lock_dir(), &fallback_temp_lock_dir(), root).map_err(
        |err| match err {
            LockError::AlreadyLocked(p) => ShootError::ShootLocked(p),
            LockError::Io(io) => ShootError::Io(io),
        },
    )
}

fn apply_pair_rollback<F>(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    moved_pairs: Vec<(FileRole, PathBuf, PathBuf)>,
    summary: &mut ExecuteSummary,
    manifest_dirty: &mut bool,
    mut rollback_fn: F,
) -> Option<std::io::Error>
where
    F: FnMut(&Path, &Path) -> std::io::Result<MoveOutcome>,
{
    let mut fatal_err = None;
    let mut rollback_failed = false;

    for (role, orig_src, moved_dst) in moved_pairs.into_iter().rev() {
        match rollback_fn(&moved_dst, &orig_src) {
            Ok(MoveOutcome::Moved) => match role {
                FileRole::Jpeg => photo.jpeg_path = Some(orig_src),
                FileRole::Raw => photo.raw_path = Some(orig_src),
                FileRole::Sidecar => {}
            },
            Ok(MoveOutcome::Collision) => {
                rollback_failed = true;
                match role {
                    FileRole::Jpeg => photo.jpeg_path = Some(moved_dst.clone()),
                    FileRole::Raw => photo.raw_path = Some(moved_dst.clone()),
                    FileRole::Sidecar => {}
                }
                summary.errors.push(format!(
                    "failed to roll back {} -> {} for '{}': destination already exists",
                    moved_dst.display(),
                    orig_src.display(),
                    photo.stem
                ));
            }
            Err(err) => {
                rollback_failed = true;
                match role {
                    FileRole::Jpeg => photo.jpeg_path = Some(moved_dst.clone()),
                    FileRole::Raw => photo.raw_path = Some(moved_dst.clone()),
                    FileRole::Sidecar => {}
                }
                summary.errors.push(format!(
                    "failed to roll back {} -> {} for '{}': {err}",
                    moved_dst.display(),
                    orig_src.display(),
                    photo.stem
                ));
                if fatal_err.is_none() && is_fatal_storage_error(root, &err) {
                    fatal_err = Some(err);
                }
            }
        }
    }

    if rollback_failed {
        align_partial_pair_state(root, photo, manifest_dirty);
    }

    fatal_err
}

fn align_partial_pair_state(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    manifest_dirty: &mut bool,
) {
    // Align `physical_folder` with `pair_candidates` precedence (JPEG slot if present, else RAW slot).
    let preferred_path = photo.jpeg_path.as_deref().or(photo.raw_path.as_deref());
    if let Some(slot) = preferred_path.and_then(|p| path_folder_slot(root, p)) {
        photo.physical_folder = slot;
    }
    photo.mark_dirty = true;
    *manifest_dirty = true;
}

fn record_partial_moved_pairs(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    moved_pairs: Vec<(FileRole, PathBuf, PathBuf)>,
    manifest_dirty: &mut bool,
) {
    if moved_pairs.is_empty() {
        return;
    }
    for (role, _, moved_dst) in moved_pairs {
        match role {
            FileRole::Jpeg => photo.jpeg_path = Some(moved_dst),
            FileRole::Raw => photo.raw_path = Some(moved_dst),
            FileRole::Sidecar => {}
        }
    }
    align_partial_pair_state(root, photo, manifest_dirty);
}

impl ExecuteSummary {
    fn record_refusals(&mut self, refusals: Vec<PlanRefusal>) {
        self.errors
            .extend(refusals.into_iter().map(|r| r.to_string()));
    }

    fn record_conflicts(&mut self, conflicts: Vec<MoveConflict>) {
        self.conflicts
            .extend(conflicts.into_iter().map(|c| ExecuteConflict {
                stem: c.stem,
                reason: format!("destination already exists: {}", c.dst.display()),
            }));
    }
}

fn moved_file_tuples(moved: &[&FileMove]) -> Vec<(FileRole, PathBuf, PathBuf)> {
    moved
        .iter()
        .map(|f| (f.role, f.src.clone(), f.dst.clone()))
        .collect()
}

fn run_moves(
    shoot: &mut Shoot,
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> std::io::Result<()> {
    let (ops, conflicts, refusals) = ShootPlan::plan_moves(shoot)?.apply_in_place(shoot);
    summary.record_refusals(refusals);
    summary.record_conflicts(conflicts);

    let total = ops.len();
    if total == 0 {
        return Ok(());
    }
    emit_progress(progress, "moving", 0, total);

    for (completed, op) in ops.iter().enumerate() {
        ensure_root_accessible(&shoot.root)?;
        if op.target() != FolderSlot::Root
            && let Err(err) = std::fs::create_dir(op.target_dir())
            && !(err.kind() == ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(op.target_dir()).is_ok_and(|m| m.is_dir()))
        {
            if is_fatal_storage_error(&shoot.root, &err) {
                return Err(err);
            }
            summary.errors.push(format!(
                "failed to create target folder {}: {err}",
                op.target_dir().display()
            ));
            emit_progress(progress, "moving", completed + 1, total);
            continue;
        }

        let mut moved: Vec<&FileMove> = Vec::with_capacity(op.files().len());
        let mut aborted = false;

        for item in op.files() {
            match move_file_no_overwrite(&item.src, &item.dst) {
                Ok(MoveOutcome::Moved) => {
                    moved.push(item);
                }
                Ok(MoveOutcome::Collision) => {
                    let (root, photo, manifest_dirty) = op.rollback_target_mut(shoot);
                    let rb_fatal = apply_pair_rollback(
                        root,
                        photo,
                        moved_file_tuples(&moved),
                        summary,
                        manifest_dirty,
                        move_file_no_overwrite,
                    );
                    op.sync_variant_siblings(shoot);
                    summary.conflicts.push(ExecuteConflict {
                        stem: op.stem().to_owned(),
                        reason: format!("destination already exists: {}", item.dst.display()),
                    });
                    if let Some(fatal) = rb_fatal {
                        return Err(fatal);
                    }
                    aborted = true;
                    break;
                }
                Err(err) => {
                    summary.errors.push(format!(
                        "failed to move {} -> {}: {err}",
                        item.src.display(),
                        item.dst.display()
                    ));
                    let (root, photo, manifest_dirty) = op.rollback_target_mut(shoot);
                    if is_fatal_storage_error(root, &err) {
                        record_partial_moved_pairs(
                            root,
                            photo,
                            moved_file_tuples(&moved),
                            manifest_dirty,
                        );
                        op.sync_variant_siblings(shoot);
                        return Err(err);
                    }
                    let rb_fatal = apply_pair_rollback(
                        root,
                        photo,
                        moved_file_tuples(&moved),
                        summary,
                        manifest_dirty,
                        move_file_no_overwrite,
                    );
                    op.sync_variant_siblings(shoot);
                    if let Some(fatal) = rb_fatal {
                        return Err(fatal);
                    }
                    aborted = true;
                    break;
                }
            }
        }

        if !aborted {
            op.commit_moved(shoot);
            summary.moved += 1;
        }

        emit_progress(progress, "moving", completed + 1, total);
    }

    Ok(())
}

fn run_exports_with<F>(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
    export_fn: &F,
) -> std::io::Result<()>
where
    F: Fn(&Path, &EditParams, &ExportPreset, &Path, &str) -> Result<String, ExportError> + Sync,
{
    let ExportPlan {
        ops,
        skipped,
        refusals,
    } = ShootPlan::plan_exports(shoot, presets)?;
    summary.skipped += skipped;
    summary.record_refusals(refusals);

    if ops.is_empty() {
        return Ok(());
    }

    let total = ops.len();
    let completed = AtomicUsize::new(0);
    let abort_flag = AtomicBool::new(false);
    let shoot_root = &shoot.root;
    emit_progress(progress, "exporting", 0, total);

    let results: Vec<_> = ops
        .par_iter()
        .map(|job| {
            // CR-0003 INV-9 / TR-6 / EDGE-10: halt remaining queued Rayon jobs once fatal storage error occurs.
            if abort_flag.load(Ordering::Acquire) {
                return None;
            }
            let res = export_fn(
                &job.src_jpeg,
                &job.edit,
                &job.preset,
                &job.out_dir,
                &job.stem,
            );
            if let Err(ExportError::Io(ref io_err)) = res
                && is_fatal_storage_error(shoot_root, io_err)
            {
                abort_flag.store(true, Ordering::Release);
            }
            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            emit_progress(progress, "exporting", done, total);
            Some(res)
        })
        .collect();

    let mut fatal_err: Option<std::io::Error> = None;
    for (job, res_opt) in ops.into_iter().zip(results) {
        let Some(res) = res_opt else {
            continue;
        };
        match res {
            Ok(filename) => {
                if fatal_err.is_none()
                    && let Some(old_path) = job.superseded_path()
                {
                    match std::fs::remove_file(old_path) {
                        Ok(()) => summary.removed_exports += 1,
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => {
                            summary.errors.push(format!(
                                "failed to remove superseded export {}: {err}",
                                old_path.display()
                            ));
                            if is_fatal_storage_error(&shoot.root, &err) {
                                fatal_err = Some(err);
                            }
                        }
                    }
                }
                job.commit_exported(shoot, filename);
                summary.exported += 1;
            }
            Err(ExportError::Io(io_err)) => {
                let is_fatal = is_fatal_storage_error(&shoot.root, &io_err);
                summary.errors.push(format!(
                    "failed to export '{}' ({}): {io_err}",
                    job.stem, job.preset.name
                ));
                if is_fatal && fatal_err.is_none() {
                    fatal_err = Some(io_err);
                }
            }
            Err(err) => {
                summary.errors.push(format!(
                    "failed to export '{}' ({}): {err}",
                    job.stem, job.preset.name
                ));
            }
        }
    }

    match fatal_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn run_cleanup(
    shoot: &mut Shoot,
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> std::io::Result<()> {
    let CleanupPlan { ops, refusals } = ShootPlan::plan_cleanup(shoot)?;
    summary.record_refusals(refusals);

    let total = ops.len();
    if total == 0 {
        return Ok(());
    }
    emit_progress(progress, "cleaning", 0, total);

    for (completed, op) in ops.iter().enumerate() {
        match std::fs::remove_file(op.path()) {
            Ok(()) => {
                summary.removed_exports += 1;
                op.commit_removed(shoot);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                op.commit_removed(shoot);
            }
            Err(err) => {
                summary.errors.push(format!(
                    "failed to remove stale export {}: {err}",
                    op.path().display()
                ));
                if is_fatal_storage_error(&shoot.root, &err) {
                    emit_progress(progress, "cleaning", completed + 1, total);
                    return Err(err);
                }
            }
        }
        emit_progress(progress, "cleaning", completed + 1, total);
    }

    Ok(())
}

fn execute_phases_with<F>(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    progress: Option<crossbeam_channel::Sender<ExecuteProgress>>,
    export_fn: F,
) -> Result<ExecuteSummary, ShootError>
where
    F: Fn(&Path, &EditParams, &ExportPreset, &Path, &str) -> Result<String, ExportError> + Sync,
{
    let mut summary = ExecuteSummary::default();
    let on_fatal = |shoot: &mut Shoot, err: std::io::Error| {
        if shoot.root.is_dir() {
            let _ = shoot.save_if_dirty();
        }
        ShootError::Io(err)
    };

    // CR-0003 INV-9 / TR-6: checkpoint `.iv.json` after each phase and skip downstream phases on fatal error.
    run_moves(shoot, &mut summary, &progress).map_err(|e| on_fatal(shoot, e))?;
    shoot.save_if_dirty()?;

    run_cleanup(shoot, &mut summary, &progress).map_err(|e| on_fatal(shoot, e))?;
    shoot.save_if_dirty()?;

    run_exports_with(shoot, presets, &mut summary, &progress, &export_fn)
        .map_err(|e| on_fatal(shoot, e))?;
    shoot.save_if_dirty()?;

    Ok(summary)
}

/// Executes staged culling moves, parallel incremental preset exports, and stale cleanup idempotently.
pub fn execute_shoot(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    progress: Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> Result<ExecuteSummary, ShootError> {
    let _lock = acquire_execute_lock(&shoot.root)?;
    reconcile_shoot_in_place(shoot)?;
    execute_phases_with(shoot, presets, progress, export_photo_atomic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExportFormat, ExportPreset};
    use crate::export::compute_export_fingerprint;
    use crate::fs_atomic::sha256_file;
    use crate::model::{EditParams, FolderSlot, Mark};
    use crate::shoot::manifest::ExportRecord;
    use crate::shoot::manifest::{
        MANIFEST_FILENAME, MANIFEST_VERSION, Manifest, PhotoRecord, StaleExportRecord,
        load_manifest, save_manifest_atomic,
    };
    use crate::shoot::open_shoot;
    use crate::test_fixtures::{sample_presets as test_presets, write_solid_jpeg};
    use std::collections::BTreeMap;
    use std::path::Path;
    use tempfile::TempDir;

    fn write_test_jpeg(path: &Path, fill: u8) {
        write_solid_jpeg(path, 16, 12, [fill, fill, fill]);
    }

    fn write_dummy_raw(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"DUMMY_RAW_BYTES").unwrap();
    }

    #[test]
    fn execute_is_idempotent_moves_pairs_lazily_and_cleans_only_tracked_stale_exports() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("A.JPG"), 120);
        write_dummy_raw(&root.join("A.RAF"));
        write_test_jpeg(&root.join("B.JPG"), 90);
        write_test_jpeg(&root.join("C.JPG"), 60);
        write_dummy_raw(&root.join("D.RAF"));

        let mut shoot = open_shoot(root).unwrap();
        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        let idx_b = shoot.photos.iter().position(|p| p.stem == "B").unwrap();
        let idx_d = shoot.photos.iter().position(|p| p.stem == "D").unwrap();
        shoot.set_mark(idx_a, Mark::Keep);
        shoot.set_mark(idx_b, Mark::Reject);
        shoot.set_mark(idx_d, Mark::Keep);
        // C remains Unmarked

        let presets = test_presets();

        // Run 1: move A pair & D to selected/, B to rejected/, export A.jpg only, keep trash/ absent
        let summary1 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary1.moved, 3);
        assert_eq!(summary1.exported, 1);
        assert_eq!(summary1.skipped, 0);
        assert_eq!(summary1.removed_exports, 0);
        assert!(summary1.conflicts.is_empty());
        assert!(summary1.errors.is_empty());

        assert!(root.join("selected/A.JPG").is_file());
        assert!(root.join("selected/A.RAF").is_file());
        assert!(root.join("selected/D.RAF").is_file());
        assert!(!root.join("A.JPG").exists());
        assert!(!root.join("A.RAF").exists());
        assert!(!root.join("D.RAF").exists());

        assert!(root.join("rejected/B.JPG").is_file());
        assert!(!root.join("B.JPG").exists());
        assert!(root.join("C.JPG").is_file());
        assert!(
            !root.join("trash").exists(),
            "trash/ must be created lazily"
        );

        assert!(root.join("exported/social/A.jpg").is_file());
        assert!(!root.join("exported/social/D.jpg").exists());
        assert!(!root.join("exported/web").exists());
        assert!(root.join(MANIFEST_FILENAME).is_file());
        assert_eq!(shoot.pending_change_count(&presets), 0);

        // Run 2: idempotent no-op
        let summary2 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary2.moved, 0);
        assert_eq!(summary2.exported, 0);
        assert_eq!(summary2.skipped, 1);
        assert_eq!(summary2.removed_exports, 0);
        assert!(summary2.conflicts.is_empty());
        assert!(summary2.errors.is_empty());

        // Run 3: place untracked user file, change A to Reject -> deletes only tracked A.jpg
        let manual_note = root.join("exported/social/manual_note.jpg");
        std::fs::write(&manual_note, b"USER_MANUAL_NOTE").unwrap();

        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        shoot.set_mark(idx_a, Mark::Reject);
        let summary3 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary3.moved, 1);
        assert_eq!(summary3.exported, 0);
        assert_eq!(summary3.removed_exports, 1);
        assert!(summary3.conflicts.is_empty());
        assert!(summary3.errors.is_empty());

        assert!(root.join("rejected/A.JPG").is_file());
        assert!(root.join("rejected/A.RAF").is_file());
        assert!(!root.join("selected/A.JPG").exists());
        assert!(!root.join("selected/A.RAF").exists());
        assert!(!root.join("exported/social/A.jpg").exists());
        assert_eq!(std::fs::read(&manual_note).unwrap(), b"USER_MANUAL_NOTE");
    }

    #[test]
    fn move_collision_reports_conflict_without_overwriting_unrelated_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("A.JPG"), 200);
        std::fs::create_dir_all(root.join("selected")).unwrap();
        let unrelated = b"UNRELATED_EXISTING_FILE_DO_NOT_OVERWRITE";
        std::fs::write(root.join("selected/A.JPG"), unrelated).unwrap();

        let mut photos = BTreeMap::new();
        photos.insert(
            "a".to_string(),
            PhotoRecord {
                stem: "A".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Root),
                mark_dirty: true,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            root,
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                ..Default::default()
            },
        )
        .unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let summary = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].stem, "A");
        assert_eq!(summary.moved, 0);
        assert_eq!(
            std::fs::read(root.join("selected/A.JPG")).unwrap(),
            unrelated
        );
        assert!(root.join("A.JPG").is_file());

        let photo_a = shoot.photos.iter().find(|p| p.stem == "A").unwrap();
        assert_eq!(photo_a.physical_folder, FolderSlot::Root);
        assert_eq!(photo_a.last_executed_folder, Some(FolderSlot::Root));
        assert!(photo_a.mark_dirty);
    }

    #[test]
    fn move_pair_collision_on_raw_leaves_both_jpeg_and_raw_intact() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("P.JPG"), 140);
        write_dummy_raw(&root.join("P.RAF"));
        std::fs::create_dir_all(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/P.RAF"), b"UNRELATED_RAW").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let idx_p = shoot.photos.iter().position(|p| p.stem == "P").unwrap();
        shoot.set_mark(idx_p, Mark::Keep);

        let summary = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].stem, "P");
        assert_eq!(summary.moved, 0);
        assert!(root.join("P.JPG").is_file());
        assert!(root.join("P.RAF").is_file());
        assert!(!root.join("selected/P.JPG").exists());
        assert_eq!(
            std::fs::read(root.join("selected/P.RAF")).unwrap(),
            b"UNRELATED_RAW"
        );
    }

    #[test]
    fn execute_reconciles_external_changes_and_emits_progress() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("selected/GONE.JPG"), 50);
        write_test_jpeg(&root.join("KEEP_ME.JPG"), 180);

        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        let idx_keep = shoot
            .photos
            .iter()
            .position(|p| p.stem == "KEEP_ME")
            .unwrap();
        shoot.set_mark(idx_keep, Mark::Keep);
        shoot.set_edit(
            idx_keep,
            EditParams {
                exposure_ev: 0.5,
                ..Default::default()
            },
        );
        execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(root.join("exported/social/GONE.jpg").is_file());
        assert!(root.join("exported/social/KEEP_ME.jpg").is_file());

        // External disk mutations while shoot is open in memory
        std::fs::remove_file(root.join("selected/GONE.JPG")).unwrap();
        write_test_jpeg(&root.join("NEW_ADD.JPG"), 75);

        let (tx, rx) = crossbeam_channel::unbounded();
        let summary = execute_shoot(&mut shoot, &presets, Some(tx)).unwrap();
        assert_eq!(summary.removed_exports, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.exported, 0);
        assert!(!root.join("exported/social/GONE.jpg").exists());
        assert!(shoot.photos.iter().any(|p| p.stem == "NEW_ADD"));

        let events: Vec<_> = rx.try_iter().collect();
        assert!(!events.is_empty());
    }

    #[test]
    fn execute_reexports_only_photos_whose_edit_changed() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("selected/ONE.JPG"), 100);
        write_test_jpeg(&root.join("selected/TWO.JPG"), 150);

        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        let s1 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s1.exported, 2);
        assert_eq!(s1.skipped, 0);

        let idx_one = shoot.photos.iter().position(|p| p.stem == "ONE").unwrap();
        shoot.set_edit(
            idx_one,
            EditParams {
                rotate_90: 1,
                ..Default::default()
            },
        );
        let s2 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s2.exported, 1);
        assert_eq!(s2.skipped, 1);
    }

    // CR-0001 INV-2, TR-7, EDGE-12
    #[test]
    fn execute_refuses_unsafe_export_preset_and_manifest_paths_without_mutating_outside_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/A.JPG"), 110);
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"do not delete").unwrap();
        let victim_sibling = root.join("selected/sibling.txt");
        std::fs::write(&victim_sibling, b"keep sibling").unwrap();

        let mut a_exports = BTreeMap::new();
        a_exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "../../victim.txt".to_string(),
                fingerprint: "old".to_string(),
            },
        );
        a_exports.insert(
            "../selected".to_string(),
            ExportRecord {
                filename: "sibling.txt".to_string(),
                fingerprint: "old".to_string(),
            },
        );
        let mut photos = BTreeMap::new();
        photos.insert(
            "a".to_string(),
            PhotoRecord {
                stem: "A".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                exports: a_exports.clone(),
                ..Default::default()
            },
        );
        save_manifest_atomic(
            root,
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                stale_exports: vec![
                    StaleExportRecord {
                        preset: "social".to_string(),
                        filename: "../../victim.txt".to_string(),
                    },
                    StaleExportRecord {
                        preset: "social".to_string(),
                        filename: victim.to_string_lossy().into_owned(),
                    },
                ],
            },
        )
        .unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let presets = vec![
            ExportPreset {
                name: "../selected".to_string(),
                format: ExportFormat::Jpeg,
                max_long_edge: 64,
                quality: 85,
                keep_exif: false,
                strip_gps: true,
                enabled: true,
                canvas_aspect: None,
                background: None,
                border_pct: 0,
            },
            ExportPreset {
                name: "social".to_string(),
                format: ExportFormat::Jpeg,
                max_long_edge: 64,
                quality: 85,
                keep_exif: false,
                strip_gps: true,
                enabled: true,
                canvas_aspect: None,
                background: None,
                border_pct: 0,
            },
        ];

        let summary = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(
            summary.errors.len() >= 4,
            "expected errors for unsafe preset/old_filename/stale_exports, got {:?}",
            summary.errors
        );
        assert_eq!(summary.exported, 0);
        assert_eq!(summary.removed_exports, 0);
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not delete");
        assert_eq!(std::fs::read(&victim_sibling).unwrap(), b"keep sibling");
        assert!(!root.join("selected/A.jpg").exists());
        assert!(!root.join("exported/social/A.jpg").exists());
        assert!(!shoot.manifest_dirty);
        assert_eq!(shoot.photos[0].exports, a_exports);
    }

    // CR-0001 INV-5, TR-6, EDGE-14
    #[test]
    fn stale_exports_survive_autosave_and_cleanup_runs_before_reexport_on_restore() {
        // Case A: delete OLD.JPG -> auto-save via NEW.JPG mark -> reopen -> execute cleans OLD.jpg
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/OLD.JPG"), 90);
        write_test_jpeg(&root.join("NEW.JPG"), 120);
        let presets = test_presets();

        let mut shoot = open_shoot(root).unwrap();
        execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(root.join("exported/social/OLD.jpg").is_file());

        std::fs::remove_file(root.join("selected/OLD.JPG")).unwrap();
        let mut shoot2 = open_shoot(root).unwrap();
        let idx_new = shoot2.photos.iter().position(|p| p.stem == "NEW").unwrap();
        shoot2.set_mark(idx_new, Mark::Keep);
        shoot2.save_if_dirty().unwrap();

        let manifest_mid = load_manifest(root).unwrap().unwrap();
        assert_eq!(
            manifest_mid.stale_exports,
            vec![StaleExportRecord {
                preset: "social".to_string(),
                filename: "OLD.jpg".to_string(),
            }]
        );

        let mut shoot3 = open_shoot(root).unwrap();
        let s3 = execute_shoot(&mut shoot3, &presets, None).unwrap();
        assert_eq!(s3.removed_exports, 1);
        assert!(!root.join("exported/social/OLD.jpg").exists());
        assert!(shoot3.stale_exports_to_clean.is_empty());
        let manifest_end = load_manifest(root).unwrap().unwrap();
        assert!(manifest_end.stale_exports.is_empty());

        // Case B: delete OLD.JPG -> auto-save -> restore OLD.JPG before execute -> fresh export survives
        let dir_b = TempDir::new().unwrap();
        let root_b = dir_b.path();
        write_test_jpeg(&root_b.join("selected/OLD.JPG"), 90);
        write_test_jpeg(&root_b.join("NEW.JPG"), 120);

        let mut b1 = open_shoot(root_b).unwrap();
        execute_shoot(&mut b1, &presets, None).unwrap();
        let old_bytes = std::fs::read(root_b.join("selected/OLD.JPG")).unwrap();
        std::fs::remove_file(root_b.join("selected/OLD.JPG")).unwrap();

        let mut b2 = open_shoot(root_b).unwrap();
        let idx_b_new = b2.photos.iter().position(|p| p.stem == "NEW").unwrap();
        b2.set_mark(idx_b_new, Mark::Keep);
        b2.save_if_dirty().unwrap();

        // Restore OLD.JPG before execute
        std::fs::write(root_b.join("selected/OLD.JPG"), old_bytes).unwrap();
        let mut b3 = open_shoot(root_b).unwrap();
        let sb3 = execute_shoot(&mut b3, &presets, None).unwrap();
        assert_eq!(sb3.removed_exports, 1);
        assert_eq!(sb3.exported, 2);
        assert!(root_b.join("exported/social/OLD.jpg").is_file());
        let old_photo = b3.photos.iter().find(|p| p.stem == "OLD").unwrap();
        assert!(old_photo.exports.contains_key("social"));
    }

    #[test]
    fn read_only_originals_remain_intact_across_decode_and_export() {
        // CR-0003 INV-1
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let jpg_path = root.join("RO.JPG");
        let raw_path = root.join("RO.RAF");
        write_test_jpeg(&jpg_path, 140);
        std::fs::write(&raw_path, b"RAW-ORIGINAL-BYTES").unwrap();

        let jpg_before = sha256_file(&jpg_path).unwrap();
        let raw_before = sha256_file(&raw_path).unwrap();

        let mut jpg_perms = std::fs::metadata(&jpg_path).unwrap().permissions();
        jpg_perms.set_readonly(true);
        std::fs::set_permissions(&jpg_path, jpg_perms).unwrap();
        let mut raw_perms = std::fs::metadata(&raw_path).unwrap().permissions();
        raw_perms.set_readonly(true);
        std::fs::set_permissions(&raw_path, raw_perms).unwrap();

        let presets = test_presets();
        let _ = crate::decode::read_exif_header(&jpg_path);
        let _ = crate::decode::decode_photo_file(&jpg_path).unwrap();
        let _ = compute_export_fingerprint(&jpg_path, &EditParams::default(), &presets[0]).unwrap();
        let _ = export_photo_atomic(
            &jpg_path,
            &EditParams::default(),
            &presets[0],
            &root.join("exported/social"),
            "RO",
        )
        .unwrap();
        let shoot = open_shoot(root).unwrap();
        assert_eq!(shoot.photos.len(), 1);

        assert_eq!(sha256_file(&jpg_path).unwrap(), jpg_before);
        assert_eq!(sha256_file(&raw_path).unwrap(), raw_before);
        assert!(
            std::fs::metadata(&jpg_path)
                .unwrap()
                .permissions()
                .readonly()
        );
        assert!(
            std::fs::metadata(&raw_path)
                .unwrap()
                .permissions()
                .readonly()
        );
    }

    #[test]
    fn tr3_retry_collision_then_reconcile_resolves_to_dst() {
        // CR-0003 TR-3: BothVerified retry hits safe Collision; once leftover `src` is removed, reconcile resolves to `dst`.
        let shoot_dir = TempDir::new().unwrap();
        let root = shoot_dir.path();
        write_test_jpeg(&root.join("TR3.JPG"), 100);
        write_test_jpeg(&root.join("selected/TR3.JPG"), 100);
        let mut shoot = open_shoot(root).unwrap();
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].jpeg_path = Some(root.join("TR3.JPG"));
        shoot.set_mark(0, Mark::Keep);
        let retry = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(retry.conflicts.len(), 1);
        assert!(root.join("TR3.JPG").exists());
        assert!(root.join("selected/TR3.JPG").exists());

        std::fs::remove_file(root.join("TR3.JPG")).unwrap();
        reconcile_shoot_in_place(&mut shoot).unwrap();
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(root.join("selected/TR3.JPG").as_path())
        );
    }

    #[test]
    fn execute_lock_allows_view_only_reads_and_blocks_concurrent_execute_shoot() {
        // CR-0003 INV-8: shoot-level adapter maps LockError::AlreadyLocked -> ShootError::ShootLocked.
        let dir = TempDir::new().unwrap();
        let shoot_a = dir.path().join("shoot_a");
        std::fs::create_dir_all(&shoot_a).unwrap();
        write_test_jpeg(&shoot_a.join("A.JPG"), 100);

        let _exec_held = acquire_execute_lock(&shoot_a).unwrap();

        // View-only reads succeed while shoot_a is locked and create no files in shoot_a.
        let before_entries: Vec<_> = std::fs::read_dir(&shoot_a).unwrap().collect();
        assert_eq!(crate::shoot::open_shoot(&shoot_a).unwrap().photos.len(), 1);
        assert_eq!(
            crate::shoot::open_shoot_fast(&shoot_a)
                .unwrap()
                .0
                .photos
                .len(),
            1
        );
        assert_eq!(crate::shoot::count_shoot_fast(&shoot_a).unwrap().total, 1);
        assert_eq!(
            std::fs::read_dir(&shoot_a).unwrap().count(),
            before_entries.len()
        );

        let mut shoot = open_shoot(&shoot_a).unwrap();
        shoot.set_mark(0, Mark::Keep);
        assert!(matches!(
            execute_shoot(&mut shoot, &[], None),
            Err(ShootError::ShootLocked(_))
        ));
        assert!(shoot_a.join("A.JPG").exists());
        assert!(!shoot_a.join("selected/A.JPG").exists());
        assert!(!shoot_a.join(MANIFEST_FILENAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_containment_blocks_internal_escapes_while_allowing_symlink_root() {
        // CR-0003 INV-6 / TR-7 / EDGE-5 / EDGE-6 / EDGE-7
        // Case A (EDGE-5): symlinked shoot root works normally for moves and exports.
        let dir_ok = TempDir::new().unwrap();
        let real_root = dir_ok.path().join("real_shoot");
        let link_root = dir_ok.path().join("link_shoot");
        std::fs::create_dir_all(&real_root).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        write_test_jpeg(&real_root.join("OK.JPG"), 120);
        let presets = test_presets();

        let mut shoot_ok = open_shoot(&link_root).unwrap();
        shoot_ok.set_mark(0, Mark::Keep);
        let summary_ok = execute_shoot(&mut shoot_ok, &presets, None).unwrap();
        assert_eq!(summary_ok.moved, 1);
        assert_eq!(summary_ok.exported, 1);
        assert!(summary_ok.errors.is_empty());
        assert!(real_root.join("selected/OK.JPG").is_file());
        assert!(real_root.join("exported/social/OK.jpg").is_file());

        // Case B (EDGE-6): symlinked slot directory blocks move in, move out, split-pair stray move, and dangling create_dir_all.
        let dir_slot = TempDir::new().unwrap();
        let root_s = dir_slot.path().join("shoot");
        let outside = dir_slot.path().join("outside");
        std::fs::create_dir_all(&root_s).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_test_jpeg(&outside.join("OUT.JPG"), 100);
        std::fs::write(outside.join("SPLIT.RAF"), b"RAW-OUT").unwrap();
        write_test_jpeg(&root_s.join("IN.JPG"), 110);
        write_test_jpeg(&root_s.join("SPLIT.JPG"), 120);
        std::os::unix::fs::symlink(&outside, root_s.join("selected")).unwrap();
        std::os::unix::fs::symlink(
            dir_slot.path().join("dangling_rej"),
            root_s.join("rejected"),
        )
        .unwrap();

        let mut shoot_s = open_shoot(&root_s).unwrap();
        let idx_in = shoot_s.photos.iter().position(|p| p.stem == "IN").unwrap();
        shoot_s.set_mark(idx_in, Mark::Keep); // move IN symlinked selected/
        let idx_out = shoot_s.photos.iter().position(|p| p.stem == "OUT").unwrap();
        shoot_s.set_mark(idx_out, Mark::Reject); // move OUT of symlinked selected/ into dangling symlinked rejected/
        // SPLIT stays Unmarked (target Root) with SPLIT.JPG in Root and SPLIT.RAF in symlinked selected/
        let summary_s = execute_shoot(&mut shoot_s, &[], None).unwrap();
        assert!(summary_s.errors.len() >= 3);
        assert!(root_s.join("IN.JPG").exists());
        assert!(outside.join("OUT.JPG").exists());
        assert!(outside.join("SPLIT.RAF").exists());
        assert!(!dir_slot.path().join("dangling_rej").exists());

        // Case C (EDGE-7): symlinked exported dir, stale leaf, and superseded old_filename are refused without touching targets.
        let dir_exp = TempDir::new().unwrap();
        let root_e = dir_exp.path().join("shoot");
        let victim_dir = dir_exp.path().join("victim_dir");
        std::fs::create_dir_all(root_e.join("selected")).unwrap();
        std::fs::create_dir_all(root_e.join("exported/web")).unwrap();
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_file = dir_exp.path().join("victim.jpg");
        std::fs::write(&victim_file, b"DO-NOT-DELETE").unwrap();
        write_test_jpeg(&root_e.join("selected/EXP.JPG"), 130);
        std::os::unix::fs::symlink(&victim_dir, root_e.join("exported/social")).unwrap();
        std::os::unix::fs::symlink(&victim_file, root_e.join("exported/web/STALE.jpg")).unwrap();
        std::os::unix::fs::symlink(&victim_file, root_e.join("exported/web/EXP.webp")).unwrap();

        let mut presets_e = test_presets();
        presets_e[1].enabled = true; // web (jpeg) -> expects EXP.jpg while old tracked is EXP.webp symlink
        let mut shoot_e = open_shoot(&root_e).unwrap();
        shoot_e
            .stale_exports_to_clean
            .push(("web".into(), "STALE.jpg".into()));
        shoot_e.photos[0].exports.insert(
            "web".into(),
            ExportRecord {
                filename: "EXP.webp".into(),
                fingerprint: "old".into(),
            },
        );
        let summary_e = execute_shoot(&mut shoot_e, &presets_e, None).unwrap();
        assert!(summary_e.errors.len() >= 3);
        assert_eq!(std::fs::read(&victim_file).unwrap(), b"DO-NOT-DELETE");
        assert!(std::fs::read_dir(&victim_dir).unwrap().next().is_none());
        assert!(!root_e.join("exported/web/EXP.jpg").exists());
    }

    #[test]
    fn pair_move_rollback_failure_aligns_disk_truth_and_preserves_dirty_flag() {
        // CR-0003 INV-7 / EDGE-9
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/PAIR.JPG"), 120);
        std::fs::write(root.join("PAIR.RAF"), b"RAW-PAIR").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let orig_jpg = root.join("PAIR.JPG");
        let moved_jpg = root.join("selected/PAIR.JPG");
        // Pretend PAIR started in Root with mark Keep, PAIR.JPG moved to selected/PAIR.JPG,
        // PAIR.RAF failed, and rolling back PAIR.JPG fails with Collision.
        shoot.photos[0].jpeg_path = Some(orig_jpg.clone());
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].mark = Mark::Keep;
        shoot.photos[0].mark_dirty = false;
        shoot.manifest_dirty = false;

        let mut summary = ExecuteSummary::default();
        let fatal = apply_pair_rollback(
            root,
            &mut shoot.photos[0],
            vec![(FileRole::Jpeg, orig_jpg, moved_jpg.clone())],
            &mut summary,
            &mut shoot.manifest_dirty,
            |_from, _to| Ok(MoveOutcome::Collision),
        );
        assert!(fatal.is_none());
        assert_eq!(summary.errors.len(), 1);
        assert!(summary.errors[0].contains("failed to roll back"));
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(moved_jpg.as_path())
        );
        assert_eq!(
            shoot.photos[0].raw_path.as_deref(),
            Some(root.join("PAIR.RAF").as_path())
        );
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert!(shoot.photos[0].mark_dirty);
        assert!(shoot.manifest_dirty);

        // Reverting mark to Unmarked must keep mark_dirty == true.
        shoot.set_mark(0, Mark::Unmarked);
        assert!(shoot.photos[0].mark_dirty);
    }

    #[test]
    fn fatal_storage_abort_checkpoints_moves_and_skips_downstream_phases() {
        // CR-0003 INV-9 / TR-6 / EDGE-10
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // Case A: run_moves succeeds -> .iv.json checkpoint exists BEFORE run_exports hits fatal error -> remaining queued jobs abort.
        write_test_jpeg(&root.join("P1.JPG"), 100);
        write_test_jpeg(&root.join("P2.JPG"), 110);
        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);
        shoot.set_mark(1, Mark::Keep);

        let export_calls = AtomicUsize::new(0);
        let checkpoint_seen = AtomicBool::new(false);
        let res = execute_phases_with(&mut shoot, &presets, None, |_src, _edit, _p, _out, _s| {
            let n = export_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Verify move checkpoint already persisted `.iv.json` before export failure!
                if let Ok(Some(m)) = load_manifest(root)
                    && m.photos
                        .values()
                        .all(|rec| rec.mark == Mark::Keep && !rec.mark_dirty)
                {
                    checkpoint_seen.store(true, Ordering::SeqCst);
                }
            }
            Err(ExportError::Io(std::io::Error::from(
                ErrorKind::StorageFull,
            )))
        });
        assert!(matches!(res, Err(ShootError::Io(err)) if err.kind() == ErrorKind::StorageFull));
        assert!(checkpoint_seen.load(Ordering::SeqCst));
        assert!(root.join("selected/P1.JPG").is_file());
        assert!(root.join("selected/P2.JPG").is_file());
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(shoot.photos[1].physical_folder, FolderSlot::Selected);

        // Case B: missing shoot root triggers fatal abort inside run_moves and skips cleanup/exports entirely.
        let dir_gone = TempDir::new().unwrap();
        let root_gone = dir_gone.path().join("unmounted");
        std::fs::create_dir_all(&root_gone).unwrap();
        write_test_jpeg(&root_gone.join("GONE.JPG"), 90);
        let mut shoot_gone = open_shoot(&root_gone).unwrap();
        shoot_gone.set_mark(0, Mark::Keep);
        shoot_gone
            .stale_exports_to_clean
            .push(("social".into(), "STALE.jpg".into()));
        std::fs::remove_dir_all(&root_gone).unwrap();
        assert!(is_fatal_storage_error(
            &root_gone,
            &std::io::Error::from(ErrorKind::NotFound)
        ));

        let export_after_unmount = AtomicUsize::new(0);
        let res_gone = execute_phases_with(
            &mut shoot_gone,
            &presets,
            None,
            |_src, _edit, _p, _out, _s| {
                export_after_unmount.fetch_add(1, Ordering::SeqCst);
                Ok("x.jpg".into())
            },
        );
        assert!(matches!(res_gone, Err(ShootError::Io(_))));
        assert_eq!(export_after_unmount.load(Ordering::SeqCst), 0);
        assert!(!shoot_gone.stale_exports_to_clean.is_empty());
    }

    #[test]
    fn execute_moves_companion_sidecars_across_slots_without_inflating_moved_count() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("P.JPG"), 120);
        write_dummy_raw(&root.join("P.RAF"));
        std::fs::write(root.join("P.xmp"), b"stem-xmp").unwrap();
        std::fs::write(root.join("P.RAF.gcd"), b"gcd-data").unwrap();
        std::fs::write(root.join("P_01.RAF.xmp"), b"dt-dup").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);

        // Hop 1: root -> selected
        let s1 = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(s1.moved, 1);
        assert!(s1.conflicts.is_empty());
        assert!(s1.errors.is_empty());
        for name in ["P.JPG", "P.RAF", "P.xmp", "P.RAF.gcd", "P_01.RAF.xmp"] {
            assert!(root.join("selected").join(name).is_file());
            assert!(!root.join(name).exists());
        }

        // Hop 2: selected -> rejected
        shoot.set_mark(0, Mark::Reject);
        let s2 = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(s2.moved, 1);
        for name in ["P.JPG", "P.RAF", "P.xmp", "P.RAF.gcd", "P_01.RAF.xmp"] {
            assert!(root.join("rejected").join(name).is_file());
            assert!(!root.join("selected").join(name).exists());
        }

        // Hop 3: rejected -> root
        shoot.set_mark(0, Mark::Unmarked);
        let s3 = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(s3.moved, 1);
        for name in ["P.JPG", "P.RAF", "P.xmp", "P.RAF.gcd", "P_01.RAF.xmp"] {
            assert!(root.join(name).is_file());
            assert!(!root.join("rejected").join(name).exists());
        }

        // Idempotent no-op.
        let s4 = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(s4.moved, 0);
        assert!(s4.conflicts.is_empty());
        assert!(s4.errors.is_empty());
    }

    #[test]
    fn execute_sidecar_collision_skips_entire_photo_move_and_preserves_existing_sidecar() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("P.JPG"), 120);
        write_dummy_raw(&root.join("P.RAF"));
        std::fs::write(root.join("P.RAF.xmp"), b"SRC_XMP").unwrap();
        std::fs::create_dir_all(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/P.RAF.xmp"), b"EXISTING_XMP").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);

        let summary = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(summary.moved, 0);
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].stem, "P");
        assert!(root.join("P.JPG").is_file());
        assert!(root.join("P.RAF").is_file());
        assert_eq!(std::fs::read(root.join("P.RAF.xmp")).unwrap(), b"SRC_XMP");
        assert!(!root.join("selected/P.JPG").exists());
        assert!(!root.join("selected/P.RAF").exists());
        assert_eq!(
            std::fs::read(root.join("selected/P.RAF.xmp")).unwrap(),
            b"EXISTING_XMP"
        );
    }

    #[test]
    fn pair_move_rollback_rolls_back_sidecars_without_corrupting_photo_paths() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let orig_jpg = root.join("P.JPG");
        let orig_raw = root.join("P.RAF");
        let orig_xmp = root.join("P.xmp");
        let moved_jpg = root.join("selected/P.JPG");
        let moved_raw = root.join("selected/P.RAF");
        let moved_xmp = root.join("selected/P.xmp");

        write_test_jpeg(&moved_jpg, 120);
        write_dummy_raw(&moved_raw);
        std::fs::write(&moved_xmp, b"XMP").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.photos[0].jpeg_path = Some(moved_jpg.clone());
        shoot.photos[0].raw_path = Some(moved_raw.clone());
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].mark_dirty = false;
        shoot.manifest_dirty = false;

        // Clean rollback restores JPEG, RAW, and sidecar on disk without altering raw_path to sidecar.
        let mut summary = ExecuteSummary::default();
        let fatal = apply_pair_rollback(
            root,
            &mut shoot.photos[0],
            vec![
                (FileRole::Jpeg, orig_jpg.clone(), moved_jpg.clone()),
                (FileRole::Raw, orig_raw.clone(), moved_raw.clone()),
                (FileRole::Sidecar, orig_xmp.clone(), moved_xmp.clone()),
            ],
            &mut summary,
            &mut shoot.manifest_dirty,
            move_file_no_overwrite,
        );
        assert!(fatal.is_none());
        assert!(summary.errors.is_empty());
        assert!(orig_jpg.is_file() && orig_raw.is_file() && orig_xmp.is_file());
        assert!(!moved_jpg.exists() && !moved_raw.exists() && !moved_xmp.exists());
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(orig_jpg.as_path())
        );
        assert_eq!(
            shoot.photos[0].raw_path.as_deref(),
            Some(orig_raw.as_path())
        );
        assert!(!shoot.photos[0].mark_dirty);
        assert!(!shoot.manifest_dirty);

        // Sidecar rollback collision records error, marks dirty, and keeps jpeg_path/raw_path intact.
        let mut collision_summary = ExecuteSummary::default();
        let fatal2 = apply_pair_rollback(
            root,
            &mut shoot.photos[0],
            vec![(FileRole::Sidecar, orig_xmp, moved_xmp)],
            &mut collision_summary,
            &mut shoot.manifest_dirty,
            |_from, _to| Ok(MoveOutcome::Collision),
        );
        assert!(fatal2.is_none());
        assert_eq!(collision_summary.errors.len(), 1);
        assert!(collision_summary.errors[0].contains("failed to roll back"));
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(orig_jpg.as_path())
        );
        assert_eq!(
            shoot.photos[0].raw_path.as_deref(),
            Some(orig_raw.as_path())
        );
        assert!(shoot.photos[0].mark_dirty);
        assert!(shoot.manifest_dirty);
    }

    #[test]
    fn execute_moves_primary_once_exports_variants_and_cleans_deleted_variant_export() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("A.JPG"), 120);
        write_dummy_raw(&root.join("A.RAF"));

        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        shoot.set_edit(
            0,
            EditParams {
                exposure_ev: 0.4,
                ..Default::default()
            },
        );
        let v1 = shoot.create_variant(0, true).unwrap();
        let v2 = shoot.create_variant(0, false).unwrap();
        shoot.set_edit(
            v2,
            EditParams {
                rotate_90: 1,
                ..Default::default()
            },
        );
        shoot.set_mark(0, Mark::Keep);

        let s1 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s1.moved, 1);
        assert_eq!(s1.exported, 3);
        assert!(s1.conflicts.is_empty());
        assert!(s1.errors.is_empty());
        assert!(root.join("selected/A.JPG").is_file());
        assert!(root.join("selected/A.RAF").is_file());
        assert!(root.join("exported/social/A.jpg").is_file());
        assert!(root.join("exported/social/A_01.jpg").is_file());
        assert!(root.join("exported/social/A_02.jpg").is_file());
        for p in &shoot.photos {
            assert_eq!(p.physical_folder, FolderSlot::Selected);
            assert_eq!(
                p.jpeg_path.as_deref(),
                Some(root.join("selected/A.JPG").as_path())
            );
        }

        // Idempotent second run.
        let s2 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s2.moved, 0);
        assert_eq!(s2.exported, 0);
        assert_eq!(s2.skipped, 3);

        // Delete variant _01 and re-execute -> removes only A_01.jpg.
        shoot.delete_variant(v1).unwrap();
        let s3 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s3.removed_exports, 1);
        assert!(root.join("exported/social/A.jpg").is_file());
        assert!(!root.join("exported/social/A_01.jpg").exists());
        assert!(root.join("exported/social/A_02.jpg").is_file());
    }
}
