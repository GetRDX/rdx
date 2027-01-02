# Self-Hosting RDX

RDX is built so you can compile your own binaries against your own endpoints and run your own guest-link splice (`rdx-guest-splice`) without any hardcoded production project references.

Use [`.env.example`](../.env.example) as a reference. Cargo reads exported environment variables. It does not load the template. Set only the values you need. Keep signing keys, bearer tokens, and generated plans outside the checkout. Never trust a published test key in a deployment.

## Prerequisites

- **Stable Rust `>= 1.88`** (`Cargo.toml` sets `rust-version = "1.88"`). Nightly `rustc` builds fail closed citing `RUSTSEC-2026-0620` (`curve25519-dalek` AVX-512 backend) unless `RDX_ALLOW_NIGHTLY_RUST=1` is set explicitly.
- **For the browser guest-page WASM bundle (`--assets`):**
  ```sh
  rustup target add wasm32-unknown-unknown
  cargo install wasm-bindgen-cli --version 0.2.128 --locked
  ```

## Quickstart: Self-Hosted Guest-Link Splice (`rdx-guest-splice`)

### 1. Build the Guest-Page WASM Package

```sh
bash scripts/guest_pkg.sh ./dist/pkg
```

This builds `crates/rdx-guest-page` into `./dist/pkg/rdx_guest_page.js` and `./dist/pkg/rdx_guest_page_bg.wasm`.

If you compile `rdx-guest-splice` with `RDX_RELAY_BUILD_ID=<id>`, also write `<id>` to `./dist/pkg/build-id` (single line; `rdx-guest-splice` checks it locally and never serves it over HTTP).

### 2. Generate a Guest Plan Keypair and Mint a Plan

```sh
cargo build --release --locked -p rdx-guest-link --bin rdx-guest-plan

umask 077
PLAN_DIR="$(mktemp -d)"
./target/release/rdx-guest-plan --generate-key --key "$PLAN_DIR/issuer.key"
```

Keep this shell open for the next steps. The tool prints a public key assignment. Export that value as `RDX_GUEST_PLAN_KEY` in the shell you use to build the host. Keep the private seed in the issuer's directory. For a persistent deployment, use a protected directory on the issuer machine instead of temporary storage.

Sign a local guest plan valid for 24 hours (add `--bundle` if you enable metering/tickets):

```sh
END_TS=$(( $(date +%s) + 86400 ))
./target/release/rdx-guest-plan --key "$PLAN_DIR/issuer.key" --end "$END_TS" --out "$PLAN_DIR/guest.plan"
```

If you compile `rdx-guest-plan` with `--features billing`, you can also fetch a plan bundle from an account issuer via `rdx-guest-plan fetch --issuer <url> --out <bundle> [--token-file <file>]` (using `--token-file` or `RDX_GUEST_TOKEN`).

### 3. Build Custom `rdx-guest-splice`, `rdx`, and `rdx-host` Binaries

Build the unmetered splice:

```sh
cargo build --release --locked -p rdx-guest-link --bin rdx-guest-splice
```

Or enable optional billing metering (`meter`) and direct QUIC/WebTransport datagram support (`webtransport`):

```sh
cargo build --release --locked -p rdx-guest-link --bin rdx-guest-splice --features meter,webtransport
```

Build custom `rdx` and `rdx-host` binaries pointing at your own relay and plan key (plus optional account service and distinct Web Connect grant key):

```sh
RDX_BUILD_CHANNEL=development \
RDX_GUEST_PLAN_KEY="${RDX_GUEST_PLAN_KEY:?Export the public key printed by rdx-guest-plan}" \
RDX_DEVELOPMENT_RELAY=relay.example.com \
cargo build --release --locked -p rdx -p rdx-host
```

Validation rules enforced by `build.rs`:

