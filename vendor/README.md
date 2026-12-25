# Vendored crates

RDX builds three crates.io crates from copies kept here, through `[patch.crates-io]` in the root `Cargo.toml` (and
`opaque-ke` + `voprf` in `apps/ios/rust/Cargo.toml`). `vendor/` is excluded from the workspace, so these are
dependencies, not members, and their dev-dependencies stay out of `Cargo.lock`.

| Crate | Upstream version | Source |
| --- | --- | --- |
| `opaque-ke` | 4.0.1 | crates.io, the same as tag `v4.0.1` of github.com/facebook/opaque-ke, plus that tag's `src/tests` |
| `voprf` | 0.5.0 | crates.io, the same as tag `v0.5.0` of github.com/facebook/voprf |
| `sctp-proto` | 0.10.9 | crates.io (`sctp-proto` 0.10.9, github.com/algesten/sctp-proto) |

`opaque-ke` and `voprf` are Meta's, under MIT or Apache-2.0 (each crate's `LICENSE-MIT` and `LICENSE-APACHE`).
`sctp-proto` is dual-licensed MIT or Apache-2.0 (`vendor/sctp-proto/LICENSE-MIT` and `LICENSE-APACHE`).

## Why

LAN pairing (`crates/rdx-session/src/lan`) runs OPAQUE with Ristretto255 for the OPRF and the key exchange. Upstream,
both crates depend on elliptic-curve 0.13 whatever suite they run, and elliptic-curve 0.13 depends on crypto-bigint 0.5,
which RUSTSEC-2026-0387 covers (timing variability in arithmetic meant to be constant-time; fixed only in 0.7.6, which
elliptic-curve 0.13 cannot take). The Ristretto255 suite never ran that arithmetic, but no released opaque-ke or voprf
was on a newer elliptic-curve, so these copies drop elliptic-curve from RDX's build instead.

## What is changed

Every change is marked `RDX:` in the source.

- `elliptic-curve` is an optional feature of both crates, on by default as upstream's behaviour was, and off in RDX's
  build (rdx-session takes opaque-ke without default features, and opaque-ke takes voprf without them). Without it, the
  generic elliptic-curve groups (the NIST curves), opaque-ke's ECDSA SIGMA-I (its `ecdsa` feature now turns the feature
  on) and voprf's blanket `CipherSuite` impl for `VoprfParameters` are compiled out.
- voprf's Ristretto255 group called `elliptic_curve::hash2curve::ExpandMsgXmd` for hash-to-group and hash-to-scalar.
  `voprf/src/group/expand.rs` is a local `expand_message_xmd` (RFC 9380, section 5.3.1) that follows elliptic-curve
  0.13.8's implementation step for step, so the bytes on the wire and the saved pairings are unchanged.
- opaque-ke turns on generic-array's `zeroize` feature itself, which elliptic-curve used to turn on for it.
- The manifests are the published, normalized ones without author addresses, examples and benches.

## Checks

Run in a copy outside the repository (each crate's tests need its dev-dependencies, which pull elliptic-curve back in
for the NIST suites), with opaque-ke's copy patched to use this voprf:

- `voprf`: `cargo test --all-features`. This holds every RFC 9380 appendix K expand_message_xmd vector (SHA-256, SHA-256
  with an oversize DST, SHA-512), a comparison with elliptic-curve's ExpandMsgXmd over split inputs, short and oversize
  DSTs and output lengths up to the limit, and RFC 9497's vectors for every suite, Ristretto255 among them.
- `opaque-ke`: `cargo test --features argon2,ristretto255,std,ecdsa,curve25519,ed25519`, its own and RFC 9807's
  vectors.
- RDX's own LAN pairing tests: `cargo test -p rdx-session --features experimental-lan`.

## Upstream fixes are tracked by hand

Nothing updates these copies. Watch github.com/facebook/opaque-ke and github.com/facebook/voprf, and RustSec, for
fixes, and port them here with the checks above. When both crates release on an elliptic-curve whose crypto-bigint is
0.7.6 or later, or without elliptic-curve, go back to crates.io: remove the two `[patch.crates-io]` sections and this
folder, and update both lockfiles.

## `sctp-proto` 0.10.9 (WebRTC DataChannel WAN transport)

### Why

Browser Direct P2P (`crates/rdx-guest-link/src/p2p_webrtc.rs`, via `str0m` 0.24.1) runs unreliable, unordered
(`maxRetransmits: 0`) video datagrams over `sctp-proto`. Upstream `sctp-proto` 0.10.9 hardcodes RFC 4960 parameters
that throttle bursty 2560×1440@60 video over 40–60 ms WAN links: a `4 * MTU` (~4.4 KiB) initial `cwnd`, `cwnd` growth
gated strictly on `pending_len() != 0` at the SACK instant (stagnating across 60 fps inter-frame gaps), `1 * MTU / RTT`
linear congestion-avoidance recovery, `cwnd / 2` halving on single unreliable (`maxRetransmits: 0`) packet drops,
`1 * MTU` `cwnd` reset on `T3RTX`, and `3000 ms` / `1000 ms` initial/minimum RTOs.

### What is changed

Every change is marked `RDX:` in `vendor/sctp-proto/`:

