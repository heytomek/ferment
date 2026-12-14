#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# Installs each tap package with brew, fm and zerobrew (zb) from a clean
# state and records whether it installed and whether it works: an installed
# program starts (`--version`, `version`, `--help` or `-h`) without a loader
# or exec error. Packages without programs count as working once installed.
#
# Input lists (one per line): /target/shootout-formulae.txt ("name kind"),
# /target/shootout-casks.txt ("user/repo/token"). Output: $OUT (default
# /target/shootout.tsv). TOOLS (default "brew fm zb") selects the tools.
#
#   docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target \
#     -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/tap-shootout.sh
set -uo pipefail

export CARGO_TARGET_DIR=/target HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 \
  HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_ANALYTICS=1
export ZEROBREW_ROOT=/home/linuxbrew/zb ZEROBREW_PREFIX=/home/linuxbrew/zbp ZEROBREW_API_AUTO_UPDATE_SECS=99999999
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true
(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -1)
tools=" ${TOOLS:-brew fm zb} "
uses() { case $tools in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
if uses zb; then
  (cd /src/target/zerobrew-src && RUSTUP_TOOLCHAIN=stable CARGO_TARGET_DIR=/target/zb \
    cargo build --release --locked -p zb_cli 2>&1 | tail -1)
fi
fm=/target/release/fm
zb=/target/zb/release/zb
prefix=$(brew --prefix)
mkdir -p "$ZEROBREW_ROOT" "$ZEROBREW_PREFIX"
"$fm" update >/dev/null 2>&1
"$zb" update >/dev/null 2>&1
out=${OUT:-/target/shootout.tsv}
printf 'package\tkind\ttool\tinstalled\tworks\tseconds\tnote\n' > "$out"

# works <dir with programs>...: 0 when the first program starts.
works() {
  local program=""
  for dir in "$@"; do
    program=$(find "$dir" -maxdepth 1 \( -type f -o -type l \) 2>/dev/null | LC_ALL=C sort | head -1)
    [ -n "$program" ] && break
  done
  [ -z "$program" ] && { echo "no program"; return 0; }
  # A file brew or fm left without exec permission (a macOS binary on Linux) does not work.
  [ -x "$program" ] || { echo "$(basename "$program"): not executable"; return 1; }
  local arg output code
  for arg in --version version --help -h; do
    output=$(timeout 10 "$program" "$arg" </dev/null 2>&1); code=$?
    if printf '%s' "$output" | grep -qiE "error while loading shared libraries|cannot execute|required file not found|exec format error|@@HOMEBREW"; then
      echo "$(basename "$program"): $(printf '%s' "$output" | head -1 | cut -c1-80)"; return 1
    fi
    if [ "$code" -eq 0 ] || { [ "$code" -ne 126 ] && [ "$code" -ne 127 ] && [ "$code" -ne 124 ] && [ -n "$output" ]; }; then
      echo "$(basename "$program") $arg"; return 0
    fi
  done
  echo "$(basename "$program"): exit $code"; return 1
}

# record <package> <kind> <tool> <installed 0/1> <works dirs...>
record() {
  local package=$1 kind=$2 tool=$3 installed=$4 seconds=$5; shift 5
  local ok=0 note
  if [ "$installed" = 1 ]; then
    if note=$(works "$@"); then ok=1; fi
  else
    note=$(tail -c 300 /tmp/install.log | tr '\n\t' '  ' | sed 's/  */ /g' | cut -c1-160)
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$package" "$kind" "$tool" "$installed" "$ok" "$seconds" "$note" >> "$out"
  echo "$tool $package: installed=$installed works=$ok ${seconds}s $note"
}

run() { # run <seconds limit> <command...>: exit code into $code, time into $seconds
  local limit=$1; shift
  local start; start=$(date +%s)
  timeout "$limit" "$@" < /dev/null > /tmp/install.log 2>&1; code=$?
  seconds=$(( $(date +%s) - start ))
}

# Downloads, build directories and package-manager caches of the last package
# go, so large builds do not fill the disk. The API caches (brew's and fm's
# `api` directories) stay: without them the next install cannot resolve names.
cleanup() {
  local cache="${HOME:?}/.cache/Homebrew"
  find "$cache" -mindepth 1 -maxdepth 1 ! -name api ! -name api-source -exec rm -rf {} + 2>/dev/null
  rm -rf "${ZEROBREW_ROOT:?}/cache" "${ZEROBREW_ROOT:?}/downloads" 2>/dev/null
  rm -rf /tmp/tmp* /tmp/ferment-* /tmp/homebrew* /var/tmp/homebrew* /var/tmp/ferment-* 2>/dev/null
  "$zb" gc >/dev/null 2>&1
  brew cleanup --prune=all -s >/dev/null 2>&1
}

kegbins() { # kegbins <cellar> <name>
  local keg; keg=$(ls -d "$1/$2"/*/ 2>/dev/null | head -1)
  [ -n "$keg" ] && echo "${keg}bin ${keg}sbin ${keg}libexec/bin"
}

# Lists come in on fd 3: the installers read stdin.
while read -r package kind <&3; do
  [ -z "$package" ] && continue
  name=${package##*/}
  echo "==> $package ($kind)"
  if uses brew; then
  run 1800 brew install "$package"
  installed=$([ "$code" = 0 ] && [ -d "$prefix/Cellar/$name" ] && echo 1 || echo 0)
  # shellcheck disable=SC2046
  record "$package" "$kind" brew "$installed" "$seconds" $(kegbins "$prefix/Cellar" "$name")
  brew uninstall --force --ignore-dependencies "$name" >/dev/null 2>&1; brew autoremove >/dev/null 2>&1
  fi
  if uses fm; then
  run 1800 "$fm" install "$package"
  installed=$([ "$code" = 0 ] && [ -d "$prefix/Cellar/$name" ] && echo 1 || echo 0)
  # shellcheck disable=SC2046
  record "$package" "$kind" fm "$installed" "$seconds" $(kegbins "$prefix/Cellar" "$name")
  "$fm" uninstall --force --ignore-dependencies "$name" >/dev/null 2>&1; "$fm" autoremove >/dev/null 2>&1
  fi
  if uses zb; then
  run 1800 "$zb" install "$package"
  installed=$([ "$code" = 0 ] && [ -d "$ZEROBREW_PREFIX/Cellar/$name" ] && echo 1 || echo 0)
  # shellcheck disable=SC2046
  record "$package" "$kind" zb "$installed" "$seconds" $(kegbins "$ZEROBREW_PREFIX/Cellar" "$name")
  "$zb" uninstall "$name" >/dev/null 2>&1
  fi
  cleanup
done 3< /target/shootout-formulae.txt

newbins() { # programs added to <bin dir> since /tmp/bins.before
  comm -13 /tmp/bins.before <(ls "$1" 2>/dev/null | LC_ALL=C sort) | head -1
}

while read -r package <&3; do
  [ -z "$package" ] && continue
  token=${package##*/}
  echo "==> $package (cask)"
  for tool in $tools; do
    case $tool in
      brew) bin=$prefix/bin; cmd=(brew install --cask "$package") ;;
      fm) bin=$prefix/bin; cmd=("$fm" install --cask "$package") ;;
      zb) bin=$ZEROBREW_PREFIX/bin; cmd=("$zb" install "cask:$package") ;;
    esac
    ls "$bin" 2>/dev/null | LC_ALL=C sort > /tmp/bins.before
    run 900 "${cmd[@]}"
    added=$(newbins "$bin")
    installed=$([ "$code" = 0 ] && echo 1 || echo 0)
    mkdir -p /tmp/caskbin; rm -f /tmp/caskbin/*
    [ -n "$added" ] && ln -sf "$bin/$added" /tmp/caskbin/
    record "$package" cask "$tool" "$installed" "$seconds" /tmp/caskbin
    case $tool in
      brew) brew uninstall --cask --force "$package" >/dev/null 2>&1 ;;
      fm) "$fm" uninstall --cask --force "$package" >/dev/null 2>&1 ;;
      zb) "$zb" uninstall "cask:$token" >/dev/null 2>&1 ;;
    esac
  done
  cleanup
done 3< /target/shootout-casks.txt
echo "done: $out"
