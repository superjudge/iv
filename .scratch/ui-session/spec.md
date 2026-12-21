# Headless UI Session & Modal State Machine

Status: ready-for-agent

## Problem Statement

Modal interaction state, focus precedence, and editability invariants currently leak across the desktop shell, the Vi key router, and inline `egui` event filtering. The key router holds a shadow copy of the active aspect preset and unilaterally enters `Crop` **Mode** before the shell can check sidebar focus, help state, or RAW-only editability—forcing speculative rollbacks and more than a dozen manual sync calls. Four background thread and channel lifecycles (decode windowing, library scanning, EXIF hydration, and execute) are intertwined with pure state transitions. As a result, UI tests must spawn real decode and EXIF threads over temporary directories and mutate private fields to verify modal transitions, timers, or execute-error adoption.

## Solution

Introduce a pure, in-process **UI Session** module that owns the active **Shoot**, **Mode**, **Filter**, internal focus resolution, sidebar/grid/viewport interaction state, execute status, deterministic timers, and a stateless-mode key router. Every input (keystroke, semantic action, widget event, clock tick, or host/background completion) mutates in-memory state inside **UI Session** and returns coalesced effects (viewport camera effect, cache-sync flags, ordered imperative commands, and repaint hints) for the desktop shell to execute in one fixed dependency order. The desktop shell shrinks to a thin `egui`, disk-I/O, and background-worker adapter preserving its existing public interface.

## User Stories

