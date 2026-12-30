# 01 — Core discovery and model (`src/shoot/`)

Status: done

## Goal

Add `delivered` to `WORKFLOW_SUBDIRS`, discover **Read-Only Galleries** under `delivered/` and `exported/`, support `delivered/`-only **Shoots** in `is_shoot_dir`, and resolve direct CLI/`:open` gallery paths per [spec.md](../spec.md).

## Acceptance Criteria

- [x] `src/shoot/gallery.rs` defines `GalleryKind`, `ReadOnlyGallery`, `dir_tree_has_viewable_image`, `discover_shoot_galleries`, and `resolve_gallery_target`.
- [x] Viewable extensions are JPEG, WebP, and RAW (`is_supported_ext || is_webp_ext`); `.zip`, `.txt`, dotfiles, etc. are ignored.
- [x] Files are listed individually (no RAW+JPEG pairing) and sorted case-insensitively by filename.
- [x] Galleries are ordered `delivered/...` first, then `exported/...`, sorted case-insensitively by `rel_path`.
- [x] `WORKFLOW_SUBDIRS` in `src/shoot/library.rs` includes `"delivered"`.
- [x] `is_shoot_dir` returns `true` for a `delivered/`-only directory containing viewable images (symlink-cycle safe), and `false` for empty `delivered/` or `exported/`-only directories.
- [x] Unit tests cover discovery, sorting, ignore rules, symlink cycles, `scan_library`, and `resolve_gallery_target`.
