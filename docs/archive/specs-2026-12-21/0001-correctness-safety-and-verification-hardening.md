# 0001 — Correctness, Data Safety, and Verification Hardening

Status: implemented <!-- draft | approved | implemented | superseded by NNNN -->
Date: 2026-12-18
Author: Johan Liseborn

## Problem

An audit of `iv` (`v0.4.2`) surfaced concrete correctness, safety, and verification defects across config parsing, export/execute safety, UI state transitions, cache invalidation, GPU texture handling, and test determinism:

1. **Grid-view OOB panic:** `IvApp::show_ui` computes `filtered` before sidebar clicks (`OpenShoot`/`RefreshLibrary`) and passes the stale index slice to `show_grid_view`, which directly indexes `&photos[photo_idx]`.
2. **Export path traversal:** `run_exports` and `clean_one_tracked_export` join `preset.name`, `old_filename`, and manifest `filename` directly into `<shoot>/exported/` without validating single normal path components.
3. **Config hex-parsing panic & malformed sign acceptance:** `parse_hex_rgb` slices `&hex[0..2]` on `hex.len() == 6` without validating ASCII hex digits, panicking on 6-byte non-ASCII strings (e.g. `"#aéaé"`) and accepting leading `'+'` signs (`"#+a+b+c"`).
4. **Framed export infinite loop, dimension overflow & resize underflow:** `render_for_preset` with `max_long_edge == 0` and an extreme `canvas_aspect` saturates `candidate` at `u32::MAX` and loops forever; huge `max_long_edge` values or non-finite/extreme `CropRect` dimensions can overflow allocation size; `resize_rgba_lanczos` silently returns unresized pixels on error, risking `canvas_w - fitted.width` underflow.
5. **Silently ignored `strip_gps = false`:** `build_clean_standard_exif` discards `strip_gps` and never preserves GPS tags even when `keep_exif = true && strip_gps = false`.
6. **Orphaned stale exports across auto-save:** `Shoot::stale_exports_to_clean` is in-memory only; if `.iv.json` auto-saves before `:execute`, stale exports of externally deleted photos are lost and never cleaned up (and running `run_exports` before `run_cleanup` would delete a freshly re-exported file if the photo was restored).
7. **UI mode/keymap/reload defects:** `exit_crop_mode` and the status-bar Crop button inject synthetic `"Escape"`/`"c"` keystrokes (breaking under custom keymaps); Normal-mode `c` enters Crop even while sidebar is focused; `active_upright_dims()` ignores cached thumbnails; `:reload` does not invalidate decoded frames/thumbnails or discard stale in-flight decodes.
8. **Flaky test & GPU/parity gaps:** `corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin` flakes under parallel load because `DecodeCache` publishes decode results before `notify_repaint()` finishes; `record_full_job_outcome` triggers repaints for discarded off-window decodes; GPU preview blanks silently for images exceeding `max_texture_dimension_2d`; `tests/gpu_cpu_parity.rs` omits `black_point`/`white_point` std140 offset checks and `±6.0 EV` / extreme-level parity tests.

## Constraints

- Pure-Rust dependencies only; no new crates added to `Cargo.toml`.
- `.iv.json` remains `MANIFEST_VERSION = 1` and strictly backwards-compatible with existing v1 manifests (missing `stale_exports` defaults to empty; empty `stale_exports` omitted on serialize).
- Read-only shoot browsing must still never create or touch `.iv.json`.
- Public `render_to_rgba(src, edit, max_long_edge) -> DecodedImage` signature, existing `KeyRouter` unit tests, default Vi/Neovim keybindings, and valid `config.toml` semantics remain backwards-compatible.
- No weakening of `just verify` stages, lints, or assertions.

## Contracts

### 1. Config & Path-Component Safety (`src/config.rs`, `src/shoot/execute.rs`)

- `pub fn is_safe_path_component(value: &str) -> bool` (`src/config.rs`):
  - Returns `true` iff `!value.is_empty()`, `!value.contains('\0')`, `!value.contains('/')`, `!value.contains('\\')`, `value != "."`, `value != ".."`, and `Path::new(value).components()` yields `(Some(Component::Normal(_)), None)`.
- `pub fn parse_hex_rgb(spec: &str) -> Result<[u8; 3], String>` (`src/config.rs`):
  - _Requires:_ Any valid UTF-8 `&str`.
  - _Ensures:_ Never panics; verifies `(hex.len() == 6 || hex.len() == 3) && hex.bytes().all(|b| b.is_ascii_hexdigit())` before parsing; returns `Err(...)` for any non-ASCII, leading-sign (`+`/`-`), or malformed string; returns `Ok([r, g, b])` for valid `#RGB` / `#RRGGBB`.
- `pub fn validate_preset_name(preset: &ExportPreset) -> Result<(), String>` (`src/config.rs`):
  - Returns `Ok(())` iff `is_safe_path_component(&preset.name)`, else `Err(...)`.
  - Called in `load_or_init_config` alongside `validate_preset_canvas`, following the identical warning convention: `cfg` is returned with `Some(warning)` enumerating invalid presets (so valid presets remain usable and the UI surfaces the config warning banner).
