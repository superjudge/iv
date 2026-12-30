//! Safety-validated Shoot Plan derivation and manifest-commit helpers.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::ExportPreset;
use crate::decode::is_supported_ext;
use crate::export::{compute_export_fingerprint, export_filename};
use crate::fs_atomic::{
    TargetLeafKind, ensure_no_symlink_components, is_fatal_storage_error, is_safe_path_component,
};
use crate::model::{EditParams, FolderSlot, Mark};
use crate::shoot::{PhotoItem, Shoot, ensure_slot_dir_no_symlink, path_folder_slot, slot_dir};

const SIDECAR_EXTENSIONS: &[&str] = &["xmp", "gcd", "pp3", "arp", "dop"];

fn is_sidecar_ext(ext: &str) -> bool {
    SIDECAR_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

fn parse_dt_variant_stem(stem: &str) -> Option<(&str, &str)> {
    let (base, digits) = stem.rsplit_once('_')?;
    if base.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((base, digits))
}

#[derive(Default)]
struct SlotSidecarIndex {
    photo_stems: HashSet<String>,
    by_prefix: HashMap<String, Vec<PathBuf>>,
    dt_variants: HashMap<(String, String), Vec<(String, PathBuf)>>,
}

impl SlotSidecarIndex {
    fn collect_for_photo_file(
        &self,
        photo_key: &str,
        photo_path: &Path,
        shoot_photo_keys: &HashSet<&str>,
        out: &mut Vec<PathBuf>,
    ) {
        if let Some(file_name) = photo_path.file_name().and_then(|n| n.to_str())
            && let Some(matches) = self.by_prefix.get(&file_name.to_lowercase())
        {
            out.extend(matches.iter().cloned());
        }
        if let Some(matches) = self.by_prefix.get(photo_key) {
            out.extend(matches.iter().cloned());
        }
        if let Some(ext) = photo_path.extension().and_then(|e| e.to_str())
            && let Some(variants) = self
                .dt_variants
                .get(&(photo_key.to_string(), ext.to_lowercase()))
        {
            for (variant_stem, path) in variants {
                if !self.photo_stems.contains(variant_stem)
                    && !shoot_photo_keys.contains(variant_stem.as_str())
                {
                    out.push(path.clone());
                }
            }
        }
    }
}

fn scan_slot_sidecars(root: &Path, slot: FolderSlot) -> std::io::Result<SlotSidecarIndex> {
    let dir = slot_dir(root, slot);
    let read_dir = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(err) if is_fatal_storage_error(root, &err) => return Err(err),
        Err(err) if slot != FolderSlot::Root && err.kind() == ErrorKind::NotFound => {
            return Ok(SlotSidecarIndex::default());
        }
        Err(_) if slot != FolderSlot::Root && !dir.is_dir() => {
            return Ok(SlotSidecarIndex::default());
        }
        Err(err) => return Err(err),
    };

    let mut entries = match read_dir.collect::<Result<Vec<_>, _>>() {
        Ok(entries) => entries,
        Err(err) if is_fatal_storage_error(root, &err) => return Err(err),
        Err(err) => return Err(err),
    };
    entries.sort_by_key(|e| e.file_name());

    let mut index = SlotSidecarIndex::default();
    for entry in entries {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();

        // Track visible photo stems (following symlinks to files, matching `is_visible_photo_entry`)
        // so symlinked photos still guard against false darktable duplicate-variant claims.
        if (ft.is_file() || (ft.is_symlink() && path.is_file()))
            && let Some(ext) = path.extension().and_then(|e| e.to_str())
            && is_supported_ext(ext)
            && let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
        {
            index.photo_stems.insert(stem.to_lowercase());
        }

        // Sidecars must be regular files (never symlinks or directories).
        if !ft.is_file() {
            continue;
        }
        let Some((prefix, ext)) = name_str.rsplit_once('.') else {
            continue;
        };
        if prefix.is_empty() || !is_sidecar_ext(ext) {
            continue;
        }
        index
            .by_prefix
            .entry(prefix.to_lowercase())
            .or_default()
            .push(path.clone());

        if ext.eq_ignore_ascii_case("xmp")
            && let Some((inner_stem, inner_ext)) = prefix.rsplit_once('.')
            && !inner_stem.is_empty()
            && is_supported_ext(inner_ext)
            && let Some((base, _digits)) = parse_dt_variant_stem(inner_stem)
        {
            index
                .dt_variants
                .entry((base.to_lowercase(), inner_ext.to_lowercase()))
                .or_default()
                .push((inner_stem.to_lowercase(), path));
        }
    }

    Ok(index)
}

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
    Sidecar,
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
        let (jpeg_path, raw_path, source_key) = {
            let photo = &mut shoot.photos[self.photo.0];
            for file in &self.files {
                match file.role {
                    FileRole::Jpeg => photo.jpeg_path = Some(file.dst.clone()),
                    FileRole::Raw => photo.raw_path = Some(file.dst.clone()),
                    FileRole::Sidecar => {}
                }
            }
            photo.physical_folder = self.target;
            photo.last_executed_folder = Some(self.target);
            photo.mark_dirty = false;
            (
                photo.jpeg_path.clone(),
                photo.raw_path.clone(),
                photo.source_key().to_string(),
            )
        };
        for sibling in &mut shoot.photos {
            if sibling.is_variant() && sibling.source_key() == source_key {
                sibling.jpeg_path = jpeg_path.clone();
                sibling.raw_path = raw_path.clone();
                sibling.physical_folder = self.target;
                sibling.last_executed_folder = Some(self.target);
                sibling.mark_dirty = false;
            }
        }
        shoot.manifest_dirty = true;
    }

    pub(crate) fn sync_variant_siblings(&self, shoot: &mut Shoot) {
        let (source_key, jpeg_path, raw_path, physical_folder, last_executed_folder, mark_dirty) = {
            let p = &shoot.photos[self.photo.0];
            (
                p.source_key().to_string(),
                p.jpeg_path.clone(),
                p.raw_path.clone(),
                p.physical_folder,
                p.last_executed_folder,
                p.mark_dirty,
            )
        };
        for sibling in &mut shoot.photos {
            if sibling.is_variant() && sibling.source_key() == source_key {
                sibling.jpeg_path = jpeg_path.clone();
                sibling.raw_path = raw_path.clone();
                sibling.physical_folder = physical_folder;
                sibling.last_executed_folder = last_executed_folder;
                sibling.mark_dirty = mark_dirty;
            }
        }
    }

    pub(crate) fn rollback_target_mut<'a>(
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
            let source_key = {
                let photo = &mut shoot.photos[photo_ref.0];
                photo.physical_folder = target;
                photo.last_executed_folder = Some(target);
                photo.mark_dirty = false;
                photo.source_key().to_string()
            };
            for sibling in &mut shoot.photos {
                if sibling.is_variant() && sibling.source_key() == source_key {
                    sibling.physical_folder = target;
                    sibling.last_executed_folder = Some(target);
                    sibling.mark_dirty = false;
                }
            }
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
    ExportFilenameCollision {
        stem: String,
        preset_name: String,
        filename: String,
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
            Self::SymlinkedSlot { stem, slot, detail } => {
                write!(f, "refusing symlinked slot {slot:?} for '{stem}': {detail}")
            }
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
            Self::ExportFilenameCollision {
                stem,
                preset_name,
                filename,
            } => write!(
                f,
                "refusing variant export '{stem}' ({preset_name}): filename '{filename}' collides with another photo"
            ),
        }
    }
}

