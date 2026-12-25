# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.3.0` (`main`) | Yes |
| `< 0.3.0` | No |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue, discussion, or pull request for security vulnerabilities.

Instead, report vulnerabilities privately through one of these channels:

1. **GitHub Private Vulnerability Reporting (preferred):** [https://github.com/getrdx/rdx/security/advisories/new](https://github.com/getrdx/rdx/security/advisories/new)
2. **Email:** [support@getrdx.io](mailto:support@getrdx.io) (include `RDX Security Report` in the subject line)

Please include as much of the following as you can:

- Affected component, crate, platform, and commit or release version
- Clear reproduction steps or a minimal proof of concept
- Security impact and any relevant threat assumptions (local vs. LAN vs. tailnet vs. relay/guest)

## Scope

Security reports are especially welcome for:

- **Host admission and authorization rules:** Tailscale identity verification and `getrdx.io/cap/rdx` capability enforcement, open-session revocation, saved LAN pairing (OPAQUE PAKE), guest-link admission (`rdx-guest::judge`), and Web Connect grant/password verification.
- **Privilege boundaries:** macOS virtual microphone root installation and code-signing verification, Windows control-pipe caller Authenticode verification, and local control socket/pipe permissions.
- **Software updates:** Ed25519 manifest signature verification against `crates/rdx-ops/update-keys/{release,development}.pub` and archive hash verification.
- **Media, input, clipboard, and MCP boundaries:** RDX Direct v2 cryptography/framing, remote input/clipboard isolation, and `rdx mcp` owner gating.
- **CI and supply-chain security:** Public workflow permissions, action pinning, and contributor allowlist enforcement.

## Coordinated Disclosure

- We aim to acknowledge new reports within **3 business days** and provide status updates as we investigate and prepare a fix.
- Please give maintainers reasonable time to verify, patch, and release fixes before public disclosure.
- Never run destructive tests against hosted infrastructure, third-party accounts, or devices you do not own.