- `RDX_ACCOUNT_URL` and `RDX_ACCOUNT_ANON_KEY` **must be set together or omitted together**. `RDX_ACCOUNT_URL` must be an `https://<host>` authority with no path, query, fragment, or userinfo.
- `RDX_GUEST_PLAN_KEY` and `RDX_WEB_GRANT_KEY` must each be 64 hex digits decoding to a canonical, non-weak Ed25519 public key, and **must be distinct keypairs** when both are set.
- `RDX_DEVELOPMENT_RELAY` and `RDX_RELEASE_RELAY` must be plain lowercase DNS hostnames (no scheme, port, or path).
- Setting `RDX_BUILD_CHANNEL=release` additionally requires `RDX_RELEASE_TEAM_ID` (10 uppercase ASCII letters/digits).

### 4. Verify Assets and Run `rdx-guest-splice`

Run the pre-flight package check first:

```sh
./target/release/rdx-guest-splice --assets ./dist/pkg --check
```

For public deployments, place `rdx-guest-splice` behind a TLS-terminating reverse proxy (such as nginx, Caddy, or HAProxy) that forwards HTTP/1.1 and WebSocket upgrades (`Upgrade`, `Connection`, `Host`) to a loopback listener such as `127.0.0.1:8080`:

```sh
./target/release/rdx-guest-splice \
  --bind 127.0.0.1:8080 \
  --assets ./dist/pkg \
  --stun-addr stun.example.com:3478
```

#### Reverse-Proxy & Metering Security Rules

- **Do not pass `--webtransport-bind` behind a reverse proxy.** A direct UDP WebTransport socket bypasses the reverse proxy and leaks your origin server's IP address; reserve `--webtransport-bind`, `--webtransport-url`, `--webtransport-cert`, and `--webtransport-key` for direct/unproxied hosts (or `--rig --webtransport-self-signed` on isolated test rigs).
- **Metering secrets (`--features meter`):** Prefer `--secret-file /path/to/secret` (mode `0600` recommended, max 4096 bytes; refuses world-accessible files) over environment variables. When `--secret-file` is omitted, proxied splices read `GUEST_SPLICE_SECRET` and `--unproxied` splices read `GUEST_UNPROXIED_SPLICE_SECRET` (unproxied relays never fall back to `GUEST_SPLICE_SECRET`). Both secrets require at least 32 printable non-space ASCII bytes.
- **Forwarded client IP headers:** Behind a reverse proxy, pass `--client-ip-header <Header-Name>` (for example `X-Forwarded-For`). If you bind to a non-loopback address with `--client-ip-header`, you must also pass `--trust-proxy` explicitly.
- **Two-tier route handouts (optional):** Generate a handout key with `--handout-key-new <file>` and `--handout-key-public <file>`, run the protected relay with `--handout-key <file> --handout-to <host[:port]>`, and run the direct unproxied relay with `--unproxied --route-accept <64-hex>` and its separate `GUEST_UNPROXIED_SPLICE_SECRET`.

### 5. Mint a Guest Link Against Your Splice

Remote splices require `wss://` and `https://`:

```sh
rdx host guest \
  --splice wss://relay.example.com \
  --page https://relay.example.com \
  --plan "$PLAN_DIR/guest.plan" \
  --seconds 3600
```

For a local loopback smoke test (`127.0.0.1` or `[::1]`), plain `ws://` / `http://` is permitted:

```sh
rdx host guest \
  --splice ws://127.0.0.1:8080 \
  --page http://127.0.0.1:8080 \
  --plan "$PLAN_DIR/guest.plan"
```

The splice only copies encrypted bytes. The link secret stays in the URL `#fragment` (never sent to the splice), and the host performs the Noise handshake and admission check (`rdx-guest::judge`) end-to-end.

## Custom Update Feeds (`RDX_UPDATE_BASE_URL`)

Release builds default to GitHub Releases (`https://github.com/GetRDX/rdx/releases`). `rdx update` always verifies `manifest.json` against `manifest.json.sig` using the Ed25519 public key compiled in from `crates/rdx-ops/update-keys/<channel>.pub` (exact 64 lowercase hex digits + trailing LF, 65 bytes).

To host your own update feed:

1. Generate your own Ed25519 update-signing keypair and keep the private key offline.
2. Replace `crates/rdx-ops/update-keys/development.pub` (or `release.pub`) in your fork/build checkout with your public key.
3. Build with `RDX_UPDATE_BASE_URL=https://github.com/<owner>/<repo>/releases` (for GitHub Releases) or `RDX_UPDATE_BASE_URL=https://updates.example.com` (for a static HTTPS host; must be `https://`, with no credentials, query, or fragment).
4. Sign manifests with `rdx-update-sign` (`crates/rdx-update-sign`) before publishing `latest.json`, `manifest.json`, and `manifest.json.sig`.

