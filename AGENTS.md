# AGENTS.md

Engineering standards, architecture, security and privacy boundaries, and verification procedures for coding agents working in `GetRDX/rdx`.

Read this file alongside [README.md](README.md), [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), and [FEATURES.md](FEATURES.md) before making changes.

---

## 1. Repository Scope and Boundaries

`GetRDX/rdx` is the open-source home of the RDX remote desktop application (`MIT OR Apache-2.0`, `0.3.1`).

### In Scope

- **Core Rust workspace (`Cargo.toml`, 36 crates, Rust stable `>= 1.88`, edition `2021`):**
  - Host, CLI, TUI, and ops: `rdx-host`, `rdx`, `rdx-ops`, `rdx-session`, `rdx-control`, `rdx-account`, `rdx-devices`, `rdx-client-owner`, `rdx-agent` (`rdx mcp`), `rdx-words`, `rdx-term`, `rdx-protocol`, `rdx-input`, `rdx-input-target`, `rdx-clipboard`, `rdx-update-sign`.
  - Streaming, codecs, and audio: `rdx-direct-media`, `rdx-direct-audio`, `rdx-datagram`, `rdx-vaapi`, `rdx-openh264`.
  - Guest access and relay: `rdx-guest`, `rdx-guest-link` (`rdx-guest-splice`, `rdx-guest-plan`), `rdx-guest-page` (WASM).
  - Desktop viewers and platform bridges: `rdx-viewer-core`, `rdx-app`, `rdx-app-chrome`, `rdx-bindgen`, `rdx-app-linux`, `rdx-x11`, `rdx-wayland`, `rdx-linux-sound`, `rdx-app-windows`, `rdx-win-desktop`, `rdx-windows-lifetime`, `rdx-windows-task`.
- **Shared desktop interface (`apps/interface/Cargo.toml`, edition `2024`):** Separate Cargo workspace (`rdx-interface`, `rdx-interface-signals`) with its own `apps/interface/Cargo.lock`; version must equal the root `Cargo.toml`.
- **Native apps and components:** macOS AppKit + Metal viewer (`apps/macos`, SwiftPM + UniFFI), shared presenter/parser tests (`native/presenter`), and virtual microphone components (`native/macos/virtmic`, `native/windows/virtmic`).
- **Patched dependencies (`vendor/`):** Referenced via `[patch.crates-io]` (`opaque-ke`, `voprf`, `sctp-proto`, `vendor/gpui/`, `vendor/accesskit/`), never workspace members (`vendor/README.md`, `vendor/PATCHES.md`).
- **CLI package launcher (`npm/rdx`):** `@getrdx/rdx` Node.js (`>= 22.12`) preview wrapper.
- **Formal access-rule model (`formal/access-rule/`):** TLA+ spec (`AccessRule.tla`) and negative control (`AccessRuleBroken.tla`).
- **Self-hosting, docs, CI, unsigned previews, and desktop release automation:** `.env.example`, `docs/`, `scripts/` (`scripts/release/`), `.github/workflows/`, 1-day unsigned CLI previews from protected `main`, and protected-tag (`v*`) GitHub Releases gated by the `release` GitHub Environment.

### Out of Scope (External Responsibilities)

- Commercial backend infrastructure, hosted services, billing, entitlement enforcement, website administration/deployment, private mobile development, production deployment infrastructure, and confidential operational tooling, keys, or signing/notarization secrets (stored strictly in the protected `release` GitHub Environment, never in source).

When a change crosses these boundaries, implement the public portion behind documented interfaces (`.env.example`, `docs/self-hosting.md`) without exposing internal details.

---

## 2. Engineering Principles

