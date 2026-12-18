# 0002 — UI Decomposition, Helper Deduplication, and Post-v0.3.0 Hygiene

Status: implemented <!-- draft | approved | implemented | superseded by NNNN -->
Date: 2026-12-18
Author: Johan Liseborn

## Problem

Following `CR-0001` (`v0.4.3`), `iv` has accumulated structural sprawl, duplicated low-level helpers, unread post-v0.3.0 metadata, and minor documentation drift that make `src/ui/` harder to evolve safely:

1. **Monolithic UI state & file layout (`src/ui/mod.rs`):** `src/ui/mod.rs` is `4,281` lines (`2,339` production lines + `1,942` test lines) and `IvApp` (`src/ui/mod.rs:297-343`) holds `45` flat fields mixing egui event translation, action dispatch, sidebar/histogram/execute state, background polling, and UI integration tests. Five functions across `src/ui/` and `src/gpu/` rely on `#[allow(clippy::too_many_arguments)]` (`show_status_bar` has 17 args, `show_photo_viewport` 10 args, `apply_viewport_pan_delta` 8 args, `show_library_sidebar` 8 args, `IvApp::build_core` 8 args). Hardcoded `Color32` literals are repeated ~60+ times across `src/ui/*.rs`.
2. **Duplicated helpers & test fixtures:**
   - **Atomic file writes:** 4 separate implementations (`src/config.rs:349`, `src/shoot/manifest.rs:90`, `src/shoot/library.rs:112`, `src/export.rs:691`), only one of which (`export.rs`) uses a process-wide atomic sequence counter (`TEMP_SEQ`) to prevent concurrent temp-file collisions.
   - **Image sizing & Bilinear downscale:** 3 copies of max-edge dimension scaling and RGBA byte-length checks (`src/export.rs:238,317`, `src/gpu/mod.rs:190,415`, `src/decode/cache.rs:751` — where `cache.rs` uses an unchecked `src.width as usize * src.height as usize * 4` multiply), plus 2 identical Bilinear `fast_image_resize` blocks (`src/gpu/mod.rs:434`, `src/decode/cache.rs:773`).
   - **Model / UI / path helpers:** 2 copies of `rotated_aspect` (`src/ui/mod.rs:63`, `src/ui/overlays.rs:678`), 2 `AspectPreset` cyclers (`src/ui/keymap.rs:796`, `src/ui/mod.rs:928`), 4+ inline `jpeg_path.or(raw_path)` lookups, and 8+ duplicate JPEG/EXIF/preset test fixture implementations (~20 inline `Encoder::new` blocks in `src/ui/mod.rs`).
3. **Post-v0.3.0 dead code, legacy naming & `CR-0001` leftover:** Unread `CommandCategory`, `CommandCategory::label`, `CommandSpec.category`, and `CommandSpec.takes_count` (`src/ui/command.rs:223-257`); test-only `pub fn inscribed_crop_for_angle` (`src/model.rs:447`); dead `let _ = Align::Center;` (`src/ui/grid.rs:327`); legacy `edit_mode`/`is_edit` names after `Mode::Edit` became `Mode::Crop`; and `Shoot::pending_change_count` (`src/shoot/mod.rs:687-730`) lacking `is_safe_path_component` checks (`CR-0001` deferred `Minor`).
4. **`README.md` drift:** Philosophy #2 (`README.md:14`) omits black/white levels and the interactive histogram; Philosophy #4 & Configuration (`README.md:16,154`) omit the `keep_exif = true` and `strip_gps = true` defaults; and the `Crop & Straighten Mode` table (`README.md:137-146`) omits 8 active Crop-mode bindings (`+`/`-`, `b`/`B`, `w`/`W`, `A`, `H`, `:`, `?`) plus `Hold \`.

## Constraints

