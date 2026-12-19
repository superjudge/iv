pub mod execute;
pub mod library;
pub mod manifest;

use std::collections::{BTreeMap, HashSet};
use std::fs::DirEntry;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{ExportPreset, is_safe_path_component};
use crate::decode::{ExifHeader, is_jpeg_ext, is_raw_ext, is_supported_ext, read_exif_header};
use crate::export::{compute_export_fingerprint, export_filename};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};

use self::manifest::{
    ExportRecord, MANIFEST_FILENAME, MANIFEST_VERSION, Manifest, PhotoRecord, StaleExportRecord,
    load_manifest, save_manifest_atomic,
};

const ALL_FOLDER_SLOTS: [FolderSlot; 4] = [
    FolderSlot::Selected,
    FolderSlot::Rejected,
    FolderSlot::Trash,
    FolderSlot::Root,
];

/// Errors returned while discovering, loading, reconciling, or persisting shoots.
#[derive(Debug, Error)]
pub enum ShootError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("shoot path is not a directory: {0}")]
    NotADirectory(PathBuf),

    #[error("unsupported manifest version: {0}")]
    UnsupportedManifestVersion(u32),

    #[error("shoot is already being executed by another iv process: {0}")]
    ShootLocked(PathBuf),
}

/// Expected filesystem node kind when validating relative paths without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetLeafKind {
    Dir,
    RegularFile,
}

/// Rejects symlinks or mismatched node kinds along `base/rel_components[..]`, leaving `base` unrestricted.
pub(crate) fn ensure_no_symlink_components(
    base: &Path,
    rel_components: &[&str],
    leaf_kind: TargetLeafKind,
) -> std::io::Result<()> {
    if rel_components.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "relative path component list cannot be empty",
        ));
    }

    let mut cursor = base.to_path_buf();
    for (idx, component) in rel_components.iter().enumerate() {
        cursor.push(component);
        let meta = match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing symlink path component: {}", cursor.display()),
            ));
        }

        let is_last = idx + 1 == rel_components.len();
        if !is_last {
            if !ft.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("expected directory component: {}", cursor.display()),
                ));
            }
        } else {
            match leaf_kind {
                TargetLeafKind::Dir if !ft.is_dir() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("expected directory: {}", cursor.display()),
                    ));
                }
                TargetLeafKind::RegularFile if !ft.is_file() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("expected regular file: {}", cursor.display()),
                    ));
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Ensures a non-root slot directory (`selected/`, `rejected/`, `trash/`) is not a symlink or non-directory.
pub(crate) fn ensure_slot_dir_no_symlink(root: &Path, slot: FolderSlot) -> std::io::Result<()> {
    match slot.subdir_name() {
        Some(sub) => ensure_no_symlink_components(root, &[sub], TargetLeafKind::Dir),
        None => Ok(()),
    }
}

/// Logical photo item formed by pairing case-insensitive stems across JPEG and RAW files.
#[derive(Debug, Clone, PartialEq)]
pub struct PhotoItem {
    pub key: String,
    pub stem: String,
    pub jpeg_path: Option<PathBuf>,
    pub raw_path: Option<PathBuf>,
    pub physical_folder: FolderSlot,
    pub mark: Mark,
    pub last_executed_folder: Option<FolderSlot>,
    pub mark_dirty: bool,
    pub capture_time: Option<NaiveDateTime>,
    pub exif: ExifSummary,
    pub edit: EditParams,
    pub exports: BTreeMap<String, ExportRecord>,
}

impl PhotoItem {
    /// Returns the preferred display/export path (`jpeg_path` falling back to `raw_path`).
    pub fn display_path(&self) -> Option<&Path> {
        self.jpeg_path.as_deref().or(self.raw_path.as_deref())
    }
}

/// Per-mark breakdown counts for a shoot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ShootCounts {
    pub total: usize,
    pub unhandled: usize,
    pub kept: usize,
    pub rejected: usize,
    pub trashed: usize,
}

/// Loaded and reconciled shoot directory with staged in-memory edits and marks.
#[derive(Debug, Clone, PartialEq)]
pub struct Shoot {
    pub root: PathBuf,
    pub photos: Vec<PhotoItem>,
    pub manifest_dirty: bool,
    pub had_manifest_on_disk: bool,
    pub stale_exports_to_clean: Vec<(String, String)>,
}

fn canonical_stem_key(stem: &str) -> String {
    stem.to_lowercase()
}

pub(crate) fn slot_dir(root: &Path, slot: FolderSlot) -> PathBuf {
    match slot.subdir_name() {
        Some(sub) => root.join(sub),
        None => root.to_path_buf(),
    }
}

pub(crate) fn path_folder_slot(root: &Path, file_path: &Path) -> Option<FolderSlot> {
    let parent = file_path.parent()?;
    ALL_FOLDER_SLOTS
        .into_iter()
        .find(|&slot| parent == slot_dir(root, slot))
}

fn is_dir_entry_file(entry: &DirEntry) -> bool {
    entry.file_type().is_ok_and(|ft| {
        if ft.is_symlink() {
            entry.path().is_file()
        } else {
            ft.is_file()
        }
    })
}

pub(crate) fn is_dir_entry_dir(entry: &DirEntry) -> bool {
    entry.file_type().is_ok_and(|ft| {
        if ft.is_symlink() {
            entry.path().is_dir()
        } else {
            ft.is_dir()
        }
    })
}

fn is_visible_photo_entry(entry: &DirEntry) -> bool {
    let name = entry.file_name();
    let Some(name_str) = name.to_str() else {
        return false;
    };
    if name_str.starts_with('.') {
        return false;
    }
    if !is_dir_entry_file(entry) {
        return false;
    }
    Path::new(name_str)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_supported_ext)
}

/// Returns `true` if `dir` directly contains supported images, `.iv.json`, `selected/`, or `rejected/`.
pub fn is_shoot_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == MANIFEST_FILENAME && is_dir_entry_file(&entry) {
            return true;
        }
        if (name_str == "selected" || name_str == "rejected") && is_dir_entry_dir(&entry) {
            return true;
        }
        if is_visible_photo_entry(&entry) {
            return true;
        }
    }

    false
}

struct DiscoveredFile {
    folder: FolderSlot,
    stem: String,
    path: PathBuf,
}

#[derive(Default)]
struct DiscoveredCandidates {
    jpegs: Vec<DiscoveredFile>,
    raws: Vec<DiscoveredFile>,
}

fn push_slot_candidate(
    list: &mut Vec<DiscoveredFile>,
    slot: FolderSlot,
    stem: String,
    path: PathBuf,
) {
    if !list.iter().any(|f| f.folder == slot) {
        list.push(DiscoveredFile {
            folder: slot,
            stem,
            path,
        });
    }
}

fn pair_candidates(
    jpeg: Option<DiscoveredFile>,
    raw: Option<DiscoveredFile>,
) -> Option<(String, FolderSlot, Option<PathBuf>, Option<PathBuf>)> {
    // When JPEG and RAW reside in different folders (e.g., interrupted manual move),
    // prefer the JPEG's folder so execute moves the stray RAW alongside its JPEG.
    match (jpeg, raw) {
        (Some(j), Some(r)) => Some((j.stem, j.folder, Some(j.path), Some(r.path))),
        (Some(j), None) => Some((j.stem, j.folder, Some(j.path), None)),
        (None, Some(r)) => Some((r.stem, r.folder, None, Some(r.path))),
        (None, None) => None,
    }
}

