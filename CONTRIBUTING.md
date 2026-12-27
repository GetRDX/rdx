# Contributing to RDX (`getrdx/rdx`)

## Work on the public core

Open one pull request against `main` here for changes to the host, CLI, TUI, guest, and desktop viewers. Use a fork. You can contribute without Write access.

1. Open a [contributor access request](.github/ISSUE_TEMPLATE/contributor_access.md) with a short description of the change. Wait for a maintainer to confirm that your handle appears in the [approved contributor list](.github/allowed-contributors.json) on `main` and your account can run CI.
2. Prepare your branch with the privacy checks below. Review every commit before pushing it. Forks, branches, pull request text, comments, and CI logs may be visible immediately.
3. A maintainer checks the author, latest revision, and any workflow or dependency changes before allowing external CI to run. Updates and reruns must come from approved accounts. The [contributor gate](.github/workflows/pr-contributor-gate.yml) checks the author when a pull request opens, reopens, or changes. It closes requests from unlisted authors and requests for which it cannot verify the list.
4. Resolve review threads and keep the branch current. Permission to run CI and approval to merge are separate decisions.

## Approve a contributor

Maintainers review the account and proposed change first. Merge a pull request that adds the handle to the approved list, then add the same GitHub account to the repository’s Actions policy for code workflows. Keep approval for every external fork run enabled. Contributors do not need Write access.

Only the contributor gate may use `pull_request_target`. It reads the approved list from the default branch and never checks out the proposed code. If the gate fails to start, resolve the policy error and verify a successful gate run on the current revision before merging.

To revoke access, remove the account from the code workflow policy first. Cancel outstanding runs, review open pull requests and remove the handle from the list on `main`.

## CI and development builds

Four workflows run on pull requests and again after merge. The standard GitHub-hosted runners use synthetic inputs, public dependencies, and read-only repository access. Keep credentials, production data, customer traces, and personal account settings out of builds, tests, logs, and caches.

| Runner | Coverage |
| --- | --- |
| `ubuntu-latest` | Commit privacy, workflow policy, licenses, dependency advisories, access model, Python and Node tests, WebAssembly guest, relay, Linux build and tests |
| `macos-15` | Rust and interface workspaces, Swift bindings and tests, presenter and audio sanitizer tests, media simulation, unsigned interface bundle, host and viewer feature combinations, synthetic release catalog |
| `windows-latest` | Windows services and host sessions, core tests, desktop interface and package startup |

All three platforms build the development CLI, then run the archived executable's version and help commands. Only a push to protected `main` uploads the unsigned CLI previews. In **Actions**, select the successful platform run for your commit. Download the `unsigned-cli-` artifact for your platform and extract the outer archive. Verify `rdx-preview.zip` against `SHA256SUMS` with `shasum -a 256 -c SHA256SUMS` or `Get-FileHash rdx-preview.zip -Algorithm SHA256` in PowerShell. Check the full commit ID in `BUILD-METADATA.json` inside the ZIP. The checksum detects damage during transfer. Treat these one-day test builds as untrusted development software. Use the signed distribution for normal installations and updates.

## Development Environment

- **Rust:** Stable Rust `>= 1.88` (`Cargo.toml` sets `rust-version = "1.88"`). Do not build with nightly Rust (`RUSTSEC-2026-0620` is enforced at compile time unless `RDX_ALLOW_NIGHTLY_RUST=1` is explicitly set).
- **Python:** Python `>= 3.12` (standard library only; no third-party packages required).
- **Node.js:** Node `>= 22.12` (CI runs Node `24`) for guest-page, presenter, and npm launcher tests.
- **Linux system headers:** Building the full Linux workspace including `rdx-app-linux` requires the Ubuntu development packages listed in [`.github/workflows/ci-linux.yml`](.github/workflows/ci-linux.yml) (GTK 4, libadwaita, VA-API, OpenH264, PipeWire, PulseAudio, Wayland, X11, D-Bus, OpenSSL, CMake, and pkg-config).

## Repository Layout & Invariants

RDX is organized around two separate Cargo workspaces plus platform shells and verification scripts:

- **Root Rust workspace (`Cargo.toml`):** Host (`rdx-host`), CLI and TUI (`rdx`), operations and updater (`rdx-ops`), signaling and access control (`rdx-session`), control transport (`rdx-control`), Direct media/audio (`rdx-direct-media`, `rdx-direct-audio`, `rdx-datagram`, `rdx-vaapi`, `rdx-openh264`), guest links and splice relay (`rdx-guest`, `rdx-guest-link`, `rdx-guest-page`), agent MCP (`rdx-agent`), shared viewer core (`rdx-viewer-core`, `rdx-app`, `rdx-app-chrome`), and desktop shells (`rdx-app-windows`, `rdx-app-linux`).
- **GPUI interface workspace (`apps/interface/Cargo.toml`):** `rdx-interface` and `rdx-interface-signals`, excluded from the root workspace with its own `Cargo.lock`.
- **Native shells & tooling:** macOS SwiftPM viewer (`apps/macos`), native media presenter (`native/presenter`), local unpublished npm launcher preview (`npm/rdx`), TLA+ access model (`formal/access-rule`), vendored patches (`vendor/`), and verification scripts (`scripts/`).

Changes must preserve these project invariants:

- **Fail-closed host admission:** Never weaken the four admission paths (saved LAN OPAQUE PAKE pairing, Tailscale `getrdx.io/cap/rdx` grant, owner-minted guest link, or Web Connect) or add connect-time approval prompts or fallback bypasses.
- **Viewer/host dependency boundary:** Viewer crates (`rdx-app`, `rdx-viewer-core`, `apps/interface`) must never pull in host-only dependencies (`scripts/check_viewer_dependencies.sh`). Build viewer binaries with `-p`, not `--workspace`, to avoid feature unification.
- **Lockfiles, versions, and vendored crates:** Keep `Cargo.lock` and `apps/interface/Cargo.lock` locked and clean (`--locked`), keep workspace versions aligned between `Cargo.toml` and `apps/interface/Cargo.toml` (`scripts/check_interface_version.py`), and keep `vendor/` metadata verified (`scripts/interface_vendor.py check`).
- **Security & supply-chain policies:** Do not weaken `deny.toml` or `.github/workflows/` security policies (`scripts/test_public_workflows.py`). High-sensitivity paths (`.github/`, `scripts/`, `.githooks/`, `Cargo.toml`, `Cargo.lock`, `deny.toml`, `crates/rdx-ops/update-keys/`, `formal/`) require owner review per [`.github/CODEOWNERS`](.github/CODEOWNERS).

## Privacy & Git Hygiene (Required)

Set a single-token handle and your GitHub noreply address in this clone before your first commit.

```sh
git config --local user.name "<handle>"
git config --local user.email "<id>+<handle>@users.noreply.github.com"
```

Start from a clean, reviewed copy of upstream `main`. Check the full commit ID against the version you reviewed. Inspect the installer and scanner, then replace the placeholder with that ID.

```sh
git rev-parse HEAD
python3 -I scripts/install_privacy_hooks.py --reviewed "<full-reviewed-commit-id>"
```

The installer keeps a snapshot in Git's private directory so switching branches leaves the scanner in place. Refresh it from a reviewed upstream commit when the checks change. If the installer reports a conflicting hook, inspect your existing setup before changing it.

Use synthetic data, documentation addresses such as `192.0.2.1`, and `example.com` or `example.supabase.co` in fixtures. Keep real names, personal email addresses, local paths, device names, private networks, pairing codes, credentials, environment files, and raw diagnostics off public branches. Check branch names, tag names, taggers, messages, screenshots, and attachments too.

```sh
python3 scripts/privacy_check.py --worktree
python3 scripts/privacy_check.py --staged
git diff --cached
```

The pre-push hook checks the outgoing history, including content a later commit removed. Automated checks cover common patterns. Read the full diff and commit messages yourself before pushing.

## Testing & Honest Verification

Run the checks that match the files you changed, matching the CI workflows in `.github/workflows/`:

### Formatting & Linting

```sh
cargo fmt --all --check
cargo fmt --all --check --manifest-path apps/interface/Cargo.toml
cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings
```

When modifying `apps/interface`, also run Clippy and tests in the interface workspace (on macOS or Windows; on headless Linux, check and test `-p rdx-interface-signals`):

```sh
cargo clippy --locked --no-deps --manifest-path apps/interface/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --locked --manifest-path apps/interface/Cargo.toml --workspace
```

### Rust, Python, Node & Policy Suites

- **Focused crate tests:** `cargo test --locked -p <crate>` (on headless Linux without a D-Bus Secret Service keyring or display server, run the headless-clean crate subset listed in [`.github/workflows/ci-linux.yml`](.github/workflows/ci-linux.yml)).
- **Python unit tests (including privacy & public workflow policy):** `scripts/python_tests.sh` (plus `scripts/python_tests.sh --macos-only` on macOS).
- **Node launcher, guest page, and script tests:**
  ```sh
  node --test npm/rdx/test/launcher.test.mjs
  for f in crates/rdx-guest-link/tests/page/*.test.mjs scripts/*.test.mjs scripts/app/*.test.mjs; do
    node --test "$f"
  done
  ```
- **Metadata, dependency, model, and guest checks (when relevant):**
  - `python3 scripts/check_interface_version.py` and `python3 scripts/interface_vendor.py check`
  - `scripts/check_viewer_dependencies.sh` and `scripts/check_release_dependencies.sh` (requires `cargo-deny 0.20.2`)
  - `scripts/check_access_model.sh` (runs TLC against `formal/access-rule/AccessRule.tla` and `AccessRuleBroken.tla`)
  - `scripts/check_guest_package.sh` (requires `wasm32-unknown-unknown` and `wasm-bindgen`)
- **Platform-native suites:**
  - **macOS:** `python3 scripts/app_bindings.py`, `xcrun swift build` and `xcrun swift test` in `apps/macos`, and `node native/presenter/test-*.mjs`.
  - **Windows:** Windows crate and host feature checks listed in [`.github/workflows/ci-windows.yml`](.github/workflows/ci-windows.yml).

### Pull Request Expectations

- Keep each pull request focused on a single concern, link the relevant issue, and complete [`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md).
- Keep tests focused on observable contracts and real boundaries rather than implementation trivia or test-only production seams.
- Be explicit in your PR description about which platforms and hardware paths you actually ran versus which were only compile-checked or covered by unit tests. Never claim macOS, Windows, or Linux hardware coverage from cross-compilation alone.
- Participation in issues and pull requests is governed by our [Code of Conduct](CODE_OF_CONDUCT.md). For usage questions and troubleshooting, see [SUPPORT.md](SUPPORT.md).

## Security Issues

Do **not** report security vulnerabilities in public issues or pull requests. Follow [SECURITY.md](SECURITY.md) to submit a private report.

## Licensing (Inbound = Outbound)

RDX is dual-licensed under `MIT OR Apache-2.0` (`Copyright 2026 Gacnt Software Inc.`). Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in `getrdx/rdx` shall be dual-licensed under the MIT License ([LICENSE-MIT](LICENSE-MIT)) and the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), without any additional terms or conditions.
