# 01 — Move companion sidecars with photos on execute

Status: done

## Goal

Implement companion sidecar discovery, planning (`FileRole::Sidecar`), collision detection, atomic rollback, and tests per [spec.md](../spec.md).

## Acceptance Criteria

- [x] Built-in case-insensitive extensions `[xmp, gcd, pp3, arp, dop]`, regular files only (no symlinks, dirs, dotfiles, or non-UTF-8 names).
- [x] Matches `<photo_filename>.<ext>`, `<photo_stem>.<ext>` (including dotted stems), and darktable `<photo_stem>_<digits>.<photo_ext>.xmp` (unless a separate photo with that stem exists in the Slot or shoot).
- [x] `ensure_slot_dir_no_symlink` runs before scanning any Slot for sidecars.
- [x] Sidecar destination collisions (regular file, dangling symlink, split-pair intra-op duplicate) emit `MoveConflict` and skip the entire photo move.
- [x] `execute.rs` rollback and partial-move tracking handle `FileRole::Sidecar` without modifying `photo.jpeg_path` or `photo.raw_path`.
- [x] `ExecuteSummary::moved` counts photos moved, not sidecars.
- [x] Unit tests in `src/shoot/plan.rs` and `src/shoot/execute.rs`, plus integration test in `tests/end_to_end_shoot.rs`.
- [x] `docs/BACKLOG.md` item retired and `just fmt && just verify` passes.
