# Mounted-storage-first Ingest behind a source seam

v1 **Ingest** reads only from mounted filesystems (SD card readers, cameras in USB Mass Storage mode, or any local folder) behind an **Ingest Source** abstraction seam, deferring direct USB PTP/MTP camera access to a later phase.

## Considered Options

- **Linking C `libgphoto2` via Rust FFI from day one (as Rapid Photo Downloader does):** Rejected for v1 because it adds a native C build and runtime dependency to `iv`'s pure-Rust binary and requires handling exclusive-lock contention against Linux desktop GVFS auto-mounters.

## Consequences

- Cameras that only speak PTP/MTP require a card reader (or USB Mass Storage mode) until a future `libgphoto2` backend implements the **Ingest Source** seam.
