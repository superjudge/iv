use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::decode::{
    decode_photo_file, fit_dimensions_to_max, is_supported_ext, resize_rgba_bilinear,
};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};
use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};
use crate::shoot::{PhotoItem, Shoot, open_shoot};

pub const OFFLINE_CACHE_VERSION: u32 = 1;
pub const OFFLINE_PREVIEW_MAX_EDGE: u32 = 1024;
pub const OFFLINE_PREVIEW_WEBP_QUALITY: f32 = 80.0;

/// Returns the disposable **Offline Cache** directory adjacent to `library_cache.json`.
pub fn offline_cache_dir_for_library_cache(library_cache_path: &Path) -> PathBuf {
    library_cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("offline_cache")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Stable directory name for a cached **Shoot** under `<offline_cache>/shoots/`.
pub fn shoot_cache_id(shoot_root: &Path) -> String {
    sha256_hex(shoot_root.to_string_lossy().as_bytes())[..24].to_string()
}

/// Stable filename for a photo's cached WebP preview.
pub fn photo_preview_filename(photo_key: &str) -> String {
    format!("{}.webp", &sha256_hex(photo_key.as_bytes())[..24])
}

fn shoot_cache_dir(cache_dir: &Path, shoot_root: &Path) -> PathBuf {
    cache_dir.join("shoots").join(shoot_cache_id(shoot_root))
}

fn shoot_index_path(cache_dir: &Path, shoot_root: &Path) -> PathBuf {
    shoot_cache_dir(cache_dir, shoot_root).join("index.json")
}

fn shoot_previews_dir(cache_dir: &Path, shoot_root: &Path) -> PathBuf {
    shoot_cache_dir(cache_dir, shoot_root).join("previews")
}

/// Cached per-photo metadata paired with an unedited ~1024 px WebP preview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfflinePhotoEntry {
    pub key: String,
    pub stem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant_id: Option<u32>,
    pub has_jpeg: bool,
    pub has_raw: bool,
    pub physical_folder: FolderSlot,
    pub mark: Mark,
    pub capture_time: Option<NaiveDateTime>,
    pub exif: ExifSummary,
    pub edit: EditParams,
    pub source_size: u64,
    pub source_mtime_secs: i64,
    pub preview_file: String,
}

fn default_offline_cache_version() -> u32 {
    OFFLINE_CACHE_VERSION
}

/// On-disk JSON index stored per cached **Shoot**.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfflineShootIndex {
    #[serde(default = "default_offline_cache_version")]
    pub version: u32,
    #[serde(default)]
    pub library_root: Option<PathBuf>,
    pub shoot_root: PathBuf,
    #[serde(default)]
    pub photos: Vec<OfflinePhotoEntry>,
}

/// Summary counters returned by [`cache_shoot_previews`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OfflineCacheStats {
    pub generated: usize,
    pub reused: usize,
    pub failed: usize,
}

/// Per-photo progress emitted by [`cache_shoot_previews_with_progress`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShootCacheProgress {
    pub shoot_root: PathBuf,
    pub completed: usize,
    pub total: usize,
    pub stage: String,
}

/// Scope for manual `:cache-prune`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePruneMode {
    /// Remove stale entries belonging to online **Library Roots** plus corrupt cache directories.
    Stale,
    /// Remove the entire disposable **Offline Cache** directory.
    All,
}

/// Summary counters returned by automatic or manual cache pruning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PruneSummary {
    pub shoots_removed: usize,
    pub previews_removed: usize,
    pub bytes_reclaimed: u64,
}

impl PruneSummary {
    fn add(&mut self, other: Self) {
        self.shoots_removed += other.shoots_removed;
        self.previews_removed += other.previews_removed;
        self.bytes_reclaimed += other.bytes_reclaimed;
    }
}

/// Progress update emitted while background-indexing a connected **Library Root**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCacheProgress {
    pub drive_name: String,
    pub root_path: PathBuf,
    pub shoots_completed: usize,
    pub shoots_total: usize,
    pub current_shoot: String,
}

/// Summary returned after indexing all **Shoots** on a connected **Library Root**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCacheSummary {
    pub drive_name: String,
    pub root_path: PathBuf,
    pub shoots_indexed: usize,
    pub generated: usize,
    pub reused: usize,
    pub failed: usize,
}

/// Formats byte counts concisely (`B`, `KB`, `MB`, `GB`) for status bar messages.
pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn dir_size_and_webp_count(dir: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut webps = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let (sub_b, sub_w) = dir_size_and_webp_count(&path);
            bytes += sub_b;
            webps += sub_w;
        } else if let Ok(meta) = entry.metadata() {
            bytes += meta.len();
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
            {
                webps += 1;
            }
        }
    }
    (bytes, webps)
}

fn prune_orphan_previews_in_dir(previews_dir: &Path, keep_files: &HashSet<&str>) -> (usize, u64) {
    let mut removed = 0usize;
    let mut bytes = 0u64;
    let Ok(entries) = std::fs::read_dir(previews_dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_webp = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("webp"));
        if !is_webp {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !keep_files.contains(name_str.as_ref()) {
            let len = entry.metadata().map_or(0, |m| m.len());
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
                bytes += len;
            }
        }
    }
    (removed, bytes)
}

