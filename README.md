# ferment

ferment (`fm`, or `ferment`) is a drop-in replacement for [Homebrew](https://brew.sh) on macOS and Linux,
written from scratch in Rust. It reads and writes the same prefix, Cellar, Caskroom, download cache and
`INSTALL_RECEIPT.json` files as `brew`, so the two tools can be used side by side or swapped at any time.

## Install

```sh
# With Homebrew (or with ferment itself, once installed)
brew install racetozero/tap/ferment

# Without Homebrew: installs fm and ferment into ~/.local/bin
curl -fsSL https://raw.githubusercontent.com/racetozero/ferment/main/install.sh | sh
```

Script installs update themselves with `fm self-update`. Installs managed by a package manager update with
`fm upgrade racetozero/tap/ferment`.

## Use it like brew

```sh
fm update                      # refresh the signed package list
fm install wget ripgrep        # formulae from bottles, dependencies in parallel
fm install --cask firefox      # casks: dmg, zip, pkg, fonts, binaries
fm install hashicorp/tap/vault # third-party taps
fm upgrade                     # everything outdated (formulae, casks, tap formulae)
fm uninstall wget
fm list --versions; fm info wget; fm search /^rip/; fm deps --tree git; fm outdated
fm services start postgresql@17
fm bundle                      # Brewfile install, check, dump, cleanup
fm doctor; fm vulns; fm cleanup; fm autoremove
eval "$(fm shellenv)"
```

Commands, flags, output formats, exit codes and `HOMEBREW_*` environment variables follow brew 7.

## Why it is fast

- **One signed index, read on demand.** `fm update` downloads Homebrew's per-platform
  `packages.<tag>.jws.json` (4 MB gzip), verifies its RSA-PSS signature once, and writes a compact binary
  index. A command reads only the tables it needs and parses one record; no Ruby start-up, no JSON tree.
- **Download, verify and unpack in one pass, in a few MiB.** Bottles stream over HTTP/2; each chunk is
  hashed, inflated and written while the rest arrives. Cached bottles take the same streaming path. Small
  files go to writer threads through one 8 MiB queue shared by all bottles, so memory does not grow with
  bottle size (llvm@21: 1.4 GB unpacked in 20 MB of RSS).
- **Relocation without subprocesses.** Mach-O load commands, ELF RPATH/interpreter and text placeholders
  are rewritten in place in bounded windows, touching only changed bytes. Ad-hoc code signatures are
  re-hashed page by page instead of running `codesign` (about 38 ms per file).
- **Reinstalls clone.** Each relocated keg is also cloned copy-on-write into `<prefix>/var/ferment/kegs`
  (APFS `clonefile`; `FICLONE` on btrfs/XFS). Installing the same bottle again clones it back instead of
  unpacking. The entries share data blocks with the installed keg, are never hard-linked to it, and are
  disposable: `fm cleanup` prunes them, and deleting them only makes the next install unpack again. On file
  systems without copy-on-write (ext4, Docker overlay) the store is off unless `FERMENT_KEG_STORE=1`.
- **No database.** The Cellar is the state, exactly as for brew.

### Against brew and zerobrew

Linux (Docker, arm64, every tool at its native prefix; brew 7.0.21, zerobrew 0.4.2 built from source with
its index refresh off), medians of 3 runs, wall time and peak RSS. Cold = nothing cached. Warm = brew's
meaning for brew and ferment (bottle cached), zerobrew's for zerobrew (its unpacked store kept after
`zb uninstall`); ferment's store is off on this file system.

| Install | brew cold / warm | zerobrew cold / warm | ferment cold / warm |
|---|---|---|---|
| jq | 2.24 s 79 MB / 1.57 s 79 MB | 0.49 s 15 MB / 0.01 s 8.8 MB | **0.36 s 12 MB** / 0.01 s 8.5 MB (tie) |
| wget | 15.9 s 91 MB / 13.8 s 89 MB | 3.94 s 50 MB / 0.54 s 14.3 MB | **3.40 s 22 MB** / 0.46 s 14.3 MB (tie) |
| go | 9.88 s 101 MB / 3.77 s 101 MB | 7.43 s 92 MB / **0.21 s 8.9 MB** | **6.06 s 15 MB** / 0.50 s 9.3 MB |
| python@3.13 | 16.9 s 100 MB / 19.4 s 95 MB | 4.32 s 51 MB / 0.36 s **12.9 MB** | **4.01 s 21 MB** / 0.32 s (tie) 13.9 MB |

macOS 27 (Apple Silicon, both in scratch prefixes, which is degraded for zerobrew; brew is not run because it
may only use `/opt/homebrew`), hyperfine medians of 5:

| Install | zerobrew cold / warm | ferment cold / warm (store) / warm (bottle only) |
|---|---|---|
| jq | 627 ms 23 MB / 109 ms 17 MB | 394 ms 18 MB / 8 ms 11 MB / 17 ms 12 MB |
| libheif (13 kegs) | 2.31 s 57 MB / 157 ms 19 MB | 2.24 s 25 MB / 39 ms 11 MB / 127 ms 18 MB |
| sdl2_image (23 kegs) | 3.54 s 55 MB / 189 ms 18 MB | 3.39 s 25 MB / 68 ms 12 MB / 238 ms 19 MB |
| go | 9.21 s 91 MB / 261 ms 17 MB | 6.36 s 22 MB / 148 ms 9 MB / 943 ms 15 MB |

Bold marks a win larger than the run-to-run spread; "tie" marks a difference inside it. Where zerobrew still
wins: on Linux file systems without copy-on-write it reinstalls from a hard-linked store (go 0.21 s against
ferment's 0.50 s unpack), and its warm peak RSS is 0.4-1.0 MB lower for go and python@3.13. ferment does not
hard-link kegs to a cache, because brew and post-install steps write into kegs in place. Cold installs of
large bottles are bound by the network for all three.

Read-only commands: Linux `info jq` / `deps --tree jq` 202 / 229 ms with brew, 3.2 / 2.8 ms with ferment;
macOS (141 kegs) `info wget` / `outdated` / `deps --tree git` 981 / 721 / 360 ms with brew, 31 / 14 / 8 ms
with ferment; zerobrew `list` / `info` / `outdated` about 100 ms each, ferment 5–7 ms.

On Linux, the prefix layout after `fm install` is identical to brew's, and each tool can uninstall what
the other installed. Reproduce with `scripts/linux/compare.sh` and `scripts/compare-macos.sh`.

## Works behind corporate proxies

TLS uses the operating system's certificate store (`rustls-platform-verifier`), so roots installed by an
MDM profile or a TLS-inspecting proxy such as Netskope or Zscaler are trusted. Extra PEM bundles in
`HOMEBREW_CA_CERTIFICATES`, `SSL_CERT_FILE`, `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE` or
`NODE_EXTRA_CA_CERTS` are added. `HTTPS_PROXY`/`NO_PROXY` are honoured.

## Differences from brew

- homebrew/core formulae install from bottles; `--build-from-source` for core formulae is not
  implemented yet.
- Third-party taps: ferment evaluates tap formulae and casks with its own Ruby interpreter; it never runs
  brew. It pours tap bottles, installs prebuilt-binary formulae and casks, and builds formulae from
  source the way brew does: build dependencies, patches, resources, git sources, a superenv with compiler
  wrappers, `std_*_args` (configure, CMake, cargo, Go, Meson, npm, pip, Cabal, Zig), Python virtualenvs,
  and brew's linkage fixing and cleaner. Tap files loaded with `require`/`require_relative`, base classes,
  modules, objects, regular expressions and `rescue` work, and cask `preflight`/`postflight` blocks run.
  Subversion and Mercurial downloads, a formula that reads another formula's version, and commands run
  while a formula loads (ferment refuses those on purpose) stop with an error that names the construct.
  Tap trust follows brew 7 (`trust.json` is shared; `fm trust`, `fm untrust`,
`HOMEBREW_NO_REQUIRE_TAP_TRUST`).
- `fm self-update` updates ferment; `fm update` refreshes package data, as `brew update` does.
- zerobrew's set-up commands also exist: `fm init` (prefix directories and the shell profile line),
  `fm gc` (empties the keg store), `fm reset` (deletes fm's caches; installed packages stay) and
  `fm install-alias` (a `brew` link next to fm).
- `fm uninstall` keeps the keg's store entry (on copy-on-write file systems), so it frees less disk space
  than `brew uninstall` until `fm cleanup` prunes entries unused for `HOMEBREW_CLEANUP_MAX_AGE_DAYS`
  (120 days by default); `fm cleanup --prune=all` removes them all.
- ferment never runs brew. Developer commands that ferment does not implement yet (`edit`, `audit`,
  `livecheck`, `test`, `cat`, ...) stop with an error; external commands (`brew-<name>` or `fm-<name>`
  executables on `PATH` or in a tap's `cmd/`) run directly. Homebrew's own Ruby tooling (`irb`, `ruby`,
  `rubocop`, `typecheck`, ...) does not exist in ferment.
- To make scripts use ferment, `alias brew=fm` (or put a `brew` symlink to `fm` early in `PATH`).

## Development

```sh
just check          # fmt, clippy -D warnings, nextest
just build          # release build (fat LTO)
docker build -t ferment-linux scripts/linux   # Linux test bed with real Homebrew
```

## License

MIT
