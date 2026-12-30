# 03 — Commands, keybindings, and headless `UiSession`

Status: done

## Goal

Add `:variant` (`:var`), `<leader>vd` / `<leader>vo` / `<leader>vx`, guards, sibling-skipping auto-advance on mark, and namespaced EXIF syncing in `UiSession` per [spec.md](../spec.md).

## Acceptance Criteria

- [x] `VariantAction` (`Duplicate`, `NewFromOriginal`, `Delete`) and `Action::Variant` in `src/ui/command.rs` with aliases and tab completion.
- [x] `<leader>vd`, `<leader>vo`, `<leader>vx` bound in `src/ui/keymap.rs`.
- [x] `handle_variant_action` enforces Ingest, read-only, execute-in-flight, RAW-only, and Primary-delete guards.
- [x] `mark_active_photo` auto-advances past sibling variants to the next distinct photo.
- [x] `take_active_exif_request` / `apply_active_exif` key on `source_key()` and propagate EXIF to sibling variants.
- [x] Unit tests in `command.rs`, `keymap.rs`, and `src/ui/session/tests.rs` pass.
