#!/usr/bin/env bash
# Compares zerobrew (zb) and fm on macOS: wall time and peak RSS, cold and
# warm, hyperfine medians. brew is not run: it may only use the real
# /opt/homebrew. Both tools install into scratch prefixes, which is
# degraded for zb (it cannot rewrite /opt/homebrew strings into a longer
# prefix); the Linux container (scripts/linux/compare.sh) is the comparison
# where every tool uses its native prefix.
#
#   SCRATCH=/some/empty/dir ZB=/path/to/zb scripts/compare-macos.sh jq sdl2_image go
#
#   cold     = nothing cached (zb: `zb reset`; fm: no downloads, no store)
#   warm     = zb's meaning: reinstall after uninstall, its store kept
#   fm warm (bottle) = bottle cached, fm's keg store cleared
set -euo pipefail

: "${SCRATCH:?set SCRATCH to an empty scratch directory}"
: "${ZB:?set ZB to a zerobrew binary built from source}"
runs=${RUNS:-5}
fm=${FM:-$(cd "$(dirname "$0")/.." && pwd)/target/release/fm}
export ZEROBREW_ROOT=$SCRATCH/zbroot ZEROBREW_PREFIX=$SCRATCH/zbprefix ZEROBREW_API_AUTO_UPDATE_SECS=99999999
export FERMENT_PREFIX=$SCRATCH/fmprefix HOMEBREW_CACHE=$SCRATCH/fmcache HOMEBREW_NO_AUTO_UPDATE=1
unset HOMEBREW_PREFIX HOMEBREW_CELLAR HOMEBREW_REPOSITORY
mkdir -p "$ZEROBREW_ROOT" "$ZEROBREW_PREFIX" "$HOMEBREW_CACHE"
"$ZB" update >/dev/null 2>&1
"$fm" update >/dev/null

json=$(mktemp)
# bench <label> <prepare> <command>: prints median wall time and median peak RSS.
bench() {
  hyperfine -N --runs "$runs" --prepare "$2" --export-json "$json" "$3" >/dev/null 2>&1 || { echo "$1: FAILED"; return; }
  python3 -I -c '
import json, sys
s = json.load(open(sys.argv[2]))["results"][0]["summary"]
ms = s["time_wall_clock"]["median"] * 1000
mb = s["memory_peak_resident"]["median"] / 1048576
print(f"{sys.argv[1]:<30} {ms:9.1f} ms {mb:7.1f} MB")
' "$1" "$json"
}

for f in "$@"; do
  echo "==> $f"
  zreset="sh -c '$ZB reset -y >/dev/null 2>&1; mkdir -p $ZEROBREW_ROOT $ZEROBREW_PREFIX; $ZB update >/dev/null 2>&1'"
  bench "zb cold $f" "$zreset" "$ZB install $f"
  bench "zb warm $f" "$ZB uninstall --all" "$ZB install $f"
  sh -c "$zreset"
  fclean="rm -rf ${FERMENT_PREFIX:?} ${HOMEBREW_CACHE:?}/downloads"
  bench "fm cold $f" "$fclean" "$fm install -q $f"
  bench "fm warm (bottle) $f" "rm -rf ${FERMENT_PREFIX:?}" "$fm install -q $f"
  all="$f $("$fm" deps "$f" 2>/dev/null | tr '\n' ' ')"
  bench "fm warm (store) $f" "$fm uninstall -q --force --ignore-dependencies $all" "$fm install -q $f"
done
rm -f "$json"