fn scan_disk_photos(root: &Path) -> Result<BTreeMap<String, DiscoveredCandidates>, ShootError> {
    let meta = std::fs::metadata(root)?;
    if !meta.is_dir() {
        return Err(ShootError::NotADirectory(root.to_path_buf()));
    }

    let mut by_key: BTreeMap<String, DiscoveredCandidates> = BTreeMap::new();

    for slot in ALL_FOLDER_SLOTS {
        let dir = slot_dir(root, slot);
        let read_dir = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if slot != FolderSlot::Root && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(_) if slot != FolderSlot::Root && !dir.is_dir() => continue,
            Err(err) => return Err(ShootError::Io(err)),
        };

        let mut entries: Vec<DirEntry> = read_dir.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            if !is_visible_photo_entry(&entry) {
                continue;
            }
            let path = entry.path();
            let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                continue;
            };
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let key = canonical_stem_key(&stem);

            if is_jpeg_ext(ext) {
                let candidates = by_key.entry(key).or_default();
                push_slot_candidate(&mut candidates.jpegs, slot, stem, path);
            } else if is_raw_ext(ext) {
                let candidates = by_key.entry(key).or_default();
                push_slot_candidate(&mut candidates.raws, slot, stem, path);
            }
        }
    }

    Ok(by_key)
}

fn pick_candidate(
    mut files: Vec<DiscoveredFile>,
    preferred: Option<FolderSlot>,
    avoid: Option<FolderSlot>,
) -> Option<DiscoveredFile> {
    if files.is_empty() {
        return None;
    }
    if let Some(slot) = preferred
        && let Some(pos) = files.iter().position(|f| f.folder == slot)
    {
        return Some(files.swap_remove(pos));
    }
    if let Some(avoid_slot) = avoid
        && let Some(pos) = files
            .iter()
            .position(|f| f.folder == FolderSlot::Root && f.folder != avoid_slot)
            .or_else(|| files.iter().position(|f| f.folder != avoid_slot))
    {
        return Some(files.swap_remove(pos));
    }
    files.into_iter().next()
}

struct TrackedPhoto {
    had_jpeg: bool,
    current_folder: Option<FolderSlot>,
    mark: Mark,
    last_executed_folder: Option<FolderSlot>,
    mark_dirty: bool,
    capture_time: Option<NaiveDateTime>,
    exif: ExifSummary,
    edit: EditParams,
    exports: BTreeMap<String, ExportRecord>,
    exif_checked: bool,
}

fn tracked_from_manifest(manifest: Manifest) -> BTreeMap<String, TrackedPhoto> {
    let mut tracked = BTreeMap::new();
    for (raw_key, rec) in manifest.photos {
        let key = if rec.stem.is_empty() {
            canonical_stem_key(&raw_key)
        } else {
            canonical_stem_key(&rec.stem)
        };
        if raw_key == key || !tracked.contains_key(&key) {
            tracked.insert(
                key,
                TrackedPhoto {
                    had_jpeg: false,
                    current_folder: None,
                    mark: rec.mark,
                    last_executed_folder: rec.last_executed_folder,
                    mark_dirty: rec.mark_dirty,
                    exif_checked: rec.capture_time.is_some() || !rec.exif.is_empty(),
                    capture_time: rec.capture_time,
                    exif: rec.exif,
                    edit: rec.edit,
                    exports: rec.exports,
                },
            );
        }
    }
    tracked
}

fn tracked_from_shoot_photos(photos: Vec<PhotoItem>) -> BTreeMap<String, TrackedPhoto> {
    let mut tracked = BTreeMap::new();
    for item in photos {
        tracked.insert(
            item.key,
            TrackedPhoto {
                had_jpeg: item.jpeg_path.is_some(),
                current_folder: Some(item.physical_folder),
                mark: item.mark,
                last_executed_folder: item.last_executed_folder,
                mark_dirty: item.mark_dirty,
                capture_time: item.capture_time,
                exif: item.exif,
                edit: item.edit,
                exports: item.exports,
                exif_checked: true,
            },
        );
    }
    tracked
}

fn compare_photos(a: &PhotoItem, b: &PhotoItem) -> std::cmp::Ordering {
    match (a.capture_time, b.capture_time) {
        (Some(ta), Some(tb)) => ta
            .cmp(&tb)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.stem.cmp(&b.stem)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.key.cmp(&b.key).then_with(|| a.stem.cmp(&b.stem)),
    }
}

type ResolvedTrackedPair = (String, FolderSlot, Option<PathBuf>, Option<PathBuf>, Mark);

fn resolve_pair_for_tracked(
    candidates: DiscoveredCandidates,
    rec: Option<&mut TrackedPhoto>,
) -> Option<ResolvedTrackedPair> {
    if let Some(rec) = rec {
        let preferred = rec.current_folder.or(rec.last_executed_folder);
        let avoid = if preferred.is_none() && rec.mark_dirty {
            Some(rec.mark.target_folder())
        } else {
            None
        };
        let jpeg = pick_candidate(candidates.jpegs, preferred, avoid);
        let raw = pick_candidate(candidates.raws, preferred, avoid);
        let (stem, physical_folder, jpeg_path, raw_path) = pair_candidates(jpeg, raw)?;
        if !rec.mark_dirty && rec.last_executed_folder != Some(physical_folder) {
            rec.mark = physical_folder.default_mark();
            rec.last_executed_folder = Some(physical_folder);
        }
        Some((stem, physical_folder, jpeg_path, raw_path, rec.mark))
    } else {
        let jpeg = candidates.jpegs.into_iter().next();
        let raw = candidates.raws.into_iter().next();
        let (stem, physical_folder, jpeg_path, raw_path) = pair_candidates(jpeg, raw)?;
        Some((
            stem,
            physical_folder,
            jpeg_path,
            raw_path,
            physical_folder.default_mark(),
        ))
    }
}

