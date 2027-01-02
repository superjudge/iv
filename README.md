# `iv`

`iv` is a minimalist, opinionated, keyboard-first desktop application for rapid photo culling and light non-destructive finishing. Built in Rust with `eframe`/`egui` and a custom `wgpu` shader, it is designed to get you from a camera card or import folder to a clean set of publish-ready exports without falling into the rabbit hole of heavy RAW editors.

---

## Philosophy & Workflow

`iv` treats **restraint as a feature**. If you shoot for in-camera looks (such as Fujifilm film simulations or Ricoh GR monochrome JPEGs), opening a full RAW developer slows down culling and stalls photos unpublished.

Instead, `iv` separates **fast non-destructive triage** from **filesystem changes**:

1. **Ingest or open a Shoot:** Copy photos off a camera card with `iv ingest` (with optional pre-ingest culling/edits, batch selection, and **Named Shoots**), open a single **Shoot** folder directly (`iv <folder>`), or launch library mode (`iv`).
2. **Browse, cull & create Variants:** Stage **Marks** (`keep`, `reject`, `trash`, or unmarked) with full in-memory **Undo/Redo** (`u` / `C-r` / `C-z` / `C-S-z`). For JPEGs, optionally create multiple independent edit **Variants** (`_01`, `_02`, …) from the same **Primary** photo.
3. **Light finishing only:** Apply non-destructive 90° rotation, horizon straighten (`±15°`), crop (free or aspect presets), exposure (`±6.0 EV`), and black/white levels (`0..255`, auto-levels, previewed with an interactive RGB+Luminance histogram)—all rendered in real time via a WGSL shader matching the CPU export pipeline.
4. **Staged in `.iv.json` & executed in the background:** Marks, edits, variants, and export fingerprints auto-save to a single hidden `.iv.json` manifest (never written during read-only browsing). Running **`:execute`** (`<leader>x` / `:w`) runs non-blockingly in the background, moving originals (plus paired RAW files and companion sidecars such as `.xmp`/`.gcd`/`.pp3`/`.arp`/`.dop`) into physical **Slots** (`selected/`, `rejected/`, `trash/`) and rendering resized JPEG/WebP exports into `exported/<preset>/` with clean standard EXIF (`Orientation = 1`, GPS stripped by default via `strip_gps = true`). Re-running `:execute` later cleanly reconciles moves, stale exports, and re-exports.

```text
2026-12-13/
  IMG_0001.JPG        # Unmarked / undecided photos stay in the Shoot root Slot
  IMG_0001.RAF        # Paired RAW stays alongside its JPEG
  IMG_0001.RAF.xmp    # Companion sidecars (.xmp/.gcd/.pp3/.arp/.dop) travel with the photo
  .iv.json            # Single hidden Shoot manifest (v2; only written when marked/edited)
  selected/           # Originals (+ paired RAW & sidecars) marked keep
  rejected/           # Originals (+ paired RAW & sidecars) marked reject
  trash/              # Originals (+ paired RAW & sidecars) marked trash
  delivered/          # Optional read-only external/co-photographer deliveries
    juliana/          # Subfolder browsed as a Read-Only Gallery
  exported/
    social/           # e.g. 2048px JPEG Q88 (plus IMG_0001_01.jpg for Variants)
    web/              # e.g. 2560px WebP Q88
    instagram/        # e.g. 2048px 1:1 framed JPEG Q88 (#F3F3F3 border)
```

---

## Core Features

