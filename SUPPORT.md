# Getting Help with RDX

## Start with Diagnostics & Documentation

Before opening an issue, run read-only local diagnostics (`rdx doctor` never prompts or modifies system state):

```sh
rdx doctor
```

Then check the documentation for your topic:

- **Overview & building from source:** [README.md](README.md)
- **Verified hardware coverage & platform limits:** [FEATURES.md](FEATURES.md)
- **CLI, TUI, Tailscale access, and Agent MCP:** [docs/cli.md](docs/cli.md)
- **LAN pairing:** [docs/lan-pairing.md](docs/lan-pairing.md)
- **Tailscale signaling & `getrdx.io/cap/rdx` capability grants:** [docs/session-signaling.md](docs/session-signaling.md)
- **Self-hosting relays, guest plans, and custom update feeds:** [docs/self-hosting.md](docs/self-hosting.md)
- **Platform guides:** [macOS host](docs/macos-host.md), [Windows host preview](docs/windows-host-preview.md), [Linux capture](docs/linux-capture.md), and [native desktop viewer](docs/native-viewer.md)

## Opening an Issue

GitHub Discussions is not enabled on this repository. Use the structured templates in [GitHub Issues](https://github.com/getrdx/rdx/issues/new/choose):

- **Reproducible bug:** Use the **Bug report** form.
- **Improvement or new capability:** Use the **Feature request** form.
- **Unclear or outdated docs:** Use the **Documentation improvement** form.
- **Usage, setup, or architecture question:** Use the **Question / support** form.
- **Submitting a pull request:** Request allowlist approval with the **Contributor access request** template and follow [CONTRIBUTING.md](CONTRIBUTING.md).

## Keep Public Issues Free of Sensitive Data

Always sanitize logs, `rdx doctor` output, and screenshots before posting publicly. Remove personal email addresses, real names, local home directory paths, machine hostnames, tailnet names, private IP addresses, pairing codes, guest-link URL `#fragment` secrets, tokens, and `.env` contents.

## Private Reports

- **Security vulnerabilities:** Never open a public issue or pull request. Report privately via [GitHub Security Advisories](https://github.com/getrdx/rdx/security/advisories/new) or email [support@getrdx.io](mailto:support@getrdx.io) as described in [SECURITY.md](SECURITY.md).
- **Code of Conduct concerns:** Report to [support@getrdx.io](mailto:support@getrdx.io) per [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