fn list_live_shoot_photo_keys(shoot_root: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    for subdir in [None, Some("selected"), Some("rejected"), Some("trash")] {
        let dir = match subdir {
            Some(sub) => shoot_root.join(sub),
            None => shoot_root.to_path_buf(),
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if is_supported_ext(ext)
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                keys.insert(stem.to_lowercase());
            }
        }
    }
    keys
}

fn source_file_stamp(path: &Path) -> Option<(u64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs()).ok(),
            Err(err) => i64::try_from(err.duration().as_secs()).ok().map(|s| -s),
        })
        .unwrap_or(0);
    Some((size, mtime_secs))
}

/// Decodes `source_path` (JPEG or RAW embedded preview), fits it within
/// [`OFFLINE_PREVIEW_MAX_EDGE`], encodes unedited lossy WebP, and writes atomically to `dest_webp`.
pub fn generate_webp_preview(source_path: &Path, dest_webp: &Path) -> Result<(), String> {
    let img = decode_photo_file(source_path).map_err(|e| e.to_string())?;
    let (dst_w, dst_h) = fit_dimensions_to_max(img.width, img.height, OFFLINE_PREVIEW_MAX_EDGE)
        .ok_or_else(|| format!("invalid image dimensions {}x{}", img.width, img.height))?;

    let rgba_owned;
    let rgba: &[u8] = if (dst_w, dst_h) != (img.width, img.height) {
        rgba_owned = resize_rgba_bilinear(&img.rgba, img.width, img.height, dst_w, dst_h)?;
        &rgba_owned
    } else {
        &img.rgba
    };

    let config =
        zenwebp::LossyConfig::with_preset(zenwebp::Preset::Photo, OFFLINE_PREVIEW_WEBP_QUALITY);
    let encoded =
        zenwebp::EncodeRequest::lossy(&config, rgba, zenwebp::PixelLayout::Rgba8, dst_w, dst_h)
            .encode()
            .map_err(|e| e.to_string())?;

    crate::fs_atomic::write_bytes_atomic(dest_webp, &encoded, true).map_err(|e| e.to_string())
}

/// Loads a shoot's offline index, returning `None` cleanly on missing, corrupt, or unsupported files.
pub fn load_shoot_index(cache_dir: &Path, shoot_root: &Path) -> Option<OfflineShootIndex> {
    let path = shoot_index_path(cache_dir, shoot_root);
    let raw = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<OfflineShootIndex>(&raw) {
        Ok(idx) if idx.version == OFFLINE_CACHE_VERSION => Some(idx),
        Ok(idx) => {
            tracing::warn!(
                path = %path.display(),
                version = idx.version,
                "ignoring unsupported offline cache index version"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to parse offline cache index"
            );
            None
        }
    }
}

fn save_shoot_index_atomic(
    cache_dir: &Path,
    shoot_root: &Path,
    index: &OfflineShootIndex,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(index).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    crate::fs_atomic::write_bytes_atomic(&shoot_index_path(cache_dir, shoot_root), &bytes, true)
}

fn make_entry(
    photo: &PhotoItem,
    source_size: u64,
    source_mtime_secs: i64,
    preview_file: String,
) -> OfflinePhotoEntry {
    OfflinePhotoEntry {
        key: photo.key.clone(),
        stem: photo.stem.clone(),
        variant_id: photo.variant_id,
        has_jpeg: photo.jpeg_path.is_some(),
        has_raw: photo.raw_path.is_some(),
        physical_folder: photo.physical_folder,
        mark: photo.mark,
        capture_time: photo.capture_time,
        exif: photo.exif.clone(),
        edit: photo.edit,
        source_size,
        source_mtime_secs,
        preview_file,
    }
}

/// Generates or reuses unedited ~1024 px WebP previews for `shoot` and writes its offline index.
pub fn cache_shoot_previews(
    cache_dir: &Path,
    library_root: Option<&Path>,
    shoot: &Shoot,
    cancel: Option<&AtomicBool>,
) -> OfflineCacheStats {
    cache_shoot_previews_with_progress(cache_dir, library_root, shoot, cancel, None)
}