- **Understand first:** Inspect relevant crates, protocols, and `docs/` before editing. Never invent paths, flags, or commands.
- **Fix root causes:** Solve underlying defects instead of adding masking workarounds or speculative fallbacks.
- **Keep changes small and cohesive:** Avoid speculative features, unrelated refactors, and unnecessary compatibility layers; remove obsolete code introduced by your changes.
- **Reuse existing abstractions:** Follow crate boundaries (`rdx-protocol`, `rdx-words`, `rdx-viewer-core`, `rdx-control`, `rdx-input`) and isolate OS-specific code in platform crates and `native/`.
- **Respect dependency and lockfile rules:**
  - Never pull host-only crates (`rdx-host`, `rdx-media`, `rdx-session/host`) into viewer or interface crates (`scripts/check_viewer_dependencies.sh`).
  - Satisfy `deny.toml` (permissive licenses, no `openssl`/`openssl-sys`/`native-tls`, crates.io-only sources, no unreviewed advisories or yanked versions).
  - Pass `--locked` to Cargo and leave `Cargo.lock` and `apps/interface/Cargo.lock` untouched unless intentionally updating dependencies or bumping workspace versions.
- **Preserve behavior and compatibility:** Maintain consistent naming and `cargo fmt`, preserve supported compatibility unless directed otherwise, and treat security, reliability, latency, and UX as primary requirements.

---

## 3. Performance Requirements

RDX is a real-time remote desktop system:

- **Latency and frame pacing:** Keep capture, encode, transport, decode, and presentation latency low; drop stale frames rather than queuing behind slow consumers.
- **Hardware acceleration:** Preserve GPU-resident paths (VideoToolbox/Metal, DXGI/Media Foundation/DirectComposition, VA-API) wherever supported.
- **Hot-path memory/CPU/GPU:** Avoid per-frame heap allocations, redundant copies, and unnecessary pixel conversions in media, audio, and datagram hot paths (`Cargo.toml` builds hot codec/image/PAKE crates at `opt-level = 3` in dev builds).
- **Network behavior:** Account for bandwidth caps, packet loss, key-frame recovery, unstable links, and reconnection (`docs/direct.md`, `docs/video-path.md`, `docs/audio-path.md`).
- **Backpressure, threading, and A/V sync:** Keep queues bounded, coalesce pointer motion without reordering clicks/keys, avoid blocking I/O or slow locks on media/capture/input/UI threads, and keep clock domains explicit (`CLOCK_MONOTONIC` vs. `CLOCK_BOOTTIME` on Linux per `docs/linux-capture.md`).
- **Measurable evidence:** Support performance claims with baseline-vs-candidate benchmarks (`scripts/latency_bench.py`, `scripts/latency_compare.py`, `docs/latency*.md`) or degraded-link simulations (`cargo test --locked -p rdx-direct-media --features sim ...`). Never sacrifice security for performance.

---

## 4. Security Requirements

- **Fail-closed host admission:** Preserve all four admission paths ([README.md](README.md), [docs/session-signaling.md](docs/session-signaling.md)):
  1. Saved LAN pairing (OPAQUE PAKE via `vendor/opaque-ke` and `vendor/voprf`).
  2. Tailscale same-owner, untagged, unshared, unexpired peer identity **plus** `getrdx.io/cap/rdx` capability grant and open-session revocation (`formal/access-rule/AccessRule.tla`).
  3. Owner-minted signed guest links verified on the host (`rdx-guest::judge`), keeping link secrets in URL `#fragment`.
  4. Web Connect short-lived signed grants (`RDX_WEB_GRANT_KEY`) plus host password where set, controlled locally on the host.
  Never weaken admission checks or fall back from a refused LAN/Tailscale connection into a guest or Web Connect path.
- **Transport and input validation:** Preserve Noise/RDX Direct v2 encryption, `rustls` TLS (no OpenSSL/`native-tls`), and strict validation of untrusted packets, bitstreams, and files.
- **Privilege and consent boundaries:** Preserve control socket/pipe permissions, Windows Authenticode and NTFS ACL/reparse checks (`docs/windows-host-preview.md`), macOS code-identity continuity (`docs/macos-host.md`), input lease expiry, read-only `rdx doctor`, `rdx mcp` owner gating, and strict separation between OS permissions (Screen Recording, Accessibility, mic, clipboard) and connection authorization.
- **No secret logging or dev leaks:** Never log credentials, pairing codes, link fragments, tokens, signing keys, or raw session/clipboard data. Gate dev shortcuts strictly to `RDX_BUILD_CHANNEL=development`, and preserve the `RUSTSEC-2026-0620` stable-Rust guard (`rust-version = "1.88"`).
- **Update integrity:** Preserve Ed25519 manifest verification (`crates/rdx-ops/update-keys/{release,development}.pub`), SHA-256 verification of archives and component pins, and strict redirect handling (`Policy::none()` for non-GitHub feeds; bounded max 3-hop HTTPS:443 redirects allowlisted strictly to same-repo `/<owner>/<repo>/releases/` and GitHub asset CDN hosts for GitHub Releases).
- **Security regressions and disclosure:** Never weaken security checks to make tests pass; add regression tests. Report vulnerabilities privately per [SECURITY.md](SECURITY.md).

