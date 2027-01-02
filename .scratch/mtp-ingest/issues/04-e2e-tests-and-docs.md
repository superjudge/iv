# 04: End-to-End MTP Tests and README Documentation

Status: ready-for-agent

## Scope

- Add `headless_iv_app_mtp_ingest_dual_storage_gvfs_retry_previews_exif_and_fifo_copy` in `tests/end_to_end_ingest.rs` simulating a Ricoh GR IV Monochrome (Internal Memory + microSD, `.JPG` + `.DNG`, passive `[MTP]` detect, GVFS `EBUSY` + retry, zero-download scan, previews + lazy EXIF, storage switch discard guard, undo/redo, FIFO copy reusing cached preview, re-insert dedup).
- Update `README.md` to document MTP camera ingest (`iv ingest mtp`, `:ingest mtp`, `[MTP]` badge, multi-storage switcher, **Release GVFS & Retry**).

## Verification

- `just fmt && just verify` passes.