/// Generates or reuses unedited ~1024 px WebP previews for `shoot` while emitting optional
/// per-photo [`ShootCacheProgress`] updates on `progress_tx`.
pub fn cache_shoot_previews_with_progress(
    cache_dir: &Path,
    library_root: Option<&Path>,
    shoot: &Shoot,
    cancel: Option<&AtomicBool>,
    progress_tx: Option<&crossbeam_channel::Sender<ShootCacheProgress>>,
) -> OfflineCacheStats {
    let existing_by_source: BTreeMap<String, OfflinePhotoEntry> =
        load_shoot_index(cache_dir, &shoot.root)
            .map(|idx| {
                let mut map = BTreeMap::new();
                for e in idx.photos {
                    let src_key = if e.variant_id.is_some() {
                        e.key
                            .rsplit_once('#')
                            .map_or(e.key.as_str(), |(base, _)| base)
                            .to_string()
                    } else {
                        e.key.clone()
                    };
                    map.entry(src_key).or_insert(e);
                }
                map
            })
            .unwrap_or_default();

    let previews_dir = shoot_previews_dir(cache_dir, &shoot.root);
    let mut stats = OfflineCacheStats::default();
    let mut entries = Vec::with_capacity(shoot.photos.len());
    let mut source_preview_cache: BTreeMap<String, (u64, i64, String)> = BTreeMap::new();
    let total = shoot.photos.len();
    let mut completed = 0usize;

    if let Some(tx) = progress_tx
        && total > 0
    {
        let _ = tx.send(ShootCacheProgress {
            shoot_root: shoot.root.clone(),
            completed: 0,
            total,
            stage: "Caching previews…".to_string(),
        });
    }

    for photo in &shoot.photos {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let source_key = photo.source_key();
        if let Some((src_size, src_mtime, preview_file)) = source_preview_cache.get(source_key) {
            stats.reused += 1;
            entries.push(make_entry(
                photo,
                *src_size,
                *src_mtime,
                preview_file.clone(),
            ));
            completed += 1;
            if let Some(tx) = progress_tx {
                let _ = tx.send(ShootCacheProgress {
                    shoot_root: shoot.root.clone(),
                    completed,
                    total,
                    stage: format!("Caching {}", photo.stem),
                });
            }
            continue;
        }
        let Some(src_path) = photo.display_path() else {
            stats.failed += 1;
            completed += 1;
            if let Some(tx) = progress_tx {
                let _ = tx.send(ShootCacheProgress {
                    shoot_root: shoot.root.clone(),
                    completed,
                    total,
                    stage: format!("Caching {}", photo.stem),
                });
            }
            continue;
        };
        let Some((src_size, src_mtime)) = source_file_stamp(src_path) else {
            stats.failed += 1;
            completed += 1;
            if let Some(tx) = progress_tx {
                let _ = tx.send(ShootCacheProgress {
                    shoot_root: shoot.root.clone(),
                    completed,
                    total,
                    stage: format!("Caching {}", photo.stem),
                });
            }
            continue;
        };

        let preview_file = photo_preview_filename(source_key);
        let dest_webp = previews_dir.join(&preview_file);
        let reusable = existing_by_source.get(source_key).is_some_and(|prev| {
            prev.source_size == src_size
                && prev.source_mtime_secs == src_mtime
                && prev.preview_file == preview_file
                && dest_webp.is_file()
        });

        if reusable {
            stats.reused += 1;
            source_preview_cache.insert(
                source_key.to_string(),
                (src_size, src_mtime, preview_file.clone()),
            );
            entries.push(make_entry(photo, src_size, src_mtime, preview_file));
            completed += 1;
            if let Some(tx) = progress_tx {
                let _ = tx.send(ShootCacheProgress {
                    shoot_root: shoot.root.clone(),
                    completed,
                    total,
                    stage: format!("Caching {}", photo.stem),
                });
            }
            continue;
        }

        match generate_webp_preview(src_path, &dest_webp) {
            Ok(()) => {
                stats.generated += 1;
                source_preview_cache.insert(
                    source_key.to_string(),
                    (src_size, src_mtime, preview_file.clone()),
                );
                entries.push(make_entry(photo, src_size, src_mtime, preview_file));
            }
            Err(err) => {
                stats.failed += 1;
                tracing::warn!(
                    path = %src_path.display(),
                    error = %err,
                    "failed to generate offline cache WebP preview"
                );
            }
        }
        completed += 1;
        if let Some(tx) = progress_tx {
            let _ = tx.send(ShootCacheProgress {
                shoot_root: shoot.root.clone(),
                completed,
                total,
                stage: format!("Caching {}", photo.stem),
            });
        }
    }

    let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if !entries.is_empty() || shoot.photos.is_empty() {
        let index = OfflineShootIndex {
            version: OFFLINE_CACHE_VERSION,
            library_root: library_root.map(Path::to_path_buf),
            shoot_root: shoot.root.clone(),
            photos: entries,
        };
        if let Err(err) = save_shoot_index_atomic(cache_dir, &shoot.root, &index) {
            tracing::warn!(
                shoot = %shoot.root.display(),
                error = %err,
                "failed to save offline cache index"
            );
        }
        if !cancelled {
            let keep_files: HashSet<&str> = index
                .photos
                .iter()
                .filter(|e| !e.preview_file.is_empty())
                .map(|e| e.preview_file.as_str())
                .collect();
            let _ = prune_orphan_previews_in_dir(&previews_dir, &keep_files);
        }
    }

    stats
}

/// Fast metadata-only update for an already-cached **Shoot** (never decodes or re-encodes WebP previews).
pub fn sync_shoot_metadata_to_offline_cache(
    cache_dir: &Path,
    library_root: Option<&Path>,
    shoot: &Shoot,
) {
    let Some(existing) = load_shoot_index(cache_dir, &shoot.root) else {
        return;
    };
    let prev_by_source: BTreeMap<String, OfflinePhotoEntry> = {
        let mut map = BTreeMap::new();
        for e in existing.photos {
            let src_key = if e.variant_id.is_some() {
                e.key
                    .rsplit_once('#')
                    .map_or(e.key.as_str(), |(base, _)| base)
                    .to_string()
            } else {
                e.key.clone()
            };
            map.entry(src_key).or_insert(e);
        }
        map
    };

    let mut updated = Vec::with_capacity(shoot.photos.len());
    for photo in &shoot.photos {
        let (src_size, src_mtime, preview_file) = match prev_by_source.get(photo.source_key()) {
            Some(prev) => (
                prev.source_size,
                prev.source_mtime_secs,
                prev.preview_file.clone(),
            ),
            None => (0, 0, String::new()),
        };
        updated.push(make_entry(photo, src_size, src_mtime, preview_file));
    }

    let next_index = OfflineShootIndex {
        version: OFFLINE_CACHE_VERSION,
        library_root: library_root
            .map(Path::to_path_buf)
            .or(existing.library_root),
        shoot_root: shoot.root.clone(),
        photos: updated,
    };
    if let Err(err) = save_shoot_index_atomic(cache_dir, &shoot.root, &next_index) {
        tracing::warn!(
            shoot = %shoot.root.display(),
            error = %err,
            "failed to update offline cache metadata"
        );
    }
    let keep_files: HashSet<&str> = next_index
        .photos
        .iter()
        .filter(|e| !e.preview_file.is_empty())
        .map(|e| e.preview_file.as_str())
        .collect();
    let _ = prune_orphan_previews_in_dir(&shoot_previews_dir(cache_dir, &shoot.root), &keep_files);
}

