# AGENTS.md

Engineering standards, architecture, security and privacy boundaries, and verification procedures for coding agents working in `GetRDX/rdx`.

Read this file alongside [README.md](README.md), [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), and [FEATURES.md](FEATURES.md) before making changes.

---

## 1. Repository Scope and Boundaries

`GetRDX/rdx` is the primary open-source development home of the RDX remote desktop application (`MIT OR Apache-2.0`, `0.3.0`).

### In Scope

- **Core Rust workspace (`Cargo.toml`, 36 crates, Rust stable `>= 1.88`, edition `2021`):**
  - Host, CLI, TUI, and ops: `crates/rdx-host`, `crates/rdx`, `crates/rdx-ops`, `crates/rdx-session`, `crates/rdx-control`, `crates/rdx-account`, `crates/rdx-devices`, `crates/rdx-client-owner`, `crates/rdx-agent` (`rdx mcp`), `crates/rdx-words`, `crates/rdx-term`, `crates/rdx-protocol`, `crates/rdx-input`, `crates/rdx-input-target`, `crates/rdx-clipboard`, `crates/rdx-update-sign`.
  - Streaming, codecs, and audio: `crates/rdx-direct-media`, `crates/rdx-direct-audio`, `crates/rdx-datagram`, `crates/rdx-vaapi`, `crates/rdx-openh264`.
  - Guest access and relay: `crates/rdx-guest`, `crates/rdx-guest-link` (`rdx-guest-splice`, `rdx-guest-plan`), `crates/rdx-guest-page` (WebAssembly).
  - Desktop viewers and platform bridges: `crates/rdx-viewer-core`, `crates/rdx-app`, `crates/rdx-app-chrome`, `crates/rdx-bindgen`, `crates/rdx-app-linux`, `crates/rdx-x11`, `crates/rdx-wayland`, `crates/rdx-linux-sound`, `crates/rdx-app-windows`, `crates/rdx-win-desktop`, `crates/rdx-windows-lifetime`, `crates/rdx-windows-task`.
- **Shared desktop interface (`apps/interface/Cargo.toml`, edition `2024`):** Separate Cargo workspace (`rdx-interface`, `rdx-interface-signals`) excluded from the root workspace with its own `apps/interface/Cargo.lock`; version must equal the root `Cargo.toml`.
- **Native apps and components:** macOS AppKit + Metal viewer (`apps/macos`, SwiftPM + UniFFI), shared native presenter and parser tests (`native/presenter`), and virtual microphone components (`native/macos/virtmic`, `native/windows/virtmic`).
- **Patched dependencies (`vendor/`):** Referenced via `[patch.crates-io]` (`opaque-ke`, `voprf`, `sctp-proto`, `vendor/gpui/`, `vendor/accesskit/`), never workspace members (`vendor/README.md`, `vendor/PATCHES.md`).
- **CLI package launcher (`npm/rdx`):** `@getrdx/rdx` Node.js (`>= 22.12`) preview wrapper.
- **Formal access-rule model (`formal/access-rule/`):** TLA+ specification (`AccessRule.tla`) and negative control (`AccessRuleBroken.tla`).
- **Self-hosting, docs, CI, unsigned previews, and desktop release automation:** `.env.example`, `docs/`, `scripts/` (including `scripts/release/`), `.github/workflows/`, 1-day unsigned CLI previews built from protected `main`, and protected-tag (`v*`) desktop releases gated by the `release` GitHub Environment.

### Out of Scope (External Responsibilities)

- Commercial backend infrastructure and hosted services.
- Production billing and entitlement enforcement.
- Website administration and deployment.
- Private mobile application development.
- Signing certificates, notarization keys, and other release secrets (stored strictly in the protected `release` GitHub Environment, never in repository source).
- Production deployment infrastructure.
- Confidential operational tooling, keys, and credentials.

When a change crosses these boundaries, implement the public portion behind documented interfaces (`.env.example`, `docs/self-hosting.md`) and state external integration requirements without exposing internal details.

---

## 2. Engineering Principles

