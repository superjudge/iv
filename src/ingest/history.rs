use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{IngestFileRef, IngestScan};

/// Schema version for the disposable local ingest history log.
pub const INGEST_HISTORY_VERSION: u32 = 1;

/// Filename of the disposable ingest history log stored in the user cache directory.
pub const INGEST_HISTORY_FILENAME: &str = "ingest_history.json";

/// Maximum prefix bytes read per file when computing a fast content fingerprint.
const PARTIAL_HASH_BYTES: usize = 64 * 1024;

/// How an **Ingest Source** photo was previously handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestDisposition {
    Copied,
    SkippedTrash,
}

/// Recorded disposition for a single content fingerprint in [`IngestHistory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestHistoryEntry {
    pub disposition: IngestDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_shoot: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_stem: Option<String>,
}

/// Disposable local ingest history keyed by fast content fingerprint.
///
/// Per ADR-0001, wiping this file never loses user work; on-disk four-**Slot** checks act as a
/// safety net when re-ingesting from an unformatted **Ingest Source**.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestHistory {
    #[serde(default = "default_history_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, IngestHistoryEntry>,
}

fn default_history_version() -> u32 {
    INGEST_HISTORY_VERSION
}

impl Default for IngestHistory {
    fn default() -> Self {
        Self {
            version: INGEST_HISTORY_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

/// Returns the default platform cache path for `ingest_history.json`.
pub fn default_ingest_history_path() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.cache_dir().join(INGEST_HISTORY_FILENAME)
    } else {
        PathBuf::from(INGEST_HISTORY_FILENAME)
    }
}

/// Derives the `ingest_history.json` path adjacent to `library_cache_path` (isolating tests cleanly).
pub fn ingest_history_path_for_cache(library_cache_path: &Path) -> PathBuf {
    match library_cache_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(INGEST_HISTORY_FILENAME),
        _ => PathBuf::from(INGEST_HISTORY_FILENAME),
    }
}

fn partial_file_sha256(path: &Path) -> [u8; 32] {
    let mut hasher = Sha256::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let mut buf = [0u8; 16 * 1024];
        let mut remaining = PARTIAL_HASH_BYTES;
        while remaining > 0 {
            let to_read = buf.len().min(remaining);
            match file.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                    remaining -= n;
                }
                Err(_) => break,
            }
        }
    }
    hasher.finalize().into()
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Computes a fast, deterministic content fingerprint from file size(s), EXIF capture time,
/// and a bounded SHA-256 hash of each file's header (first 64 KiB).
///
/// Intentionally excludes filesystem `mtime` so mount timezone differences never break matching.
pub fn compute_item_fingerprint(
    jpeg: Option<&IngestFileRef>,
    raw: Option<&IngestFileRef>,
    exif_capture_time: Option<NaiveDateTime>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"iv-ingest-fp-v1\0");
    if let Some(dt) = exif_capture_time {
        hasher.update(dt.format("%Y-%m-%dT%H:%M:%S").to_string().as_bytes());
    }
    hasher.update(b"\0");
    if let Some(file) = jpeg {
        hasher.update(b"J\0");
        hasher.update(file.size_bytes.to_le_bytes());
        hasher.update(partial_file_sha256(&file.path));
    }
    if let Some(file) = raw {
        hasher.update(b"R\0");
        hasher.update(file.size_bytes.to_le_bytes());
        hasher.update(partial_file_sha256(&file.path));
    }
    let digest: [u8; 32] = hasher.finalize().into();
    bytes_to_hex(&digest)
}

/// Loads `ingest_history.json`, returning an empty history on missing, corrupt, or unsupported files.
pub fn load_ingest_history(path: &Path) -> IngestHistory {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return IngestHistory::default(),
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "ignoring unreadable ingest history");
            return IngestHistory::default();
        }
    };

    match serde_json::from_str::<IngestHistory>(&raw) {
        Ok(hist) if hist.version == INGEST_HISTORY_VERSION => hist,
        Ok(hist) => {
            tracing::warn!(
                path = %path.display(),
                version = hist.version,
                "ignoring ingest history with unsupported version"
            );
            IngestHistory::default()
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "ignoring corrupt ingest history");
            IngestHistory::default()
        }
    }
}

/// Atomically writes `history` as pretty JSON to `path` (creating parent directories if needed).
pub fn save_ingest_history_atomic(path: &Path, history: &IngestHistory) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(history)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    crate::fs_atomic::write_bytes_atomic(path, &bytes, true)
}

