# Read-Only Galleries (`delivered/` and `exported/`)

## Problem

When shooting as a second photographer or collaborating, you receive finished edits from another photographer (e.g. `Edited by Juliana/`, `Julianas Edits/`, `Edited by Anna/`—often nested into `HIGHRES/` / `lowres/` or album subfolders and containing `.zip` archives). You also want to browse a **Shoot**'s own `exported/` outputs directly inside `iv` without treating either set as cullable originals.

## Decisions & Scope

- **On-disk convention:** Add `delivered` to `WORKFLOW_SUBDIRS` alongside `selected`, `rejected`, `trash`, and `exported`.
  - `delivered/` holds one or more named subfolders (e.g. `delivered/edited-by-juliana/`, `delivered/julianas-edits/HIGHRES/`) preserving photographer/batch names; images directly in `delivered/` also work.
  - `exported/` holds `iv` preset outputs and legacy migrated exports.
  - Neither is discovered as an independent cullable **Shoot** by `scan_library`.
- **Discovery (1:1 per image-bearing folder):** Every directory under `delivered/` or `exported/` that directly contains ≥1 viewable image becomes one selectable **Read-Only Gallery** (no mixed "All" roll-up). Ordered `delivered/...` first, then `exported/...`, sorted case-insensitively by relative path.
- **Viewable formats:** **JPEG**, **WebP**, and **RAW** (`is_supported_ext(ext) || is_webp_ext(ext)`). Non-image files (`.zip`, `.txt`, `.mov`, `.xmp`, etc.) are silently ignored.
- **Pairing & sort order:** Individual files (no RAW+JPEG pairing), sorted case-insensitively by filename (tie-break exact filename), with lazy EXIF hydration for the active photo's status bar.
- **`delivered/`-only Shoots:** `is_shoot_dir` returns `true` when `delivered/` exists and its subtree contains ≥1 viewable image (`exported/`-only directories remain excluded). Opening a **Shoot** with zero own photos and ≥1 `delivered/` gallery automatically opens its first `delivered/` gallery.
- **Direct CLI / `:open` resolution:** Opening a directory or file inside a parent **Shoot**'s `delivered/` or `exported/` tree resolves to that parent **Shoot** and jumps straight into the matching **Read-Only Gallery** (exact match or first child prefix match, selecting the target file if given).
- **In-Shoot UI & keybindings:**
  - Conditional compact top pill bar inside an open **Shoot** (shown only when not ingesting, not offline, and ≥1 gallery exists): clickable `[Shoot (N)]`, `delivered/...`, `exported/...` pills plus a `READ-ONLY` badge when viewing a gallery.
  - `:gallery [shoot|next|prev|<name>]` (alias `:gal`, tab-completing `next`, `prev`, `shoot`) and default leader bindings `<leader>g` (next) / `<leader>G` (prev).
  - Preserves per-gallery active photo index and the **Shoot**'s active **Filter** while the **Shoot** remains open. `Escape` stays inside the gallery.
  - `:reload` and `:execute` completion refresh the **Shoot**'s gallery list so newly generated exports appear immediately.
- **Read-only & offline invariants:**
  - Full read-only browsing when online: single view, grid (`v`), zoom/pan (`z`), histogram (`H`), lazy EXIF.
  - All marks, edits, crop mode, auto-levels, and `:execute` are blocked; `.iv.json` is never written while viewing a gallery.
  - Online-only: excluded from the **Offline Cache** and `library_cache.json`.
- **Out of scope / follow-up:** Editing the separate `photo-migratation` repo (follow-up: set `external_edits_subdir` to `"delivered"` in `/home/mjl/src/photo-migratation/config/migration_rules.json` before running the 5 TB migration).
