# Multiple Edit Variants per Photo

## Problem

A single original photo in a **Shoot** often benefits from multiple independent edits (for example a `16:9` landscape crop and a `4:5` portrait crop) without duplicating the physical source files on disk.

## Domain Model

- **Mark:** Staged culling state (`Unmarked`, `Keep`, `Reject`, `Trash`) on a photo determining its target **Slot** on `:execute`.
- **Primary:** The base photo entry in a **Shoot** (`variant_id: None`, exported as `<stem>.<ext>`). Can be edited, `:reset`, or marked; cannot be deleted as a **Variant**.
- **Variant:** An additional independent non-destructive edit copy of a photo (`variant_id: Some(1..)`), sharing the photo's source files, **Mark**, and physical **Slot**, with its own `EditParams` and tracked `exports`, removable via `:variant delete` (`<leader>vx`).

## Decisions & Invariants

- **In-memory representation:** Keep `Shoot::photos: Vec<PhotoItem>` flat with `variant_id: Option<u32>` on `PhotoItem` and `next_variant_ids: BTreeMap<String, u32>` on `Shoot`.
  - **Primary:** `variant_id: None`, `key = canonical_stem`.
  - **Variant `id`:** `variant_id: Some(id)`, `key = format!("{source_key}#{id:02}")`.
  - `PhotoItem::source_key()` returns the base stem key (`rsplit_once('#')` for variants, safe for filenames containing `#`).
  - `compare_photos` sorts by `(capture_time, source_key, variant_id, stem)` so siblings always appear immediately after their **Primary**.
- **Export filename convention:**
  - **Primary** always exports as `<stem>.<ext>` (e.g. `DSCF0001.jpg`, or `DSCF0001_1.jpg`).
  - **Variant** exports as `<stem>_{id:02}.<ext>` (e.g. `DSCF0001_01.jpg`, `DSCF0001_02.jpg`, or `DSCF0001_1_01.jpg` for a collision-renamed file).
  - Numeric IDs are monotonic and never renumbered on delete (no export churn).
  - Export planning claims all kept JPEG **Primary** filenames first; a **Variant** whose target filename collides emits `PlanRefusal::ExportFilenameCollision` rather than overwriting.
- **Manifest (`.iv.json`):**
  - `load_manifest` accepts `version: 1 | 2`.
  - `PhotoRecord` adds optional `variants: Vec<VariantRecord>` and `next_variant_id: u32` (both omitted when empty/zero).
  - `Shoot::to_manifest` writes `version: 1` when no photo has variants or `next_variant_id > 1`, and `version: 2` otherwise.
- **Commands & Keybindings:**
  - `:variant duplicate` (aliases `dup`, `clone`, `copy`, bare `:variant`) / `<leader>vd` — clones active item's edits into a new **Variant** and focuses it.
  - `:variant original` (aliases `orig`, `new`, `blank`) / `<leader>vo` — creates a new unedited **Variant** from the original image and focuses it.
  - `:variant delete` (aliases `del`, `rm`, `remove`) / `<leader>vx` — deletes active **Variant** and queues its tracked exports for stale cleanup on `:execute` (refused on **Primary**).
  - Tab-completion: `:variant ` → `delete`, `duplicate`, `original`.
- **Culling, UI & Offline Cache:**
  - **Shoot**-only (not **Ingest**), disabled on RAW-only photos and read-only views (offline / **Read-Only Gallery**).
  - Marking any sibling updates the shared **Mark** across **Primary** and all sibling **Variants**; in Single View with `auto_advance_on_mark`, advances past sibling **Variants** to the next distinct photo.
  - Sidebar `ShootCounts` counts physical photos (`!is_variant()`); status bar displays navigable position plus variant badge (`[1/3]`, `[2/3 · _01]`).
  - Grid view renders live edited/cropped thumbnails when `!edit.is_identity()` and shows a compact variant badge on multi-variant items.
  - **Offline Cache** stores variant `EditParams` while reusing the single cached ~1024 px WebP preview per `source_key`.
