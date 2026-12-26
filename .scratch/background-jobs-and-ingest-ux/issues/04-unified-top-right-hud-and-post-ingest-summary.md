# 04: Unified top-right floating HUD and context-aware post-ingest summary

**What to build:** Replace `show_execute_toast` (`src/ui/overlays.rs`), the inline **Ingest** progress bar and summary banner (`src/ui/ingest_view.rs`), and status-bar `:cache-drive` progress with one unified, stacked **top-right floating HUD** covering all four explicit background jobs (**Ingest**, **Shoot** `:execute`, post-ingest **Offline Cache**, and `:cache-drive`), complete with context-aware **Ingest** summary actions (`"Continue browsing"`, `"Open <shoot>"`, `"Show handled"`, `"Close Ingest"`), cancel buttons, auto-fading clean cache completions, and end-to-end tests.

**Blocked by:** 02: Unlimited FIFO Ingest queueing, dry-run reservations, and immediate batch hand-off, 03: Non-blocking navigation, harmonized Shoot :execute, greyed-out busy Shoots, and quit guards

**Status:** ready-for-agent

- [ ] Unified top-right floating HUD renders active job progress (`stage`, `done/total` progress bar), queued jobs, cancel buttons (for running/queued cache jobs and queued write jobs), and stacked completion summary cards—replacing `show_execute_toast` and the inline **Ingest** progress/summary UI.
- [ ] Immediately when **Ingest** copying reaches 100%, its completion summary card appears in the HUD while the auto-queued **Offline Cache** job appears underneath with live per-photo progress and a `Cancel` button.
- [ ] Clean **Offline Cache** / `:cache-drive` completion cards auto-fade after ~4 seconds via deterministic `UiSession::tick(now)` (errors stay visible until dismissed).
- [ ] **Ingest** and **Shoot** `:execute` completion cards remain stacked until dismissed (`×`, `Esc`, `"Continue browsing"`, or starting a new selection/mark in **Ingest**), with a `"Dismiss all"` button whenever more than one summary card is open.
- [ ] **Ingest** completion cards show context-aware actions:
  - In **Ingest** view with remaining un-ingested photos: counts/errors, `"Open <shoot>"`, `"Continue browsing (N remaining)"`, `×` / `Esc`.
  - In **Ingest** view with 0 remaining: counts/errors, `"Open <shoot>"`, `"Show handled"`, `"Close Ingest"`, `×` / `Esc`.
  - Outside **Ingest** view: counts/errors, `"Open <shoot>"`, `×` / `Esc`.
- [ ] End-to-end headless tests in `tests/end_to_end_ingest.rs` and `tests/end_to_end_shoot.rs` cover multi-batch FIFO **Ingest** queueing, immediate post-copy summary + background **Offline Cache** hand-off, `"Continue browsing"`, non-blocking `:execute` switching, busy-**Shoot** refusal, and HUD dismissal; `docs/BACKLOG.md` retires the two completed backlog items; `just verify` passes.