- `src/shoot/execute.rs` (`run_exports`, `clean_one_tracked_export`):
  - _Ensures:_
    - In `run_exports`: validates `is_safe_path_component(&preset.name)` for enabled presets, `is_safe_path_component(&expected_filename)`, and (when `old_filename` is `Some(ref old)`) `is_safe_path_component(old)` before fingerprinting/enqueuing or deleting. On failure, skips the invalid preset/job completely (performs **no** filesystem write, **no** `remove_file`, and **no** `photo.exports`/`manifest_dirty` mutation) and appends a descriptive error to `summary.errors`.
    - In `clean_one_tracked_export`: validates `is_safe_path_component(preset_name)` and `is_safe_path_component(filename)` before joining into `<shoot>/exported/`. If invalid, performs **no** `remove_file`, appends a descriptive error to `summary.errors`, leaves `manifest_dirty` unchanged, and returns `false`.
  - _Unchanged (Frame):_ Files outside `<shoot>/exported/<valid_preset>/` are never created, overwritten, or deleted by export or export-cleanup operations.

### 2. Framed Export Bounds, Resize Error Propagation & GPS EXIF (`src/export.rs`, `src/decode/mod.rs`)

- `pub const MAX_EXPORT_DIMENSION: u32 = 65_535;` (`src/export.rs`, matching JPEG's `u16::MAX` raster bound and preventing `usize` allocation overflow/OOM).
- `fn resize_rgba_lanczos(img: &DecodedImage, dst_w: u32, dst_h: u32) -> Result<DecodedImage, ExportError>` (`src/export.rs`):
  - _Ensures:_ Returns `Ok(resized)` with exact dimensions `(dst_w, dst_h)`, or `Err(ExportError::InvalidDimensions(...))` on zero dims, input buffer under-length, or `fast_image_resize` failure.
  - _Unchanged (Frame):_ `pub fn render_to_rgba(src: &DecodedImage, edit: &EditParams, max_long_edge: u32) -> DecodedImage` keeps its existing signature (falling back to unresized `cropped` only inside `render_to_rgba` if `resize_rgba_lanczos` fails); `render_for_preset` calls fallible `resize_rgba_lanczos` directly on **both** unframed and framed paths.
- `pub fn render_for_preset(src: &DecodedImage, edit: &EditParams, preset: &ExportPreset) -> Result<DecodedImage, ExportError>` (`src/export.rs`):
  - _Ensures:_
    - Validates `edit.crop` finiteness and transformed crop dimensions (`NormalizedTransform::from_edit(src.width, src.height, edit).output_size(src.width, src.height)`) are in `1..=MAX_EXPORT_DIMENSION` with checked `usize` RGBA byte length (`usize::try_from(w) * usize::try_from(h) * 4`) *before* allocating inside `render_transformed_rgba`.
    - Validates final `(canvas_w, canvas_h)` are in `1..=MAX_EXPORT_DIMENSION` with checked `usize` RGBA byte length for **both** `max_long_edge > 0` and `max_long_edge == 0`.
    - When `preset.max_long_edge == 0` and `canvas_aspect` is `Some(_)`, computes the analytical `required` long edge; if `!required.is_finite() || required > f64::from(MAX_EXPORT_DIMENSION)` returns `Err(ExportError::InvalidDimensions(...))` immediately; otherwise iterates `candidate` upward up to `MAX_EXPORT_DIMENSION`, breaking on the first `candidate` where `cw.saturating_sub(2 * m) >= cropped.width && ch.saturating_sub(2 * m) >= cropped.height`, or returning `Err(ExportError::InvalidDimensions(...))` if `MAX_EXPORT_DIMENSION` is exceeded.
    - Uses `checked_sub` for `canvas_w - fitted.width` and `canvas_h - fitted.height`, returning `Err(ExportError::InvalidDimensions(...))` if violated.
  - _Unchanged (Frame):_ All valid framed and unframed exports within `MAX_EXPORT_DIMENSION` produce byte-identical dimensions and pixels to v0.4.2.
- `src/decode/mod.rs`:

  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Default)]
  pub struct ExifGps {
      pub latitude_ref: Option<String>,
      pub latitude: Option<[(u32, u32); 3]>,
      pub longitude_ref: Option<String>,
      pub longitude: Option<[(u32, u32); 3]>,
      pub altitude_ref: Option<u8>,
      pub altitude: Option<(u32, u32)>,
  }
  ```

  - Add `pub gps: Option<ExifGps>` to `ExifHeader` (default `None`).
  - Exact GPS validity & sanitization rules (applied on extraction in `extract_exif_header_with_options`, propagated in `merge_exif_headers` via `primary.gps.or(fallback.gps)`, AND re-validated on write in `build_clean_standard_exif`):
    - **Latitude pair:** valid iff `latitude_ref` (NUL-stripped, trimmed, ASCII-uppercased) is `"N"` or `"S"` AND `latitude` is `Some([d, m, s])` with all 3 denominators `> 0`. Emitted only as a valid pair; invalid/unpaired lat fields are dropped.
    - **Longitude pair:** valid iff `longitude_ref` (NUL-stripped, trimmed, ASCII-uppercased) is `"E"` or `"W"` AND `longitude` is `Some([d, m, s])` with all 3 denominators `> 0`. Emitted only as a valid pair; invalid/unpaired lon fields are dropped.
    - **Altitude pair:** valid iff `altitude_ref` is `Some(0 | 1)` AND `altitude` is `Some((_, denom))` with `denom > 0`. Emitted only as a valid pair; invalid/unpaired altitude fields are dropped.
    - `ExifGps::sanitized(&self) -> Option<ExifGps>` returns `None` when none of the three pairs is valid (including `ExifGps::default()`).
- `pub fn build_clean_standard_exif(header: &ExifHeader, strip_gps: bool) -> Result<Vec<u8>, ExportError>` (`src/export.rs`):
  - _Ensures:_ Always sets `Orientation = 1` and omits thumbnails/MakerNotes. When `strip_gps == true`, emits zero GPS tags. When `strip_gps == false`, runs `header.gps.as_ref().and_then(ExifGps::sanitized)`: if `Some(gps)`, pushes only the valid sanitized pairs (`GPSLatitudeRef`+`GPSLatitude`, `GPSLongitudeRef`+`GPSLongitude`, `GPSAltitudeRef`+`GPSAltitude` in `In::PRIMARY`); if `None`, pushes zero GPS tags (no empty GPS IFD).
  - _Unchanged (Frame):_ `ExifSummary` and `.iv.json` never store GPS coordinates.

### 3. Persisted Stale Exports & Cleanup Ordering (`src/shoot/manifest.rs`, `src/shoot/mod.rs`, `src/shoot/execute.rs`)

- `src/shoot/manifest.rs`:

  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct StaleExportRecord {
      pub preset: String,
      pub filename: String,
  }
  ```

  Add to `Manifest`:

  ```rust
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub stale_exports: Vec<StaleExportRecord>,
  ```

