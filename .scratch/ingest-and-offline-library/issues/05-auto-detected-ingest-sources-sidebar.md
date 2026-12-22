# 05: Auto-detected Ingest Sources in sidebar

**What to build:** Detect mounted camera cards and removable storage containing `DCIM/` in pure Rust on startup and manual refresh, surfacing them in a **Sources** section of the sidebar for direct keyboard or mouse entry into **Ingest**.

**Blocked by:** 01: Core mounted Ingest with dry-run Ingest Plan

**Status:** done

- [x] On startup and on manual sidebar refresh (`r`), `iv` scans mounted filesystems in pure Rust (no udev, D-Bus, or C library dependencies) and detects mounted volumes containing a `DCIM/` directory.
- [x] Detected **Ingest Sources** appear in a dedicated **Sources** section of the sidebar with clear labels and photo presence, navigable by keyboard and mouse.
- [x] Activating a detected **Ingest Source** opens it in the **Ingest** view using the same read-only source seam as `:ingest <path>`.
- [x] Disconnecting a card and refreshing removes it cleanly without panicking or leaving stale interactive entries.
- [x] Tests verify pure-Rust mount-table filtering, `DCIM/` detection, and sidebar selection/activation, and `just verify` passes.