fn reconcile_tracked(
    mut tracked: BTreeMap<String, TrackedPhoto>,
    discovered: BTreeMap<String, DiscoveredCandidates>,
    stale_exports_to_clean: &mut Vec<(String, String)>,
    mut pending_exif_out: Option<&mut Vec<(String, PathBuf)>>,
) -> Vec<PhotoItem> {
    let mut photos = Vec::with_capacity(discovered.len());
    let mut need_parallel_exif: Vec<(usize, PathBuf)> = Vec::new();

    for (key, candidates) in discovered {
        let item = if let Some(mut rec) = tracked.remove(&key) {
            let Some((stem, physical_folder, jpeg_path, raw_path, mark)) =
                resolve_pair_for_tracked(candidates, Some(&mut rec))
            else {
                continue;
            };

            let need_exif = !rec.exif_checked
                || (!rec.had_jpeg && jpeg_path.is_some() && rec.capture_time.is_none());
            if need_exif && let Some(exif_path) = jpeg_path.as_deref().or(raw_path.as_deref()) {
                if let Some(pending) = pending_exif_out.as_deref_mut() {
                    pending.push((key.clone(), exif_path.to_path_buf()));
                } else {
                    need_parallel_exif.push((photos.len(), exif_path.to_path_buf()));
                }
            }

            PhotoItem {
                key,
                stem,
                jpeg_path,
                raw_path,
                physical_folder,
                mark,
                last_executed_folder: rec.last_executed_folder,
                mark_dirty: rec.mark_dirty,
                capture_time: rec.capture_time,
                exif: rec.exif,
                edit: rec.edit,
                exports: rec.exports,
            }
        } else {
            let Some((stem, physical_folder, jpeg_path, raw_path, mark)) =
                resolve_pair_for_tracked(candidates, None)
            else {
                continue;
            };

            if let Some(exif_path) = jpeg_path.as_deref().or(raw_path.as_deref()) {
                if let Some(pending) = pending_exif_out.as_deref_mut() {
                    pending.push((key.clone(), exif_path.to_path_buf()));
                } else {
                    need_parallel_exif.push((photos.len(), exif_path.to_path_buf()));
                }
            }

            PhotoItem {
                key,
                stem,
                jpeg_path,
                raw_path,
                physical_folder,
                mark,
                last_executed_folder: Some(physical_folder),
                mark_dirty: false,
                capture_time: None,
                exif: ExifSummary::default(),
                edit: EditParams::default(),
                exports: BTreeMap::new(),
            }
        };
        photos.push(item);
    }

    if !need_parallel_exif.is_empty() {
        let headers: Vec<(usize, ExifHeader)> = need_parallel_exif
            .into_par_iter()
            .map(|(idx, path)| (idx, read_exif_header(&path)))
            .collect();
        for (idx, header) in headers {
            if let Some(item) = photos.get_mut(idx) {
                item.capture_time = header.capture_time;
                item.exif = header.summary;
            }
        }
    }

    for (_, missing) in tracked {
        for (preset, export_rec) in missing.exports {
            let pair = (preset, export_rec.filename);
            if !stale_exports_to_clean.contains(&pair) {
                stale_exports_to_clean.push(pair);
            }
        }
    }

    photos.sort_by(compare_photos);
    photos
}

/// Computes `ShootCounts` quickly from directory entries and `.iv.json` without reading EXIF headers or writing disk state.
pub(crate) fn count_shoot_fast(root: &Path) -> Result<ShootCounts, ShootError> {
    let discovered = scan_disk_photos(root)?;
    let mut tracked = match load_manifest(root) {
        Ok(Some(manifest)) => tracked_from_manifest(manifest),
        Ok(None) => BTreeMap::new(),
        Err(err) => {
            tracing::warn!(
                path = %root.display(),
                error = %err,
                "ignoring unreadable manifest during fast shoot count"
            );
            BTreeMap::new()
        }
    };

    let mut counts = ShootCounts::default();
    for (key, candidates) in discovered {
        let mut rec = tracked.remove(&key);
        let Some((_, _, _, _, mark)) = resolve_pair_for_tracked(candidates, rec.as_mut()) else {
            continue;
        };
        counts.total += 1;
        match mark {
            Mark::Unmarked => counts.unhandled += 1,
            Mark::Keep => counts.kept += 1,
            Mark::Reject => counts.rejected += 1,
            Mark::Trash => counts.trashed += 1,
        }
    }

    Ok(counts)
}

fn seed_stale_exports(manifest: &Manifest) -> Vec<(String, String)> {
    let mut stale = Vec::new();
    for rec in &manifest.stale_exports {
        let pair = (rec.preset.clone(), rec.filename.clone());
        if !stale.contains(&pair) {
            stale.push(pair);
        }
    }
    stale
}

/// Opens `root`, pairs RAW+JPEG stems, reconciles with `.iv.json`, and sorts chronologically.
///
/// Never creates or modifies `.iv.json` on disk.
pub fn open_shoot(root: &Path) -> Result<Shoot, ShootError> {
    let discovered = scan_disk_photos(root)?;
    let manifest_opt = load_manifest(root)?;
    let had_manifest_on_disk = manifest_opt.is_some();
    let mut stale_exports_to_clean = manifest_opt
        .as_ref()
        .map(seed_stale_exports)
        .unwrap_or_default();
    let tracked = manifest_opt.map(tracked_from_manifest).unwrap_or_default();

    let photos = reconcile_tracked(tracked, discovered, &mut stale_exports_to_clean, None);

    Ok(Shoot {
        root: root.to_path_buf(),
        photos,
        manifest_dirty: false,
        had_manifest_on_disk,
        stale_exports_to_clean,
    })
}

/// Opens `root` immediately without reading EXIF headers from uncached files, returning `(Shoot, pending_exif)`.
///
/// Uncached photos initially order by filename until hydrated via `apply_hydrated_exif`.
pub fn open_shoot_fast(root: &Path) -> Result<(Shoot, Vec<(String, PathBuf)>), ShootError> {
    let discovered = scan_disk_photos(root)?;
    let manifest_opt = load_manifest(root)?;
    let had_manifest_on_disk = manifest_opt.is_some();
    let mut stale_exports_to_clean = manifest_opt
        .as_ref()
        .map(seed_stale_exports)
        .unwrap_or_default();
    let tracked = manifest_opt.map(tracked_from_manifest).unwrap_or_default();

    let mut pending_exif = Vec::new();
    let photos = reconcile_tracked(
        tracked,
        discovered,
        &mut stale_exports_to_clean,
        Some(&mut pending_exif),
    );

    Ok((
        Shoot {
            root: root.to_path_buf(),
            photos,
            manifest_dirty: false,
            had_manifest_on_disk,
            stale_exports_to_clean,
        },
        pending_exif,
    ))
}

/// Applies background-read EXIF headers to `shoot` and re-sorts chronologically without dirtying `.iv.json`.
pub fn apply_hydrated_exif(shoot: &mut Shoot, headers: Vec<(String, ExifHeader)>) -> bool {
    if headers.is_empty() {
        return false;
    }
    let by_key: BTreeMap<String, ExifHeader> = headers.into_iter().collect();
    let mut updated = false;
    for photo in &mut shoot.photos {
        let Some(header) = by_key.get(&photo.key) else {
            continue;
        };
        if photo.capture_time.is_none() && header.capture_time.is_some() {
            photo.capture_time = header.capture_time;
            updated = true;
        }
        if photo.exif.is_empty() && !header.summary.is_empty() {
            photo.exif = header.summary.clone();
            updated = true;
        }
    }
    if updated {
        shoot.photos.sort_by(compare_photos);
    }
    updated
}

/// Reconciles external disk additions, moves, and deletions into `shoot` in place
/// without discarding staged in-memory edits or dirty marks.
pub fn reconcile_shoot_in_place(shoot: &mut Shoot) -> Result<(), ShootError> {
    let discovered = scan_disk_photos(&shoot.root)?;
    let prev_photos = std::mem::take(&mut shoot.photos);
    let tracked = tracked_from_shoot_photos(prev_photos);
    shoot.photos = reconcile_tracked(tracked, discovered, &mut shoot.stale_exports_to_clean, None);
    Ok(())
}

