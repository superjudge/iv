use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};

use super::ShootError;

/// Current `.iv.json` manifest schema version.
pub const MANIFEST_VERSION: u32 = 1;

/// Filename of the per-shoot hidden manifest in the shoot root directory.
pub const MANIFEST_FILENAME: &str = ".iv.json";

fn default_manifest_version() -> u32 {
    MANIFEST_VERSION
}

/// Persisted metadata about a single rendered export file for a preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRecord {
    pub filename: String,
    pub fingerprint: String,
}

/// Persisted stale export entry queued for removal on the next `execute_shoot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleExportRecord {
    pub preset: String,
    pub filename: String,
}

/// Persisted per-photo culling, edit, timestamp, and export state inside `.iv.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PhotoRecord {
    pub stem: String,
    pub mark: Mark,
    pub last_executed_folder: Option<FolderSlot>,
    pub mark_dirty: bool,
    pub capture_time: Option<NaiveDateTime>,
    #[serde(default)]
    pub exif: ExifSummary,
    pub edit: EditParams,
    pub exports: BTreeMap<String, ExportRecord>,
}

/// Hidden per-shoot manifest stored at `<shoot_root>/.iv.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub photos: BTreeMap<String, PhotoRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_exports: Vec<StaleExportRecord>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            photos: BTreeMap::new(),
            stale_exports: Vec::new(),
        }
    }
}

/// Loads `.iv.json` from `shoot_root`, returning `Ok(None)` when no manifest exists yet.
pub fn load_manifest(shoot_root: &Path) -> Result<Option<Manifest>, ShootError> {
    let path = shoot_root.join(MANIFEST_FILENAME);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ShootError::Io(err)),
    };

    let manifest: Manifest = serde_json::from_str(&raw)?;
    if manifest.version != MANIFEST_VERSION {
        return Err(ShootError::UnsupportedManifestVersion(manifest.version));
    }
    Ok(Some(manifest))
}

/// Atomically writes `manifest` as pretty JSON to `<shoot_root>/.iv.json`.
pub fn save_manifest_atomic(shoot_root: &Path, manifest: &Manifest) -> Result<(), ShootError> {
    let json = serde_json::to_string_pretty(manifest)?;
    let target = shoot_root.join(MANIFEST_FILENAME);
    let pid = std::process::id();

    for attempt in 0..16u32 {
        let tmp_name = if attempt == 0 {
            format!("{MANIFEST_FILENAME}.tmp.{pid}")
        } else {
            format!("{MANIFEST_FILENAME}.tmp.{pid}.{attempt}")
        };
        let tmp_path = shoot_root.join(tmp_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let write_res = (|| -> std::io::Result<()> {
                    file.write_all(json.as_bytes())?;
                    file.write_all(b"\n")?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(err) = write_res {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(ShootError::Io(err));
                }
                if let Err(err) = std::fs::rename(&tmp_path, &target) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(ShootError::Io(err));
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(ShootError::Io(err)),
        }
    }

    Err(ShootError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary manifest path",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use tempfile::TempDir;

    #[test]
    fn load_manifest_returns_none_when_absent_and_errors_on_corrupt_or_bad_version() {
        let dir = TempDir::new().unwrap();
        assert_eq!(load_manifest(dir.path()).unwrap(), None);

        std::fs::write(dir.path().join(MANIFEST_FILENAME), "{ broken json").unwrap();
        assert!(matches!(
            load_manifest(dir.path()),
            Err(ShootError::Json(_))
        ));

        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            r#"{"version": 99, "photos": {}}"#,
        )
        .unwrap();
        assert!(matches!(
            load_manifest(dir.path()),
            Err(ShootError::UnsupportedManifestVersion(99))
        ));
    }

    #[test]
    fn save_manifest_atomic_writes_pretty_json_and_roundtrips_without_leftover_temps() {
        let dir = TempDir::new().unwrap();
        let dt = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(10, 15, 30)
            .unwrap();
        let mut exports = BTreeMap::new();
        exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "DSCF0001.jpg".to_string(),
                fingerprint: "deadbeef".to_string(),
            },
        );
        let mut photos = BTreeMap::new();
        photos.insert(
            "dscf0001".to_string(),
            PhotoRecord {
                stem: "DSCF0001".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                mark_dirty: false,
                capture_time: Some(dt),
                exif: ExifSummary {
                    make: Some("FUJIFILM".to_string()),
                    model: Some("X-T5".to_string()),
                    iso: Some(320),
                    ..Default::default()
                },
                edit: EditParams {
                    rotate_90: 1,
                    exposure_ev: 0.5,
                    ..Default::default()
                },
                exports,
            },
        );
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            photos,
            stale_exports: Vec::new(),
        };

        save_manifest_atomic(dir.path(), &manifest).unwrap();
        let raw = std::fs::read_to_string(dir.path().join(MANIFEST_FILENAME)).unwrap();
        assert!(raw.contains('\n'));
        assert!(raw.contains("\"version\": 1"));
        assert!(!raw.contains("stale_exports"));

        let loaded = load_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, manifest);

        let leftover_temps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftover_temps.is_empty());
    }

    #[test]
    fn partial_manifest_json_uses_safe_defaults() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            r#"{"photos": {"img1": {"stem": "IMG1"}}}"#,
        )
        .unwrap();
        let loaded = load_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.version, MANIFEST_VERSION);
        assert!(loaded.stale_exports.is_empty());
        let rec = &loaded.photos["img1"];
        assert_eq!(rec.stem, "IMG1");
        assert_eq!(rec.mark, Mark::Unmarked);
        assert_eq!(rec.last_executed_folder, None);
        assert!(!rec.mark_dirty);
        assert_eq!(rec.capture_time, None);
        assert_eq!(rec.exif, ExifSummary::default());
        assert_eq!(rec.edit, EditParams::default());
        assert!(rec.exports.is_empty());
    }
}
