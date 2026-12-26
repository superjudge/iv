# Background Jobs, Unlimited FIFO Ingest Queue & Post-Ingest UX

Status: ready-for-agent

## Problem Statement

Two related friction points surfaced in real multi-batch **Ingest** workflows after `v0.5.0`:

1. **Post-100% stall and blocking I/O:** In `start_ingest_execute` (`src/ui/mod.rs`), once **Ingest** file copying reaches 100%, the worker thread synchronously opens every touched **Shoot** and runs `cache_shoot_previews(..., None)` with the progress bar pinned at `N/N` (100%). The completion summary and updated remaining-photos view are blocked until WebP preview generation finishes, leaving the user unsure whether work is still required or whether it is safe to navigate away. Meanwhile, `IvApp` duplicates worker/channel/cancellation boilerplate across four separate workers (`ExecuteWorker`, `IngestWorker`, `DriveCacheWorker`, and `offline_cache_*`), and both **Ingest** copying and **Shoot** `:execute` block navigation even though their underlying operations (`execute_ingest_with_history`, `execute_shoot`) already run on owned data.
2. **Post-ingest summary & multi-batch flow:** After a partial **Ingest** completes, `state.last_summary` remains pinned as a non-dismissible inline green banner in the **Ingest** top panel with only `"Open <shoot>"` buttons, and the **Named Shoot** slug stays populated from the previous batch—making it awkward to return cleanly to regular **Ingest** browsing to pick the next batch.

## Goals & Design Decisions

### 1. Unified Background Job Runner (`BackgroundJobs`)

- Extract worker thread management, prioritized queueing, progress forwarding, cancellation tokens, repaint signaling, and `try_recv()` polling out of `IvApp` (`src/ui/mod.rs`) into a cohesive **`BackgroundJobs`** module (e.g. `src/ui/jobs.rs`), keeping `UiSession` as the headless owner of job state snapshots, HUD cards, busy-shoot state, and `SessionCommand` intents.
- Harmonize all **four** explicit long-running operations onto this shared background runner:
  1. **Ingest** file copying (`execute_ingest_with_history`)
  2. **Shoot** `:execute` (`execute_shoot`)
  3. Post-ingest **Offline Cache** preview generation (`cache_shoot_previews`, upgraded with real per-photo progress reporting)
  4. On-demand drive indexing (`:cache-drive` / `cache_library_drive`)
- Keep fast passive single-shoot preview caching on open (`start_passive_offline_cache`) separate and **silent** so clicking through **Shoots** in the sidebar does not flash HUD popups.
- **Prioritized sequential scheduling:** Run write jobs (**Ingest** and **Shoot** `:execute`) in strict FIFO order ahead of **Offline Cache** jobs (single prioritized background runner), avoiding disk I/O contention on spinning external USB **Library Roots**. Coalesce duplicate queued **Offline Cache** requests targeting the same **Shoot** so multiple batches touching one **Shoot** cache it once cleanly.

### 2. Unlimited FIFO Ingest Queue & Dry-Run Accuracy

- Users can select, cull, edit, review, and confirm multiple **Ingest** batches into an unlimited FIFO queue (one write executes at a time).
- **Dry-run reservation:** Seed `plan_ingest` (`src/ingest/plan.rs`) with reserved destination filenames per target **Shoot** and reserved bytes per target **Library Root** from all currently running + queued **Ingest** plans. Even when multiple queued batches target the same **Shoot** or **Library Root**, every dry-run **Ingest Plan** shows exact `_2` collision renames and accurate free-space checks before confirmation.
- **Immediate browser hand-off on enqueue:** The moment a batch is confirmed/queued:
  - Its items immediately leave the default un-ingested view so the remaining photos are immediately ready for selecting the next batch. When `Show handled` is enabled, running/queued items appear locked with `"Ingesting…"` / `"Queued…"` badges and cannot be re-selected or edited.
  - Batch selection (`selected_keys`, `selection_anchor`, `selection_base`) clears and the **Named Shoot** slug resets back to `By Date` (while preserving current Grid/Loupe view mode).
  - If any individual item fails to copy on completion, it is restored to the un-ingested view.
- **Queue cancellation:** Any queued (not-yet-started) **Ingest** batch has a `Cancel` button in the HUD that removes it from the queue and restores its photos to the un-ingested view (if the **Ingest** session for that source is still open).
- **Fatal vs non-fatal errors:** If a running **Ingest** hits a fatal storage error (source card unplugged, destination drive full or disconnected), automatically cancel remaining queued batches depending on that missing source or target root and surface the error in the HUD. Non-fatal per-file errors record normally and let subsequent queued batches proceed.
- **Post-100% stall eliminated:** As soon as **Ingest** file copying reaches 100%, `UiSession` adopts the completion immediately (posting the summary card, updating `handled_dispositions`, refreshing the library) and enqueues post-ingest **Offline Cache** preview generation for touched **Shoots** as a separate, cancellable background cache job.

