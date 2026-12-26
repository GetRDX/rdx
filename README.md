# RDX

[![Check](https://github.com/getrdx/rdx/actions/workflows/check.yml/badge.svg?branch=main)](https://github.com/getrdx/rdx/actions/workflows/check.yml)
[![CI (Linux)](https://github.com/getrdx/rdx/actions/workflows/ci-linux.yml/badge.svg?branch=main)](https://github.com/getrdx/rdx/actions/workflows/ci-linux.yml)
[![CI (macOS)](https://github.com/getrdx/rdx/actions/workflows/ci-macos.yml/badge.svg?branch=main)](https://github.com/getrdx/rdx/actions/workflows/ci-macos.yml)
[![CI (Windows)](https://github.com/getrdx/rdx/actions/workflows/ci-windows.yml/badge.svg?branch=main)](https://github.com/getrdx/rdx/actions/workflows/ci-windows.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Rust 1.88+ stable](https://img.shields.io/badge/rust-1.88%2B%20stable-orange)](Cargo.toml)

Remote desktop from your terminal (`0.3.0`) — [github.com/getrdx/rdx](https://github.com/getrdx/rdx).

Run `rdx host` on the computer you want to reach, then `rdx join <target>` from another device. RDX opens a native viewer window with the remote screen, keyboard, mouse, system audio, optional microphone forwarding, and clipboard transfer.

## Host Admission Model

RDX never adds a connect-time approval prompt on either device, and every authorization check fails closed. A host admits a device in **exactly four ways**, and a refusal on the first two never falls back into a guest link or Web Connect:

1. **Saved LAN pairing.** The first LAN connection between two devices uses a short one-time pairing code shown in the host's terminal (OPAQUE PAKE). After that, the saved pairing connects without a code or prompt (`rdx devices` / `rdx devices forget <id>`). See [docs/lan-pairing.md](docs/lan-pairing.md).
2. **Tailscale application capability grant (`getrdx.io/cap/rdx`).** The host verifies the connecting peer through the local Tailscale daemon first (same Tailscale owner, untagged, unshared, unexpired; the host's own computer is always refused), and then requires the `getrdx.io/cap/rdx` capability granted toward that host in the Tailscale admin console (`rdx host access` / `rdx host access snippet <device>`). No fallback or default admits a Tailscale device without the grant, and revoking access ends an open session within about 10 seconds. See [docs/session-signaling.md](docs/session-signaling.md#the-hosts-access-rule).
3. **Owner-minted guest links.** Available in both development and release builds behind a signed guest plan (`rdx host guest`), admitting one browser guest at a time until its deadline or until turned off. While live, the host dials out to a byte-copying splice (`rdx-guest-splice`); end-to-end Noise encryption and admission (`rdx-guest::judge`) stay on the host, and the link secret stays in the URL `#fragment`.
4. **Web Connect.** A browser on the account page of the RDX account this computer is signed in to, holding a short-lived signed connect grant (`RDX_WEB_GRANT_KEY`, paired at the relay within 60 seconds and used once, verified locally by the host) plus the host's connection password where one is set (checked only by the host). Controlled locally on the host via "RDX Hosted" (`rdx host web on|off`); nothing on a remote website can enable it.

OS-required permission setup (such as macOS Screen Recording and Accessibility) is kept strictly separate from connection authorization. `rdx doctor` is always read-only and never prompts.

Core development happens here through pull requests. See [Contributing](CONTRIBUTING.md) for the pre-push privacy checks, Linux, macOS, and Windows CI, and unsigned CLI previews from protected `main`.

## Architecture

- **Core host, CLI, and TUI (Rust):** `crates/rdx-host` (`rdx-host`), `crates/rdx` (`rdx` CLI and `rdx tui`), `crates/rdx-ops` (diagnostics, installation, and Ed25519-verified updates), `crates/rdx-session` (Tailscale and LAN signaling/access control), `crates/rdx-control` (local control transport), `crates/rdx-guest` / `crates/rdx-guest-link` (guest links and `rdx-guest-splice`), `crates/rdx-account`, and `crates/rdx-words` (shared user-facing copy).
- **RDX Direct v2 media transport:** `crates/rdx-direct-media`, `crates/rdx-direct-audio`, `crates/rdx-datagram`, `crates/rdx-vaapi`, and `crates/rdx-openh264` deliver encrypted UDP video (hardware H.264, HEVC, and AV1 where supported) and Opus Direct audio. See [docs/direct.md](docs/direct.md), [docs/video-path.md](docs/video-path.md), and [docs/audio-path.md](docs/audio-path.md).
- **Native desktop viewers and interface:**
  - **macOS:** Native Swift / AppKit + Metal viewer (`apps/macos`) bound via UniFFI (`crates/rdx-app`, `crates/rdx-bindgen`).
  - **Windows:** Native Win32 / DirectComposition viewer (`crates/rdx-app-windows`, `crates/rdx-win-desktop`).
  - **Linux:** Native GTK 4 viewer (`crates/rdx-app-linux`, `crates/rdx-x11`, `crates/rdx-wayland`, `crates/rdx-linux-sound`).
  - **Shared interface:** GPUI home and settings shell (`apps/interface`), backed by shared Rust viewer state (`crates/rdx-viewer-core`). See [docs/native-viewer.md](docs/native-viewer.md).
- **Agent MCP server (`rdx mcp`):** Built-in MCP server (`crates/rdx-agent`, headless or `rdx mcp --headed`) gated by an explicit local owner switch (`rdx mcp on|off|status`). See [docs/cli.md](docs/cli.md#agent-mcp).

See [FEATURES.md](FEATURES.md) for verified hardware evidence versus unverified platform coverage, and [CHANGELOG.md](CHANGELOG.md) for release history.

## Building & Testing from Source

### Prerequisites

- **Stable Rust `>= 1.88`** (`Cargo.toml` sets `rust-version = "1.88"`). Nightly Rust builds are intentionally blocked by a compile-time guard for `RUSTSEC-2026-0620` (`curve25519-dalek` AVX-512 backend) unless you explicitly opt in with `RDX_ALLOW_NIGHTLY_RUST=1`.
- **Node.js `>= 22.12`** (for guest-page, presenter, and npm launcher tests) and **Python `>= 3.12`** (for privacy, workflow, and packaging checks).
- On **Linux**, building the full workspace including `rdx-app-linux` requires GTK 4, libadwaita, VA-API, OpenH264, PipeWire, PulseAudio, Wayland, X11, D-Bus, and OpenSSL development headers (see `.github/workflows/ci-linux.yml` for the exact Ubuntu package list). Without GTK 4 headers installed, pass `--exclude rdx-app-linux`.

### Common Commands

```sh
cargo build --locked
cargo run --locked -- doctor
cargo test --locked --workspace
python3 scripts/privacy_check.py --worktree
scripts/python_tests.sh
```

The GPUI desktop interface lives in a separate Cargo workspace (`apps/interface/Cargo.toml`). On headless Linux without a D-Bus Secret Service keyring or display server, run the headless-clean test subset and full formatting, Clippy, Node, and policy commands documented in [CONTRIBUTING.md](CONTRIBUTING.md#testing--honest-verification). For the full CLI and TUI command reference, see [docs/cli.md](docs/cli.md).

## Formal Verification (TLA+ Access Rule Model)

RDX's Tailscale host access rule is formally modeled in TLA+ under [`formal/access-rule/`](formal/access-rule/AccessRule.tla) alongside its matching Rust implementation in `crates/rdx-session/src/access.rs`, `crates/rdx-session/src/connection.rs`, `crates/rdx-session/src/tailscale.rs`, and `crates/rdx-session/src/access/watch.rs`:

- [`formal/access-rule/AccessRule.tla`](formal/access-rule/AccessRule.tla) & [`formal/access-rule/AccessRule.cfg`](formal/access-rule/AccessRule.cfg) — models identity-before-capability admission, fail-closed handling for tagged/shared/other-owner/unknown/self peers, and open-session revocation (`UNANSWERED_LIMIT = 3`).
- [`formal/access-rule/AccessRuleBroken.tla`](formal/access-rule/AccessRuleBroken.tla) & [`formal/access-rule/AccessRuleBroken.cfg`](formal/access-rule/AccessRuleBroken.cfg) — negative-control twin proving TLC catches a missing-grant regression (`Invariant Safety is violated`).

To run TLC and the matching Rust decision-table test locally:

```sh
# Model-check the access rule with TLC (tla2tools.jar)
java -cp tla2tools.jar tlc2.TLC -config formal/access-rule/AccessRule.cfg formal/access-rule/AccessRule.tla

# Verify the negative-control twin fails Safety as expected
java -cp tla2tools.jar tlc2.TLC -config formal/access-rule/AccessRuleBroken.cfg formal/access-rule/AccessRuleBroken.tla

# Run the matching Rust decision-table tests
cargo test --locked -p rdx-session --lib access::tests::a_device_is_let_in_by_the_capability_and_by_nothing_else
```

## Self-Hosting & Custom Builds

You can compile RDX against your own account service, relay, update feed, or run a self-hosted `rdx-guest-splice` relay with zero hardcoded production project references:

- Copy [`.env.example`](.env.example) to an untracked local file (never commit `.env` or `.env.local`) and fill in your own endpoints and Ed25519 keys.
- Follow the end-to-end quickstart in [`docs/self-hosting.md`](docs/self-hosting.md) covering `scripts/guest_pkg.sh`, `rdx-guest-plan`, `rdx-guest-splice`, reverse-proxy TLS termination, metering, and custom update feeds.

## Official Updater Public Keys

Official `rdx update` Ed25519 verification keys are checked into this repository so anyone can audit or reproduce verification of official release and development manifests:

- [`crates/rdx-ops/update-keys/release.pub`](crates/rdx-ops/update-keys/release.pub)
- [`crates/rdx-ops/update-keys/development.pub`](crates/rdx-ops/update-keys/development.pub)

Only public verification keys are stored in the repository; private signing keys are never committed. Self-hosters publishing their own update feed can replace these keys in their own builds as described in [docs/self-hosting.md](docs/self-hosting.md).

## Documentation

- [CLI & TUI reference](docs/cli.md)
- [Self-hosting quickstart](docs/self-hosting.md) & [`.env.example`](.env.example)
- [Tailscale signaling & host access rule](docs/session-signaling.md)
- [LAN pairing](docs/lan-pairing.md)
- [RDX Direct v2](docs/direct.md)
- [Native desktop viewer](docs/native-viewer.md) & [native presenter](docs/native-presenter.md)
- [macOS host identity & signing](docs/macos-host.md)
- [Windows host preview](docs/windows-host-preview.md) & [Linux capture](docs/linux-capture.md)
- [Persistent listening](docs/listening.md) & [clipboard transfer](docs/clipboard.md)
- [Latency benchmark](docs/latency.md)

## Community & Security

- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) for the contributor allowlist process, workspace layout, CI checks, and privacy/git-hygiene requirements.
- **Support & Issues:** See [SUPPORT.md](SUPPORT.md) for diagnostics, troubleshooting docs, and [GitHub Issues](https://github.com/getrdx/rdx/issues/new/choose).
- **Security:** Report vulnerabilities privately via [GitHub Security Advisories](https://github.com/getrdx/rdx/security/advisories/new) — see [SECURITY.md](SECURITY.md).
- **Code of Conduct:** See [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

Dual-licensed under either:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option. Copyright 2026 Gacnt Software Inc. See [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) for bundled third-party notices.
