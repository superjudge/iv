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
