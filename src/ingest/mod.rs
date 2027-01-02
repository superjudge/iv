pub mod detect;
pub mod execute;
pub mod history;
pub mod mtp;
pub mod plan;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};
use rayon::prelude::*;
use thiserror::Error;

use crate::decode::{is_jpeg_ext, is_raw_ext, read_exif_header};
use crate::fs_atomic::{CopyOutcome, copy_file_atomic_no_overwrite};
use crate::model::ExifSummary;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "avi", "mts", "m2ts", "mkv", "webm", "3gp", "insv",
];
const MAX_VIDEO_EXAMPLES: usize = 5;

/// Errors produced while scanning an **Ingest Source** or executing an **Ingest Plan**.
#[derive(Debug, Error)]
pub enum IngestError {
    #[error("ingest source not found or not a directory: {0}")]
    SourceNotFound(PathBuf),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid ingest plan: {0}")]
    InvalidPlan(String),

    #[error("target shoot is locked by another process: {0}")]
    TargetLocked(PathBuf),

    #[error("unsafe target path: {0}")]
    UnsafePath(String),

    #[error("destination collision: {0}")]
    Collision(PathBuf),
}

/// Outcome of copying a single file from an **Ingest Source** to a destination path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestCopyOutcome {
    Copied(u64),
    Collision,
}

/// Returns `true` for recognized video container extensions (case-insensitive, optional leading dot).
pub fn is_video_ext(ext: &str) -> bool {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Metadata for a single source file discovered on an **Ingest Source**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestFileRef {
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    pub mtime: Option<NaiveDateTime>,
    pub mtp_handle: Option<u64>,
}

/// Origin of the capture date assigned to an [`IngestItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestDateSource {
    Exif,
    FileMtime,
    Unknown,
}

/// A single photo (JPEG, RAW, or RAW+JPEG pair within the same source subfolder) ready for **Ingest**.
#[derive(Debug, Clone, PartialEq)]
pub struct IngestItem {
    /// Unique identifier within a scan (`<rel_dir_lower>/<stem_lower>`).
    pub id: String,
    /// Relative directory under the scan root (e.g. `DCIM/100_FUJI` or empty).
    pub rel_dir: PathBuf,
    /// Original-case stem (prefers JPEG stem when paired).
    pub stem: String,
    pub jpeg: Option<IngestFileRef>,
    pub raw: Option<IngestFileRef>,
    pub capture_time: Option<NaiveDateTime>,
    pub date_source: IngestDateSource,
    pub exif: ExifSummary,
    pub total_bytes: u64,
    /// Fast content fingerprint (file size + EXIF capture time + partial header hash).
    pub fingerprint: String,
}

impl IngestItem {
    /// Returns the preferred display/preview file path (JPEG if present, otherwise RAW).
    pub fn display_path(&self) -> Option<&Path> {
        self.jpeg
            .as_ref()
            .or(self.raw.as_ref())
            .map(|f| f.path.as_path())
    }

    /// Returns the calendar date used for date-based **Shoot** grouping.
    pub fn capture_date(&self, fallback_today: NaiveDate) -> NaiveDate {
        self.capture_time.map_or(fallback_today, |dt| dt.date())
    }
}

/// Snapshot of everything discovered by scanning an **Ingest Source**.
#[derive(Debug, Clone, PartialEq)]
pub struct IngestScan {
    pub source_label: String,
    pub source_root: Option<PathBuf>,
    pub items: Vec<IngestItem>,
    pub video_count: usize,
    pub video_examples: Vec<String>,
    pub mtp_storages: Vec<mtp::MtpStorageInfo>,
    pub active_mtp_storage_id: Option<u64>,
}

/// Read-only abstraction seam over an **Ingest Source** (mounted card today, PTP/MTP later).
pub trait IngestSource: Send + Sync {
    fn label(&self) -> String;
    fn root_path(&self) -> Option<&Path>;
    fn scan(&self) -> Result<IngestScan, IngestError>;
    fn copy_file_to(
        &self,
        file: &IngestFileRef,
        dst: &Path,
    ) -> Result<IngestCopyOutcome, IngestError>;
}