/// Reconstructs a read-only [`Shoot`] backed by cached WebP previews.
/// Returns `None` if no valid index or zero preview files exist on disk.
pub fn load_offline_shoot(cache_dir: &Path, shoot_root: &Path) -> Option<Shoot> {
    let index = load_shoot_index(cache_dir, shoot_root)?;
    if index.photos.is_empty() {
        return None;
    }

    let previews_dir = shoot_previews_dir(cache_dir, shoot_root);
    let mut usable_previews = 0usize;
    let mut photos = Vec::with_capacity(index.photos.len());
    let mut next_variant_ids = BTreeMap::new();

    for entry in index.photos {
        let preview_path = previews_dir.join(&entry.preview_file);
        let preview_exists = !entry.preview_file.is_empty() && preview_path.is_file();
        if preview_exists {
            usable_previews += 1;
        }
        let jpeg_path = (preview_exists && entry.has_jpeg).then(|| preview_path.clone());
        let raw_path = (preview_exists && entry.has_raw).then_some(preview_path);

        let item = PhotoItem {
            key: entry.key,
            stem: entry.stem,
            variant_id: entry.variant_id,
            jpeg_path,
            raw_path,
            physical_folder: entry.physical_folder,
            mark: entry.mark,
            last_executed_folder: Some(entry.physical_folder),
            mark_dirty: false,
            capture_time: entry.capture_time,
            exif: entry.exif,
            edit: entry.edit,
            exports: BTreeMap::new(),
        };
        if let Some(vid) = item.variant_id {
            let slot = next_variant_ids
                .entry(item.source_key().to_string())
                .or_insert(1);
            *slot = (*slot).max(vid.saturating_add(1));
        }
        photos.push(item);
    }

    if usable_previews == 0 {
        return None;
    }

    Some(Shoot {
        root: index.shoot_root,
        photos,
        manifest_dirty: false,
        had_manifest_on_disk: false,
        stale_exports_to_clean: Vec::new(),
        next_variant_ids,
    })
}

/// Automatically prunes stale cached **Shoots** and deleted-photo previews belonging to an
/// online **Library Root**. Disconnected roots are never touched.
pub fn prune_online_library_root(
    cache_dir: &Path,
    library_root: &Path,
    existing_shoot_roots: &[PathBuf],
) -> PruneSummary {
    let mut summary = PruneSummary::default();
    if !library_root.is_dir() {
        return summary;
    }
    let shoots_base = cache_dir.join("shoots");
    let Ok(entries) = std::fs::read_dir(&shoots_base) else {
        return summary;
    };
    let existing_set: HashSet<&Path> = existing_shoot_roots.iter().map(PathBuf::as_path).collect();

    for entry in entries.flatten() {
        let entry_dir = entry.path();
        if !entry_dir.is_dir() {
            continue;
        }
        let idx_path = entry_dir.join("index.json");
        let Ok(raw) = std::fs::read_to_string(&idx_path) else {
            continue;
        };
        let Ok(index) = serde_json::from_str::<OfflineShootIndex>(&raw) else {
            continue;
        };
        if index.version != OFFLINE_CACHE_VERSION {
            continue;
        }

        let belongs_to_root = index.library_root.as_deref() == Some(library_root)
            || index.shoot_root.starts_with(library_root);
        if !belongs_to_root {
            continue;
        }

        if !existing_set.contains(index.shoot_root.as_path()) || !index.shoot_root.is_dir() {
            let (bytes, webps) = dir_size_and_webp_count(&entry_dir);
            if std::fs::remove_dir_all(&entry_dir).is_ok() {
                summary.shoots_removed += 1;
                summary.previews_removed += webps;
                summary.bytes_reclaimed += bytes;
            }
            continue;
        }

        let live_keys = list_live_shoot_photo_keys(&index.shoot_root);
        let previews_dir = entry_dir.join("previews");
        let prev_len = index.photos.len();
        let mut kept = Vec::with_capacity(prev_len);
        for photo in index.photos {
            if live_keys.contains(&photo.key) {
                kept.push(photo);
            } else if !photo.preview_file.is_empty() {
                let p = previews_dir.join(&photo.preview_file);
                let len = std::fs::metadata(&p).map_or(0, |m| m.len());
                if std::fs::remove_file(&p).is_ok() {
                    summary.previews_removed += 1;
                    summary.bytes_reclaimed += len;
                }
            }
        }

        let keep_files: HashSet<&str> = kept
            .iter()
            .filter(|e| !e.preview_file.is_empty())
            .map(|e| e.preview_file.as_str())
            .collect();
        let (orphans, orphan_bytes) = prune_orphan_previews_in_dir(&previews_dir, &keep_files);
        summary.previews_removed += orphans;
        summary.bytes_reclaimed += orphan_bytes;

        if kept.is_empty() {
            let (bytes, webps) = dir_size_and_webp_count(&entry_dir);
            if std::fs::remove_dir_all(&entry_dir).is_ok() {
                summary.shoots_removed += 1;
                summary.previews_removed += webps;
                summary.bytes_reclaimed += bytes;
            }
        } else if kept.len() != prev_len {
            let updated = OfflineShootIndex {
                photos: kept,
                ..index
            };
            let _ = save_shoot_index_atomic(cache_dir, &updated.shoot_root, &updated);
        }
    }

    summary
}

