# Desktop video path

> **Issue 402 removed the hosts' WebRTC sessions.** A host serves only RDX Direct version 2 sessions ([`docs/direct.md`](direct.md) §19), so the WebRTC video path below, the `rdx-host development-session connect|listen` commands and the `dm_host_bench` example no longer run in any host; this guide stays as their record.

The host captures inside its installed native application bundle and sends frames through libwebrtc. The Electron viewer that displayed the received track has been retired, and no viewer in this repository now receives a WebRTC session: the RDX app takes `direct` sessions only. The host side stays. Rust retains session authorization. Passages about the viewer, its signaling companion and its Chromium video describe that retired viewer. This document describes the selected design; the verification map records which parts have run.

## Ownership

The capture controller validates complete ScreenCaptureKit samples and publishes owned BGRA frames to a one-slot mailbox. Publishing replaces an older waiting frame. The peer owner handles authenticated signaling and takes the newest frame between native events. Capture callbacks never call the peer.

A peer configured to send video owns its source and track before SDP negotiation begins. Its frame API borrows BGRA bytes only for the call. Native code validates dimensions, row stride, storage length, and monotonic capture time, then converts to an owned I420 buffer. The source identifies the track as screen content. Adaptation can drop a frame or change its dimensions before delivery to the encoder.

```mermaid
flowchart LR
    S[Installed host capture] --> M[Newest owned frame]
    M --> P[Rust peer owner]
    P --> V[Native source and encoder]
    V -->|Encrypted WebRTC media| E[Electron video element]
    A[Authenticated Rust signaling] --> P
    A --> B[Viewer signaling companion]
    B -->|Bounded SDP and ICE| E
```

The viewer's main process starts one Rust companion for the command's target. The companion verifies the actual Tailscale socket peer before forwarding signaling. A sandboxed renderer receives bounded signaling through a narrow preload API and creates a receive-only video transceiver. Decoded pixels stay in Chromium and never cross JSON or IPC.

The viewer opens directly into connection status and then video. Its session controls are audio mute and volume, clipboard send and receive, the modifier swap, the mouse mode, fullscreen and disconnect. A connected transport cannot establish that a frame was displayed; the viewer observes actual video-frame presentation.

## Shutdown

Session shutdown closes frame publication first. Capture stop and output removal must acknowledge that callbacks have stopped before their context is released. A cleanup timeout cannot justify releasing live callback state. The peer can close independently because the capture producer holds no peer reference.

Native frame submission is synchronous at the RDX boundary. There is no RDX queue of posted frame tasks to drain. Peer closure releases the source after closing the connection. libwebrtc's downstream buffering still requires measurement; a one-frame ingress limit does not prove a bound on capture-to-display delay.

## Frame delivery cadence

The macOS host sizes capture for 60 frames per second (`RDX_CAPTURE_FRAME_RATE` in `video_session.m`) at native Retina pixels up to 3840 on the long edge; `desktop_capture_size.h` keeps 3456×2234 and 3840×2400 whole at 60 fps within the H.264 level 6.2 limits (`capture_level.h`) and shrinks only displays above 3840 a side. ScreenCaptureKit samples at that rate, except on a display whose refresh reaches 120 Hz (`NSScreen.maximumFramesPerSecond`): there it samples at its refresh, up to the media library's frame-rate limit beside a WebRTC peer and up to 240 (`RDX_CAPTURE_MAX_FPS`) in a session without one (`rdx_capture_frame_rate` in `capture_rate.h`). The libraries report 120; libraries that do not report a limit count as 60, so WebRTC sessions keep that rate until the library encodes faster. A session without a WebRTC peer has no library to wait for: its Direct encoder holds a picture too large for the H.264 level at the sampling rate to the rate the level allows (`docs/direct.md` §8.1). The level fit stays at 60 fps whatever the sampling rate, because fitting at 120 would shrink large captures. Development hosts can turn fast sampling off per session with `defaults write dev.panicisreal.rdx.host.development RDXCaptureHighRate -bool false`; release hosts ignore the default.