---

## 5. Privacy and Public Repository Hygiene

Every file, test, fixture, commit, PR description, branch name, tag, and CI log is public.

### Never Commit or Publish

- Personal info, real names, personal emails, local usernames, machine paths, private repo references, internal infrastructure/docs, real hostnames/device inventories, private network addresses, pairing codes, invite links, credentials/keys/tokens, `.env` / `.env.*` (except `.env.example`), or real customer/clipboard/session data.

### Required Hygiene

- Use synthetic test data, RFC 5737 addresses (`192.0.2.1`), and RFC 2606 domains (`example.com`, `example.supabase.co`). Never write literal `user@<non-example-host>` URLs in tests (`privacy_check.py` flags them as personal emails); build userinfo URLs programmatically (`Url::set_username`) or use `example.com`.
- Configure a single-token Git author name and GitHub noreply email locally ([CONTRIBUTING.md](CONTRIBUTING.md)):
  ```sh
  git config --local user.name "<handle>"
  git config --local user.email "<id>+<handle>@users.noreply.github.com"
  ```
- Install the reviewed privacy hooks (`scripts/install_privacy_hooks.py --reviewed <full-commit-id>`) and run before every commit/push:
  ```sh
  python3 scripts/privacy_check.py --worktree
  python3 scripts/privacy_check.py --staged
  git diff --cached
  ```
- Keep untracked local configs and raw benchmark/session outputs outside version control.

---

## 6. Testing and Verification

- Identify affected behavior/platforms, reproduce defects before fixing when practical, and add regression tests covering failure paths and boundaries.
- Never disable failing tests, weaken assertions, add arbitrary sleeps to hide races, silently skip affected platforms, or claim hardware verification from compilation/mocks alone. Report untested platforms honestly ([FEATURES.md](FEATURES.md)).

### Core Verification Commands

```sh
cargo fmt --all --check
cargo fmt --all --check --manifest-path apps/interface/Cargo.toml
python3 scripts/privacy_check.py --worktree && python3 scripts/privacy_check.py --staged
PYTHONDONTWRITEBYTECODE=1 python3 scripts/check_interface_version.py
PYTHONDONTWRITEBYTECODE=1 python3 scripts/interface_vendor.py check
scripts/python_tests.sh
node --test npm/rdx/test/launcher.test.mjs
for f in crates/rdx-guest-link/tests/page/*.test.mjs scripts/*.test.mjs scripts/app/*.test.mjs; do node --test "$f"; done
scripts/check_access_model.sh
cargo test --locked -p rdx-session --lib access:: && cargo test --locked -p rdx-session --test nightly_guard
scripts/check_release_dependencies.sh && scripts/check_viewer_dependencies.sh && scripts/check_guest_package.sh
```

**Linux (`ci-linux.yml`; pass `--exclude rdx-app-linux` without GTK 4 headers):**
```sh
cc -std=c11 -Wall -Wextra -Werror -fsyntax-only crates/rdx-vaapi/abi/check_libva_layout.c
cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings
cargo clippy --locked --no-deps -p rdx-host --features linux-direct-session,direct-audio --all-targets -- -D warnings
cargo clippy --locked --no-deps --manifest-path apps/interface/Cargo.toml -p rdx-interface-signals --all-targets -- -D warnings
cargo test --locked --manifest-path apps/interface/Cargo.toml -p rdx-interface-signals
scripts/check_linux_codecs.sh
```