/// Automatically prunes stale entries across all currently online **Library Roots**.
/// Disconnected roots are never evicted.
pub fn prune_online_drives(cache_dir: &Path, drives: &[LibraryDriveState]) -> PruneSummary {
    let mut total = PruneSummary::default();
    for drive in drives {
        if drive.status == DriveStatus::Online {
            let shoot_roots: Vec<PathBuf> =
                drive.shoots.iter().map(|s| s.abs_path.clone()).collect();
            total.add(prune_online_library_root(
                cache_dir,
                &drive.root_path,
                &shoot_roots,
            ));
        }
    }
    total
}

/// Manually prunes stale/corrupt entries (`Stale`) or clears the entire cache (`All`).
/// Under `Stale`, valid entries belonging to disconnected **Library Roots** are preserved.
pub fn prune_offline_cache_manual(
    cache_dir: &Path,
    drives: &[LibraryDriveState],
    mode: CachePruneMode,
) -> PruneSummary {
    match mode {
        CachePruneMode::All => {
            if !cache_dir.exists() {
                return PruneSummary::default();
            }
            let shoots_removed = std::fs::read_dir(cache_dir.join("shoots"))
                .ok()
                .map_or(0, |rd| rd.flatten().filter(|e| e.path().is_dir()).count());
            let (bytes_reclaimed, previews_removed) = dir_size_and_webp_count(cache_dir);
            if std::fs::remove_dir_all(cache_dir).is_ok() {
                PruneSummary {
                    shoots_removed,
                    previews_removed,
                    bytes_reclaimed,
                }
            } else {
                PruneSummary::default()
            }
        }
        CachePruneMode::Stale => {
            let mut summary = prune_online_drives(cache_dir, drives);
            let shoots_base = cache_dir.join("shoots");
            if let Ok(entries) = std::fs::read_dir(&shoots_base) {
                for entry in entries.flatten() {
                    let entry_dir = entry.path();
                    if !entry_dir.is_dir() {
                        continue;
                    }
                    let valid = std::fs::read_to_string(entry_dir.join("index.json"))
                        .ok()
                        .and_then(|raw| serde_json::from_str::<OfflineShootIndex>(&raw).ok())
                        .is_some_and(|idx| idx.version == OFFLINE_CACHE_VERSION);
                    if !valid {
                        let (bytes, webps) = dir_size_and_webp_count(&entry_dir);
                        if std::fs::remove_dir_all(&entry_dir).is_ok() {
                            summary.shoots_removed += 1;
                            summary.previews_removed += webps;
                            summary.bytes_reclaimed += bytes;
                        }
                    }
                }
            }
            summary
        }
    }
}