/// Merges `outcomes` into the ingest history file at `path` and persists atomically.
pub fn record_ingest_outcomes(
    path: &Path,
    outcomes: &[(String, IngestHistoryEntry)],
) -> std::io::Result<()> {
    if outcomes.is_empty() {
        return Ok(());
    }
    let mut history = load_ingest_history(path);
    for (fp, entry) in outcomes {
        history.entries.insert(fp.clone(), entry.clone());
    }
    save_ingest_history_atomic(path, &history)
}

/// Maps scanned `item.id` → recorded [`IngestDisposition`] for every item matched in `history`.
pub fn match_scan_history(
    scan: &IngestScan,
    history: &IngestHistory,
) -> BTreeMap<String, IngestDisposition> {
    let mut matched = BTreeMap::new();
    if history.entries.is_empty() {
        return matched;
    }
    for item in &scan.items {
        if let Some(entry) = history.entries.get(&item.fingerprint) {
            matched.insert(item.id.clone(), entry.disposition);
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::make_exif_jpeg;
    use chrono::NaiveDate;
    use tempfile::TempDir;

    fn file_ref(path: &Path, name: &str, bytes: &[u8]) -> IngestFileRef {
        std::fs::write(path, bytes).unwrap();
        IngestFileRef {
            path: path.to_path_buf(),
            file_name: name.to_string(),
            size_bytes: bytes.len() as u64,
            mtime: None,
            mtp_handle: None,
        }
    }

    #[test]
    fn fingerprint_is_deterministic_distinguishes_content_and_ignores_mtime() {
        let dir = TempDir::new().unwrap();
        let a_bytes = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let b_bytes = make_exif_jpeg(24, 16, "2026:12:22 08:00:00");
        let mut ref_a1 = file_ref(&dir.path().join("A1.JPG"), "DSCF0001.JPG", &a_bytes);
        let ref_a2 = file_ref(&dir.path().join("A2.JPG"), "DSCF0001.JPG", &a_bytes);
        let ref_b = file_ref(&dir.path().join("B.JPG"), "DSCF0001.JPG", &b_bytes);

        let dt1 = NaiveDate::from_ymd_opt(2026, 12, 22)
            .unwrap()
            .and_hms_opt(8, 0, 0);
        let dt2 = NaiveDate::from_ymd_opt(2026, 12, 22)
            .unwrap()
            .and_hms_opt(9, 0, 0);

        ref_a1.mtime = dt2;
        let fp_a1 = compute_item_fingerprint(Some(&ref_a1), None, dt1);
        let fp_a2 = compute_item_fingerprint(Some(&ref_a2), None, dt1);
        let fp_b = compute_item_fingerprint(Some(&ref_b), None, dt1);
        let fp_dt2 = compute_item_fingerprint(Some(&ref_a1), None, dt2);

        assert_eq!(fp_a1, fp_a2);
        assert_ne!(fp_a1, fp_b);
        assert_ne!(fp_a1, fp_dt2);
    }

    #[test]
    fn load_recovers_from_missing_corrupt_or_wrong_version_and_records_updates() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cache/ingest_history.json");

        assert!(load_ingest_history(&path).entries.is_empty());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not valid json").unwrap();
        assert!(load_ingest_history(&path).entries.is_empty());

        std::fs::write(&path, r#"{"version": 99, "entries": {}}"#).unwrap();
        assert!(load_ingest_history(&path).entries.is_empty());

        record_ingest_outcomes(
            &path,
            &[(
                "fp1".to_string(),
                IngestHistoryEntry {
                    disposition: IngestDisposition::SkippedTrash,
                    target_shoot: None,
                    resolved_stem: None,
                },
            )],
        )
        .unwrap();
        assert_eq!(
            load_ingest_history(&path).entries["fp1"].disposition,
            IngestDisposition::SkippedTrash
        );

        // Updating a previously Trash-skipped photo to Copied persists cleanly.
        record_ingest_outcomes(
            &path,
            &[(
                "fp1".to_string(),
                IngestHistoryEntry {
                    disposition: IngestDisposition::Copied,
                    target_shoot: Some(PathBuf::from("/lib/2026/2026-12-22")),
                    resolved_stem: Some("IMG_1".to_string()),
                },
            )],
        )
        .unwrap();
        let loaded = load_ingest_history(&path);
        assert_eq!(loaded.entries["fp1"].disposition, IngestDisposition::Copied);
        assert_eq!(
            loaded.entries["fp1"].resolved_stem.as_deref(),
            Some("IMG_1")
        );
    }

    #[test]
    fn ingest_history_path_for_cache_shares_parent_directory() {
        assert_eq!(
            ingest_history_path_for_cache(Path::new("/tmp/iv-test/library_cache.json")),
            PathBuf::from("/tmp/iv-test/ingest_history.json")
        );
    }
}