- `open_shoot` & `open_shoot_fast` (`src/shoot/mod.rs`): seed `stale_exports_to_clean` from `manifest.stale_exports` (deduplicated) before `reconcile_tracked`.
- `Shoot::to_manifest` (`src/shoot/mod.rs`): serializes `self.stale_exports_to_clean` into `Manifest::stale_exports`.
- `execute_shoot` (`src/shoot/execute.rs`): run `run_cleanup` **before** `run_exports` so any previously deleted-and-restored photo has its old stale entry cleaned first and then freshly re-exported without `run_cleanup` deleting the newly written export.
- _Unchanged (Frame):_ Opening a shoot with no user mutations still sets `manifest_dirty = false` and never writes `.iv.json`.

### 4. UI Mode/Keymap, Grid Bounds & Epoch-Safe `DecodeCache` (`src/ui/keymap.rs`, `src/ui/mod.rs`, `src/ui/grid.rs`, `src/decode/cache.rs`)

- `KeyRouter` (`src/ui/keymap.rs`):
  - `pub fn enter_crop(&mut self)`: sets `mode = Mode::Crop` and clears pending chord, count, and command/completion state.
  - `pub fn exit_to_normal(&mut self)`: sets `mode = Mode::Normal` and clears pending chord, count, and command/completion state.
- `IvApp` (`src/ui/mod.rs`):
  - `exit_crop_mode()`: **preserves** `if self.key_router.mode() == Mode::Crop { self.key_router.exit_to_normal(); }` (no synthetic `"Escape"`, and never clobbers `Mode::Command` or Normal-mode pending chords), then sets `self.straighten_dragging = false`.
  - `handle_key_event(ev)`: captures `let prev_mode = self.key_router.mode();` before `self.key_router.handle_key(ev)`. When `prev_mode == Mode::Normal && self.sidebar_open && self.sidebar_focused && !self.help_open` and an emitted action is `Action::EnterCrop`, calls `self.exit_crop_mode()` and skips applying it (blocking Normal-mode `c` while sidebar is focused without blocking `:crop` from `Mode::Command` or status-bar clicks).
  - `StatusBarAction::ToggleCrop`: sets `self.sidebar_focused = false` and calls `self.apply_action(Action::EnterCrop)` directly (no synthetic `"c"`).
  - `apply_action(Action::EnterCrop)`: if active photo has `jpeg_path.is_some()`, clears `help_open`/`sidebar_focused`/`grid_view`, resets viewport, calls `self.key_router.enter_crop()`, and syncs aspect; otherwise calls `self.key_router.exit_to_normal()`, clears `self.straighten_dragging`, and sets status (`"RAW-only photo: cropping disabled (no JPEG)"` or `"No photo selected to crop"`).
  - `show_ui()`: recomputes `let filtered = self.filtered_indices();` *after* `show_status_bar` and `show_library_sidebar` (immediately before rendering `show_grid_view`).
  - `active_upright_dims()`: checks `decode_cache.get_full(&path)`, then `decode_cache.get_thumbnail(&path)`, falling back to `(3, 2)` only if neither exists.
  - `reload_current()`: calls `self.decode_cache.clear_all()` and clears `self.cached_histogram = None`.
- `src/ui/grid.rs`:
  - Replace `&photos[photo_idx]` with `let Some(photo) = photos.get(photo_idx) else { continue; };`.
