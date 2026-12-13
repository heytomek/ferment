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

Measured so far (see `.github` CI and `scripts/linux/interop.sh`): `jq` on Linux installs cold in about
0.5 s and warm in 25–90 ms with ferment, against 2.8 s and 2.2 s or more with brew; a warm install of
`sdl2_image` with 23 kegs takes about 0.3 s on an Apple Silicon Mac.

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

## Development

```sh
just check          # fmt, clippy -D warnings, nextest
just build          # release build (fat LTO)
docker build -t ferment-linux scripts/linux   # Linux test bed with real Homebrew
```

## License

MIT