- **Pure-Rust SIMD decoding & prefetch:** Uses `zune-jpeg` with bounded background decoding (`[i-2 .. i+3]` prefetch window, active-frame protection, and `768 MiB` cache budget) plus fast streaming EXIF header reads.
- **RAW+JPEG pairing, RAW-only culling & companion sidecar travel:** Paired RAW files and companion sidecars (`.xmp`, `.gcd`, `.pp3`, `.arp`, `.dop`, including darktable `_<digits>` variants) travel alongside the photo on `:execute`. RAW-only files (`.raf`, `.dng`, `.arw`, `.cr2`, `.cr3`, `.nef`, `.orf`, `.rw2`, `.pef`, `.srw`) are culled via their embedded JPEG previews.
- **Camera-card Ingest workflow:** Auto-detects mounted `DCIM/` sources, supports pre-ingest culling/edits, batch and range selection, date-based or **Named Shoots**, FIFO multi-batch queuing, and re-insert deduplication.
- **Multiple independent edit Variants:** Duplicate a JPEG's edits (`<leader>vd`) or create a fresh unedited copy (`<leader>vo`) exporting as `_01`, `_02`, …, while sharing the **Primary**'s source files, **Mark**, and physical **Slot**.
- **Read-Only Galleries:** Browse `delivered/` (co-photographer or third-party deliveries, including `delivered/`-only shoots) and `exported/` outputs directly alongside the active **Shoot** without risking accidental edits or moves.
- **Multi-drive library tree, fuzzy jump & Offline Cache:** Organize shoots across configured local/USB **Library Roots** in a hierarchical sidebar, jump instantly with `/`, and browse disconnected drives read-only with live GPU edits backed by cached WebP previews.
- **Non-blocking background jobs:** `:execute`, **Ingest** copies, and **Offline Cache** indexing run on a serialized background worker with a floating HUD for live progress, cancellation, and stacked summary cards.
- **Complete in-memory Undo/Redo:** Bounded 200-entry history per active **Shoot** or **Ingest** covering **Marks**, edits (with drag & `<500 ms` burst coalescing), and **Variant** create/delete across `u`, `C-r`, `C-z`, `C-S-z`, and `:undo [N]`/`:redo [N]`.
- **Unified Vim/Neovim command & keymap engine:** Every operation maps to a canonical `:` command with `Tab` completion, `[ux.keymap]` / `[ux.crop_keymap]` remapping (including `C-S-<key>` chords), and a dynamic `?` cheatsheet.

---

## Prerequisites

### Build & Toolchain
- **Rust toolchain supporting Edition 2024** (Rust **1.85+** and `cargo`).
- **GPU / Graphics driver** supporting **Vulkan**, **OpenGL** (Linux/Windows/macOS), **Metal** (macOS), or **DirectX 12** (Windows) via `wgpu`.

### Linux System Dependencies
All image codecs, EXIF parsing, and resizing use pure-Rust crates, so native system requirements are limited to windowing, keyboard, and GPU/display loaders:
- **Wayland:** `libwayland`, `libxkbcommon`
- **X11 (fallback):** `libx11`, `libxcb`, `libxcursor`, `libxi`, `libxrandr`
- **Graphics:** Mesa or vendor Vulkan/OpenGL drivers (e.g. `vulkan-icd-loader` + `mesa` / `vulkan-intel` / `vulkan-radeon`)

Example packages:
- **Arch Linux:** `sudo pacman -S rustup wayland libxkbcommon libx11 libxcb libxcursor libxi libxrandr vulkan-icd-loader`
- **Debian / Ubuntu:** `sudo apt install build-essential pkg-config libwayland-dev libxkbcommon-dev libx11-dev libxcb1-dev libxcursor-dev libxi-dev libxrandr-dev libvulkan1`
- **Fedora:** `sudo dnf install rust cargo wayland-devel libxkbcommon-devel libX11-devel libxcb-devel libXcursor-devel libXi-devel libXrandr-devel vulkan-loader`

*(Windows and macOS builds are supported through `eframe`/`wgpu` without additional system libraries beyond standard platform build tools.)*

---

## Building & Running

```bash
# Build optimized release binary (written to target/release/iv)
cargo build --release

# Run the test suite (unit, end-to-end shoot/ingest, and GPU/CPU shader parity tests)
cargo test

# Optional: install onto PATH (~/.cargo/bin/iv)
cargo install --path .

# Optional: install binary, icon, and desktop entry under ~/.local (requires `just`)
just install-local
just uninstall-local
```

### CLI Usage

```bash
# Open in library mode (shows configured Library Roots and detected ingest sources)
iv

# Open a Shoot folder directly (detaches from the terminal)
iv ~/Pictures/2026-12-13

# Open the Ingest view for a mounted camera card or local folder
iv ingest /run/media/$USER/FUJI_CARD

# Open the first connected USB/MTP camera (e.g. Ricoh GR IV Monochrome)
iv ingest mtp

# Open the Ingest view without a source path (pick an auto-detected card/camera in the UI)
iv ingest

# Stay attached to the terminal (useful for logging or debugging)
IV_LOG=debug iv -f ~/Pictures/2026-12-13

# Print version
iv --version
```

---

## User Guide

