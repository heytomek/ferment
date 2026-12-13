#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# Compares brew, zerobrew (zb) and fm: wall time and peak RSS for cold and
# warm installs, median of RUNS runs (default 3).
#
#   brew warm = bottle in the download cache
#   zb warm   = zerobrew's own meaning: `zb uninstall --all` keeps its store
#   fm warm   = bottle in the download cache (fm's keg store, if present, is
#               cleared first); fm store-warm = keg store kept
#
# zerobrew source must be at target/zerobrew-src (Colima only shares $HOME).
#
#   docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target \
#     -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/compare.sh jq wget go
set -uo pipefail

formulae=("${@:-jq}")
runs=${RUNS:-3}
export CARGO_TARGET_DIR=/target HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1
export ZEROBREW_ROOT=/home/linuxbrew/zb ZEROBREW_PREFIX=/home/linuxbrew/zbp ZEROBREW_API_AUTO_UPDATE_SECS=99999999
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true

(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -1)
(cd /src/target/zerobrew-src && RUSTUP_TOOLCHAIN=stable CARGO_TARGET_DIR=/target/zb \
  cargo build --release --locked -p zb_cli 2>&1 | tail -1)
fm=/target/release/fm
zb=/target/zb/release/zb
cache=$(brew --cache)
brew install --quiet gnu-time >/dev/null 2>&1
gtime=$(brew --prefix gnu-time)/bin/time
[ -x "$gtime" ] || { echo "GNU time did not install; check the network in the container"; exit 1; }
"$fm" update >/dev/null
mkdir -p "$ZEROBREW_ROOT" "$ZEROBREW_PREFIX"
"$zb" update >/dev/null 2>&1

# measure <label> <prepare command> <command...>: RUNS runs, prints medians.
measure() {
  local label=$1 prepare=$2; shift 2
  local times=() rss=() i
  for ((i = 0; i < runs; i++)); do
    bash -c "$prepare" >/dev/null 2>&1
    if ! "$gtime" -f "%e %M" -o /tmp/gtime "$@" >/tmp/out 2>&1; then
      echo "$label: FAILED"; tail -3 /tmp/out; return
    fi
    read -r secs kb < <(tail -1 /tmp/gtime)
    times+=("$secs"); rss+=("$((kb / 1024))")
  done
  local t r
  t=$(printf '%s\n' "${times[@]}" | sort -n | sed -n "$(((runs + 1) / 2))p")
  r=$(printf '%s\n' "${rss[@]}" | sort -n | sed -n "$(((runs + 1) / 2))p")
  printf '%-34s %8.2f s %6d MB   (time %s; MB %s)\n' "$label" "$t" "$r" "${times[*]}" "${rss[*]}"
}

for f in "${formulae[@]}"; do
  echo "==> $f"
  deps=$(brew deps "$f" | tr '\n' ' ')
  reset="brew uninstall --force --ignore-dependencies $f $deps"
  clean="rm -rf '${cache:?}/downloads' '${cache:?}/ferment/kegs'; find '${cache:?}' -maxdepth 1 -name '*--*' -delete"
  nostore="rm -rf '${cache:?}/ferment/kegs'"
  measure "brew cold $f" "$reset; $clean" brew install --quiet "$f"
  measure "brew warm (bottle) $f" "$reset" brew install --quiet "$f"
  measure "fm cold $f" "$reset; $clean" "$fm" install -q "$f"
  measure "fm warm (bottle) $f" "$reset; $nostore" "$fm" install -q "$f"
  measure "fm warm (store) $f" "$reset" "$fm" install -q "$f"
  bash -c "$reset; $clean" >/dev/null 2>&1
  zreset="'$zb' reset -y; mkdir -p '$ZEROBREW_ROOT' '$ZEROBREW_PREFIX'; '$zb' update"
  measure "zb cold $f" "$zreset" "$zb" install "$f"
  measure "zb warm (store) $f" "'$zb' uninstall --all" "$zb" install "$f"
  bash -c "$zreset" >/dev/null 2>&1
done