- `DecodeCache` (`CacheState` at `src/decode/cache.rs:164`):
  - Add internal `cache_epoch: u64` (separate from caller-owned `current_generation`) and `active_workers: usize` inside `CacheState`.
  - `pub fn clear_all(&self)`: clears `full_cache`, `thumb_cache`, `failed_full`, `failed_thumbs`, `full_queue`, `thumb_queue`, `in_flight_full`, `in_flight_thumbs`, `in_flight_prefetch`, `current_window_paths`, `active_path`, and increments `state.cache_epoch += 1` (**does not** modify caller-owned `current_generation`).
  - `pub fn has_pending_work(&self) -> bool`: returns `state.active_workers > 0 || !state.full_queue.is_empty() || !state.thumb_queue.is_empty()`.
  - Worker job lifecycle (`pop_next_job`, `process_full_job`, `record_full_job_outcome`, `process_thumb_job`):
    1. When popping a job under lock, capture `job_epoch = state.cache_epoch` and increment `state.active_workers += 1`.
    2. After decode/downscale, re-lock `shared.state`:
       - If `job_epoch != state.cache_epoch`: discard result completely (touch no cache/failure/in-flight maps, set `updated = false`).
       - Otherwise remove from `in_flight_*`; for `FullJob`, only store `Ok`/`Err` and set `updated = true` when `state.current_window_paths.contains(&path)` (discard off-window `Ok` and `Err` quietly, still `tracing::warn!` on `Err`); for `ThumbJob`, store `Ok`/`Err` and set `updated = true`.
    3. Unlock `shared.state`. If `updated`, call `shared.notify_repaint()`.
    4. Re-lock `shared.state` briefly to decrement `state.active_workers -= 1` and check `!state.full_queue.is_empty() || !state.thumb_queue.is_empty()`, then notify condvar if queued work remains.
  - _Ensures:_ `has_pending_work() == false` implies no worker is active and no post-completion `notify_repaint()` is still in flight; stale in-flight decodes from before `clear_all()` can never overwrite reloaded pixels or strand new requests.

### 5. GPU Oversized Texture Downscale & Parity Tests (`src/gpu/mod.rs`, `tests/gpu_cpu_parity.rs`)

- `pub(crate) fn fit_dimensions_to_max(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)>` (`src/gpu/mod.rs`):
  - Returns `None` if `width == 0 || height == 0 || max_dim == 0`.
  - Returns `Some((width, height))` if `width.max(height) <= max_dim`.
  - Otherwise scales the longer axis to `max_dim` and the shorter axis to `((short as f64 * max_dim as f64 / long as f64).round() as u32).clamp(1, max_dim)`.
- `CachedPhotoTexture` (`src/gpu/mod.rs`): store `source_width: u32, source_height: u32, max_dim: u32`.
- `PhotoRenderResources::prepare_photo_with_max_dim(..., max_dim: u32) -> bool` (`pub(crate)`; `prepare_photo` delegates with `device.limits().max_texture_dimension_2d`):
  - Checks `if max_dim == 0 { return false; }` first (before cache-hit checks).
  - Cache hit checks `cached.photo_key == photo_key && cached.generation == generation && cached.max_dim == max_dim && image.is_none_or(|img| cached.source_width == img.width && cached.source_height == img.height)`.
  - Uses `fit_dimensions_to_max(img.width, img.height, max_dim)`; returns `false` on `None` or buffer under-length. If `(dst_w, dst_h) != (img.width, img.height)`, downscales into a temporary RGBA8 buffer via `fast_image_resize` Bilinear (returning `false` on resize error) and uploads `(dst_w, dst_h)` while recording `source_width = img.width, source_height = img.height, max_dim`.
  - _Unchanged (Frame):_ Source `DecodedImage` in `DecodeCache` and CPU export pipeline remain full-resolution.
- `tests/gpu_cpu_parity.rs`:
  - Assert `black_point` and `white_point` std140 byte offsets in `wgsl_shader_compiles_and_validates_with_naga`.
  - Add boundary GPU/CPU parity assertions for `exposure_ev = +6.0`, `exposure_ev = -6.0`, and extreme levels (`black_point = 254.0 / 255.0, white_point = 1.0` and `black_point = 0.0, white_point = 1.0 / 255.0`).

## Domain model & state

- **Vocabulary & predicates:**
  - `editable_photo`: `active_photo().is_some_and(|p| p.jpeg_path.is_some())`.
  - `sidebar_focused_active`: `sidebar_open && sidebar_focused && !help_open`.
  - `safe_component(s)`: `is_safe_path_component(s) == true`.
  - `valid_gps_pair`: lat ref in `{"N","S"}` + 3 positive-denom rationals; lon ref in `{"E","W"}` + 3 positive-denom rationals; alt ref in `{0,1}` + positive-denom rational.
