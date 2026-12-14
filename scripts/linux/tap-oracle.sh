#!/usr/bin/env bash
# Runs inside the ferment-linux container (see scripts/linux/Dockerfile).
# Taps every directory of the tap corpus (target/tap-corpus, see ExecPlan
# fm-0011) by linking it into brew's Taps directory, then writes brew's and
# fm's `info --json=v2` objects for every formula and cask to
# /target/oracle/{brew,fm}.jsonl for scripts/tap-oracle-diff.py.
#
#   docker run --rm -v "$PWD":/src:ro -v "$PWD/target/linux":/target \
#     -v "$PWD/target/linux-cargo":/home/linuxbrew/.cargo/registry \
#     ferment-linux bash /src/scripts/linux/tap-oracle.sh
set -uo pipefail

export CARGO_TARGET_DIR=/target HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_ANALYTICS=1
# The corpus taps are not trusted; both tools load them anyway for the comparison.
export HOMEBREW_NO_REQUIRE_TAP_TRUST=1
sudo chown -R "$(id -u)" /target /home/linuxbrew/.cargo/registry 2>/dev/null || true
(cd /src && cargo build --release -p ferment --locked 2>&1 | tail -1)
fm=/target/release/fm
taps="$(brew --repository)/Library/Taps"
out=/target/oracle
mkdir -p "$out"
"$fm" update >/dev/null 2>&1

for dir in /src/target/tap-corpus/*/; do
  base=$(basename "$dir")
  user=$(printf '%s' "${base%%_*}" | tr '[:upper:]' '[:lower:]')
  repo=$(printf '%s' "${base#*_}" | tr '[:upper:]' '[:lower:]')
  case $repo in homebrew-*) ;; *) repo="homebrew-$repo" ;; esac
  mkdir -p "$taps/$user"
  [ -e "$taps/$user/$repo" ] || ln -s "${dir%/}" "$taps/$user/$repo"
done
echo "tapped $(ls -d "$taps"/*/* | wc -l) directories"

start=$(date +%s)
brew ruby /src/scripts/linux/tap-oracle.rb "$out/brew.jsonl" 2>"$out/brew.stderr"
echo "brew: $(wc -l < "$out/brew.jsonl") packages in $(( $(date +%s) - start ))s"

start=$(date +%s)
: > "$out/fm.jsonl"
grep -o '"name":"[^"]*","kind":"[a-z]*"' "$out/brew.jsonl" | while IFS= read -r pair; do
  name=${pair#\"name\":\"}; name=${name%%\"*}
  kind=${pair##*\"kind\":\"}; kind=${kind%\"}
  flag=--formula; [ "$kind" = cask ] && flag=--cask
  json=$("$fm" info --json=v2 "$flag" "$name" 2>/tmp/fm.err | tr -d '\n')
  if [ -n "$json" ]; then
    printf '{"name":"%s","kind":"%s","info":%s}\n' "$name" "$kind" "$json"
  else
    err=$(head -c 300 /tmp/fm.err | tr '\n"\\' '   ')
    printf '{"name":"%s","kind":"%s","error":"%s"}\n' "$name" "$kind" "$err"
  fi
done >> "$out/fm.jsonl"
echo "fm: $(wc -l < "$out/fm.jsonl") packages in $(( $(date +%s) - start ))s"