When the host samples above 60 fps, the sender holds captures larger than 1.6 megapixels (`HIGH_RATE_MAX_PIXELS` in `capture_pacing.rs`) to 60 fps. The host reports its sampling rate to the sender (`rdx_video_capture_rate`) after choosing it and before capture begins; until then, and whenever it samples at 60, nothing is held, so hosts without 120 Hz displays are unchanged. Smaller captures are never held: sampling never exceeds the library's rate, so a cap at that rate could only turn delivery jitter into holds. A capture that comes too soon stays in the host's newest-frame mailbox, where newer captures replace it, and is taken at its release time, so the newest one wins. Releases follow a one-frame token bucket, `max(previous release + interval, take)`, rather than the time of the last take: a capture delivered up to one interval late delays none after it, where counting from the take would add its lateness to every later capture until motion stopped. Lateness beyond one interval carries only the excess, until the next quiet interval. In exchange, a run of large-capture motion may send its first two captures at the sampling rate. A capture after a quiet interval is never held.

ScreenCaptureKit delivers nothing while the screen is still, so the sender repeats the latest frame to let the encoder sharpen it. The first repeat comes 100 ms after a capture, which covers frames the encoder drops without telling the sender (VideoToolbox admission, libwebrtc's frame dropper, and the QP cap). Later repeats follow every 200 ms for five seconds, then once a second.

Every submission passes libwebrtc's frame-rate limiter (`FramerateController::ShouldDropFrame`, fed microsecond stamps times 1000 and an integer rate), which drops a frame stamped before its next slot. Captures carry ScreenCaptureKit presentation stamps, which lag delivery, and repeats carry stamps derived from elapsed time, so a capture landing just after a repeat used to be stamped into the repeat's slot and dropped. The sender therefore floors every stamp (captures, repeats and retries) one limiter interval after the previous one (`IdleRefresh` in `idle_refresh.rs`). The interval is libwebrtc's own: whole nanoseconds, truncated, 16,666,666 ns at 60 fps and 8,333,333 ns at 120. The floor is kept in nanoseconds and advances by exactly that interval from each stamp before the stamp is rounded up to whole microseconds; a later real stamp re-anchors it. Two invariants follow, and the tests prove them against a port of the limiter:

- While the limiter runs at the library's rate, it drops no floored frame: after keeping a frame stamped `s`, its next slot is at most `s` plus one interval, and the floor never stamps below that. This covers a capture 0.5-16 ms after a repeat, and ten seconds of continuous capture with ±2 ms stamp jitter at 60 fps into a 60 or 120 fps limiter and at 120 into 120.
- Stamps never run ahead of their real time by more than one interval, and continuous capture at the limiter rate does not drift: rounding adds under 1 µs per stamp without accumulating, where a plain 8334 µs floor would creep 0.08 ms ahead per second at 120 fps.

Both assume submissions come no faster than the limiter's rate, which the sampling rate and the capture cap guarantee on macOS. Should they come faster, the floor would push stamps ever further ahead, so it never stamps more than two intervals ahead of the real timeline (the latest capture stamp advanced by wall time, which floored stamps never feed); such frames may then be dropped and retried as before.

The source can still refuse a frame: under congestion `MAINTAIN_RESOLUTION` can lower the adapter's rate below the floor's. When the source returns `Dropped` for a capture, a repeat, or a retry, the sender re-submits the retained frame 20 ms later. It retries a frame at most ten times and then falls back to the repeat cadence. A newer capture cancels any pending retry. Retries are cheap because the adapter drops them before pixel conversion. Timestamps stay strictly increasing. `VideoSenderStatus` reports retry attempts, accepted retries and floored stamps, and a successful development session reports them in its `development_video_timing` record on stderr.

## Sender wake

By default the sender polls: it handles native events, captures and control messages, then waits up to 2 ms for signaling. Each capture and each viewer input therefore waited up to one poll interval (in practice up to about 3 ms, since tokio timers tick in milliseconds), and an idle loop woke about 300 times a second.

A host opts into event-driven waiting with `VideoSender::event_wake`. When the media library also provides an event descriptor (`rdx_media_event_fd`, readable exactly while events wait for `rdx_media_poll`), the loop sleeps until the first of native readiness (a tokio `AsyncFd`, readiness only, never read and cleared only after the queue is drained), a producer's wake, signaling, or its next deadline: the audio cadence, the next repeat or retry, link feedback every 100 ms, the startup, shutdown and restart-grace deadlines, and a held capture's release. It never sleeps longer than 100 ms, and it waits at most 2 ms while a signaling or clipboard write, a clipboard operation, or a budget-paced cursor transfer is pending, since nothing signals their progress. After draining 16 native events it loops again without waiting. The descriptor is deregistered before the peer closes it.

Every producer the loop polls must then wake it: the macOS host wakes it on each capture, on the first queued audio block, on stop, on input grants and on new cursor shapes. Without a descriptor (older libraries, Windows, Linux) the loop keeps its 2 ms wait; an opted-in host's producers still end that wait early. Windows and Linux hosts do not opt in and behave as before.

The optional exports (`rdx_media_video_max_framerate`, `rdx_media_event_fd`, `rdx_media_video_encode_sample`) are never declared in Rust's `extern` block, so every existing library keeps linking. They are resolved once at run time from the image that provides `rdx_media_abi_version`: `dladdr` on that function, `dlopen` of its file with `RTLD_NOLOAD`, `dlsym`, and a check that each symbol lies in the same image. The global namespace (`RTLD_DEFAULT`) is never searched, so another loaded image cannot interpose them. Windows treats them as absent.

`crates/rdx-media/examples/sender_wake_bench.rs` measures this at component level: a desktop-sender peer and a viewer peer over loopback in one process, a producer thread publishing BGRA frames at random 200-600 ms gaps with bursts at the host's fastest capture rate (120 fps, or the library's rate when lower), and viewer data-channel messages at random times. `--frame 2560x1440` publishes large captures, which the bench's pacing holds to 60 fps when its bursts come faster. It reports publish-to-submit and message-to-receive latency, active and idle wake rates, limiter drops and retries, and how many published captures were taken, for `--mode poll` (the 2 ms wait), `wake` (producer wakes without a descriptor) and `event` (a library with a descriptor). Authenticated signaling is replaced by plain sleeps because `Session` has no in-process constructor, and the sender offers because only an offering sender creates its own data channel.

