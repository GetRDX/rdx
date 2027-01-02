# Joining

Joining lets a user open the RDX app for another computer by Tailscale name, LAN address, or a saved host id from `rdx devices`. This computer is never a join target.

## Sub-features

- `join-args` rejects a missing or extra join argument.
- `join-loopback` refuses a target that is not a Tailscale address or a private LAN address this build accepts.
- `join-this-computer` refuses a target that is this computer.
- `join-listen-args` rejects extra words after `join --listen`.
- `join-listen-tty` refuses listening without a live terminal or stdin owner stream.
- `join-no-app-pin` refuses a catalog-less CLI that cannot open the RDX app.
- `join-session` hands off to the installed viewer when a real target and matching app exist.

## How to get to it (user POV)

- Run `rdx join <target>` or `rdx join <target> --display <n>`. A target is a Tailscale name or address, the LAN address `rdx host` shows, or a saved host id from `rdx devices`.
- Run `rdx join --listen` to wait for newly available hosts.
- In `rdx tui`, select a Devices row and press Enter, or use `/join <target>`.

## Driving it with control-rdx

Preconditions:

- `control-rdx doctor` reports `"ok": true`.
- Do not join a host this run did not start unless the operator named that target.

- **Missing target.** Run `rdx join`. Run `control-rdx cli -- join`. Exit code `2`. Output contains `Invalid arguments. Run rdx --help for supported commands.`
- **Listen extra argument.** Run `rdx join --listen extra`. Run `control-rdx cli -- join --listen extra`. Exit code `2`. Output contains `Invalid arguments`.
- **Loopback target.** Run `rdx join 127.0.0.1` under a PTY so join can talk to a terminal. Run `script -q -c "$RDX_VERIFY_BIN join 127.0.0.1" "$RDX_VERIFY_EVIDENCE/join-loopback.typescript"`. The typescript records `COMMAND_EXIT_CODE="1"` and contains `use a Tailscale IPv4 or IPv6 address without a custom port or zone`. Without a PTY, `control-rdx cli -- join 127.0.0.1` may print `RDX join was canceled.` instead; that is not the PTY proof. `script` itself can exit 0 even when the inner command fails.
- **This computer.** Run `rdx join` with a private LAN address of this computer under a PTY. The typescript contains `That is this computer. RDX connects to other computers.` Do not paste that address into a pull request.
- **Listen without a TTY.** Run `control-rdx cli -- join --listen`. The command exits non-zero. Stderr is `Listening requires a live terminal or stdin owner stream.`
- **Catalog-less listen.** On a default `launch --build` of `-p rdx`, run `rdx join --listen` under a PTY only when proving the app-pin refusal. Run `script -q -c "$RDX_VERIFY_BIN join --listen" "$RDX_VERIFY_EVIDENCE/join-listen.typescript"`. The typescript contains `This CLI build pins no RDX app.` That proves the missing app pin, not a listening viewer.
- **Real session.** A viewer window, changing remote pixels, and Disconnect need an installed RDX app matching this CLI, a working graphical session, a second computer or a host this run started, and an admission path the host accepts. If doctor reports app `no_catalog` or `not_installed`, or Linux `graphical_session.state` `unavailable`, record that unmet precondition. Do not claim a desktop session from argument refusals.
- **Proof.** Keep the invalid-argument artifacts, the loopback PTY typescript, the this-computer typescript, and any listen refusal. A successful join proof also names the viewer window evidence; this map's default launch does not produce that window.

## Gotchas

- `127.0.0.1` is not a valid join target. Use a private LAN address of another computer, a saved pairing id, or a Tailscale name.
- Join needs a terminal for code entry on first LAN pairing. `control-rdx cli` is not a PTY.
- A source build without an app catalog cannot open the RDX app. Argument checks still run. A catalog-less `rdx join --listen` under a PTY prints `This CLI build pins no RDX app.`
- Tailscale join requires the host grant. A listed device is not proof this computer will be admitted.
- Never treat `RDX join was canceled` as a completed session.