## Environment Variable Reference

Every variable in [`.env.example`](../.env.example) maps directly to compile-time (`option_env!` / `build.rs`) or runtime (`env::var`) reads in the workspace:

| Variable | Phase | Validation & Behavior |
| --- | --- | --- |
| `RDX_BUILD_CHANNEL` | Compile-time | `"development"` or `"release"` (unset defaults to `"release"` at runtime; explicit `"release"` requires `RDX_RELEASE_TEAM_ID`). |
| `RDX_ACCOUNT_URL` | Compile-time | `https://<host>` with no path/query/fragment/userinfo; must be paired with `RDX_ACCOUNT_ANON_KEY`. |
| `RDX_ACCOUNT_ANON_KEY` | Compile-time | 16–1024 ASCII `[A-Za-z0-9._-]` publishable/anon key; must be paired with `RDX_ACCOUNT_URL`. |
| `RDX_GUEST_PLAN_KEY` | Compile-time | 64-hex canonical non-weak Ed25519 verifying key for guest plans; must differ from `RDX_WEB_GRANT_KEY`. |
| `RDX_WEB_GRANT_KEY` | Compile-time | 64-hex canonical non-weak Ed25519 verifying key for Web Connect grants; must differ from `RDX_GUEST_PLAN_KEY`. |
| `RDX_DEVELOPMENT_RELAY` | Compile-time | Plain lowercase DNS hostname for built-in development guest relay. |
| `RDX_RELEASE_RELAY` | Compile-time | Plain lowercase DNS hostname for built-in release guest relay (unset names no built-in release relay). |
| `RDX_RELAY_BUILD_ID` | Compile-time | 1–64 chars of `[A-Za-z0-9._+-]`; when compiled in, `rdx-guest-splice` requires `--assets <dir>` (unless `--unproxied`) and checks `<dir>/build-id`. |
| `RDX_UPDATE_BASE_URL` | Compile-time | Custom `https://` update feed base URL (no credentials/query/fragment; incompatible with `RDX_UPDATE_TEST_FEED`). |
| `RDX_ALLOW_NIGHTLY_RUST` | Compile-time | Set to `"1"` only to opt in to nightly `rustc`; any other value blocks nightly builds citing `RUSTSEC-2026-0620`. |
| `RDX_RELEASE_TEAM_ID` | Compile-time | Optional on `development`; required 10-char `[A-Z0-9]` Apple Team ID when `RDX_BUILD_CHANNEL=release`. |
| `RDX_AUTO_UPDATE` | Compile-time | Optional `"1"` to enable `rdx tui` launch auto-updates in distributed builds (off by default). |
| `GUEST_SPLICE_SECRET` | Runtime | `>= 32` printable non-space ASCII chars for `rdx-guest-splice --meter` without `--secret-file`. |
| `GUEST_UNPROXIED_SPLICE_SECRET` | Runtime | `>= 32` printable non-space ASCII chars for `rdx-guest-splice --unproxied --meter` without `--secret-file` (never falls back to `GUEST_SPLICE_SECRET`). |
| `RDX_STUN_ADDR` | Runtime | Optional `<host>:<port>` or `[<ipv6>]:<port>` fallback when `--stun-addr` is omitted on `rdx-guest-splice`. |
| `RDX_GUEST_TOKEN` | Runtime | Optional bearer token for `rdx-guest-plan fetch` when `--token-file` is omitted. |
| `RDX_STATE_DIR` | Runtime | Optional isolated state directory for `rdx` CLI/app runs; while set, RDX refuses to mutate installed host settings or Tailscale key pins. |
| `RDX_NO_AUTO_UPDATE` | Runtime | Optional `"1"` to disable `rdx tui` launch auto-updates at runtime. |
| `RDX_TUI_THEME` | Runtime | Optional `rdx tui` theme override (`night`, `day`, `terminal`); `NO_COLOR` is also respected. |