## Viewer-sized capture

A Retina host display has several times the pixels a viewer window shows, and the viewer's `object-fit: contain` scaling throws the rest away. The macOS host can instead capture and encode at the viewer's displayed size, which cuts encode, copy, pacing, and decode time and gives the viewer one pixel per displayed pixel. ScreenCaptureKit scales on the GPU.

The viewer offers the capability with the session-level line `a=x-rdx-viewport:1`. A host that implements it and saw the line in the viewer's first offer adds the same line to every answer it sends, including ICE-restart answers; its local description stays as libwebrtc made it. Windows, Linux, and older macOS hosts never add it. Only after applying such an answer does the viewer send the 10-byte `VIEWPORT` control message with its display area in device pixels (see `crates/rdx-input/src/viewport.rs` for the wire format and the viewer's send rate). A host that advertised the capability consumes these packets before cursor and input packets; a malformed one ends the session. Without negotiation the bytes reach the input decoder, which also ends the session, so a viewer never sends them un-negotiated.

The host fits the display's native pixels into the requested box without upscaling, at even dimensions within the H.264 level limits, and never below a 960-pixel long edge (or the display's own long edge if smaller), whatever the box's aspect ratio (`rdx_capture_size_for_viewport`). `0 x 0` returns to native size. The first request applies at once; later ones apply after 300 ms without change and at least 500 ms after the previous change, because each change costs a keyframe. One ScreenCaptureKit configuration update runs at a time, merged with cursor-visibility changes, and an unchanged fitted size does nothing. A viewport never changes input geometry: the display, point bounds, pixel size, rotation, and revision stay the same, so input keeps mapping normalized coordinates. The first capture at the new size replaces the retained frame; idle repeats may briefly carry the old size.

On a 3456×2234 display, a 1236×800 window on a 1080p viewer captures 1236×798 instead of 3456×2234, a 1920×1080 area captures 1670×1080, a 2560×1440 area 2226×1440, and a full-screen Retina viewer stays at native size. `desktop_capture_size_test.c` prints these fits, and `capture_viewport_test.m` (run by `scripts/test_input_target.py`) checks that resizing keeps the geometry and its revision.

## Direct media on the macOS host

