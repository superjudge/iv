//! Read-only gallery discovery under a **Shoot**'s `delivered/` and `exported/` subtrees.

use std::collections::{BTreeMap, HashSet};
use std::fs::DirEntry;
use std::path::{Component, Path, PathBuf};

use crate::decode::{is_jpeg_ext, is_raw_ext, is_supported_ext, is_webp_ext};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};
use crate::shoot::{PhotoItem, is_dir_entry_dir, is_dir_entry_file, is_shoot_dir};

const GALLERY_ROOTS: [(GalleryKind, &str); 2] = [
    (GalleryKind::Delivered, "delivered"),
    (GalleryKind::Exported, "exported"),
];

/// Source root kind for a **Read-Only Gallery** inside a **Shoot**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GalleryKind {
    Delivered,
    Exported,
}

impl GalleryKind {
    fn sort_rank(self) -> u8 {
        match self {
            GalleryKind::Delivered => 0,
            GalleryKind::Exported => 1,
        }
    }
}

/// Discovered read-only image gallery backed by a single directory under `delivered/` or `exported/`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadOnlyGallery {
    pub kind: GalleryKind,
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub photos: Vec<PhotoItem>,
}

fn is_gallery_viewable_ext(ext: &str) -> bool {
    is_supported_ext(ext) || is_webp_ext(ext)
}

fn is_viewable_gallery_entry(entry: &DirEntry) -> bool {
    let name = entry.file_name();
    let Some(name_str) = name.to_str() else {
        return false;
    };
    if name_str.starts_with('.') || !is_dir_entry_file(entry) {
        return false;
    }
    Path::new(name_str)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_gallery_viewable_ext)
}

fn format_gallery_rel_path(shoot_root: &Path, dir: &Path) -> Option<String> {
    let rel = dir.strip_prefix(shoot_root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn dir_tree_has_viewable_image_inner(dir: &Path, visited: &mut HashSet<PathBuf>) -> bool {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return false;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut subdirs = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if is_viewable_gallery_entry(&entry) {
            return true;
        }
        if is_dir_entry_dir(&entry) {
            subdirs.push(entry.path());
        }
    }
    for sub in subdirs {
        if dir_tree_has_viewable_image_inner(&sub, visited) {
            return true;
        }
    }
    false
}

/// Returns `true` if `dir` or any non-hidden descendant directory contains a viewable image
/// (**JPEG**, **WebP**, or **RAW**), guarding against symlink cycles.
pub(crate) fn dir_tree_has_viewable_image(dir: &Path) -> bool {
    let mut visited = HashSet::new();
    dir_tree_has_viewable_image_inner(dir, &mut visited)
}

fn build_gallery_photo(path: PathBuf, name_str: &str) -> Option<PhotoItem> {
    let ext = Path::new(name_str).extension()?.to_str()?;
    let (jpeg_path, raw_path) = if is_jpeg_ext(ext) || is_webp_ext(ext) {
        (Some(path), None)
    } else if is_raw_ext(ext) {
        (None, Some(path))
    } else {
        return None;
    };
    let stem = Path::new(name_str)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(name_str)
        .to_string();
    Some(PhotoItem {
        key: name_str.to_lowercase(),
        stem,
        variant_id: None,
        jpeg_path,
        raw_path,
        physical_folder: FolderSlot::Root,
        mark: Mark::Unmarked,
        last_executed_folder: None,
        mark_dirty: false,
        capture_time: None,
        exif: ExifSummary::default(),
        edit: EditParams::default(),
        exports: BTreeMap::new(),
    })
}

fn scan_gallery_tree(
    shoot_root: &Path,
    kind: GalleryKind,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<ReadOnlyGallery>,
) {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };

    let mut image_entries: Vec<(String, PathBuf)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if is_viewable_gallery_entry(&entry) {
            image_entries.push((name_str.to_string(), entry.path()));
        } else if is_dir_entry_dir(&entry) {
            subdirs.push(entry.path());
        }
    }

    if !image_entries.is_empty()
        && let Some(rel_path) = format_gallery_rel_path(shoot_root, dir)
    {
        image_entries.sort_by(|(a, _), (b, _)| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });
        let photos: Vec<PhotoItem> = image_entries
            .into_iter()
            .filter_map(|(name_str, path)| build_gallery_photo(path, &name_str))
            .collect();
        if !photos.is_empty() {
            out.push(ReadOnlyGallery {
                kind,
                rel_path,
                abs_path: dir.to_path_buf(),
                photos,
            });
        }
    }

    subdirs.sort();
    for sub in subdirs {
        scan_gallery_tree(shoot_root, kind, &sub, visited, out);
    }
}

