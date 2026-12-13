use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::LibraryRoot;
use crate::shoot::{ShootCounts, count_shoot_fast, is_shoot_dir};

const LIBRARY_CACHE_VERSION: u32 = 1;
const WORKFLOW_SUBDIRS: [&str; 4] = ["selected", "rejected", "trash", "exported"];

/// Availability status of a configured library root during scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriveStatus {
    Online,
    Offline,
}

/// Summary metadata for a single discovered shoot directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShootSummary {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub counts: ShootCounts,
}

/// Scanned or cached state for a single configured library root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryDriveState {
    pub name: String,
    pub root_path: PathBuf,
    pub status: DriveStatus,
    pub shoots: Vec<ShootSummary>,
}

fn default_cache_version() -> u32 {
    LIBRARY_CACHE_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDrive {
    name: String,
    #[serde(default)]
    shoots: Vec<ShootSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LibraryCacheFile {
    #[serde(default = "default_cache_version")]
    version: u32,
    #[serde(default)]
    roots: BTreeMap<String, CachedDrive>,
}

impl Default for LibraryCacheFile {
    fn default() -> Self {
        Self {
            version: LIBRARY_CACHE_VERSION,
            roots: BTreeMap::new(),
        }
    }
}

/// Returns the platform-appropriate default path for `iv`'s `library_cache.json`.
pub fn default_library_cache_path() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.cache_dir().join("library_cache.json")
    } else {
        PathBuf::from("library_cache.json")
    }
}

fn load_library_cache(cache_path: &Path) -> LibraryCacheFile {
    let raw = match std::fs::read_to_string(cache_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LibraryCacheFile::default();
        }
        Err(err) => {
            tracing::warn!(
                path = %cache_path.display(),
                error = %err,
                "failed to read library cache; starting with empty cache"
            );
            return LibraryCacheFile::default();
        }
    };

    match serde_json::from_str::<LibraryCacheFile>(&raw) {
        Ok(cache) if cache.version == LIBRARY_CACHE_VERSION => cache,
        Ok(cache) => {
            tracing::warn!(
                path = %cache_path.display(),
                version = cache.version,
                "ignoring unsupported library cache version"
            );
            LibraryCacheFile::default()
        }
        Err(err) => {
            tracing::warn!(
                path = %cache_path.display(),
                error = %err,
                "failed to parse library cache; starting with empty cache"
            );
            LibraryCacheFile::default()
        }
    }
}

fn save_library_cache_atomic(cache_path: &Path, cache: &LibraryCacheFile) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let dir = cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = cache_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("library_cache.json");

    let json = serde_json::to_string_pretty(cache).map_err(std::io::Error::other)?;
    let pid = std::process::id();

    for attempt in 0..16u32 {
        let tmp_path = dir.join(format!(".{file_name}.{pid}.{attempt}.tmp"));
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
                    return Err(err);
                }
                if let Err(err) = std::fs::rename(&tmp_path, cache_path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary library cache path",
    ))
}

fn format_rel_path(root: &Path, dir: &Path) -> String {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn is_ignored_subdir(name: &str) -> bool {
    name.starts_with('.') || WORKFLOW_SUBDIRS.contains(&name)
}

fn scan_root_recursive(
    root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<ShootSummary>,
) {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }

    if is_shoot_dir(dir) {
        match count_shoot_fast(dir) {
            Ok(counts) => {
                out.push(ShootSummary {
                    rel_path: format_rel_path(root, dir),
                    abs_path: dir.to_path_buf(),
                    counts,
                });
            }
            Err(err) => {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "failed to count shoot during library scan"
                );
            }
        }
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_ignored_subdir(name_str) {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|ft| {
            if ft.is_symlink() {
                path.is_dir()
            } else {
                ft.is_dir()
            }
        }) {
            subdirs.push(path);
        }
    }

    subdirs.sort();
    for sub in subdirs {
        scan_root_recursive(root, &sub, visited, out);
    }
}