- **Initial state:** `KeyRouter.mode == Mode::Normal`; `DecodeCache` idle (`!has_pending_work()`); `Manifest.stale_exports == []`.
- **Transitions:**
  - TR-1: `Mode::Normal → Mode::Crop` on `c` key (`Action::EnterCrop`) (guard: `!sidebar_focused_active && editable_photo`)
  - TR-2 [FORBIDDEN]: `Mode::Normal → Mode::Crop` on `c` key while `sidebar_focused_active` — sidebar keyboard navigation must not silently enter Crop mode.
  - TR-3: `Mode::Command → Mode::Crop` on `:crop` (`Action::EnterCrop`) or status-bar `ToggleCrop` (guard: `editable_photo`; clears `sidebar_focused`)
  - TR-4 [FORBIDDEN]: Any mode → `Mode::Crop` when `!editable_photo` (RAW-only or no active photo) — must settle in `Mode::Normal` with status message.
  - TR-5: `Mode::Crop → Mode::Normal` on `IvApp::exit_crop_mode()` — must succeed unconditionally even if `<Esc>` is unbound/remapped, while leaving `Mode::Command` and Normal-mode pending chords untouched when not in `Mode::Crop`.
  - TR-6: `StaleExport` lifecycle: `tracked_in_manifest → pending_stale_in_memory → persisted_in_manifest_on_autosave → cleaned_before_exports_on_execute`.
  - TR-7 [FORBIDDEN]: `execute` write or delete when `!safe_component(preset_name) || !safe_component(filename)` (including `old_filename`) — must never touch paths outside `<shoot>/exported/<valid_preset>/`.

## Invariants

- INV-1: `parse_hex_rgb` never panics for any valid UTF-8 `&str` and accepts only ASCII `#RGB`/`#RRGGBB` hex digits.
- INV-2: Export and export-cleanup operations inside `execute_shoot` never create, overwrite, or delete any file outside `<shoot>/exported/<valid_preset>/` regardless of `preset.name`, `old_filename`, or `.iv.json` `filename` content.
- INV-3: `render_for_preset` always terminates in bounded time and never panics on dimension overflow, resize error, or unsigned underflow for any `EditParams` and `ExportPreset` values.
- INV-4: `build_clean_standard_exif(header, strip_gps)` omits all GPS tags when `strip_gps == true`, preserves only valid sanitized GPS pairs when `strip_gps == false` (emitting no empty GPS IFD when none are valid), and always emits `Orientation = 1` with zero thumbnails/MakerNotes.
- INV-5: Stale exports from externally deleted photos survive `.iv.json` auto-save and are cleaned up on the subsequent `execute_shoot` without deleting newly re-exported files for restored photos.
- INV-6: `show_grid_view` never panics even if `shoot.photos` shrinks or switches shoots within the same frame prior to grid rendering.
- INV-7: `IvApp` Crop mode entry/exit via status-bar button, `:crop`, or `exit_crop_mode()` works identically regardless of `[ux.keymap]` / `[ux.crop_keymap]` remappings, and `exit_crop_mode()` never clobbers `Mode::Command` or Normal-mode pending chords.
- INV-8: `:reload` invalidates cached full frames and thumbnails and discards any pre-reload in-flight decode completions so updated on-disk image bytes are always decoded fresh.
- INV-9: `DecodeCache` never invokes `notify_repaint()` for discarded off-window or stale-epoch decodes, and `has_pending_work() == false` guarantees no worker or post-completion `notify_repaint()` is still active.
- INV-10: `PhotoRenderResources::prepare_photo_with_max_dim` downscales textures exceeding `max_dim` to `<= max_dim` without failing (returning `false` if `max_dim == 0`), and reuses the cached GPU texture (`upload_count` unchanged) on repeated frames with matching `(photo_key, generation, source_width, source_height, max_dim)`.

## Edge cases

| ID     | `keep_exif` | `strip_gps` | Source GPS state                                                                | Expected behavior                                                          |
| ------ | ----------- | ----------- | ------------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| —      | `true`      | `true`      | valid full GPS                                                                  | Standard EXIF (`Orientation = 1`); zero GPS tags                           |
| EDGE-1 | `true`      | `false`     | valid lat+lon+alt                                                               | Standard EXIF + sanitized lat, lon, alt GPS tags (`Orientation = 1`)       |
| EDGE-2 | `true`      | `false`     | absent or `Some(ExifGps::default())`                                            | Standard EXIF (`Orientation = 1`); zero GPS tags / no empty GPS IFD        |
| EDGE-3 | `true`      | `false`     | partial/invalid (e.g. lat only, zero denom, `ref="X"`, `alt_ref=99`)            | Valid complete pairs emitted; invalid/unpaired tags dropped individually   |
| EDGE-4 | `false`     | `false`     | valid full GPS                                                                  | No EXIF segment written at all                                             |

| ID      | Prior mode                              | `sidebar_focused_active` | `editable_photo`      | Trigger                                | Expected behavior                                                   |
| ------- | --------------------------------------- | ------------------------ | --------------------- | -------------------------------------- | ------------------------------------------------------------------- |
| —       | `Normal`                                | `false`                  | `true`                | `c` key                                | Enters `Mode::Crop`                                                 |
| EDGE-5  | `Normal`                                | `true`                   | `true` or `false`     | `c` key                                | Blocked silently; stays `Mode::Normal`                              |
| EDGE-6  | `Command`                               | `true`                   | `true`                | `:crop`                                | Clears `sidebar_focused`; enters `Mode::Crop`                       |
| EDGE-7  | `Normal`                                | `true`                   | `true`                | Status-bar Crop button (`c`→`nop`)     | Clears `sidebar_focused`; enters `Mode::Crop`                       |
| EDGE-8  | `Normal`/`Command`                      | `false`                  | `false` (RAW-only/none) | `Action::EnterCrop` (`<Esc>`→`nop`)  | Settles in `Mode::Normal` with status message                       |
| EDGE-9  | `Crop`                                  | `false`                  | `true`                | `exit_crop_mode()` (`<Esc>`→`nop`)     | Exits to `Mode::Normal` cleanly                                     |
| EDGE-10 | `Command` / `Normal` (pending chord)    | `false`                  | any                   | `exit_crop_mode()`                     | No-op on `KeyRouter`; command buffer / pending chord preserved      |

