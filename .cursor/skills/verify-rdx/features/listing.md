# Device listing

Device listing lets a user see Tailscale computers, paired LAN hosts, and saved pairings on this computer without starting a desktop session.

## Sub-features

- `list-text` prints the device table and warnings.
- `list-json` prints device JSON with `schema_version` 2.
- `list-tracked` lists tracked Tailscale machines when any are tracked.
- `devices-text` prints saved LAN pairings on this computer.
- `devices-json` prints pairing JSON with `schema_version` 1.

## How to get to it (user POV)

- Run `rdx list` or `rdx --list`.
- Run `rdx list --json`.
- Run `rdx list --tracked`.
- Run `rdx devices` or `rdx pairings`.
- Run `rdx devices --json`.
- Open `rdx tui` and stay on the Devices or Pairings tab.

## Driving it with control-rdx

Preconditions:

- `control-rdx doctor` reports `"ok": true`.
- The isolated `RDX_STATE_DIR` has no saved pairings.

- **Empty pairings.** Run `rdx devices`. Run `control-rdx cli -- devices`. Exit code `0`. Stdout contains `No saved LAN pairings on this computer.`
- **Pairings JSON.** Run `rdx devices --json`. Run `control-rdx cli -- devices --json`. Exit code `0`. JSON `schema_version` is `1` and `pairings` is `[]`.
- **List JSON.** Run `rdx list --json`. Run `control-rdx cli -- list --json`. Exit code `0`. JSON `schema_version` is `2`, `devices` is an array, and `warnings` is an array.
- **Isolated pairing warning.** On the same `list --json` result, when `RDX_STATE_DIR` is set, `warnings` contains `Saved LAN pairings are not checked while RDX_STATE_DIR is set.`
- **Missing Tailscale.** When doctor reported `tailscale` `not_installed`, `list --json` `warnings` contains `RDX finds no Tailscale program where it looks for one`. `devices` stays `[]` unless this environment actually has listable devices.
- **List text.** Run `rdx list`. Run `control-rdx cli -- list`. Exit code `0`. When no devices are known, stdout starts with `No known devices. On the other computer, run rdx host, then join with the name or address it shows, for example rdx join 192.0.2.20.` Warnings follow after a blank line. A populated list is a table. It does not start a viewer.
- **Tracked list.** Run `rdx list --tracked`. Run `control-rdx cli -- list --tracked`. Exit code `0`. When nothing is tracked, stdout includes `No machines are tracked, so every machine was scanned.`
- **Proof.** Keep the `devices`, `devices --json`, `list`, `list --json`, and `list --tracked` artifacts under `$RDX_VERIFY_EVIDENCE/cli/`. Confirm the isolated state directory still has no pairing store created by these read commands.

## Gotchas

- `rdx list` output can contain real device names. Keep it in the evidence directory. Do not paste it into a pull request.
- `RDX_STATE_DIR` makes `rdx list` skip saved LAN pairing checks and print `Saved LAN pairings are not checked while RDX_STATE_DIR is set.` `rdx devices` still reads the isolated pairing store under `$RDX_STATE_DIR/LAN`. An empty isolated list does not prove the installed pairing store is empty.
- This computer is never a row in `rdx list`.
- Live Tailscale rows depend on a Tailscale program RDX will ask, found in fixed places and never on `PATH`. Absence of rows is not a listing bug when doctor says Tailscale is not installed.
- `rdx list --tracked` with nothing tracked lists every machine and says so. Do not treat that as a tracked-only proof.
