---
name: verify-rdx
description: Drive the RDX rdx CLI and rdx tui the way a user does, with an isolated RDX_STATE_DIR, and capture terminal evidence. Use when verifying public RDX diagnostics, listing, hosting, joining, or the terminal interface.
---

# Verify RDX

RDX is remote desktop from the terminal. The primary surface is the `rdx` CLI (`rdx --help`, `rdx doctor`, `rdx list`, `rdx devices`, `rdx host`, `rdx join`) and the full-screen `rdx tui`. Other surfaces exist and are not this skill's default drive: native desktop viewers (macOS AppKit, Windows Win32, Linux GTK 4), the browser guest page served by `rdx-guest-splice`, and `rdx mcp`. Read [features/README.md](features/README.md) before driving, then follow the matching feature file.

This skill proves user-visible CLI and TUI behavior from a source build. It does not replace hardware checks of an installed host, a native viewer window, or a live Tailscale grant.

## Launch

Short-lived CLI commands have no server to keep alive. Launch means: confirm the toolchain, build `rdx` once, and create an isolated run directory.

From the repository root:

```sh
rustc --version   # must be stable >= 1.88
eval "$(.cursor/skills/verify-rdx/scripts/control-rdx launch --build)"
.cursor/skills/verify-rdx/scripts/control-rdx doctor
```

`launch` prints `export` lines for `RDX_VERIFY_ID`, `RDX_VERIFY_RUN`, `RDX_VERIFY_EVIDENCE`, `RDX_VERIFY_BIN`, `RDX_STATE_DIR`, and `RDX_NO_AUTO_UPDATE=1`. Ready means `rdx --version` succeeds and contains the workspace version from `Cargo.toml` (this tree is `0.3.2`). A successful compile is not ready until that version line prints.

`launch --build` runs `cargo build --locked -p rdx` with `RDX_BUILD_CHANNEL=development` when the environment does not already set a channel. That package does not need GTK 4 headers. A full workspace build on Linux without GTK 4 needs `--exclude rdx-app-linux`; this skill does not build the Linux viewer.

The isolated state directory starts empty. `rdx doctor`, `rdx devices`, and `rdx list --json` must work from that empty directory with no seed data. `RDX_STATE_DIR` isolates device history and refuses installed-host mutations; it does not hide every machine fact (`rdx host list --all` still inspects this computer).

Two CLI runs can proceed side by side when each has its own `RDX_VERIFY_RUN` and `RDX_STATE_DIR`. Do not drive a `rdx tui` or host that this run did not start. A shared installed host, listener, or TUI is not isolated by `RDX_STATE_DIR`.

Teardown is `control-rdx cleanup` (see Cleanup). There is no long-lived CLI process after a short command returns.

## Doctor

```sh
.cursor/skills/verify-rdx/scripts/control-rdx doctor
```

Require exit `0` and `"ok": true`. The helper runs `rdx --version` and `rdx doctor --json` under this run's `RDX_STATE_DIR` and writes `doctor.json` plus the raw JSON under the evidence directory.

The JSON must have `schema_version` 1, `version` equal to the workspace version, `capabilities.diagnostics` and `capabilities.device_listing` equal to `available`, and `capabilities.authenticated_readiness` equal to `unknown`. Doctor never prompts and never starts capture. `permissions.state` is `host_only`.

On a source build of `-p rdx` without a component catalog, `components.host.state` and `components.app.state` are `no_catalog` and those capabilities are `not_implemented`. That is a usable CLI for diagnostics and listing. It is not an installed host or viewer.

`tailscale` may be `not_installed`, `not_running`, `refused`, or `unknown`. Do not treat Tailscale presence as authenticated RDX readiness. On Linux over SSH, `graphical_session.state` is `unavailable`.

Doctor must not create files in the isolated state directory. Run doctor first whenever a later command looks wrong.

## Drive

Put the helper on the command path by invoking it with its repo-relative path. All `rdx` arguments after `cli --` are literal.

