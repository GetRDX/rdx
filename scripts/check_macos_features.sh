#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

export RDX_BUILD_CHANNEL=development
cargo clippy --locked -p rdx-session --lib -- -D warnings
cargo clippy --locked -p rdx-session --lib --features experimental-lan -- -D warnings
cargo clippy --locked -p rdx-viewer-core -- -D warnings
cargo clippy --locked -p rdx-viewer-core --features bindings --all-targets -- -D warnings
cargo clippy --locked -p rdx-app --features bindings --all-targets -- -D warnings
cargo test --locked -p rdx-app --features bindings --lib -- bindings::tests::
cargo clippy --locked -p rdx-devices --all-targets -- -D warnings
cargo clippy --locked -p rdx-ops --all-targets -- -D warnings
cargo clippy --locked -p rdx-host --features public-session,direct-audio,guest-links --all-targets -- -D warnings
cargo test --locked -p rdx-host --features public-session,direct-audio,guest-links
cargo clippy --locked -p rdx-ops --features in-app --all-targets -- -D warnings
cargo test --locked -p rdx-ops --features in-app --lib -- component_install:: installed_viewer:: update::
cargo clippy --locked -p rdx-app --features development --all-targets -- -D warnings
cargo test --locked -p rdx-app --features development --lib -- services::tests::
cargo clippy --locked -p rdx-viewer-core --features development --all-targets -- -D warnings
cargo test --locked -p rdx-viewer-core --features development --release --test development_guard
cargo test --locked -p rdx-viewer-core --features development --release --lib -- \
  fault::tests:: \
  frame_sink::tests:: \
  journal::tests:: \
  ledger::tests:: \
  observe::tests:: \
  probe::tests:: \
  request::tests:: \
  shared::tests:: \
  tests::development:: \
  tests::audio::the_journal_holds_numbers_of_the_sound_and_nothing_of_it \
  tests::audio::probe:: \
  tests::quality::at_five_percent_loss_the_numbers_say_so_and_count_the_frames_left_unshown

export RDX_BUILD_CHANNEL=release
cargo test --locked -p rdx-host --features public-session,direct-audio,guest-links --test development_defaults --test direct_audio_guard --test help
cargo test --locked -p rdx-host --features public-session,direct-audio,guest-links --bin rdx-host -- \
  direct_media::tests::only_a_development_host_without_preferences_answers_direct_media_without_faults \
  guest_mac::asker::tests::
cargo test --locked -p rdx-session --features experimental-lan --test nightly_guard
cargo test --locked -p rdx-session --features experimental-lan --lib -- admission::tests::

scratch=$(mktemp -d)
trap 'rm -f "$scratch/pins.json"; rmdir "$scratch"' EXIT
export RDX_RELEASE_TEAM_ID=ABCDE12345
export RDX_RELEASE_PINS="$scratch/pins.json"
python3 - "$RDX_RELEASE_PINS" <<'PY'
import json
import sys
import tomllib
from pathlib import Path

pins = json.loads(Path("fixtures/ci-catalog.json").read_text())
version = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["package"]["version"]
for artifact in pins["artifacts"]:
    artifact["version"] = version
Path(sys.argv[1]).write_text(json.dumps(pins, indent=2, sort_keys=True) + "\n")
PY
RDX_RELEASE_PINS_SHA256=$(shasum -a 256 "$RDX_RELEASE_PINS" | awk '{print $1}')
export RDX_RELEASE_PINS_SHA256
cargo clippy --locked -p rdx-ops --features macos-release-catalog --all-targets -- -D warnings
cargo test --locked -p rdx-ops --features macos-release-catalog --lib -- installed_viewer:: viewer_settings_cmd:: quality_cmd::
cargo clippy --locked -p rdx --features macos-release-catalog --all-targets -- -D warnings
cargo test --locked -p rdx --features macos-release-catalog --bin rdx -- tests::doctor tui::settings::
git diff --exit-code HEAD -- Cargo.lock apps/interface/Cargo.lock