/// Recursively discovers shoots under `roots`, updating `cache_path` for online roots and
/// falling back to cached shoot summaries with `DriveStatus::Offline` for unmounted roots.
pub fn scan_library(roots: &[LibraryRoot], cache_path: &Path) -> Vec<LibraryDriveState> {
    let mut cache = load_library_cache(cache_path);
    let mut cache_dirty = false;
    let mut states = Vec::with_capacity(roots.len());

    for root in roots {
        let cache_key = root.path.to_string_lossy().into_owned();
        if root.path.is_dir() {
            let mut visited = HashSet::new();
            let mut shoots = Vec::new();
            scan_root_recursive(&root.path, &root.path, &mut visited, &mut shoots);
            shoots.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

            cache.roots.insert(
                cache_key,
                CachedDrive {
                    name: root.name.clone(),
                    shoots: shoots.clone(),
                },
            );
            cache_dirty = true;

            states.push(LibraryDriveState {
                name: root.name.clone(),
                root_path: root.path.clone(),
                status: DriveStatus::Online,
                shoots,
            });
        } else {
            let shoots = cache
                .roots
                .get(&cache_key)
                .map(|entry| entry.shoots.clone())
                .unwrap_or_default();

            states.push(LibraryDriveState {
                name: root.name.clone(),
                root_path: root.path.clone(),
                status: DriveStatus::Offline,
                shoots,
            });
        }
    }

    if cache_dirty && let Err(err) = save_library_cache_atomic(cache_path, &cache) {
        tracing::warn!(
            path = %cache_path.display(),
            error = %err,
            "failed to save library cache"
        );
    }

    states
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Mark;
    use crate::shoot::open_shoot;
    use jpeg_encoder::{ColorType, Encoder};
    use tempfile::TempDir;

    fn write_tiny_jpeg(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut bytes = Vec::new();
        let encoder = Encoder::new(&mut bytes, 85);
        encoder
            .encode(&[128u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
            .unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn discovers_mixed_date_layouts_and_ignores_workflow_subdirs() {
        let dir = TempDir::new().unwrap();
        let root_path = dir.path().join("drive2026");
        write_tiny_jpeg(&root_path.join("2026/01/22/IMG1.JPG"));
        write_tiny_jpeg(&root_path.join("2026/01/22/selected/IMG2.JPG"));
        write_tiny_jpeg(&root_path.join("2026/20260125_trip/IMG3.JPG"));

        let cache_path = dir.path().join("cache/library_cache.json");
        let roots = vec![LibraryRoot {
            name: "2026".to_string(),
            path: root_path.clone(),
        }];

        let states = scan_library(&roots, &cache_path);
        assert_eq!(states.len(), 1);
        let drive = &states[0];
        assert_eq!(drive.name, "2026");
        assert_eq!(drive.root_path, root_path);
        assert_eq!(drive.status, DriveStatus::Online);
        assert_eq!(drive.shoots.len(), 2);

        let shoot1 = drive
            .shoots
            .iter()
            .find(|s| s.rel_path == "2026/01/22")
            .expect("expected 2026/01/22 shoot");
        assert_eq!(shoot1.abs_path, root_path.join("2026/01/22"));
        assert_eq!(shoot1.counts.total, 2);
        assert_eq!(shoot1.counts.unhandled, 1);
        assert_eq!(shoot1.counts.kept, 1);
        assert_eq!(shoot1.counts.rejected, 0);
        assert_eq!(shoot1.counts.trashed, 0);

        let shoot2 = drive
            .shoots
            .iter()
            .find(|s| s.rel_path == "2026/20260125_trip")
            .expect("expected 2026/20260125_trip shoot");
        assert_eq!(shoot2.abs_path, root_path.join("2026/20260125_trip"));
        assert_eq!(shoot2.counts.total, 1);
        assert_eq!(shoot2.counts.unhandled, 1);

        // Verify scan_library never creates .iv.json
        assert!(!root_path.join("2026/01/22/.iv.json").exists());
        assert!(!root_path.join("2026/20260125_trip/.iv.json").exists());

        // Also verify staged mark in .iv.json is reflected without modifying .iv.json
        let mut shoot = open_shoot(&root_path.join("2026/20260125_trip")).unwrap();
        shoot.set_mark(0, Mark::Reject);
        shoot.save_if_dirty().unwrap();

        let states_after = scan_library(&roots, &cache_path);
        let shoot2_after = states_after[0]
            .shoots
            .iter()
            .find(|s| s.rel_path == "2026/20260125_trip")
            .unwrap();
        assert_eq!(shoot2_after.counts.unhandled, 0);
        assert_eq!(shoot2_after.counts.rejected, 1);
    }

    #[test]
    fn offline_usb_drive_shows_cached_shoots_without_errors() {
        let cache_dir = TempDir::new().unwrap();
        let cache_path = cache_dir.path().join("library_cache.json");

        let usb_dir = TempDir::new().unwrap();
        let usb_root = usb_dir.path().join("2025");
        write_tiny_jpeg(&usb_root.join("2025/08/10/A.JPG"));
        write_tiny_jpeg(&usb_root.join("2025/08/10/selected/B.JPG"));

        let roots = vec![LibraryRoot {
            name: "2025".to_string(),
            path: usb_root.clone(),
        }];

        let online_states = scan_library(&roots, &cache_path);
        assert_eq!(online_states.len(), 1);
        assert_eq!(online_states[0].status, DriveStatus::Online);
        assert_eq!(online_states[0].shoots.len(), 1);
        assert!(cache_path.exists());

        // Simulate unmounting / disconnecting the USB drive
        drop(usb_dir);
        assert!(!usb_root.exists());

        let offline_states = scan_library(&roots, &cache_path);
        assert_eq!(offline_states.len(), 1);
        let drive = &offline_states[0];
        assert_eq!(drive.name, "2025");
        assert_eq!(drive.root_path, usb_root);
        assert_eq!(drive.status, DriveStatus::Offline);
        assert_eq!(drive.shoots.len(), 1);
        assert_eq!(drive.shoots[0].rel_path, "2025/08/10");
        assert_eq!(drive.shoots[0].abs_path, usb_root.join("2025/08/10"));
        assert_eq!(drive.shoots[0].counts.total, 2);
        assert_eq!(drive.shoots[0].counts.unhandled, 1);
        assert_eq!(drive.shoots[0].counts.kept, 1);
    }

    #[test]
    fn default_library_cache_path_ends_with_library_cache_json() {
        let path = default_library_cache_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("library_cache.json")
        );
    }
}