- Rust Edition 2024; `just verify` (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo build`, `cargo test`) must pass cleanly after every slice and after the final edit.
- **Zero visual regressions:** `src/ui/theme.rs` must preserve the exact RGB/RGBA values currently rendered, including keeping the grid mark dot colors (`(34, 197, 94)` / `(249, 115, 22)` / `(220, 38, 38)` from `grid.rs`) distinct from the status-bar mark badge colors (`(22, 163, 74)` / `(234, 88, 12)` / `(185, 28, 28)` / `(55, 65, 81)` from `overlays.rs`).
- **Zero runtime behavior regressions for valid inputs:** All keybindings, CLI flags, config TOML parsing (including `[ux.edit_keymap]` serde alias and `:edit`/`:enter-edit`/`:enter_edit` command aliases), `.iv.json` manifest format, EXIF/GPS export behavior, and GPU/CPU shader parity must remain unchanged.
- **Only intentional behavior hardenings:** (1) `Shoot::pending_change_count` skips unsafe path components rather than probing outside `<shoot>/exported/` and inflating pending execute counts; (2) `decode::cache::downscale_thumbnail` uses checked RGBA byte-length arithmetic instead of unchecked `usize` multiplication.
- **Compatibility:** `iv::ui::translate_egui_events` remains publicly re-exported at `iv::ui`; `PhotoRenderResources::prepare_photo_with_max_dim` (`CR-0001` contract) keeps its existing signature in `src/gpu/mod.rs`; all `CR-0001` invariants (`INV-1..10`) and prior decisions (`ADR-0001..0004`) remain intact.

## Contracts

### §1 Atomic File Writing (`src/fs_atomic.rs`, `pub(crate) mod fs_atomic` in `src/lib.rs`)

```rust
pub(crate) fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    create_parents: bool,
) -> std::io::Result<()>;
```

- _Requires (Pre):_ `path.file_name()` and `path.parent()` are present; if `path.file_name()` is `None` or empty, or `path.parent()` is `None` (e.g. `"/"`), returns `Err(std::io::Error::new(ErrorKind::InvalidInput, ...))`. When `path.parent()` is `Some(p)` and `p.as_os_str().is_empty()`, uses `Path::new(".")` as the target parent directory and performs no `create_dir_all`.
- _Ensures (Post):_ When `create_parents == true` and parent dir is non-empty, calls `std::fs::create_dir_all(parent)`. Allocates a sibling temporary file `.{file_name}.{pid}.{seq}.{attempt}.tmp` using a process-wide `AtomicU64` sequence counter across up to `32` attempts via `OpenOptions::new().write(true).create_new(true)`. Writes all `bytes`, calls `sync_all()`, and atomically renames temp → `path`, removing the temp file on any write/sync/rename failure. Consolidates the private atomic-write helpers in `src/config.rs`, `src/shoot/manifest.rs`, `src/shoot/library.rs`, and `src/export.rs`.
- _Unchanged (Frame):_ When `create_parents == false` (used by `save_manifest_atomic`), missing parent directories are never created (`NotFound` is returned). Caller function signatures and error types (`write_file_atomic`, `save_manifest_atomic`, `save_library_cache_atomic`, `export_photo_atomic`) and `src/shoot/execute.rs::copy_atomic_then_remove` (streaming move with no-overwrite check) remain unchanged.

### §2 Shared Model, Shoot & Image-Sizing Helpers (`src/model.rs`, `src/shoot/mod.rs`, `src/decode/mod.rs`)

- **`src/model.rs`:**

```rust
impl AspectPreset {
    pub const fn next(self) -> Self;
}

pub const fn rotated_dims(w: u32, h: u32, rotate_90: u8) -> (u32, u32);
pub fn rotated_aspect(upright_dims: (u32, u32), rotate_90: u8) -> f32;
```

- _Requires (Pre):_ Valid `AspectPreset`, `(w, h)` dimensions, and `rotate_90: u8`.
- _Ensures (Post):_ `AspectPreset::next` preserves the exact existing cycle (`Free → Original → Ratio4x5 → Ratio1x1 → Ratio4x3 → Ratio3x2 → Ratio16x9 → Free`). `rotated_dims` swaps `(w, h)` iff `rotate_90 % 2 == 1`. `rotated_aspect` computes `rw.max(1) as f32 / rh.max(1) as f32` from `rotated_dims`. Replaces duplicate copies in `src/ui/keymap.rs`, `src/ui/mod.rs`, and `src/ui/overlays.rs`. Dead `pub fn inscribed_crop_for_angle` (unused in production) is removed.
- _Unchanged (Frame):_ `AspectPreset::target_ratio`, `EditParams`, and `NormalizedTransform` behavior are unchanged.

- **`src/shoot/mod.rs`:**

```rust
impl PhotoItem {
    pub fn display_path(&self) -> Option<&Path>;
}