- **Understand first:** Inspect relevant crates, protocols, and `docs/` before editing. Never invent paths, flags, or commands.
- **Fix root causes:** Solve underlying defects instead of adding masking workarounds or speculative fallbacks.
- **Keep changes small and cohesive:** Avoid speculative features, unrelated refactors, and unnecessary compatibility layers. Remove obsolete code introduced by your changes.
- **Reuse existing abstractions:** Follow crate boundaries (`rdx-protocol`, `rdx-words`, `rdx-viewer-core`, `rdx-control`, `rdx-input`) and keep OS-specific code isolated in platform crates and `native/`.
- **Respect dependency and lockfile rules:**
  - Never pull host-only crates (`rdx-host`, `rdx-media`, `rdx-session/host`) into viewer or interface crates (`scripts/check_viewer_dependencies.sh`).
  - Avoid unnecessary dependencies. Every crate must satisfy `deny.toml` (permissive licenses, no `openssl`/`openssl-sys`/`native-tls`, crates.io-only sources, no unreviewed advisories or yanked versions).
  - Always pass `--locked` to Cargo and leave `Cargo.lock` and `apps/interface/Cargo.lock` untouched unless intentionally updating dependencies.
- **Preserve behavior and compatibility:** Maintain consistent naming and formatting (`cargo fmt`), preserve supported compatibility and existing features unless directed otherwise, and treat security, reliability, latency, and UX as primary requirements.

---

## 3. Performance Requirements

RDX is a real-time remote desktop system. Pay close attention to:

- **Input-to-display latency and frame pacing:** Keep capture, encode, transport, decode, and presentation latency low; drop stale frames rather than building queues behind slow consumers.
- **Hardware acceleration:** Preserve GPU-resident capture, encode, decode, and presentation paths (VideoToolbox/Metal, DXGI Desktop Duplication/Media Foundation/DirectComposition, VA-API) wherever supported.
- **Hot-path memory and CPU/GPU load:** Avoid per-frame heap allocations, redundant copies, and unnecessary pixel conversions in media, audio, and datagram hot paths (`Cargo.toml` builds hot codec/image/PAKE crates at `opt-level = 3` in dev builds).
- **Network behavior:** Account for bandwidth caps, packet loss, key-frame recovery, high-latency or unstable links, and reconnection (`docs/direct.md`, `docs/video-path.md`, `docs/audio-path.md`).
- **Backpressure, threading, and A/V sync:** Keep queues bounded, coalesce pointer motion without reordering clicks/keys, avoid blocking I/O or slow locks on media/capture/input/UI threads, and keep clock domains explicit (`CLOCK_MONOTONIC` vs. `CLOCK_BOOTTIME` on Linux per `docs/linux-capture.md`).
- **Measurable evidence:** Support performance claims with baseline-vs-candidate comparisons (`scripts/latency_bench.py`, `scripts/latency_compare.py`, `docs/latency.md`, `docs/guest-latency.md`, `docs/latency-windows.md`) or degraded-link simulations (`cargo test --locked -p rdx-direct-media --features sim ...`). Never sacrifice security for performance or invent unsupported targets.

---

## 4. Security Requirements

- **Fail-closed host admission:** Preserve all four admission paths ([README.md](README.md), [docs/session-signaling.md](docs/session-signaling.md)):
  1. Saved LAN pairing (OPAQUE PAKE via `vendor/opaque-ke` and `vendor/voprf`).
  2. Tailscale same-owner, untagged, unshared, unexpired peer identity **plus** `getrdx.io/cap/rdx` capability grant and open-session revocation (`formal/access-rule/AccessRule.tla`).
  3. Owner-minted signed guest links verified on the host (`rdx-guest::judge`), keeping link secrets in URL `#fragment`.
  4. Web Connect short-lived signed grants (`RDX_WEB_GRANT_KEY`) plus host password where set, controlled locally on the host.
  Never weaken admission checks or fall back from a refused LAN/Tailscale connection into a guest or Web Connect path.
