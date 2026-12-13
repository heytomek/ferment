#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# For each formula, pours the bottle without its post-install step, then runs
# the post-install step once with fm and once with brew from the same state,
# and diffs every file, symlink and mode the two runs leave in the prefix.
#
#   docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target \
#     -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/postinstall-diff.sh gcc python@3.11
set -euo pipefail

export CARGO_TARGET_DIR=/target HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true
(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -2)
fm=/target/release/fm
prefix=$(brew --prefix)
"$fm" update >/dev/null

# Path, type, mode and content hash (or link target) of everything in the prefix
# except the package metadata that brew and fm both rewrite with timestamps.
snapshot() {
  (cd "$prefix" && find . \( -path ./Homebrew -o -path ./var/homebrew -o -name INSTALL_RECEIPT.json -o -name __pycache__ \) -prune \
      -o \( -type f -printf '%p f %m ' -exec sh -c 'sha256sum < "$1" | cut -c1-16' _ {} \; \) \
      -o \( -type l -printf '%p l %l\n' \) -o \( -type d -printf '%p d %m\n' \)) | LC_ALL=C sort > "$1"
}

for formula in "$@"; do
  printf '\n==> %s\n' "$formula"
  "$fm" install -q --skip-post-install "$formula"
  snapshot /tmp/base
  start=$(date +%s%N)
  "$fm" postinstall "$formula"
  echo "fm postinstall $(( ($(date +%s%N) - start) / 1000000 ))ms"
  snapshot /tmp/fm

  # Back to the base state: remove what fm's step added outside and inside the keg.
  LC_ALL=C comm -13 <(cut -d' ' -f1 /tmp/base | LC_ALL=C sort) <(cut -d' ' -f1 /tmp/fm | LC_ALL=C sort) | LC_ALL=C sort -r | while read -r path; do
    rm -rf "${prefix:?}/$path"
  done
  "$fm" reinstall -q --skip-post-install "$formula"
  snapshot /tmp/reset
  if ! diff /tmp/base /tmp/reset > /tmp/reset.diff; then echo "reset differs from base:"; head -20 /tmp/reset.diff; fi

  start=$(date +%s%N)
  brew postinstall "$formula"
  echo "brew postinstall $(( ($(date +%s%N) - start) / 1000000 ))ms"
  snapshot /tmp/brew

  echo "added by fm: $(LC_ALL=C comm -13 /tmp/base /tmp/fm | wc -l) entries, by brew: $(LC_ALL=C comm -13 /tmp/base /tmp/brew | wc -l) entries"
  if diff /tmp/brew /tmp/fm > /tmp/diff; then
    echo "IDENTICAL: fm and brew post-install results match"
  else
    echo "DIFFERENT (< brew, > fm):"; head -40 /tmp/diff
  fi
  "$fm" uninstall -q --force --ignore-dependencies "$formula"
  "$fm" autoremove -q >/dev/null 2>&1 || true
  rm -rf "$(brew --cache)/downloads"
done
