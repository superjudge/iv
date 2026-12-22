use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::decode::{decode_photo_file, fit_dimensions_to_max, resize_rgba_bilinear};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};
use crate::shoot::{PhotoItem, Shoot};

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
    let existing_map: BTreeMap<String, OfflinePhotoEntry> =
        load_shoot_index(cache_dir, &shoot.root)
            .map(|idx| idx.photos.into_iter().map(|e| (e.key.clone(), e)).collect())
            .unwrap_or_default();

    let previews_dir = shoot_previews_dir(cache_dir, &shoot.root);
    let mut stats = OfflineCacheStats::default();
    let mut entries = Vec::with_capacity(shoot.photos.len());

    for photo in &shoot.photos {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let Some(src_path) = photo.display_path() else {
            stats.failed += 1;
            continue;
        };
        let Some((src_size, src_mtime)) = source_file_stamp(src_path) else {
            stats.failed += 1;
            continue;
        };

        let preview_file = photo_preview_filename(&photo.key);
        let dest_webp = previews_dir.join(&preview_file);
        let reusable = existing_map.get(&photo.key).is_some_and(|prev| {
            prev.source_size == src_size
                && prev.source_mtime_secs == src_mtime
                && prev.preview_file == preview_file
                && dest_webp.is_file()
        });

        if reusable {
            stats.reused += 1;
            entries.push(make_entry(photo, src_size, src_mtime, preview_file));
            continue;
        }

        match generate_webp_preview(src_path, &dest_webp) {
            Ok(()) => {
                stats.generated += 1;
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
    }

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
    let prev_by_key: BTreeMap<String, OfflinePhotoEntry> = existing
        .photos
        .into_iter()
        .map(|e| (e.key.clone(), e))
        .collect();

    let mut updated = Vec::with_capacity(shoot.photos.len());
    for photo in &shoot.photos {
        let (src_size, src_mtime, preview_file) = match prev_by_key.get(&photo.key) {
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

    for entry in index.photos {
        let preview_path = previews_dir.join(&entry.preview_file);
        let preview_exists = !entry.preview_file.is_empty() && preview_path.is_file();
        if preview_exists {
            usable_previews += 1;
        }
        let jpeg_path = (preview_exists && entry.has_jpeg).then(|| preview_path.clone());
        let raw_path = (preview_exists && entry.has_raw).then_some(preview_path);

        photos.push(PhotoItem {
            key: entry.key,
            stem: entry.stem,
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
        });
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
    })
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
}