Development hosts can also send video over RDX Direct (`docs/direct.md`): their own VideoToolbox encoder, fed straight from ScreenCaptureKit's IOSurface buffers, sends encrypted frames over RDX's UDP path to the viewer's native presenter. WebRTC video stays negotiated and resumes on any failure.

- **Capability.** A host that could answer (a development build, the `RDXDirectMedia` preference not false, and a hardware H.264 encoder session available) installs capture's pixel callback before capture begins, because capture starts at authentication, before the viewer's offer says whether it wants Direct media. It creates the per-session host controller and the Direct encoder, gated by the controller's admission, before capture starts. The sender echoes `a=x-rdx-direct-media:1` in every answer when the viewer's first offer carried it and the controller exists. A viewer that did not offer releases the encoder at once.
- **Capture feed.** Until an attempt starts, the pixel callback only hands each sample to the stopped encoder, which keeps it as the newest buffer, and lets the frame callback copy it for WebRTC as before. The encoder encodes only when the controller's admission gate is open; a capture that cannot start replaces the pending one. Encoded access units go from VideoToolbox's thread straight to the controller.
- **Pause and resume.** The controller pauses WebRTC video only after the viewer's DM_STATE presenting and an authenticated FEEDBACK saying it presents. Paused, the pixel callback stops the frame callback's BGRA copy and the sender takes no captures, submits no repeats or retries and arms none of their deadlines; the peer, data channel, audio and transceiver stay as they are. On resume the host copies the encoder's newest buffer into the capture mailbox, stamped after the previous capture, and then unpauses, since ScreenCaptureKit delivers nothing while the screen is still. The copy takes several milliseconds at large sizes, and a sample arriving during it still sees the pause, so the frame callback never copies it; the pixel callback records each sample's time before it reads the pause, and after unpausing the host copies the newest buffer once more when a newer sample arrived, so WebRTC video never holds a picture older than the last Direct frame. A capture the frame callback was still copying when the resume frame was published is dropped rather than ending the session.
- **Control and targets.** The media worker intercepts DM control messages before viewport, cursor and input packets, only once the capability was negotiated; nothing in them ends the session. It sends queued DM messages after an input grant and before cursor images. Every local ICE candidate line the sender signals, including after ICE restarts, reaches the controller; IP-literal host candidates become the only addresses an offer may target, and mDNS names are skipped.
- **Timers.** The worker polls the controller on every wake and at its deadline, runs the refresh schedule (re-encode the newest buffer 100 ms after a capture, then every 200 ms until 5 s after it, re-armed when the QP cap returns from 44 to 36), sends a heartbeat re-encode after a second without an accepted frame while presenting, and reports encoder failures and watchdog stalls to the controller, which resumes WebRTC video and ends the attempt.
- **Session end.** The worker stops the controller, executes its remaining actions without sending control messages, and releases the encoder before the peer and session close.

The host pipeline bench `crates/rdx-host/examples/dm_host_bench.rs`, which measured this pipeline for Direct version 1 beside a WebRTC peer, was removed with version 1 in issue 402; the installed host's latency line measures a session.

## Design comparison

| Design | Benefit | Cost |
| --- | --- | --- |
| Peer-owned source with a capture mailbox | Preserves the existing owner-thread contract and separates capture cleanup from peer lifetime | Copies BGRA before native conversion |
| Separately retained, thread-safe source | Can convert directly from a capture callback without the BGRA copy | Adds reference ownership, attachment state, and cross-thread shutdown rules |

The peer-owned source is the selected base. The independent design review preferred its smaller ownership contract. The separate producer remains an optimization to consider if measurement shows the copy or conversion delays signaling or frame delivery. Frame-age and outstanding-buffer measurements apply to either design.

On the macOS host the WebRTC encoder offers hardware H.264 (VideoToolbox) and the built-in software VP8, and falls back to VP8 if the H.264 encoder breaks (`native/webrtc/desktop_video_encoder.cc`).

## Upstream interfaces

The pinned libwebrtc source places `AdaptedVideoTrackSource` in `api/video`. Its `AdaptFrame` and `OnFrame` calls permit any thread, while sink registration remains confined to one thread. RDX deliberately keeps submission on its existing peer owner.

