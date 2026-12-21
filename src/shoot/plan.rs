//! Safety-validated Shoot Plan derivation and manifest-commit helpers.

use std::collections::HashSet;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::{ExportPreset, is_safe_path_component};
use crate::export::{compute_export_fingerprint, export_filename};
use crate::model::{EditParams, FolderSlot, Mark};
use crate::shoot::{
    PhotoItem, Shoot, TargetLeafKind, ensure_no_symlink_components, ensure_slot_dir_no_symlink,
    is_fatal_storage_error, path_folder_slot, slot_dir,
};

/// Private handle referencing a `PhotoItem` in `Shoot::photos` without exposing raw indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhotoRef(usize);

/// Combined read-only Shoot Plan counts across all three execution phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ShootPlan {
    pub(crate) moves: usize,
    pub(crate) cleanups: usize,
    pub(crate) exports: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileRole {
    Jpeg,
    Raw,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileMove {
    pub(crate) role: FileRole,
    pub(crate) src: PathBuf,
    pub(crate) dst: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MoveConflict {
    pub(crate) stem: String,
    pub(crate) dst: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedMove {
    photo: PhotoRef,
    stem: String,
    target: FolderSlot,
    target_dir: PathBuf,
    files: Vec<FileMove>,
}

impl PlannedMove {
    pub(crate) fn stem(&self) -> &str {
        &self.stem
    }

    pub(crate) fn target(&self) -> FolderSlot {
        self.target
    }

    pub(crate) fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    pub(crate) fn files(&self) -> &[FileMove] {
        &self.files
    }

    pub(crate) fn commit_moved(&self, shoot: &mut Shoot) {
        let photo = &mut shoot.photos[self.photo.0];
        for file in &self.files {
            match file.role {
                FileRole::Jpeg => photo.jpeg_path = Some(file.dst.clone()),
                FileRole::Raw => photo.raw_path = Some(file.dst.clone()),
            }
        }
        photo.physical_folder = self.target;
        photo.last_executed_folder = Some(self.target);
        photo.mark_dirty = false;
        shoot.manifest_dirty = true;
    }

    pub(crate) fn target_mut<'a>(
        &self,
        shoot: &'a mut Shoot,
    ) -> (&'a Path, &'a mut PhotoItem, &'a mut bool) {
        (
            &shoot.root,
            &mut shoot.photos[self.photo.0],
            &mut shoot.manifest_dirty,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct MovePlan {
    ops: Vec<PlannedMove>,
    in_place: Vec<(PhotoRef, FolderSlot)>,
    conflicts: Vec<MoveConflict>,
    refusals: Vec<PlanRefusal>,
}

impl MovePlan {
    pub(crate) fn ops(&self) -> &[PlannedMove] {
        &self.ops
    }

    #[cfg(test)]
    pub(crate) fn conflicts(&self) -> &[MoveConflict] {
        &self.conflicts
    }

    #[cfg(test)]
    pub(crate) fn refusals(&self) -> &[PlanRefusal] {
        &self.refusals
    }

    #[cfg(test)]
    pub(crate) fn in_place_count(&self) -> usize {
        self.in_place.len()
    }

    pub(crate) fn apply_in_place(
        self,
        shoot: &mut Shoot,
    ) -> (Vec<PlannedMove>, Vec<MoveConflict>, Vec<PlanRefusal>) {
        for (photo_ref, target) in self.in_place {
            let photo = &mut shoot.photos[photo_ref.0];
            photo.physical_folder = target;
            photo.last_executed_folder = Some(target);
            photo.mark_dirty = false;
            shoot.manifest_dirty = true;
        }
        (self.ops, self.conflicts, self.refusals)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CleanupOrigin {
    Orphan,
    PhotoExport(PhotoRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedCleanup {
    origin: CleanupOrigin,
    preset_name: String,
    filename: String,
    path: PathBuf,
}

impl PlannedCleanup {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn commit_removed(&self, shoot: &mut Shoot) {
        match self.origin {
            CleanupOrigin::Orphan => {
                if let Some(pos) = shoot
                    .stale_exports_to_clean
                    .iter()
                    .position(|(p, f)| p == &self.preset_name && f == &self.filename)
                {
                    shoot.stale_exports_to_clean.remove(pos);
                }
            }
            CleanupOrigin::PhotoExport(photo_ref) => {
                shoot.photos[photo_ref.0].exports.remove(&self.preset_name);
            }
        }
        shoot.manifest_dirty = true;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CleanupPlan {
    pub(crate) ops: Vec<PlannedCleanup>,
    pub(crate) refusals: Vec<PlanRefusal>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedExport {
    photo: PhotoRef,
    pub(crate) src_jpeg: PathBuf,
    pub(crate) edit: EditParams,
    pub(crate) preset: ExportPreset,
    pub(crate) out_dir: PathBuf,
    pub(crate) stem: String,
    pub(crate) fingerprint: String,
    superseded_path: Option<PathBuf>,
}

impl PlannedExport {
    pub(crate) fn superseded_path(&self) -> Option<&Path> {
        self.superseded_path.as_deref()
    }

    pub(crate) fn commit_exported(self, shoot: &mut Shoot, filename: String) {
        shoot.photos[self.photo.0].exports.insert(
            self.preset.name,
            crate::shoot::manifest::ExportRecord {
                filename,
                fingerprint: self.fingerprint,
            },
        );
        shoot.manifest_dirty = true;
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ExportPlan {
    pub(crate) ops: Vec<PlannedExport>,
    pub(crate) skipped: usize,
    pub(crate) refusals: Vec<PlanRefusal>,
}

/// Non-fatal refusal encountered while constructing a Shoot Plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanRefusal {
    UnsafePath {
        preset_name: String,
        filename: Option<String>,
        stem: Option<String>,
    },
    SymlinkedSlot {
        stem: String,
        slot: FolderSlot,
        detail: String,
    },
    SymlinkedTarget {
        preset_name: String,
        filename: String,
        stem: Option<String>,
        detail: String,
    },
    FingerprintError {
        stem: String,
        preset_name: String,
        detail: String,
    },
}

impl fmt::Display for PlanRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafePath {
                preset_name,
                filename: None,
                stem: None,
            } => write!(f, "refusing unsafe export preset name {preset_name:?}"),
            Self::UnsafePath {
                preset_name,
                filename: Some(filename),
                stem: None,
            } => write!(
                f,
                "refusing unsafe stale export path ({preset_name:?}, {filename:?})"
            ),
            Self::UnsafePath {
                preset_name,
                filename: Some(filename),
                stem: Some(stem),
            } => write!(
                f,
                "refusing unsafe export filename {filename:?} for '{stem}' ({preset_name})"
            ),
            Self::UnsafePath {
                preset_name,
                filename: None,
                stem: Some(stem),
            } => write!(
                f,
                "refusing unsafe export preset name {preset_name:?} for '{stem}'"
            ),
            Self::SymlinkedSlot { stem, slot, detail } => write!(
                f,
                "refusing symlinked slot folder {slot:?} for '{stem}': {detail}"
            ),
            Self::SymlinkedTarget {
                preset_name,
                filename,
                stem: Some(stem),
                detail,
            } => write!(
                f,
                "refusing symlink export target {filename:?} for '{stem}' ({preset_name}): {detail}"
            ),
            Self::SymlinkedTarget {
                preset_name,
                filename,
                stem: None,
                detail,
            } => write!(
                f,
                "refusing symlink stale export path ({preset_name:?}, {filename:?}): {detail}"
            ),
            Self::FingerprintError {
                stem,
                preset_name,
                detail,
            } => write!(
                f,
                "failed to fingerprint '{stem}' ({preset_name}): {detail}"
            ),
        }
    }
}

fn ensure_root_accessible(root: &Path) -> std::io::Result<()> {
    if !root.is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            format!(
                "shoot root directory is no longer accessible: {}",
                root.display()
            ),
        ));
    }
    Ok(())
}

impl ShootPlan {
    pub(crate) fn summarize(shoot: &Shoot, presets: &[ExportPreset]) -> Self {
        Self {
            moves: Self::plan_moves(shoot).map_or(0, |p| p.ops().len()),
            cleanups: Self::plan_cleanup(shoot).map_or(0, |p| p.ops.len()),
            exports: Self::plan_exports(shoot, presets).map_or(0, |p| p.ops.len()),
        }
    }

    pub(crate) const fn pending_count(self) -> usize {
        self.moves + self.cleanups + self.exports
    }

    pub(crate) fn plan_moves(shoot: &Shoot) -> std::io::Result<MovePlan> {
        ensure_root_accessible(&shoot.root)?;
        let mut plan = MovePlan::default();
        for (idx, photo) in shoot.photos.iter().enumerate() {
            let target = photo.mark.target_folder();
            let target_dir = slot_dir(&shoot.root, target);
            let mut files = Vec::with_capacity(2);
            for (role, path_opt) in [
                (FileRole::Jpeg, photo.jpeg_path.as_deref()),
                (FileRole::Raw, photo.raw_path.as_deref()),
            ] {
                let Some(src) = path_opt else {
                    continue;
                };
                if path_folder_slot(&shoot.root, src) != Some(target)
                    && let Some(file_name) = src.file_name()
                {
                    files.push(FileMove {
                        role,
                        src: src.to_path_buf(),
                        dst: target_dir.join(file_name),
                    });
                }
            }
            if files.is_empty() {
                if photo.physical_folder != target
                    || photo.last_executed_folder != Some(target)
                    || photo.mark_dirty
                {
                    plan.in_place.push((PhotoRef(idx), target));
                }
                continue;
            }

            // Reject symlinked target or source Slot directories before probing destinations.
            let mut symlink_refusal = ensure_slot_dir_no_symlink(&shoot.root, target)
                .err()
                .map(|err| (target, err));
            if symlink_refusal.is_none() {
                for file in &files {
                    if let Some(src_slot) = path_folder_slot(&shoot.root, &file.src)
                        && let Err(err) = ensure_slot_dir_no_symlink(&shoot.root, src_slot)
                    {
                        symlink_refusal = Some((src_slot, err));
                        break;
                    }
                }
            }
            if let Some((slot, err)) = symlink_refusal {
                if is_fatal_storage_error(&shoot.root, &err) {
                    return Err(err);
                }
                plan.refusals.push(PlanRefusal::SymlinkedSlot {
                    stem: photo.stem.clone(),
                    slot,
                    detail: err.to_string(),
                });
                continue;
            }

            // Non-following destination collision probe (catches regular files, dirs, and dangling symlinks).
            let mut collided_dst = None;
            for file in &files {
                match std::fs::symlink_metadata(&file.dst) {
                    Ok(_) => {
                        collided_dst = Some(file.dst.clone());
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) if is_fatal_storage_error(&shoot.root, &err) => return Err(err),
                    Err(_) => {}
                }
            }
            if let Some(dst) = collided_dst {
                plan.conflicts.push(MoveConflict {
                    stem: photo.stem.clone(),
                    dst,
                });
                continue;
            }

            plan.ops.push(PlannedMove {
                photo: PhotoRef(idx),
                stem: photo.stem.clone(),
                target,
                target_dir,
                files,
            });
        }
        Ok(plan)
    }

    pub(crate) fn plan_cleanup(shoot: &Shoot) -> std::io::Result<CleanupPlan> {
        ensure_root_accessible(&shoot.root)?;
        let mut plan = CleanupPlan::default();

        let mut check_one = |origin: CleanupOrigin,
                             stem: Option<&str>,
                             preset_name: &str,
                             filename: &str|
         -> std::io::Result<()> {
            if !is_safe_path_component(preset_name) || !is_safe_path_component(filename) {
                plan.refusals.push(PlanRefusal::UnsafePath {
                    preset_name: preset_name.to_string(),
                    filename: Some(filename.to_string()),
                    stem: stem.map(str::to_string),
                });
                return Ok(());
            }
            if let Err(err) = ensure_no_symlink_components(
                &shoot.root,
                &["exported", preset_name, filename],
                TargetLeafKind::RegularFile,
            ) {
                if is_fatal_storage_error(&shoot.root, &err) {
                    return Err(err);
                }
                plan.refusals.push(PlanRefusal::SymlinkedTarget {
                    preset_name: preset_name.to_string(),
                    filename: filename.to_string(),
                    stem: stem.map(str::to_string),
                    detail: err.to_string(),
                });
                return Ok(());
            }
            plan.ops.push(PlannedCleanup {
                origin,
                preset_name: preset_name.to_string(),
                filename: filename.to_string(),
                path: shoot.root.join("exported").join(preset_name).join(filename),
            });
            Ok(())
        };

        for (preset_name, filename) in &shoot.stale_exports_to_clean {
            check_one(CleanupOrigin::Orphan, None, preset_name, filename)?;
        }

        for (idx, photo) in shoot.photos.iter().enumerate() {
            if (photo.mark == Mark::Keep && photo.jpeg_path.is_some()) || photo.exports.is_empty() {
                continue;
            }
            for (preset_name, rec) in &photo.exports {
                check_one(
                    CleanupOrigin::PhotoExport(PhotoRef(idx)),
                    Some(&photo.stem),
                    preset_name,
                    &rec.filename,
                )?;
            }
        }

        Ok(plan)
    }

    pub(crate) fn plan_exports(
        shoot: &Shoot,
        presets: &[ExportPreset],
    ) -> std::io::Result<ExportPlan> {
        ensure_root_accessible(&shoot.root)?;
        Self::plan_exports_with(
            shoot,
            presets,
            ensure_no_symlink_components,
            compute_export_fingerprint,
        )
    }

    fn plan_exports_with<S, F>(
        shoot: &Shoot,
        presets: &[ExportPreset],
        mut symlink_check: S,
        mut fingerprint_fn: F,
    ) -> std::io::Result<ExportPlan>
    where
        S: FnMut(&Path, &[&str], TargetLeafKind) -> std::io::Result<()>,
        F: FnMut(&Path, &EditParams, &ExportPreset) -> std::io::Result<String>,
    {
        let mut plan = ExportPlan::default();
        let mut seen_names = HashSet::new();
        let mut enabled_presets = Vec::new();
        for preset in presets {
            if !preset.enabled || !seen_names.insert(preset.name.as_str()) {
                continue;
            }
            if !is_safe_path_component(&preset.name) {
                plan.refusals.push(PlanRefusal::UnsafePath {
                    preset_name: preset.name.clone(),
                    filename: None,
                    stem: None,
                });
                continue;
            }
            enabled_presets.push(preset);
        }

        if enabled_presets.is_empty() {
            return Ok(plan);
        }

        for (idx, photo) in shoot.photos.iter().enumerate() {
            if photo.mark != Mark::Keep {
                continue;
            }
            let Some(src_jpeg) = photo.jpeg_path.as_deref() else {
                continue;
            };

            for &preset in &enabled_presets {
                let expected_filename = export_filename(&photo.stem, preset.format);
                if !is_safe_path_component(&expected_filename) {
                    plan.refusals.push(PlanRefusal::UnsafePath {
                        preset_name: preset.name.clone(),
                        filename: Some(expected_filename),
                        stem: Some(photo.stem.clone()),
                    });
                    continue;
                }
                let old_filename = photo.exports.get(&preset.name).and_then(|rec| {
                    (rec.filename != expected_filename).then(|| rec.filename.clone())
                });
                if let Some(ref old_name) = old_filename
                    && !is_safe_path_component(old_name)
                {
                    plan.refusals.push(PlanRefusal::UnsafePath {
                        preset_name: preset.name.clone(),
                        filename: Some(old_name.clone()),
                        stem: Some(photo.stem.clone()),
                    });
                    continue;
                }
                if let Err(err) = symlink_check(
                    &shoot.root,
                    &["exported", &preset.name, &expected_filename],
                    TargetLeafKind::RegularFile,
                ) {
                    if is_fatal_storage_error(&shoot.root, &err) {
                        return Err(err);
                    }
                    plan.refusals.push(PlanRefusal::SymlinkedTarget {
                        preset_name: preset.name.clone(),
                        filename: expected_filename,
                        stem: Some(photo.stem.clone()),
                        detail: err.to_string(),
                    });
                    continue;
                }
                if let Some(ref old_name) = old_filename
                    && let Err(err) = symlink_check(
                        &shoot.root,
                        &["exported", &preset.name, old_name],
                        TargetLeafKind::RegularFile,
                    )
                {
                    if is_fatal_storage_error(&shoot.root, &err) {
                        return Err(err);
                    }
                    plan.refusals.push(PlanRefusal::SymlinkedTarget {
                        preset_name: preset.name.clone(),
                        filename: old_name.clone(),
                        stem: Some(photo.stem.clone()),
                        detail: err.to_string(),
                    });
                    continue;
                }

                let fingerprint = match fingerprint_fn(src_jpeg, &photo.edit, preset) {
                    Ok(fp) => fp,
                    Err(err) if is_fatal_storage_error(&shoot.root, &err) => return Err(err),
                    Err(err) => {
                        plan.refusals.push(PlanRefusal::FingerprintError {
                            stem: photo.stem.clone(),
                            preset_name: preset.name.clone(),
                            detail: err.to_string(),
                        });
                        continue;
                    }
                };

                let out_dir = shoot.root.join("exported").join(&preset.name);
                let is_up_to_date = photo.exports.get(&preset.name).is_some_and(|rec| {
                    !rec.fingerprint.is_empty()
                        && rec.fingerprint == fingerprint
                        && rec.filename == expected_filename
                        && out_dir.join(&rec.filename).is_file()
                });
                if is_up_to_date {
                    plan.skipped += 1;
                    continue;
                }

                let superseded_path = old_filename.map(|old_name| out_dir.join(old_name));
                plan.ops.push(PlannedExport {
                    photo: PhotoRef(idx),
                    src_jpeg: src_jpeg.to_path_buf(),
                    edit: photo.edit,
                    preset: preset.clone(),
                    out_dir,
                    stem: photo.stem.clone(),
                    fingerprint,
                    superseded_path,
                });
            }
        }

        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::Mark;
    use crate::shoot::open_shoot;
    use crate::test_fixtures::write_solid_jpeg;

    fn write_jpeg(path: &Path) {
        write_solid_jpeg(path, 16, 16, [120, 130, 140]);
    }

    #[test]
    fn plan_moves_orders_pair_jpeg_then_raw_commits_and_normalizes_in_place() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("A.JPG"));
        std::fs::write(root.join("A.RAF"), b"RAW").unwrap();
        write_jpeg(&root.join("selected/B.JPG"));

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);
        // Simulate B already in target slot with stale metadata flags.
        shoot.photos[1].physical_folder = FolderSlot::Root;
        shoot.photos[1].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[1].mark_dirty = true;
        shoot.manifest_dirty = false;

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert_eq!(plan.ops().len(), 1);
        assert_eq!(plan.in_place_count(), 1);
        assert!(plan.conflicts().is_empty());
        assert!(plan.refusals().is_empty());

        let (ops, conflicts, refusals) = plan.apply_in_place(&mut shoot);
        assert!(conflicts.is_empty());
        assert!(refusals.is_empty());
        assert_eq!(shoot.photos[1].physical_folder, FolderSlot::Selected);
        assert_eq!(
            shoot.photos[1].last_executed_folder,
            Some(FolderSlot::Selected)
        );
        assert!(!shoot.photos[1].mark_dirty);
        assert!(shoot.manifest_dirty);

        let mv = &ops[0];
        assert_eq!(mv.stem(), "A");
        assert_eq!(mv.target(), FolderSlot::Selected);
        assert_eq!(mv.target_dir(), root.join("selected"));
        assert_eq!(mv.files().len(), 2);
        assert_eq!(mv.files()[0].role, FileRole::Jpeg);
        assert_eq!(mv.files()[0].dst, root.join("selected/A.JPG"));
        assert_eq!(mv.files()[1].role, FileRole::Raw);
        assert_eq!(mv.files()[1].dst, root.join("selected/A.RAF"));

        // target_mut returns disjoint borrow without cloning shoot.root.
        let (r, p, dirty) = mv.target_mut(&mut shoot);
        assert_eq!(r, root);
        assert_eq!(p.stem, "A");
        *dirty = false;

        mv.commit_moved(&mut shoot);
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(root.join("selected/A.JPG").as_path())
        );
        assert_eq!(
            shoot.photos[0].raw_path.as_deref(),
            Some(root.join("selected/A.RAF").as_path())
        );
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(
            shoot.photos[0].last_executed_folder,
            Some(FolderSlot::Selected)
        );
        assert!(!shoot.photos[0].mark_dirty);
        assert!(shoot.manifest_dirty);
    }

    #[test]
    fn plan_moves_handles_split_pair_moving_only_misplaced_side() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/A.JPG"));
        std::fs::write(root.join("A.RAF"), b"RAW").unwrap();

        let shoot = open_shoot(root).unwrap();
        // Mark is inferred Keep because JPEG is in selected/; only RAW needs to move.
        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert_eq!(plan.ops().len(), 1);
        assert_eq!(plan.ops()[0].files().len(), 1);
        assert_eq!(plan.ops()[0].files()[0].role, FileRole::Raw);
        assert_eq!(plan.ops()[0].files()[0].src, root.join("A.RAF"));
        assert_eq!(plan.ops()[0].files()[0].dst, root.join("selected/A.RAF"));
    }

    #[test]
    fn plan_moves_detects_collision_including_dangling_symlink_and_missing_root() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("A.JPG"));

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);
        // Create colliding file after opening shoot so A.JPG stays rooted at `root/A.JPG`.
        write_jpeg(&root.join("selected/A.JPG"));

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert!(plan.ops().is_empty());
        assert_eq!(plan.conflicts().len(), 1);
        assert_eq!(plan.conflicts()[0].stem, "A");
        assert_eq!(plan.conflicts()[0].dst, root.join("selected/A.JPG"));

        #[cfg(unix)]
        {
            // Dangling symlink at destination still counts as a collision (no-follow check).
            std::fs::remove_file(root.join("selected/A.JPG")).unwrap();
            std::os::unix::fs::symlink(
                dir.path().join("does-not-exist.jpg"),
                root.join("selected/A.JPG"),
            )
            .unwrap();
            let plan = ShootPlan::plan_moves(&shoot).unwrap();
            assert!(plan.ops().is_empty());
            assert_eq!(plan.conflicts().len(), 1);
            assert_eq!(plan.conflicts()[0].stem, "A");
        }

        // Unaccessible shoot root returns fatal NotFound.
        let gone_dir = TempDir::new().unwrap();
        let gone_root = gone_dir.path().join("gone");
        write_jpeg(&gone_root.join("B.JPG"));
        let mut gone_shoot = open_shoot(&gone_root).unwrap();
        gone_shoot.set_mark(0, Mark::Keep);
        std::fs::remove_dir_all(&gone_root).unwrap();
        let err = ShootPlan::plan_moves(&gone_shoot).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn plan_moves_refuses_symlinked_source_and_target_slots() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("shoot");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        write_jpeg(&root.join("A.JPG"));
        write_jpeg(&outside.join("B.JPG"));
        std::os::unix::fs::symlink(&outside, root.join("selected")).unwrap();

        let mut shoot = open_shoot(&root).unwrap();
        // A targets symlinked `selected/`
        shoot.set_mark(0, Mark::Keep);
        // B sits inside symlinked `selected/` and targets `rejected/`
        let b_idx = shoot.photos.iter().position(|p| p.stem == "B").unwrap();
        shoot.set_mark(b_idx, Mark::Reject);

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert!(plan.ops().is_empty());
        assert_eq!(plan.refusals().len(), 2);
        assert!(matches!(
            &plan.refusals()[0],
            PlanRefusal::SymlinkedSlot {
                stem,
                slot: FolderSlot::Selected,
                ..
            } if stem == "A"
        ));
        assert!(matches!(
            &plan.refusals()[1],
            PlanRefusal::SymlinkedSlot {
                stem,
                slot: FolderSlot::Selected,
                ..
            } if stem == "B"
        ));
    }

    #[test]
    fn plan_cleanup_collects_orphans_non_keep_raw_only_refusals_and_commits_safely() {
        use crate::shoot::manifest::ExportRecord;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/KEEP.JPG"));
        write_jpeg(&root.join("rejected/REJ.JPG"));
        std::fs::write(root.join("selected/RAWONLY.RAF"), b"RAW").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.stale_exports_to_clean = vec![
            ("social".into(), "orphan.jpg".into()),
            ("../bad".into(), "escape.jpg".into()),
            ("social".into(), "../escape.jpg".into()),
        ];

        // Keep photo with JPEG must NOT be queued for cleanup.
        let keep_idx = shoot.photos.iter().position(|p| p.stem == "KEEP").unwrap();
        shoot.photos[keep_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "KEEP.jpg".into(),
                fingerprint: "fp".into(),
            },
        );

        // Rejected photo with one safe and one unsafe tracked export.
        let rej_idx = shoot.photos.iter().position(|p| p.stem == "REJ").unwrap();
        shoot.photos[rej_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "REJ.jpg".into(),
                fingerprint: "fp".into(),
            },
        );
        shoot.photos[rej_idx].exports.insert(
            "../unsafe".into(),
            ExportRecord {
                filename: "REJ.jpg".into(),
                fingerprint: "fp".into(),
            },
        );

        // RAW-only Keep photo must have its tracked exports cleaned up.
        let raw_idx = shoot
            .photos
            .iter()
            .position(|p| p.stem == "RAWONLY")
            .unwrap();
        shoot.photos[raw_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "RAWONLY.jpg".into(),
                fingerprint: "fp".into(),
            },
        );

        #[cfg(unix)]
        {
            std::fs::create_dir_all(root.join("exported/social")).unwrap();
            let victim = dir.path().join("victim.jpg");
            std::fs::write(&victim, b"keep").unwrap();
            std::os::unix::fs::symlink(&victim, root.join("exported/social/LINK.jpg")).unwrap();
            shoot
                .stale_exports_to_clean
                .push(("social".into(), "LINK.jpg".into()));
        }

        let plan = ShootPlan::plan_cleanup(&shoot).unwrap();
        let planned_paths: Vec<PathBuf> =
            plan.ops.iter().map(|op| op.path().to_path_buf()).collect();
        assert_eq!(
            planned_paths,
            vec![
                root.join("exported/social/orphan.jpg"),
                root.join("exported/social/RAWONLY.jpg"),
                root.join("exported/social/REJ.jpg"),
            ]
        );
        #[cfg(unix)]
        assert_eq!(plan.refusals.len(), 4);
        #[cfg(not(unix))]
        assert_eq!(plan.refusals.len(), 3);

        // Committing only the first op must remove that orphan while keeping refused/unattempted entries.
        shoot.manifest_dirty = false;
        plan.ops[0].commit_removed(&mut shoot);
        assert!(shoot.manifest_dirty);
        assert!(
            !shoot
                .stale_exports_to_clean
                .contains(&("social".into(), "orphan.jpg".into()))
        );
        assert!(
            shoot
                .stale_exports_to_clean
                .contains(&("../bad".into(), "escape.jpg".into()))
        );
        assert!(shoot.photos[rej_idx].exports.contains_key("social"));
        assert!(shoot.photos[rej_idx].exports.contains_key("../unsafe"));

        // Committing PhotoExport removes only that tracked export key.
        plan.ops[2].commit_removed(&mut shoot);
        assert!(!shoot.photos[rej_idx].exports.contains_key("social"));
        assert!(shoot.photos[rej_idx].exports.contains_key("../unsafe"));
        assert!(shoot.photos[keep_idx].exports.contains_key("social"));

        // Missing root returns fatal NotFound.
        let gone_dir = TempDir::new().unwrap();
        let gone_root = gone_dir.path().join("gone");
        std::fs::create_dir_all(&gone_root).unwrap();
        let gone_shoot = open_shoot(&gone_root).unwrap();
        std::fs::remove_dir_all(&gone_root).unwrap();
        assert_eq!(
            ShootPlan::plan_cleanup(&gone_shoot).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn plan_exports_dedups_presets_skips_fresh_detects_missing_superseded_and_commits() {
        use crate::config::ExportFormat;
        use crate::export::compute_export_fingerprint;
        use crate::shoot::manifest::ExportRecord;
        use crate::test_fixtures::sample_presets;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let a_path = root.join("selected/A.JPG");
        write_jpeg(&a_path);
        write_jpeg(&root.join("selected/B.JPG"));
        std::fs::write(root.join("selected/RAW.RAF"), b"RAW").unwrap();
        write_jpeg(&root.join("rejected/REJ.JPG"));

        let mut presets = sample_presets();
        presets[0].enabled = true; // social (Jpeg)
        presets[1].enabled = true; // web (Webp)
        // Duplicate enabled preset name must be deduplicated (first wins).
        let mut dup = presets[0].clone();
        dup.quality = 50;
        presets.push(dup);
        // Unsafe preset name must produce UnsafePath refusal without probing exported/.
        let mut bad_preset = presets[0].clone();
        bad_preset.name = "../escape".into();
        presets.push(bad_preset);

        let mut shoot = open_shoot(root).unwrap();
        let a_idx = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        let b_idx = shoot.photos.iter().position(|p| p.stem == "B").unwrap();

        // A/social is up to date on disk -> skipped.
        let fp_a_social =
            compute_export_fingerprint(&a_path, &shoot.photos[a_idx].edit, &presets[0]).unwrap();
        std::fs::create_dir_all(root.join("exported/social")).unwrap();
        std::fs::write(root.join("exported/social/A.jpg"), b"cached").unwrap();
        shoot.photos[a_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "A.jpg".into(),
                fingerprint: fp_a_social,
            },
        );

        // A/web has matching fingerprint but missing on-disk file -> queued.
        let fp_a_web =
            compute_export_fingerprint(&a_path, &shoot.photos[a_idx].edit, &presets[1]).unwrap();
        shoot.photos[a_idx].exports.insert(
            "web".into(),
            ExportRecord {
                filename: "A.webp".into(),
                fingerprint: fp_a_web,
            },
        );

        // B/web has superseded old filename (A/format changed from jpg -> webp).
        shoot.photos[b_idx].exports.insert(
            "web".into(),
            ExportRecord {
                filename: "B.jpg".into(),
                fingerprint: "old".into(),
            },
        );

        let plan = ShootPlan::plan_exports(&shoot, &presets).unwrap();
        assert_eq!(plan.skipped, 1);
        assert_eq!(plan.ops.len(), 3); // A/web, B/social, B/web
        assert_eq!(plan.refusals.len(), 1);
        assert!(matches!(
            &plan.refusals[0],
            PlanRefusal::UnsafePath {
                preset_name,
                filename: None,
                stem: None,
            } if preset_name == "../escape"
        ));

        let b_web = plan
            .ops
            .iter()
            .find(|op| op.stem == "B" && op.preset.name == "web")
            .unwrap();
        assert_eq!(
            b_web.superseded_path(),
            Some(root.join("exported/web/B.jpg").as_path())
        );

        // commit_exported updates the photo's exports map and marks manifest dirty.
        let a_web = plan
            .ops
            .into_iter()
            .find(|op| op.stem == "A" && op.preset.name == "web")
            .unwrap();
        assert_eq!(a_web.preset.format, ExportFormat::Webp);
        shoot.manifest_dirty = false;
        a_web.commit_exported(&mut shoot, "A.webp".into());
        assert!(shoot.manifest_dirty);
        assert_eq!(shoot.photos[a_idx].exports["web"].filename, "A.webp");
    }

    #[test]
    fn plan_exports_refuses_unsafe_superseded_symlink_targets_and_fingerprint_errors() {
        use crate::shoot::manifest::ExportRecord;
        use crate::test_fixtures::sample_presets;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/BADOLD.JPG"));
        write_jpeg(&root.join("selected/MISSING_SRC.JPG"));
        write_jpeg(&root.join("selected/LINKED.JPG"));

        let mut presets = sample_presets();
        presets[0].enabled = true; // social
        presets[1].enabled = false;

        let mut shoot = open_shoot(root).unwrap();
        let badold_idx = shoot
            .photos
            .iter()
            .position(|p| p.stem == "BADOLD")
            .unwrap();
        shoot.photos[badold_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "../evil.jpg".into(),
                fingerprint: "fp".into(),
            },
        );

        let missing_idx = shoot
            .photos
            .iter()
            .position(|p| p.stem == "MISSING_SRC")
            .unwrap();
        std::fs::remove_file(root.join("selected/MISSING_SRC.JPG")).unwrap();

        #[cfg(unix)]
        {
            std::fs::create_dir_all(root.join("exported/social")).unwrap();
            let victim = dir.path().join("victim.jpg");
            std::fs::write(&victim, b"keep").unwrap();
            std::os::unix::fs::symlink(&victim, root.join("exported/social/LINKED.jpg")).unwrap();
        }

        let plan = ShootPlan::plan_exports(&shoot, &presets).unwrap();
        assert_eq!(plan.skipped, 0);
        #[cfg(unix)]
        {
            assert!(plan.ops.is_empty());
            assert_eq!(plan.refusals.len(), 3);
            assert!(plan.refusals.iter().any(
                |r| matches!(r, PlanRefusal::UnsafePath { stem: Some(s), .. } if s == "BADOLD")
            ));
            assert!(plan.refusals.iter().any(
                |r| matches!(r, PlanRefusal::FingerprintError { stem, .. } if stem == "MISSING_SRC")
            ));
            assert!(plan.refusals.iter().any(
                |r| matches!(r, PlanRefusal::SymlinkedTarget { stem: Some(s), .. } if s == "LINKED")
            ));
        }
        #[cfg(not(unix))]
        {
            assert_eq!(plan.ops.len(), 1);
            assert_eq!(plan.refusals.len(), 2);
        }

        // Verify missing shoot root is fatal even for plan_exports.
        let gone_dir = TempDir::new().unwrap();
        let gone_root = gone_dir.path().join("gone");
        std::fs::create_dir_all(&gone_root).unwrap();
        let gone_shoot = open_shoot(&gone_root).unwrap();
        std::fs::remove_dir_all(&gone_root).unwrap();
        assert_eq!(
            ShootPlan::plan_exports(&gone_shoot, &presets)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        let _ = missing_idx;
    }

    #[test]
    fn summarize_counts_only_actionable_ops_and_treats_fatal_phase_errors_as_zero() {
        use crate::export::compute_export_fingerprint;
        use crate::shoot::manifest::ExportRecord;
        use crate::test_fixtures::sample_presets;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("MOVE.JPG"));
        let fresh_path = root.join("selected/FRESH.JPG");
        write_jpeg(&fresh_path);
        write_jpeg(&root.join("selected/COLLIDE.JPG"));
        write_jpeg(&root.join("selected/EXPORT.JPG"));

        let mut presets = sample_presets();
        presets[0].enabled = true; // social
        presets[1].enabled = false;

        let mut shoot = open_shoot(root).unwrap();
        // 1 actionable move
        let move_idx = shoot.photos.iter().position(|p| p.stem == "MOVE").unwrap();
        shoot.set_mark(move_idx, Mark::Reject);
        // 1 in-place normalization (not counted)
        let fresh_idx = shoot.photos.iter().position(|p| p.stem == "FRESH").unwrap();
        shoot.photos[fresh_idx].mark_dirty = true;
        // 1 skipped fresh export (not counted)
        let fp =
            compute_export_fingerprint(&fresh_path, &shoot.photos[fresh_idx].edit, &presets[0])
                .unwrap();
        std::fs::create_dir_all(root.join("exported/social")).unwrap();
        std::fs::write(root.join("exported/social/FRESH.jpg"), b"ok").unwrap();
        shoot.photos[fresh_idx].exports.insert(
            "social".into(),
            ExportRecord {
                filename: "FRESH.jpg".into(),
                fingerprint: fp,
            },
        );
        // 1 colliding move (not counted as a move; still counts its valid Keep export below)
        let collide_idx = shoot
            .photos
            .iter()
            .position(|p| p.stem == "COLLIDE")
            .unwrap();
        shoot.photos[collide_idx].jpeg_path = Some(root.join("COLLIDE.JPG"));
        write_jpeg(&root.join("COLLIDE.JPG"));
        // 1 actionable orphan cleanup + 1 unsafe orphan cleanup (refused, not counted)
        shoot.stale_exports_to_clean = vec![
            ("social".into(), "gone.jpg".into()),
            ("../bad".into(), "escape.jpg".into()),
        ];

        // Actionable: 1 move (MOVE) + 1 cleanup (gone.jpg) + 2 exports (COLLIDE, EXPORT) = 4.
        let summary = ShootPlan::summarize(&shoot, &presets);
        assert_eq!(summary.moves, 1);
        assert_eq!(summary.cleanups, 1);
        assert_eq!(summary.exports, 2);
        assert_eq!(summary.pending_count(), 4);

        // Missing root -> fatal Err on all three phases -> 0 actionable ops.
        let gone_dir = TempDir::new().unwrap();
        let gone_root = gone_dir.path().join("gone");
        write_jpeg(&gone_root.join("A.JPG"));
        let gone_shoot = open_shoot(&gone_root).unwrap();
        std::fs::remove_dir_all(&gone_root).unwrap();
        let gone_summary = ShootPlan::summarize(&gone_shoot, &presets);
        assert_eq!(gone_summary.pending_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn plan_exports_with_aborts_immediately_on_synthetic_fatal_io_error() {
        use crate::test_fixtures::sample_presets;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/A.JPG"));
        write_jpeg(&root.join("selected/B.JPG"));

        let mut presets = sample_presets();
        presets[0].enabled = true;
        let shoot = open_shoot(root).unwrap();

        // Fatal EIO during symlink check aborts immediately on first item.
        let mut symlink_calls = 0usize;
        let err = ShootPlan::plan_exports_with(
            &shoot,
            &presets,
            |_root, _rel, _kind| {
                symlink_calls += 1;
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            },
            |_src, _edit, _preset| Ok("fp".into()),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(symlink_calls, 1);

        // Fatal EIO during fingerprinting aborts immediately on first item.
        let mut fp_calls = 0usize;
        let err = ShootPlan::plan_exports_with(
            &shoot,
            &presets,
            |_root, _rel, _kind| Ok(()),
            |_src, _edit, _preset| {
                fp_calls += 1;
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            },
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(fp_calls, 1);
    }
}
