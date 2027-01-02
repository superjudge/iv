# 01: Pure-Rust MTP Backend, Passive Detection, and Serialized Worker

Status: ready-for-agent

## Scope

- Add `mtp-rs` (and minimal USB/async glue as required by `mtp-rs`'s manifest) to `Cargo.toml`.
- Add `pub mod mtp;` in `src/ingest/mod.rs` with:
  - URI helpers (`MTP_URI_SCHEME`, `is_mtp_source_path`, `format_mtp_uri`, `parse_mtp_device_key`).
  - Data types (`MtpDeviceDescriptor`, `MtpStorageInfo`, `MtpObjectMeta`, `MtpOpenError`).
  - `MtpBackend` & `MtpSession` traits (`RealMtpBackend` via `mtp-rs`/`nusb`, plus `MockMtpBackend` for deterministic tests).
  - Pure parsers `parse_gio_mtp_mounts` and `parse_mtp_datetime`.
  - Serialized priority-queued `MtpHost` worker thread (Control > Interactive > CopyFile > Prefetch), disposable temp preview cache (cleaned on drop/switch), zero-download metadata fingerprinting, and `MtpIngestSource` implementing `IngestSource`.
- Extend `IngestFileRef` (`mtp_handle: Option<u32>`), `IngestScan` (`mtp_storages`, `active_mtp_storage_id`), and `DetectedIngestSource` (`kind: IngestSourceKind`).
- Add unit tests in `src/ingest/mtp.rs`.

## Verification

- `just fmt && just verify` passes.
