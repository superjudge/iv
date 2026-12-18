# `iv`

`iv` is a minimalist, opinionated, keyboard-first desktop application for rapid photo culling and light non-destructive finishing. Built in Rust with `eframe`/`egui` and a custom `wgpu` shader, it is designed to get you from a fresh camera import folder to a clean set of publish-ready exports without falling into the rabbit hole of heavy RAW editors.

---

## Philosophy & Workflow

`iv` treats **restraint as a feature**. If you shoot for in-camera looks (such as Fujifilm film simulations or Ricoh GR monochrome JPEGs), opening a full RAW developer slows down culling and stalls photos unpublished.

Instead, `iv` separates **fast non-destructive triage** from **filesystem changes**:

1. **Browse & cull in place:** Open a shoot folder (`iv <folder>`) or launch library mode (`iv`). Mark photos as **`keep`**, **`reject`**, **`trash`**, or leave them unmarked.
2. **Light finishing only:** Optionally apply non-destructive 90° rotation, horizon straighten (`±15°`), crop (free or aspect presets), exposure (`±6.0 EV`), and black/white levels (`0..255`, auto-levels, previewed with an interactive RGB+Luminance histogram) to JPEGs—all rendered in real time via a WGSL shader matching the CPU export pipeline.
3. **Staged in a single manifest:** Marks, edits, and export fingerprints are debounced into a single hidden `.iv.json` per shoot folder (never created during read-only browsing).
4. **Idempotent `execute` (`<leader>x` / `:w` / `:execute`):** Moves originals (plus paired RAW files) lazily into `selected/`, `rejected/`, and `trash/`, and renders resized JPEG/WebP copies into `exported/<preset>/` with clean standard EXIF (`Orientation = 1`, with GPS stripped by default via `strip_gps = true`; set `strip_gps = false` with `keep_exif = true` to preserve sanitized GPS tags). Re-running `execute` later cleanly updates moves and exports.

```text
2026-12-13/
  IMG_0001.JPG        # Unmarked / undecided photos stay in the shoot root
  .iv.json            # Single hidden shoot manifest (only written if marked/edited)
  selected/           # Originals (+ paired RAW) marked keep
  rejected/           # Originals (+ paired RAW) marked reject
  trash/              # Originals (+ paired RAW) marked trash
  exported/
    social/           # e.g. 2048px JPEG Q88
    web/              # e.g. 2560px JPEG Q90
    instagram/        # e.g. 2048px 1:1 framed JPEG Q88 (#F3F3F3 border)
```

---

## Core Features

- **Pure-Rust SIMD decoding & prefetch:** Uses `zune-jpeg` with bounded background decoding (`[i-2 .. i+3]` prefetch window, active-frame protection, and `768 MiB` cache budget) plus fast streaming EXIF header reads.
- **RAW+JPEG pairing & RAW-only culling:** Paired RAW files travel alongside their JPEG on `execute`. RAW-only files (`.raf`, `.dng`, `.arw`, `.cr2`, `.cr3`, `.nef`, `.orf`, `.rw2`, `.pef`, `.srw`) are culled via their embedded JPEG previews.
- **Multi-drive library mode with offline tracking:** Configure yearly/external USB drive roots in `config.toml`; unmounted drives stay visible dimmed as `[offline]` using cached shoot counts (`library_cache.json`).
- **Dual launch modes:** `iv <folder>` detaches from the terminal immediately (`nvim`-style; pass `-f`/`--foreground` to stay attached), while bare `iv` opens the library sidebar.
- **Unified Vim/Neovim-style command & keymap engine:** Every operation is backed by a canonical `:` command with `Tab` completion, `[ux.keymap]` / `[ux.crop_keymap]` remapping in `config.toml`, and a dynamic `?` cheatsheet.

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

# Run the test suite (unit, end-to-end workflow, and GPU/CPU shader parity tests)
cargo test

# Optional: install onto PATH (~/.cargo/bin/iv)
cargo install --path .
```

### CLI Usage

```bash
# Open in library mode (shows configured drives/folders in the sidebar)
iv

# Open a shoot folder directly (detaches from the terminal)
iv ~/Pictures/2026-12-13

# Stay attached to the terminal (useful for logging or debugging)
IV_LOG=debug iv -f ~/Pictures/2026-12-13

# Print version
iv --version
```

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
| `a` or `p` / `x` / `d` / `u` | `:keep` / `:reject` / `:trash` / `:unmark` | Set or clear culling mark |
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
| `:reset` | `:reset` | Reset all edits on the active photo |
| `<leader>fa` / `fu` / `fk` / `fr` / `ft` | `:filter <kind>` | Filter: all / unhandled / kept / rejected / trash |
| `<leader>x` or `:w` | `:execute` | Execute file moves & export presets |
| `<leader>r` | `:reload` | Reload current shoot and `config.toml` |
| `:` | `:command` | Enter Command mode (`Tab` completes commands/args) |
| `?` | `:help` | Toggle keyboard & command cheatsheet |
| `Esc` | `:normal` | Clear pending chord / exit zoom, sidebar focus, or mode |

### Folder Sidebar
| Key(s) | Command | Action |
|---|---|---|
| `s` / `<leader>s` | `:sidebar` | Toggle & focus folder sidebar |
| `Ctrl+w` | `:focus` | Switch focus between sidebar and image view (opens sidebar if hidden) |
| `Tab` | `:focus-toggle` | Toggle focus when sidebar is already open |
| `Enter` | `:confirm` | Open selected shoot and hide sidebar |
| `l` / `Right` (or mouse click) | `:open-selected keep-sidebar` | Open selected shoot while keeping sidebar open |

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
| `:crop reset` | `:crop reset` | Reset crop, aspect preset, and straighten |
| `:` / `?` | `:command` / `:help` | Enter Command mode or toggle cheatsheet |
| `Enter` / `Esc` | `:normal` | Exit Crop mode back to Normal mode |

---

## Configuration

On first launch, `iv` creates a commented starter configuration file at `~/.config/iv/config.toml` (platform XDG/AppData config path):

- **`[[library_roots]]`:** Named root folders or external drive mount points scanned in library mode.
- **`[[presets]]`:** Export presets specifying `name`, `format` (`jpeg` or `webp`), `max_long_edge`, `quality`, `keep_exif` (default `true`), `strip_gps` (default `true`; `false` preserves sanitized GPS coordinates when `keep_exif = true`), `enabled`, plus optional canvas framing (`canvas_aspect` such as `"1:1"` or `"4:5"`, `background` hex RGB such as `"#F3F3F3"`, and `border_pct` `0..=45`).
- **`[ux]`:** `auto_advance_on_mark`, `leader`, `localleader`, `[ux.keymap]` (Normal mode overrides), and `[ux.crop_keymap]` (Crop mode overrides; legacy `edit_keymap` accepted). Mapping any key to `"nop"` or `""` unbinds it.

Reload configuration changes live at any time with `:reload` or `<leader>r`.

---

## License

This project is licensed under the **GNU General Public License v3.0** (`GPL-3.0-only`). See [LICENSE](LICENSE) for the full license text.
