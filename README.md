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
| jq | 2.41 s 79 MB / 1.62 s 79 MB | 0.46 s 15 MB / 0.01 s 8.8 MB | **0.36 s 12 MB** / 0.01 s 8.6 MB (tie) |
| wget | 15.9 s 91 MB / 13.7 s 90 MB | 3.71 s 48 MB / 0.52 s 14.3 MB | **3.44 s 22 MB / 0.32 s** 13.7 MB (tie) |
| go | 10.4 s 85 MB / 3.53 s 101 MB | 7.14 s 96 MB / **0.16 s 8.9 MB** | **6.11 s 14 MB** / 0.56 s 9.2 MB |
| python@3.13 | 17.4 s 95 MB / 18.3 s 94 MB | 4.30 s 51 MB / 0.39 s **12.8 MB** | 4.40 s (tie) **22 MB** / **0.32 s** 13.7 MB |

macOS 27 (Apple Silicon, both in scratch prefixes, which is degraded for zerobrew; brew is not run because it
may only use `/opt/homebrew`), hyperfine medians of 5:

| Install | zerobrew cold / warm | ferment cold / warm (store) / warm (bottle only) |
|---|---|---|
| jq | 627 ms 23 MB / 109 ms 17 MB | 394 ms 18 MB / 8 ms 11 MB / 17 ms 12 MB |
| libheif (13 kegs) | 2.31 s 57 MB / 157 ms 19 MB | 2.24 s 25 MB / 39 ms 11 MB / 127 ms 18 MB |
| sdl2_image (23 kegs) | 3.54 s 55 MB / 189 ms 18 MB | 3.39 s 25 MB / 68 ms 12 MB / 238 ms 19 MB |
| go | 9.21 s 91 MB / 261 ms 17 MB | 6.36 s 22 MB / 148 ms 9 MB / 943 ms 15 MB |

Bold marks a win larger than the run-to-run spread; "tie" marks a difference inside it. Where zerobrew still
wins: on Linux file systems without copy-on-write it reinstalls from a hard-linked store (go 0.16 s against
ferment's 0.56 s unpack), and its warm peak RSS is 0.2-0.8 MB lower for go and python@3.13. ferment does not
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

- Bottles only: formulae without a bottle for your platform need `brew install --build-from-source`.
- Third-party taps: ferment evaluates tap formulae and casks with a Ruby subset (no Ruby interpreter).
  It pours tap bottles, installs prebuilt-binary formulae and casks itself (on macOS and Linux), and
  hands formulae that compile from source, or use Ruby outside the subset, to the `brew` of the same
  prefix. Without brew those stop with an error that says how to get it. Tap trust follows brew 7
  (`trust.json` is shared; `fm trust`, `fm untrust`, `HOMEBREW_NO_REQUIRE_TAP_TRUST`).
  On a corpus of 476 public taps, 80% of formula files and 95% of cask files load in ferment, and for
  those, `fm info --json=v2` equals `brew info --json=v2` for 98% of formulae and 96% of casks
  (`scripts/linux/tap-oracle.sh`).
- `fm self-update` updates ferment; `fm update` refreshes package data, as `brew update` does.
- `fm uninstall` keeps the keg's store entry (on copy-on-write file systems), so it frees less disk space
  than `brew uninstall` until `fm cleanup` prunes entries unused for `HOMEBREW_CLEANUP_MAX_AGE_DAYS`
  (120 days by default); `fm cleanup --prune=all` removes them all.
- Developer commands (`edit`, `create`, `audit`, `livecheck`, `test`, `cat`, ...) and external `brew-*`
  commands are handed to the real `brew` of the same prefix when it is installed
  (`FERMENT_NO_BREW_FALLBACK=1` turns this off).
- To make scripts use ferment, `alias brew=fm` (or put a `brew` symlink to `fm` early in `PATH`).

## Development

```sh
just check          # fmt, clippy -D warnings, nextest
just build          # release build (fat LTO)
docker build -t ferment-linux scripts/linux   # Linux test bed with real Homebrew
```

## License

MIT