**macOS (`ci-macos.yml`) & Windows (`ci-windows.yml`):** Run workspace clippy/tests, `apps/interface` workspace tests, and platform-specific suites (macOS: `scripts/app_bindings.py` + `swift test`, `node native/presenter/test-*.mjs`, `node crates/rdx-direct-audio/sanitizer/test-opus.mjs`, `scripts/python_tests.sh --macos-only`, `scripts/check_macos_features.sh`; Windows: host/app/startup crate clippy + tests). CLI preview smoke test: `python3 scripts/ci_preview.py --output /tmp/rdx-ci-preview`.

---

## 7. Platform-Specific Guidance

- **macOS (`macos-15`, `MACOSX_DEPLOYMENT_TARGET=14.0`):** AppKit + Metal viewer in `apps/macos` (SwiftPM + UniFFI via `scripts/app_bindings.py`; never track generated files under `apps/macos/Sources/RDXCore/`), GPUI home/settings bundle (`apps/interface`, `scripts/app/check_nested_interface.py`), shared presenter (`native/presenter`), virtual mic (`native/macos/virtmic`), TCC separation, and code-identity continuity (`docs/macos-host.md`).
- **Windows (`windows-latest`):** Win32/DirectComposition viewer (`rdx-app-windows`), DXGI + Media Foundation H.264 encoder (`rdx-win-desktop`; resolve `mfplat.dll` dynamically for Windows N), task/lifetime helpers, virtual mic (`native/windows/virtmic`), NTFS ACL/reparse/handle-pinning and Firewall rules (`docs/windows-host-preview.md`), and interface packaging (`scripts/windows/`).
- **Linux (`ubuntu-latest` / `x86_64-unknown-linux-gnu`):** GTK 4/libadwaita viewer (`rdx-app-linux`), X11 (`rdx-x11`, refuses XWayland) and wlroots Wayland (`rdx-wayland`), PipeWire/PulseAudio (`rdx-linux-sound`), VA-API (`rdx-vaapi`), and system OpenH264 (`rdx-openh264`) with C ABI checks. Headless X11 harnesses live under `scripts/verify_linux_x11_*.py`.

---

## 8. Protecting Existing User Environments

Never perform destructive operations against an existing user environment during local testing without explicit authorization (never reset Tailscale/VPN profiles, accounts, pairings, firewall rules, installed apps, daemons/launchd/Task Scheduler entries, keyrings, or user data). Always use `mktemp -d`, `RDX_STATE_DIR` (`.env.example`), synthetic fixtures, and owned processes.

---

## 9. Public CI/CD Requirements

Six workflows under `.github/workflows/` are enforced by `scripts/public_workflow_policy.py` and `scripts/test_public_workflows.py`:

1. **`pr-contributor-gate.yml`** (`pull_request_target`): Fail-closed allowlist check against default-branch `.github/allowed-contributors.json`.
2. **`check.yml`** (`ubuntu-latest`): 6 required checks — `Compute base commit`, `Privacy scan`, `License and repository metadata`, `Python and Node tests`, `Release dependencies`, `Guest WebAssembly and relay`.
3. **`ci-linux.yml`** (`ubuntu-latest`): 2 required checks — `Linux (ubuntu-latest)`, `CLI preview (ubuntu-latest)`.
4. **`ci-macos.yml`** (`macos-15`): 4 required checks — `macOS (macos-15)`, `macOS desktop bundle`, `Development and release features`, `CLI preview (macos-15)`.
5. **`ci-windows.yml`** (`windows-latest`): 3 required checks — `Windows (windows-latest)`, `Windows interface and package`, `CLI preview (windows-latest)`.
6. **`release.yml`** (`push.tags: ['v*']`, `workflow_dispatch`): Protected-tag multi-platform release workflow (`macos-arm64`, `windows-x64`, `linux-x64`, `linux-arm64`) gated by `environment: release`, signing manifests with `rdx-update-sign` and atomically publishing draft-then-live GitHub Releases (`scripts/release/publish_github.py`).

### Mandatory Invariants and Prohibitions

