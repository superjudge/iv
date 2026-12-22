# Ingest, Offline Cache & Multi-Drive Library

Status: needs-triage

## Problem Statement

Today `iv` handles fast keyboard culling, lightweight editing, and export inside a single **Shoot**, while relying on external tools such as Rapid Photo Downloader to copy photos off camera media onto local disk. Expanding `iv` into one cohesive local photo-lifecycle tool (**Ingest** → Cull & Light Edit → Multi-drive Library) eliminates duplicating the triage pass—allowing users to cull and check exposure *before* files ever land on disk—and lets disconnected external **Library Roots** remain visually browsable without turning `iv` into a heavy, database-backed DAM.

Per [ADR-0001](../../docs/adr/0001-filesystem-as-truth-disposable-caches.md) and [ADR-0002](../../docs/adr/0002-mounted-storage-first-ingest.md), restraint remains a core invariant: the filesystem plus per-**Shoot** `.iv.json` stays the sole source of truth, caches are strictly disposable and rebuildable, and v1 **Ingest** targets mounted storage behind a source abstraction seam.

## Solution & Phasing

Design the shared domain model once and deliver it in two independently shippable phases:

- **Phase 1: Ingest** — Read-only mounted **Ingest Source** discovery, optional pre-ingest culling and JPEG preview edits, batch selection for **Named Shoots**, dry-run **Ingest Plan**, atomic verified copies, and duplicate/skipped fingerprinting.
- **Phase 2: Offline Cache & Collapsible Sidebar Tree** — Read-only visual browsing of disconnected **Library Roots** via cached ~1024 px unedited WebP previews with GPU-rendered edits, on-demand drive caching, stale-entry pruning, and a collapsible directory tree with quick shoot jump in the sidebar.

Throughout both phases:

- **Mode** remains strictly the input state (`Normal`, `Crop`, `Command`).
- Culling and Editing remain unified inside a **Shoot** (no separate Edit screen).
- Pre-ingest culling reuses `iv`'s exact four-state mark/**Slot** model (`Unhandled` → `root`, `Keep` → `selected/`, `Reject` → `rejected/`, `Trash` → skipped during **Ingest**).

## Phase 1: Ingest

### Entry Points & Source Detection

- **GUI-first workflow** entered via three paths:
  1. An auto-detected **Sources** section in the sidebar that scans mounted filesystems for `DCIM/` on startup and on manual refresh (`r`), implemented in pure Rust (e.g., `/proc/mounts`, no udev or D-Bus daemons).
  2. `:ingest <path>` in `Command` **Mode**, working for any folder, card, or mount point.
  3. `iv ingest [path]` from the CLI, launching the GUI directly into **Ingest**.

### Ingest Source Seam & Read-Only Invariant

- v1 supports mounted filesystems (SD card readers / DCF `DCIM/100xxxxx/`, cameras in USB Mass Storage mode, or any local folder) behind an **Ingest Source** abstraction seam so a future `libgphoto2` PTP/MTP backend can plug in cleanly.
- The **Ingest Source** is **strictly read-only**: `iv` never moves, renames, deletes, or writes `.iv.json` on the source media.
- Pair RAW+JPEG strictly within the same source subfolder (e.g., `DCIM/100_FUJI` separately from `DCIM/101_FUJI`) to prevent cross-rollover counter mis-pairing.

### Destination Layout & Target Library Root

- **Unified year layout** (no parallel `jobs/` + `catalogue/` subtrees):
  - Date-only **Shoot**: `<root>/<YYYY>/<YYYY-MM-DD>/`
  - **Named Shoot**: `<root>/<YYYY>/<YYYY-MM-DD>-<slug>/`
- Keep `[[library_roots]]` in `config.toml` keyed by mount path. Add an optional `ingest_default = true` flag; the target **Library Root** is overridable per **Ingest** among currently online **Library Roots**.
- Existing shoot discovery stays layout-agnostic—this layout governs only what **Ingest** creates.

### Batch-Ingest & Named Shoot Workflow

- **Simple default:** Executing with nothing selected ingests all remaining un-ingested photos grouped by EXIF camera wall-clock capture date (`NaiveDateTime`, no timezone conversion). When EXIF capture time is missing, fall back to the file's modification time (`mtime`) and flag the fallback in the **Ingest Plan**.
- **Mixed-day & multi-day workflow:** Keyboard range/toggle selection (in grid or single view) lets the user select a subset of photos, optionally cull/edit them, and execute *that selection* either by date or as a **Named Shoot** anchored on the batch's earliest capture date.
- Successfully copied (and `Trash`-skipped) items drop out of the un-ingested view, leaving the remainder ready for subsequent batches or to stay on the card.
- Ingesting additional frames into an existing **Named Shoot** merges cleanly into the existing directory.

### Pre-Ingest Culling & Preview Edits

- Four-state marks during **Ingest**:
  - `Keep` → copied to `selected/`
  - `Unhandled` → copied to `root`
  - `Reject` → copied to `rejected/`
  - `Trash` → **skipped** (not copied to disk; remains untouched on the read-only source)
- Supports `iv`'s full JPEG preview edits (exposure, black/white point, crop, rotate) rendered live on the GPU via `photo.wgsl` so users can evaluate exposure and framing before deciding whether to keep a photo.
- On execute, write or merge destination `.iv.json` lazily **only** if at least one copied photo in that target **Shoot** has non-default edits; otherwise filesystem **Slots** alone carry the cull cleanly.
- Edits made on `Trash`-skipped photos are discarded.
- Leaving the **Ingest** view or closing `iv` with un-executed marks or edits displays a simple confirm-before-discard prompt.