impl Shoot {
    /// Serializes current in-memory shoot state into a `Manifest`.
    pub fn to_manifest(&self) -> Manifest {
        let mut photos = BTreeMap::new();
        for item in &self.photos {
            photos.insert(
                item.key.clone(),
                PhotoRecord {
                    stem: item.stem.clone(),
                    mark: item.mark,
                    last_executed_folder: item.last_executed_folder,
                    mark_dirty: item.mark_dirty,
                    capture_time: item.capture_time,
                    exif: item.exif.clone(),
                    edit: item.edit,
                    exports: item.exports.clone(),
                },
            );
        }
        let stale_exports = self
            .stale_exports_to_clean
            .iter()
            .map(|(preset, filename)| StaleExportRecord {
                preset: preset.clone(),
                filename: filename.clone(),
            })
            .collect();
        Manifest {
            version: MANIFEST_VERSION,
            photos,
            stale_exports,
        }
    }

    /// Computes effective photo counts across culling marks.
    pub fn counts(&self) -> ShootCounts {
        let mut counts = ShootCounts {
            total: self.photos.len(),
            ..Default::default()
        };
        for photo in &self.photos {
            match photo.mark {
                Mark::Unmarked => counts.unhandled += 1,
                Mark::Keep => counts.kept += 1,
                Mark::Reject => counts.rejected += 1,
                Mark::Trash => counts.trashed += 1,
            }
        }
        counts
    }

    /// Counts pending execute work: pending moves, enabled presets needing export,
    /// and stale tracked exports queued for cleanup.
    pub fn pending_change_count(&self, presets: &[ExportPreset]) -> usize {
        // CR-0002 INV-2 / EDGE-1 + CR-0003 INV-6 / EDGE-7: count only stale cleanup pairs with safe non-symlink paths.
        let mut count = self
            .stale_exports_to_clean
            .iter()
            .filter(|(preset_name, filename)| {
                is_safe_path_component(preset_name)
                    && is_safe_path_component(filename)
                    && ensure_no_symlink_components(
                        &self.root,
                        &["exported", preset_name, filename],
                        TargetLeafKind::RegularFile,
                    )
                    .is_ok()
            })
            .count();

        let mut seen_names = HashSet::new();
        let enabled_presets: Vec<&ExportPreset> = presets
            .iter()
            .filter(|p| {
                // CR-0002 INV-2 / EDGE-2: ignore unsafe preset names so exported/ escapes are never probed.
                p.enabled && is_safe_path_component(&p.name) && seen_names.insert(p.name.as_str())
            })
            .collect();

        for photo in &self.photos {
            let target = photo.mark.target_folder();
            let jpeg_needs_move = photo
                .jpeg_path
                .as_deref()
                .is_some_and(|p| path_folder_slot(&self.root, p) != Some(target));
            let raw_needs_move = photo
                .raw_path
                .as_deref()
                .is_some_and(|p| path_folder_slot(&self.root, p) != Some(target));
            if jpeg_needs_move || raw_needs_move {
                // CR-0003 INV-6 / EDGE-6: exclude moves traversing a symlinked slot directory (source or target).
                let mut blocked_by_symlink =
                    ensure_slot_dir_no_symlink(&self.root, target).is_err();
                if !blocked_by_symlink {
                    for path in [photo.jpeg_path.as_deref(), photo.raw_path.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        if let Some(src_slot) = path_folder_slot(&self.root, path)
                            && src_slot != target
                            && ensure_slot_dir_no_symlink(&self.root, src_slot).is_err()
                        {
                            blocked_by_symlink = true;
                            break;
                        }
                    }
                }
                if !blocked_by_symlink {
                    count += 1;
                }
            }

            if photo.mark == Mark::Keep
                && let Some(src_jpeg) = photo.jpeg_path.as_deref()
            {
                for &preset in &enabled_presets {
                    let expected_filename = export_filename(&photo.stem, preset.format);
                    if !is_safe_path_component(&expected_filename) {
                        continue;
                    }
                    if ensure_no_symlink_components(
                        &self.root,
                        &["exported", &preset.name, &expected_filename],
                        TargetLeafKind::RegularFile,
                    )
                    .is_err()
                    {
                        continue;
                    }
                    // CR-0002 EDGE-3 + CR-0003 EDGE-7: skip unsafe or symlinked existing tracked filename.
                    if let Some(existing) = photo.exports.get(&preset.name)
                        && (!is_safe_path_component(&existing.filename)
                            || ensure_no_symlink_components(
                                &self.root,
                                &["exported", &preset.name, &existing.filename],
                                TargetLeafKind::RegularFile,
                            )
                            .is_err())
                    {
                        continue;
                    }
                    let out_dir = self.root.join("exported").join(&preset.name);
                    let is_up_to_date = photo.exports.get(&preset.name).is_some_and(|rec| {
                        !rec.fingerprint.is_empty()
                            && rec.filename == expected_filename
                            && compute_export_fingerprint(src_jpeg, &photo.edit, preset)
                                .is_ok_and(|fp| rec.fingerprint == fp)
                            && out_dir.join(&rec.filename).is_file()
                    });
                    if !is_up_to_date {
                        count += 1;
                    }
                }
            } else if !photo.exports.is_empty() {
                // CR-0002 EDGE-4 + CR-0003 EDGE-7: skip unsafe or symlinked cleanup targets.
                count += photo
                    .exports
                    .iter()
                    .filter(|(preset_name, rec)| {
                        is_safe_path_component(preset_name)
                            && is_safe_path_component(&rec.filename)
                            && ensure_no_symlink_components(
                                &self.root,
                                &["exported", preset_name, &rec.filename],
                                TargetLeafKind::RegularFile,
                            )
                            .is_ok()
                    })
                    .count();
            }
        }

        count
    }

    /// Stages a culling mark change at `index`.
    pub fn set_mark(&mut self, index: usize, mark: Mark) {
        let Some(photo) = self.photos.get_mut(index) else {
            return;
        };
        if photo.mark == mark {
            return;
        }
        photo.mark = mark;
        let target = mark.target_folder();
        let jpeg_dirty = photo
            .jpeg_path
            .as_deref()
            .is_some_and(|p| path_folder_slot(&self.root, p) != Some(target));
        let raw_dirty = photo
            .raw_path
            .as_deref()
            .is_some_and(|p| path_folder_slot(&self.root, p) != Some(target));
        photo.mark_dirty = jpeg_dirty
            || raw_dirty
            || photo.physical_folder != target
            || photo.last_executed_folder != Some(target);
        self.manifest_dirty = true;
    }

    /// Stages non-destructive edits at `index`.
    pub fn set_edit(&mut self, index: usize, edit: EditParams) {
        let Some(photo) = self.photos.get_mut(index) else {
            return;
        };
        if photo.edit == edit {
            return;
        }
        photo.edit = edit;
        for rec in photo.exports.values_mut() {
            rec.fingerprint.clear();
        }
        self.manifest_dirty = true;
    }

