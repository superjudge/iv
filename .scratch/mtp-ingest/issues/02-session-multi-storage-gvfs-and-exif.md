# 02: UI Session Multi-Storage, GVFS Busy/Retry, and Lazy Ingest EXIF

Status: ready-for-agent

## Scope

- Extend `PendingIngestDiscard` with `SwitchMtpStorage(u32)`.
- Extend `IngestSessionState` with `is_mtp`, `mtp_storages`, `active_mtp_storage_id`, `scan_busy`, and `scan_busy_gvfs_uris`.
- Add `WidgetEvent::IngestSelectMtpStorage(u32)` and `WidgetEvent::IngestReleaseGvfsAndRetry`.
- Add `SessionCommand::ScanMtpStorage` and `SessionCommand::ReleaseGvfsAndRetryIngest`.
- Add `UiSession::apply_ingest_exif` and `adopt_ingest_scan_busy` (or structured scan error) in `src/ui/session/ingest.rs`.
- Guard MTP storage switching with `PendingIngestDiscard::SwitchMtpStorage` and clear `ingest_history` on switch.
- Add unit tests in `src/ui/session/tests.rs`.

## Verification

- `just fmt && just verify` passes.