- [Pinned source interface](https://webrtc.googlesource.com/src/+/6f37672d358475cd17544121a12494da454d85fb/api/video/adapted_video_track_source.h).
- [Electron security requirements](https://www.electronjs.org/docs/latest/tutorial/security).
- [Playwright Electron automation](https://playwright.dev/docs/api/class-electron).

## Verified development path

The runners these results came from (`scripts/verify_video_viewer.mjs`, `verify_installed_capture.mjs` and `verify_remote_capture.mjs`) drove the Electron viewer and were deleted with it; the results are kept as the record.

ABI version 3 supplies the peer-owned BGRA source. The `video_sender` example and the Electron development viewer passed an authenticated two-Mac test with synthetic VP8 frames. Chromium presented advancing frames with the expected quadrant colors. Fullscreen entry and exit, disconnect, both process exits, and owned remote-file cleanup passed.

The installed development host now uses the continuous ScreenCaptureKit adapter and a newest-frame mailbox with the shared sender. A compatible signed update passed local capture-to-viewer verification through LaunchServices. The host captured 44 frames and submitted 43; Chromium displayed the expected rotating colors and advancing timestamps, then disconnect and capture cleanup completed. Explicit sRGB capture output prevents display-profile colors from being interpreted as sRGB. Captured desktop viewing also passed between the two Macs. Remote input, audio, hardware encoding, and poor-network performance remain unverified.

## Installed capture integration

Build `rdx-host` with `--features development-session` and the reviewed `RDX_MEDIA_LIB_DIR`. Package with `--media-library /absolute/path/to/librdx_media.dylib`. The packager checks the library architecture, install name, and system dependencies, embeds it in `Contents/Frameworks`, and signs it before the outer app. The host resolves that bundled library without `DYLD_LIBRARY_PATH`.

The development command is `rdx-host development-session connect <ip:port>`. Launch the installed bundle through LaunchServices with these arguments. Direct Terminal launch did not observe the installed app's grants in the live check. LaunchServices observed screen capture, Accessibility, and event-posting grants. The actual capture operation then produced frames after a compatible signed replacement.

The one-shot `rdx-host development-session listen [--port <0..65535>]` command binds the local Tailscale address. Port zero chooses an available port. It flushes a versioned `listening` event with the actual address, authenticates one viewer, and drops the listening socket before media creation. Listening does not mean permission or desktop readiness. The waiting window reflects this state. Both development commands are the host end of their session, whichever end opens the connection, so the viewer must pass the host's access rule as for `rdx host` ([Tailscale signaling and admission](session-signaling.md#the-hosts-access-rule)): it holds the RDX grant toward this Mac, which nothing on the host stands in for. This handshake has no frame for a refusal, so a viewer that is not let in is closed without one. A viewer on the host's own computer is never let in, whatever it holds: a host refuses a peer whose verified node is its own. The runs recorded in this guide were made before the rule.

Connect admission has a 30-second limit. Listen admission has a 60-second limit. Both modes get a fresh 30-second first-frame deadline after authentication and retain the 120-second session limit. Cancellation before capture returns a distinct `development_video_cancelled` record with zero frame counts. It never reports video success. This cancellation path passed through the actual waiting window, with zero frame counts and confirmed process and socket shutdown.

The capture owner stays on the AppKit thread. A dedicated Rust thread authenticates and owns media negotiation. Capture starts only after authentication. Shutdown closes publication, waits for native capture cleanup, and joins the completed media worker before returning. Uncertain capture cleanup retains callback ownership. The existing permission-check window uses a separate delegate.

Compile `scripts/native/video_pattern.m` with AppKit and CoreGraphics to create the disposable animated main-display surface. It exits after its requested duration or Escape. The default duration is 60 seconds, preceded by a bounded readiness check. The surface's draw and shutdown passed on the SSH Mac.

## Two-Mac captured-video verification

The two-Mac captured-video workflow passed with the installed development host. The host captured 55 frames and submitted 51. Chromium presented the expected rotating colors and advancing timestamps at 1113 by 720 pixels. Authentication, disconnect, capture cleanup, child exits, and remote scratch cleanup passed. This proves viewing in the tested direction with software VP8. An independent Spark repeat did not launch because automatic approval review rejected it; do not claim independent repeat coverage.
