#!/usr/bin/env bash
# Quick interop and timing check inside the ferment-linux container.
#   docker run --rm -v ferment-target:/target -v "$PWD":/src:ro ferment-linux bash /src/scripts/linux/interop.sh jq
set -u
fm=/target/release/fm
formula=${1:-jq}
cache=$(brew --cache)
now() { date +%s%N; }
ms() { echo $(( ($2 - $1) / 1000000 ))ms; }
deps=$(brew deps "$formula" | tr '\n' ' ')
reset() { brew uninstall --force --ignore-dependencies "$formula" $deps >/dev/null 2>&1; rm -f /home/linuxbrew/.linuxbrew/lib/ld.so; true; }
echo "== fm installs $formula on a fresh prefix, binary runs, brew sees and removes it"
reset; "$fm" install -q "$formula" && "/home/linuxbrew/.linuxbrew/bin/$formula" --version 2>&1 | head -1
brew list --versions "$formula" $deps
brew uninstall "$formula" $deps >/dev/null && echo "brew removed fm's kegs"
echo "== brew installs, fm removes"
brew install --quiet "$formula" >/dev/null 2>&1; "$fm" uninstall -q "$formula" $deps && echo "fm removed brew's kegs"; ls /home/linuxbrew/.linuxbrew/Cellar
for tool in brew fm; do
  if [ "$tool" = brew ]; then cmd="brew install --quiet $formula"; else cmd="$fm install -q $formula"; fi
  for run in 1 2 3; do
    reset; rm -rf "$cache/downloads"; s=$(now); $cmd >/dev/null 2>&1; e=$(now); cold=$(ms $s $e)
    reset; s=$(now); $cmd >/dev/null 2>&1; e=$(now); echo "$tool run $run: cold $cold warm $(ms $s $e)"
  done
done
