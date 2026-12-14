# ferment

[![Rust](https://img.shields.io/badge/Rust-stable-orange?logo=rust)](https://github.com/racetozero/ferment/blob/main/rust-toolchain.toml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue)](LICENSE)

A [ridiculously fast](#performance) drop-in replacement for
[Homebrew](https://brew.sh) on macOS and Linux. It installs formulae, casks,
and packages from third-party taps, and it uses the same files as `brew`, so
you can switch between the two at any time.

ferment is written from scratch in Rust. It reads and writes the same prefix,
Cellar, Caskroom, download cache, and `INSTALL_RECEIPT.json` files as `brew`.
The command is `fm` (or `ferment`), and its commands, flags, output, exit
codes, and `HOMEBREW_*` environment variables follow brew 7.

ferment takes its name from what happens after you brew.

## Why ferment

- **Install faster.** On Linux, a cold install takes 1.6 to 6 times less time
  than with brew. Reinstalls from the cache take milliseconds.
- **Use less memory.** An install peaks at 12 to 25 MB of memory, against 79
  to 101 MB for brew, even for a 1.4 GB bottle.
- **Get answers at once.** `info`, `outdated`, and `deps` return in 3 to 31 ms,
  against 200 to 1,000 ms for brew.
- **Use third-party taps.** ferment installs tap formulae and casks, including
  formulae built from source, with its own Ruby interpreter. It does not need
  Ruby or brew. zerobrew cannot install packages from third-party taps.
- **Keep your setup.** ferment uses your existing prefix and packages, and
  each tool can uninstall what the other installed.
- **Work behind a corporate proxy.** ferment trusts the certificates in your
  operating system's store, including those that an MDM profile or a
  TLS-inspecting proxy adds.
- **Stay safe.** ferment verifies the signature of Homebrew's package index,
  checks the SHA-256 checksum of every bottle, and refuses archives that try
  to write outside their destination.

## Install

macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/racetozero/ferment/main/install.sh | sh
```

The installer selects the correct release for your system, verifies its
SHA-256 checksum, and installs `fm` and `ferment` in `~/.local/bin`. On Linux,
if your system's glibc is too old for the glibc release, the installer uses
the musl release. It adds `~/.local/bin` to your shell's startup file (bash,
zsh, fish, or sh). Open a new terminal after installation.

Update ferment and all your packages with one command:

```bash
fm upgrade
```

`fm upgrade` without package names also installs a newer ferment release.
To update only ferment, run `fm self-update`. To make `fm upgrade` leave
ferment alone, set `FERMENT_NO_SELF_UPDATE=1`.

Homebrew on macOS and Linux:

```bash
brew install racetozero/tap/ferment
```

A package manager then owns the binary, so `fm self-update` does not replace
it. `fm upgrade` upgrades it as a tap formula, with your other packages.

## Start in two commands

Download the package index and install a package:

```bash
fm update
fm install wget
```

`fm update` downloads Homebrew's signed package index and pulls your taps.
It updates package data only. `fm upgrade` updates packages and ferment.

## Use it like brew

The commands you already know work the same way:

```bash
fm install wget ripgrep           # formulae from bottles, dependencies in parallel
fm install --cask firefox         # casks: dmg, zip, pkg, fonts, and binaries
fm install hashicorp/tap/vault    # packages from third-party taps
fm upgrade                        # everything outdated: formulae, casks, and tap packages
fm uninstall wget
fm list --versions
fm info wget
fm search /^rip/
fm deps --tree git
fm outdated
fm services start postgresql@17
fm bundle                         # install, check, dump, and clean up a Brewfile
fm doctor
fm vulns                          # known vulnerabilities in installed packages
fm cleanup
fm autoremove
eval "$(fm shellenv)"
```

Run `fm help` for the full list, or `fm help <command>` for one command.

### Third-party taps

ferment reads tap formulae and casks with its own Ruby interpreter. It never
runs brew. It can:

- Pour tap bottles, and install prebuilt binaries and casks.
- Build formulae from source the way brew does, with build dependencies,
  patches, resources, git sources, compiler wrappers, Python virtual
  environments, and brew's linkage fixes and cleaner.
- Use the standard build arguments for configure, CMake, cargo, Go, Meson,
  npm, pip, Cabal, and Zig.
- Run cask `preflight` and `postflight` blocks.

Tap trust follows brew 7. ferment shares brew's `trust.json`, and supports
`fm trust`, `fm untrust`, and `HOMEBREW_NO_REQUIRE_TAP_TRUST`.

When a tap uses Ruby that ferment does not support yet, the install stops and
names the part that ferment cannot read.

### Switch between fm and brew

ferment and brew use the same files, so you can use both on the same
computer. To make scripts that call `brew` use ferment, run:

```bash
fm install-alias
```

This adds a `brew` link next to `fm`. It never replaces an existing `brew`.
Run `fm install-alias --remove` to undo it. You can also use
`alias brew=fm` in your shell.

ferment also has zerobrew's set-up commands:

- `fm init`: create the prefix directories and add `fm shellenv` to your shell
  profile.
- `fm gc`: empty the reinstall store.
- `fm reset`: delete ferment's caches. Installed packages stay.

## Performance

Lower is better. **Bold** marks a ferment result that is better than both
brew and zerobrew by more than the run-to-run variation. "Tie" marks a
difference inside that variation.

### Linux installs

Docker on arm64, each tool at its native prefix. brew 7.0.21, and zerobrew
0.4.2 built from source with its index refresh off. Median of 3 runs. Time is
wall time, and memory is peak RSS.

Cold install, with nothing cached:

| Package     | brew            | zerobrew       | ferment            |
| ----------- | --------------: | -------------: | -----------------: |
| jq          | 2.24 s, 79 MB   | 0.49 s, 15 MB  | **0.36 s, 12 MB**  |
| wget        | 15.9 s, 91 MB   | 3.94 s, 50 MB  | **3.40 s, 22 MB**  |
| go          | 9.88 s, 101 MB  | 7.43 s, 92 MB  | **6.06 s, 15 MB**  |
| python@3.13 | 16.9 s, 100 MB  | 4.32 s, 51 MB  | **4.01 s, 21 MB**  |

Warm reinstall. For brew and ferment, the bottle is cached. For zerobrew, its
unpacked store is kept after `zb uninstall`. ferment's reinstall store is off
on this file system.

| Package     | brew            | zerobrew        | ferment                  |
| ----------- | --------------: | --------------: | -----------------------: |
| jq          | 1.57 s, 79 MB   | 0.01 s, 8.8 MB  | 0.01 s, 8.5 MB (tie)     |
| wget        | 13.8 s, 89 MB   | 0.54 s, 14.3 MB | 0.46 s, 14.3 MB (tie)    |
| go          | 3.77 s, 101 MB  | 0.21 s, 8.9 MB  | 0.50 s, 9.3 MB           |
| python@3.13 | 19.4 s, 95 MB   | 0.36 s, 12.9 MB | 0.32 s (tie), 13.9 MB    |

ferment is faster than brew in every row. zerobrew reinstalls go faster on
file systems without copy-on-write, because it hard-links kegs to its store.
ferment does not, because brew and post-install steps change files inside
kegs. Cold installs of large bottles are limited by the network for all three
tools.

### macOS installs

macOS 27 on Apple Silicon, both tools in a scratch prefix (this slows
zerobrew). brew is not in this table, because brew runs only in
`/opt/homebrew`. Median of 5 hyperfine runs. Run-to-run variation was not
recorded, so **bold** marks a ferment result more than 10% better than
zerobrew's.

Cold install:

| Package              | zerobrew        | ferment               |
| -------------------- | --------------: | --------------------: |
| jq                   | 627 ms, 23 MB   | **394 ms, 18 MB**     |
| libheif (13 kegs)    | 2.31 s, 57 MB   | 2.24 s, **25 MB**     |
| sdl2_image (23 kegs) | 3.54 s, 55 MB   | 3.39 s, **25 MB**     |
| go                   | 9.21 s, 91 MB   | **6.36 s, 22 MB**     |

Warm reinstall. ferment's reinstall store clones kegs with copy-on-write on
APFS. "Bottle only" is a reinstall with the store turned off.

| Package              | zerobrew        | ferment, store        | ferment, bottle only  |
| -------------------- | --------------: | --------------------: | --------------------: |
| jq                   | 109 ms, 17 MB   | **8 ms, 11 MB**       | **17 ms, 12 MB**      |
| libheif (13 kegs)    | 157 ms, 19 MB   | **39 ms, 11 MB**      | **127 ms**, 18 MB     |
| sdl2_image (23 kegs) | 189 ms, 18 MB   | **68 ms, 12 MB**      | 238 ms, 19 MB         |
| go                   | 261 ms, 17 MB   | **148 ms, 9 MB**      | 943 ms, 15 MB         |

### Commands that only read

| Command                        | Platform           | brew   | zerobrew    | ferment          |
| ------------------------------ | ------------------ | -----: | ----------: | ---------------: |
| `info jq`                      | Linux              | 202 ms | —           | **3.2 ms**       |
| `deps --tree jq`               | Linux              | 229 ms | —           | **2.8 ms**       |
| `info wget`                    | macOS, 141 kegs    | 981 ms | —           | **31 ms**        |
| `outdated`                     | macOS, 141 kegs    | 721 ms | —           | **14 ms**        |
| `deps --tree git`              | macOS, 141 kegs    | 360 ms | —           | **8 ms**         |
| `list`, `info`, and `outdated` | macOS, scratch     | —      | about 100 ms each | **5 to 7 ms each** |

### Third-party taps

Linux, December 2026. 60 packages chosen from third-party taps: 12 bottles,
16 source builds, 17 prebuilt binaries and other formulae, and 15 casks. A
package counts only if it installs and its program runs.

| Result                                      | brew    | zerobrew | ferment   |
| ------------------------------------------- | ------: | -------: | --------: |
| Installed and runs, of 60                   | 31      | 2        | 26        |
| Bottles, of 12                              | 7       | 2        | 5         |
| Source builds, of 16                        | 5       | 0        | 4         |
| Prebuilt binaries and other, of 17          | 9       | 0        | 8         |
| Casks, of 15                                | 10      | 0        | 9         |
| Total time, 23 packages both brew and ferment install | 1,155 s | — | **433 s** |
| Median time per package, same 23            | 8 s     | —        | **1 s**   |

Many packages that fail for both tools are broken in their taps. ferment
installed 3 packages that brew did not. Since this run, ferment has fixed some
of the packages it missed, such as those that need `uses_from_macos`
dependencies.

### How ferment stays fast

- **One signed index, read on demand.** `fm update` downloads Homebrew's
  per-platform package index (4 MB compressed), verifies its RSA-PSS
  signature once, and writes a compact binary index. A command reads only the
  tables it needs and parses one record. There is no Ruby start-up and no
  JSON tree.
- **Download, verify, and unpack in one pass.** Bottles stream over HTTP/2.
  ferment hashes, inflates, and writes each chunk while the rest arrives.
  Small files go to writer threads through one 8 MiB queue that all bottles
  share, so memory does not grow with bottle size. llvm@21 unpacks 1.4 GB in
  20 MB of memory.
- **Relocation without subprocesses.** ferment rewrites Mach-O load commands,
  ELF RPATH and interpreter entries, and text placeholders in place, and
  touches only changed bytes. It re-hashes ad-hoc code signatures page by
  page instead of running `codesign`, which takes about 38 ms per file.
- **Reinstalls clone.** ferment clones each relocated keg with copy-on-write
  into `<prefix>/var/ferment/kegs` (APFS `clonefile`, or `FICLONE` on btrfs and
  XFS). A reinstall clones it back instead of unpacking. The store shares data
  blocks with the installed keg and is never hard-linked to it. `fm cleanup`
  prunes it. On file systems without copy-on-write (ext4, Docker overlay),
  the store is off unless you set `FERMENT_KEG_STORE=1`.
- **No database.** The Cellar is the state, as it is for brew.

On Linux, the prefix after `fm install` is identical to brew's, and each tool
can uninstall what the other installed.

### Repeat

```bash
just bench-linux     # Linux installs against brew and zerobrew, in a container with real Homebrew
just bench-taps      # third-party tap packages, in the same container
SCRATCH=/some/empty/dir ZB=/path/to/zb just bench-macos   # macOS installs against zerobrew
```

The Linux benchmarks expect zerobrew's source in `target/zerobrew-src`. The
tap benchmark reads its package lists from `target/linux/shootout-formulae.txt`
and `target/linux/shootout-casks.txt`.

## Corporate proxies

ferment uses the operating system's certificate store
(`rustls-platform-verifier`). It trusts roots that an MDM profile or a
TLS-inspecting proxy, such as Netskope or Zscaler, installs. It also adds PEM
bundles from `HOMEBREW_CA_CERTIFICATES`, `SSL_CERT_FILE`, `CURL_CA_BUNDLE`,
`REQUESTS_CA_BUNDLE`, and `NODE_EXTRA_CA_CERTS`. Set `HTTPS_PROXY` to your
proxy URL, and `NO_PROXY` for hosts that must connect directly.

## Differences from brew

- **Building homebrew/core formulae from source:** `--build-from-source` is
  not available yet. homebrew/core formulae install from bottles.
- **Tap Ruby that ferment cannot read:** the install stops with an error that
  names the construct. Examples are Subversion and Mercurial downloads, a
  formula that reads another formula's version, and commands that run while a
  formula loads. ferment refuses the last on purpose.
- **Updates:** `brew update` updates brew itself. `fm update` updates only
  package data, and `fm upgrade` or `fm self-update` updates ferment.
- **Disk space after uninstall:** on copy-on-write file systems,
  `fm uninstall` keeps the keg's store entry, so it frees less space than
  `brew uninstall`. `fm cleanup` prunes entries unused for
  `HOMEBREW_CLEANUP_MAX_AGE_DAYS` (120 days by default).
  `fm cleanup --prune=all` removes them all.
- **brew's own Ruby tools:** `irb`, `ruby`, `rubocop`, `typecheck`, and other
  commands that exist only for brew's Ruby code are not in ferment. External
  commands (`brew-<name>` or `fm-<name>` on `PATH`, or in a tap's `cmd/`) run
  directly.

## Compatibility

ferment follows [brew 7.0.21](https://github.com/Homebrew/brew/releases/tag/7.0.21).
`[workspace.metadata.homebrew]` in `Cargo.toml` records the release and the
newest Homebrew commit that the last parity audit covered. `fm --version`
reports the same release, because scripts read it.

A weekly workflow compares this release with Homebrew's latest one. When
Homebrew releases a new version, the check fails and links to the changes
since the last audit. Run the same check locally:

```bash
just upstream
```

## Development

Use Rust stable and cargo-nextest. All tests run through nextest:

```bash
just check    # cargo fmt, clippy with -D warnings, and nextest
just test     # nextest only; pass a filter, such as `just test tap`
just build    # release build with fat LTO
```

## Release

1. Set `[workspace.package].version` in `Cargo.toml`.
2. Run `cargo check --workspace` to update `Cargo.lock`.
3. Run `just release-check VERSION`.
4. Commit the version and the lock file.
5. Run `just release VERSION` from a clean `main` branch.

The release command checks the release, creates the tag, and pushes it. The
GitHub release workflow then publishes the archives, and after that the
formula in [racetozero/homebrew-tap](https://github.com/racetozero/homebrew-tap).
On Linux the formula uses the static musl builds.

The workflow writes to the tap with a deploy key in the
`HOMEBREW_TAP_DEPLOY_KEY` repository secret. Set or rotate it from 1Password
with the `op` CLI:

```bash
just release-secrets
```

## License

MIT.
