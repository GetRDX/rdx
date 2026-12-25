#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

version=0.20.2
if [[ "${1:-}" == --version ]]; then
  echo "$version"
  exit 0
fi
if [[ $(cargo deny --version) != "cargo-deny $version" ]]; then
  echo "This policy needs cargo-deny $version." >&2
  exit 1
fi

check_graph() {
  local manifest=$1
  shift
  echo "Checking $manifest $*"
  cargo deny --locked --config deny.toml --manifest-path "$manifest" "$@" \
    check -A license-exception-not-encountered licenses advisories bans sources
}

check_graph crates/rdx-host/Cargo.toml --features public-session,direct-audio,guest-links
check_graph crates/rdx-host/Cargo.toml --no-default-features --features windows-owned-session,windows-direct-session,direct-audio,guest-links
check_graph crates/rdx-host/Cargo.toml --no-default-features --features windows-startup-owner
check_graph crates/rdx-host/Cargo.toml --features linux-direct-session,direct-audio
check_graph crates/rdx-app/Cargo.toml --features bindings,agent-mcp
check_graph crates/rdx-app-windows/Cargo.toml --features agent-mcp
check_graph crates/rdx-app-linux/Cargo.toml
check_graph crates/rdx-ops/Cargo.toml --features in-app,macos-release-catalog
check_graph crates/rdx/Cargo.toml --features macos-release-catalog
check_graph crates/rdx-guest-link/Cargo.toml --features meter,webtransport
check_graph apps/interface/Cargo.toml
