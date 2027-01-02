# The GPUI interface

A Cargo workspace of its own (`Cargo.toml` here, with its own lock), outside the root workspace: `rdx-interface` is the
app (the window shell, the home window's computer list and its Settings page; the macOS, Windows and Linux apps have no home window of their own, so this is the home window on all three), `rdx-interface-signals` reads the display
settings GPUI does not report. Build and test from this folder, or with `--manifest-path apps/interface/Cargo.toml`:

```sh
RDX_BUILD_CHANNEL=development cargo test --locked --workspace
RDX_BUILD_CHANNEL=development cargo clippy --locked --workspace --all-targets -- -D warnings
RDX_BUILD_CHANNEL=development cargo run -p rdx-interface --features development
```

The release gate runs these as `clippy-interface` and `test-interface`, each without and with the `development`
feature, and CI runs them too. `interface-linux` and `interface-windows` clippy `rdx-interface-signals` for those
targets on the build Mac only (CI's hosted profile skips cross steps). On Windows, CI's native check
(`.github/workflows/check-windows.yml`, on the PC) runs the same clippy and tests of the whole workspace, each without
and with `development`. The Linux build of `rdx-interface` itself is in no automated check yet and is run by hand.

`rdx-interface --ask-quit` asks the running interface of the same build to quit, as `rdx update` would; it exits 0
when that interface quits or none runs. An interface with a join pending does not quit for it (exit 1), since its end
would cancel the join.

`rdx-interface --version` prints one line and exits 0 before anything else starts (no window, instance slot, preferences
or ops): `rdx-interface <version>` in a release build, `rdx-interface <version> (development <revision>)` in a
development build, the revision read as `rdx --version` reads it (`build/source_revision.rs`, from `build.rs`), so both
programs of one build name the same one. In-app updates run a staged interface with `--version` before swapping the app's
tree in.

Internal headless invocations (`host detached-owner|down|--detach|--daemon|--daemon-remove` and
`update --for-host|--apply-for-host|--move-host|--reopen-app|--apply-app-update|--cleanup-stage`) are intercepted at the
very top of `main()` via `rdx_ops::internal::try_run_from_args()` before GPUI/AppKit/Win32/GTK initializes. On normal GUI
startup, `rdx_ops::update::cleanup_stale_updater_helpers()` removes any stale Windows `.rdx-updater-*.exe` helpers.

`rdx-interface --update-failed <kind>` opens the home window as a plain launch does, after an update that this window
asked for did not go through once the window had closed for it: `--reopen-app` (macOS/Linux) or `--apply-app-update`
(Windows) gives it to the interface it opens again on the build in place (`rdx_control::interface::UPDATE_FAILED_ARG`).
The kind is `failed`, `folder-locked` or `window-busy`, one for each of the updater's failure sentences
(`rdx_words::app_bridge::UPDATE_FAILED`, `UPDATE_APP_FOLDER_LOCKED`, `UPDATE_WINDOW_BUSY`), so no sentence travels on the
command line. Release and development builds take it once, beside `--fault`s in a development build; it is refused beside
`--ask-quit` or `--version`, given twice, without its kind or with another word. The window checks for updates at once,
whatever the Settings switch says, as a check on request does; where the check finds the build, the card is the offer
with that sentence inside and the keyboard goes to its update button under the same rule as after an update that failed
in the window (only while it still rests on the page's own place and nothing covers the window). Where it finds nothing
newer, or the check fails, it is that check on request and the failure is not said. On read-only Linux package installs,
whose card has no update button (`!rdx_ops::update::can_update_app()`), it is a check on request only.

On macOS and Linux a SIGTERM is Quit, as for the RDX app: the first ends the interface the orderly way its slot's Quit
does (on the main thread, the instance slot let go of), also when it arrives while the interface is starting; a second
SIGTERM while it is already quitting ends the process at once with status 143 (128 + SIGTERM). `src/terminate.rs`.

Every window opens through `rdx_interface::window::open` (phase 0, D13). `clippy.toml` here refuses any other call of
`open_window`.

## Packaging (macOS)

The interface travels inside the RDX app. `scripts/app/bundle.py --build` builds it, nests it in the app's
`Contents/Helpers/` as `RDX Interface Development.app` (`RDX Interface.app` for release) and signs it, the nested bundle
first (`scripts/app/README.md`). To stage an unsigned bundle, which cannot run, from the repository root:

```sh
python3 scripts/app/bundle.py --build --skip-signing --out <new directory>
```

The signed app comes from `scripts/beta/build.py` (`scripts/beta/README.md`).

The nested bundle holds only the interface, its notices and the font's licence: no `rdx`, no viewer and no pairing
store. Operational tasks (hosting, joins, updates, pairings, guest links, account, settings) run directly in-process via
`crates/rdx-ops` (`features = ["in-app"]`), with the host pin compiled directly into `rdx-interface` in release builds
(`--features macos-release-catalog`, `RDX_RELEASE_PINS`, `RDX_RELEASE_PINS_SHA256`) and the host archive carried in
`RDX.app/Contents/Resources/Components/` for offline host install. There is no bundled `Contents/Helpers/rdx` and no
`app-cli.json`. The release gate builds it unsigned on every run (`interface-bundle`).

Its bundle versions and `rdx-component.json` carry the root workspace's version, which is the version of the viewer
core it compiles in at the same revision, and `RDXGitRevision` the git revision. Its own Cargo package version is that same root version too (the release gate's `interface-version` step fails when
they differ), and the CLI pins it through the RDX app's tree, which carries the interface.

## Development faults

A build with the `development` feature takes `--fault <kind>`, once per kind, to show states that are otherwise hard
to reach, for screenshots and screen-reader walkthroughs. A build without the feature refuses `--fault` as an unknown
argument.

| Fault | What the window then does |
| --- | --- |
| `list-slow:<ms>` | Reads none of the directory's wakes until `<ms>` milliseconds after launch, so the real skeleton, the inverted "Loading computers" block and, past ten seconds, Still Loading with Retry are seen. The ask for the decodable codecs on Settings waits too. |
| `list-failed` | Takes every read of the directory as failed with no rows: the failure line with Retry. |
| `list-empty` | Takes a read that finished as having found nothing: No computers. |
| `connect-spawn` | Every Connect (and Retry) asks the real join to start a program that cannot exist, so the bridge's start fails: the row's failure line ("couldn't start the part it connects with") with Retry and Dismiss. It wins over `connect-bridge`. |
| `connect-bridge` | Every Connect asks the interface's own program for the bridge, which refuses it and ends having said nothing: the row's failure line ("stopped before the connection was made") with Retry and Dismiss. |
| `hub-slow:<ms>` | Every job of the hub's pages (This PC, Account, Settings, the Welcome) that asks `rdx` waits `<ms>` milliseconds before it does, so a page's Working face and, past ten seconds, Still Loading with Retry are seen. |
| `hub-failed` | Every job of the hub's pages that asks `rdx-ops` answers as failed: the page's failure line with Retry. The ask for the decodable codecs fails with them, so Settings' codec menu offers H.264 alone. |
| `hub-code-slow:<ms>` | The ask for a pairing code (This PC's Show Pairing Code) waits `<ms>` milliseconds before it is made, after any `hub-slow`, so the code sheet's asking face is seen. The status read and every other job are not slowed. |
| `hub-code-failed` | The ask for a pairing code answers as failed: the code sheet shows the hub's failure sentence. No code is made or shown; the status read and every other job run as usual. `hub-failed` wins over it. |
| `pairing-hold:<ms>` | The pairing sheet keeps showing Pairing (Working, with its progress bar) for at least `<ms>` milliseconds after the core says it, then takes what the core said meanwhile, in order. Nothing else is faked: a Failed comes only from a real host refusing a real wrong code. |
| `pairing-not-started` | Every pairing is refused as it begins, as one the core could not begin, without asking the core: the sheet says pairing could not be started, with Retry and Cancel. |
| `host-standin` | Every job of the hub's pages asks a stand-in host instead of `rdx`: it starts no program and reaches no real `rdx` or host. Its host runs in the background with sign-in startup off and nobody connected, and the account is signed out. A stop or a start takes about 1.5 s and goes through, so Restart Hosting on Settings runs its whole course (Armed, Stopping, Starting, Hosting restarted). Signing in takes any code and signs in as `person@example.com`; the plan is Free and the signed-in devices are two placeholders on documentation addresses. Settings' codec menu offers H.264 and HEVC, and Reset Quality for Every Device takes about 1 s and goes through ("Quality settings were reset for every device."); a failed reset is seen with `hub-failed`. It acts out every row of This PC: LAN hosting, sound, media inside Tailscale and Web Connect as saved settings the running host confirms; sign-in startup; the connection password (only that one is set is kept); on Windows the administrator-rights setting and the firewall; on a Mac the permissions the host reports (both granted), with RDX Host's permission window answered at once; Tailscale found and running; three placeholder pairings ("Placeholder phone", "Placeholder desktop", "Placeholder laptop") that can be renamed and forgotten, with Check, Update Its RDX and Reset Quality for the desktop it joins; Check Its RDX Version, Update Its RDX and Reset Quality Settings for any machine a request names, a Computers row's More… included, answered with the same lines and after the same delay and reaching no real host (`pc-fails` refuses them); an access list of two placeholder devices (one granted); the access lines to copy; and a pairing code, `H7K2-9QX4`, while its host runs. Each change takes about 1 s. Anything else it does not act out is refused in one sentence. Its watch ends at once, so the hub reads it every few seconds. Shots taken with it show a stand-in, not a host. |
| `host-standin:stop-fails` | The stand-in host, whose stop answers with a hosting fault and leaves it running: Restart Hosting's "Hosting was not restarted." with the arm button as its retry. |
| `host-standin:start-fails` | The stand-in host, whose stop goes through and whose start answers with a hosting fault: "Hosting stopped but couldn't start again." with Start Hosting Again, which fails the same way. One `host-standin` kind per launch. |
| `host-standin:guests` | The stand-in host, signed in as `person@example.com` on a plan with guest links, whose list holds three links on placeholder computers ("Stand-in Mac", "Stand-in PC", "Stand-in Laptop"): one Active, one Expired, one Revoked. A link Create Link makes says a note, is live about 1 s later at `https://relay.example.com/g/stand-in` (a reserved domain; it opens nothing) and is listed as Active; turned off, it ends and is listed as Ended. A revoke takes about 1 s and lists that link as Revoked. |
| `host-standin:no-guests` | The same, with no link listed until one is made. |
| `host-standin:guest-fails` | The same as `host-standin:guests`, but every link it is asked for ends as it starts, saying the stand-in couldn't create it: the Guest Links page's failure line. |
| `host-standin:needs-permission` | The stand-in host, whose running host reports Screen Recording as not granted (on a Mac), so This PC shows Allow in Host and Restart Hosting. Allow is answered as the host showing its window, and the grant stays as it is. |
| `host-standin:pc-fails` | The stand-in host, which refuses every change This PC makes (a setting, the connection password, the firewall, a pairing's name or forgetting, a quality reset, a remote update, the pairing attempts, the access lines) in one sentence, so the page's failure lines are seen; the status and the lists still read. |
| `host-standin:permissions` | The stand-in host, running in the background, reporting Screen Recording and Accessibility as not allowed: the This PC page and the Welcome's Host step show Not allowed with Allow, and Allow (the host's own permission window, answered done at once) leaves them not allowed, since macOS applies a grant only once the host starts again. Restart Hosting (or a stop and a start) then reports both allowed, while a start RDX Host was not asked before leaves them not allowed, and Start Hosting after a stop at launch makes the hub ask for the permission window by itself. Where the interface runs on a Mac it yields activation to RDX Host of the status's channel as it asks, so that window comes forward; nothing of macOS's real permissions is touched. |
| `host-standin:permissions-unknown` | The stand-in host, running in the background, reporting both permissions as not known yet: Not known yet with the button that opens System Settings at that permission's list. |
| `host-standin:sign-in-fails` | The stand-in host, signed out, whose Send Code goes through and whose Sign In is refused as a wrong code: "That code didn't work…" on the Account page's told line, with the account still signed out. |
| `host-standin:account-fails` | The stand-in host, signed in as `person@example.com` with its two placeholder devices, whose Sign Out answers that it couldn't sign out and whose revoke of a device (one, or all the others) answers that RDX couldn't reach the devices: each shows on the Account page's told line, with the account still signed in. It has no guests. |
| `local-network:denied`, `local-network:unanswered` | The computer list's alert is macOS's Local Network answer of that state, in the core's own words, whatever the real answer is and with the directory's rows left as they are: the Computers page's banner (a mark, the title, the message and the button that opens System Settings at the Local Network list) and a Mac's Welcome Network step show it. `list-failed` leaves no alert. |
| `apps-standin` | A device sheet's app browser is answered with five made-up apps (`com.example.Notes`, `Mail` running; `Maps`, `Photos`, `Sketch` installed) in place of asking the host, which is not asked. Streaming one is refused at the row ("The stand-in host of this development build can't do that.") and sends nothing, unless `connect-spawn` or `connect-bridge` is also given, which keep the join from every host and show its failure line. |
| `apps-standin:none`, `apps-standin:more` | The same with no app and the core's "The host lists no app it can open.", or with the five and the host's "has more apps than it lists" line. One `apps-standin` kind per launch. |
| `rename-fails` | Every save of a name given on this computer (Done, and Reset Name in either view) is refused with the core's not-saved sentence and writes nothing: the Rename view's failure line, or the told line for Reset Name in the Actions view. |
| `guest-open:<outcome>` | Paste Guest Link's hand-off of an accepted link answers about 1.5 s later as `<outcome>` would, so the "Opening the guest link…" line is seen and then its end. `<outcome>` is `handed` ("The RDX app is opening the guest link."), `app-missing` (the app sentence a join gives), or `not-handed` ("RDX couldn't open the guest link. Try again."). The clipboard read and the core's check of the link stay real, so a text that is not a guest link is refused with the core's sentence whatever the outcome. |
| `update-check:<outcome>` | Every check for a newer build, timed or asked for, answers about 1.5 s later as `<outcome>` would: `available` (a placeholder build, "RDX 0.2.0-rc.6 (development 5d6e7f8) is available. This computer has RDX 0.2.0-rc.6 (development 1a2b3c4)."), `up-to-date` ("RDX is up to date." for a check asked for), or `failed` (the app's "RDX couldn't check for updates. Try again later." on the card of a check asked for). While it is given, the update answers as `updated` unless `update-install` says otherwise (`real` included): it never runs a real update by itself. |
| `update-install:<outcome>` | The update asks no `rdx` and answers about 1.5 s later as `<outcome>` would: `updated` ("RDX is up to date." on the told line) or `failed` (the offer again, with "RDX couldn't finish the update. Try again in a moment." inside the card). |
| `update-install:real` | The one explicit opt-in to a real update: the update asks the trusted `rdx` (a real `rdx update` naming this process, which closes this window and opens it from the new tree) while `update-check:available` still makes the offer from a stand-in, so the act can be proven against a fixture offer on a real machine. It cannot be given with `updated` or `failed`. |
| `update-timer:<first_ms>:<every_ms>` | The timed checks start `<first_ms>` milliseconds after the home window opens and run every `<every_ms>`, in place of 5 seconds and six hours, so the cadence and the switch's Off can be seen in seconds. Neither may be 0. |
| `prefs-save-failed` | Reports every preference save as failed without touching the store, so the Settings page's failure line ("Your choice is in use, but it couldn't be saved, so it lasts until RDX quits.") with Retry is seen. A choice is still used at once. |
| `viewer-settings-save-failed` | Every save of the viewer's settings on the Settings page answers not saved and writes nothing: the page reads the files again, shows what they hold, and says "The viewer settings could not be saved." as a live failure line (no Retry: choosing again is the retry). |
| `viewer-settings-none` | The Settings page finds no viewer settings folder, as a copy run with `RDX_STATE_DIR` does: in place of the viewer's groups it says "The viewer settings can't be changed in this copy of RDX.", and nothing there can be changed. Reset Quality for Every Device and the update check's switch stay. |
| `launch-panic` | The launch panics before it claims the slot, so no window opens and the process ends with status 101, as an interface that crashes as it starts: the RDX app's watch of its launch then fails, writes `failed` (`ended`) to the launch record and shows its alert ("RDX couldn't open its window.", with Repair and Quit). Takes no value, once. The app's launcher passes it by itself where it runs a development build whose environment sets `RDX_DEVELOPMENT_INTERFACE_FAULT=launch-panic` (`rdx_app::interface_launch::development_fault`); a release build never reads that variable. |

A launch of the home window leaves a record (`interface-launch.json` in the channel directory beside the LAN store): the app
writes `started` just before it starts this program, and this program writes `opened` once its first window is open, or
once its launch handed over to an interface that already runs (`app::record_opened`). `rdx doctor` and the `rdx tui`
Doctor tab read it (`docs/superpowers/specs/2026-11-15-launch-alert-design.md`).

Connect runs the typed join directly in-process through `rdx_ops::ops_client::OpsClient` (`Request::Join`) on every
platform, without spawning `rdx app-bridge` or a bundled `rdx`. Each join's end is one line on standard error,
`[interface join] attempt N:` with the moment of each step and of its end in milliseconds, naming no device or address.
The connect seam also carries one application to show alone (`ConnectRequest::app`, `AppId`), which opens one app as
`rdx stream` does; a row's Connect names none, an app of the device sheet's browser names that app, and the Retry on a
row's failure line asks for what the attempt it retries asked for.

Each row with something to offer has a More… after Connect or Pair, always drawn, which opens the device sheet
(`rdx_interface::device_sheet` decides what it offers; the window draws it over the shared modal sheet). It offers, in
the macOS row menu's order: Apps… for a Tailscale machine on macOS and Windows (left out on Linux, where `rdx stream`
and the bridge's join of one app refuse), which opens the Account page where the plan locks streaming one app and
otherwise the host's apps with a search field, each app streamed at once as the row's join; Rename… and, while a name
is given, Reset Name for a Tailscale machine, a name kept on this computer only (`GivenNames`, saved off the main
thread); Check Its RDX Version for a Tailscale machine, which the hub asks and answers on the told line; Update Its
RDX… and Reset Quality Settings… for a Tailscale machine, asked twice as This PC's acts are; and Addresses, every
address of the row with its kind and a Copy. A LAN row offers only its addresses (a paired host is updated and reset
on This PC), and a row with nothing gets no More…. Every press reads the row from the directory again; a row that went
closes the sheet and says so on the told line.

Update Its RDX… (`rdx update <device>`, by the Tailscale device a click joins) and Reset Quality Settings… (`rdx
quality reset <name>`, by the machine's own name, never one given here) are the hub's blocks for the row
(`Hub::device_blocks`, targets `HostArm::UpdateDevice` and `HostArm::ResetDeviceQuality`), drawn in the sheet by the
shared renderer. The first press arms and asks nothing: its armed block stands in its place with the question naming
the machine as the row shows it, what the act does, the countdown, Cancel and the second press (Update Now, Reset
Now), which waits out the settle and runs out with the window. The keyboard goes to Cancel as the arm appears and
back to the first press as it goes; Tab out of it, Close, Escape, any other action of the sheet, a look change and
any other act of the hub take the arm away. The second press closes the sheet, gives the keyboard back to the row's
More… and sends the act, whose answer is said on the told line. They need no read of this computer's host, only a
hub with nothing under way and a status read that has not failed. Nothing sends the one-press `Act::UpdateHost` or
`Act::ResetQuality`, which the interface's hub ignores.

Paste Guest Link reads the clipboard's text, has the viewer core check it and tells a text that is not a guest link with
the core's own sentence ("This is not an RDX guest link."); nothing is handed on then. An accepted link is told as
progress and handed directly in-process through `OpsClient` (`Request::GuestOpen`, on a thread of its own) to the
enclosing RDX app. The app reads the link and asks the person where it goes ("Connect to <host>?"), exactly as for a link
from the `rdx` scheme, so the interface asks nothing and the person is asked once. The answer is one line, told where the
window shows a line then (the Guest Links page's, else the window's, replacing what was there); it says the app "is
opening" the link, never that a session opened. On macOS it is an item of the app menu after Settings, with no key;
on Windows a button at the end of the Computers page's search row; on Linux there is none, since the Linux RDX app
opens no guest link yet (`docs/parity.md`, "Guest links", G4). It is unavailable while a paste is under way and under
a sheet or the Welcome. For the hand-off the interface lets the RDX app come forward: on macOS it yields activation to
the app, and on Windows, where the app's guest launch is a grandchild of the interface and so has no right to give the
foreground itself, it calls `AllowSetForegroundWindow(ASFW_ANY)` while it is the foreground process
(`host_focus.rs`). The Windows call is not yet run on hardware.

The macOS menu bar is App, Edit, View, Go and Help. The App menu holds Check for Updates, Settings (⌘,), Paste Guest Link and Quit, and Settings, like the Go items, is enabled only while nothing covers the window. Edit holds Cut, Copy, Paste and Select All, which act on the text
field that has the keyboard (the pairing code field takes Paste too), and Find. Go (macOS only) holds Computers, This
Mac, Guest Links and Account with ⌘1 to ⌘4, built from `commands::GO_PAGES`, each enabled only while the window can show its page (This Mac enables
itself when it can). Find is ⌘F on macOS and Ctrl+F elsewhere, from any page: it shows Computers and puts the keyboard
in its search. On Windows and Linux Escape on the Settings page shows Computers. A menu item is enabled only while its
action has a listener on the focused element's path, so the window registers each command's listener only while the
command is available (`commands`); the pages, Find and Escape are also reachable without the menu (the tabs, the search
field), and on Windows Paste Guest Link by its button. On macOS Paste Guest Link is reachable only from the app menu.

The updater (`rdx_interface::updates`) is the only updater of the app (the shells have none; its plain rules are `rdx_app_chrome::updater`,
`docs/superpowers/specs/2026-10-28-app-updater-design.md`). It calls `rdx_ops::ops_client::OpsClient` in-process on a
background thread: `rdx-ops` checks the Ed25519 signature and reads the channel's feed. The timed checks run 5 seconds
after the home window opens, then every six hours; each reads Settings' "Check for updates automatically" as it comes
(one that comes before the saved preferences are read waits for them), and with the switch off it asks nothing. Turning
the switch on starts no check by itself. A check on request always runs: on macOS Check for Updates in the app menu (enabled while nothing covers the window and no check
asked for or update is under way), and on every platform Check for Updates… under the switch on Settings, which says
"Checking for updates…" and is disabled meanwhile. A check on request tells "Checking for updates…" on the window's told
line, then "RDX is up to date." where nothing is newer; a timed check tells nothing, and its failures are silent. A
newer build, or a check on request that failed, is a card at the foot of the page's pane above the told line, on every
page (under a sheet or the Welcome it waits): the offer with Install and Relaunch and Later, the update running
("Updating RDX. This window closes and opens again when it's done."), the offer again with the failure inside it, or the
failed check's one sentence with Retry and Dismiss. Later hides that build from the timed checks until another is found
or the person asks. A timed check that comes while an offer stands is held: it still runs, but the card stays exactly as
it is and the result applies once the offer goes (after Later); an update that went through, or a check the person asks
for, makes it moot. The card is a group named "Update"; a card a timed check put up is no live region, and one that
answers the person is a told live region (assertive on Linux and Windows; macOS says every live region at high
priority), from the drawing after it appears and once the keyboard has been still for `KEYBOARD_SETTLE`
(`src/live.rs`), as the new words of every told line are (a block's failure paragraphs, the home rows'
failure, connecting and opened lines, and the pairing sheet's working and failure lines included; a Welcome
step change tells the failure paragraphs before its first heading in its step words, and they are not told
again by their own region). A card press that takes its buttons away gives the keyboard to the page's
resting place (the search field on Computers, the selected tab elsewhere).

The update replaces the whole app in-process (`OpsClient::update_app`): on macOS and writable Linux installs it swaps
atomically (`renamex_np`/`renameat2`), hands over any running host, spawns `<new_interface> update --reopen-app <pid>`,
and quits cleanly (`UpdateOutcome::should_exit`); on Windows it stages and verifies the zip, copies the verified new
`rdx-interface.exe` to a private temp helper `.rdx-updater-<pid>-<nonce>.exe`, spawns it detached with
`update --apply-app-update`, and quits cleanly so the helper can perform an atomic 2-rename directory swap and relaunch.
Whether in-place updates are offered is decided by `rdx_ops::update::can_update_app()` (disabled on read-only Linux
`/usr` or `/opt` package installs, where the card has no button and says to install the new RDX package). Windows and
Linux draw no menu bar, so Check for Updates is reached from Settings there. Each timed tick and each answer is one line
on standard error, naming no version, path or device: `[interface update] timed check skipped: off`,
`[interface update] check timed|asked: up_to_date|available|failed|fault`, `[interface update] check timed: <kind>, held|dropped`
and `[interface update] install: updated|failed|fault`.

Pair opens the pairing sheet (`rdx_interface::pairing`), drawn inside the home window over the shared modal sheet
(`rdx_interface::sheet`). The viewer core owns the pairing store and the interface only borrows it (binding design
D-2): every key goes to the core's `PairingEntry` on a thread of its own, the sheet shows only the states the core
reports, and nothing typed is logged or kept beyond what the core reports the field shows.

The hub's pages (`rdx_app_chrome::hub::Hub`) run in one entity, `hub::HubRunner`, that the home window keeps: a page
tells it what is on screen and what was used, and it runs each job that asks `rdx` on a thread of its own and says
what the window does about it as a `HubEvent`. An act the hub asks first is asked in a native prompt. The hub asks
twice before it creates, turns off or revokes a guest link (`Hub::with_guest_arming`; the model is the module doc of
`rdx_app_chrome::hub::guest`). A guest link runs on a thread of its own for as long as it lives; the runner holds its
stop, uses it when the link is turned off, and turns the link off as the window goes.

## The Windows package

On Windows x64, from a checkout, `scripts\windows\build_interface.ps1 -OutDir <new folder>` builds the interface for
the development channel (static C runtime, no `development` feature, so a package refuses `--fault`) and packages it;
`scripts\windows\check_interface_package.ps1 -OutDir <that folder>` unpacks the zip into `<that folder>\unzipped` and
checks it, and with `-StartWindowless` also starts the unzipped program with `--ask-quit`. That switch asks a running
interface of this development build in the same Windows session to quit, so it is for CI (the runner works in
session 0, where none runs) and not for a desktop session where the interface is open.

The output folder holds:

- `rdx-interface-windows-x64.zip`: `rdx-interface.exe` and `rdx-component.json` at its root, nothing else.
- `interface-stage\interface.app.tar.gz`: the same two files as a component archive under
  `rdx-interface-development-win32-x64/`, staged by the viewer app's packager (`scripts/package_windows_app.mjs
  --interface`), with its `report.json`. No pin is written for it on its own: the app's pin covers the interface in the
  app's folder, and a plain launch of the app starts it. The packager checks that the program is a native x64 GUI
  program importing only system libraries and no C runtime.
- `interface-dist.json`: the zip and archive with their SHA-256 digests, the archive's tree digest, the channel, the
  version, the revision and the commit time.

The manifest carries the root workspace version of the commit, the version of the core crates the interface links by
path; the interface crate's own version is that same root version, and `interface-dist.json` carries the
revision. The interface is built from the same commit as those crates and links `crates/rdx-ops` directly in-process.

To install, unpack the zip into a folder of this account's own, such as
`%LOCALAPPDATA%\Programs\rdx-interface-development`. No setup program runs and no Start menu entry, registry entry,
service, scheduled task or firewall rule is made. The package holds no `rdx.exe` and no viewer: operational requests
run directly in-process via `rdx-ops` (no `app-cli.json` lookup or bundled `rdx.exe`), and joins open the sibling
`rdx-app-windows.exe` in the app's folder. The viewer core owns the pairing store and the interface only borrows it. To
uninstall, quit the interface and delete the folder; its saved preferences stay in RDX's channel folder, as the app's do.

Nothing in install, launch or removal needs administrator rights: the program's manifest requests `asInvoker` without
`uiAccess`, which the packager checks. What needs approval is asked by `rdx` itself, such as hosting with
administrator rights (`rdx host --daemon --elevated`) or the firewall rules of a new host build. A development
interface asks the development channel's `rdx`, so it reports and controls that channel's host only: a release host,
such as the elevated one a PC may run, is another channel's.

The app's folder holds the same program: `scripts/package_windows_app.mjs --with-interface` puts `rdx-interface.exe` at its
root beside `rdx-app-windows.exe`.

CI's native Windows check (`.github/workflows/check-windows.yml`) builds the package and starts the unzipped program
windowless with `--ask-quit` on the PC. The executable carries the RDX icon and a version resource that names RDX as its
description and product, so the taskbar and file properties say RDX. The package has no application user model ID or jump
list yet, is not signed and has no setup program; the release channel's package is release work.

## Linux package

The interface travels inside the RDX package, which has no interface package of its own. `rdx-interface` sits beside
`rdx-app-linux` in the RDX `.deb` (`/usr/lib/rdx-development/`, or `/usr/lib/rdx/` for release), in the tarball's folder
and in the catalog app archive (`scripts/package_linux_app.py --interface`). The visible launcher is
`io.getrdx.RDX.Interface[.Development].desktop`, which starts the interface; the viewer's
`io.getrdx.RDX[.Development].desktop` stays with `NoDisplay=true` for its session windows.

The interface carries no viewer, no bundled `rdx` and no state; it links `crates/rdx-ops` (`features = ["in-app"]`,
with `--features linux-host-catalog` in packaged builds) directly in-process, with no `app-cli.json` lookup. The `.deb`
installs the standalone `rdx` CLI separately at `/usr/bin/rdx` (or `/usr/bin/rdx-development`), while `/usr/lib/<pkg>/`
and `RDX-App-linux-<arch>.tar.gz` hold only `rdx-app-linux`, `rdx-interface`, `rdx-component.json`, and
`Components/archive-<sha>.tar.gz`. It adds a launcher and icon under the app id its windows carry (`APP_ID` in
`rdx-interface/src/window.rs`: `io.getrdx.RDX.Interface.Development`, `io.getrdx.RDX.Interface`).

The Linux build of `rdx-interface` itself stays in no automated check and is run by hand. The published
development and release builds carry the interface inside the RDX app: the macOS app archive and zip, the Windows app archive,
zip and setup, and the Linux .deb, tarball and app archive. Verification by hand on Debian 13 arm64: see the pull request.
