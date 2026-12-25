#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cp -R formal/access-rule "$scratch/specs"
cd "$scratch"
curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 \
  https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar -o tla2tools.jar
echo '9b36e67cd0e1200c7c9cb7cb33ee3b23ace9df55d15e90a9a939f04a5a771ea1  tla2tools.jar' | shasum -a 256 -c -
check_model() {
  java -Xmx1g -cp tla2tools.jar tlc2.TLC -workers 2 -config "specs/$1.cfg" "specs/$1.tla"
}
check_model AccessRule > model.log || { tail -40 model.log; exit 1; }
grep -F 'Model checking completed. No error has been found.' model.log
if check_model AccessRuleBroken > control.log; then
  echo "The deliberately broken model passed." >&2
  exit 1
fi
grep -F 'Error: Invariant Safety is violated' control.log
