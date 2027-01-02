# RDX verification map

This directory is the maintained source for verifying the user-facing behavior of the public RDX CLI and TUI. Read this index before driving, then use the matching feature file as the recipe.

## Baseline preconditions

- Launch from the repository root with `eval "$(.cursor/skills/verify-rdx/scripts/control-rdx launch --build)"`.
- Keep `RDX_STATE_DIR` set to the isolated directory `launch` printed so concurrent runs do not share CLI state.
- Leave the isolated state directory empty unless a feature file seeds it.
- Put nothing on `PATH` for this skill; invoke `.cursor/skills/verify-rdx/scripts/control-rdx`.
- Run `control-rdx doctor` and require `"ok": true`, schema 1, and the workspace version.
- Never drive a TUI, host, or viewer that this verification run did not start.

## Driving conventions

- Start every recipe from the baseline state unless its preconditions say otherwise.
- Drive short-lived commands with `control-rdx cli -- <args>`.
- Drive `rdx tui` with `control-rdx tui start|keys|capture|stop`.
- Treat every command as literal. Keep quoted names and flags unchanged.
- Restore isolated state after a mutation. Do not remove proof artifacts during cleanup.

## Proof and skip reporting

- Capture the user action and the resulting state, not only the final screen.
- CLI proof includes the command, stdout, stderr, and exit code.
- TUI proof includes a pane capture that shows the tab strip and the changed pane.
- Record the feature ID and entry point used with every artifact.
- Report an unreachable path with the attempted command and the unmet precondition.
- Do not report a skipped entry point as verified through a different path.
- Do not paste device names, pairing ids from a real machine, or list output into public text.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with control-rdx` starts with `Preconditions:` and uses labeled bullets that pair each user action with an exact command and observable result.
4. `Gotchas` lists traps that can waste or invalidate a verification run.

Keep implementation details out of the map. Name only user paths, stable handles, required state, commands, and observable proof.

## Features

- [Diagnostics](./diagnostics.md) covers help, version, human and JSON doctor, and invalid arguments.
- [Device listing](./listing.md) covers `rdx list`, `rdx devices`, empty isolated state, and list warnings.
- [Terminal interface](./tui.md) covers opening `rdx tui`, switching tabs, and quitting.
- [Hosting](./hosting.md) covers `rdx host`, isolated `host status`, and catalog or session refusals.
- [Joining](./joining.md) covers `rdx join` argument checks, this-computer and listen refusals, and the missing app pin that does not start a viewer.