```sh
.cursor/skills/verify-rdx/scripts/control-rdx cli -- --help
.cursor/skills/verify-rdx/scripts/control-rdx cli -- doctor
.cursor/skills/verify-rdx/scripts/control-rdx cli -- list --json
.cursor/skills/verify-rdx/scripts/control-rdx cli -- devices --json
.cursor/skills/verify-rdx/scripts/control-rdx tui start
.cursor/skills/verify-rdx/scripts/control-rdx tui keys 3
.cursor/skills/verify-rdx/scripts/control-rdx tui capture --path "$RDX_VERIFY_EVIDENCE/tui/doctor-tab.txt"
.cursor/skills/verify-rdx/scripts/control-rdx tui stop
```

Stable handles:

- Help starts with `RDX <version>` and `Usage: rdx <command>`.
- Invalid arguments print `Invalid arguments. Run rdx --help for supported commands.` on stderr and exit `2`.
- `rdx doctor --json` is schema 1. `rdx list --json` is schema 2. `rdx devices --json` is schema 1 with a `pairings` array.
- TUI ready markers: `1 Devices`, `3 Doctor`, and `Type / for commands`. Tabs are `Devices`, `Pairings`, `Doctor`, `Host`. Keys `1`-`4` switch tabs. The terminal must be at least 60 columns by 16 rows; the helper starts tmux at 80x24.
- TUI quit is Ctrl+C twice. `tui stop` sends that sequence, then kills only this run's tmux session `rdx-verify-$RDX_VERIFY_ID` if it is still alive.

`tui keys` passes the argument to `tmux send-keys`. Use `--literal` for text. Use `C-c` for Ctrl+C.

Do not start `rdx host`, `rdx join`, or `rdx host guest` against a host this run did not start. A source `-p rdx` build without a catalog refuses foreground hosting with `Could not verify the installed host: unavailable: component acquisition is unavailable in this CLI build`. Record that refusal; do not treat it as a hosted desktop. When a recipe uses `script`, read `COMMAND_EXIT_CODE` in the typescript; `script` itself can exit 0 after an inner failure.

## Evidence

Each run writes proof under `$RDX_VERIFY_EVIDENCE` (default `/tmp/rdx-verify-<id>/evidence`):

- `launch.json` — revision, rustc, binary path, SHA-256, version line, isolated state dir
- `doctor.json` and `doctor.stdout.json`
- `cli/<stamp>-<args>/` — `stdout`, `stderr`, `result.json` with exit code
- `tui/` — pane captures and start/stop records
- `drives.jsonl` — one record per CLI drive
- `cleanup.json` — written by cleanup

Proof standards:

- Drive the real `rdx` binary, not unit-test helpers or internal setters.
- Capture the command and the resulting stdout, stderr, and exit code. For TUI, capture the pane after the key, not only the last screen.
- Confirm side effects: doctor and listing must leave the isolated state directory unchanged unless the command is documented to write there.
- Mocks belong only at existing external boundaries. A missing Tailscale program is an environment fact, not a fixture.
- Do not paste raw `rdx list` or `rdx devices` output into commits, issues, or pull requests. Those commands can print real device names.
- A dry refusal (invalid args, isolated `host status`, catalog-less `host`) proves truthful failure only.

## Cleanup

```sh
.cursor/skills/verify-rdx/scripts/control-rdx cleanup
test -f "$RDX_VERIFY_EVIDENCE/cleanup.json"
test -f "$RDX_VERIFY_EVIDENCE/doctor.json"
```

Cleanup stops only this run's TUI session and deletes `$RDX_VERIFY_RUN/scratch`. It never kills processes by name. Evidence stays in `$RDX_VERIFY_EVIDENCE`. After cleanup, confirm `cleanup.json` and the proof files still exist. If cleanup fails, keep the evidence and the run directory path; do not delete a shared `/tmp` tree.

## Helpers

`.cursor/skills/verify-rdx/scripts/control-rdx` is executable. Invoke it as shown above. Subcommands: `launch`, `doctor`, `cli`, `tui start|keys|capture|stop`, `cleanup`. `launch` is the only subcommand that does not need `RDX_VERIFY_RUN`.

Keep the feature map honest with `/maintain-verification-skill` when CLI, TUI, or host behavior changes.
