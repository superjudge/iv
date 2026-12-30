# Default: list available recipes
default:
    @just --list

# Build debug binary
[group('build')]
build:
    cargo build

# Build optimized release binary
[group('build')]
release:
    cargo build --release

# Install release binary onto PATH (~/.cargo/bin/iv)
[group('build')]
install:
    cargo install --path .

# Install release binary, desktop entry, and icon under ~/.local
[group('build')]
install-local: release
    #!/usr/bin/env bash
    set -euo pipefail
    bin_dir="${HOME}/.local/bin"
    data_dir="${XDG_DATA_HOME:-${HOME}/.local/share}"
    app_dir="${data_dir}/applications"
    icon_svg_dir="${data_dir}/icons/hicolor/scalable/apps"
    icon_png_dir="${data_dir}/icons/hicolor/256x256/apps"
    install -Dm755 target/release/iv "${bin_dir}/iv"
    install -Dm644 assets/iv.svg "${icon_svg_dir}/iv.svg"
    if command -v rsvg-convert >/dev/null 2>&1; then
        mkdir -p "${icon_png_dir}"
        rsvg-convert -w 256 -h 256 assets/iv.svg -o "${icon_png_dir}/iv.png"
    fi
    mkdir -p "${app_dir}"
    sed \
        -e "s|^TryExec=.*|TryExec=${bin_dir}/iv|" \
        -e "s|^Exec=.*|Exec=${bin_dir}/iv -f %f|" \
        assets/iv.desktop > "${app_dir}/iv.desktop"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "${app_dir}" >/dev/null 2>&1 || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t "${data_dir}/icons/hicolor" >/dev/null 2>&1 || true
    fi
    echo "Installed:"
    echo "  binary:  ${bin_dir}/iv"
    echo "  desktop: ${app_dir}/iv.desktop"
    echo "  icon:    ${icon_svg_dir}/iv.svg"
    if [[ -f "${icon_png_dir}/iv.png" ]]; then
        echo "  icon:    ${icon_png_dir}/iv.png"
    fi
    case ":${PATH}:" in
        *":${bin_dir}:"*) ;;
        *) echo "Note: ${bin_dir} is not currently in your PATH." ;;
    esac

# Remove locally installed binary, desktop entry, and icons under ~/.local
[group('build')]
uninstall-local:
    #!/usr/bin/env bash
    set -euo pipefail
    bin_dir="${HOME}/.local/bin"
    data_dir="${XDG_DATA_HOME:-${HOME}/.local/share}"
    app_dir="${data_dir}/applications"
    rm -f \
        "${bin_dir}/iv" \
        "${app_dir}/iv.desktop" \
        "${data_dir}/icons/hicolor/scalable/apps/iv.svg" \
        "${data_dir}/icons/hicolor/256x256/apps/iv.png"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "${app_dir}" >/dev/null 2>&1 || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t "${data_dir}/icons/hicolor" >/dev/null 2>&1 || true
    fi
    echo "Removed local iv installation from ${bin_dir} and ${data_dir}."

# Type-check all targets (bin, lib, tests) without linking
[group('build')]
check:
    cargo check --all-targets

# Remove Cargo build artifacts
[group('build')]
clean:
    cargo clean

# Run debug build (forwards args, e.g. `just run ~/Pictures/shoot`)
[group('run')]
run *args:
    cargo run -- {{args}}

# Run release build (forwards args)
[group('run')]
run-release *args:
    cargo run --release -- {{args}}

# Run debug build in foreground with debug logging
[group('run')]
run-debug *args:
    IV_LOG=debug cargo run -- -f {{args}}

# Run full test suite (unit, end-to-end, GPU/CPU parity)
[group('test')]
test *args:
    cargo test {{args}}

# Run unit tests only
[group('test')]
test-unit *args:
    cargo test --lib {{args}}

# Run end-to-end shoot workflow tests
[group('test')]
test-e2e *args:
    cargo test --test end_to_end_shoot {{args}}

# Run WGSL shader & GPU/CPU parity tests
[group('test')]
test-gpu *args:
    cargo test --test gpu_cpu_parity {{args}}

# Compile all test targets without running them
[group('test')]
test-build:
    cargo test --no-run

# Format Rust source files
[group('quality')]
fmt:
    cargo fmt

# Check formatting without modifying files
[group('quality')]
fmt-check:
    cargo fmt --check

# Run Clippy lints across all targets (warnings denied)
[group('quality')]
clippy:
    cargo clippy --all-targets -- -D warnings

# Lint sources (alias for strict Clippy check)
[group('quality')]
lint:
    cargo clippy --all-targets -- -D warnings

# THE gate: fmt-check + lint + build + test; definition of done
[group('quality')]
verify: fmt-check
    @just lint
    @just build
    @just test