- **Transport and input validation:** Preserve Noise/RDX Direct v2 encryption, `rustls` TLS (no OpenSSL/`native-tls`), and strict validation of untrusted packets, bitstreams, and files.
- **Privilege and consent boundaries:** Preserve control socket/pipe permissions, Windows Authenticode and NTFS ACL/reparse-point checks (`docs/windows-host-preview.md`), macOS code-identity continuity (`docs/macos-host.md`), input lease expiry, read-only `rdx doctor`, `rdx mcp` owner gating, and strict separation between OS permissions (Screen Recording, Accessibility, mic, clipboard) and connection authorization.
- **No secret logging or dev leaks:** Never log credentials, pairing codes, link fragments, tokens, signing keys, or raw session/clipboard data. Gate development shortcuts strictly to `RDX_BUILD_CHANNEL=development`, and preserve the `RUSTSEC-2026-0620` stable-Rust guard (`rust-version = "1.88"`).
- **Update integrity:** Preserve Ed25519 manifest verification (`crates/rdx-ops/update-keys/{release,development}.pub`) and SHA-256 verification of archives and component pins.
- **Security regressions and disclosure:** Never weaken security checks to make tests pass; add regression tests for security changes. Report vulnerabilities privately per [SECURITY.md](SECURITY.md) — never in public issues or PRs.

---

## 5. Privacy and Public Repository Hygiene

Every file, test, fixture, commit, PR description, branch name, tag, and CI log is public.

### Never Commit or Publish

- Personal information, unauthorized real names or personal emails, local usernames, or machine-specific paths.
- Private repository references, internal project names, internal infrastructure details, or internal operational docs.
- Real hostnames, device inventories, private network addresses, pairing codes, or invitation links.
- API keys, passwords, access tokens, `.env` / `.env.*` files (except `.env.example`), signing keys, or certificate identities.
- Customer data, real clipboard contents, or private screenshots, recordings, or session captures.

### Required Hygiene

- Use synthetic test data, RFC 5737 documentation addresses (`192.0.2.1`), and RFC 2606 example domains (`example.com`, `example.supabase.co`).
- Configure a pseudonymous single-token Git author name and GitHub noreply email locally ([CONTRIBUTING.md](CONTRIBUTING.md)):
  ```sh
  git config --local user.name "<handle>"
  git config --local user.email "<id>+<handle>@users.noreply.github.com"
  ```
- Install the reviewed privacy hooks (`scripts/install_privacy_hooks.py --reviewed <full-commit-id>`) or inspect `.githooks/`.
- Run privacy checks and manually inspect diffs and commit metadata before every commit and push:
  ```sh
  python3 scripts/privacy_check.py --worktree
  python3 scripts/privacy_check.py --staged
  git diff --cached
  ```
- Keep untracked local config files and raw benchmark/session outputs outside version control and treat them as private.

---

## 6. Testing and Verification

### Verification Contract

- Identify all affected behavior and platforms; reproduce reported defects before fixing when practical.
- Add regression tests covering observable contracts, failure paths, and boundaries, and confirm they detect the original failure.
- Run applicable formatting, linting, build, and test commands without unintended changes to `Cargo.lock` or `apps/interface/Cargo.lock`.
- Exercise real application behavior when feasible; clearly distinguish unit tests, integration tests, simulations, and real-device runs; report unverified behavior honestly ([FEATURES.md](FEATURES.md)).

### Explicit Prohibitions

- Never disable failing tests, weaken assertions, or add arbitrary sleeps to hide races.
- Never silently skip affected platform coverage.
- Never claim hardware verification from compilation alone, claim a feature works solely from mocks, or add production code solely to pass a test.

### Subsystem Verification Commands

**Formatting, privacy, metadata, and workflow policy:**
```sh
cargo fmt --all --check
cargo fmt --all --check --manifest-path apps/interface/Cargo.toml
python3 scripts/privacy_check.py --worktree
python3 scripts/privacy_check.py --staged
PYTHONDONTWRITEBYTECODE=1 python3 scripts/check_interface_version.py
PYTHONDONTWRITEBYTECODE=1 python3 scripts/interface_vendor.py check
python3 -m unittest discover -s scripts -t scripts -p 'test_public_workflows.py' -v
```