/// Mounted-filesystem **Ingest Source** (SD card reader, USB Mass Storage, or local folder).
///
/// Strictly read-only: never moves, renames, deletes, or writes `.iv.json` on the source media.
#[derive(Debug, Clone)]
pub struct MountedIngestSource {
    root: PathBuf,
    label: String,
}

impl MountedIngestSource {
    pub fn new(root: PathBuf) -> Self {
        let label = root
            .file_name()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        Self { root, label }
    }
}

impl IngestSource for MountedIngestSource {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn root_path(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn scan(&self) -> Result<IngestScan, IngestError> {
        if !self.root.is_dir() {
            return Err(IngestError::SourceNotFound(self.root.clone()));
        }

        let dcim_dir = self.root.join("DCIM");
        let start_dir = if dcim_dir.is_dir() {
            dcim_dir
        } else {
            self.root.clone()
        };

        let mut visited = HashSet::new();
        let mut grouped: BTreeMap<(PathBuf, String), PairBuilder> = BTreeMap::new();
        let mut video_count = 0usize;
        let mut video_examples = Vec::new();

        walk_source_dir(
            &self.root,
            &start_dir,
            &mut visited,
            &mut grouped,
            &mut video_count,
            &mut video_examples,
        )?;

        let builders: Vec<((PathBuf, String), PairBuilder)> = grouped.into_iter().collect();
        let mut items: Vec<IngestItem> = builders
            .into_par_iter()
            .map(|((rel_dir, stem_lower), builder)| build_ingest_item(rel_dir, stem_lower, builder))
            .collect();

        items.sort_by(compare_ingest_items);

        Ok(IngestScan {
            source_label: self.label.clone(),
            source_root: Some(self.root.clone()),
            items,
            video_count,
            video_examples,
            mtp_storages: Vec::new(),
            active_mtp_storage_id: None,
        })
    }

    fn copy_file_to(
        &self,
        file: &IngestFileRef,
        dst: &Path,
    ) -> Result<IngestCopyOutcome, IngestError> {
        if !self.root.is_dir() {
            return Err(IngestError::SourceNotFound(self.root.clone()));
        }
        match copy_file_atomic_no_overwrite(&file.path, dst) {
            Ok(CopyOutcome::Copied(bytes)) => Ok(IngestCopyOutcome::Copied(bytes)),
            Ok(CopyOutcome::Collision) => Ok(IngestCopyOutcome::Collision),
            Err(_io_err) if !self.root.is_dir() => {
                Err(IngestError::SourceNotFound(self.root.clone()))
            }
            Err(io_err) => Err(IngestError::Io(io_err)),
        }
    }
}

struct PairBuilder {
    jpeg: Option<(String, IngestFileRef)>,
    raw: Option<(String, IngestFileRef)>,
}

fn system_time_to_naive_local(time: SystemTime) -> NaiveDateTime {
    DateTime::<Local>::from(time).naive_local()
}

fn walk_source_dir(
    scan_root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    grouped: &mut BTreeMap<(PathBuf, String), PairBuilder>,
    video_count: &mut usize,
    video_examples: &mut Vec<String>,
) -> Result<(), IngestError> {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canon) {
        return Ok(());
    }

    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());

    let rel_dir = dir
        .strip_prefix(scan_root)
        .map(Path::to_path_buf)
        .unwrap_or_default();

    for entry in entries {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_source_dir(
                scan_root,
                &path,
                visited,
                grouped,
                video_count,
                video_examples,
            )?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if is_video_ext(ext) {
            *video_count += 1;
            if video_examples.len() < MAX_VIDEO_EXAMPLES {
                video_examples.push(name);
            }
            continue;
        }

        let is_jpeg = is_jpeg_ext(ext);
        let is_raw = !is_jpeg && is_raw_ext(ext);
        if !is_jpeg && !is_raw {
            continue;
        }

        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let meta = std::fs::metadata(&path)?;
        let mtime = meta.modified().ok().map(system_time_to_naive_local);
        let file_ref = IngestFileRef {
            path: path.clone(),
            file_name: name,
            size_bytes: meta.len(),
            mtime,
            mtp_handle: None,
        };

        // Pair strictly within the same source subfolder (`rel_dir`).
        let key = (rel_dir.clone(), stem.to_ascii_lowercase());
        let builder = grouped.entry(key).or_insert(PairBuilder {
            jpeg: None,
            raw: None,
        });
        if is_jpeg {
            builder.jpeg.get_or_insert((stem.to_string(), file_ref));
        } else {
            builder.raw.get_or_insert((stem.to_string(), file_ref));
        }
    }

    Ok(())
}