A **Shoot** is a directory of photos managed by `iv`. Its source files live in one of four physical **Slots**: the shoot root (unmarked), `selected/` (keep), `rejected/` (reject), and `trash/` (trash). Domain definitions live in [GLOSSARY.md](GLOSSARY.md).

### Ingesting from Camera Cards & USB/MTP Cameras
Run `iv ingest [path]` (or `iv ingest mtp` / `:ingest mtp`), or pick an auto-detected `DCIM/` card or `[MTP]` camera from the sidebar. For **MTP/PTP cameras** (such as the Ricoh GR IV Monochrome with Internal Memory + microSD), detection is passive—the USB session is only opened when you select the device, multi-storage cameras expose storage switcher pills in the header (defaulting to the first storage containing `DCIM/`), and if Linux GVFS has claimed the camera, `iv` shows a one-click **Release GVFS & Retry** button. You can browse via fast PTP thumbnails and on-demand local previews (reused during copy without extra USB transfers), mark, and apply preview edits **before** copying: items marked `trash` are skipped during copy and remembered so re-inserting the card or reconnecting the camera hides already-handled photos (toggle **Show handled** to reveal them). Use `m` / `V` / `:select all` to build a batch selection, keep the default date-based target (`YYYY/YYYY-MM-DD`) or set a **Named Shoot** slug (`:named-shoot lofoten-trip`), then press `<leader>x` / `:w` to review the dry-run **Ingest Plan** and enqueue the copy. Multiple selections can be queued back-to-back into a FIFO queue while you keep browsing; all **Ingest Sources** remain strictly read-only.

### Culling, Filtering & Undo/Redo
Press `a` (or `p`) for **Keep**, `x` for **Reject**, `d` for **Trash**, and `U` to clear a **Mark**. With `auto_advance_on_mark = true` (default), marking moves straight to the next distinct photo. Narrow the active view with `<leader>fa` / `fu` / `fk` / `fr` / `ft`.

Staged **Marks**, edits, and **Variant** changes are tracked in a bounded 200-entry in-memory timeline per active **Shoot** (or **Ingest**). Press `u` / `C-z` to undo and `C-r` / `C-S-z` to redo (supporting Vi counts like `3u`, `2C-r`, `:undo N`, `:redo N`). Interactive drags and rapid `<500 ms` tweaks coalesce into a single step, and undoing/redoing auto-focuses the affected photo—relaxing the active filter to `All` only if it would otherwise be hidden. History survives `.iv.json` auto-saves and clears on hard boundaries (`:execute` completion, `:reload`, switching **Shoots**, opening/closing **Ingest**, and enqueuing an **Ingest** batch).

### Multiple Edit Variants
Every imported JPEG starts as a **Primary** entry (exported as `<stem>.<ext>`). Create independent non-destructive edit copies—**Variants**—from it:
- `<leader>vd` (`:variant duplicate`) clones the active photo's edits into a new Variant (`_01`, `_02`, …).
- `<leader>vo` (`:variant original`) creates a fresh unedited Variant from the original JPEG.
- `<leader>vx` (`:variant delete`) deletes the active Variant and queues its tracked exports for stale cleanup on the next `:execute`. The **Primary** cannot be deleted as a Variant (use `:reset` or `d` to trash instead).

Variants share the **Primary**'s source files, **Mark**, and physical **Slot**, and keep separate edits and export outputs.

### Read-Only Galleries (`delivered/` & `exported/`)
Any image folders under a **Shoot**'s `delivered/` (e.g., edited photos delivered by a co-photographer) or `exported/` subdirectories are discovered automatically as **Read-Only Galleries**. Cycle through them with `<leader>g` / `<leader>G`, click the gallery bar, or run `:gallery <name|shoot>`. Galleries can be viewed, zoomed, gridded, and inspected with EXIF/histogram, but culling, editing, variants, and `:execute` are disabled inside them. A **Shoot** containing only `delivered/` subfolders opens directly into its first gallery.

### Offline Library & Caching
When a configured **Library Root** (such as an external SSD) is disconnected, its **Shoots** remain visible in the sidebar tree as `[offline]`. Press `/` to fuzzy-jump across both online and offline **Shoots**. While a root is connected, `iv` passively caches lightweight WebP previews after **Ingest**; you can also explicitly index a connected root with `:cache-drive [drive]` (or from the sidebar) and clean up disposable entries with `:cache-prune [stale|all]`. Offline **Shoots** open strictly read-only while still allowing live GPU previewing.