**Python and Node tests:**
```sh
scripts/python_tests.sh
node --test npm/rdx/test/launcher.test.mjs
for f in crates/rdx-guest-link/tests/page/*.test.mjs scripts/*.test.mjs scripts/app/*.test.mjs; do
  node --test "$f"
done
```

**Formal access model (TLA+ / TLC, requires Java) and matching Rust tests:**
```sh
scripts/check_access_model.sh
cargo test --locked -p rdx-session --lib access::
cargo test --locked -p rdx-session --test nightly_guard
```

**Dependencies, viewer boundary, and guest WASM/relay:**
```sh
scripts/check_release_dependencies.sh
scripts/check_viewer_dependencies.sh
scripts/check_guest_package.sh
```

**Linux build, ABI, clippy, and codecs (Ubuntu dev packages listed in `.github/workflows/ci-linux.yml`; pass `--exclude rdx-app-linux` without GTK 4 headers):**
```sh
cc -std=c11 -Wall -Wextra -Werror -fsyntax-only crates/rdx-vaapi/abi/check_libva_layout.c
cargo check --locked --workspace --all-targets
cargo check --locked -p rdx-host --features linux-direct-session,direct-audio --all-targets
cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings
cargo clippy --locked --no-deps -p rdx-host --features linux-direct-session,direct-audio --all-targets -- -D warnings
cargo clippy --locked --no-deps --manifest-path apps/interface/Cargo.toml -p rdx-interface-signals --all-targets -- -D warnings
cargo test --locked --manifest-path apps/interface/Cargo.toml -p rdx-interface-signals
scripts/check_linux_codecs.sh
```

**macOS workspace, GPUI interface, Swift viewer, sanitizers, and feature matrix (on macOS):**
```sh
cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --skip automatic_bandwidth_respects_caps_and_remeasures_after_they_are_lifted
cargo test --locked -p rdx-guest-link --test pipe -- automatic_bandwidth_respects_caps_and_remeasures_after_they_are_lifted --exact
cargo test --locked -p rdx-direct-media --features sim --test proxy_promptness --test loopback --example dm_replay
cargo test --locked --manifest-path apps/interface/Cargo.toml --workspace
cargo test --locked --manifest-path apps/interface/Cargo.toml --workspace --features rdx-interface/development
node crates/rdx-direct-audio/sanitizer/test-opus.mjs
node native/presenter/test-presenter.mjs
node native/presenter/test-h264-parse.mjs
node native/presenter/test-av1-parse.mjs
PYTHONDONTWRITEBYTECODE=1 python3 scripts/app_bindings.py && (cd apps/macos && xcrun swift test)
scripts/python_tests.sh --macos-only
scripts/check_macos_features.sh
```

**Windows crates, host sessions, and GPUI interface (Windows PowerShell):**
```powershell
cargo clippy --locked --no-deps -p rdx-app-windows -p rdx-windows-lifetime -p rdx-windows-task -p rdx-win-desktop -p rdx-agent -p rdx --all-targets -- -D warnings
cargo clippy --locked -p rdx-host --no-default-features --features windows-owned-session,windows-direct-session,guest-links --all-targets -- -D warnings
cargo test --locked -p rdx-host --no-default-features --features windows-owned-session,windows-direct-session,guest-links --lib
cargo test --locked -p rdx-app-windows -p rdx-windows-lifetime -p rdx-windows-task -p rdx-win-desktop
cargo test --locked -p rdx-host --no-default-features --features windows-startup-owner --bin rdx-startup
cargo test --locked --manifest-path apps/interface/Cargo.toml --workspace
```

**Unsigned CLI preview smoke test:**
```sh
python3 scripts/ci_preview.py --output /tmp/rdx-ci-preview
```

---

## 7. Platform-Specific Guidance