pub fn pending_change_count(&self, presets: &[ExportPreset]) -> usize;
```

- _Requires (Pre):_ Valid `PhotoItem` / `Shoot` and `presets: &[ExportPreset]`.
- _Ensures (Post):_ `PhotoItem::display_path` returns `self.jpeg_path.as_deref().or(self.raw_path.as_deref())`, replacing inline repeats in `src/ui/`. `Shoot::pending_change_count` counts only `stale_exports_to_clean` pairs `(p, f)` where `is_safe_path_component(p) && is_safe_path_component(f)`, filters `enabled_presets` with `p.enabled && is_safe_path_component(&p.name) && seen_names.insert(p.name.as_str())`, skips `Mark::Keep` presets whose `expected_filename` fails `is_safe_path_component`, skips `Mark::Keep` presets when `photo.exports.get(&preset.name)` has a record whose `rec.filename` fails `is_safe_path_component` (matching `run_exports`'s refusal and never calling `out_dir.join(&rec.filename).is_file()`), and on non-`Keep`/RAW-only photos counts only `photo.exports` entries `(preset_name, rec)` where `is_safe_path_component(preset_name) && is_safe_path_component(&rec.filename)`.
- _Unchanged (Frame):_ Returns the identical count for all shoots/presets whose names and filenames are safe path components; never mutates `Shoot` or disk.

- **`src/decode/mod.rs`:**

```rust
pub(crate) fn checked_rgba_len(width: u32, height: u32) -> Option<usize>;
pub(crate) fn fit_dimensions_to_max(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)>;
pub(crate) fn resize_rgba_bilinear(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String>;
```

- _Requires (Pre):_ `width`/`height`/`max_dim`/`src_w`/`src_h`/`dst_w`/`dst_h` non-zero `u32` (for `fit_dimensions_to_max` and `resize_rgba_bilinear`), and `rgba.len() >= checked_rgba_len(src_w, src_h)`.
- _Ensures (Post):_ `checked_rgba_len` returns `None` when `width == 0 || height == 0` or `usize` multiplication `w * h * 4` overflows. `fit_dimensions_to_max` returns `None` if any argument is `0`, preserves `(width, height)` when `width.max(height) <= max_dim`, and proportionally fits long edge to `max_dim` with short edge clamped to `1..=max_dim`. `resize_rgba_bilinear` validates `checked_rgba_len` for source and destination, copies `&rgba[..src_len]` when `(src_w, src_h) == (dst_w, dst_h)`, and otherwise resizes via `fast_image_resize::FilterType::Bilinear` without panicking. `decode::cache::downscale_thumbnail` delegates to these three helpers (falling back to `src.clone()` on invalid dims, short buffers, or resize error). `gpu::fit_dimensions_to_max` and `PhotoRenderResources::prepare_photo_with_max_dim` delegate to `decode::{checked_rgba_len, fit_dimensions_to_max, resize_rgba_bilinear}`. `export::checked_rgba_len` enforces `<= MAX_EXPORT_DIMENSION` then delegates to `decode::checked_rgba_len`, and `export::scaled_dimensions_for_long_edge(w, h, max_long_edge)` returns `(w, h)` when `max_long_edge == 0 || w == 0 || h == 0` and otherwise calls `decode::fit_dimensions_to_max(w, h, max_long_edge).unwrap_or((w, h))`.
- _Unchanged (Frame):_ `gpu::fit_dimensions_to_max` and `PhotoRenderResources::prepare_photo_with_max_dim` preserve their existing `CR-0001` signatures; `export::resize_rgba_lanczos` stays `FilterType::Lanczos3` with `MAX_EXPORT_DIMENSION = 65_535`.

### §3 UI Decomposition, Parameter Structs & Theme (`src/ui/`)

- **`src/ui/input.rs`:** Extract `is_non_text_special_key`, `fallback_key_name`, `pub(crate) fn egui_key_to_ascii_char`, `has_paired_text_ahead`, `pub fn translate_egui_events`, and its 2 unit tests from `src/ui/mod.rs`; re-export `pub use input::translate_egui_events;` at `src/ui/mod.rs`.
- **`src/ui/theme.rs`:** Centralize duplicated `Color32` palette constants and define `pub(crate) fn mark_dot_color(mark: Mark) -> Option<Color32>` (`Keep: (34, 197, 94)`, `Reject: (249, 115, 22)`, `Trash: (220, 38, 38)`) and `pub(crate) fn mark_badge_style(mark: Mark) -> (&'static str, Color32)` (`Keep: ("KEEP", (22, 163, 74))`, `Reject: ("REJECT", (234, 88, 12))`, `Trash: ("TRASH", (185, 28, 28))`, `Unmarked: ("UNMARKED", (55, 65, 81))`). Update `src/ui/{mod,overlays,grid,sidebar,viewport}.rs` to use `theme::*`.
- **`src/ui/actions.rs`:** Extract `impl IvApp` action execution (`pub fn apply_action`) and direct edit/navigation/filter/mark helpers from `src/ui/mod.rs`.
- **`src/ui/tests.rs`:** Extract `#[cfg(test)] mod tests` from `src/ui/mod.rs`.
- **Internal `IvApp` sub-structs (`src/ui/mod.rs`):** Group private `IvApp` fields into `SidebarState`, `HistogramState`, and `ExecuteState`, and bundle `IvApp::build_core` arguments into private `AppLaunchConfig<'a>` (removing `#[allow(clippy::too_many_arguments)]` on `build_core`).
- **UI Parameter Structs (removing remaining `#[allow(clippy::too_many_arguments)]` in `src/ui/`):**
  - `src/ui/overlays.rs`:
    ```rust
    pub struct StatusBarState<'a> {
        pub mode: Mode,
        pub command_buffer: &'a str,
        pub pending_sequence: &'a str,
        pub filter: Filter,
        pub filtered_pos: Option<usize>,
        pub filtered_total: usize,
        pub total_photos: usize,
        pub active_photo: Option<&'a PhotoItem>,
        pub zoomed: bool,
        pub grid_view: bool,
        pub sidebar_open: bool,
        pub histogram_open: bool,
        pub pending_execute_count: usize,
        pub execute_in_flight: bool,
        pub status_message: Option<&'a str>,
        pub peeking_original: bool,
    }
    pub fn show_status_bar(ui: &mut egui::Ui, state: &StatusBarState<'_>) -> StatusBarAction;
    ```
  - `src/ui/viewport.rs`:
    ```rust
    pub struct PhotoViewportInput<'a> {
        pub photo_key: &'a str,
        pub generation: u64,
        pub image: Option<Arc<DecodedImage>>,
        pub crop_mode: bool,
        pub straighten_dragging: bool,
        pub is_decoding: bool,
        pub decode_error: Option<&'a str>,
    }
    pub fn show_photo_viewport(
        ui: &mut egui::Ui,
        state: &mut ViewportState,
        input: PhotoViewportInput<'_>,
        edit: &mut EditParams,
    ) -> bool;
    ```
    Simplify `fn apply_viewport_pan_delta(state: &mut ViewportState, vp_scale: [f32; 2], rect: Rect, delta: Vec2)` by passing precomputed preview `vp_scale` from `show_photo_viewport` instead of 8 arguments recomputing `PhotoUniforms::from_transform`.
  - `src/ui/sidebar.rs`:
    ```rust
    pub struct LibrarySidebarInput<'a> {
        pub drives: &'a [LibraryDriveState],
        pub active_shoot_root: Option<&'a Path>,
        pub selected_shoot_path: Option<&'a Path>,
        pub sidebar_focused: bool,
        pub scroll_to_selected: bool,
        pub config_path: &'a Path,
        pub library_scanning: bool,
    }
    pub fn show_library_sidebar(
        ui: &mut egui::Ui,
        input: &LibrarySidebarInput<'_>,
    ) -> SidebarAction;
    ```

- _Requires (Pre):_ All callers (`IvApp::show_ui`, `IvApp` unit tests, `src/ui/overlays.rs` tests, `src/ui/viewport.rs` tests, `src/ui/sidebar.rs` tests) are updated to construct the parameter structs.
- _Ensures (Post):_ Identical rendered egui widgets, input handling, and public `IvApp` accessors; zero `#[allow(clippy::too_many_arguments)]` in `src/ui/`.
- _Unchanged (Frame):_ Public `IvApp` constructor and query methods (`new`, `new_headless`, `new_headless_with_config`, `shoot`, `active_photo`, `mode`, `filter`, `grid_view`, `histogram_open`, `histogram_mode`, `sidebar_open`, `sidebar_focused`, `sidebar_selected_path`, `drives`, `execute_in_flight`, `last_execute_summary`, `handle_key_event`, `apply_action`, `flush_if_dirty`, `poll_background`, `show_ui`) and `eframe::App` behavior remain unchanged.

### §4 Dead-Code Removal, Naming Hygiene, Shared Test Fixtures & Docs

- **`src/ui/command.rs` & `src/ui/keymap.rs`:** Remove `pub enum CommandCategory`, `CommandCategory::label`, `CommandSpec.category`, `CommandSpec.takes_count`, and `CommandCategory` re-export in `src/ui/keymap.rs`. Rename `is_edit: bool` → `is_crop: bool` in `KeyRouter::handle_table_key`, `edit_mode` → `crop_mode` in `src/ui/viewport.rs`, and stale `"Edit mode"` doc comments / unit test names (`edit_mode` → `crop_mode`). Keep `[ux.edit_keymap]` serde alias (`src/config.rs:198`) and `"edit"`/`"enter-edit"`/`"enter_edit"` command aliases (`src/ui/command.rs:392-396`).
- **`src/ui/grid.rs`:** Remove `let _ = Align::Center;` (`grid.rs:327`) and its unused `Align` import.
- **`src/test_fixtures.rs` (`#[cfg(test)] pub(crate) mod test_fixtures;` in `src/lib.rs`):** Shared crate-internal test helpers (`encode_rgb_jpeg`, `encode_solid_rgb_jpeg`, `write_solid_jpeg`, `encode_luma_jpeg`, `inject_exif_into_jpeg`, `sample_presets`) replacing duplicated JPEG/EXIF/preset helpers across `src/` unit test modules and inline `Encoder::new` boilerplate in `src/ui/tests.rs`.
- **`README.md`:** Document levels (`0..255`, auto-levels) and interactive RGB+Luminance histogram in Philosophy #2; clarify `keep_exif = true` and `strip_gps = true` defaults in Philosophy #4 and `[[presets]]`; document active Crop-mode bindings (`+`/`-`, `b`/`B`, `w`/`W`, `A`, `H`, `:`, `?`, and `Hold \`) matching `default_crop_bindings()` and `show_ui`.
- **`docs/BACKLOG.md`:** Record deep sub-controller decomposition of `IvApp` (`Sidebar`, `Execute`, `Histogram`, `ShootSession` — Approach C) as a future discussion item.

## Invariants

- INV-1: Every atomic slice write in `config`, `manifest`, `library`, and `export` routes exclusively through `fs_atomic::write_bytes_atomic` using a process-wide atomic sequence counter and `create_new(true)` sibling temp files, leaving no temp files on failure and creating no parent directories when `create_parents == false`.
- INV-2: `Shoot::pending_change_count` never invokes filesystem probes (`is_file()`) on paths containing an unsafe component (`!is_safe_path_component`) and never counts unsafe preset names, unsafe expected filenames, or unsafe tracked/stale export records as pending execute work.
- INV-3: `decode::checked_rgba_len`, `decode::fit_dimensions_to_max`, and `decode::resize_rgba_bilinear` never panic or overflow `usize` on zero, overflowing, or short-buffer inputs, and are the single implementation of Bilinear `U8x4` downscaling across `decode::cache` and `gpu`.
- INV-4: `model::AspectPreset::next`, `model::rotated_dims`, `model::rotated_aspect`, and `shoot::PhotoItem::display_path` are the sole implementations of those operations across `src/`.
- INV-5: Zero `#[allow(clippy::too_many_arguments)]` attributes remain anywhere in `src/ui/`.
- INV-6: Zero references to `CommandCategory`, `CommandSpec.takes_count`, or `inscribed_crop_for_angle` remain anywhere in `src/` or `tests/`, and the dead `let _ = Align::Center;` statement and unused `Align` import in `src/ui/grid.rs` are removed (while active layout uses of `Align::Center` in `src/ui/overlays.rs`, legacy `[ux.edit_keymap]`, and `:edit`/`:enter-edit`/`:enter_edit` aliases remain functional).
- INV-7: `src/ui/theme.rs` preserves exact prior RGB/RGBA values (with separate grid mark dot vs status-bar mark badge shades) and `iv::ui::translate_egui_events` remains publicly exported at `iv::ui`.
- INV-8: `src/test_fixtures.rs` compiles strictly under `#[cfg(test)]` (zero release/binary footprint), and `README.md` matches `default_crop_bindings()`, `keep_exif`/`strip_gps` defaults, and implemented finishing controls.

## Edge cases

Decision table for `Shoot::pending_change_count` (`EDGE-1`..`EDGE-4`):

| ID     | Preset / Export Record State | Target Photo State | Expected behavior |
| ------ | ---------------------------- | ------------------ | ----------------- |
| —      | `preset.enabled`, safe `preset.name`, safe `expected_filename`, up-to-date safe `rec.filename` | `Mark::Keep` with JPEG | Up to date (`+0` pending) |
| EDGE-1 | `stale_exports_to_clean` contains `(p, f)` with unsafe `p` or `f` | any | Entry skipped; neither counted nor probed via `is_file()` |
| EDGE-2 | `preset.enabled == true` with unsafe `preset.name` (e.g. `"../bad"`) or unsafe `expected_filename` | `Mark::Keep` with JPEG | Preset skipped; not counted and `exported/<preset.name>` not probed |
| EDGE-3 | Safe enabled preset, `photo.exports[preset.name].filename` fails `is_safe_path_component` | `Mark::Keep` with JPEG | Entry skipped (`+0` pending, matching `run_exports` refusal); `out_dir.join(&rec.filename).is_file()` is NEVER called |
| EDGE-4 | `photo.exports` contains `(preset_name, rec)` where `preset_name` or `rec.filename` fails `is_safe_path_component` | Non-`Keep` or RAW-only (`jpeg_path.is_none()`) | Unsafe entry skipped; not counted toward pending cleanup |

Single-axis edge cases (`EDGE-5`..`EDGE-12`):

- EDGE-5: `fs_atomic::write_bytes_atomic` with `create_parents == false` into a missing parent directory fails with `ErrorKind::NotFound` without creating the parent directory.
- EDGE-6: `fs_atomic::write_bytes_atomic` handles bare relative filenames (`Path::new("file.toml")`, parent `""`) cleanly via `.` without panicking, and rejects paths without a file name (e.g. `Path::new("/")`) with `ErrorKind::InvalidInput`.
- EDGE-7: Concurrent `fs_atomic::write_bytes_atomic` calls to the same path from multiple threads never fail with `AlreadyExists` temp-file collisions and always leave complete valid file contents.
- EDGE-8: `decode::cache::downscale_thumbnail` given overflowing `(width, height)` (e.g. `u32::MAX x u32::MAX`) or a truncated `rgba` buffer does not panic or wrap and falls back cleanly to `src.clone()`.
- EDGE-9: `export::scaled_dimensions_for_long_edge(w, h, max_long_edge)` returns `(w, h)` when `max_long_edge == 0 || w == 0 || h == 0` (preserving `0` dims for `checked_rgba_len` rejection and treating `0` limit as no downscale), whereas positive `(w, h, max_long_edge)` delegates to `decode::fit_dimensions_to_max(w, h, max_long_edge).unwrap_or((w, h))`.
- EDGE-10: `model::rotated_aspect((w, 0), rotate_90)` and `((0, h), rotate_90)` clamp zero denominators to `1` and never produce `NaN` or `Inf`.
- EDGE-11: `viewport::apply_viewport_pan_delta` is a no-op when `delta == Vec2::ZERO` or `rect.width() <= 0.0 || rect.height() <= 0.0`, and clamps `state.pan` to `[-0.5, 0.5]` when zoomed with rotation/crop active.
- EDGE-12: Loading `[ux.edit_keymap]` in `config.toml` and running `:edit` / `:enter-edit` / `:enter_edit` continues working identically after removing `CommandCategory` / `takes_count` and renaming internal `edit_mode`/`is_edit` identifiers.

## Architectural decisions

- ADR-0005: Split `src/ui/mod.rs` along functional seams (`input.rs`, `theme.rs`, `actions.rs`, `tests.rs`) and group `IvApp` fields into `SidebarState`/`HistogramState`/`ExecuteState`, deferring deep independent sub-controller extraction (Approach C) to `docs/BACKLOG.md`.
  - Context: `src/ui/mod.rs` reached `4,281` lines with `45` flat fields on `IvApp`, making navigation and future UI feature work (e.g. command palette / `:map`) noisy, while full message-bus sub-controllers add borrow-splitting and event-routing overhead today.
  - Consequences: Keeps `IvApp` ownership simple while isolating pure egui input translation, color theming, action dispatch, and tests into dedicated modules; Approach C remains documented in `docs/BACKLOG.md` to revisit later.
- ADR-0006: Consolidate atomic slice writes into `pub(crate) mod fs_atomic` using a process-wide `AtomicU64` sequence counter and explicit `create_parents: bool`.
  - Context: Four separate atomic write helpers existed with subtle inconsistencies (only `export.rs` had an atomic counter for multi-threaded temp filenames; `manifest.rs` intentionally avoided `create_dir_all` on an offline shoot root).
  - Consequences: All config, manifest, library-cache, and export writes share one crash-safe/concurrency-safe implementation while preserving caller control over parent directory creation.
- ADR-0007: Remove unread `CommandCategory` and `CommandSpec.takes_count` metadata rather than keeping speculative fields for future UI features.
  - Context: `CommandCategory`, `CommandCategory::label`, and `CommandSpec.takes_count` had zero production or test callers after the `?` help modal chose a flat layout.
  - Consequences: Eliminates ~100 lines of dead metadata across all 38 `COMMANDS` entries; if a future command palette needs grouped headings, categories can be reintroduced explicitly with real consumers.
- ADR-0008: Preserve distinct grid mark dot colors (`(34, 197, 94)` / `(249, 115, 22)` / `(220, 38, 38)`) and status-bar mark badge colors (`(22, 163, 74)` / `(234, 88, 12)` / `(185, 28, 28)` / `(55, 65, 81)`) inside `src/ui/theme.rs`.
  - Context: `grid.rs` and `overlays.rs` already used slightly different green/orange/red shades tuned for dot vs badge contrast.
  - Consequences: Guarantees strict zero visual diff across existing screenshots/rendering while putting both helpers in one centralized `theme.rs` module.

## Non-goals

- Deep sub-controller decomposition of `IvApp` (`Sidebar`/`Execute`/`Histogram`/`ShootSession` message-passing controllers — Approach C, deferred to `docs/BACKLOG.md`).
- Changing `PhotoRenderResources::prepare_photo_with_max_dim`'s `CR-0001` signature or removing its `#[allow(clippy::too_many_arguments)]` in `src/gpu/mod.rs`.
- Visual changes, layout tweaks, or color palette unification that alters rendered pixels.
- New user-facing features (interactive command palette, runtime `:map`/`:unmap`, symlink containment under `exported/`).
- Exposing `src/test_fixtures.rs` outside `#[cfg(test)]` or rewriting `tests/end_to_end_shoot.rs` integration helpers (integration tests cannot import crate-internal `#[cfg(test)]` modules).
- Modifying `Cargo.toml` version during `CR-0002` implementation (evaluated separately before merge per `AGENTS.md`).

## Open questions

None.

## Verification

`just verify` (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo build`, `cargo test`) will exercise:
- Unit & property/example checks for `fs_atomic::write_bytes_atomic` (`INV-1`, `EDGE-5..7`), `Shoot::pending_change_count` path safety (`INV-2`, `EDGE-1..4`), `decode::{checked_rgba_len, fit_dimensions_to_max, resize_rgba_bilinear}` & `downscale_thumbnail` (`INV-3`, `EDGE-8..9`), `model::rotated_aspect` / `AspectPreset::next` / `PhotoItem::display_path` (`INV-4`, `EDGE-10`), viewport pan scaling (`EDGE-11`), and legacy config/command compatibility (`INV-6`, `EDGE-12`).
- Static compile/lint/visibility checks in `just verify`: `cargo clippy --all-targets -- -D warnings` verifying zero remaining `#[allow(clippy::too_many_arguments)]` in `src/ui/` (`INV-5`), zero `dead_code` / unused imports, `iv::ui::translate_egui_events` re-export (`INV-7`), and `#[cfg(test)]` gating of `src/test_fixtures.rs` (`INV-8`).
- Exact diff check of `src/ui/theme.rs` RGB/RGBA constants against prior values (`INV-7`) and `README.md` against `default_crop_bindings()`, `Config`/`ExportPreset` defaults, and implemented finishing features (`INV-8`).

### Traceability

| ID      | Enforced at (type/guard/code) | Verified by (test/check) | Status  |
| ------- | ----------------------------- | ------------------------ | ------- |
| INV-1   | `src/fs_atomic.rs` (`write_bytes_atomic`), callers in `config.rs`, `shoot/manifest.rs`, `shoot/library.rs`, `export.rs` | `fs_atomic::tests::{write_bytes_atomic_respects_create_parents_false_and_cleans_up_temp_files, write_bytes_atomic_supports_concurrent_writers_to_same_target}` | verified |
| INV-2   | `src/shoot/mod.rs` (`Shoot::pending_change_count`, `is_safe_path_component` guards) | `shoot::tests::pending_change_count_skips_unsafe_paths_matching_execute_refusals` | verified |
| INV-3   | `src/decode/mod.rs` (`checked_rgba_len`, `fit_dimensions_to_max`, `resize_rgba_bilinear`) & `decode::cache` / `gpu` / `export` callers | `decode::tests::shared_bilinear_resize_and_bounds_helpers_handle_valid_and_extreme_inputs` | verified |
| INV-4   | `src/model.rs` (`AspectPreset::next`, `rotated_dims`, `rotated_aspect`), `src/shoot/mod.rs` (`PhotoItem::display_path`) | `model::tests::aspect_next_cycles_all_presets_and_rotated_aspect_guards_zero_dims` + `cargo clippy` | verified |
| INV-5   | `src/ui/{mod,overlays,viewport,sidebar}.rs` (`AppLaunchConfig`, `StatusBarState`, `PhotoViewportInput`, `LibrarySidebarInput`, `apply_viewport_pan_delta`) | `cargo clippy --all-targets -- -D warnings` + `rg -n too_many_arguments src/ui/` empty | verified |
| INV-6   | `src/ui/{command,keymap,grid}.rs`, `src/model.rs` (removed dead metadata; preserved legacy aliases) | `rg -n 'CommandCategory\|takes_count\|inscribed_crop_for_angle' src/ tests/` empty + `ui::keymap::tests::legacy_edit_keymap_config_and_edit_command_aliases_remain_functional` | verified |
| INV-7   | `src/ui/theme.rs` + `src/ui/mod.rs` (`pub use input::translate_egui_events`) | `ui::theme::tests::theme_preserves_exact_prior_palette_and_distinct_mark_shades` + `ui::input::tests::*` | verified |
| INV-8   | `src/lib.rs` (`#[cfg(test)] pub(crate) mod test_fixtures`), `README.md` | `cargo build` (non-test build) + `just verify` + `README.md` synced to `default_crop_bindings()`/`Config` defaults | verified |
| EDGE-1  | `src/shoot/mod.rs` (`pending_change_count` stale filter) | `shoot::tests::pending_change_count_skips_unsafe_paths_matching_execute_refusals` | verified |
| EDGE-2  | `src/shoot/mod.rs` (`pending_change_count` preset/filename filter) | `shoot::tests::pending_change_count_skips_unsafe_paths_matching_execute_refusals` | verified |
| EDGE-3  | `src/shoot/mod.rs` (`pending_change_count` unsafe existing `rec.filename` guard) | `shoot::tests::pending_change_count_skips_unsafe_paths_matching_execute_refusals` | verified |
| EDGE-4  | `src/shoot/mod.rs` (`pending_change_count` non-Keep/RAW export filter) | `shoot::tests::pending_change_count_skips_unsafe_paths_matching_execute_refusals` | verified |
| EDGE-5  | `src/fs_atomic.rs` (`create_parents == false` branch) | `fs_atomic::tests::write_bytes_atomic_respects_create_parents_false_and_cleans_up_temp_files` | verified |
| EDGE-6  | `src/fs_atomic.rs` (`resolve_target` `""` / `"/"` / `""` filename) | `fs_atomic::tests::write_bytes_atomic_handles_bare_filenames_and_rejects_paths_without_filename` | verified |
| EDGE-7  | `src/fs_atomic.rs` (`TEMP_SEQ: AtomicU64` + 32 `create_new` attempts) | `fs_atomic::tests::write_bytes_atomic_supports_concurrent_writers_to_same_target` | verified |
| EDGE-8  | `src/decode/cache.rs` (`downscale_thumbnail` calling `checked_rgba_len`) | `decode::cache::tests::downscale_thumbnail_handles_overflow_and_short_buffer_without_panicking` | verified |
| EDGE-9  | `src/export.rs` (`scaled_dimensions_for_long_edge` zero/positive guards) | `export::tests::render_for_preset_bounds_extreme_dimensions_and_preserves_40_to_1_framing` | verified |
| EDGE-10 | `src/model.rs` (`rotated_aspect` `.max(1)` denominator clamp) | `model::tests::aspect_next_cycles_all_presets_and_rotated_aspect_guards_zero_dims` | verified |
| EDGE-11 | `src/ui/viewport.rs` (`apply_viewport_pan_delta` guards & `[-0.5, 0.5]` clamp) | `ui::viewport::tests::apply_viewport_pan_delta_guards_zero_rect_zero_delta_and_clamps_rotated_crop` | verified |
| EDGE-12 | `src/config.rs` (`alias = "edit_keymap"`), `src/ui/command.rs` (`"edit"` aliases) | `ui::keymap::tests::legacy_edit_keymap_config_and_edit_command_aliases_remain_functional` | verified |
