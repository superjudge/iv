# 03: Non-blocking navigation, harmonized Shoot :execute, greyed-out busy Shoots, and quit guards

**What to build:** Harmonize **Shoot** `:execute` and **Ingest** into one non-blocking navigation model across `UiSession` (`src/ui/session.rs`), `IvApp` (`src/ui/mod.rs`), and the sidebar (`src/ui/sidebar.rs`). Allow switching freely away from **Ingest** or an executing **Shoot**, render busy target **Shoots** greyed out with `ingesting…` / `executing…` badges in the sidebar and fuzzy jump, and enforce safe quit semantics for disposable cache jobs vs write jobs.

**Blocked by:** 01: Unified BackgroundJobs runner and per-photo Offline Cache progress, 02: Unlimited FIFO Ingest queueing, dry-run reservations, and immediate batch hand-off

**Status:** ready-for-agent

- [ ] `UiSession` derives a busy-**Shoot** map (`shoot_root -> BusyShootKind::{Ingesting, Executing}`) from all active and queued write jobs.
- [ ] Leaving the **Ingest** view (`Close`, `Ctrl+W`, or opening another **Shoot** in the sidebar) is always allowed while **Ingest** copies run or wait in the queue; the discard confirmation prompt checks only remaining (un-queued) photos for unexecuted marks/edits.
- [ ] Kicking off **Shoot** `:execute` enqueues it on `BackgroundJobs` without blocking navigation to other **Shoots** or **Ingest**, and allows queuing `:execute` on another **Shoot** while the first runs; if the user stays on the executing **Shoot**, marks/edits remain locked read-only until completion.
- [ ] When a **Shoot** `:execute` completes, the library sidebar refreshes; if that **Shoot** is still open, `UiSession` adopts the updated `Shoot` seamlessly, and if the user navigated elsewhere, their active view is undisturbed.
- [ ] In the sidebar tree and fuzzy jump (`src/ui/sidebar.rs`), busy **Shoots** render greyed out with a subtle `ingesting…` or `executing…` tag and refuse activation with a non-blocking status notice instead of blocking.
- [ ] Quitting `iv` (`:q` or window close) silently cancels disposable **Offline Cache** / `:cache-drive` jobs and exits immediately if no write jobs are active/queued; if any **Ingest** or `:execute` job is running or queued, quit is blocked with a clear notice until writes complete.
- [ ] Unit and headless tests cover non-blocking switching during **Ingest** and `:execute`, busy-**Shoot** sidebar rendering/refusal, discard prompt scoping, active-vs-background `:execute` adoption, and quit guards; `just verify` passes.