fn build_ingest_item(rel_dir: PathBuf, stem_lower: String, builder: PairBuilder) -> IngestItem {
    let (jpeg_stem, jpeg) = match builder.jpeg {
        Some((s, f)) => (Some(s), Some(f)),
        None => (None, None),
    };
    let (raw_stem, raw) = match builder.raw {
        Some((s, f)) => (Some(s), Some(f)),
        None => (None, None),
    };
    let stem = jpeg_stem.or(raw_stem).unwrap_or_else(|| stem_lower.clone());

    let jpeg_header = jpeg.as_ref().map(|f| read_exif_header(&f.path));
    let raw_header = if jpeg_header
        .as_ref()
        .is_none_or(|h| h.capture_time.is_none())
    {
        raw.as_ref().map(|f| read_exif_header(&f.path))
    } else {
        None
    };

    let exif_time = jpeg_header
        .as_ref()
        .and_then(|h| h.capture_time)
        .or_else(|| raw_header.as_ref().and_then(|h| h.capture_time));
    let exif = jpeg_header
        .or(raw_header)
        .map(|h| h.summary)
        .unwrap_or_default();

    let (capture_time, date_source) = if let Some(dt) = exif_time {
        (Some(dt), IngestDateSource::Exif)
    } else if let Some(mtime) = jpeg
        .as_ref()
        .and_then(|f| f.mtime)
        .or_else(|| raw.as_ref().and_then(|f| f.mtime))
    {
        (Some(mtime), IngestDateSource::FileMtime)
    } else {
        (None, IngestDateSource::Unknown)
    };

    let total_bytes =
        jpeg.as_ref().map_or(0, |f| f.size_bytes) + raw.as_ref().map_or(0, |f| f.size_bytes);
    let rel_lower = rel_dir.to_string_lossy().to_ascii_lowercase();
    let id = if rel_lower.is_empty() {
        stem_lower
    } else {
        format!("{rel_lower}/{stem_lower}")
    };

    let fingerprint = history::compute_item_fingerprint(jpeg.as_ref(), raw.as_ref(), exif_time);

    IngestItem {
        id,
        rel_dir,
        stem,
        jpeg,
        raw,
        capture_time,
        date_source,
        exif,
        total_bytes,
        fingerprint,
    }
}

