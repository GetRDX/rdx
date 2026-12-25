#!/usr/bin/env bash

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

CHECKS=(
  viewer-core-default
  viewer-core-bindings
  core-no-uniffi
  no-host-rdx-app
  no-host-rdx-client-owner
  no-host-rdx-devices
  no-host-rdx-viewer-core
  no-host-rdx-app-linux
  no-host-rdx-app-chrome
  no-host-rdx-ops
  interface-no-host
  interface-no-media
)

tree_for() {
  echo "+ cargo tree $*" >&2
  cargo tree "$@"
}

reject_packages() {
  local label=$1 forbidden=$2
  shift 2
  local tree package
  tree=$(tree_for "$@") || return 1
  for package in $forbidden; do
    if grep -Eq "^${package//-/\\-}([[:space:]]|$)" <<<"$tree"; then
      echo "$label depends on $package" >&2
      return 1
    fi
  done
}

reject_prefix() {
  local label=$1 prefix=$2
  shift 2
  local tree
  tree=$(tree_for "$@") || return 1
  if grep -Eq "^${prefix}[^[:space:]]*([[:space:]]|$)" <<<"$tree"; then
    echo "$label depends on $prefix" >&2
    return 1
  fi
}

reject_host_feature() {
  local label=$1
  shift
  local tree
  tree=$(tree_for "$@") || return 1
  if grep -Eq '^rdx-session feature "host"' <<<"$tree"; then
    echo "$label enables rdx-session's host feature" >&2
    return 1
  fi
}

run_check() {
  local check=$1 package
  case "$check" in
    viewer-core-default)
      reject_packages "rdx-viewer-core (default)" "rdx-control rdx-media rdx-host" \
        --locked --target all -p rdx-viewer-core --edges normal,build --prefix none
      ;;
    viewer-core-bindings)
      reject_packages "rdx-viewer-core (bindings)" "rdx-control rdx-media rdx-host" \
        --locked --target all -p rdx-viewer-core --features bindings --edges normal,build --prefix none
      ;;
    core-no-uniffi)
      reject_prefix "rdx-viewer-core without features" uniffi \
        --locked --target all -p rdx-viewer-core --no-default-features --edges normal,build --prefix none
      ;;
    no-host-*)
      package=${check#no-host-}
      reject_host_feature "$package" \
        --locked --target all -p "$package" --edges normal,features -i rdx-session --prefix none
      ;;
    interface-no-host)
      reject_host_feature "the GPUI interface" \
        --locked --manifest-path apps/interface/Cargo.toml --target all --edges normal,features -i rdx-session --prefix none
      ;;
    interface-no-media)
      reject_packages "the GPUI interface" "rdx-media rdx-host" \
        --locked --manifest-path apps/interface/Cargo.toml --target all --edges normal --prefix none
      ;;
    *)
      echo "unknown viewer dependency check: $check" >&2
      return 2
      ;;
  esac
}

if [ $# -eq 0 ]; then
  set -- "${CHECKS[@]}"
fi

for check in "$@"; do
  run_check "$check"
done
