#!/usr/bin/env bash
# Build the guest page's wasm package (docs/relay.md, docs/web-connect.md).
#
#   scripts/guest_pkg.sh <out-dir>
#
# Compiles crates/rdx-guest-page for wasm32-unknown-unknown and binds it with the wasm-bindgen CLI of the
# version Cargo.lock pins. <out-dir> then holds rdx_guest_page.js and rdx_guest_page_bg.wasm: the package the
# relay's splice reads at run time (its --assets directory) and the site serves beside the page's scripts.
# Honours CARGO_TARGET_DIR. Used by scripts/site/web_assets.sh, scripts/relay/package.sh and the gate's
# guest-pkg step.
#
# Needs the wasm32-unknown-unknown target (rustup target add wasm32-unknown-unknown) and
# wasm-bindgen-cli at the pinned version (cargo install wasm-bindgen-cli --version <it> --locked).
set -euo pipefail

[ "$#" = 1 ] && [ -n "$1" ] || { echo "usage: scripts/guest_pkg.sh <out-dir>" >&2; exit 2; }
OUT=$1
ROOT=$(cd "$(dirname "$0")/.." && pwd)

pinned=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' "$ROOT/Cargo.lock")
[ -n "$pinned" ] || { echo "Cargo.lock pins no wasm-bindgen." >&2; exit 1; }
command -v wasm-bindgen >/dev/null || {
  echo "wasm-bindgen is not installed: cargo install wasm-bindgen-cli --version $pinned --locked" >&2
  exit 1
}
have=$(wasm-bindgen --version | awk '{ print $2 }')
[ "$have" = "$pinned" ] || {
  echo "wasm-bindgen $have is installed, Cargo.lock pins $pinned: cargo install wasm-bindgen-cli --version $pinned --locked" >&2
  exit 1
}
if command -v rustup >/dev/null && ! rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
  echo "the wasm32-unknown-unknown target is not installed: rustup target add wasm32-unknown-unknown" >&2
  exit 1
fi

CARGO_PROFILE_RELEASE_OPT_LEVEL=z \
CARGO_PROFILE_RELEASE_LTO=true \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
CARGO_PROFILE_RELEASE_STRIP=symbols \
  cargo build --locked --manifest-path "$ROOT/Cargo.toml" -p rdx-guest-page --target wasm32-unknown-unknown --release
TARGET_DIR=$(cargo metadata --format-version 1 --no-deps --manifest-path "$ROOT/Cargo.toml" |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')

wasm-bindgen "$TARGET_DIR/wasm32-unknown-unknown/release/rdx_guest_page.wasm" \
  --target web --out-dir "$OUT" --out-name rdx_guest_page --no-typescript

if command -v wasm-opt >/dev/null; then
  wasm-opt -Oz "$OUT/rdx_guest_page_bg.wasm" -o "$OUT/rdx_guest_page_bg.wasm.opt"
  mv "$OUT/rdx_guest_page_bg.wasm.opt" "$OUT/rdx_guest_page_bg.wasm"
fi
