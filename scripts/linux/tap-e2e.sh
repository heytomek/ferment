#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# Installs each tap formula with fm and then with brew from the same empty
# state, and diffs the kegs (paths, modes, content hashes, link targets)
# and the links in the prefix. Source builds must be handed to brew.
#
#   docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target \
#     -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/tap-e2e.sh chenrui333/tap/cmdperf
set -uo pipefail

export CARGO_TARGET_DIR=/target HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_ANALYTICS=1
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true
(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -1)
fm=/target/release/fm
prefix=$(brew --prefix)
"$fm" update >/dev/null 2>&1

# Keg and prefix links, without receipts, SBOMs (brew rewrites them), the
# copied formula file and caches. ELF files compare by what the loader reads
# (interpreter, NEEDED, RPATH/RUNPATH, SONAME): fm's ELF writer and brew's
# patchelf lay out the same result differently.
fingerprint() {
  if [ "$(head -c4 "$1" | od -An -c | tr -d ' ')" = '177ELF' ]; then
    { readelf -l "$1" 2>/dev/null | grep -A1 INTERP | tail -1 | tr -s ' '; readelf -d "$1" 2>/dev/null | grep -E 'NEEDED|RPATH|RUNPATH|SONAME' | tr -s ' '; } | sha256sum | sed 's/^/elf:/' | cut -c1-20
  else
    sha256sum < "$1" | cut -c1-16
  fi
}
export -f fingerprint
snapshot() {
  (cd "$prefix" && find Cellar Caskroom opt bin sbin lib include share etc \( -name INSTALL_RECEIPT.json -o -name sbom.spdx.json -o -name .brew -o -name .metadata -o -name __pycache__ \) -prune \
      -o \( -type f -printf '%p f %m ' -exec bash -c 'fingerprint "$1"' _ {} \; \) \
      -o \( -type l -printf '%p l %l\n' \) -o \( -type d -printf '%p d %m\n' \) 2>/dev/null) | LC_ALL=C sort > "$1"
}

for formula in "$@"; do
  name=${formula##*/}
  printf '\n==> %s\n' "$formula"
  snapshot /tmp/before
  start=$(date +%s%N)
  "$fm" install "$formula" 2>&1 | tail -4
  echo "fm: $(( ($(date +%s%N) - start) / 1000000 ))ms"
  snapshot /tmp/fm
  receipt=$(ls "$prefix"/Cellar/"$name"/*/INSTALL_RECEIPT.json 2>/dev/null | head -1)
  [ -n "$receipt" ] && grep -o '"poured_from_bottle":[a-z]*\|"homebrew_version":"[^"]*"' "$receipt" | tr '\n' ' ' && echo
  "$fm" uninstall -q --force --ignore-dependencies "$name" >/dev/null 2>&1
  "$fm" autoremove -q >/dev/null 2>&1 || true
  start=$(date +%s%N)
  brew install "$formula" >/dev/null 2>&1 || echo "brew install failed"
  echo "brew: $(( ($(date +%s%N) - start) / 1000000 ))ms"
  snapshot /tmp/brew
  if diff /tmp/brew /tmp/fm > /tmp/diff; then
    echo "IDENTICAL: fm and brew leave the same files and links"
  else
    echo "DIFFERENT (< brew, > fm), without brew's own unzip/bzip2 helpers:"
    grep -Ev ' (Cellar|opt)/(bzip2|unzip)\b|^[0-9,]+[acd][0-9,]+$|^---$' /tmp/diff | head -40
  fi
  brew uninstall -q --force --ignore-dependencies "$name" >/dev/null 2>&1
  brew autoremove -q >/dev/null 2>&1 || true
done