pub(crate) fn ensure_root_accessible(root: &Path) -> std::io::Result<()> {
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

/// Validates that `exported/<preset_name>/<filename>` uses safe path segments and contains no symlinks.
/// Returns `Ok(None)` if valid, `Ok(Some(refusal))` for non-fatal refusals, or `Err(err)` for fatal storage errors.
fn validate_export_target<S>(
    root: &Path,
    stem: Option<&str>,
    preset_name: &str,
    filename: &str,
    symlink_check: &mut S,
) -> std::io::Result<Option<PlanRefusal>>
where
    S: FnMut(&Path, &[&str], TargetLeafKind) -> std::io::Result<()>,
{
    if !is_safe_path_component(preset_name) || !is_safe_path_component(filename) {
        return Ok(Some(PlanRefusal::UnsafePath {
            preset_name: preset_name.to_string(),
            filename: Some(filename.to_string()),
            stem: stem.map(str::to_string),
        }));
    }
    if let Err(err) = symlink_check(
        root,
        &["exported", preset_name, filename],
        TargetLeafKind::RegularFile,
    ) {
        if is_fatal_storage_error(root, &err) {
            return Err(err);
        }
        return Ok(Some(PlanRefusal::SymlinkedTarget {
            preset_name: preset_name.to_string(),
            filename: filename.to_string(),
            stem: stem.map(str::to_string),
            detail: err.to_string(),
        }));
    }
    Ok(None)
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
        let shoot_photo_keys: HashSet<&str> = shoot.photos.iter().map(|p| p.key.as_str()).collect();
        let mut slot_indexes: HashMap<FolderSlot, SlotSidecarIndex> = HashMap::new();
        let mut plan = MovePlan::default();
        for (idx, photo) in shoot.photos.iter().enumerate() {
            if photo.is_variant() {
                continue;
            }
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

            // Reject symlinked target or source Slot directories before scanning or probing.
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

            // Discover companion sidecars in each moving source file's verified non-symlink Slot.
            let photo_sources: Vec<(Option<FolderSlot>, PathBuf)> = files
                .iter()
                .map(|f| (path_folder_slot(&shoot.root, &f.src), f.src.clone()))
                .collect();
            let mut sidecar_paths: Vec<PathBuf> = Vec::new();
            for (src_slot_opt, src_path) in photo_sources {
                let Some(src_slot) = src_slot_opt else {
                    continue;
                };
                let index = match slot_indexes.entry(src_slot) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(scan_slot_sidecars(&shoot.root, src_slot)?),
                };
                index.collect_for_photo_file(
                    &photo.key,
                    &src_path,
                    &shoot_photo_keys,
                    &mut sidecar_paths,
                );
            }
            sidecar_paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));
            sidecar_paths.dedup();
            for src in sidecar_paths {
                if let Some(file_name) = src.file_name() {
                    files.push(FileMove {
                        role: FileRole::Sidecar,
                        src: src.clone(),
                        dst: target_dir.join(file_name),
                    });
                }
            }

            // Non-following destination collision probe (catches intra-op duplicates, regular files,
            // dirs, and dangling symlinks).
            let mut seen_dsts: HashSet<&Path> = HashSet::with_capacity(files.len());
            let mut collided_dst = None;
            for file in &files {
                if !seen_dsts.insert(file.dst.as_path()) {
                    collided_dst = Some(file.dst.clone());
                    break;
                }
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
        let mut symlink_check = ensure_no_symlink_components;

        let mut push_if_valid = |origin: CleanupOrigin,
                                 stem: Option<&str>,
                                 preset_name: &str,
                                 filename: &str|
         -> std::io::Result<()> {
            if let Some(refusal) = validate_export_target(
                &shoot.root,
                stem,
                preset_name,
                filename,
                &mut symlink_check,
            )? {
                plan.refusals.push(refusal);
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
            push_if_valid(CleanupOrigin::Orphan, None, preset_name, filename)?;
        }

        for (idx, photo) in shoot.photos.iter().enumerate() {
            if (photo.mark == Mark::Keep && photo.jpeg_path.is_some()) || photo.exports.is_empty() {
                continue;
            }
            for (preset_name, rec) in &photo.exports {
                push_if_valid(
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

        // Pre-claim kept JPEG Primary export filenames so a real photo's stem always wins over a
        // colliding Variant suffix (e.g. real `DSCF0001_01.JPG` vs Variant `_01` of `DSCF0001.JPG`).
        let mut claimed_targets: HashSet<(String, String)> = HashSet::new();
        for photo in &shoot.photos {
            if photo.is_variant() || photo.mark != Mark::Keep || photo.jpeg_path.is_none() {
                continue;
            }
            for &preset in &enabled_presets {
                let filename = export_filename(&photo.stem, preset.format);
                claimed_targets.insert((preset.name.to_lowercase(), filename.to_lowercase()));
            }
        }

        for (idx, photo) in shoot.photos.iter().enumerate() {
            if photo.mark != Mark::Keep {
                continue;
            }
            let Some(src_jpeg) = photo.jpeg_path.as_deref() else {
                continue;
            };
            let export_stem = photo.export_stem();

            for &preset in &enabled_presets {
                let expected_filename = export_filename(&export_stem, preset.format);
                if photo.is_variant()
                    && !claimed_targets
                        .insert((preset.name.to_lowercase(), expected_filename.to_lowercase()))
                {
                    plan.refusals.push(PlanRefusal::ExportFilenameCollision {
                        stem: export_stem.clone(),
                        preset_name: preset.name.clone(),
                        filename: expected_filename,
                    });
                    continue;
                }
                let old_filename = photo.exports.get(&preset.name).and_then(|rec| {
                    (rec.filename != expected_filename).then(|| rec.filename.clone())
                });
                if let Some(refusal) = validate_export_target(
                    &shoot.root,
                    Some(&export_stem),
                    &preset.name,
                    &expected_filename,
                    &mut symlink_check,
                )? {
                    plan.refusals.push(refusal);
                    continue;
                }
                if let Some(ref old_name) = old_filename
                    && let Some(refusal) = validate_export_target(
                        &shoot.root,
                        Some(&export_stem),
                        &preset.name,
                        old_name,
                        &mut symlink_check,
                    )?
                {
                    plan.refusals.push(refusal);
                    continue;
                }

                let fingerprint = match fingerprint_fn(src_jpeg, &photo.edit, preset) {
                    Ok(fp) => fp,
                    Err(err) if is_fatal_storage_error(&shoot.root, &err) => return Err(err),
                    Err(err) => {
                        plan.refusals.push(PlanRefusal::FingerprintError {
                            stem: export_stem.clone(),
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
                    stem: export_stem.clone(),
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

        // rollback_target_mut returns disjoint borrow without cloning shoot.root.
        let (r, p, dirty) = mv.rollback_target_mut(&mut shoot);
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

        let b_social = plan
            .ops
            .iter()
            .find(|op| op.stem == "B" && op.preset.name == "social")
            .unwrap();
        assert_eq!(b_social.preset.quality, 88);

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
        // 1 actionable stale export cleanup + 1 unsafe stale export cleanup (refused, not counted)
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

    #[test]
    fn plan_moves_includes_companion_sidecars_across_patterns_and_skips_symlinks_and_unknown_exts()
    {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("A.JPG"));
        std::fs::write(root.join("A.RAF"), b"RAW").unwrap();
        // Companion sidecars across all built-in extensions (mixed case).
        std::fs::write(root.join("A.xmp"), b"stem-xmp").unwrap();
        std::fs::write(root.join("A.RAF.GCD"), b"raw-gcd").unwrap();
        std::fs::write(root.join("A.JPG.pp3"), b"jpg-pp3").unwrap();
        std::fs::write(root.join("A.arp"), b"stem-arp").unwrap();
        std::fs::write(root.join("A.RAF.dop"), b"raw-dop").unwrap();
        // Darktable duplicate variants (no separate A_01 / A_02 photo exists).
        std::fs::write(root.join("A_01.RAF.xmp"), b"dt-01").unwrap();
        std::fs::write(root.join("A_02.raf.XMP"), b"dt-02").unwrap();
        // Non-matching / ignored files.
        std::fs::write(root.join("A.txt"), b"ignore-txt").unwrap();
        std::fs::write(root.join(".A.xmp"), b"ignore-dotfile").unwrap();
        std::fs::write(root.join("B.RAF.xmp"), b"ignore-other").unwrap();
        std::fs::write(root.join("A_01.dop"), b"ignore-non-xmp-variant").unwrap();
        #[cfg(unix)]
        {
            let outside_sidecar = dir.path().join("outside.xmp");
            std::fs::write(&outside_sidecar, b"symlink-target").unwrap();
            std::os::unix::fs::symlink(&outside_sidecar, root.join("A.JPG.xmp")).unwrap();
        }

        let mut shoot = open_shoot(root).unwrap();
        let a_idx = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        shoot.set_mark(a_idx, Mark::Keep);

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert_eq!(plan.ops().len(), 1);
        assert!(plan.conflicts().is_empty());
        assert!(plan.refusals().is_empty());

        let mv = &plan.ops()[0];
        assert_eq!(mv.files()[0].role, FileRole::Jpeg);
        assert_eq!(mv.files()[1].role, FileRole::Raw);
        let sidecar_names: Vec<&str> = mv.files()[2..]
            .iter()
            .map(|f| {
                assert_eq!(f.role, FileRole::Sidecar);
                f.src.file_name().unwrap().to_str().unwrap()
            })
            .collect();
        // Sorted and deduplicated (A.xmp and A.arp appear once despite matching both JPEG and RAW).
        assert_eq!(
            sidecar_names,
            vec![
                "A.JPG.pp3",
                "A.RAF.GCD",
                "A.RAF.dop",
                "A.arp",
                "A.xmp",
                "A_01.RAF.xmp",
                "A_02.raf.XMP",
            ]
        );

        mv.commit_moved(&mut shoot);
        assert_eq!(
            shoot.photos[a_idx].jpeg_path.as_deref(),
            Some(root.join("selected/A.JPG").as_path())
        );
        assert_eq!(
            shoot.photos[a_idx].raw_path.as_deref(),
            Some(root.join("selected/A.RAF").as_path())
        );
    }

    #[test]
    fn plan_moves_protects_darktable_variant_when_separate_photo_exists() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("A.RAF"), b"RAW-A").unwrap();
        // Same-slot separate photo A_01.
        std::fs::write(root.join("A_01.RAF"), b"RAW-A01").unwrap();
        std::fs::write(root.join("A_01.RAF.xmp"), b"belongs-to-A01").unwrap();
        // Cross-slot separate photo A_02 (already in selected/).
        std::fs::create_dir_all(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/A_02.RAF"), b"RAW-A02").unwrap();
        std::fs::write(root.join("A_02.RAF.xmp"), b"belongs-to-cross-slot-A02").unwrap();
        // True darktable duplicate variant A_03 (no separate photo anywhere).
        std::fs::write(root.join("A_03.RAF.xmp"), b"variant-of-A").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let a_idx = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        shoot.set_mark(a_idx, Mark::Reject);

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert_eq!(plan.ops().len(), 1);
        let sidecar_names: Vec<&str> = plan.ops()[0].files()[1..]
            .iter()
            .map(|f| f.src.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(sidecar_names, vec!["A_03.RAF.xmp"]);
    }

    #[test]
    fn plan_moves_detects_sidecar_destination_collision_and_split_pair_collision() {
        // Case A: regular file and dangling symlink at destination sidecar path.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("A.JPG"));
        std::fs::write(root.join("A.xmp"), b"src-xmp").unwrap();
        std::fs::create_dir_all(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/A.xmp"), b"existing-xmp").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert!(plan.ops().is_empty());
        assert_eq!(plan.conflicts().len(), 1);
        assert_eq!(plan.conflicts()[0].stem, "A");
        assert_eq!(plan.conflicts()[0].dst, root.join("selected/A.xmp"));

        #[cfg(unix)]
        {
            std::fs::remove_file(root.join("selected/A.xmp")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("missing.xmp"), root.join("selected/A.xmp"))
                .unwrap();
            let plan = ShootPlan::plan_moves(&shoot).unwrap();
            assert!(plan.ops().is_empty());
            assert_eq!(plan.conflicts().len(), 1);
            assert_eq!(plan.conflicts()[0].dst, root.join("selected/A.xmp"));
        }

        // Case B: split-pair photo with A.xmp in both Root and rejected/ targeting selected/.
        let split_dir = TempDir::new().unwrap();
        let split_root = split_dir.path();
        write_jpeg(&split_root.join("A.JPG"));
        std::fs::write(split_root.join("A.xmp"), b"root-xmp").unwrap();
        std::fs::create_dir_all(split_root.join("rejected")).unwrap();
        std::fs::write(split_root.join("rejected/A.RAF"), b"RAW-A").unwrap();
        std::fs::write(split_root.join("rejected/A.xmp"), b"rej-xmp").unwrap();

        let mut split_shoot = open_shoot(split_root).unwrap();
        split_shoot.set_mark(0, Mark::Keep);
        let split_plan = ShootPlan::plan_moves(&split_shoot).unwrap();
        assert!(split_plan.ops().is_empty());
        assert_eq!(split_plan.conflicts().len(), 1);
        assert_eq!(split_plan.conflicts()[0].stem, "A");
        assert_eq!(
            split_plan.conflicts()[0].dst,
            split_root.join("selected/A.xmp")
        );
    }

    #[test]
    fn plan_moves_handles_dotted_stem_sidecars() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("2026.01.01_shot.JPG"));
        std::fs::write(root.join("2026.01.01_shot.xmp"), b"stem-xmp").unwrap();
        std::fs::write(root.join("2026.01.01_shot.JPG.xmp"), b"full-xmp").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);

        let plan = ShootPlan::plan_moves(&shoot).unwrap();
        assert_eq!(plan.ops().len(), 1);
        let names: Vec<&str> = plan.ops()[0]
            .files()
            .iter()
            .map(|f| f.src.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "2026.01.01_shot.JPG",
                "2026.01.01_shot.JPG.xmp",
                "2026.01.01_shot.xmp",
            ]
        );
    }

    #[test]
    fn plan_exports_refuses_variant_filename_colliding_with_real_primary_photo() {
        use crate::test_fixtures::sample_presets;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/A.JPG"));
        write_jpeg(&root.join("selected/A_01.JPG"));

        let mut presets = sample_presets();
        presets[0].enabled = true; // social (jpeg)
        presets[1].enabled = false;

        let mut shoot = open_shoot(root).unwrap();
        let a_idx = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        let _ = shoot.create_variant(a_idx, false).unwrap();

        let plan = ShootPlan::plan_exports(&shoot, &presets).unwrap();
        let exported_stems: Vec<&str> = plan.ops.iter().map(|op| op.stem.as_str()).collect();
        assert_eq!(exported_stems, vec!["A", "A_01"]);
        assert_eq!(plan.refusals.len(), 1);
        assert!(matches!(
            &plan.refusals[0],
            PlanRefusal::ExportFilenameCollision { stem, filename, .. }
                if stem == "A_01" && filename == "A_01.jpg"
        ));
    }
}