### Non-Blocking Background Jobs
`:execute`, **Ingest** copies, and **Offline Cache** indexing run on a serialized background worker thread. While a job runs, you can keep browsing other **Shoots** or queue additional **Ingest** batches; the active busy **Shoot** is temporarily read-only and dimmed in the sidebar until completion. A floating HUD shows progress, cancel controls, and summary cards (clean cache summaries auto-fade; write summaries stack until dismissed or continued with `Esc`).

---

## Keybindings & Commands

Press `?` inside `iv` at any time to view the live cheatsheet (reflecting any custom remappings). Default `<leader>` is `Space` and `<localleader>` is `,`.

### Normal & View Mode
| Key(s) | Command | Action |
|---|---|---|
| `l` / `Right`, `h` / `Left` | `:next`, `:prev` | Next / previous photo (or pan when 100% zoomed) |
| `j` / `Down`, `k` / `Up` | `:down`, `:up` | Next / previous photo, grid row, or sidebar item |
| `[count]<motion>` | `:next [N]` | Repeat motion `N` times (also scales zoom pan) |
| `gg` / `G` | `:first` / `:last` | Jump to first / last photo (or shoot in sidebar) |
| `Ctrl+d` / `Ctrl+u` | `:page-down` / `:page-up` | Page forward / backward (or half-page in sidebar) |
| `a` or `p` / `x` / `d` / `U` | `:keep` / `:reject` / `:trash` / `:unmark` | Set or clear culling **Mark** |
| `u` / `Ctrl+z` | `:undo [N]` | Undo last `N` staged change(s) (accepts `[count]`) |
| `Ctrl+r` / `Ctrl+Shift+Z` | `:redo [N]` | Redo last `N` undone change(s) (accepts `[count]`) |
| `z` or Hold Click | `:zoom` | Toggle 100% zoom (`h/j/k/l` or drag to pan) |
| `v` | `:grid` | Toggle thumbnail grid overview |
| `H` | `:histogram` | Toggle interactive RGB+Luminance histogram & levels HUD |
| `,h` | `:histogram mode` | Switch histogram between RGB+Luma and Luma-only |
| `Hold \` | — | Temporarily peek unedited original (Before/After) |
| `c` / `,c` | `:crop` | Enter Crop & Straighten mode (JPEG only) |
| `+` / `-` | `:exposure +0.1` / `-0.1` | Adjust exposure compensation directly (`±6.0 EV`) |
| `b` / `B` | `:black +2` / `-2` | Raise / lower black point directly (`0..255`) |
| `w` / `W` | `:white -2` / `+2` | Lower / raise white point directly (`0..255`) |
| `A` | `:levels auto` | Auto-set black & white points from histogram |
| `r` / `R` | `:rotate cw` / `:rotate ccw` | Rotate 90° clockwise / counter-clockwise directly |
| `]` / `[` | `:straighten +0.5` / `-0.5` | Adjust horizon straighten directly (`±15°`) |
| `<leader>vd` / `vo` / `vx` | `:variant <action>` | Duplicate edit / new from original / delete **Variant** |
| `<leader>g` / `<leader>G` | `:gallery next` / `prev` | Cycle **Read-Only Galleries** (`delivered/` & `exported/`) |
| `<leader>fa` / `fu` / `fk` / `fr` / `ft` | `:filter <kind>` | Filter: all / unhandled / kept / rejected / trash |
| `/` | `:jump` | Fuzzy filter and jump to any **Shoot** |
| `<leader>x` or `:w` | `:execute` | Execute moves, sidecars & exports (or open Ingest plan) |
| `<leader>r` | `:reload` | Reload current **Shoot** and `config.toml` |
| `:` | `:command` | Enter Command mode (`Tab` completes commands/args) |
| `?` | `:help` | Toggle keyboard & command cheatsheet |
| `Esc` | `:normal` | Clear chord / dismiss HUD / exit zoom, sidebar focus, or mode |

### Folder Sidebar
| Key(s) | Command | Action |
|---|---|---|
| `s` / `<leader>s` | `:sidebar` | Toggle & focus folder sidebar |
| `Ctrl+w` | `:focus` | Switch focus between sidebar and image view (opens sidebar if hidden) |
| `Tab` | `:focus-toggle` | Toggle focus when sidebar is already open |
| `/` | — | Start fuzzy filter inside the sidebar tree |
| `Enter` | `:confirm` | Open selected **Shoot** and hide sidebar |
| `l` / `Right` | `:open-selected keep-sidebar` | Expand node, or open selected **Shoot** keeping sidebar open |
| `h` / `Left` | — | Collapse expanded node or jump to parent |
| `r` | — | Rescan **Library Roots** and detected **Ingest Sources** |

### Crop & Straighten Mode (`c`)
| Key(s) | Command | Action |
|---|---|---|
| `Drag Handles` / `]` / `[` | `:straighten ±0.5` | Resize/move crop box or straighten horizon (`±15°`) |
| `c` | `:aspect next` | Cycle aspect preset (`Free`, `Orig`, `4:5`, `1:1`, `4:3`, `3:2`, `16:9`) |
| `f` | `:aspect flip` | Flip aspect orientation (Landscape / Portrait) |
| `r` / `R` | `:rotate cw` / `:rotate ccw` | Rotate 90° clockwise / counter-clockwise |
| `+` / `-` | `:exposure +0.1` / `-0.1` | Adjust exposure compensation (`±6.0 EV`) |
| `b` / `B` | `:black +2` / `-2` | Raise / lower black point (`0..255`) |
| `w` / `W` | `:white -2` / `+2` | Lower / raise white point (`0..255`) |
| `A` | `:levels auto` | Auto-set black & white points from histogram |
| `H` | `:histogram` | Toggle interactive histogram overlay |
| `Hold \` | — | Temporarily peek unedited original (Before/After) |
| `Ctrl+z` / `Ctrl+Shift+Z` | `:undo` / `:redo` | Undo / redo edits (stays in Crop mode on same photo) |
| `:crop reset` | `:crop reset` | Reset crop, aspect preset, and straighten |
| `:` / `?` | `:command` / `:help` | Enter Command mode or toggle cheatsheet |
| `Enter` / `Esc` | `:normal` | Exit Crop mode back to Normal mode |

### Ingest Mode
| Key(s) | Command | Action |
|---|---|---|
| `m` | `:select` | Toggle current photo in **Ingest** batch selection |
| `V` | `:select range` | Start or finish range selection across visible photos |
| `M` | `:select clear` | Clear **Ingest** batch selection |
| `a` / `p` / `x` / `d` / `U` | `:keep` / `:reject` / `:trash` / `:unmark` | Pre-cull photo before copying (`trash` is skipped on copy) |
| `u` / `Ctrl+r` | `:undo` / `:redo` | Undo / redo pre-ingest **Marks** and edits |
| `<leader>x` / `:w` | `:execute` | Open dry-run **Ingest Plan** modal to confirm & enqueue |

### Additional `:` Commands
| Command | Action |
|---|---|
| `:open <path>` | Open a **Shoot** directory or image file |
| `:ingest [path]` | Open **Ingest** view for a card/folder (or source picker) |
| `:jump [query]` | Fuzzy filter and jump to any **Shoot** across **Library Roots** |
| `:undo [N]` / `:redo [N]` | Undo or redo `N` staged changes (`N >= 1`) |
| `:gallery [shoot\|next\|prev\|<name>]` | Switch between active **Shoot** and **Read-Only Galleries** |
| `:variant [duplicate\|original\|delete]` | Manage edit **Variants** on the active JPEG |
| `:select [toggle\|range\|all\|clear]` | Manage **Ingest** batch selection |
| `:named-shoot <slug\|clear>` | Set or clear **Named Shoot** slug for the next **Ingest** batch |
| `:cache-drive [drive]` | Background-index offline previews for a connected **Library Root** |
| `:cache-prune [stale\|all]` | Prune stale **Offline Cache** entries or wipe the cache |
| `:reset` / `:crop reset` / `:levels reset` | Reset all edits, crop/straighten, or levels on the active photo |

---

## Configuration

On first launch, `iv` creates a commented starter configuration file at `~/.config/iv/config.toml` (platform XDG/AppData config path):

- **`[[library_roots]]`:** Named root folders or external drive mount points (`name`, `path`, optional `ingest_default = true` to preselect the root in **Ingest**).
- **`[[presets]]`:** Export presets specifying `name`, `format` (`jpeg` or `webp`), `max_long_edge`, `quality`, `keep_exif` (default `true`), `strip_gps` (default `true`; `false` preserves sanitized GPS coordinates when `keep_exif = true`), `enabled`, plus optional canvas framing (`canvas_aspect`, `background` hex RGB, and `border_pct` `0..=45`).
- **`[ux]`:** `auto_advance_on_mark`, `leader`, `localleader`, `[ux.keymap]` (Normal mode overrides), and `[ux.crop_keymap]` (Crop mode overrides; legacy `edit_keymap` accepted). Supports `<C-x>` and `<C-S-x>` tokens; mapping any key to `"nop"` or `""` unbinds it.

```toml
[[library_roots]]
name = "Photos 2026"
path = "/mnt/photos/2026"
ingest_default = true

[[presets]]
name = "instagram"
format = "jpeg"
max_long_edge = 2048
quality = 88
canvas_aspect = "1:1"
background = "#F3F3F3"
border_pct = 5
enabled = true

[ux]
auto_advance_on_mark = true
leader = " "
localleader = ","

[ux.keymap]
"<C-S-y>" = ":undo 2"
"d" = "nop" # unbind default key
```

Reload configuration changes live at any time with `:reload` or `<leader>r`.

---

## Architecture

`iv` is organized into four clean layers with a strict headless core so interaction logic, planning, and rendering can be tested independently without spawning a window or mutating files on disk:

```mermaid
flowchart TD
    Shell["Desktop Shell (IvApp, src/ui/mod.rs)"]
    Views["Views & Overlays (viewport, grid, sidebar, overlays, ingest_view)"]
    GPU["GPU Renderer (src/gpu/photo.wgsl via wgpu)"]
    Session["Headless UI Session (src/ui/session/, keymap, command, UndoHistory)"]
    Jobs["Background Jobs & Decode Cache (src/ui/jobs.rs, src/decode/)"]
    Domain["Domain & Planning (src/model.rs, src/shoot/, src/ingest/)"]
    Export["CPU Export & Histogram (src/export.rs, src/histogram.rs)"]
    FS["Atomic FS & Locking (src/fs_atomic/)"]

    Shell --> Views
    Views --> GPU
    Shell -->|"KeyEvent / WidgetEvent / tick"| Session
    Session -->|"SessionEffects (commands, cache flags)"| Shell
    Shell -->|"FIFO jobs / decode window"| Jobs
    Jobs -->|"Completion events"| Shell
    Jobs --> Domain
    Jobs --> Export
    Session --> Domain
    Domain --> FS
    Export --> FS
```

- **Headless UI Session (`src/ui/session/`, `src/ui/keymap.rs`, `src/ui/command.rs`):** Pure state machine owning the active **Shoot**, **Ingest** view, **Read-Only Galleries**, **Mode**, **Filter**, focus arbitration, and `UndoHistory`. It has zero `egui`, filesystem, or threading dependencies—every transition consumes an input and returns coalesced `SessionEffects`.
- **Desktop Shell & GPU Pipeline (`src/ui/mod.rs`, `viewport.rs`, `grid.rs`, `sidebar.rs`, `overlays.rs`, `ingest_view.rs`, `src/gpu/`):** `IvApp` (`eframe`) executes `SessionEffects`, renders the panels, and previews live edits through `photo.wgsl` (verified against the CPU export pipeline by `tests/gpu_cpu_parity.rs`).
- **Background Workers & Decode Cache (`src/ui/jobs.rs`, `src/decode/`):** Runs a serialized FIFO worker for `:execute`, **Ingest** copies, and **Offline Cache** indexing so the UI stays responsive. `DecodeCache` manages pure-Rust JPEG decoding, embedded RAW preview extraction, and active-first prefetching within a `768 MiB` budget.
- **Domain, Export & Atomic FS (`src/model.rs`, `src/shoot/`, `src/ingest/`, `src/export.rs`, `src/histogram.rs`, `src/fs_atomic/`):** Keeps dry-run planning (`ShootPlan`, `IngestPlan`) strictly separate from execution. Manages the `.iv.json` v2 manifest, **Variant** records, companion sidecar moves, `delivered/`/`exported/` gallery discovery, WebP **Offline Cache**, clean EXIF/GPS serialization, and safe atomic file writes with per-shoot locking.

---

## License

This project is licensed under the **GNU General Public License v3.0** (`GPL-3.0-only`). See [LICENSE](LICENSE) for the full license text.