### 3. Non-Blocking Navigation, Busy-Shoot Greying & Quit Guards

- **Always keep working:** Neither **Ingest** copying nor **Shoot** `:execute` blocks browsing unrelated parts of the library:
  - Users can leave the **Ingest** view anytime (`Close`, `Ctrl+W`, or opening another **Shoot** from the sidebar) while **Ingest** copies are running or queued. The discard confirmation prompt fires only if *remaining* (un-queued) photos have unexecuted marks or edits.
  - Users can switch away from a **Shoot** right after kicking off `:execute` (or keep viewing that **Shoot** read-only with marks/edits locked until its `:execute` finishes), and can queue `:execute` on another **Shoot** without waiting.
  - When a **Shoot** `:execute` completes, the library sidebar refreshes; if that **Shoot** is still the active open **Shoot**, `UiSession` adopts the updated `Shoot` seamlessly; otherwise it leaves the current view untouched and posts the completion summary in the HUD.
- **Busy-Shoot visual indicator (non-blocking):** Any **Shoot** targeted by an active or queued **Ingest** or `:execute` is tracked as busy (`ingesting…` / `executing…`). In the sidebar tree and fuzzy shoot jump, busy **Shoots** render greyed out with a subtle status tag and refuse activation with a non-blocking status message rather than blocking or risking `.iv.json` merge races.
- **Quit lifecycle:**
  - If only disposable **Offline Cache** jobs are running/queued on `:q` or window close, silently cancel them and exit immediately.
  - If any write job (**Ingest** copy or **Shoot** `:execute`) is running or queued, block quit with a clear status/HUD notice until write jobs finish.

### 4. Unified Top-Right Floating HUD & Context-Aware Completion Summaries

- Replace `show_execute_toast` (`src/ui/overlays.rs`), the inline **Ingest** progress bar and summary banner (`src/ui/ingest_view.rs`), and status-bar `:cache-drive` progress with **one stacked floating HUD anchored at top-right** (matching the existing execute toast position).
- **Active & queued jobs:** Show the running job's title, stage text, and live progress bar (`done / total`), plus a `Cancel` button for cancellable jobs (running or queued **Offline Cache** / `:cache-drive`, and queued **Ingest** / `:execute` jobs not yet started).
- **Immediate ingest → cache hand-off:** When **Ingest** copying finishes at 100%, its completion summary card appears immediately in the HUD while the auto-queued **Offline Cache** job appears below it with real per-photo progress and a `Cancel` button.
- **Completion card lifecycle:**
  - Clean **Offline Cache** completions auto-fade after ~4 seconds (failures stay until dismissed).
  - **Ingest** and **Shoot** `:execute` summary cards stay stacked until dismissed (`×`, `Esc`, `"Continue browsing"`, or starting a new selection/mark in **Ingest**), with a `"Dismiss all"` button when more than one summary card is open.
- **Context-aware Ingest summary actions:**
  - In **Ingest** view with remaining un-ingested photos: counts/errors, `"Open <shoot>"` button(s), `"Continue browsing (N remaining)"`, and `×` / `Esc`.
  - In **Ingest** view with 0 remaining un-ingested photos: counts/errors, `"Open <shoot>"` button(s), `"Show handled"`, `"Close Ingest"`, and `×` / `Esc`.
  - Navigated away from **Ingest** view: counts/errors, `"Open <shoot>"` button(s), and `×` / `Esc`.

## Out of Scope

- Mid-copy cancellation of an already-running **Ingest** copy or **Shoot** `:execute` write (only queued writes and running/queued disposable **Offline Cache** jobs are cancellable).
- Full Approach C UI sub-controller split of `Sidebar`, `Histogram`, and `ShootSession` (backlog Item 4; extracting `BackgroundJobs` cleanly carves out the worker half without requiring the rest).
- New `config.toml` toggle to disable automatic post-ingest **Offline Cache** (background caching is non-blocking and cancellable in the HUD).
- Persistent job queue across app restarts.

## Further Notes

- Canonical vocabulary: [GLOSSARY.md](../../GLOSSARY.md).
- Keep all pure state transitions, job snapshot models, busy-shoot predicates, and HUD dismissal logic in `UiSession` so headless unit tests exercise every rule deterministically without `egui` or threads.
- Shipping these backwards-compatible user-facing features warrants a **MINOR** Semantic Versioning bump per `AGENTS.md`.
