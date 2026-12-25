# Remote input control

Remote keyboard and pointer delivery is integrated into development video sessions but still awaits real delivery verification. The session authenticates the Tailscale peer and binds its SDP to the encrypted WebRTC connection. The viewer sends input through an ordered reliable data channel. The installed permission probe separately posts a fixed string to its own test process; that probe does not establish remote input delivery.

## Input ownership

The native host's main thread owns input delivery, pressed keys, and pressed mouse buttons. The media thread moves bounded protocol messages between the data channel and that owner. It must not call native input APIs or delay an input timeout behind media work. Input freshness is checked immediately before delivery, after any queue wait.

Keys use physical USB keyboard usages. The viewer maps `KeyboardEvent.code`, which identifies physical placement, rather than treating a character as a hardware key. Host keyboard layout then determines the resulting character. Every modifier reaches the host as the key it is: Control as Control, Alt as Alt (Option on a Mac), and Command, Windows or Super (HID GUI) as the host's own, so Control-C stays Control-C in a terminal. Control and Command (HID GUI) can be made to trade places whenever a Mac and a Windows or Linux machine are on opposite sides, and only by a person's choice: with the swap on, a Windows or Linux viewer's Ctrl presses Command on a Mac host and its Windows or Super key presses Control, and a Mac viewer's Command presses Control on a Windows or Linux host and its Control presses the Windows or Super key. Windows and Linux already share Control shortcuts, so they never swap with each other. Tailscale sessions take the host platform from the peer's self-reported whois `Hostinfo.OS`. LAN sessions take it from the host's build target, reported in its desktop acceptance (see [LAN pairing](lan-pairing.md)). The platform only chooses where the swap is offered and never affects authorization. A Windows or Linux viewer treats an unreported host as a Mac, so an older Windows or Linux host over LAN is offered the swap until it is upgraded. A Mac viewer keeps physical modifiers for an unreported host.

