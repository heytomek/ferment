default:
    @just --list

# Format, lint and test the whole workspace.
check:
    @cargo fmt --all --check
    @cargo clippy --workspace --all-targets -- -D warnings
    @cargo nextest run --workspace

# Run the test suite with cargo-nextest.
test *args:
    @cargo nextest run --workspace {{ args }}

# Compare the followed Homebrew release with the latest one.
upstream:
    @scripts/check-homebrew-upstream.sh

# Build the release binaries (fat LTO).
build:
    @cargo build --release -p ferment

# Build the Linux test bed: a container with real Homebrew.
linux-image:
    @docker build -t ferment-linux scripts/linux

# Compare Linux installs with brew and zerobrew in the container.
bench-linux *formulae="jq wget go python@3.13": linux-image
    @docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry ferment-linux bash /src/scripts/linux/compare.sh {{ formulae }}

# Compare macOS installs with zerobrew in scratch prefixes (needs SCRATCH and ZB).
bench-macos *formulae="jq libheif sdl2_image go": build
    @scripts/compare-macos.sh {{ formulae }}

# Install third-party tap packages with brew, zerobrew and ferment in the container.
bench-taps: linux-image
    @docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry ferment-linux bash /src/scripts/linux/tap-shootout.sh

# Test the PGO build and benchmark helpers.
pgo-test:
    @python3 scripts/test_pgo.py

# Build one native PGO release binary.
pgo-build target="":
    @python3 scripts/build_ferment_pgo.py --target-dir target/ferment-pgo {{ if target == "" { "" } else { "--target=" + target } }}

# Build matched ordinary and PGO binaries, then compare held-out workloads.
pgo-bench target="":
    @python3 scripts/build_ferment_pgo.py --baseline-and-pgo --target-dir target/ferment-pgo {{ if target == "" { "" } else { "--target=" + target } }}
    @python3 scripts/benchmark_ferment_pgo.py --target-dir target/ferment-pgo {{ if target == "" { "" } else { "--target=" + target } }} --json target/ferment-pgo/results.json

# Run every release gate and build one native archive without publishing.
release-check version target="":
    @scripts/release.sh check "{{ version }}" "{{ target }}"

# Tag and push a release from a clean main branch; GitHub Actions builds it.
release version target="":
    @scripts/release.sh release "{{ version }}" "{{ target }}"

# Copy the Homebrew tap deploy key from 1Password into the repository secret.
release-secrets:
    @op read "op://racetozero-release/HOMEBREW_TAP_DEPLOY_KEY/private key?ssh-format=openssh" | gh secret set HOMEBREW_TAP_DEPLOY_KEY --repo racetozero/ferment
