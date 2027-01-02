# Hosting

Hosting lets a user share this computer with `rdx host` until Ctrl+C, inspect whether a host is running, and stop hosting with `rdx host down`. A host admits another device only by saved LAN pairing, the Tailscale `getrdx.io/cap/rdx` grant, an owner-minted guest link, or Web Connect.

## Sub-features

- `host-foreground` starts hosting in this terminal until Ctrl+C.
- `host-status-own` reports whether this computer's host runs.
- `host-status-isolated` prints that the installed host is not read while `RDX_STATE_DIR` is set, and exits 0.
- `host-list` lists RDX host processes, daemon registrations, and port 49379 holders.
- `host-catalog-refusal` refuses to start when this CLI cannot acquire a matching host component.

## How to get to it (user POV)

- Run `rdx host` or `rdx host up` in a live terminal.
- Run `rdx host --detach` or `rdx host --daemon` from a supported graphical session.
- Run `rdx host status`.
- Run `rdx host list --all --redact`.
- Run `rdx host down` to stop.
- Open `rdx tui`, press `4` for Host, or use `/host up`.

## Driving it with control-rdx

Preconditions:

- `control-rdx doctor` reports `"ok": true`.
- Do not start a host if `rdx host list --all --redact` already shows a host this run did not start.
- Isolated drives keep `RDX_STATE_DIR` set.

- **Isolated own status.** Run `rdx host status` with isolation. Run `control-rdx cli -- host status`. Exit code `0`. Stdout is `The running host and its sign-in startup are not read while RDX_STATE_DIR is set.`
- **Redacted census.** `host list --all` is not isolated by `RDX_STATE_DIR`. Prefer the redacted form and keep the output in evidence only. Run `control-rdx cli -- host list --all --redact`. Exit code `0`. Stdout contains `Host processes` and `Who holds port 49379`. Do not paste unredacted census output.
- **Foreground host without a catalog.** On a default `launch --build` of `-p rdx`, start hosting under a PTY only when proving the refusal. Run `script -q -c "$RDX_VERIFY_BIN host" "$RDX_VERIFY_EVIDENCE/host-foreground.typescript"`. The typescript records `COMMAND_EXIT_CODE="1"`. Output contains `Could not verify the installed host: unavailable: component acquisition is unavailable in this CLI build`. That proves the catalog refusal, not a hosted desktop. `script` itself can exit 0 even when the inner command fails.
- **Foreground host without a TTY.** Run `control-rdx cli -- host`. The command exits non-zero. Stderr is `Could not check the foreground owner: Foreground hosting requires a live terminal or stdin owner stream.` If stdin is a live owner stream, this drive can reach the catalog refusal instead; use a PTY for the catalog proof.
- **Installed host start.** A real `rdx host` that shares the screen needs a CLI whose catalog matches an installed host, a live terminal, and a desktop the host can capture. On Linux, `rdx host --detach` and `rdx host --daemon` also need the account's GNOME X11 or supported Wayland session. If doctor reports components `no_catalog`, or a background start reports `graphical_session.state` `unavailable`, record the unmet precondition and stop. Do not weaken the journey to a unit test.
- **Proof.** Keep the isolated `host status` artifact, the redacted census, and any host refusal typescript. A hosted desktop is proved only by a running host this journey started, then `rdx host down` or Ctrl+C, with capture evidence named in the report.

## Gotchas

- `RDX_STATE_DIR` does not isolate `rdx host list --all`. It does stop `rdx host status` from reading the installed host.
- `rdx host --detach` and `rdx host --daemon` on Linux start only from the account's active graphical session. SSH and this skill's default cloud shell are not that session. Foreground `rdx host` still needs a live terminal; on a catalog-less `-p rdx` build it then fails the catalog check.
- Never kill a host by process name. Stop only a host this run started, with `rdx host down` or Ctrl+C on that process.
- A host that starts still admits nobody over Tailscale without the `getrdx.io/cap/rdx` grant. Doctor Tailscale presence is not admission.
- Guest links and Web Connect are separate admission paths. A refused LAN or Tailscale connection does not fall through to them.
