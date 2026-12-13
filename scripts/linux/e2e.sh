#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# Builds fm, checks that fm and brew interoperate on the default Linux prefix,
# and times cold and warm installs of both tools.
#
#   docker run --rm -v "$PWD":/src:ro -v ferment-target:/target -v ferment-cargo:/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/e2e.sh [formula...]
set -euo pipefail

formulae=("${@:-jq}")
export CARGO_TARGET_DIR=/target
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true

echo "==> Building fm (release)"
(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -3)
fm=/target/release/fm
"$fm" --version
brew --version | head -1

section() { printf '\n==> %s\n' "$*"; }
cache=$(brew --cache)
clean_downloads() { rm -rf "$cache/downloads" "$cache"/*--* 2>/dev/null || true; }

section "fm update (shares brew's API cache)"
"$fm" update

for formula in "${formulae[@]}"; do
  section "fm installs $formula; brew must see and remove it"
  "$fm" install "$formula"
  brew list --versions "$formula"
  brew info --json=v2 "$formula" | python3 -c 'import json,sys; f=json.load(sys.stdin)["formulae"][0]; print("brew sees installed:", [i["version"] for i in f["installed"]], "linked:", f["linked_keg"])'
  binary=$(brew list "$formula" | grep '/bin/' | head -1 || true)
  [ -n "$binary" ] && "$binary" --version 2>&1 | head -1 || true
  brew uninstall --ignore-dependencies "$formula"
  "$fm" autoremove >/dev/null || true

  section "brew installs $formula; fm must see and remove it"
  brew install --quiet "$formula" >/dev/null
  "$fm" list --versions "$formula"
  "$fm" uninstall --ignore-dependencies "$formula"
  brew autoremove >/dev/null || true

  section "Prefix layout: brew vs fm for $formula"
  brew install --quiet "$formula" >/dev/null
  (cd /home/linuxbrew/.linuxbrew && find bin lib include share opt Cellar -maxdepth 4 2>/dev/null | grep -v INSTALL_RECEIPT | sort) > /tmp/brew-tree
  brew uninstall --quiet --ignore-dependencies "$formula" >/dev/null; brew autoremove >/dev/null || true
  "$fm" install -q "$formula"
  (cd /home/linuxbrew/.linuxbrew && find bin lib include share opt Cellar -maxdepth 4 2>/dev/null | grep -v INSTALL_RECEIPT | sort) > /tmp/fm-tree
  if diff /tmp/brew-tree /tmp/fm-tree; then echo "identical layout"; fi
  "$fm" uninstall -q --ignore-dependencies "$formula"; "$fm" autoremove >/dev/null || true

  section "Timing $formula (cold = empty download cache, warm = cached)"
  deps=$(brew deps "$formula" | tr '\n' ' ')
  reset() { brew uninstall --quiet --force --ignore-dependencies "$formula" $deps >/dev/null 2>&1 || true; }
  reset; clean_downloads
  /usr/bin/time -f "brew cold %es" brew install --quiet "$formula" >/dev/null
  reset
  /usr/bin/time -f "brew warm %es" brew install --quiet "$formula" >/dev/null
  reset; clean_downloads
  /usr/bin/time -f "fm cold %es" "$fm" install -q "$formula"
  reset
  /usr/bin/time -f "fm warm %es" "$fm" install -q "$formula"
  reset
done

section "Read-only commands (hyperfine)"
brew install --quiet "${formulae[0]}" >/dev/null
hyperfine -N --warmup 2 --runs 10 "brew info ${formulae[0]}" "$fm info ${formulae[0]}" "brew list --versions" "$fm list --versions" "brew deps --tree ${formulae[0]}" "$fm deps --tree ${formulae[0]}" 2>&1 | grep -E "Benchmark|Time"
