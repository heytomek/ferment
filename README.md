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

- **One signed index, read in microseconds.** `fm update` downloads Homebrew's per-platform
  `packages.<tag>.jws.json` (4 MB gzip), verifies its RSA-PSS signature once, and writes a compact binary
  index. Queries read a 1.5 MB table and parse one record on demand; no Ruby start-up, no JSON tree.
- **Download, verify and unpack in one pass.** Bottles stream over HTTP/2; each chunk is hashed and fed to
  gunzip and tar while the rest arrives. Cached bottles are hashed and inflated in parallel with libdeflate,
  and their files are written in parallel.
- **Relocation without subprocesses.** Mach-O load commands, ELF RPATH/interpreter and text placeholders
  are rewritten in place, touching only changed bytes. Ad-hoc code signatures are re-hashed in place instead
  of running `codesign` (about 38 ms per file).
- **No database.** The Cellar is the state, exactly as for brew.

Measured (details and method in the performance plan; brew 7.0.21):

| Workload | brew | ferment |
|---|---|---|
| Linux, `install jq`, cold / warm | 2.2 s / 1.6 s | 0.35 s / 0.01 s |
| Linux, `install wget` (cold / warm) | 15.2 s / 16.6 s | 3.4 s / 0.32 s |
| Linux, `install python@3.13` (cold / warm) | 17.5 s / 14.6 s | 4.2 s / 0.38 s |
| macOS, `install jq`, cold / warm | n/a | 0.37 s / 0.03 s |
| macOS, `install sdl2_image` (23 kegs, 36 MB), cold / warm | n/a | 3.4 s (link speed) / 0.24 s |
| Linux, `info jq` / `deps --tree jq` | 202 ms / 231 ms | 0.9 ms / 0.7 ms |
| macOS, `info wget` / `outdated` / `deps --tree git` (141 kegs) | 981 / 721 / 360 ms | 31 / 14 / 8 ms |

On Linux, the prefix layout after `fm install` is identical to brew's, and each tool can uninstall what
the other installed.

Against [zerobrew](https://github.com/zerobrewhq/zerobrew) 0.4.2 (macOS, both in scratch prefixes, zerobrew's
own cold/warm method, its index refresh turned off, hyperfine means):

| Workload | zerobrew | ferment |
|---|---|---|
| `install jq`, cold / warm | 604 ms / 113 ms | 376 ms / 18 ms |
| `install libheif` (13 kegs), cold / warm | 2.42 s / 213 ms | 2.54 s / 180 ms |
| `install sdl2_image` (23 kegs), cold / warm | 3.80 s / 197 ms | 3.64 s / 210 ms |
| `list` / `info libheif` / `outdated` | 106 / 101 / 108 ms | 5.0 / 5.6 / 7.3 ms |

Large cold installs are network-bound for both. zerobrew keeps an unpacked, relocated copy of every bottle and
clones it on reinstall, so it uses more disk; ferment unpacks the cached bottle again, holding up to 512 MB of
bottles in memory for speed (160 MB for sdl2_image against zerobrew's 18 MB) and streaming any larger bottle
(llvm@21: 410 MB peak).

## Works behind corporate proxies

TLS uses the operating system's certificate store (`rustls-platform-verifier`), so roots installed by an
MDM profile or a TLS-inspecting proxy such as Netskope or Zscaler are trusted. Extra PEM bundles in
`HOMEBREW_CA_CERTIFICATES`, `SSL_CERT_FILE`, `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE` or
`NODE_EXTRA_CA_CERTS` are added. `HTTPS_PROXY`/`NO_PROXY` are honoured.

## Differences from brew

- Bottles only: formulae without a bottle for your platform need `brew install --build-from-source`.
- Tap formulae and casks are evaluated with a Ruby subset (no Ruby interpreter). Every formula and cask in
  the common cargo-dist, GoReleaser and HashiCorp tap styles works; unsupported Ruby stops with the line
  number and a hint.
- `fm self-update` updates ferment; `fm update` refreshes package data, as `brew update` does.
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
