# The macOS app

This app holds the remote desktop's windows: the owner's session windows, guest link windows,
application-stream windows and the agent's headed windows, with their pill and overlays. It
has no home window, no Settings window and no command palette. The home window (the computer
list, This Mac, Guest Links, Account, Settings, the updater and the Welcome) is the GPUI
interface (`apps/interface`), which travels in the bundle's `Contents/Helpers` and which every
request for the home window opens.

Build on the build machine, never by hand elsewhere. `scripts/app_bindings.py` (and the
`app` recipe of `scripts/remote_check.py`) builds the Rust library with `bindings`,
generates the Swift bindings into `target/bindings/swift` and then this package is built
and tested with `xcrun swift build` and `xcrun swift test` from this directory.

## The generated bindings

The generator writes one Swift file and one C header per Rust crate: `rdx_viewer_core` (the
core's facade) and `rdx_app` (the platform services constructor). `rdx_app.swift` names the
core's types without importing them, so both files are sources of the one module `RDXCore`:

- `rdx_viewer_core.swift`, its header and its module map are linked into `Sources/RDXCore` by
  `scripts/app_bindings.py`, not by `rdx-bindgen` (which only generates). Nothing under
  `Sources/RDXCore` but its `.gitignore` is ever tracked; the script refuses otherwise.
- `rdx_app.swift` is copied into the build directory by the build plugin
  `Plugins/StageAppBindings`.
- `rdx_appFFI.h` is named by `Sources/RDXAppFFI/module.modulemap`, by its place under
  `target/`.

## Quality options

The hand form takes the quality flags of the quality controls design (section 8):
`--quality auto|manual`, `--scale <10-100>`, `--priority <0-4>`, `--max-fps <5-240>`,
`--max-bitrate <Mbps>`, `--preset sharp-text|smooth-motion|low-bandwidth`,
`--filter auto|bilinear|sharp` and `--no-remember`. The shell does not read them: it hands them to
the core's `parseQualityFlags`, which owns the ranges, and a refused flag is refused before a
window opens. In the session window the pill's quality popover holds the same controls
(disabled toward a host that does not offer quality, except the filter), and the core's
poor-connection notice appears as a toast with its action and "Don't show again for this host".

## Displays

The hand form takes `--display <1-16>`: the place in the host's first list of displays, 1 being its
main display, handed to the core as `StartOptions.display`. The core says in a toast when it cannot
honour it. A host that lists two displays or more gets a Display control in the pill, and the
Display menu lists them by the core's labels with a mark on the one shown. Next Display and
Previous Display (⌃⌥⌘→ and ⌃⌥⌘←) cycle in list order over the displays the host will show, and
⌃⌥⌘1 to ⌃⌥⌘9 choose by position. They are menu items with key equivalents, so the main menu takes
them locally while the remote desktop has the keyboard. The core gives no event for displays under
the bindings, so the session window reads `displays()` and `told()` every quarter second. The
`--stats` line ends with `display=<id>/<n>`.

The statistics panel leaves out a row while the core has no number for it (a host without quality
controls reports none of the host's rows, so those rows are absent rather than dashes), and it
scrolls where the window is too short for the rest.

## Development options

`--fault` and the latency probe's window size call what the core exports only with its
`development` feature. They are compiled only when `RDX_APP_DEVELOPMENT=1` is in the
environment of `swift build`; a build without it refuses `--fault` as an unknown argument.
The bindings must come from a library built with the feature. The links into `Sources/RDXCore`
are made only by `python3 scripts/app_bindings.py`, so run it once in a checkout before the
commands below, which then regenerate what the links point to. From the repository's root:

```sh
export MACOSX_DEPLOYMENT_TARGET=14.0 CARGO_TARGET_DIR=target RDX_BUILD_CHANNEL=development
cargo build --locked -p rdx-app --features bindings,development
cargo build --locked -p rdx-bindgen
target/debug/rdx-bindgen generate --library target/debug/librdx_app.a --language swift --out-dir target/bindings/swift
cd apps/macos
RDX_APP_DEVELOPMENT=1 xcrun swift build
RDX_APP_DEVELOPMENT=1 xcrun swift test
```

Generate the ordinary bindings again before a build without the variable.
`RDX_RUST_PROFILE` names the Cargo profile whose library is linked (default `debug`).

The headed agent's side of a window (`rdx mcp`, `docs/superpowers/specs/2026-10-17-agent-mcp-design.md`)
is compiled in every build, release included: `scripts/app_bindings.py` builds the library with
`--features bindings,agent-mcp` (the two features combine with `development`). `RDX_APP_AGENT=0`
leaves it out, for bindings made without `agent-mcp`; the pill of such a build never shows an agent.

## Keys while the video has the keyboard

The app's main menu is asked first for a key equivalent and keeps what it has an item for:
Quit (`Cmd+Q`), Close (`Cmd+W`) and full screen (`Ctrl+Cmd+F`), and the Display chords. Every
other combination goes to the remote computer. The menus hold only what serves the app's own
windows (the app menu's Paste Guest Link and Quit, Display, Window); Settings, Check for
Updates, Show Welcome, the Edit menu and the Go menu belong to the interface, so `Cmd+,`,
`Cmd+C`, `Cmd+V`, `Cmd+F`, `Cmd+K` and `Cmd+1` to `Cmd+4` are never taken here and reach the
remote computer. A shortcut added to the menu is taken from the remote session, so add one only
when it must stay local.

A key the menu took is not sent to the remote computer, nor is its key-up, and the modifiers
held at that moment are put up there at once (Ctrl+Cmd+F must not leave Control and Command
held on the other side).

While the session window is in full screen, key, in the active app, with the video view holding
the keyboard, input controlling, the session live and the saved system-shortcuts setting on
(`Session/SystemKeyGate.swift`), the remote computer takes every key: the main menu keeps only
Ctrl+Cmd+F (the way out of full screen) and the Display chords, so Cmd+Q and Cmd+W go to the
remote computer too, and the window server's global hotkeys (Cmd+Tab, Cmd+Space, Mission Control,
the screenshot keys) are turned off with `CGSSetGlobalHotKeyOperatingMode`
(`Session/GlobalHotKeys.swift`, looked up at run time; a system without it leaves them as they
were). They are turned on again the moment any condition stops holding, and at the app's end. The
pill chord and the release chord stay the app's.

## The session window's chrome

`Sources/RDXApp/Session/`. The pill, its popovers, the state card, the statistics panel and
the toast are SwiftUI views in hosting views of exactly their own size, above the video view;
they read plain values from `SessionModel` and name nothing of `RDXCore` (its `Button` and
`Settings` clash with SwiftUI's). The pill's show and hide machine is the core's `Toolbar`,
driven by one 25 ms timer.

- Ctrl+Opt+Cmd+T pins and unpins the pill and moves the keyboard into it (Escape comes back);
  while there, input is released.
- After the release chord (Ctrl+Opt+Shift+Escape), a click or Tab takes input again.
- Window > Fit to Remote Screen and Window > Send Keys are items of the app's Window menu
  (`Sources/RDXApp/App/AppMenus.swift`); the key window answers them.
- Sound (`Session/SoundOutput.swift`, `Sources/RDXAudio`): a C target opens the default output
  unit, whose real-time render callback calls only the core's `rdx_viewer_audio_render`; no
  Swift runs on the device's thread. The window stops and disposes of the unit before it gives
  the session's audio port back, and both before it lets go of the session.
- A session for one application's window (`rdx stream`) has none of this chrome: the window
  is hidden until the host shows the application's window, then fills its frame with the
  picture under a hidden title bar, takes the host window's size and title, asks the host for
  the person's sizes and moves by the remote title bar (`Session/AppStream.swift`;
  `docs/native-viewer.md`, "One application's window").
- The app holds no sentence of its own. Its fixed words are `rdx-words`' (`App/Words.swift`
  reads them from the core); the ones that take a name, a state or the keyboard are the
  core's `words` functions.

## Lifecycle

`Sources/RDXApp/App/`. `RDXMain` with no arguments opens the interface, which is the home window,
and the app ends once it opened where no window keeps it; the CLI starts it
with `--rdx-public <socket> <nonce>`, which opens no window (a Dock icon appears with the
first one). Rust reads the launch (`readLaunch`; the nonce stays in Rust, Swift asks only its
kind), then `claimInstance` takes the channel's instance lock or hands the launch to the
instance that runs, and the process ends. `AppShell` is the instance's shell:

- `WindowRouter` decides, apart from AppKit: the owner's `openSession(window)` opens a
  window, or shows the next attempt in the one it had; and what the instance is told
  (`Instance.windows(open, running)`: every session window, ended ones too, is open; only
  sessions that have not ended run).
- A request for the home window (a later launch with no arguments, a Dock click with no window
  shown) opens the interface (`AppShell.handHomeOver`). Where the bundle holds no interface,
  or it did not open, the app logs one line and shows nothing of its own.
- The instance's callbacks (`SessionWindows`, `AppLifetime`) arrive on core threads and only
  hand off to the main queue. `AppLifetime.end` exits the process at once.
- Quit closes every session window (each waits at most 5 seconds for its core), then
  `Instance.quit` drains the owner and ends the app.
- Step 1's hand forms (`RDXMain <device>`, `--lan <address>`) stay on the development channel
  as a separate process with one window and no instance; the process ends with the window.

## Ending a hand-form session

A session that cannot be set up says one line on standard error and the app exits 1.
Closing waits at most 5 seconds for the core to report the session's end, then quits with a
line saying so and status 1. (Windows opened by the instance close without ending the process.)

## Measuring the app, and signals

`scripts/latency_bench.py --viewer native --viewer-bin <the executable inside the bundle>` runs the hand form (`--stats`, `--window`, `--lan`, `--inside-tailscale`) as a process of its own, with no instance and no home window, and reads the `rdx-viewer: stats` lines on standard error (the line keeps the step-1 shell's prefix because the bench reads its `path` field by name). The probe and the session journal exist only in a build made with `RDX_APP_DEVELOPMENT=1` (above). The bench ends the app with SIGTERM, which the app takes as its Quit, in the hand form too: it closes its session, waiting at most 5 seconds for the core as closing the window does, and exits with that window's status, so the host sees the session closed rather than the connection lost. Runs from before this change ended the app at once, without closing its session; the bench reads nothing that depends on which, and records the viewer's exit status as it is (a normal exit now, where it was the signal before). SIGINT still ends the process where it stands.

`rdx join` against a host that does not serve `direct` sessions ends with the owner's answer at once, saying what gives a host Direct sessions; it never waits for the app's owner to let go of `client-owner.lock` and starts no other viewer (`docs/native-viewer.md`, "Choosing a viewer").
