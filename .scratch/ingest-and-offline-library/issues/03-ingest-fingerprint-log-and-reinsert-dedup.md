# 03: Disposable ingest fingerprint log and re-insert duplicate tracking

**What to build:** Track copied and `Trash`-skipped photos in a disposable local ingest log keyed by a fast content fingerprint so re-inserting an unformatted **Ingest Source** hides already-handled photos by default (with a reveal toggle), backed up by on-disk four-**Slot** verification if the cache is cleared.

**Blocked by:** 02: Pre-ingest culling, JPEG preview edits, and lazy manifest write

**Status:** ready-for-agent

- [ ] After **Ingest** execution, copied photos and explicitly `Trash`-skipped photos are recorded in a disposable local ingest log under the user cache directory keyed by a fast content fingerprint (file size + EXIF capture time + partial header hash).
- [ ] Re-opening an unformatted **Ingest Source** hides previously ingested and `Trash`-skipped photos by default, while a filter toggle reveals them so a user can re-ingest a previously skipped photo if desired.
- [ ] Wiping the local cache never causes duplicate copies or silent overwrites: planning also inspects all four **Slots** (`root`, `selected/`, `rejected/`, `trash/`) of each target **Shoot** on disk, skipping identical files and disambiguating genuinely different files cleanly.
- [ ] Tests cover re-insertion with mixed `Keep`/`Reject`/`Trash`/`Unhandled` history, camera filename counter rollover with distinct content, reveal toggle, and cleared-cache on-disk fallback, and `just verify` passes.
