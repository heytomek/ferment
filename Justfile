default:
    @just --list

# Format, lint and test the whole workspace.
check:
    @cargo fmt --all --check
    @cargo clippy --workspace --all-targets -- -D warnings
    @cargo nextest run --workspace

# Build the release binaries (fat LTO).
build:
    @cargo build --release -p ferment

# Compare read-only command latency with brew.
bench-read: build
    @scripts/bench.sh read

# Compare cold and warm installs with brew in a Linux container.
bench-install: build
    @scripts/bench.sh install

# Run every release gate and build one native archive without publishing.
release-check version target="":
    @scripts/release.sh check "{{ version }}" "{{ target }}"

# Check, confirm, tag, and publish a release from a clean main branch.
release version target="":
    @scripts/release.sh release "{{ version }}" "{{ target }}"