pub(super) fn compare_ingest_items(a: &IngestItem, b: &IngestItem) -> std::cmp::Ordering {
    match (a.capture_time, b.capture_time) {
        (Some(ta), Some(tb)) => ta.cmp(&tb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
    .then_with(|| a.rel_dir.cmp(&b.rel_dir))
    .then_with(|| {
        a.stem
            .to_ascii_lowercase()
            .cmp(&b.stem.to_ascii_lowercase())
    })
    .then_with(|| a.stem.cmp(&b.stem))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_fixtures::{encode_rgb_jpeg_with_exif, encode_solid_rgb_jpeg};
    use exif::{Field, In, Tag, Value};
    use tempfile::TempDir;

    pub(crate) fn make_exif_jpeg(w: u16, h: u16, dt: &str) -> Vec<u8> {
        if dt.is_empty() {
            return encode_solid_rgb_jpeg(w, h, [110, 110, 110], 90);
        }
        let rgb = vec![110u8; usize::from(w) * usize::from(h) * 3];
        let fields = [Field {
            tag: Tag::DateTimeOriginal,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
        }];
        encode_rgb_jpeg_with_exif(w, h, &rgb, &fields)
    }

    pub(crate) fn make_minimal_fuji_raf(embedded_jpeg: &[u8]) -> Vec<u8> {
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

    #[test]
    fn scans_dcim_pairs_strictly_per_subfolder_and_detects_videos() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("SD_CARD");
        let jpg_a = make_exif_jpeg(16, 16, "2026:12:20 10:00:00");
        let raf_a = make_minimal_fuji_raf(&jpg_a);
        let jpg_b = make_exif_jpeg(16, 16, "2026:12:21 12:00:00");
        let raf_b = make_minimal_fuji_raf(&jpg_b);

        // Same stem DSCF0001 across two DCF subfolders MUST stay separate items!
        write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_a);
        write_file(&card.join("DCIM/100_FUJI/DSCF0001.RAF"), &raf_a);
        write_file(&card.join("DCIM/101_FUJI/DSCF0001.RAF"), &raf_b);
        // Video clips detected and excluded from photo items
        write_file(&card.join("DCIM/100_FUJI/CLIP0001.MOV"), b"video-bytes-1");
        write_file(&card.join("DCIM/101_FUJI/clip0002.mp4"), b"video-bytes-2");
        // Hidden dotfiles ignored
        write_file(&card.join("DCIM/100_FUJI/.DSCF9999.JPG"), &jpg_b);
        // Unrelated file outside DCIM ignored when DCIM exists
        write_file(&card.join("MISC/README.JPG"), &jpg_b);

        let source = MountedIngestSource::new(card.clone());
        let scan = source.scan().unwrap();

        assert_eq!(scan.source_label, "SD_CARD");
        assert_eq!(scan.video_count, 2);
        assert_eq!(scan.video_examples, vec!["CLIP0001.MOV", "clip0002.mp4"]);
        assert_eq!(scan.items.len(), 2);

        let first = &scan.items[0];
        assert_eq!(first.rel_dir, PathBuf::from("DCIM/100_FUJI"));
        assert_eq!(first.stem, "DSCF0001");
        assert!(first.jpeg.is_some() && first.raw.is_some());
        assert_eq!(first.date_source, IngestDateSource::Exif);

        let second = &scan.items[1];
        assert_eq!(second.rel_dir, PathBuf::from("DCIM/101_FUJI"));
        assert_eq!(second.stem, "DSCF0001");
        assert!(second.jpeg.is_none() && second.raw.is_some());
        assert_eq!(second.date_source, IngestDateSource::Exif);

        // Source remains untouched (no .iv.json or sidecars written).
        assert!(!card.join(".iv.json").exists());
        assert!(!card.join("DCIM/100_FUJI/.iv.json").exists());
    }

    #[test]
    fn falls_back_to_file_mtime_when_exif_capture_time_is_missing() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("folder");
        let jpg_no_exif = make_exif_jpeg(16, 16, "");
        let path = src.join("NOEXIF.JPG");
        write_file(&path, &jpg_no_exif);

        let scan = MountedIngestSource::new(src).scan().unwrap();
        assert_eq!(scan.items.len(), 1);
        assert_eq!(scan.items[0].date_source, IngestDateSource::FileMtime);
        assert!(scan.items[0].capture_time.is_some());
    }

    #[test]
    fn video_ext_helper_is_case_insensitive_with_optional_dot() {
        assert!(is_video_ext("MP4"));
        assert!(is_video_ext(".mov"));
        assert!(is_video_ext("MTS"));
        assert!(!is_video_ext("jpg"));
        assert!(!is_video_ext(".raf"));
    }

    #[test]
    fn missing_source_returns_source_not_found() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("unmounted_card");
        let err = MountedIngestSource::new(missing.clone())
            .scan()
            .unwrap_err();
        assert!(matches!(err, IngestError::SourceNotFound(p) if p == missing));
    }
}
