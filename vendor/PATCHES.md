# Vendored GPUI and AccessKit crates and their patches

Eight crates.io crates in the interface's vendored copies (`vendor/gpui/...`, `vendor/accesskit/...`) differ from their
published versions by the patches below, and the interface (`apps/interface`) takes them by `[patch.crates-io]` in
`apps/interface/Cargo.toml`. Each accessibility patch is marked `RDX spike patch (G-1)` in the source, the packaging
patch `RDX patch (packaging PK1)`, the two AT-SPI cache patches `RDX patch (#703)`, and the patches for nodes that
come back into view `RDX patch (#737, #738)` (AT-SPI) and `RDX patch (#738)` (macOS, Windows). Each is a candidate upstream
fix, except the cache-signal one, which backports a fix upstream already has. The copies are the exact versions the
interface pins. `vendor/interface-crates.toml` lists every file in which a copy differs from its published crate.

Provenance: transplanted unchanged from phase 0's branch `worktree-gpui-phase0-a11y` at 9adc96727 (the app build was
walked last at b4eafec88). References below to `src/view.rs`, `src/main.rs`, the spike's `README`, `S1_*` variables and
the `W6` and `W7` runs are to that phase-0 spike (`spikes/gpui-s1/`, with `G1_WALKTHROUGH.md`), which is not in this
repository.

| Crate and version | Defects | Upstream state |
| --- | --- | --- |
| `gpui-base` 0.9.0 | D3: a field's text | Filed as longbridge/gpui-kit PR #3818 |
| `gpui-pre-macos` 0.3.11 | D2: VoiceOver never sees keyboard focus | Not filed (Zed's contribution policy needs the owner's own words; draft kept) |
| `accesskit_macos` 0.26.3 | D4: heading role and level; D6: disabled reads dimmed; D8: polite live region at high priority; #738: a live region back in view is announced again; and an `AXARIAPosInSet`/`AXARIASetSize` addition with no measured symptom | D4: comment on AccessKit PR #830. D6: AccessKit issue #851. D8: AccessKit issue #852. #738 and the set-position addition: not filed |
| `accesskit_atspi_common` 0.19.1 | D7: disabled exposed as sensitive; D10: a returning node stays defunct; D12: heading `level` attribute; #703: a node whose interfaces change is not announced again; #737, #738: a node back in view is said again as if new | D7: already fixed upstream by AccessKit #788. D10: AccessKit issue #853. D12: AccessKit issue #854. #703's: not filed (accesskit_atspi_common 0.21.1 has the same gap). #737, #738: not filed |
| `accesskit_consumer` 0.38.0 | D11: a heading's text | AccessKit issue #854 |
| `accesskit_unix` 0.22.1 | #703: cache signals flattened | Fixed upstream by AccessKit #819 (bffadac), in accesskit_unix 0.24.1; this is a backport, nothing to file |
| `accesskit_windows` 0.34.0 | D14: UIA HeadingLevel; D15: no tree level for a heading; D18: a heading offers no ValuePattern from its text runs; #738: a live region back in view is announced again | Not filed |
| `gpui-pre-apple` 0.3.11 | PK1: the shader library names the build's Cargo target | Not filed |

D1 (`font-kit`) and D13 (Windows opens hidden and shows after accessibility setup) are app-side, not vendored patches.

## `vendor/gpui/gpui-base-0.9.0`: gpui-base 0.9.0 (gpui-component's engine) — a field's text as AccessKit text runs