/// Indexes all **Shoots** on a connected **Library Root**, emitting progress updates and first
/// pruning any stale cached entries for that root.
pub fn cache_library_drive(
    cache_dir: &Path,
    drive_name: &str,
    root_path: &Path,
    shoots: &[ShootSummary],
    cancel: Option<&AtomicBool>,
    progress_tx: Option<&crossbeam_channel::Sender<DriveCacheProgress>>,
) -> DriveCacheSummary {
    let shoot_roots: Vec<PathBuf> = shoots.iter().map(|s| s.abs_path.clone()).collect();
    let _ = prune_online_library_root(cache_dir, root_path, &shoot_roots);

    let mut summary = DriveCacheSummary {
        drive_name: drive_name.to_string(),
        root_path: root_path.to_path_buf(),
        shoots_indexed: 0,
        generated: 0,
        reused: 0,
        failed: 0,
    };
    let total = shoots.len();

    for (idx, shoot_sum) in shoots.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        if let Some(tx) = progress_tx {
            let _ = tx.send(DriveCacheProgress {
                drive_name: drive_name.to_string(),
                root_path: root_path.to_path_buf(),
                shoots_completed: idx,
                shoots_total: total,
                current_shoot: shoot_sum.rel_path.clone(),
            });
        }
        match open_shoot(&shoot_sum.abs_path) {
            Ok(opened) => {
                let stats = cache_shoot_previews(cache_dir, Some(root_path), &opened, cancel);
                summary.shoots_indexed += 1;
                summary.generated += stats.generated;
                summary.reused += stats.reused;
                summary.failed += stats.failed;
            }
            Err(err) => {
                summary.failed += 1;
                tracing::warn!(
                    shoot = %shoot_sum.abs_path.display(),
                    error = %err,
                    "failed to open shoot during :cache-drive"
                );
            }
        }
    }

    if let Some(tx) = progress_tx {
        let _ = tx.send(DriveCacheProgress {
            drive_name: drive_name.to_string(),
            root_path: root_path.to_path_buf(),
            shoots_completed: summary.shoots_indexed,
            shoots_total: total,
            current_shoot: String::new(),
        });
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AspectPreset;
    use crate::test_fixtures::encode_solid_rgb_jpeg;
    use tempfile::TempDir;

    fn make_minimal_fuji_raf(embedded_jpeg: &[u8]) -> Vec<u8> {
        let jpeg_offset = 0x100u32;
        let mut raf = vec![0u8; jpeg_offset as usize + embedded_jpeg.len()];
        raf[..15].copy_from_slice(b"FUJIFILMCCD-RAW");
        raf[0x54..0x58].copy_from_slice(&jpeg_offset.to_be_bytes());
        raf[0x58..0x5C].copy_from_slice(&(embedded_jpeg.len() as u32).to_be_bytes());
        raf[jpeg_offset as usize..].copy_from_slice(embedded_jpeg);
        raf
    }

    #[test]
    fn caches_large_jpeg_and_raw_only_previews_and_reuses_without_reencoding() {
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("offline_cache");
        let shoot_root = tmp.path().join("lib/2026/2026-12-22");
        std::fs::create_dir_all(&shoot_root).unwrap();

        let big_jpg = encode_solid_rgb_jpeg(1600, 1000, [120, 80, 40], 90);
        let jpg_path = shoot_root.join("BIG.JPG");
        std::fs::write(&jpg_path, &big_jpg).unwrap();

        let small_jpg = encode_solid_rgb_jpeg(320, 240, [40, 120, 200], 90);
        let raf_path = shoot_root.join("RAWONLY.RAF");
        std::fs::write(&raf_path, make_minimal_fuji_raf(&small_jpg)).unwrap();

        let mut shoot = Shoot {
            root: shoot_root.clone(),
            photos: vec![
                PhotoItem {
                    key: "big".into(),
                    stem: "BIG".into(),
                    variant_id: None,
                    jpeg_path: Some(jpg_path),
                    raw_path: None,
                    physical_folder: FolderSlot::Selected,
                    mark: Mark::Keep,
                    last_executed_folder: Some(FolderSlot::Selected),
                    mark_dirty: false,
                    capture_time: None,
                    exif: ExifSummary {
                        model: Some("X-T5".into()),
                        ..Default::default()
                    },
                    edit: EditParams {
                        exposure_ev: 0.5,
                        aspect: AspectPreset::Ratio3x2,
                        ..Default::default()
                    },
                    exports: BTreeMap::new(),
                },
                PhotoItem {
                    key: "rawonly".into(),
                    stem: "RAWONLY".into(),
                    variant_id: None,
                    jpeg_path: None,
                    raw_path: Some(raf_path),
                    physical_folder: FolderSlot::Root,
                    mark: Mark::Unmarked,
                    last_executed_folder: Some(FolderSlot::Root),
                    mark_dirty: false,
                    capture_time: None,
                    exif: ExifSummary::default(),
                    edit: EditParams::default(),
                    exports: BTreeMap::new(),
                },
            ],
            manifest_dirty: false,
            had_manifest_on_disk: false,
            stale_exports_to_clean: Vec::new(),
            next_variant_ids: BTreeMap::new(),
        };

        let stats1 = cache_shoot_previews(&cache_dir, Some(tmp.path()), &shoot, None);
        assert_eq!(stats1.generated, 2);
        assert_eq!(stats1.reused, 0);
        assert_eq!(stats1.failed, 0);

        // Verify downscaled WebP max edge <= 1024 and RAW-only preview decodes.
        let big_webp =
            shoot_previews_dir(&cache_dir, &shoot_root).join(photo_preview_filename("big"));
        let decoded_big = decode_photo_file(&big_webp).unwrap();
        assert_eq!(decoded_big.width, 1024);
        assert_eq!(decoded_big.height, 640);

        let raw_webp =
            shoot_previews_dir(&cache_dir, &shoot_root).join(photo_preview_filename("rawonly"));
        let decoded_raw = decode_photo_file(&raw_webp).unwrap();
        assert_eq!((decoded_raw.width, decoded_raw.height), (320, 240));

        // Second pass reuses both previews without regenerating.
        let stats2 = cache_shoot_previews(&cache_dir, Some(tmp.path()), &shoot, None);
        assert_eq!(stats2.generated, 0);
        assert_eq!(stats2.reused, 2);

        // Metadata-only sync updates edits/marks without modifying WebP bytes or mtime.
        let before_bytes = std::fs::read(&big_webp).unwrap();
        let before_mtime = std::fs::metadata(&big_webp).unwrap().modified().unwrap();
        shoot.photos[0].edit.exposure_ev = 1.2;
        shoot.photos[0].mark = Mark::Reject;
        sync_shoot_metadata_to_offline_cache(&cache_dir, Some(tmp.path()), &shoot);
        assert_eq!(std::fs::read(&big_webp).unwrap(), before_bytes);
        assert_eq!(
            std::fs::metadata(&big_webp).unwrap().modified().unwrap(),
            before_mtime
        );

        // Remove source shoot completely and reload from offline cache.
        std::fs::remove_dir_all(&shoot_root).unwrap();
        let offline = load_offline_shoot(&cache_dir, &shoot_root).expect("cached shoot loads");
        assert_eq!(offline.photos.len(), 2);
        assert_eq!(offline.photos[0].mark, Mark::Reject);
        assert!((offline.photos[0].edit.exposure_ev - 1.2).abs() < 1e-4);
        assert_eq!(offline.photos[0].exif.model.as_deref(), Some("X-T5"));
        assert!(offline.photos[0].jpeg_path.is_some());
        assert!(offline.photos[0].raw_path.is_none());
        assert!(offline.photos[1].jpeg_path.is_none());
        assert!(offline.photos[1].raw_path.is_some());

        // Deleting previews or corrupting index returns None cleanly without panicking.
        std::fs::remove_dir_all(shoot_previews_dir(&cache_dir, &shoot_root)).unwrap();
        assert!(load_offline_shoot(&cache_dir, &shoot_root).is_none());

        std::fs::write(shoot_index_path(&cache_dir, &shoot_root), "{not json").unwrap();
        assert!(load_offline_shoot(&cache_dir, &shoot_root).is_none());

        std::fs::remove_dir_all(&cache_dir).unwrap();
        assert!(load_offline_shoot(&cache_dir, &shoot_root).is_none());
    }

    #[test]
    fn drive_caching_non_eviction_online_pruning_and_manual_prune_work() {
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("offline_cache");

        let drive_a = tmp.path().join("drive_a");
        let a_shoot1 = drive_a.join("2025/2025-01-01");
        std::fs::create_dir_all(&a_shoot1).unwrap();
        std::fs::write(
            a_shoot1.join("A1.JPG"),
            encode_solid_rgb_jpeg(64, 48, [10, 20, 30], 85),
        )
        .unwrap();

        let drive_b = tmp.path().join("drive_b");
        let b_shoot1 = drive_b.join("2026/2026-01-01");
        let b_shoot2 = drive_b.join("2026/2026-01-02");
        std::fs::create_dir_all(&b_shoot1).unwrap();
        std::fs::create_dir_all(&b_shoot2).unwrap();
        std::fs::write(
            b_shoot1.join("B1.JPG"),
            encode_solid_rgb_jpeg(64, 48, [100, 120, 140], 85),
        )
        .unwrap();
        std::fs::write(
            b_shoot1.join("B2.JPG"),
            encode_solid_rgb_jpeg(64, 48, [200, 120, 40], 85),
        )
        .unwrap();
        std::fs::write(
            b_shoot2.join("B3.JPG"),
            encode_solid_rgb_jpeg(64, 48, [50, 200, 80], 85),
        )
        .unwrap();

        let a_shoots = vec![ShootSummary {
            rel_path: "2025/2025-01-01".into(),
            abs_path: a_shoot1.clone(),
            counts: crate::shoot::ShootCounts::default(),
        }];
        let b_shoots = vec![
            ShootSummary {
                rel_path: "2026/2026-01-01".into(),
                abs_path: b_shoot1.clone(),
                counts: crate::shoot::ShootCounts::default(),
            },
            ShootSummary {
                rel_path: "2026/2026-01-02".into(),
                abs_path: b_shoot2.clone(),
                counts: crate::shoot::ShootCounts::default(),
            },
        ];

        // Index Drive A with progress reporting.
        let (tx, rx) = crossbeam_channel::unbounded();
        let sum_a = cache_library_drive(&cache_dir, "DriveA", &drive_a, &a_shoots, None, Some(&tx));
        assert_eq!(sum_a.shoots_indexed, 1);
        assert_eq!(sum_a.generated, 1);
        assert!(rx.try_iter().count() >= 2);

        // Second pass reuses Drive A preview.
        let sum_a2 = cache_library_drive(&cache_dir, "DriveA", &drive_a, &a_shoots, None, None);
        assert_eq!(sum_a2.generated, 0);
        assert_eq!(sum_a2.reused, 1);

        // Disconnect Drive A, then index Drive B -> Drive A is NEVER evicted!
        std::fs::remove_dir_all(&drive_a).unwrap();
        let sum_b = cache_library_drive(&cache_dir, "DriveB", &drive_b, &b_shoots, None, None);
        assert_eq!(sum_b.shoots_indexed, 2);
        assert_eq!(sum_b.generated, 3);
        assert!(load_offline_shoot(&cache_dir, &a_shoot1).is_some());

        // Delete B2.JPG and entire b_shoot2 on online Drive B, then auto-prune online drives.
        std::fs::remove_file(b_shoot1.join("B2.JPG")).unwrap();
        std::fs::remove_dir_all(&b_shoot2).unwrap();
        let drives = vec![
            LibraryDriveState {
                name: "DriveA".into(),
                root_path: drive_a,
                status: DriveStatus::Offline,
                shoots: a_shoots,
            },
            LibraryDriveState {
                name: "DriveB".into(),
                root_path: drive_b,
                status: DriveStatus::Online,
                shoots: vec![b_shoots[0].clone()],
            },
        ];
        let pruned = prune_online_drives(&cache_dir, &drives);
        assert_eq!(pruned.shoots_removed, 1);
        assert_eq!(pruned.previews_removed, 2);
        assert!(pruned.bytes_reclaimed > 0);
        // Drive A offline shoot preserved; B1 survives; B2 & b_shoot2 gone.
        assert!(load_offline_shoot(&cache_dir, &a_shoot1).is_some());
        assert!(load_offline_shoot(&cache_dir, &b_shoot2).is_none());
        let b1_loaded = load_offline_shoot(&cache_dir, &b_shoot1).unwrap();
        assert_eq!(b1_loaded.photos.len(), 1);
        assert_eq!(b1_loaded.photos[0].stem, "B1");

        // Manual Stale prune cleans corrupt dir while keeping Drive A intact.
        let corrupt = cache_dir.join("shoots/corrupt_entry");
        std::fs::create_dir_all(&corrupt).unwrap();
        std::fs::write(corrupt.join("index.json"), "{bad").unwrap();
        let stale = prune_offline_cache_manual(&cache_dir, &drives, CachePruneMode::Stale);
        assert_eq!(stale.shoots_removed, 1);
        assert!(load_offline_shoot(&cache_dir, &a_shoot1).is_some());

        // Manual All prune reclaims everything cleanly.
        let all = prune_offline_cache_manual(&cache_dir, &drives, CachePruneMode::All);
        assert_eq!(all.shoots_removed, 2);
        assert_eq!(all.previews_removed, 2);
        assert!(all.bytes_reclaimed > 0);
        assert!(!cache_dir.exists());
    }

    #[test]
    fn cache_shoot_previews_with_progress_emits_monotonic_updates_and_respects_cancel() {
        let dir = TempDir::new().unwrap();
        let cache_dir = dir.path().join("offline_cache");
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        for name in ["P1.JPG", "P2.JPG", "P3.JPG"] {
            std::fs::write(
                shoot_dir.join(name),
                encode_solid_rgb_jpeg(32, 24, [100, 120, 140], 90),
            )
            .unwrap();
        }
        let shoot = open_shoot(&shoot_dir).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let stats = cache_shoot_previews_with_progress(&cache_dir, None, &shoot, None, Some(&tx));
        assert_eq!(stats.generated, 3);
        let events: Vec<ShootCacheProgress> = rx.try_iter().collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].completed, 0);
        assert_eq!(events[0].total, 3);
        assert_eq!(events[1].completed, 1);
        assert_eq!(events[2].completed, 2);
        assert_eq!(events[3].completed, 3);
        assert!(events.iter().all(|e| e.shoot_root == shoot_dir));

        let cancel = AtomicBool::new(true);
        let (tx2, rx2) = crossbeam_channel::unbounded();
        let cancelled_stats =
            cache_shoot_previews_with_progress(&cache_dir, None, &shoot, Some(&cancel), Some(&tx2));
        assert_eq!(cancelled_stats.generated, 0);
        assert_eq!(cancelled_stats.reused, 0);
        let cancelled_events: Vec<ShootCacheProgress> = rx2.try_iter().collect();
        // Only the initial 0/3 event is sent before loop sees cancel=true and exits.
        assert_eq!(cancelled_events.len(), 1);
        assert_eq!(cancelled_events[0].completed, 0);
    }

    #[test]
    fn offline_cache_reuses_single_webp_preview_across_variants_and_preserves_edits() {
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("offline_cache");
        let shoot_root = tmp.path().join("shoot");
        std::fs::create_dir_all(&shoot_root).unwrap();
        std::fs::write(
            shoot_root.join("IMG.JPG"),
            encode_solid_rgb_jpeg(64, 48, [80, 140, 200], 85),
        )
        .unwrap();

        let mut shoot = open_shoot(&shoot_root).unwrap();
        shoot.set_edit(
            0,
            EditParams {
                exposure_ev: 0.2,
                ..Default::default()
            },
        );
        let v1 = shoot.create_variant(0, true).unwrap();
        shoot.set_edit(
            v1,
            EditParams {
                exposure_ev: 0.8,
                rotate_90: 1,
                ..Default::default()
            },
        );
        let v2 = shoot.create_variant(0, false).unwrap();
        assert_eq!(shoot.photos.len(), 3);

        let stats = cache_shoot_previews(&cache_dir, None, &shoot, None);
        assert_eq!(stats.generated, 1);
        assert_eq!(stats.reused, 2);
        let webp_count = std::fs::read_dir(shoot_previews_dir(&cache_dir, &shoot_root))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "webp"))
            .count();
        assert_eq!(webp_count, 1);

        let loaded = load_offline_shoot(&cache_dir, &shoot_root).unwrap();
        assert_eq!(loaded.photos.len(), 3);
        assert_eq!(loaded.photos[0].variant_id, None);
        assert_eq!(loaded.photos[1].variant_id, Some(1));
        assert_eq!(loaded.photos[2].variant_id, Some(2));
        assert!((loaded.photos[0].edit.exposure_ev - 0.2).abs() < 1e-4);
        assert!((loaded.photos[1].edit.exposure_ev - 0.8).abs() < 1e-4);
        assert_eq!(loaded.photos[1].edit.rotate_90, 1);
        assert!(loaded.photos[2].edit.is_identity());
        assert_eq!(loaded.next_variant_ids.get("img").copied(), Some(3));

        // Sync metadata after deleting variant _01 and editing variant _02.
        shoot.delete_variant(v1).unwrap();
        shoot.set_edit(
            v2 - 1,
            EditParams {
                exposure_ev: -0.5,
                ..Default::default()
            },
        );
        sync_shoot_metadata_to_offline_cache(&cache_dir, None, &shoot);
        let reloaded = load_offline_shoot(&cache_dir, &shoot_root).unwrap();
        assert_eq!(reloaded.photos.len(), 2);
        assert_eq!(reloaded.photos[1].variant_id, Some(2));
        assert!((reloaded.photos[1].edit.exposure_ev + 0.5).abs() < 1e-4);
    }
}
