# RDX feature coverage

RDX includes source for a Rust CLI and host, native desktop viewers, and a browser guest page. The [CLI reference](docs/cli.md) describes the commands. The [self-hosting guide](docs/self-hosting.md) covers the optional services.

## What has run on hardware

| Feature | Evidence and limits |
| --- | --- |
| macOS host | Two Macs exercised foreground startup, duplicate prevention, shutdown, and terminal cleanup. Screen Recording and Accessibility still require macOS approval. |
| LAN pairing | A first connection used the host's one-time code. A later connection used the saved pairing. |
| Native viewer | Mac-to-Mac sessions exercised video, keyboard and pointer input, clipboard transfer, and disconnect. |
| Tailscale | Earlier tests exercised same-owner sessions. They predate the current capability requirement. They do not verify that rule on a live tailnet. |

## What to verify on your setup

- **Access.** A Tailscale connection requires both a verified same-owner identity and the host's grant for `getrdx.io/cap/rdx`. See [session signaling](docs/session-signaling.md) and the [access model](formal/access-rule/).
- **Platform support.** The [Windows host](docs/windows-host-preview.md) and [Linux capture](docs/linux-capture.md) guides describe platform limits. Windows host microphone forwarding is disabled.
- **Remote links.** Guest links require a signed plan. Web Connect uses a separate grant. Test [guest latency](docs/guest-latency.md) on the connections you intend to support. Sustained performance on slow links remains an open hardware check.
- **Distribution.** A source build does not establish signing, notarization, or permission continuity. The [npm launcher](docs/npm-preview.md) is an unpublished local preview.