Single-axis edge cases:

- EDGE-11: `parse_hex_rgb("#aéaé")`, `parse_hex_rgb("#a😀a")`, `parse_hex_rgb("#+a+b+c")` → all return `Err(...)`, no panic.
- EDGE-12: `run_exports` with unsafe `preset.name = "../selected"` or unsafe `old_filename = "../../victim.txt"`, and `clean_one_tracked_export` with `filename = "../../victim.txt"` or `"/tmp/victim.txt"` → zero writes/deletes outside `exported/`, error appended to `summary.errors`, `manifest_dirty` unchanged.
- EDGE-13: `render_for_preset` with (a) `max_long_edge = 0, canvas_aspect = Some("100000000:1")` → immediate `Err(InvalidDimensions)`, (b) `max_long_edge = u32::MAX, canvas_aspect = Some("1:1")` → `Err(InvalidDimensions)` (no overflow/OOM), (c) `CropRect { cx: 0.5, cy: 0.5, w: f32::INFINITY, h: f32::INFINITY }` or `w: 1e9, h: 1e9` → `Err(InvalidDimensions)`, (d) `src = 10x11, max_long_edge = 0, canvas_aspect = Some("40:1"), border_pct = 45` → succeeds with exact `4420x111` matching v0.4.2.
- EDGE-14: Externally delete `selected/A.JPG`, open shoot, mark `B.JPG` `Keep` (auto-save `.iv.json`), reopen shoot: (a) run `:execute` → `exported/<preset>/A.jpg` deleted and `stale_exports` cleared; (b) restore `selected/A.JPG` before `:execute` → `run_cleanup` runs before `run_exports`, so fresh `exported/<preset>/A.jpg` remains on disk; (c) legacy `.iv.json` without `stale_exports` loads cleanly.
- EDGE-15: In Grid view on shoot A (5 photos), click shoot B (1 photo) or Rescan after deleting photos → renders without panicking.
- EDGE-16: Active photo has cached portrait thumbnail (`120x180`) before full decode finishes → `active_upright_dims()` returns `(120, 180)`.
- EDGE-17: Replace JPEG on disk at same path and trigger `:reload` (including while an old decode job is in flight, and after `:reload` with no shoot open) → stale in-flight completion is discarded by `cache_epoch`, `current_generation` is never desynced, and new pixels render.
- EDGE-18: `corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin` waits for `!decode_cache.has_pending_work()` in **both** single-view and grid-view loops and passes deterministically across repeated parallel runs; off-window decode `Ok`/`Err` triggers zero repaints.
- EDGE-19: `fit_dimensions_to_max(10000, 3, 4096) == Some((4096, 1))`, `fit_dimensions_to_max(100, 100, 0) == None`, and `prepare_photo_with_max_dim(..., max_dim = 64)` on a `128x96` image downscales, returns `true`, hits cache (`upload_count == 1`) on second call, returns `false` on `max_dim == 0`, and re-uploads on `max_dim == 32`.
- EDGE-20: `tests/gpu_cpu_parity.rs` validates `black_point`/`white_point` std140 offsets and passes parity within tolerance at `exposure_ev = ±6.0` and extreme levels (`254/255..1.0`, `0.0..1/255`).

## Architectural decisions

- ADR-0001: Persist pending `stale_exports` as an optional backwards-compatible array in `.iv.json` (`MANIFEST_VERSION = 1`) and run `run_cleanup` before `run_exports` in `execute_shoot`.
  - Context: Auto-saving marks/edits before `:execute` lost pruned photos' stale export records, while running cleanup after exports would delete a freshly re-exported file for a restored photo.
  - Consequences: Old v1 manifests load unchanged; empty `stale_exports` omitted from JSON; read-only opens still never write `.iv.json`; restored photos stay exported and idempotent.
- ADR-0002: Downscale oversized GPU preview textures inside `PhotoRenderResources::prepare_photo_with_max_dim` while keeping CPU export full-resolution, keying texture cache hits on `(photo_key, generation, source_dims, max_dim)`.
  - Context: Panoramas or stitched JPEGs exceeding `max_texture_dimension_2d` previously rendered a silent blank viewport.
  - Consequences: Full-res decode and export remain untouched; GPU viewport renders cleanly with one upload per `(photo_key, generation, source_dims, max_dim)`; normalized UV uniforms require no shader changes.
- ADR-0003: Separate `DecodeCache` internal `cache_epoch` and `active_workers` tracking in `CacheState` from caller-owned `current_generation`, decrementing `active_workers` only after `notify_repaint()` returns.
  - Context: Bumping `current_generation` inside `clear_all()` desynced `IvApp.decode_generation`, while dropping `in_flight_*` before `notify_repaint()` raced headless tests and retaining `in_flight_*` across `notify_repaint()` risked stranding reloads.
  - Consequences: Lock order stays deadlock-free (`notify_repaint` runs outside mutex), pre-reload workers are discarded cleanly by epoch, and `has_pending_work() == false` is a deterministic quiescence barrier.
