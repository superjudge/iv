# 01: Unified BackgroundJobs runner and per-photo Offline Cache progress

**What to build:** Extract worker-thread management out of `IvApp` (`src/ui/mod.rs`) into a dedicated `BackgroundJobs` runner module (`src/ui/jobs.rs`) supporting all four explicit long-running jobs (**Ingest** copying, **Shoot** `:execute`, post-ingest **Offline Cache** shoot caching, and `:cache-drive`), and add real per-photo progress reporting to `cache_shoot_previews` (`src/shoot/offline_cache.rs`). Schedule jobs through a single prioritized FIFO queue where write jobs (**Ingest**, `:execute`) run sequentially ahead of **Offline Cache** jobs, coalesce duplicate queued **Offline Cache** requests for the same **Shoot**, support cancellation of queued jobs and running cache jobs, and cascade-cancel dependent queued **Ingest** jobs on fatal storage errors.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] `cache_shoot_previews` (`src/shoot/offline_cache.rs`) accepts an optional progress callback/channel reporting `(completed_photos, total_photos, stage)` as each photo preview is checked or generated, while preserving existing callers and cancellation semantics.
- [ ] New `src/ui/jobs.rs` (`BackgroundJobs`) owns the background worker thread, prioritized FIFO queue (writes before cache), `JobId`, active/queued job snapshots, cancellation tokens, progress forwarding with `egui::Context::request_repaint()`, and non-blocking `poll()` returning typed job events.
- [ ] Duplicate queued post-ingest **Offline Cache** requests targeting the same `shoot_root` coalesce into a single cache job instead of running redundantly.
- [ ] Queued jobs (not yet started) and running **Offline Cache** / `:cache-drive` jobs can be cancelled by `JobId`, emitting a clean cancelled event without panics or leaked threads.
- [ ] If a running **Ingest** job fails with a fatal storage error (source card disconnected or destination root full/unavailable), remaining queued **Ingest** jobs sharing that source or target root are automatically cancelled and reported.
- [ ] Passive single-shoot caching on open (`start_passive_offline_cache`) remains separate and silent.
- [ ] Unit tests cover priority ordering (writes ahead of cache), FIFO write order, per-**Shoot** cache coalescing, queued & running cache cancellation, fatal-storage-error cascade cancellation, and per-photo `cache_shoot_previews` progress; `just verify` passes.
