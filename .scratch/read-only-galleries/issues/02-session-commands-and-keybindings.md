# 02 — Commands, keybindings, and headless `UiSession`

Status: ready-for-agent

## Goal

Add `:gallery` (`:gal`), `<leader>g` / `<leader>G`, and pure headless gallery browsing state, guards, per-gallery position memory, and lazy EXIF handling inside `UiSession` per [spec.md](../spec.md).

## Acceptance Criteria

- [ ] `GalleryTarget` and `Action::SwitchGallery(GalleryTarget)` added to `src/ui/command.rs` with parsing, canonical formatting, and tab completion (`next`, `prev`, `shoot`).
- [ ] `<leader>g` (`Next`) and `<leader>G` (`Prev`) bound in `src/ui/keymap.rs`.
- [ ] `UiSession` remains filesystem-free and tracks `galleries`, `active_gallery`, and `gallery_active_indices`.
- [ ] Switching preserves per-gallery active indices, the **Shoot**'s active index, and the **Shoot**'s active **Filter**; `Escape` stays inside the gallery.
- [ ] All mutations (marks, edits, crop, auto-levels, `:execute`, filters) are blocked in a gallery; `.iv.json` is never dirtied.
- [ ] `adopt_shoot_galleries` supports explicit target jump and auto-opening the first `delivered/` gallery on a `delivered/`-only **Shoot**.
- [ ] `refresh_shoot_galleries` preserves the active gallery when still present (clamping index) and falls back to Shoot if removed.
- [ ] Lazy EXIF requests/updates work in galleries using namespaced keys without dirtying `manifest_dirty`.
- [ ] Unit tests in `command.rs`, `keymap.rs`, and `src/ui/session/tests.rs` pass.