1. As a user pressing `c` while the library sidebar is focused in `Normal` **Mode**, I want `Crop` **Mode** to remain blocked and sidebar focus preserved, so that keyboard navigation in the sidebar never accidentally enters cropping.
2. As a user running `:crop` from `Command` **Mode** (or clicking the status bar Crop control) while a JPEG photo is active, I want sidebar focus cleared and `Crop` **Mode** entered cleanly, so that I can start cropping immediately.
3. As a user running `:crop` or navigating onto a RAW-only photo or empty **Shoot**, I want `Crop` **Mode** prevented or exited cleanly with a clear status message without corrupting any active `Command` buffer or `Normal` pending chord, so that modal input never gets wedged.
4. As a user rotating, straightening, changing aspect preset, or flipping aspect orientation on a photo, I want geometry clamped against the decoded upright image dimensions (or a `3:2` fallback when not yet decoded), so that crop bounds remain valid.
5. As a user invoking Auto Levels on a RAW-only photo or while execution is in flight, I want the request rejected before any pixel analysis runs, so that editing guards remain consistent across keyboard, command, and overlay paths.
6. As a user switching or cycling the active **Filter** (`All`, `Unhandled`, `Kept`, `Rejected`, `Trash`), I want the active selection preserved if it still matches or clamped to the first matching photo, so that filtered navigation never points at a hidden photo.
7. As a user marking a photo in a way that removes it from the active **Filter** (for example, keeping a photo while viewing `Unhandled`), I want selection to fall back to the next matching photo (or previous if none follows), and otherwise advance on mark when enabled outside grid view, so that rapid culling flows smoothly.
8. As a user opening, focusing, scrolling, paging, and confirming inside the library sidebar, I want confirming a **Shoot** to hide the sidebar only when opening succeeds, so that open failures or in-flight guards keep my sidebar context intact.
9. As a user toggling the sidebar open in library mode with library roots configured and no cached drives yet, I want a library scan triggered automatically, so that available **Shoots** populate without manual refresh.
10. As a user toggling grid view, navigating vertically by grid columns, clicking a thumbnail, or confirming a tile, I want selection and single-view return to behave identically across keyboard and mouse input, so that grid browsing stays predictable.
11. As a user toggling zoom and pressing directional keys while zoomed in single view, I want directional input routed to panning rather than switching photos, so that I can inspect image details comfortably.
12. As a user pressing `Escape`, I want overlays and focus to dismiss in strict priority order (help modal, then sidebar focus, then zoom, then `Crop` **Mode**), so that escaping always peels off the topmost context.
13. As a user holding `\` to peek at the unedited original, I want peek enabled only when no text input has focus, **Mode** is not `Command`, help is closed, and neither leader nor localleader is `\`, so that peek never conflicts with typing or custom leader chords.
14. As a user pressing `Tab` or bound `Ctrl+<key>` shortcuts during a frame, I want `egui` event retention governed by the exact same modal and focus precedence rules as keyboard dispatch, so that shortcuts never leak into focused buttons or sliders.
15. As a user attempting to mark, edit, open another **Shoot**, reload, quit, or close the window while execution is in flight, I want the operation blocked with a clear status message, so that in-flight writes cannot be raced or corrupted.
16. As a user making edits or marks, I want manifest autosave debounced by `300 ms`, status messages expired after `5 s`, clean execute toasts dismissed after `3 s`, and execute toasts containing conflicts or errors kept visible until dismissed, so that feedback is timely and never hides problems.
17. As a user flushing a dirty manifest, I want the **UI Session** to emit only the manifest payload and reconcile the save result back without exposing mutable **Shoot** internals, so that active selection, **Mode**, and sidebar drive counts stay synchronized.
18. As a user running `:reload` with no **Shoot** open, I want configuration and keymap reloaded without bumping the decode generation, so that cache invalidation stays accurate (`EDGE-17`).
19. As a user opening a **Shoot** with unhydrated EXIF, I want lazy active EXIF lookup deduplicated per photo key and background EXIF batches adopted only for the current **Shoot** root while preserving the active photo by key across chronological re-sorting, so that background hydration never jumps selection.
20. As a user whose execute run fails with an error, I want the **UI Session** to adopt the progressed **Shoot** only when the root is accessible, matches the current **Shoot** root, and differs from current state (ignoring panic sentinels and unmounted roots), so that autosave never clobbers checkpointed `.iv.json` state (CR-0003 INV-9 / EDGE-10).
21. As a maintainer running existing end-to-end tests, I want the desktop shell's existing public interface preserved verbatim, so that end-to-end workflows continue passing unchanged.

## Implementation Decisions

- **Pure `in-process` UI Session module**: The **UI Session** has zero `egui` dependencies, zero threads or channels, zero direct filesystem calls, and never calls the ambient system clock. All timing uses caller-injected monotonic timestamps (`now: Instant`).
- **Stateless-mode key router**: Remove both the shadow aspect-preset field (and its setter) and the internal **Mode** field from the Vi key router. Translation and `Ctrl`-key checks accept the current **Mode** as an argument, and `Action::EnterCrop` / `Action::CycleAspect` pass through verbatim without hidden router mutations. **UI Session** becomes the single compile-time owner of **Mode**.
- **Internal `FocusOwner` arbitration**: Unify all modal and focus precedence checks (`Help`, `CommandLine`, `Crop`, `Sidebar`, `ZoomedViewport`, `Grid`, `Viewport`) behind one internal `FocusOwner` resolution inside **UI Session**.
- **Coalesced `SessionEffects` contract**: State-mutating transitions return a coalesced effects bundle containing:
  - an optional `ViewportEffect` (`Reset`, `ToggleZoom`, `PanBy`);
  - `CacheSync` flags (`reset_exif_scan`, `clear_all_caches`, `clear_full_decode_cache`, `bump_decode_generation`, `clear_grid_textures`, `active_exif`, `pending_count`, `decode_window`);
  - ordered imperative `SessionCommand` items (`FlushManifest`, `OpenTarget` with conditional sidebar-hide flag, `ReloadCurrent`, `StartLibraryScan`, `StartExecute`, `ComputeAutoLevels`, `CloseWindow`);
  - `repaint` and `repaint_after` hints.
  - A `merge` helper coalesces multiple transitions cleanly (reset supersedes pan, pans sum, boolean flags OR, commands append, shortest repaint delay wins).
  - The desktop shell executes returned effects in one fixed dependency order: viewport update, cache/generation invalidation before decode-window request, ordered commands (manifest flush always precedes open, execute, or close), and repaint scheduling.
- **Compact mutation surface**: Primary methods are `handle_key_event`, `apply_action`, `apply_widget` (collapsing panel and overlay widget callbacks into one `WidgetEvent` enum), and unified `tick(now)` (covering autosave debounce plus status and toast expiry in one pass), alongside focused host/background adoption methods (`adopt_opened_shoot`, `report_open_failed`, `apply_reload_result`, `adopt_library_scan`, `mark_library_scan_disconnected`, `adopt_exif_batch`, `apply_active_exif`, `apply_auto_levels`, `update_execute_progress`, `adopt_execute_completion`, `take_dirty_manifest`, `record_manifest_save_result`).
- **No mutable Shoot escape hatch**: **UI Session** never exposes `&mut Shoot`. Manifest persistence uses `take_dirty_manifest` and `record_manifest_save_result` so drive counts and save-failure status stay synchronized behind the seam.
- **Per-transition `SessionCtx` & disjoint shell fields**: Transitions receive `now: Instant`, upright `active_dims: (u32, u32)` (default `(3, 2)`), and current viewport zoom flags (`zoom_toggle`, `is_zoomed`). Keeping viewport, grid, and decode cache as disjoint fields beside **UI Session** on the desktop shell avoids borrow conflicts and unnecessary photo cloning during frame rendering.
- **Pure input-policy queries**: **UI Session** exposes `can_peek_backslash`, `is_peeking_original`, and `input_consumption` (returning an object with `retain_key`) so the desktop shell never re-derives modal or focus precedence rules inline.
- **Pure 90-degree rotation helper**: Extract the 90-degree rotation step out of the `egui` overlay module so **UI Session** has zero import dependency on overlay rendering.
- **Execute-error adoption without disk I/O**: The desktop shell evaluates root accessibility on disk and passes `root_accessible: bool` into `adopt_execute_completion`, keeping all CR-0003 INV-9 / EDGE-10 adoption rules pure inside **UI Session**.
- **Existing desktop shell public interface preserved**: Construction, headless constructors, getters, key/action entry points, flush, background polling, and UI rendering methods remain intact for callers and end-to-end tests.

## Testing Decisions

- **Primary seam — `UiSession` (`in-process`)**: Exhaustively tests **Mode** transitions, `FocusOwner` precedence, **Filter** clamping and mark-out neighbor fallback, `auto_advance_on_mark`, geometry edits with supplied `active_dims`, RAW-only and execute-in-flight guards, `AutoLevels` preflight gating, backslash-peek and `InputConsumption::retain_key`, deterministic `tick(now)` timers, `:reload` status priority and `EDGE-17` generation guard, lazy EXIF deduplication and batch re-sort selection preservation, and CR-0003 execute-completion adoption vs. panic-sentinel/unmounted-root rejection. Runs instantaneously with zero `egui`, threads, sleeps, or temp directories.
- **Supporting seam — `KeyRouter` (`in-process`)**: Verifies Vi chords, numeric counts, leader/localleader overrides, keymap warnings, command-line editing/completion, and `Ctrl`-key detection against caller-supplied **Mode** values.
- **Integration seam — Desktop shell & end-to-end**: Verifies thin adapter wiring (`run_effects` execution order, `egui` event retention, `DecodeCache` / `AutoLevels` / disk / worker feedback, and full Vi culling-to-execute-to-flush workflows).
- **Replace, don't layer**: Migrate pure modal, focus, timer, and execute-adoption tests that currently poke private desktop shell fields or spawn real decode/EXIF threads onto direct `UiSession` seam tests, keeping real disk, worker-thread, and UI-frame integration tests on the desktop shell. Assert only on observable outcomes across each seam, never internal fields.

## Out of Scope

- Consolidating edit math and straightened crop-frame geometry into the domain model (Candidate 4) or refactoring `egui` overlay widget rendering.
- Interactive fuzzy command palette, runtime `:map` / `:unmap`, or undo/redo history (backlog items; deferred to keep this refactor minimal).
- Moving generation/epoch ownership inside the decode cache (Candidate 5).
- Unifying the command registry and parser tables (Candidate 6).

## Further Notes

- Synthesized from a three-way Design It Twice hybrid: coalesced effects, disjoint shell fields, and `take_dirty_manifest` from the caller-ergonomic design; stateless-mode key router and internal `FocusOwner` from the flexible design; and `InputConsumption::retain_key`, `WidgetEvent`, and unified `tick(now)` from the minimal design.
- Keep `AGENTS.md` Semantic Versioning in mind after implementation (internal refactor without user-facing or breaking changes suggests a PATCH bump when cutting a release).