- **macOS (`macos-15`, `MACOSX_DEPLOYMENT_TARGET=14.0`):** AppKit + Metal session windows in `apps/macos` (SwiftPM + UniFFI via `scripts/app_bindings.py`; never track generated files under `apps/macos/Sources/RDXCore/`), GPUI home/settings bundle (`apps/interface`, `scripts/app/check_nested_interface.py`), shared presenter (`native/presenter`), virtual mic (`native/macos/virtmic`), TCC permission separation, and code-identity continuity (`docs/macos-host.md`, `scripts/check_macos_continuity.py`).
- **Windows (`windows-latest`):** Win32/DirectComposition viewer (`crates/rdx-app-windows`), DXGI Desktop Duplication + Media Foundation H.264 encoder (`crates/rdx-win-desktop`; resolve `mfplat.dll` dynamically for Windows N), task/lifetime helpers (`crates/rdx-windows-task`, `crates/rdx-windows-lifetime`), virtual mic driver (`native/windows/virtmic`, `docs/windows-virtmic-signing.md`), NTFS ACL/reparse/handle-pinning and Firewall rules (`docs/windows-host-preview.md`), and interface packaging (`scripts/windows/build_interface.ps1`, `scripts/windows/check_interface_package.ps1`).
- **Linux (`ubuntu-latest` / `x86_64-unknown-linux-gnu`):** GTK 4/libadwaita viewer (`crates/rdx-app-linux`), X11 (`crates/rdx-x11`, refuses XWayland) and wlroots Wayland (`crates/rdx-wayland`) capture/input (`docs/linux-capture.md`), PipeWire/PulseAudio sound (`crates/rdx-linux-sound`), VA-API (`crates/rdx-vaapi`, `docs/linux-vaapi.md`), and system OpenH264 (`crates/rdx-openh264`) with C ABI layout checks. On headless Linux, keyring/display-dependent suites run via CI or isolated Xvfb harnesses (`scripts/verify_linux_x11_desktop.py`, `scripts/verify_linux_x11_input.py`, `scripts/verify_linux_x11_pointer.py`).
- **Cross-platform:** Assess impacts across macOS, Windows, Linux, and WASM guest sessions. Contributors are not required to own every OS or GPU; rely on CI where needed and explicitly list untested platforms and hardware paths.

---

## 8. Protecting Existing User Environments

Never perform destructive operations against an existing user environment during local testing without explicit authorization:

- Never delete or reset VPN/Tailscale profiles, account sessions, device pairings, or network/firewall configurations.
- Never overwrite installed apps, modify production services/daemons/launchd/Task Scheduler entries, remove keychain/keyring credentials, kill unrelated processes, or delete user application data.

Always use isolated temporary directories (`mktemp -d`), `RDX_STATE_DIR` (`.env.example`), synthetic fixtures, and owned processes, cleaning up only resources created by the test.

---

## 9. Public CI/CD Requirements

Six workflows under `.github/workflows/` are enforced by `scripts/public_workflow_policy.py` and `scripts/test_public_workflows.py`:

1. **`pr-contributor-gate.yml`** (`pull_request_target`): Separate fail-closed allowlist check against default-branch `.github/allowed-contributors.json`.
2. **`check.yml`** (`ubuntu-latest`): 6 required checks — `Compute base commit`, `Privacy scan`, `License and repository metadata`, `Python and Node tests`, `Release dependencies`, `Guest WebAssembly and relay`.
3. **`ci-linux.yml`** (`ubuntu-latest`): 2 required checks — `Linux (ubuntu-latest)`, `CLI preview (ubuntu-latest)`.
4. **`ci-macos.yml`** (`macos-15`): 4 required checks — `macOS (macos-15)`, `macOS desktop bundle`, `Development and release features`, `CLI preview (macos-15)`.
5. **`ci-windows.yml`** (`windows-latest`): 3 required checks — `Windows (windows-latest)`, `Windows interface and package`, `CLI preview (windows-latest)`.
6. **`release.yml`** (`push.tags: ['v*']`, `workflow_dispatch`): Protected-tag multi-platform desktop release workflow (`macos-arm64`, `windows-x64`, `linux-x64`, `linux-arm64`) gated by the `release` GitHub Environment, signing manifests with `rdx-update-sign` and atomically publishing draft-then-live GitHub Releases with platform archives, component archives, `manifest.json`, `manifest.json.sig`, `latest.json`, and `SHA256SUMS` (`scripts/release/`).