- `src/config.rs`: lowered `RTO_INITIAL` from `3000 ms` to `500 ms` and `RTO_MIN` from `1000 ms` to `400 ms` (matching
  Chromium `dcSCTP`'s `dcsctp_options.h` so `maxRetransmits: 0` tail drops emit `FORWARD-TSN` promptly without firing
  spuriously before a peer's 200 ms RFC 4960 delayed SACK).
- `src/association/mod.rs`:
  - raised initial `cwnd` to `32 * mtu` (~38 KiB at 1200 B MTU) so camera-pan bursts after idle do not choke behind
    3–4 shards;
  - passed pre-SACK `inflight_bytes()` into `on_cumulative_tsn_ack_point_advanced` and treat `cwnd` as utilized when
    `pending_len() != 0 || outstanding_before >= cwnd / 2`, preventing app-limited `cwnd` starvation across bursty
    60 fps frames while keeping `cwnd` bounded during idle;
  - raised Congestion Avoidance growth to `max(2 * mtu, cwnd / 16)` per RTT;
  - on Fast Recovery triggered by an unreliable `maxRetransmits: 0` chunk (non-DCEP), apply a gentler `7/8 * cwnd`
    backoff (floored at `4 * mtu`) while keeping RFC 4960 `cwnd / 2` backoff for reliable streams;
  - paced duplicate `FORWARD-TSN` retransmits for the same `advanced_peer_tsn_ack_point` to once per SRTT (min 50 ms)
    instead of spamming a duplicate `FORWARD-TSN` on every incoming gap SACK during a 1-RTT WAN flight;
  - floored `cwnd` at `4 * mtu` (instead of `1 * mtu`) on `T3RTX` timeout to prevent single-packet deadlock.
- `Cargo.toml`: published normalized manifest with author emails and redundant `homepage` removed.
- `src/association/association_test.rs`, `src/endpoint/endpoint_test.rs`, `tests/partial_reliability.rs`: replaced
  RFC 1918 test-fixture IPs with RFC 5737 `192.0.2.x` documentation addresses and adjusted tests whose assertions
  depended on the old `4 * mtu` initial `cwnd` or `1 * mtu` `T3RTX` floor.

### Checks

Run in a copy outside the repository (`vendor/` is excluded from the workspace so dev-dependencies stay out of
`Cargo.lock`):

- `cargo test` in a temp copy of `vendor/sctp-proto` (unit tests + `tests/partial_reliability.rs`).
- `cargo test --locked -p rdx-guest-link --features webrtc-p2p p2p_webrtc`.

## The interface's GPUI and AccessKit copies

The GPUI interface (`apps/interface`, a Cargo workspace of its own) builds Zed's gpui from copies kept here, taken
through `[patch.crates-io]` in `apps/interface/Cargo.toml`. They are two families:

| Folder | Crates |
| --- | --- |
| `vendor/gpui/<name>-<version>/` | 21 crates of one publisher on crates.io: `gpui-base` 0.9.0 and the twenty `gpui-pre`, `gpui-pre-*` crates at 0.3.11 (a weekly snapshot of Zed's gpui at zed@f816e1f) |
| `vendor/accesskit/<name>-<version>/` | the 5 patched AccessKit crates: `accesskit_atspi_common` 0.19.1, `accesskit_consumer` 0.38.0, `accesskit_macos` 0.26.3, `accesskit_unix` 0.22.1, `accesskit_windows` 0.34.0 |

### Why

- The snapshot has one publisher, an individual account. A yank would fail `yanked = "deny"` in cargo-deny and stop the
  build, and a stalled snapshot would leave RDX unable to patch the code it runs. Every crate of that publisher in the
  interface's lock is therefore kept here. Zed's own forks (`zed-font-kit`, `zed-xim`, `zed-scap`) stay on crates.io.
- Four AccessKit crates and two of the GPUI crates carry accessibility patches that the screen-reader walkthrough
  (VoiceOver, Orca, Narrator) needed. `accesskit_unix` 0.22.1 carries a protocol fix instead (its AT-SPI cache
  signals, #703). `accesskit` 0.24.1 is unpatched and stays on crates.io.

### What is recorded and checked

`vendor/interface-crates.toml` records, for each copy, the sha256 of the published `.crate` file, the sha256 of the
folder's tree (every file's path and hash, in order) and the files in which the copy differs from the published crate.
Two commands of `scripts/interface_vendor.py` enforce it:

- `check` works offline and is run by the release gate: each folder still hashes to its recorded tree, the two family
  folders hold nothing the manifest does not list, `apps/interface/Cargo.toml` patches exactly those folders, and
  `apps/interface/Cargo.lock` holds them as path packages and none of them from a registry. A path dependency has no
  checksum in the lock, so this stands in for it.
- `verify-upstream` compares each copy with the published crate (the local Cargo cache, else crates.io): the `.crate`
  file must have the recorded sha256, and the files in which the copy differs must be exactly the ones the manifest
  lists. Run it when vendoring or bumping.

`.gitattributes` turns line-ending conversion off for both folders, since a Windows checkout with `core.autocrlf` would
otherwise change their bytes and their tree hashes. Every copy is the published crate unpacked byte for byte, including
`.cargo_vcs_info.json` and `Cargo.toml.orig`, apart from the files the manifest lists. The patches, and the few changes
that are not patches (the privacy check's), are in `vendor/PATCHES.md`; a patch is marked `RDX spike patch (G-1)` or
`RDX patch (<what it is for>)` in the source.

### Bumping

1. Take the newest `gpui-pre` that is at least 7 days old and not yanked, and the `gpui-base` that pins it.
2. Replace the folders from the new `.crate` files.
3. Re-apply each patch, or drop it where upstream has fixed the defect.
4. Update the manifest, using `scripts/interface_vendor.py hash` for the tree hashes, then run `verify-upstream`.
5. Bump the `=` pins in `apps/interface/Cargo.toml`, and update only the GPUI family in `apps/interface/Cargo.lock`.
6. Run cargo-deny with the Linux targets. A new finding is the owner's call and is never excepted silently.
7. Build and run clippy on macOS, Windows and Linux.
8. A bump that touches gpui's accessibility code, or any AccessKit crate, runs the screen-reader walkthrough again.