    /// Atomically persists `.iv.json` if in-memory changes are dirty.
    pub fn save_if_dirty(&mut self) -> Result<(), ShootError> {
        if !self.manifest_dirty {
            return Ok(());
        }
        let manifest = self.to_manifest();
        save_manifest_atomic(&self.root, &manifest)?;
        self.manifest_dirty = false;
        self.had_manifest_on_disk = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shoot::manifest::{
        MANIFEST_FILENAME, MANIFEST_VERSION, Manifest, PhotoRecord, save_manifest_atomic,
    };
    use crate::test_fixtures::{encode_rgb_jpeg_with_exif, encode_solid_rgb_jpeg, sample_presets};
    use chrono::NaiveDate;
    use exif::{Field, In, Tag, Value};
    use tempfile::TempDir;

    fn make_jpeg_bytes(datetime_original: Option<&str>) -> Vec<u8> {
        if let Some(dt) = datetime_original {
            encode_rgb_jpeg_with_exif(
                8,
                8,
                &[128u8; 8 * 8 * 3],
                &[Field {
                    tag: Tag::DateTimeOriginal,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
                }],
            )
        } else {
            encode_solid_rgb_jpeg(8, 8, [128, 128, 128], 85)
        }
    }

    fn write_jpeg(path: &Path, datetime_original: Option<&str>) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, make_jpeg_bytes(datetime_original)).unwrap();
    }

    fn write_dummy_raw(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"DUMMY_RAW").unwrap();
    }

    #[test]
    fn pairs_case_insensitive_raw_and_jpeg_even_when_split_across_folders() {
        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("selected/DSCF0123.JPG"), None);
        write_dummy_raw(&dir.path().join("dscf0123.raf"));

        let shoot = open_shoot(dir.path()).unwrap();
        assert_eq!(shoot.photos.len(), 1);
        let photo = &shoot.photos[0];
        assert!(photo.jpeg_path.is_some());
        assert!(photo.raw_path.is_some());
        assert_eq!(photo.physical_folder, FolderSlot::Selected);
        assert_eq!(photo.mark, Mark::Keep);
        assert_eq!(photo.last_executed_folder, Some(FolderSlot::Selected));
        assert_eq!(photo.stem, "DSCF0123");
        assert_eq!(photo.key, "dscf0123");
        // Stray RAW in root still needs moving into selected/
        assert_eq!(shoot.pending_change_count(&[]), 1);

        // Reverse split: JPEG in root, RAW in selected -> prefer JPEG's folder (Root)
        let dir2 = TempDir::new().unwrap();
        write_jpeg(&dir2.path().join("R0000100.jpg"), None);
        write_dummy_raw(&dir2.path().join("selected/r0000100.DNG"));
        let shoot2 = open_shoot(dir2.path()).unwrap();
        assert_eq!(shoot2.photos.len(), 1);
        assert_eq!(shoot2.photos[0].physical_folder, FolderSlot::Root);
        assert_eq!(shoot2.photos[0].mark, Mark::Unmarked);
        assert_eq!(shoot2.pending_change_count(&[]), 1);
    }

    #[test]
    fn sorts_by_exif_capture_time_interleaving_two_cameras_with_filename_fallback() {
        let dir = TempDir::new().unwrap();
        write_jpeg(
            &dir.path().join("DSCF0002.JPG"),
            Some("2026:12:13 10:00:05"),
        );
        write_jpeg(
            &dir.path().join("R0000001.JPG"),
            Some("2026:12:13 10:00:02"),
        );
        write_jpeg(&dir.path().join("B_NO_EXIF.JPG"), None);
        write_jpeg(&dir.path().join("A_NO_EXIF.JPG"), None);

        let shoot = open_shoot(dir.path()).unwrap();
        let stems: Vec<&str> = shoot.photos.iter().map(|p| p.stem.as_str()).collect();
        assert_eq!(
            stems,
            vec!["R0000001", "DSCF0002", "A_NO_EXIF", "B_NO_EXIF"]
        );
    }

    #[test]
    fn read_only_open_never_creates_manifest() {
        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("IMG_0001.JPG"), None);

        let mut shoot = open_shoot(dir.path()).unwrap();
        assert!(!shoot.manifest_dirty);
        assert!(!shoot.had_manifest_on_disk);
        // Setting the same mark it already has must remain a no-op
        shoot.set_mark(0, Mark::Unmarked);
        shoot.save_if_dirty().unwrap();

        assert!(!dir.path().join(MANIFEST_FILENAME).exists());
    }

    #[test]
    fn reconcile_adopts_external_move_when_not_dirty_and_preserves_staged_mark_when_dirty() {
        // Case A: mark_dirty == false, file manually moved from selected/ to rejected/
        let dir_a = TempDir::new().unwrap();
        write_jpeg(&dir_a.path().join("rejected/IMG_A.JPG"), None);
        let mut photos_a = BTreeMap::new();
        photos_a.insert(
            "IMG_A".to_string(),
            PhotoRecord {
                stem: "IMG_A".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                mark_dirty: false,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir_a.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos: photos_a,
                ..Default::default()
            },
        )
        .unwrap();

        let shoot_a = open_shoot(dir_a.path()).unwrap();
        assert_eq!(shoot_a.photos.len(), 1);
        assert_eq!(shoot_a.photos[0].physical_folder, FolderSlot::Rejected);
        assert_eq!(shoot_a.photos[0].mark, Mark::Reject);
        assert_eq!(
            shoot_a.photos[0].last_executed_folder,
            Some(FolderSlot::Rejected)
        );
        assert!(!shoot_a.photos[0].mark_dirty);

        // Case B: mark_dirty == true, file still in selected/ while staged mark is Reject
        let dir_b = TempDir::new().unwrap();
        write_jpeg(&dir_b.path().join("selected/IMG_B.JPG"), None);
        let mut photos_b = BTreeMap::new();
        photos_b.insert(
            "img_b".to_string(),
            PhotoRecord {
                stem: "IMG_B".to_string(),
                mark: Mark::Reject,
                last_executed_folder: Some(FolderSlot::Selected),
                mark_dirty: true,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir_b.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos: photos_b,
                ..Default::default()
            },
        )
        .unwrap();

        let shoot_b = open_shoot(dir_b.path()).unwrap();
        assert_eq!(shoot_b.photos.len(), 1);
        assert_eq!(shoot_b.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(shoot_b.photos[0].mark, Mark::Reject);
        assert!(shoot_b.photos[0].mark_dirty);
    }

    #[test]
    fn prunes_externally_deleted_photos_and_queues_their_stale_exports() {
        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("KEEP_IMG.JPG"), None);

        let mut old_exports = BTreeMap::new();
        old_exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "OLD_IMG.jpg".to_string(),
                fingerprint: "abc123".to_string(),
            },
        );
        let mut photos = BTreeMap::new();
        photos.insert(
            "old_img".to_string(),
            PhotoRecord {
                stem: "OLD_IMG".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                mark_dirty: false,
                exports: old_exports,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                ..Default::default()
            },
        )
        .unwrap();

        let shoot = open_shoot(dir.path()).unwrap();
        assert_eq!(shoot.photos.len(), 1);
        assert_eq!(shoot.photos[0].stem, "KEEP_IMG");
        assert!(
            shoot
                .stale_exports_to_clean
                .contains(&("social".to_string(), "OLD_IMG.jpg".to_string()))
        );
    }

    #[test]
    fn cached_capture_time_skips_exif_header_read_on_open() {
        let dir = TempDir::new().unwrap();
        // Put different EXIF timestamps on disk than cached in .iv.json
        write_jpeg(&dir.path().join("A.JPG"), Some("2026:12:13 23:59:59"));
        write_jpeg(&dir.path().join("B.JPG"), Some("2026:12:13 00:00:01"));

        let t_a = NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let t_b = NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(10, 0, 5)
            .unwrap();

        let mut photos = BTreeMap::new();
        photos.insert(
            "a".to_string(),
            PhotoRecord {
                stem: "A".to_string(),
                capture_time: Some(t_a),
                last_executed_folder: Some(FolderSlot::Root),
                ..Default::default()
            },
        );
        photos.insert(
            "b".to_string(),
            PhotoRecord {
                stem: "B".to_string(),
                capture_time: Some(t_b),
                last_executed_folder: Some(FolderSlot::Root),
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                ..Default::default()
            },
        )
        .unwrap();

        let shoot = open_shoot(dir.path()).unwrap();
        let stems: Vec<&str> = shoot.photos.iter().map(|p| p.stem.as_str()).collect();
        assert_eq!(stems, vec!["A", "B"]);
        assert_eq!(shoot.photos[0].capture_time, Some(t_a));
        assert_eq!(shoot.photos[1].capture_time, Some(t_b));
    }

    #[test]
    fn reconcile_shoot_in_place_preserves_staged_edits_and_marks_across_disk_changes() {
        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("A.JPG"), None);
        write_jpeg(&dir.path().join("selected/B.JPG"), None);
        write_jpeg(&dir.path().join("D.JPG"), None);

        let mut b_exports = BTreeMap::new();
        b_exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "B.jpg".to_string(),
                fingerprint: "fp_b".to_string(),
            },
        );
        let mut photos = BTreeMap::new();
        photos.insert(
            "b".to_string(),
            PhotoRecord {
                stem: "B".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                exports: b_exports,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                ..Default::default()
            },
        )
        .unwrap();

        let mut shoot = open_shoot(dir.path()).unwrap();
        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        shoot.set_mark(idx_a, Mark::Keep);
        shoot.set_edit(
            idx_a,
            EditParams {
                exposure_ev: 0.75,
                ..Default::default()
            },
        );

        // External disk mutations before calling reconcile_shoot_in_place (without saving .iv.json!)
        std::fs::remove_file(dir.path().join("selected/B.JPG")).unwrap();
        std::fs::create_dir_all(dir.path().join("rejected")).unwrap();
        std::fs::rename(dir.path().join("D.JPG"), dir.path().join("rejected/D.JPG")).unwrap();
        write_jpeg(&dir.path().join("C.JPG"), None);

        reconcile_shoot_in_place(&mut shoot).unwrap();

        let stems: Vec<&str> = shoot.photos.iter().map(|p| p.stem.as_str()).collect();
        assert_eq!(stems, vec!["A", "C", "D"]);

        let a = shoot.photos.iter().find(|p| p.stem == "A").unwrap();
        assert_eq!(a.mark, Mark::Keep);
        assert!(a.mark_dirty);
        assert_eq!(a.edit.exposure_ev, 0.75);

        let d = shoot.photos.iter().find(|p| p.stem == "D").unwrap();
        assert_eq!(d.physical_folder, FolderSlot::Rejected);
        assert_eq!(d.mark, Mark::Reject);
        assert_eq!(d.last_executed_folder, Some(FolderSlot::Rejected));

        assert_eq!(
            shoot.stale_exports_to_clean,
            vec![("social".to_string(), "B.jpg".to_string())]
        );
    }

    #[test]
    fn is_shoot_dir_counts_pending_changes_and_save_if_dirty_work_end_to_end() {
        let empty = TempDir::new().unwrap();
        assert!(!is_shoot_dir(empty.path()));

        // Dotfile AppleDouble files and exported/ alone must not count as a shoot
        std::fs::write(empty.path().join("._IMG_0001.JPG"), b"junk").unwrap();
        std::fs::create_dir_all(empty.path().join("exported/social")).unwrap();
        assert!(!is_shoot_dir(empty.path()));

        let shoot_with_selected = TempDir::new().unwrap();
        std::fs::create_dir(shoot_with_selected.path().join("selected")).unwrap();
        assert!(is_shoot_dir(shoot_with_selected.path()));

        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("A.JPG"), Some("2026:12:13 09:00:00"));
        write_dummy_raw(&dir.path().join("B.RAF"));
        write_jpeg(&dir.path().join("selected/C.JPG"), None);
        assert!(is_shoot_dir(dir.path()));

        let presets = sample_presets();
        // Pretend C was already exported cleanly for `social`
        let c_path = dir.path().join("selected/C.JPG");
        std::fs::create_dir_all(dir.path().join("exported/social")).unwrap();
        std::fs::write(dir.path().join("exported/social/C.jpg"), b"exported").unwrap();
        let mut c_exports = BTreeMap::new();
        c_exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "C.jpg".to_string(),
                fingerprint: compute_export_fingerprint(
                    &c_path,
                    &EditParams::default(),
                    &presets[0],
                )
                .unwrap(),
            },
        );
        let mut init_photos = BTreeMap::new();
        init_photos.insert(
            "c".to_string(),
            PhotoRecord {
                stem: "C".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                exports: c_exports,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            dir.path(),
            &Manifest {
                version: MANIFEST_VERSION,
                photos: init_photos,
                ..Default::default()
            },
        )
        .unwrap();

        let mut shoot = open_shoot(dir.path()).unwrap();
        assert_eq!(
            shoot.counts(),
            ShootCounts {
                total: 3,
                unhandled: 2,
                kept: 1,
                rejected: 0,
                trashed: 0,
            }
        );
        assert_eq!(shoot.pending_change_count(&presets), 0);

        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        let idx_b = shoot.photos.iter().position(|p| p.stem == "B").unwrap();
        let idx_c = shoot.photos.iter().position(|p| p.stem == "C").unwrap();

        // Mark JPEG A as Keep -> 1 move + 1 enabled preset export (`web` is disabled) = 2
        shoot.set_mark(idx_a, Mark::Keep);
        // Mark RAW-only B as Trash -> 1 move + 0 exports = 1
        shoot.set_mark(idx_b, Mark::Trash);
        // Edit already-exported C -> invalidates C's `social` fingerprint -> +1 export
        shoot.set_edit(
            idx_c,
            EditParams {
                exposure_ev: 0.4,
                ..Default::default()
            },
        );
        assert_eq!(
            shoot.counts(),
            ShootCounts {
                total: 3,
                unhandled: 0,
                kept: 2,
                rejected: 0,
                trashed: 1,
            }
        );
        assert_eq!(shoot.pending_change_count(&presets), 4);

        // Now mark C as Reject -> 1 move (selected->rejected) + 1 stale export cleanup (`C.jpg`) = 2
        shoot.set_mark(idx_c, Mark::Reject);
        assert_eq!(shoot.pending_change_count(&presets), 5);

        assert!(shoot.manifest_dirty);
        shoot.save_if_dirty().unwrap();
        assert!(!shoot.manifest_dirty);
        assert!(shoot.had_manifest_on_disk);

        // Verify persisted manifest cached A's parsed EXIF capture_time and staged marks
        let persisted = manifest::load_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(
            persisted.photos["a"].capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(9, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(persisted.photos["a"].mark, Mark::Keep);
        assert!(persisted.photos["a"].mark_dirty);
        assert_eq!(persisted.photos["b"].mark, Mark::Trash);
        assert_eq!(persisted.photos["c"].mark, Mark::Reject);
    }

    #[test]
    fn equal_capture_times_tiebreak_by_case_insensitive_stem_and_errors_on_non_dir() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("not_a_dir.jpg");
        write_jpeg(&file_path, None);
        assert!(matches!(
            open_shoot(&file_path),
            Err(ShootError::NotADirectory(_))
        ));
        assert!(matches!(
            open_shoot(&dir.path().join("missing_dir")),
            Err(ShootError::Io(_))
        ));

        let shoot_dir = TempDir::new().unwrap();
        write_jpeg(
            &shoot_dir.path().join("b_same.jpg"),
            Some("2026:12:13 12:00:00"),
        );
        write_jpeg(
            &shoot_dir.path().join("A_SAME.JPG"),
            Some("2026:12:13 12:00:00"),
        );

        let mut shoot = open_shoot(shoot_dir.path()).unwrap();
        let stems: Vec<&str> = shoot.photos.iter().map(|p| p.stem.as_str()).collect();
        assert_eq!(stems, vec!["A_SAME", "b_same"]);

        // Toggling mark away and back to physical folder clears mark_dirty
        shoot.set_mark(0, Mark::Keep);
        assert!(shoot.photos[0].mark_dirty);
        shoot.set_mark(0, Mark::Unmarked);
        assert!(!shoot.photos[0].mark_dirty);
    }

    #[test]
    fn reconcile_in_place_pairs_newly_added_jpeg_to_existing_raw_and_reads_exif() {
        let dir = TempDir::new().unwrap();
        write_dummy_raw(&dir.path().join("DSCF0777.RAF"));
        let mut shoot = open_shoot(dir.path()).unwrap();
        assert_eq!(shoot.photos[0].capture_time, None);
        assert!(shoot.photos[0].jpeg_path.is_none());

        write_jpeg(
            &dir.path().join("selected/DSCF0777.JPG"),
            Some("2026:12:13 15:30:00"),
        );
        reconcile_shoot_in_place(&mut shoot).unwrap();
        assert_eq!(shoot.photos.len(), 1);
        assert!(shoot.photos[0].jpeg_path.is_some());
        assert!(shoot.photos[0].raw_path.is_some());
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(shoot.photos[0].mark, Mark::Keep);
        assert_eq!(
            shoot.photos[0].capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(15, 30, 0)
                    .unwrap()
            )
        );
    }

    #[test]
    fn exif_summary_persists_across_save_and_reopen() {
        let dir = TempDir::new().unwrap();
        let fields = vec![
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
                tag: Tag::FocalLength,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![exif::Rational::from((35, 1))]),
            },
            Field {
                tag: Tag::FNumber,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![exif::Rational::from((20, 10))]),
            },
            Field {
                tag: Tag::ExposureTime,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![exif::Rational::from((1, 500))]),
            },
            Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![320]),
            },
            Field {
                tag: Tag::DateTimeOriginal,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 10:00:00".to_vec()]),
            },
        ];
        let out = encode_rgb_jpeg_with_exif(8, 8, &[128u8; 8 * 8 * 3], &fields);
        std::fs::write(dir.path().join("IMG_EXIF.JPG"), out).unwrap();

        let mut shoot = open_shoot(dir.path()).unwrap();
        assert_eq!(shoot.photos[0].exif.make.as_deref(), Some("FUJIFILM"));
        assert_eq!(shoot.photos[0].exif.model.as_deref(), Some("X-T5"));
        assert_eq!(shoot.photos[0].exif.iso, Some(320));
        shoot.set_mark(0, Mark::Keep);
        shoot.save_if_dirty().unwrap();

        let reopened = open_shoot(dir.path()).unwrap();
        assert_eq!(reopened.photos[0].exif.make.as_deref(), Some("FUJIFILM"));
        assert_eq!(reopened.photos[0].exif.model.as_deref(), Some("X-T5"));
        assert_eq!(reopened.photos[0].exif.focal_length_mm, Some(35.0));
        assert_eq!(reopened.photos[0].exif.aperture_f, Some(2.0));
        assert_eq!(reopened.photos[0].exif.shutter.as_deref(), Some("1/500s"));
        assert_eq!(reopened.photos[0].exif.iso, Some(320));
    }

    #[test]
    fn pending_change_count_detects_preset_edits_and_deduplicates_presets() {
        let dir = TempDir::new().unwrap();
        let img_path = dir.path().join("selected/A.JPG");
        write_jpeg(&img_path, None);

        let mut presets = sample_presets();
        // Add a duplicate enabled preset with the same name to verify deduplication
        presets.push(presets[0].clone());

        let mut shoot = open_shoot(dir.path()).unwrap();
        shoot.set_mark(0, Mark::Keep);
        shoot.save_if_dirty().unwrap();
        crate::shoot::execute::execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(shoot.pending_change_count(&presets), 0);

        // Editing quality or max_long_edge in config must invalidate the cached fingerprint
        let mut quality_edited = presets.clone();
        quality_edited[0].quality = 75;
        assert!(shoot.pending_change_count(&quality_edited) > 0);

        let mut size_edited = presets.clone();
        size_edited[0].max_long_edge = 1024;
        assert!(shoot.pending_change_count(&size_edited) > 0);

        // Duplicate enabled preset names are deduplicated (matches run_exports)
        let dup_dir = TempDir::new().unwrap();
        write_jpeg(&dup_dir.path().join("selected/B.JPG"), None);
        let dup_shoot = open_shoot(dup_dir.path()).unwrap();
        assert_eq!(dup_shoot.pending_change_count(&presets), 1);
    }

    #[test]
    fn open_shoot_fast_skips_exif_and_apply_hydrated_exif_sorts_without_dirtying_manifest() {
        let dir = TempDir::new().unwrap();
        write_jpeg(
            &dir.path().join("IMG_LATE_NAME.JPG"),
            Some("2026:12:13 08:00:00"),
        );
        write_jpeg(
            &dir.path().join("IMG_EARLY_NAME.JPG"),
            Some("2026:12:13 12:00:00"),
        );

        let (mut shoot, pending) = open_shoot_fast(dir.path()).unwrap();
        assert_eq!(pending.len(), 2);
        // Before hydration, ordered by filename
        assert_eq!(shoot.photos[0].stem, "IMG_EARLY_NAME");
        assert!(shoot.photos[0].capture_time.is_none());
        assert!(!shoot.manifest_dirty);

        let headers: Vec<_> = pending
            .into_iter()
            .map(|(k, p)| (k, read_exif_header(&p)))
            .collect();
        assert!(apply_hydrated_exif(&mut shoot, headers));
        // After hydration, ordered by EXIF capture time without dirtying .iv.json
        assert_eq!(shoot.photos[0].stem, "IMG_LATE_NAME");
        assert_eq!(shoot.photos[1].stem, "IMG_EARLY_NAME");
        assert!(!shoot.manifest_dirty);
        assert!(!dir.path().join(".iv.json").exists());
    }

    #[test]
    fn pending_change_count_skips_unsafe_paths_matching_execute_refusals() {
        // CR-0002 INV-2 / EDGE-1 / EDGE-2 / EDGE-3 / EDGE-4
        let dir = TempDir::new().unwrap();
        write_jpeg(&dir.path().join("selected/IMG_1.JPG"), None);
        write_jpeg(&dir.path().join("rejected/IMG_2.JPG"), None);

        let mut presets = sample_presets();
        presets[0].name = "../escape".to_string(); // EDGE-2: unsafe preset name

        let mut shoot = open_shoot(dir.path()).unwrap();
        // EDGE-1: unsafe stale export entries are ignored
        shoot.stale_exports_to_clean = vec![
            ("../bad".to_string(), "a.jpg".to_string()),
            ("ok".to_string(), "../b.jpg".to_string()),
        ];

        // EDGE-3: Keep photo with safe enabled preset ("web") whose tracked filename is unsafe -> skipped
        presets[1].enabled = true;
        shoot.photos[0].exports.insert(
            presets[1].name.clone(),
            ExportRecord {
                filename: "../../victim.jpg".to_string(),
                fingerprint: "fp".to_string(),
            },
        );

        // EDGE-4: Non-Keep photo with unsafe tracked preset key and unsafe tracked filename -> ignored
        shoot.photos[1].exports.insert(
            "../bad_preset".to_string(),
            ExportRecord {
                filename: "ok.jpg".to_string(),
                fingerprint: "fp".to_string(),
            },
        );
        shoot.photos[1].exports.insert(
            presets[1].name.clone(),
            ExportRecord {
                filename: "../bad_file.jpg".to_string(),
                fingerprint: "fp".to_string(),
            },
        );

        assert_eq!(shoot.pending_change_count(&presets), 0);
    }

    #[test]
    fn ensure_no_symlink_components_enforces_dir_vs_file_and_allows_symlink_base() {
        // CR-0003 INV-6 / EDGE-5
        let dir = TempDir::new().unwrap();
        let real_root = dir.path().join("real_shoot");
        std::fs::create_dir_all(real_root.join("exported/social")).unwrap();
        std::fs::create_dir_all(real_root.join("selected")).unwrap();
        std::fs::write(real_root.join("exported/social/A.jpg"), b"ok").unwrap();

        ensure_no_symlink_components(&real_root, &["selected"], TargetLeafKind::Dir).unwrap();
        ensure_no_symlink_components(
            &real_root,
            &["exported", "social", "A.jpg"],
            TargetLeafKind::RegularFile,
        )
        .unwrap();
        ensure_no_symlink_components(
            &real_root,
            &["exported", "social", "missing.jpg"],
            TargetLeafKind::RegularFile,
        )
        .unwrap();

        // Wrong leaf kind fails even without symlinks
        assert!(
            ensure_no_symlink_components(
                &real_root,
                &["exported", "social"],
                TargetLeafKind::RegularFile,
            )
            .is_err()
        );
        assert!(
            ensure_no_symlink_components(
                &real_root,
                &["exported", "social", "A.jpg"],
                TargetLeafKind::Dir,
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            let link_root = dir.path().join("shoot_symlink");
            std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
            // Symlinked shoot root itself is allowed (`EDGE-5`).
            ensure_no_symlink_components(&link_root, &["selected"], TargetLeafKind::Dir).unwrap();
            ensure_no_symlink_components(
                &link_root,
                &["exported", "social", "A.jpg"],
                TargetLeafKind::RegularFile,
            )
            .unwrap();

            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, real_root.join("rejected")).unwrap();
            assert!(ensure_slot_dir_no_symlink(&real_root, FolderSlot::Rejected).is_err());

            let decoy_file = dir.path().join("victim.jpg");
            std::fs::write(&decoy_file, b"keep").unwrap();
            std::os::unix::fs::symlink(&decoy_file, real_root.join("exported/social/LINK.jpg"))
                .unwrap();
            assert!(
                ensure_no_symlink_components(
                    &real_root,
                    &["exported", "social", "LINK.jpg"],
                    TargetLeafKind::RegularFile,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn set_mark_keeps_mark_dirty_for_split_pair_after_revert() {
        // CR-0003 INV-7 / EDGE-9
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_jpeg(&root.join("selected/A.JPG"), None);
        std::fs::write(root.join("A.RAF"), b"RAW").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        assert_eq!(shoot.photos.len(), 1);
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);

        // Split pair where JPEG already moved to `selected/` while RAW stayed in `root/`,
        // simulating partial execute with failed rollback (`physical_folder = Selected`, `last_executed_folder = Some(Root)`).
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].mark_dirty = true;

        // Reverting mark back to Unmarked (target Root == last_executed_folder) must keep `mark_dirty == true`
        // because JPEG is still inside `selected/`.
        shoot.set_mark(0, Mark::Unmarked);
        assert!(shoot.photos[0].mark_dirty);
        assert!(shoot.manifest_dirty);

        // Symmetric split case: JPEG in `root/` (`physical_folder = Root`), RAW in `selected/`.
        shoot.photos[0].jpeg_path = Some(root.join("A.JPG"));
        shoot.photos[0].raw_path = Some(root.join("selected/A.RAF"));
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].mark = Mark::Keep;
        shoot.set_mark(0, Mark::Unmarked);
        assert!(shoot.photos[0].mark_dirty);
    }

    #[cfg(unix)]
    #[test]
    fn pending_change_count_excludes_symlinked_slots_and_exports() {
        // CR-0003 INV-6 / EDGE-6 / EDGE-7
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("shoot");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Split pair: A.JPG in Root, A.RAF inside symlinked `selected/`
        write_jpeg(&root.join("A.JPG"), None);
        std::fs::write(outside.join("A.RAF"), b"RAW").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("selected")).unwrap();

        // B.JPG in Root with symlinked `exported/social/` target AND superseded symlink leaf
        write_jpeg(&root.join("B.JPG"), None);
        std::fs::create_dir_all(root.join("exported")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("exported/social")).unwrap();

        let mut presets = sample_presets();
        presets[0].enabled = true;
        presets[1].enabled = false;

        let mut shoot = open_shoot(&root).unwrap();
        // Split pair A (`Unmarked`, `target = Root`) has RAW inside symlinked `selected/` -> move excluded
        assert_eq!(shoot.photos[0].stem, "A");
        assert!(shoot.photos[0].raw_path.is_some());

        // Stale cleanup through symlink leaf `exported/web/C.jpg` -> excluded
        std::fs::create_dir_all(root.join("exported/web")).unwrap();
        let target_c = dir.path().join("c_target.jpg");
        std::fs::write(&target_c, b"keep").unwrap();
        std::os::unix::fs::symlink(&target_c, root.join("exported/web/C.jpg")).unwrap();
        shoot
            .stale_exports_to_clean
            .push(("web".into(), "C.jpg".into()));

        // B is `Keep` in Root, `exported/social/` is symlinked, and `exported/web/B.webp` (superseded export) is a symlink -> both excluded
        std::os::unix::fs::symlink(&target_c, root.join("exported/web/B.webp")).unwrap();
        presets[1].enabled = true;
        shoot.photos[1].mark = Mark::Keep;
        shoot.photos[1].physical_folder = FolderSlot::Root;
        shoot.photos[1].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[1].exports.insert(
            "web".into(),
            ExportRecord {
                filename: "B.webp".into(),
                fingerprint: "fp".into(),
            },
        );
        assert_eq!(shoot.pending_change_count(&presets), 0);

        // Marking A `Keep` when targeting symlinked `selected/` and symlinked `exported/social/` -> still excluded
        shoot.set_mark(0, Mark::Keep);
        assert_eq!(shoot.pending_change_count(&[presets[0].clone()]), 0);
    }
}
