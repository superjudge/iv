# 02: Unlimited FIFO Ingest queueing, dry-run reservations, and immediate batch hand-off

**What to build:** Enable unlimited FIFO queueing of **Ingest** batches while keeping dry-run plans exact and eliminating the post-100% stall. Extend `plan_ingest` (`src/ingest/plan.rs`) to reserve planned destination filenames per target **Shoot** and planned byte totals per target **Library Root** from all running and queued **Ingest** plans. Update `UiSession` (`src/ui/session.rs`) so confirming a batch immediately hides/locks its photos, clears batch selection, resets the **Named Shoot** slug back to `By Date` (preserving Grid/Loupe mode), and lets the user immediately browse and queue the next batch—while adopting copy completion immediately at 100% and enqueuing post-ingest **Offline Cache** preview generation as a separate background job.

**Blocked by:** 01: Unified BackgroundJobs runner and per-photo Offline Cache progress

**Status:** ready-for-agent

- [ ] `plan_ingest` (`src/ingest/plan.rs`) accepts prior reserved destination filenames (per target **Shoot** directory) and reserved byte totals (per target **Library Root**) from in-flight + queued **Ingest** batches, producing exact `_2` disambiguations and accurate free-space checks across overlapping queued batches.
- [ ] Confirming an **Ingest** batch in `UiSession` enqueues it immediately onto `BackgroundJobs` without blocking further selection, culling, editing, or planning of remaining photos.
- [ ] Queued and running **Ingest** items are immediately hidden from the default un-ingested view; when `Show handled` is enabled, they render locked with `"Ingesting…"` / `"Queued…"` status and reject marks, edits, and selection.
- [ ] Enqueuing a batch immediately clears `selected_keys` / range selection and resets the **Named Shoot** slug back to `By Date` while preserving current Grid/Loupe view mode.
- [ ] Cancelling a queued **Ingest** batch (or encountering per-item copy failures on completion) restores those items back to the un-ingested view cleanly.
- [ ] Completing an **Ingest** copy adopts the `IngestSummary` immediately at 100% (no synchronous `cache_shoot_previews` call in the ingest worker) and automatically enqueues a separate, cancellable post-ingest **Offline Cache** job for touched **Shoots**.
- [ ] Unit tests in `src/ingest/plan.rs` and `src/ui/session.rs` cover cross-batch filename/space reservations, immediate hide/lock, slug reset, queue cancellation restoration, partial-error restoration, and immediate ingest-to-cache hand-off; `just verify` passes.