- Preserve all **15 required checks** on protected `main`, protected `v*` tags, and the contributor gate.
- Use only allowlisted GitHub-hosted runners (`ubuntu-latest`, `macos-15`, `windows-latest`, plus `ubuntu-24.04-arm` in `release.yml`), least-privilege permissions (`contents: read` for CI; `contents: read` + `pull-requests: write` for `pr-contributor-gate.yml`; `contents: write` only for `release.yml`), 40-char SHA pinning, and allowlisted actions (`actions/checkout`, `actions/setup-node`, `actions/setup-python`, `actions/upload-artifact`, `Swatinem/rust-cache`, plus `actions/download-artifact` in `release.yml`).
- Keep the 5 CI/PR workflows credential-free (no `secrets.*`, no `environment`) and restrict 1-day unsigned CLI preview uploads to protected `main` pushes. In `release.yml`, every job requires `environment: release`, triggers exclude `pull_request*`, and `secrets.*` appear only in `env:` values.
- **Two-PR rule for workflow-policy relaxations:** `check.yml`'s `Privacy scan` evaluates PR workflows using `origin/main:scripts/public_workflow_policy.py`. Any policy relaxation must land in a prerequisite PR (accepting both old and new shapes) and merge to `main` before the workflow PR uses it.
- **Prohibited:** Self-hosted/unapproved runners, secrets in CI/PR workflows, private infrastructure dependencies, executing untrusted PR code in `pull_request_target`, or bypassing required checks.

### CI Path Scoping & Runner Architecture

- **Trusted fail-closed path scoping (`scripts/ci_scope.py`, `scripts/test_ci_scope.py`):** Each native CI workflow runs `origin/main:scripts/ci_scope.py` in a fast `ubuntu-latest` `scope` job and guards required status checks with `if: always()` gate jobs asserting `needs.scope.result == 'success'`. Non-PR events, empty diffs, shared crates, `native/presenter/`, `crates/rdx-openh264/`, `crates/rdx-guest-page/`, `THIRD-PARTY-NOTICES.md`, `scripts/ci_scope.py`, and unknown paths always fail closed (`run=true`).
- **Single-VM macOS CI (`ci-macos.yml`):** Consolidates workspace tests (`RUST_TEST_THREADS=3`, isolating synthetic bandwidth and busy-loopback `audio.rs` tests under `--test-threads=1`), interface checks, SwiftPM/bundle checks, and `scripts/check_macos_features.sh` onto one `macos-15` job with one `Swatinem/rust-cache`.

### Cutting a Desktop Release (`v*`)

1. Bump `[workspace.package].version` in `Cargo.toml`, `apps/interface/Cargo.toml`, and `CURRENT_COMPONENT_VERSION` in `scripts/macos_startup_control.py` (update workspace lockfile entries via `cargo update --workspace`), verify with `scripts/check_interface_version.py`, and merge to `main`.
2. Push an annotated tag matching the version (`git tag -a vX.Y.Z -m "Release vX.Y.Z" && git push origin vX.Y.Z`) and approve the `release` environment deployment in GitHub Actions.
3. Build jobs stage 4 targets (`macos-arm64`, `windows-x64`, `linux-x64`, `linux-arm64`) as 1-day `release-*` artifacts; `publish` runs `scripts/release/publish_github.py` to verify digests, enforce case-insensitive flat asset uniqueness (`RDX-App-linux-<arch>.tar.gz` vs. `rdx-linux-<arch>.tar.gz`), sign `manifest.json` + `.sig`, generate `SHA256SUMS`, upload to a draft GitHub Release, and flip it live atomically. Retry a failed publish within 24 hours via `gh run rerun <run-id> --failed`.

---

## 10. Git, Documentation, and Completion Workflow

1. Inspect `git status`, preserve unrelated edits, branch from `main`, implement minimal cohesive changes with regression tests, and update affected public docs (`README.md`, `FEATURES.md`, `.env.example`, `docs/`).
2. Run verification and privacy checks, review `git diff --cached`, commit with a pseudonymous GitHub noreply identity, open a PR via `.github/PULL_REQUEST_TEMPLATE.md` when authorized, and confirm all 15 required checks pass.
3. Report evidence-backed results: what changed and why, files affected, exact verification commands and outcomes, CI status and tested vs. untested platforms, security/privacy notes, and remaining limitations.