The swap is a viewer preference, off by default. The toolbar toggle appears only where the swap applies, and the choice is remembered under `rdx.modifierSwap.v3`. The viewer ignores the earlier keys, so an "on" saved while the swap defaulted on no longer applies; the RDX app likewise saves it as `control_command_swap` and passes over the earlier `modifier_swap`. Each key release repeats the usage its press sent, even after the toggle changes. On a Windows viewer, a swapped left Control is held back until the next input shows it was not the synthetic Control of AltGr. Local chords such as Ctrl+Alt+Shift+Escape and the toolbar shortcut use the physical modifiers. Text composition and input methods require separate handling before broad keyboard support can be claimed. See [W3C keyboard code values](https://www.w3.org/TR/uievents-code/).

The viewer shows its own pointer over the video by default (**Mouse: Local**), so pointer motion appears at display refresh rather than after a capture, encode, and network round trip. Moves and clicks are still sent as below. A cursor-aware host (macOS or Windows, detected through the `a=x-rdx-cursor:1` offer marker) then stops drawing its pointer into the video and sends the current pointer image so the local pointer takes its shape. **Mouse: Remote** hides the local pointer over the image and shows the host's. Windows captures contain no pointer, so the Windows host composites it in Remote mode, and for viewers that never chose a mode. The message format is documented in `crates/rdx-input/src/cursor.rs`.

Pointer coordinates are normalized within the displayed video image. Letterbox margins and the toolbar do not represent remote desktop positions. The host maps coordinates into the global bounds of the display selected by capture, in Quartz points. It must reject changed display geometry rather than redirect an event to the current main display.

## Freshness and held input

An event stream preserves key presses, releases, clicks, and wheel movement. Periodic held-key snapshots can lose a complete tap between samples, so they are not the input transport. The viewer may coalesce pointer movement before sending it (see [Input latency](#input-latency)). It must preserve event order around clicks and key transitions.

The host issues grants with an epoch, a lease token, and a fixed monotonic expiry. The viewer stamps each input when the user creates it. Heartbeats may keep held input alive only within the grant's original expiry. Receiving a delayed packet cannot renew that expiry.

Expiry, focus loss, permission failure, display changes, and disconnection release held inputs and revoke the old epoch. Resuming requires a fresh grant and a neutral reset. A reconnect must not reconstruct keys from the viewer's old pressed set or replay a buffered click. Failed native releases leave cleanup uncertain and must not be described as successful shutdown.

On the Windows host, expiry does not stop the input worker: it releases what the lease held, ends the epoch and goes on, so a later grant is accepted. This holds for WebRTC sessions as well as Direct ones. A Direct session also ends the lease at every attempt end (`PublicInputWorker::revoke_lease()`, which takes no epoch): every held key and button is released before it returns, a new epoch starts at once, and a packet handed on under the ended lease is never applied, whenever the worker comes to it. A release that Windows refuses (an elevated window in front) still returns Ok; that key or button stays down until a later lease presses and releases it, or until the worker ends and posts its release again. A change of the captured display ends the lease too, and positions wait for a key frame of the new picture ([Direct media](direct.md#21-windows-hosts-on-version-2), §21.6).

## Input latency

The viewer sends remote pointer moves from `pointerrawupdate` where the page supports it. Chromium offers it only in secure contexts, and the viewer's `file://` page is one. `pointermove` is aligned to animation frames and would hold a move for up to two frames, so it then only tracks whether the pointer is over the image. A move is sent at once if at least 16 ms have passed since the previous move packet. Otherwise only the newest move waits for that boundary. Buttons, keys, and wheel events send a waiting move first. A periodic heartbeat is skipped while a move waits, because the move renews the lease.

Unless the [Direct media input lane](#direct-media-input-lane) carries it, all input rides the ordered reliable `rdx-control` SCTP channel. In the pinned libwebrtc, a lost packet is resent after the retransmission timeout, at least 400 ms, unless three later packets arrive and trigger fast retransmit. Every later input waits behind the lost one. After any input other than a heartbeat, the viewer therefore sends up to three heartbeats, each after 32 ms without any send, while the lease is active and fresh. Another input restarts the sequence, so a stream with gaps under 32 ms adds none. Heartbeats are valid for every host version.

The move interval and the heartbeat quiet period bound what a lost packet releases at once. The macOS and Linux hosts end the session when more than 32 control packets queue before their input loop drains them. The Windows host's native event queue holds 64. Moves plus trailing heartbeats stay at or under one packet per 16 ms, so a 400 ms retransmission hold releases at most 26 of them plus two periodic heartbeats, whatever the mouse or display rate. Each key, button, or wheel packet can bring one waiting move forward with it. Wheel events are sent one per DOM event, so a fast trackpad scroll held for 400 ms can still exceed the queue. So can any hold longer than 400 ms, such as a second retransmission timeout, at any move rate.

## Direct media input lane

Development builds with RDX Direct media ([Direct media](direct.md) §10) can move input off SCTP onto a `dm` lane: the same RDXI packets, with the same epoch, lease token and sequence, carried by the main process's Direct media endpoint over the encrypted UDP path. It has no head-of-line blocking, so the viewer sends pointer moves every 2 ms there and no trailing heartbeats. SCTP keeps its 16 ms coalescing and trailing heartbeats. Grants, cursor messages, viewport hints and the Direct media control messages stay on `rdx-control`. The renderer posts each packet to the main process as `dm_input` without a class flag; the endpoint derives the class from the message type.

The host's `Controller` ignores any sequence at or below the last one it applied, and sequences restart with each lease, so a lease never spans two lanes. The input controller switches lanes through a fence:

- A fence revoke sends Release on SCTP, which orders it after every earlier SCTP packet, and waits for the next grant with a new epoch. Unlike a user release it keeps focus, so no click is needed. That grant's Reset goes out on the new lane. Without a lease that sent Reset the lane switches at once.
- `sctp` to `dm` happens after the endpoint reports INPUT ready, and only while no key or button is held; the check repeats at each release.
- `dm` to `sctp` happens at once when INPUT fails or is fenced, when the attempt fails or stops, and when the host turns the lane off. The main process posts the endpoint's DM_STATE before the state change it caused, and the renderer sends relayed DM bytes on receipt, so the DM_STATE reaches the host before the Release. When `input()` refuses a packet, main first sends any DM_STATE the endpoint queued, then reports the lane failed.
- Events created during a fence wait in a queue of at most 32 events. It is discarded when no grant arrives within 500 ms or focus is lost. On overflow it keeps only the releases of keys and buttons that were held when the fence began (the replay may press them again), or that are about to be pressed in the new lease, so a press is never sent without its release.
- After `dm` to `sctp`, the endpoint knows from the host's DM_HOST_STATE which held items the host never forwarded. The main process reports them in order, followed by any packets it refused. A packet the renderer sent before it heard of the fence can reach main after that report; main refuses it and reports it in a further `dm_input_state` fenced and `dm_input_unacked` pair, which the controller adds to the replay while the replay is still unsent. After the new lease's Reset, the controller decodes them back to their events and sends them before the fence queue. It recovers each key's DOM code from a log of the reliable `dm` packets it sent, by sequence. When the host's report has not arrived 500 ms after the new grant, the items are dropped rather than replayed blindly, because a repeated key press is worse than a lost one.
- In a new lease a key or button goes up only when its down was sent in that lease, live or replayed. The Release already released everything the host held under the old lease.
- The report can end before a press's release: the endpoint may hold up to 80 items, but main and both addons report at most the oldest 64. So a replayed press is kept only when its release is among the items, or its key or button was still held when the fence began and its live release follows. Otherwise the press would stay held in the new lease, whose heartbeats keep it from expiring.
- The replay and the queue go out at most 16 packets per 16 ms. That keeps a switch made while typing well under the 32 queued SCTP packets at which hosts end the session.

The host's input mailbox tags each entry with its lane. SCTP entries keep the 32-entry session limit. `dm` entries have their own limit of 24: at that limit the lane pushes back and stops acknowledging instead of ending the session. Only `dm` entries coalesce: a Move replaces a Move or Heartbeat at the tail, and a Heartbeat behind one of those is dropped. The main thread drains both lanes in arrival order.

## Display switching

A `direct` session that settled `displays` can show another display of the host ([session signaling](session-signaling.md) lists the three messages; the design is `docs/superpowers/specs/2026-10-09-display-switch-design.md`). Input is off from the moment the host leaves the old display until the viewer shows the new one, so no click or key lands on a display the person is not looking at. The host closes this window, not the viewer:

- Before capture is re-pointed the host ends the input lease as it does when an attempt ends: every held key and button is released on the old display, a new epoch starts, and anything stamped under the old epoch is ignored. On a Mac this is the Direct attempt's end and `revoke_ended_leases`; on Windows it is the input pump's revocation ([Direct](direct.md) §21.6). A release is the one action the Mac's native sink still takes against a geometry that no longer matches.
- The host sends no grant until the viewer's DISPLAY_READY names the current `picture_gen`. The loop in `direct_session.rs` is shared by both hosts, so the hold is written once. Without a grant the viewer sends nothing. A DISPLAY_READY for any other `picture_gen` is ignored.
- The viewer sends DISPLAY_READY once it has shown a frame at or after the state's `layout_gen`: at the presenter's `presented` report, 50 ms after `decoded` when no presented time came, or at `decoded` while its layer is hidden. The core releases what the person holds when it asks for a switch, holds its endpoint's key-frame wait and sends at most four choices a second. A choice the host has not answered within 3 s is given up as "The host could not show that display."
- A picture of no display (every display gone) is sent no DISPLAY_READY, since there is no frame to answer for. The host goes on holding input until a later picture, and the last picture stays.
- On a Mac the session keeps its one `Controller`, so epochs only rise; `MainInput` holds input instead of ending the session while the switch rebinds the sink to the new display's geometry. A session that did not settle `displays` is unchanged: a display that changes under it still fails the event as `input_display_changed` and ends the session, and the rule above (reject changed geometry rather than redirect) holds.
- A Windows host also keeps its positional gate: with a grant in hand, moves, presses and wheel steps still wait for a key frame of the new picture captured since the switch; keys and releases pass. While the desktop is locked or on the secure desktop the host begins no switch, and a select is answered "capture failed" (result 2) at once, so no input is held for a switch that could not show.
- A viewer that sends DISPLAY_READY early can only misplace its own clicks: a device let into a session may send input anyway. A hostile viewer can switch displays at most twice a second (the host applies one switch per 500 ms, the newest request winning).

The Mac pieces ran on hardware only against a virtual display (a held key across a switch, the menu, pill and chord paths, and a select back to the main display were not run); the Windows pieces were tested over stand-ins and run on no hardware. See [macOS host](macos-host.md#display-switching) and [Direct](direct.md#2115-display-switching-windows).

## Viewport hints

The viewer marks every offer it sends with the session-level line `a=x-rdx-viewport:1`, like the cursor marker. A host that sizes its capture to the viewer answers with the same line. The viewer sends VIEWPORT only after `setRemoteDescription` has succeeded for a first answer carrying that exact line. The message gives the video's content box times `devicePixelRatio`, rounded, in device pixels. The viewer sends it once the channel is open, then after each change that stays unchanged for 250 ms, at most four messages a second. It skips while the element has no size or the send buffer is past 16 KiB. Window resizes and device pixel ratio changes both count as changes, and a new peer or data channel sends the current size again. View-only sessions send hints too.

Hosts without the capability (Windows, Linux, older macOS) never answer with the line, so they never receive VIEWPORT. They would treat it as malformed input and end the session. A viewport hint never changes input geometry. The message format and host rules are in `crates/rdx-input/src/viewport.rs`.

## Video playout

The viewer starts Chromium with the WebRTC field trial `WebRTC-ForcePlayoutDelay/min_ms:0,max_ms:33/WebRTC-ZeroPlayoutDelay/min_pacing:0ms/`. The video receiver then renders each frame as soon as it is decoded instead of holding it in the jitter buffer, with at most two decoded frames queued and no decode pacing; the two-frame queue affects continuous motion only. The trial covers hosts that do not stamp a playout delay themselves. Older macOS hosts put audio in the same sync group as video, so audio and video synchronization can still hold frames back.

## Integration boundaries

The input controller parses bounded bytes into typed commands and drives a synchronous platform sink. Tests can exercise this external sink boundary without requesting OS permissions. Those tests establish ordering and state transitions, not actual keyboard delivery.

macOS checks Accessibility and event-posting permission through supported APIs without prompting during a session, before every posted event, including the releases posted at cleanup: a revoked permission fails the event and ends input, and a held key or button whose release could not be posted leaves cleanup uncertain. Every event also re-checks the selected display's geometry (its revision, then whether it is online and its bounds, pixel size and rotation are unchanged). Together these cost about 0.05 ms per event at p50 (see [the macOS host](macos-host.md#session-latency)); querying the display only after a reconfiguration was measured and not adopted, so each event is checked against the display as it is then. The platform adapter uses a private event source and explicit modifier state. Event posting has no delivery acknowledgment. Only observation in the intended test application can prove receipt. See [Apple CGEventPost](https://developer.apple.com/documentation/coregraphics/cgevent/post(tap:)).

The media wrapper permits one outstanding native operation. Control-message sends participate in that bookkeeping so their completions cannot consume an SDP or ICE operation. Native overflow, channel closure, and signaling failure revoke input. Signaling sends may wait ten seconds, so a separate main-thread timer checks input deadlines. The native video peer requires the `rdx-control` label and ordered reliable delivery.

The inbound mailbox holds at most 32 messages of 38 bytes. The outbound mailbox retains only the latest 24-byte grant. A controller starts after capture supplies valid display geometry, the peer and channel connect, and permission preflight passes. Missing input permission leaves video read-only. Each controller starts with an OS-generated random epoch. Channel loss closes input for that development session; automatic recovery is not implemented.

The viewer requires a first displayed frame, a fresh grant, and explicit focus on the video. Click the video or reach it with Tab to control. Escape goes to the remote desktop. Ctrl+Alt+Shift+Escape releases control. Focus loss, hidden windows, expired grants, channel closure, and send-buffer pressure release local held state. The viewer sends heartbeats every 250 milliseconds, plus trailing heartbeats after input (see [Input latency](#input-latency)), and limits its data-channel buffer to 16 KiB.

An unchanged image does not expire input readiness. Fresh host grants establish control-path liveness after the first image; they do not establish that video is current. Media-only stalls need separate reporting. Frame silence alone cannot distinguish a capture failure from an unchanged desktop.

## Verification gates

Require cross-language wire fixtures, malformed-message rejection, duplicate and reordered sequences, stale grants, heartbeat expiry, sink failure, held-modifier teardown, and a ten-second outage. Then verify real keyboard and pointer behavior through the installed host and viewer using a disposable synthetic target. Serialize both Macs' desktop tests. Input is not complete until the actual target receives expected events and no key or button remains held after interruption.

## Wire format

`crates/rdx-input` owns the portable controller, the Rust decoder and the viewer's encoder and grant decoder (`crates/rdx-input/src/viewer.rs`). Both sides' tests consume `fixtures/input-wire.json`, which the retired Electron viewer's TypeScript encoder also read. All integers are big endian. Each message begins with ASCII `RDXI`, version byte 1, and a kind byte.

Client messages append nonzero 64-bit epoch, lease-token, and sequence values. Their header is 30 bytes. Sequence increases within an epoch. Exact body lengths are required, with a maximum total of 38 bytes.

| Kind | Body |
| --- | --- |
| 1 Reset | Empty |
| 2 Heartbeat | Empty |
| 3 Release | Empty |
| 4 Move | x and y as unsigned 16-bit values |
| 5 Button | Button byte, edge byte, x and y as unsigned 16-bit values |
| 6 Key | USB keyboard usage as unsigned 16-bit value, transition byte |
| 7 Wheel | x and y as unsigned 16-bit values, horizontal and vertical signed 16-bit deltas |

Button IDs are primary 0, secondary 1, and middle 2. Button edges are up 0 and down 1. Key transitions are up 0, down 1, and repeat 2. Accepted keyboard usages are 0x04 through 0x73 and 0xe0 through 0xe7. The platform adapter can still report an accepted usage unsupported. Wheel deltas use pixels, positive right and down, bounded to 4096 in either direction per message.

Host kind 128 is a 24-byte grant. Its body contains epoch and token as unsigned 64-bit values, then a 16-bit lifetime of 1500 milliseconds. The controller issues grants every 250 milliseconds and expires held input after at most 1000 milliseconds without accepted activity. These initial timing choices still require poor-network UX measurement. The viewer uses `bigint` so identifiers above JavaScript's exact numeric range survive unchanged.


## Current implementation limits

The portable controller and both wire codecs pass their shared fixtures and state tests. The macOS adapter passes strict syntax checks on arm64 and x86_64. It implements event construction, explicit permission preflight, selected-display validation, and a release path that can use the last posted point after geometry changes. No test has yet proved that this adapter delivered an event to an application.

The renderer and host media loop now call these components. Four host mailbox tests and the viewer controller tests supplement the portable controller tests. These checks cover queues, focus, grants, movement ordering, and cleanup state without posting native events. Single-click mouse events are implemented in the adapter. Multi-click counting, Caps Lock semantics, text composition, additional keyboard mappings, and real scroll-direction checks remain required. The Windows host injects input with `SendInput` into the shared primary display, mapping USB usages to set-1 scan codes; a key without a single scan code is skipped rather than ending the session. The Linux sink is the experimental X11 worker. This integration does not yet establish a verified remote-control session on Windows or Linux.
