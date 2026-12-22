# 01: Core mounted Ingest with dry-run Ingest Plan

**What to build:** Deliver the end-to-end tracer bullet for **Ingest** from a mounted **Ingest Source** (SD card with `DCIM/` or any local folder) into date-only **Shoots** (`<root>/<YYYY>/<YYYY-MM-DD>/`) under a target **Library Root**. Introduce the read-only **Ingest Source** abstraction seam (per ADR-0002), per-subfolder RAW+JPEG pairing, `ingest_default` configuration on **Library Roots** (overridable per **Ingest** among online roots), EXIF camera wall-clock date grouping (`NaiveDateTime` with flagged `mtime` fallback), a dry-run **Ingest Plan** preview before copying, atomic verified copies, and GUI entry via `iv ingest [path]` or `:ingest <path>`.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] `iv ingest [path]` and `:ingest <path>` open the **Ingest** view for any mounted camera card or local folder without modifying, renaming, deleting, or writing `.iv.json` on the **Ingest Source**.
- [ ] Scanning follows standard DCF subfolders (`DCIM/100xxxxx/`) and pairs RAW+JPEG strictly within the same source subfolder so counter rollovers across subfolders never mis-pair.
- [ ] Target **Library Root** defaults to the configured `ingest_default` root (if online) and can be switched among online **Library Roots** before execution.
- [ ] Photos group into `<root>/<YYYY>/<YYYY-MM-DD>/` using EXIF camera wall-clock timestamps (`NaiveDateTime`), falling back to file modification time (`mtime`) when EXIF capture time is missing and flagging the fallback in the **Ingest Plan**.
- [ ] Original camera filenames are preserved by default; rare content-different filename collisions inside a target **Shoot** auto-suffix both files of a pair (`_2`, etc.) and appear explicitly in the **Ingest Plan**.
- [ ] Only supported photo formats (JPEG + RAW) are copied; when un-copied video files (e.g., `.MP4`, `.MOV`) are detected on the **Ingest Source**, a prominent warning banner with the video count is shown.
- [ ] Executing shows a dry-run **Ingest Plan** (target **Shoots**, **Slot** destinations, counts, free-space check, `mtime` fallbacks, filename disambiguations, and video warnings) before copying atomically via temp files with post-copy size verification.
- [ ] Unit and integration tests cover source scanning, per-subfolder pairing, planning, collision disambiguation, video detection, and atomic execution, and `just verify` passes.
