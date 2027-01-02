# Native MTP/PTP Ingest

Status: approved

## Overview

Add native, pure-Rust MTP/PTP **Ingest** support so cameras with internal memory or MTP-only USB modes (especially the **Ricoh GR IV Monochrome** with Internal Memory + microSD) and general MTP/PTP cameras/phones work directly in `iv` alongside mounted SD card readers, while staying strictly read-only on the camera.

## Decisions

### Q1: Transport Backend
- Use pure-Rust `mtp-rs` (built on `nusb`, MIT/Apache-2.0, zero C/FFI deps) behind an internal `MtpBackend` / `MtpSession` trait seam (`RealMtpBackend` + `MockMtpBackend` for deterministic tests).

### Q2: Passive USB Detection & Multi-Storage Devices
- Enumerate USB MTP/PTP devices **passively** from USB descriptors only (never claiming the USB interface during background scans).
- Display detected devices under `INGEST SOURCES` in the sidebar with an `[MTP]` badge.
- Open the MTP session only when the user selects the device; render storage switcher pills in the **Ingest** header when multiple storages exist (e.g., Internal Memory + microSD).

### Q3: Linux Desktop USB Contention (`EBUSY` / GVFS)
- Never silently unmount during background scans.
- When explicitly opening a device fails with `EBUSY` and `gio mount -l` reports conflicting `mtp://` or `gphoto2://` mounts, show a warning banner with a one-click **"Release GVFS & Retry"** button (`gio mount -u <uri>`) plus a general **Retry** button.

### Q4: Pre-Ingest Browsing, Thumbnails & Full Previews
- Full **Ingest** parity: grid view, single-photo view, zoom, histogram, pre-ingest **Marks** & edits, batch selection, **Named Shoots**, FIFO queuing, and undo/redo.
- **Scan:** fast `GetObjectInfo` metadata scan only (no image downloads), pairing `.JPG` + `.DNG`/RAW strictly within each subfolder (`DCIM/100RICOH`, etc.).
- **Grid thumbnails:** on-demand PTP `GetThumb` through the single serialized MTP worker, caching locally and feeding `DecodeCache`.
- **Full previews:** on-demand download of the active photo's JPEG (or RAW for RAW-only) into a disposable temp cache feeding existing `DecodeCache` / `wgpu` unchanged, with `[i-1 .. i+1]` prefetching paused while copy batches run.

### Q5: Re-Insert Deduplication Fingerprint
- Use zero-download metadata fingerprints (`sha256("mtp|<serial_or_model>|<storage>|<rel_dir>/<file_name>|<size_bytes>|<capture_time>")`) in the existing disposable ingest history log so reconnecting a camera hides already-copied and `Trash`-skipped photos instantaneously.

### Q6: Strictly Read-Only on Camera
- Never issue `DeleteObject` or any write operation on the camera.

### Q7: CLI & `:ingest` Entry Points
- Support sidebar click plus `iv ingest mtp` / `:ingest mtp` shorthand (opens the first connected MTP device).

### Q8: Multi-Storage Switching & Scope
- Switching storage pills with un-executed pre-ingest **Marks** or edits triggers `PendingIngestDiscard::SwitchMtpStorage` and clears `ingest_history`.
- Auto-select the first storage containing `DCIM/` (falling back to the first storage); scan `DCIM/` if present, otherwise the storage root.

### Q9: USB Transfer Priority
- Single serialized `MtpHost` worker thread owns the active USB session with 4 priority tiers:
  1. `Control` (open, switch storage, scan, release GVFS, close)
  2. `Interactive` (active-photo full preview & visible grid thumbnails; interleaves cleanly at file boundaries while copying)
  3. `CopyFile` (FIFO copy batches; reuses cached preview file when exact size matches, else streams `GetObject` atomically with no-overwrite semantics)
  4. `Prefetch` (`[i-1 .. i+1]` background preview prefetch; paused while a copy batch is active)

### Q10: Lazy EXIF Hydration
- Use `GetObjectInfo` capture timestamps for instant scan sorting and `YYYY/YYYY-MM-DD` **Ingest Plan** grouping.
- Once a photo's preview file is cached locally, read its full EXIF header and hydrate the **UI Session** item with zero extra USB round trips.
