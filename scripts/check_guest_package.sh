#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cargo test --locked -p rdx-datagram --no-default-features --features ring
cargo test --locked -p rdx-datagram --no-default-features --features rustcrypto
cargo test --locked -p rdx-datagram --all-features
cargo build --locked -p rdx-datagram --target wasm32-unknown-unknown --no-default-features --features rustcrypto

cargo clippy --locked -p rdx-guest-link --features meter,webtransport --all-targets -- -D warnings
RUST_TEST_THREADS=1 cargo test --locked -p rdx-guest-link --features meter,webtransport \
  --test meter --test lane --test datagram --test unproxied --test web --test p2p
RUST_TEST_THREADS=1 cargo test --locked -p rdx-guest-link --features meter,webtransport \
  --lib --test handout --test splice --test web_host -- \
  meter:: splice::carrier:: splice::lanes:: splice::tests:: wire::quic_lane:: \
  on_a_metered_relay_a_handout_never_reaches_billing_nor_the_guest
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
scripts/guest_pkg.sh "$scratch/pkg"
cargo build --locked -p rdx-guest-link --bin rdx-guest-splice --features meter,webtransport
"${CARGO_TARGET_DIR:-target}/debug/rdx-guest-splice" --assets "$scratch/pkg" --check
