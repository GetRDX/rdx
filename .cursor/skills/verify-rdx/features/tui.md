# Terminal interface

The terminal interface lets a user browse devices, pairings, doctor findings, and host state in a full-screen TUI, then quit without leaving the interface running.

## Sub-features

- `tui-open` opens `rdx tui` and draws the tab strip.
- `tui-tabs` switches Devices, Pairings, Doctor, and Host with keys `1` through `4`.
- `tui-doctor-tab` shows doctor findings on the Doctor tab.
- `tui-quit` leaves the interface after Ctrl+C twice.
- `tui-too-small` draws a `Terminal too small` card below 60 columns by 16 rows.

## How to get to it (user POV)

- Run `rdx tui` in a terminal at least 60 columns by 16 rows.
- Press `1`, `2`, `3`, or `4`, or Left/Right/Tab, to change tabs.
- Press Ctrl+C twice to quit when no session is open.

## Driving it with control-rdx

Preconditions:

- `control-rdx doctor` reports `"ok": true`.
- No `rdx-verify-$RDX_VERIFY_ID` tmux session is already running.
- `tmux` is available.

- **Open.** Start the interface. Run `control-rdx tui start`. The pane contains `1 Devices`, `2 Pairings`, `3 Doctor`, `4 Host`, and `Type / for commands`. `$RDX_VERIFY_EVIDENCE/tui/start.txt` holds that pane.
- **Doctor tab.** Press `3`. Run `control-rdx tui keys 3`. The pane contains `Doctor · RDX` and the workspace version, plus `diagnostics` and `available`.
- **Pairings tab.** Press `2`. Run `control-rdx tui keys 2`. The pane contains `Pairings`. With an empty isolated store it contains `No saved LAN pairings on this computer.`
- **Host tab.** Press `4`. Run `control-rdx tui keys 4`. The pane still shows the tab strip and a Host pane. Isolated host status on that pane includes `not read (RDX_STATE_DIR is set)`.
- **Devices tab.** Press `1`. Run `control-rdx tui keys 1`. The pane contains `Devices` and `Local`.
- **Capture.** Save the current pane. Run `control-rdx tui capture --path "$RDX_VERIFY_EVIDENCE/tui/devices-tab.txt"`. The file contains `1 Devices` and `Type / for commands`.
- **Too small.** After the tab captures, shrink this run's tmux window below 60x16, for example `tmux resize-window -t "rdx-verify-$RDX_VERIFY_ID" -x 40 -y 10`. Capture the pane. It contains `Terminal too small` and `need at least 60x16`.
- **Quit.** Stop the interface. Run `control-rdx tui stop`. The tmux session `rdx-verify-$RDX_VERIFY_ID` is gone. `$RDX_VERIFY_EVIDENCE/tui/stop.json` has `"stopped": true`.
- **Proof.** Keep `start.txt`, the Doctor-tab capture, and `stop.json`. A TUI that never showed the tab strip is not open.

## Gotchas

- `rdx tui` takes no arguments. `rdx tui --help` exits `2` with `Invalid arguments`.
- The helper starts tmux at 80x24. A smaller pane draws `Terminal too small` and `need at least 60x16` instead of the tabs.
- With `RDX_STATE_DIR` set, the Devices pane says `Saved LAN pairings are not checked while RDX_STATE_DIR is set.` That is isolation, not a discovery failure.
- Discovery runs in the background. Wait for the ready markers from `tui start`; do not assume the first paint is complete without those strings.
- Ctrl+C once arms quit. A second Ctrl+C within 2 seconds quits. `tui stop` sends Ctrl+C twice. Do not kill the tmux server. If the session is already gone, `stop.json` can record `already_stopped` instead of `"stopped": true`.
- `RDX_NO_AUTO_UPDATE=1` is set by launch so a distribution build does not try to replace itself. A cargo `target/debug/rdx` does not auto-update at TUI launch.
- Isolated TUI does not prove joining, hosting, or Tailscale listing.
