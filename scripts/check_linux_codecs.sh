#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export RDX_BUILD_CHANNEL=development
dir=$(mktemp -d)
trap 'rm -rf -- "$dir"' EXIT

check() {
  local count=$1
  shift
  cargo test --locked "$@" | tee "$dir/results"
  grep -Fq "test result: ok. $count passed;" "$dir/results"
}

library() {
  check 2 -p rdx-openh264 --lib -- --ignored --exact \
    tests::openh264_codes_a_screen_and_decodes_it_back \
    tests::openh264_spends_the_rates_it_is_given_in_the_running_session
  check 1 -p rdx-vaapi --lib -- --ignored openh264_keeps
  check 1 -p rdx-app-linux --bin rdx-app-linux -- --ignored the_systems_openh264

  local source=crates/rdx-openh264/abi/stand_in.c variant
  mkdir "$dir/plain" "$dir/objects" "$dir/huge" "$dir/lib"
  cc -shared -fPIC -o "$dir/plain/libopenh264.so.7" "$source"
  cc -shared -fPIC -DRDX_STAND_IN_OBJECTS -o "$dir/objects/libopenh264.so.7" "$source"
  cc -shared -fPIC -DRDX_STAND_IN_HUGE -o "$dir/huge/libopenh264.so.7" "$source"
  cc -shared -fPIC -DRDX_STAND_IN_MINOR=9 -o "$dir/refused.so" "$source"
  cc -shared -fPIC -o "$dir/taken.so" "$source"
  for variant in plain objects huge; do
    ln -s ../refused.so "$dir/$variant/libopenh264.so.8"
  done
  LD_LIBRARY_PATH="$dir/plain${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" check 1 -p rdx-openh264 --lib -- \
    --ignored --exact tests::a_stand_in_without_the_codec_is_refused
  LD_LIBRARY_PATH="$dir/objects${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" check 1 -p rdx-openh264 --lib -- \
    --ignored --exact tests::a_stand_in_that_codes_nothing_is_refused
  LD_LIBRARY_PATH="$dir/huge${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" check 1 -p rdx-openh264 --lib -- \
    --ignored --exact tests::a_picture_larger_than_h264_allows_is_refused
  RDX_OPENH264_STAND_INS="$dir" LD_LIBRARY_PATH="$dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    check 1 -p rdx-openh264 --lib -- --ignored --exact tests::openh264_installed_after_a_failed_look_is_found
}

host() {
  check 1 -p rdx-host --features public-session,linux-direct-session --bin rdx-host -- --ignored the_systems_openh264
}

case "${1:-all}" in
  library) library ;;
  host) host ;;
  all) library; host ;;
  *) exit 2 ;;
esac
