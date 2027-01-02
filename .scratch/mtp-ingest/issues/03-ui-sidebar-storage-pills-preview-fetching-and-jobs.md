# 03: UI Host Wiring, Storage Switcher, Previews, GVFS Retry, and Shared Worker

Status: ready-for-agent

## Scope

- Share `Arc<MtpHost>` between `IvApp` (`src/ui/mod.rs`) and `RealJobExecutor` (`src/ui/jobs.rs`); inject `MockMtpBackend` via helper for headless tests.
- Combine passive MTP USB devices with mounted sources in `start_source_scan()`, and display `[MTP]` badges in `src/ui/sidebar.rs`.
- Support `iv ingest mtp` / `:ingest mtp` shorthand in `start_ingest_open`.
- Handle `SessionCommand::ScanMtpStorage` and `SessionCommand::ReleaseGvfsAndRetryIngest`.
- Wire on-demand `GetThumb` grid thumbnails (`src/ui/grid.rs`), active-photo `FetchFull` + paused-during-copy `[i-1 .. i+1]` prefetch, and lazy EXIF hydration.
- Render multi-storage switcher pills and GVFS busy/retry banner in `src/ui/ingest_view.rs`.

## Verification

- `just fmt && just verify` passes.