/// Discovers all non-empty **Read-Only Galleries** under `<shoot_root>/delivered` and
/// `<shoot_root>/exported`.
///
/// Each directory directly containing at least one viewable image (**JPEG**, **WebP**, or **RAW**)
/// produces one gallery entry with individual unpaired items sorted case-insensitively by filename.
/// Galleries are ordered `delivered/` first, then `exported/`, sorted case-insensitively by path.
pub fn discover_shoot_galleries(shoot_root: &Path) -> Vec<ReadOnlyGallery> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    for (kind, subdir) in GALLERY_ROOTS {
        let root_dir = shoot_root.join(subdir);
        if root_dir.is_dir() {
            scan_gallery_tree(shoot_root, kind, &root_dir, &mut visited, &mut out);
        }
    }
    out.sort_by(|a, b| {
        a.kind
            .sort_rank()
            .cmp(&b.kind.sort_rank())
            .then_with(|| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    out
}

/// If `path` points to a directory or file inside a parent **Shoot**'s `delivered/` or `exported/`
/// subtree, returns `Some((shoot_root, rel_path, target_file))`.
pub fn resolve_gallery_target(path: &Path) -> Option<(PathBuf, String, Option<PathBuf>)> {
    let (dir, target_file) = if path.is_file() {
        (path.parent()?, Some(path.to_path_buf()))
    } else {
        (path, None)
    };

    for ancestor in dir.ancestors() {
        let Some(name) = ancestor.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name != "delivered" && name != "exported" {
            continue;
        }
        let Some(shoot_root) = ancestor.parent() else {
            continue;
        };
        if !shoot_root.as_os_str().is_empty()
            && is_shoot_dir(shoot_root)
            && let Some(rel_path) = format_gallery_rel_path(shoot_root, dir)
        {
            return Some((shoot_root.to_path_buf(), rel_path, target_file));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::test_fixtures::write_solid_jpeg;

    fn touch_jpeg(path: &Path) {
        write_solid_jpeg(path, 8, 8, [100, 120, 140]);
    }

    #[test]
    fn discovers_delivered_before_exported_unpaired_and_sorted_case_insensitively() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // Direct image in delivered/ + nested subfolders with mixed non-images.
        touch_jpeg(&root.join("delivered/cover.JPG"));
        touch_jpeg(&root.join("delivered/edited-by-juliana/HIGHRES/b.JPG"));
        touch_jpeg(&root.join("delivered/edited-by-juliana/HIGHRES/A.jpg"));
        std::fs::write(
            root.join("delivered/edited-by-juliana/HIGHRES/A.RAF"),
            b"RAW",
        )
        .unwrap();
        std::fs::write(
            root.join("delivered/edited-by-juliana/HIGHRES/A.webp"),
            b"RIFF",
        )
        .unwrap();
        std::fs::write(
            root.join("delivered/edited-by-juliana/HIGHRES/all.zip"),
            b"ZIP",
        )
        .unwrap();
        std::fs::write(
            root.join("delivered/edited-by-juliana/HIGHRES/.hidden.jpg"),
            b"HIDE",
        )
        .unwrap();
        touch_jpeg(&root.join("delivered/edited-by-juliana/lowres/01.jpg"));
        // Empty folder should be ignored.
        std::fs::create_dir_all(root.join("delivered/empty")).unwrap();
        // Exported folder with JPEG + WebP.
        touch_jpeg(&root.join("exported/social/01.jpg"));
        std::fs::create_dir_all(root.join("exported/web")).unwrap();
        std::fs::write(root.join("exported/web/01.webp"), b"RIFF").unwrap();

        let galleries = discover_shoot_galleries(root);
        let labels: Vec<(GalleryKind, &str)> = galleries
            .iter()
            .map(|g| (g.kind, g.rel_path.as_str()))
            .collect();
        assert_eq!(
            labels,
            vec![
                (GalleryKind::Delivered, "delivered"),
                (
                    GalleryKind::Delivered,
                    "delivered/edited-by-juliana/HIGHRES"
                ),
                (GalleryKind::Delivered, "delivered/edited-by-juliana/lowres"),
                (GalleryKind::Exported, "exported/social"),
                (GalleryKind::Exported, "exported/web"),
            ]
        );

        let highres = &galleries[1];
        let keys: Vec<&str> = highres.photos.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["a.jpg", "a.raf", "a.webp", "b.jpg"]);
        assert!(highres.photos[0].jpeg_path.is_some());
        assert!(highres.photos[0].raw_path.is_none());
        assert!(highres.photos[1].jpeg_path.is_none());
        assert!(highres.photos[1].raw_path.is_some());
        assert!(highres.photos[2].jpeg_path.is_some());
        assert!(highres.photos[2].raw_path.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn discovery_and_is_shoot_dir_guard_against_symlink_cycles() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let del = root.join("delivered/batch");
        std::fs::create_dir_all(&del).unwrap();
        std::os::unix::fs::symlink(root.join("delivered"), del.join("loop")).unwrap();

        assert!(!is_shoot_dir(root));
        assert!(discover_shoot_galleries(root).is_empty());

        touch_jpeg(&del.join("01.jpg"));
        assert!(is_shoot_dir(root));
        let galleries = discover_shoot_galleries(root);
        assert_eq!(galleries.len(), 1);
        assert_eq!(galleries[0].rel_path, "delivered/batch");
    }

    #[test]
    fn is_shoot_dir_recognizes_delivered_only_and_excludes_exported_only() {
        let dir = TempDir::new().unwrap();
        let del_only = dir.path().join("del-only");
        std::fs::create_dir_all(del_only.join("delivered/anna")).unwrap();
        assert!(!is_shoot_dir(&del_only));

        touch_jpeg(&del_only.join("delivered/anna/001.jpg"));
        assert!(is_shoot_dir(&del_only));

        let exp_only = dir.path().join("exp-only");
        touch_jpeg(&exp_only.join("exported/social/001.jpg"));
        assert!(!is_shoot_dir(&exp_only));
    }

    #[test]
    fn resolve_gallery_target_maps_dirs_and_files_inside_valid_shoots() {
        let dir = TempDir::new().unwrap();
        let shoot = dir.path().join("2025-08-02-wedding");
        touch_jpeg(&shoot.join("RAW_001.JPG"));
        let highres = shoot.join("delivered/juliana/HIGHRES");
        let file = highres.join("002.JPG");
        touch_jpeg(&file);
        let exp_file = shoot.join("exported/social/001.jpg");
        touch_jpeg(&exp_file);

        assert_eq!(
            resolve_gallery_target(&highres),
            Some((shoot.clone(), "delivered/juliana/HIGHRES".to_string(), None))
        );
        assert_eq!(
            resolve_gallery_target(&shoot.join("delivered/juliana")),
            Some((shoot.clone(), "delivered/juliana".to_string(), None))
        );
        assert_eq!(
            resolve_gallery_target(&file),
            Some((
                shoot.clone(),
                "delivered/juliana/HIGHRES".to_string(),
                Some(file)
            ))
        );
        assert_eq!(
            resolve_gallery_target(&exp_file),
            Some((shoot.clone(), "exported/social".to_string(), Some(exp_file)))
        );

        // Standalone exported/ directory without a valid parent Shoot returns None.
        let standalone = dir.path().join("not-a-shoot/exported/social");
        touch_jpeg(&standalone.join("x.jpg"));
        assert_eq!(resolve_gallery_target(&standalone), None);
        assert_eq!(resolve_gallery_target(&shoot), None);
    }
}