- ADR-0004: Bound `render_for_preset` output dimensions at `MAX_EXPORT_DIMENSION = 65_535` (matching JPEG's `u16::MAX` limit) and enforce checked `usize` allocation and subtraction.
  - Context: Unbounded `max_long_edge = 0` canvas-aspect search could loop forever at `u32::MAX`, and large explicit `max_long_edge` or extreme `CropRect` values could overflow allocation arithmetic.
  - Consequences: Bounded termination and no arithmetic/allocation panics; all valid JPEG/WebP exports stay identical to v0.4.2.

## Non-goals

- Track B (`src/ui/mod.rs` structural decomposition, `StatusBarState`, `theme.rs`, atomic-write deduplication) and Track D (dead-code/naming cleanup & unrelated README edits) — tracked in `docs/BACKLOG.md` for `CR-0002`.
- Cross-device `renameat2(RENAME_NOREPLACE)`, symlink-preserving cross-device moves, or duplicate same-slot stem UI warnings.
- Preserving proprietary camera MakerNotes on export.
- Changing `README.md` (already documents `strip_gps = true` as optional).

## Open questions

None.

## Amendments

<!-- Append dated Rulings here if implementation deviates from approved CR -->

## Verification

- `just verify` green (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo build`, `cargo test`).
- New unit/integration tests citing `CR-0001 INV-k` / `TR-k` / `EDGE-k` across all 4 vertical slices.
- Repeated parallel stress run of `corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin`.

### Traceability

| ID      | Enforced at (type/guard/code) | Verified by (test/check) | Status  |
| ------- | ----------------------------- | ------------------------ | ------- |
| INV-1   | `src/config.rs` (`parse_hex_rgb` ASCII hex guard)                          | `config::tests::parse_hex_rgb_rejects_non_ascii_and_signs_without_panicking`                 | verified |
| INV-2   | `src/config.rs` (`is_safe_path_component`), `src/shoot/execute.rs`          | `execute::tests::execute_refuses_unsafe_export_preset_and_manifest_paths_without_mutating_outside_files`, `config::tests::unsafe_preset_name_triggers_validation_warning_without_dropping_valid_presets` | verified |
| INV-3   | `src/export.rs` (`MAX_EXPORT_DIMENSION`, `checked_rgba_len`, `validate_crop_for_export`, `render_for_preset`) | `export::tests::render_for_preset_bounds_extreme_dimensions_and_preserves_40_to_1_framing` | verified |
| INV-4   | `src/decode/mod.rs` (`ExifGps::sanitized`), `src/export.rs` (`build_clean_standard_exif`) | `decode::tests::reads_and_sanitizes_gps_exif_pairs_and_drops_invalid_or_unpaired_tags`, `export::tests::strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif` | verified |
| INV-5   | `src/shoot/manifest.rs` (`Manifest.stale_exports`), `src/shoot/mod.rs`, `src/shoot/execute.rs` | `execute::tests::stale_exports_survive_autosave_and_cleanup_runs_before_reexport_on_restore` | verified |
| INV-6   | `src/ui/mod.rs` (`show_ui` recomputes `filtered`), `src/ui/grid.rs` (`photos.get`) | `ui::tests::grid_view_survives_external_deletion_rescan_and_smaller_shoot_switch` | verified |
| INV-7   | `src/ui/keymap.rs` (`enter_crop`/`exit_to_normal`), `src/ui/mod.rs` (`IvApp`) | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer` | verified |
| INV-8   | `src/decode/cache.rs` (`clear_all`, `cache_epoch`), `src/ui/mod.rs` (`reload_current`) | `decode::cache::tests::clear_all_discards_stale_epoch_workers_preserves_generation_and_suppresses_off_window_repaint`, `ui::tests::active_upright_dims_uses_cached_thumbnail_and_reload_redecodes_modified_file` | verified |
| INV-9   | `src/decode/cache.rs` (`has_pending_work`, `ActiveWorkerGuard`, window-gated `notify_repaint`) | `decode::cache::tests::clear_all_discards_stale_epoch_workers_preserves_generation_and_suppresses_off_window_repaint`, `ui::tests::corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin` | verified |
| INV-10  | `src/gpu/mod.rs` (`fit_dimensions_to_max`, `prepare_photo_with_max_dim`)     | `gpu::tests::fit_dimensions_to_max_preserves_within_bound_and_clamps_short_edge`, `gpu_cpu_parity::photo_render_resources_reuses_cached_texture_for_same_key_and_generation` | verified |
| TR-1    | `src/ui/keymap.rs`, `src/ui/mod.rs` (`handle_key_event`, `apply_action`)   | `ui::tests::interactive_commands_and_remapped_normal_and_edit_keymaps_drive_app`             | verified |
| TR-2    | `src/ui/mod.rs` (`handle_key_event` `sidebar_blocking_crop` guard)          | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer` (`EDGE-5`) | verified |
| TR-3    | `src/ui/mod.rs` (`apply_action(Action::EnterCrop)`, `StatusBarAction::ToggleCrop`) | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer` (`EDGE-6`, `EDGE-7`) | verified |
| TR-4    | `src/ui/mod.rs` (`apply_action(Action::EnterCrop)` `exit_to_normal`)        | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer` (`EDGE-8`) | verified |
| TR-5    | `src/ui/mod.rs` (`exit_crop_mode` `Mode::Crop` guard + `exit_to_normal`)    | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer` (`EDGE-9`, `EDGE-10`) | verified |
| TR-6    | `src/shoot/manifest.rs`, `src/shoot/mod.rs` (`to_manifest`/`seed_stale_exports`), `src/shoot/execute.rs` (`run_cleanup` before `run_exports`) | `execute::tests::stale_exports_survive_autosave_and_cleanup_runs_before_reexport_on_restore` | verified |
| TR-7    | `src/shoot/execute.rs` (`run_exports`, `clean_one_tracked_export`)          | `execute::tests::execute_refuses_unsafe_export_preset_and_manifest_paths_without_mutating_outside_files` | verified |
| EDGE-1  | `src/decode/mod.rs` (`ExifGps`), `src/export.rs` (`build_clean_standard_exif`) | `export::tests::strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif` (`edge1`) | verified |
| EDGE-2  | `src/decode/mod.rs` (`ExifGps::sanitized`), `src/export.rs` (`build_clean_standard_exif`) | `export::tests::strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif` (`edge2` + empty `ExifGps::default()`) | verified |
| EDGE-3  | `src/decode/mod.rs` (`ExifGps::sanitized`), `src/export.rs` (`build_clean_standard_exif`) | `decode::tests::reads_and_sanitizes_gps_exif_pairs_and_drops_invalid_or_unpaired_tags`, `export::tests::strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif` | verified |
| EDGE-4  | `src/export.rs` (`export_photo_atomic` `keep_exif` gate)                    | `export::tests::strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif` (`edge4`) | verified |
| EDGE-5  | `src/ui/mod.rs` (`handle_key_event`)                                        | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-6  | `src/ui/mod.rs` (`apply_action(Action::EnterCrop)`)                         | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-7  | `src/ui/mod.rs` (`StatusBarAction::ToggleCrop`)                             | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-8  | `src/ui/mod.rs` (`apply_action(Action::EnterCrop)`)                         | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-9  | `src/ui/mod.rs` (`exit_crop_mode`)                                          | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-10 | `src/ui/mod.rs` (`exit_crop_mode`)                                          | `ui::tests::crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer`           | verified |
| EDGE-11 | `src/config.rs` (`parse_hex_rgb`)                                           | `config::tests::parse_hex_rgb_rejects_non_ascii_and_signs_without_panicking`                 | verified |
| EDGE-12 | `src/config.rs` (`is_safe_path_component`), `src/shoot/execute.rs`          | `execute::tests::execute_refuses_unsafe_export_preset_and_manifest_paths_without_mutating_outside_files` | verified |
| EDGE-13 | `src/export.rs` (`render_for_preset`, `validate_crop_for_export`, `checked_rgba_len`) | `export::tests::render_for_preset_bounds_extreme_dimensions_and_preserves_40_to_1_framing` | verified |
| EDGE-14 | `src/shoot/manifest.rs`, `src/shoot/mod.rs`, `src/shoot/execute.rs`         | `execute::tests::stale_exports_survive_autosave_and_cleanup_runs_before_reexport_on_restore`, `manifest::tests::save_manifest_atomic_writes_pretty_json_and_roundtrips_without_leftover_temps`, `manifest::tests::partial_manifest_json_uses_safe_defaults` | verified |
| EDGE-15 | `src/ui/mod.rs` (`show_ui`), `src/ui/grid.rs` (`photos.get`)                | `ui::tests::grid_view_survives_external_deletion_rescan_and_smaller_shoot_switch`              | verified |
| EDGE-16 | `src/ui/mod.rs` (`active_upright_dims`)                                     | `ui::tests::active_upright_dims_uses_cached_thumbnail_and_reload_redecodes_modified_file`      | verified |
| EDGE-17 | `src/decode/cache.rs` (`clear_all`), `src/ui/mod.rs` (`reload_current`)     | `decode::cache::tests::clear_all_discards_stale_epoch_workers_preserves_generation_and_suppresses_off_window_repaint`, `ui::tests::active_upright_dims_uses_cached_thumbnail_and_reload_redecodes_modified_file` | verified |
| EDGE-18 | `src/decode/cache.rs` (`has_pending_work`, `ActiveWorkerGuard`), `src/ui/mod.rs` | `decode::cache::tests::clear_all_discards_stale_epoch_workers_preserves_generation_and_suppresses_off_window_repaint`, `ui::tests::corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin` | verified |
| EDGE-19 | `src/gpu/mod.rs` (`fit_dimensions_to_max`, `prepare_photo_with_max_dim`)     | `gpu::tests::fit_dimensions_to_max_preserves_within_bound_and_clamps_short_edge`, `gpu_cpu_parity::photo_render_resources_reuses_cached_texture_for_same_key_and_generation` | verified |
| EDGE-20 | `tests/gpu_cpu_parity.rs` (`black_point`/`white_point`, `±6.0 EV`, extreme levels) | `gpu_cpu_parity::wgsl_shader_compiles_and_validates_with_naga`, `gpu_cpu_parity::gpu_shader_matches_cpu_export_within_tolerance` | verified |