### Mandatory Invariants and Prohibitions

- Preserve all **15 required checks** on protected `main`, protected release tags (`v*`), and the separate contributor gate.
- Use only standard GitHub-hosted runners (`ubuntu-latest`, `macos-15`, `windows-latest`, plus `ubuntu-24.04-arm` in `release.yml`), least-privilege permissions (`contents: read` for CI; `contents: read` + `pull-requests: write` only for `pr-contributor-gate.yml`; `contents: write` only for `release.yml`), full 40-char commit SHA pinning, and the approved action allowlist (`actions/checkout`, `actions/setup-node`, `actions/setup-python`, `actions/upload-artifact`, `Swatinem/rust-cache`, plus `actions/download-artifact` in `release.yml`).
- Keep the 5 CI/PR workflows strictly credential-free (no `secrets.*`, no `environment`) and restrict 1-day unsigned CLI preview uploads to pushes on protected `main`. In `release.yml`, every job must require `environment: release`, triggers must never include `pull_request` or `pull_request_target`, and `secrets.*` may only appear inside `env:` mappings (never interpolated in `run:`, `with:`, or `if:`).
- **Prohibited:** Self-hosted runners, paid/larger runners without maintainer authorization, secrets in CI/PR workflows, private infrastructure dependencies in source, executing untrusted PR code in `pull_request_target`, or bypassing required checks.
- **Investigating failures:** Inspect logs for the exact PR head SHA, separate transient runner flakes from code/policy regressions, reproduce locally when possible, and confirm all 15 checks pass on the final commit SHA.

### CI Path Scoping and Runner Architecture

- **Trusted fail-closed path and preview scoping (`scripts/ci_scope.py`, `scripts/test_ci_scope.py`):** Each OS CI workflow (`ci-macos.yml`, `ci-linux.yml`, `ci-windows.yml`) runs a fast `ubuntu-latest` `scope` job that executes `origin/main:scripts/ci_scope.py` (so a PR cannot tamper with its own filter).
  - Non-PR events (`push`, `workflow_dispatch`), empty diffs, shared crates, `native/presenter/`, `crates/rdx-openh264/`, `crates/rdx-guest-page/`, `THIRD-PARTY-NOTICES.md`, `scripts/ci_scope.py`, and unknown paths always fail closed (`run=true`).
  - Docs-only, release-only (`release.yml`, `scripts/release/*`), policy/privacy-script, `formal/`, `npm/`, and single-OS PRs skip unaffected native runners; `CLI preview (*)` skips regular PRs unless preview/workflow files change (still running and uploading on protected `main` pushes and `workflow_dispatch`).
  - Every native workflow uses lightweight `ubuntu-latest` `if: always()` gate jobs (e.g., `macOS (macos-15)`, `macOS desktop bundle`, `Development and release features`, `Linux (ubuntu-latest)`, `Windows (windows-latest)`, `Windows interface and package`) that assert `needs.scope.result == 'success'` so a `scope` failure always fails closed.
- **Single-VM macOS CI (`ci-macos.yml`):** Consolidates workspace tests, GPUI interface checks, SwiftPM/bundle verification, and `scripts/check_macos_features.sh` onto one `macos-15` job (`macos-ci`) with one shared `Swatinem/rust-cache` (keeping `vendor/` timestamps normalized), reducing PR `macos-15` runner acquisitions from 4 to 1. Runs workspace tests with `RUST_TEST_THREADS=3` while isolating the synthetic bandwidth regression and busy-loopback `crates/rdx-direct-media/tests/audio.rs` tests under `--test-threads=1`.

### Cutting a Desktop Release (`v*`)