### Filenames & Collisions

- Preserve original camera filenames by default (e.g., `DSCF1234.JPG` / `DSCF1234.RAF`).
- Resolve rare content-different filename collisions inside a target **Shoot** by auto-suffixing (`_2`, etc.) both files of a RAW+JPEG pair and highlighting every disambiguation explicitly in the **Ingest Plan**.

### Re-Insert & Duplicate / Skipped Tracking

- Maintain a disposable local ingest log under `~/.cache/iv/` keyed by a fast content fingerprint (file size + EXIF capture time + partial header hash).
- When a previously used, unformatted **Ingest Source** is re-inserted, hide previously ingested *and* `Trash`-skipped photos by default, with a filter toggle to reveal them.
- As a safety net if the cache is cleared, also verify existence across all four **Slots** of the target **Shoot** on disk before planning a copy.

### Non-Photo Media

- v1 copies supported photo formats (JPEG + RAW) only.
- Display a prominent warning banner with a file count whenever un-copied video files (e.g., `.MP4`, `.MOV`) are detected on the **Ingest Source**, so users do not format a card assuming video clips were copied.

### Dry-Run Ingest Plan & Safe Execution

- Mirror **Shoot Plan** with a Plan → Confirm → Execute flow.
- Before copying, the **Ingest Plan** shows target **Shoots**, **Slot** destinations, per-slot/skipped counts, destination free-space check, `mtime` fallback notes, `_2` filename disambiguations, and un-copied video warnings.
- Execute copies atomically via temporary files with post-copy size verification before renaming into place.

## Phase 2: Offline Cache & Collapsible Sidebar Tree

### Read-Only Offline Visual Browsing

- Opening a **Shoot** on a disconnected **Library Root** reuses `iv`'s existing grid and single-photo views backed by the **Offline Cache**.
- Supports all **Filters** (`All`, `Unhandled`, `Kept`, `Rejected`, `Trash`) and shows a clear indicator naming the disconnected **Library Root** to connect for full-resolution viewing, editing, or export.
- Strictly read-only while offline—no marks, edits, or exports can be mutated.

### Preview Format & Live GPU Edits

- Store one ~1024 px unedited WebP preview per photo under `~/.cache/iv/` (generated from the embedded JPEG preview for RAW-only photos), alongside cached `EditParams`, `Mark`, and `ExifSummary`.
- Apply cached `EditParams` live on the GPU shader when browsing offline so online edit tweaks never require re-encoding cached previews.

### Cache Population & Retention

- **Passive population:** Update cached previews automatically during **Ingest** and when opening/browsing an online **Shoot**.
- **Explicit on-demand indexing:** Provide a `:cache-drive` command (and sidebar trigger) to background-index all uncached **Shoots** on a connected **Library Root**. Do not auto-crawl newly connected drives at startup.
- **Retention:** Do **not** LRU-evict disconnected **Library Roots**. Instead, auto-prune entries for deleted photos/shoots whenever their **Library Root** is online, and expose an explicit `:cache-prune` command.

### Collapsible Sidebar Tree & Shoot Navigation

- Replace the flat list of `rel_path` rows under each **Library Root** with a collapsible directory tree:
  - Top level: each configured **Library Root**.
  - Intermediate levels: grouping directories derived from each shoot's `rel_path` (e.g., `2020/`, `2021/`, `2026/`).
  - Leaf nodes: **Shoots**, displaying `<unhandled> / <kept>` counts as today.
- **Initial expand state:** Online **Library Roots** start expanded one level; `[offline]` **Library Roots** start collapsed and dimmed, yet remain expandable.
- **Offline leaf access:** Clicking or pressing `Enter` on an offline **Shoot** opens it read-only from the **Offline Cache**. If no cached previews exist for that **Shoot**, display a clear notice naming the **Library Root** to connect and suggesting `:cache-drive`.
- **Vi navigation:**
  - `j` / `k` moves across visible tree rows.
  - `Enter` or `l` expands a collapsed node or opens a leaf **Shoot** (`Enter` hides the sidebar, `l` keeps it open, matching existing behavior).
  - `h` collapses an expanded node or jumps to its parent node.
- Include a quick fuzzy filter/jump over **Shoot** paths, dates, and names.

## Out of Scope

- Direct USB PTP/MTP camera access via `libgphoto2` in v1 (deferred behind the **Ingest Source** seam).
- Non-interactive headless CLI batch **Ingest** in v1.
- Copying, transcoding, or playing video files in v1.
- Cross-shoot photo search (by lens, ISO, EXIF, or tags) and virtual albums.
- Offline culling/editing or queued offline mutations reconciled on reconnect.
- Persistent cross-restart pre-ingest draft sessions in v1.

## Further Notes

- Canonical vocabulary: [GLOSSARY.md](../../GLOSSARY.md).
- Architectural decisions: [ADR-0001: Filesystem as truth with disposable caches](../../docs/adr/0001-filesystem-as-truth-disposable-caches.md) and [ADR-0002: Mounted-storage-first Ingest behind a source seam](../../docs/adr/0002-mounted-storage-first-ingest.md).
- Keep pure modal, selection, planning, and tree-navigation state transitions inside `UiSession` rather than inline in `egui` rendering code.
- Shipping these backwards-compatible user-facing features will warrant a **MINOR** Semantic Versioning bump per `AGENTS.md`.
