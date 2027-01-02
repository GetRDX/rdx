# Diagnostics

Diagnostics lets a user read the build version, the command list, and a read-only local capability report without starting a host, opening a viewer, or requesting OS permissions.

## Sub-features

- `diag-summary` prints the short command summary when `rdx` is run with no arguments.
- `diag-help` prints full help for this platform.
- `diag-version` prints the build version line.
- `diag-doctor-text` prints the human-readable doctor report.
- `diag-doctor-json` prints diagnostic JSON with `schema_version` 1.
- `diag-invalid` rejects unknown arguments with exit 2.

## How to get to it (user POV)

- Run `rdx` in a terminal.
- Run `rdx --help` or `rdx help`.
- Run `rdx --version`.
- Run `rdx doctor` or `rdx doctor --json`.

## Driving it with control-rdx

Preconditions:

- `control-rdx launch` has exported this run's environment.
- `control-rdx doctor` reports `"ok": true`.
- `RDX_STATE_DIR` is the isolated directory from launch.

- **Summary.** Run `rdx` with no arguments. Run `control-rdx cli --`. Exit code `0`. Stdout starts with `RDX ` and the workspace version, contains `Remote desktop, from your terminal.`, and ends with `Run rdx --help for every command.`
- **Help.** Run `rdx --help`. Run `control-rdx cli -- --help`. Exit code `0`. Stdout contains `Usage: rdx <command>`, `doctor [--json]`, and `tui`.
- **Version.** Run `rdx --version`. Run `control-rdx cli -- --version`. Exit code `0`. Stdout starts with `rdx ` and the workspace version.
- **Doctor text.** Run `rdx doctor`. Run `control-rdx cli -- doctor`. Exit code `0`. Stdout contains `RDX `, `linux` or the current OS, `Remote readiness has not been checked.`, and `No permissions requested or settings changed.`
- **Doctor JSON.** Run `rdx doctor --json`. Run `control-rdx cli -- doctor --json`. Exit code `0`, empty stderr. JSON `schema_version` is `1`, `capabilities.diagnostics` is `available`, `capabilities.device_listing` is `available`, and `capabilities.authenticated_readiness` is `unknown`.
- **Invalid arguments.** Run `rdx doctor extra`. Run `control-rdx cli -- doctor extra`. Exit code `2`. Stderr is `Invalid arguments. Run rdx --help for supported commands.` Stdout is empty.
- **Proof.** Keep `$RDX_VERIFY_EVIDENCE/cli/` results for `--help`, `--version`, `doctor`, and `doctor --json`, plus `$RDX_VERIFY_EVIDENCE/doctor.json`. The isolated state directory listing is unchanged from before these commands.

## Gotchas

- `rdx --help` is platform-specific. Linux help lists `host`, `join`, and `tui`. Do not require a macOS-only line such as `host permissions`.
- Doctor never prompts. A missing Screen Recording grant is not a doctor failure; `permissions.state` stays `host_only`.
- `capabilities.authenticated_readiness` is always `unknown`. A passing doctor is not proof that a remote host will admit this device.
- A source `-p rdx` build without a catalog reports host and app as `no_catalog`. That is expected for this skill's default launch, not a doctor failure.
- Tailscale `not_installed` is an environment fact. It does not fail diagnostics.
- `control-rdx cli -- --help` needs the `--` so the helper does not consume `--help`.