Defect: `InputBaseState` (`src/input/base/state.rs`, `Render`) gives its node a role and
`aria_value` only. AccessKit offers a field's text, caret and selection only when the field
has `Role::TextRun` children (`accesskit_consumer` `text.rs:1402` `supports_text_ranges`), so
AT-SPI had no Text interface (S3 defect 1; Orca on the base build: "Accessible+Component
interfaces (no Text)"), macOS had no `AXNumberOfCharacters` or `AXSelectedTextRange`, and UIA
no Text pattern.

Patch:
- `src/input/base/a11y_text.rs` (new): captures the text as grapheme-cluster characters, word
  starts (a word starts after whitespace), the active selection (anchor and focus, reversed
  selections kept), and, when the previous frame's layout holds exactly this text, each
  character's position and width from `range_to_bounds`; pushes runs of at most 255
  characters as synthetic children and sets the field's `text_selection`.
- `src/input/base/state.rs`: calls it in `render` and hangs it on the editor div with
  `a11y_synthetic_children` (GPUI's documented path, `gpui-pre` `_accessibility.rs:223-268`);
  the `accessibility` field becomes `pub(super)` so the new module can read it.
- `src/input/mod.rs`: declares the module.

Only single-line, unmasked fields whose value is exposed get runs, and only while an
assistive client is attached (`window.is_a11y_active()`). Multi-line editors are not covered.

## `vendor/gpui/gpui-pre-macos-0.3.11`: gpui-pre-macos 0.3.11 — VoiceOver never saw the keyboard focus

Defect (hands-on, the orchestrator's VoiceOver run and this worker's AX runs on the base
build): the app's `AXFocusedUIElement` was always the window, so VoiceOver announced no focus
change on Tab and landed on the tab group at launch. Cause: `SubclassingAdapter::for_window`
(`gpui-pre-macos` `window.rs:2415`) subclasses the window's content view, but the GPUI view
that is first responder is that content view's subview (`window.rs:1223-1224`,
`addSubview` then `makeFirstResponder: native_view`). AppKit asks the first responder; it and
the content view are both ignored by accessibility, so the answer climbs to the window and the
content view's `accessibilityFocusedUIElement` (where AccessKit answers) is never asked.
`accesskit_macos` ships `add_focus_forwarder_to_window_class` for exactly this, which GPUI does
not call (and which panics on a second window, so it is not used as is).

Patch (`src/window.rs`):
- `build_window_class` adds `accessibilityFocusedUIElement` to `GPUIWindow` and `GPUIPanel`:
  the content view's answer, else AppKit's own.
- `a11y_init` tells the new adapter the window's current key status
  (`update_view_focus_state(isKeyWindow)`). The window becomes key in `open`, before GPUI
  creates the adapter (`gpui-pre` `window.rs:1752`), so when the app is already active the
  only `windowDidBecomeKey` arrives with no adapter, and AccessKit, which starts out assuming
  an unfocused host, reports no focus until an app switch (Zed #56065's testers). Hands-on
  with `S1_ACTIVATE_FIRST=1` (the app active before its window opens): see the README.

## `vendor/accesskit/accesskit_macos-0.26.3`: accesskit_macos 0.26.3 — headings, set positions, dimmed controls and live regions on macOS

Defects (hands-on, AX dump of the base build: `role="Heading" roledesc="Heading"`, no value;
orchestrator: VoiceOver's VO-Cmd-H said "Heading not found"):
- `src/node.rs:125` mapped `Role::Heading` to the role `"Heading"`, which no client knows
  (AppKit's is `"AXHeading"`, which the same table gives `Role::DocSubtitle`).
- `NodeWrapper::value` gave a heading no value; WebKit's heading carries its level there, which
  VoiceOver reads as "heading level N".
- Nothing in the adapter reads `position_in_set` or `size_of_set`.

Patch (`src/node.rs`): `Role::Heading` → `"AXHeading"`; a heading's `AXValue` is its level;
`accessibilityAttributeValue:` answers WebKit's `AXARIAPosInSet` (1-based) and
`AXARIASetSize` (from the container, as the AT-SPI adapter does) for nodes with a position.
VoiceOver does not use them for "n of m": it counts the children of the row's `AXList`
(hands-on, W6), so the spike's lists hold only rows (`src/view.rs`, `section`).

Defect (hands-on, VoiceOver): the disabled Pair button was read "Pair, no action available,
button", never as dimmed, though `AXEnabled` was 0. Cause: GPUI adds `Action::Click` only to an
element with a click listener (`gpui-pre` `elements/div.rs:3655`), and the adapter allows
`accessibilityPerformPress` only for a clickable node (`src/node.rs`, `is_selector_allowed`),
so the button listed no action. A native NSButton with `enabled = NO` (and no action at all)
still lists `AXPress` beside `AXEnabled = 0`, which VoiceOver reads "Disabled, dimmed, button".

Patch (`src/node.rs`): `is_dimmed_control` keeps the press listed for a disabled node whose
AppKit role is a pressable control (button, check box, radio button, pop-up button, menu item,
link); `accessibilityPerformPress` refuses while the node is disabled, as AppKit's does. After:
`AXEnabled = 0`, actions `["AXPress"]`, and VoiceOver says "Pair, dimmed, button".

Defect (hands-on, VoiceOver): the polite toast shown by pressing Pair with Space was not spoken.
Cause: the adapter posts a polite live region's announcement at medium priority
(`src/event.rs`, `live_region_announcement`), and VoiceOver drops a medium announcement that
arrives while it is speaking: here the button's hint, which starts about a second after focus
lands. The post itself is right (on the key and main window, the same user info as a native
one, nothing raised after it); posting 150 or 500 ms later or on `NSApp` does not help, and a
native NSButton whose action posts a medium announcement on its window is dropped in exactly
the same case (W6 calibration). After silence a medium announcement is spoken, and a high one
always is.

Patch (`src/event.rs`): every live region announces at high priority, polite included. macOS
has no priority that queues behind current speech; RDX's Mac app posts its toasts at high
priority for the same reason (`apps/macos/Sources/RDXApp/Main/Toasts.swift`). The cost: a
polite update now interrupts what VoiceOver is saying, as an assertive one does.

Defect (#738, by reading the code; the symptom was measured on Orca, see `accesskit_atspi_common` below): a live region
whose filter result went from excluded to included in `node_updated` is announced again whatever its words
(`src/event.rs`, `old_filter_result != FilterResult::Include` in the live-region condition). A sheet or the Welcome
hides the window's content, and as it closes GPUI moves the content's children back out from under the hidden group, so
each one's own `node_updated` sees it return: the hosting card's progress words on Computers, which sit directly under
the window's frame, would be posted again on every close of the More… sheet. This adapter does not walk a returning
subtree, so only such direct children are affected.

Patch (`src/event.rs`, `src/context.rs`; `RDX patch (#738)`): when `node_updated` sees a live node leave view (new
filter excluded, old included), the context keeps its value, the words `live_region_announcement` posts. When the node
returns it is announced only if its value differs from that; with nothing kept (it was not live, or it was made out of
view) it is announced as before. The words go as it returns and in `node_removed`. Everything else on those paths is
unchanged (selected rows, `NodeDestroyed`, the value and title notifications). The crate has no tests, and its change
was compiled with the interface on macOS; VoiceOver has not been run on it.

## `vendor/accesskit/accesskit_atspi_common-0.19.1`: accesskit_atspi_common 0.19.1 — disabled buttons, returning nodes and heading levels (Linux)

Defect (orchestrator, Orca 48 on the Linux test machine): the disabled Pair button was exposed with the
AT-SPI states `enabled,sensitive`, and Orca said "Pair button." Cause: `src/node.rs` (`state`)
gives `ReadOnly` to a node that is read-only or disabled only when its role supports read-only;
every other node, a disabled button included, falls to the branch that inserts
`Enabled | Sensitive`.

Patch (`src/node.rs`): that branch now runs only for a node that is not disabled; the read-only
case is unchanged. This crate is in the Linux build only: on macOS it was type-checked alone for
`x86_64-unknown-linux-gnu`, never linked or run. `Cargo.lock` changes only by this crate's entry
losing its registry `source` and `checksum` (a path source). Built and walked on the Linux test machine by the
orchestrator: Pair is no longer `enabled,sensitive`.

Defect (Orca 48 on the Linux test machine, W7): a node removed and later added again under the same id was
never spoken again. After a search was typed and cleared, Orca was silent on the rows whose
section had emptied and come back, and the toast shown a second time was silent; Orca's log says
"Ignoring defunct object" for each. Cause: `src/adapter.rs` `remove_node` announces the node
defunct (`StateChanged(Defunct, true)`) and `add_node` announces only the cache addition. A node's
object path is its id, and GPUI derives ids from element ids (`gpui-pre` `element.rs:253`), so a
returning node has its old path. libatspi keeps DEFUNCT in the state set it caches for that path
(it updates the cache from state-changed events), and Orca drops every event of an object whose
cached state holds DEFUNCT (`orca/event_manager.py:770`) before anything refreshes it.

Patch (`src/adapter.rs`): the adapter remembers the ids it announced defunct, and `add_node`
announces `StateChanged(Defunct, false)` for such an id right after its cache addition. Before
(46053c54a, walk `w7-readd`): 2 rows and the second toast silent. After: all 16 rows and both
toasts spoken; the one "defunct" drop left is a children-changed event for a list that really
was removed at that moment (7c9132b9c had one like it). The set keeps an id that never comes
back. AccessKit lets a node id return, so this belongs upstream.

Defect (orchestrator, Orca 48): headings had no level for Orca (braille "h0", S3 defect 4).
Cause: `src/node.rs` `attributes()` exported no `level`.

Patch (`src/node.rs`): `attributes()` adds `level` for a node with a level, as Chromium and GTK
export it. This closes the Linux heading-level gap the research had accepted. After: the AT-SPI
dump shows `attrs={level:2}` on section headings and Orca's object navigator says
"Offline heading 2".

Note for the app: AccessKit documents `Node::level` as zero-based and this patch exports it unchanged, so the app sets
one-based heading levels. Once upstream exports `level + 1`, the app's levels move to zero-based (found by the upstream
filing).

Defect (#703's follow-on, GNOME Shell 48.7 with libatspi 2.56.2, at af53ccf5a): once libatspi accepted the cache signals
(`accesskit_unix` below), every AT-SPI press of Settings' Reset Now failed, 15 of 15 in D17's trials (`do_action` False,
the arm left standing). Before that fix every one landed. Cause: libatspi keeps each node's interface set from its
`AddAccessible` and nothing else updates it. Reset Now is added while it is disabled, without the Action interface, and
gains Action as it is enabled 500 ms later. The update path in `src/adapter.rs` registers the new D-Bus interface and
tells clients nothing, so libatspi still listed `Accessible, Component`, and `get_action_iface()` was None. While the
cache signals were rejected, libatspi asked the app for the interfaces the first time it needed them, which was after
the button was enabled.

Patch (`src/adapter.rs`): when an updated node's interface set changes, the node's cache addition is emitted again,
after the new interfaces are registered (one ordered queue). libatspi 2.56.2 applies a repeated `AddAccessible` in
place: `add_accessible_from_iter` (`atspi/atspi-misc.c`) overwrites the interfaces, name, role, description and states
and puts the object at its index without duplicating it. An update that keeps the interface set is not announced again
(the test `a_changed_interface_set_is_announced_again_and_other_updates_are_not`, seen failing first and run on the
Linux test machine; macOS's Cargo cannot test this Linux-only dependency). After, at 336c35969: Reset Now lists
`Accessible, Action, Component` once enabled; D17's presses land in 15 of 15 trials on GNOME and 15 of 15 under X11; a
long-lived client's tree, after seven page changes through AT-SPI and over 2,300 events, equals a fresh client's (67
nodes: roles, names, interfaces). Upstream accesskit_atspi_common 0.21.1 has the same gap, so this belongs upstream too.

Defects (#737, #738; PV2's rerun at abc6dff29, GNOME Shell 48.7, Orca 48): closing any sheet or the Welcome made Orca say
"Computers page tab." (or "This Computer page tab.") after the words of where focus landed, 5 of 5 More… sheet closes, 4
of 4 code-sheet closes and the Welcome's close; the AT-SPI log has `object:selection-changed` on the tab list "Sidebar"
right after focus returns (#737). The hosting card's progress words ("Hosting started", a told live region) were said
again on every close of the code sheet on This Computer (4 of 4) and of the More… sheet on Computers (2 of 2) (#738).
Cause: while a sheet or the Welcome is open the window's content is a hidden group (`sheet::mark_hidden`), which the
consumer filters out with everything in it (`FilterResult::ExcludeSubtree`). As the cover closes, the content's children
come back into view: `node_updated` sees their filter go from excluded to included and calls `add_subtree`, and
`add_node` treats each returning node as new. It announces every live node that has a name, and for the selected sidebar
tab it queues `SelectionChanged` on its container, the tab list, which returned in the same update.

Patch (`src/adapter.rs`), one rule: a node that comes back into view is not news.
- When `node_updated` takes a node out of view (`remove_subtree` and `remove_node` on that path), the adapter keeps the
  words (its name) of each live node that leaves, across updates (`out_of_view`, beside `defunct`). When `node_updated`
  brings nodes back (`add_subtree` and `add_node` on that path), a live node is announced only if its words differ from
  those kept as it left; with nothing kept (it was not live, or it was made while out of view) it is announced as before.
  The words go as the node returns, and in `node_removed` whatever its filter result, so a node removed and added again
  is new. A node the consumer adds (`node_added`) is announced as before, and `node_added` runs for every added node
  before any `node_updated`, so a node reached by both is judged by how it entered.
- `emit_selection_changed` skips a container that entered the client's tree in this update (`added_nodes`), as it
  skipped one that left it: a client reads a new container's selection from its cache addition. A selected item added to
  a container that was already there still says the container's selection changed.

Tests (`src/adapter.rs`, run on the Linux test machine; macOS's Cargo cannot test this Linux-only dependency): a live
region hidden and shown again, or moved under hidden content and back out, with its words unchanged, is not announced
again; one whose words changed out of view is announced with the new words; one removed and added again while out of
view, and one made while out of view, are announced as their content returns; a tab list with a selected tab, back in
view or added outright, says no selection change; a selected tab added to a tab list already there does. The first and
the tab-list test failed on the unpatched code (each half of both, the announcement and the `SelectionChanged`); the
other four passed on it too, as they guard what the rule must keep, and three of them fail when every return is kept
silent and one when `node_removed` keeps the words. The proof on Orca is the hardware rerun.

## `vendor/accesskit/accesskit_consumer-0.38.0`: accesskit_consumer 0.38.0 — a heading's words as text (all adapters)

Defect (orchestrator, Orca 48): Orca's object navigator said only "heading" on a heading. Orca
builds a heading's words from its Text interface, never its name; the AT-SPI adapter offers Text
only where `supports_text_ranges` is true, and that (`src/text.rs`) holds only for text inputs
and the Label, Document and Terminal roles with text runs.

Patch (`src/text.rs`): `supports_text_ranges` also holds for `Role::Heading` with text runs; the
spike gives each heading one run of its words (`src/view.rs`, `push_text_run`). After: Linux
headings have `ifaces=Accessible,Component,Text` and their text, and Orca says
"Offline heading 2". On macOS a heading now also answers `AXNumberOfCharacters` and the text
range calls, keeps its level as `AXValue`, and VoiceOver still says "heading level 2, Local"
under VO-Cmd-H, VO-Right and VO-Left. On Windows a heading would offer the Text pattern: not
built or run there.

## `vendor/accesskit/accesskit_unix-0.22.1`: accesskit_unix 0.22.1 — AT-SPI cache signals as one struct argument (Linux)

Defect (PV2 on Orca 48, libatspi 2.56.2): libatspi rejects every Cache signal the interface sends, and its log says
`AT-SPI: AddAccessible with unknown signature (so)(so)(so)iiassusau` and
`AT-SPI: Unknown signature so for RemoveAccessible`.
Cause: `emit_cache_signal` (`src/atspi/bus.rs`) passes the cache item (or the object reference) itself as the signal body.
zbus 5 writes a struct body as its fields, one argument each, so the header signature is `(so)(so)(so)iiassusau` and
`so`, where libatspi wants one struct argument: `((so)(so)(so)iiassusau)` and `(so)`.

Patch (`src/atspi/bus.rs`): `emit_cache_signal` is bound by `zbus::zvariant::Type` (was `DynamicType`) and passes
`&(body,)`, a one-element tuple, so the struct goes out as one argument. This is AccessKit #819 (bffadac), released in
accesskit_unix 0.24.1; this copy backports it because gpui-pre-linux 0.3.11 takes `accesskit_unix = "0.22"`. The copy
goes away when the GPUI snapshot moves to accesskit_unix 0.24.1 or later.

Hands-on (the Linux test machine's headless GNOME Shell 48.7 Wayland session, Orca 48, libatspi 2.56.2; the packaged
interface): every Cache signal of the interface's processes went out as one struct argument. A listener on the AT-SPI
bus saw 1,363 `AddAccessible` and 976 `RemoveAccessible` from the two builds with this patch and without the one above
(af53ccf5a, c34034c14), and 1,553 and 1,419 from the final build (336c35969), with no flattened one (GNOME Shell's own
signals are not counted). Orca and every Python libatspi client of the run logged no `unknown signature` warning; in
PV2, on the build before, Orca's log had 932. Accepting the signals exposed the interface-set gap above
(`accesskit_atspi_common`), which ships with this patch.

## `vendor/accesskit/accesskit_windows-0.34.0`: accesskit_windows 0.34.0 — a heading's level for Narrator (Windows)

Defect (orchestrator, Narrator on Windows 11): scan-mode H said "No next heading" for every
heading in the spike. Cause: the adapter exposes a heading only as the Text control type
(`src/node.rs`, `control_type`) with AriaRole "heading" and the level as `level=N` in
AriaProperties, and never answers `UIA_HeadingLevelPropertyId`, which Narrator's heading
navigation reads.

Second defect, seen once the first was fixed: Narrator said "Computers, heading level 1, at
level 2". `level` writes `Node::level()` + 1 into `UIA_LevelPropertyId`, the tree-item level,
for every node, and AccessKit keeps a heading's level in the same field. The patch's `level`
returns nothing for a heading.

Patch (`src/node.rs`, `src/util.rs`): the property table answers `UIA_HeadingLevelPropertyId`
(`heading_level`): `HeadingLevel1` + (level − 1) for a `Role::Heading` node whose level is 1 to
9, `HeadingLevel_None` otherwise; `util.rs` gives `UIA_HEADINGLEVEL_ID` its conversion to a
`Variant`. The vendored `Cargo.toml` loses the crate's `hello_world` example and its
dev-dependencies (their files are not copied). An upstream candidate, not filed. Written on
the Mac, where this crate cannot be built (Windows only): not compiled or run until the
coordinator builds it on the PC.

Third defect (#688, NVDA 2026.3.1): every focused heading was spoken twice, its Name and then its Value
(`['Sign in to RDX', 'Sign in to RDX']`). Cause: the interface hangs a `Role::TextRun` child under each heading
and D11 (`accesskit_consumer`) makes a heading support text ranges, so `Node::has_value()` is true for it and
`is_value_pattern_supported` (`src/node.rs`) offered UIA ValuePattern with the heading's text as its value.
Patch (D18, `src/node.rs`): `is_value_pattern_supported` returns false for a `Role::Heading` node with no
explicit value (`data().value()` is none); a heading that carries a value keeps ValuePattern. TextPattern is
unchanged (`supports_text_ranges`), so the text stays reachable. AT-SPI, macOS and the interface's text runs are
untouched. The crate's own UIA tests (`src/tests/`) need a desktop window and dev-dependencies the copy drops,
so no test runs here; the NVDA run on hardware is the proof.

Fourth defect (#738, by reading the code, as for `accesskit_macos` above): `node_updated` raises
`UIA_LiveRegionChangedEventId` for a named live node whose filter result went from excluded to included
(`old_node_was_filtered_out`), whatever its name, so a live region that is a direct child of the content a sheet hid
would be announced again as the sheet closes. Patch (`src/adapter.rs`, `src/context.rs`, `src/util.rs`; `RDX patch (#738)`):
when `node_updated` sees a live node leave view, the context keeps its name; when it returns, the event is raised only
if its name differs from that, and as before where nothing was kept. The name goes as the node returns and in
`node_removed`. `WideString::to_vec` keeps a name past its buffer. The dialog events, the selection events and
everything else on those paths are unchanged. No test runs here (see above); it was checked with clippy on the PC, and
no screen reader has been run on it.

## `vendor/gpui/gpui-pre-apple-0.3.11`: gpui-pre-apple 0.3.11 — the shader library names the build's Cargo target

Defect (packaging, `scripts/app/bundle.py --component interface`): the packaged interface held 35 copies of the build
account's home folder, all from the Metal shader library, which `build.rs` (`compile_metal_shaders`) builds in OUT_DIR
and `src/metal_renderer.rs` compiles into the binary with `include_bytes!`. OUT_DIR is in the Cargo target, under the
home folder. `xcrun metal` recorded it in the library's debug information (`-gline-tables-only`), and `xcrun metallib`
always records its own working directory and command line, which were OUT_DIR and paths in it. Rust's
`--remap-path-prefix` and the C compilers' `-ffile-prefix-map` from the build environment never reach these two tools.

Patch (`build.rs`): the compile adds `-ffile-prefix-map=<OUT_DIR>=/gpui-shaders` (for OUT_DIR as given and, when it
differs, canonicalised) and `-fdebug-compilation-dir=/gpui-shaders`, keeping `-gline-tables-only` and `-MO`. The link
(`link_metallib`) runs in a new directory under the system's temporary folder (`std::env::temp_dir()`, made with mode
0700 and never reused), on the relative names `shaders.air` and `shaders.metallib`, and the library is copied back to
OUT_DIR; the directory is removed whether the link succeeded or not. After: no home folder or checkout path in the
packaged executable. The linker still records that temporary directory's name, which names no account. No new
dependency. Built and checked on macOS only; the iOS targets share the code and were not built.

## Not patched

- Orca has no heading navigation (H) outside its web script; its object navigator reaches
  headings.

## Changes that are not patches

These differences between the copies and their published crates are not accessibility patches:

- `vendor/gpui/gpui-pre-0.3.11`: the author's mail address is removed from `authors` in `Cargo.toml` and
  `Cargo.toml.orig` (the name stays), with an `# RDX:` comment beside it, and the two example images
  `examples/image/black-cat-typing.gif` and `examples/image/exif-orientation-rotate-180.jpg` are deleted. Both are for
  the repository's privacy check, which refuses a non-noreply mail address and an unreviewed binary file. Examples of a
  dependency are never built, and nothing else in the crate changed.
- `vendor/accesskit/accesskit_windows-0.34.0`: no `.cargo_vcs_info.json` and no `examples/hello_world.rs`, as phase 0
  left it (see the section above for its `Cargo.toml`).
