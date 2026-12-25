#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
case "$1" in
  cargo-deny)
    repo=EmbarkStudios/cargo-deny
    version=$(scripts/check_release_dependencies.sh --version)
    digest=9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f
    ;;
  wasm-bindgen)
    repo=wasm-bindgen/wasm-bindgen
    version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
    digest=b51f0208fdff83515a787bd8ab9ac5865ed84dabb66d0c709957bb59793c645f
    ;;
  *) echo "Unknown CI tool" >&2; exit 2 ;;
esac
[[ "$version" =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]]
dest=$(mktemp -d "$RUNNER_TEMP/rdx-tool.XXXXXX")
name=$1-$version-x86_64-unknown-linux-musl
curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 \
  "https://github.com/$repo/releases/download/$version/$name.tar.gz" -o "$dest/archive"
echo "$digest  $dest/archive" | shasum -a 256 -c -
tar -C "$dest" --strip-components=1 -xzf "$dest/archive" "$name/$1"
[[ $("$dest/$1" --version) == "$1 $version" ]]
echo "$dest" >> "$GITHUB_PATH"
