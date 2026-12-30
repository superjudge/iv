# Companion Sidecar Travel on `:execute` Moves

## Problem

When `execute_shoot` moves a photo across **Slots** (`root`, `selected/`, `rejected/`, `trash/`), external RAW editors' companion sidecar files (such as Greycard, darktable, RawTherapee, ART, and DxO PhotoLab) are left stranded in the old **Slot**.

## Decisions & Scope

- **Scope:** `execute_shoot` **Slot** moves only (**Ingest** is out of scope).
- **Built-in extensions (case-insensitive, no `config.toml` key):** `xmp`, `gcd`, `pp3`, `arp`, `dop`.
- **Regular files only:** Skip symlinks, directories, dotfiles starting with `.`, and non-UTF-8 filenames.
- **Matching rules (in each moving JPEG/RAW file's source Slot):**
  1. Full filename: `<photo_filename>.<sidecar_ext>` (case-insensitive), e.g. `DSCF0001.RAF.xmp`, `DSCF0001.RAF.gcd`, `DSCF0001.JPG.pp3`.
  2. Stem-only: `<photo_stem>.<sidecar_ext>` (case-insensitive), e.g. `DSCF0001.xmp`, `DSCF0001.dop` (supports stems containing dots such as `2026.01.01_shot.xmp`).
  3. Darktable duplicate variants: `<photo_stem>_<digits>.<photo_ext>.xmp` (case-insensitive, `.xmp` only, `<digits>` = 1+ ASCII digits) only when no separate photo with canonical lowercase stem `<photo_stem>_<digits>` exists in that source **Slot** or anywhere in `shoot.photos`.
- **Safety & atomicity:** Sidecars are planned as `FileRole::Sidecar` entries inside `PlannedMove::files`.
  - Symlink checks on source and target **Slots** execute before scanning a **Slot** for sidecars.
  - Destination collisions (including dangling symlinks and split-pair intra-op duplicate destinations) produce `MoveConflict` and skip the entire photo move without overwriting.
  - Runtime collisions or I/O errors roll back JPEG + RAW + sidecars without clobbering `jpeg_path` or `raw_path`.
- **Reporting:** `ExecuteSummary::moved` continues counting photos moved (1 per `PlannedMove`), not inflated by sidecar count.