1. Bump `[workspace.package].version` in both `Cargo.toml` and `apps/interface/Cargo.toml` (verified by `scripts/check_interface_version.py`) and merge to `main`.
2. Create and push an annotated tag matching the workspace version (`git tag -a vX.Y.Z -m "Release vX.Y.Z" && git push origin vX.Y.Z`), which triggers `.github/workflows/release.yml` (protected by the `v*` tag ruleset and the `release` GitHub Environment).
3. Approve the `release` environment deployment in GitHub Actions:
   - **Build stage (4 parallel jobs):** Builds and stages `macos-arm64` (Developer ID-signed, Apple notarized, and stapled via `scripts/release/build_macos.py`), `windows-x64` (unsigned via `scripts/release/build_windows.py`), `linux-x64`, and `linux-arm64` (`ubuntu-24.04-arm`, via `scripts/release/build_linux.py`), uploading 1-day `release-*` artifacts.
   - **Publish stage (`Sign manifest and publish GitHub Release`, also gated by `release` environment approval):** Runs `scripts/release/publish_github.py` to verify every staged archive SHA-256 and size, verify `RDX_UPDATE_SIGNING_KEY` (single-line base64 of the raw 85-byte PKCS#8 key file) against `crates/rdx-ops/update-keys/release.pub`, sign and verify `manifest.json` + `manifest.json.sig` with `rdx-update-sign`, create or reuse a draft GitHub Release for `vX.Y.Z`, upload all component archives, platform archives, `manifest.json`, `manifest.json.sig`, `latest.json`, and `SHA256SUMS`, and atomically publish the release.
4. **Required `release` environment secrets** (stored strictly in GitHub Environment settings, never in repo source): `APPLE_API_ISSUER_ID`, `APPLE_API_KEY_ID`, `APPLE_API_KEY_P8_BASE64`, `MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`, `MACOS_SIGNING_IDENTITY`, `RDX_ACCOUNT_ANON_KEY`, `RDX_ACCOUNT_URL`, `RDX_GUEST_PLAN_KEY`, `RDX_RELEASE_RELAY`, `RDX_RELEASE_TEAM_ID`, `RDX_UPDATE_SIGNING_KEY`, `RDX_WEB_GRANT_KEY`.
5. **Retry without rebuilding:** If the publish job fails after all 4 target builds succeed (for example after updating an environment secret), `gh run rerun <run-id> --failed` reuses the already-uploaded 1-day `release-*` artifacts and re-runs only the publish job.

---

## 10. Git, Documentation, and Completion Workflow

### Development Lifecycle

1. Read `AGENTS.md`, [CONTRIBUTING.md](CONTRIBUTING.md), and [SECURITY.md](SECURITY.md), and inspect relevant code and `docs/`.
2. Check `git status` and preserve unrelated working-tree changes; branch from `main` without interfering with other active branches.
3. Establish a baseline, implement minimal cohesive changes, and add/update regression tests.
4. Update public docs (`README.md`, `FEATURES.md`, `.env.example`, `docs/`) whenever behavior, CLI flags, config, installation, dependencies, platforms, architecture, protocols, security assumptions, self-hosting, or verification steps change. Link to authoritative docs rather than duplicating them; use nested `AGENTS.md` files only when a subsystem genuinely needs specialized guidance.
5. Run verification and privacy checks, review `git diff --cached`, commit logically grouped changes with a pseudonymous GitHub noreply identity, open a PR via `.github/PULL_REQUEST_TEMPLATE.md` when authorized (respecting `.github/allowed-contributors.json` and `.github/CODEOWNERS`), and confirm all required CI checks pass.
6. Never bypass branch/tag protection, force-push protected branches, or alter repository security settings during routine work.

### Completion Summary

Every completed task must report evidence-backed results covering:

- What changed and why.
- Files and subsystems affected.
- Exact verification commands run and their outcomes.
- CI status (when applicable) and platforms actually tested vs. untested.
- Security and privacy implications.
- Remaining limitations or unresolved issues.
