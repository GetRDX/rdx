# Native presenter

The development viewer on macOS can decode the host's H.264 stream itself and present it on a Metal layer above the web contents, instead of waiting for Chromium's compositor. Chromium keeps receiving and decoding as before. Its `<video>` stays underneath as the fallback, the input geometry and the latency probe's source.

It is on by default only in development builds on macOS arm64, and there only while the window's display has variable refresh (ProMotion). The `RDXNativePresenter` user default of the development viewer overrides that: `defaults write dev.panicisreal.rdx.viewer.development RDXNativePresenter -string 1` forces it on, `-string 0` off, and `defaults delete … RDXNativePresenter` returns to the default. Release viewers do not contain it.

This document records the design, the fallback rules, how it is measured, its security model, and the spike that gated the work.

**The Electron viewer has been retired.** Its tee, worker, addon and harness (everything under `viewer/`, and `native/presenter-harness`) were deleted with it, so the sections on how the tee works, its fallback, packaging and signing, the spike, the gate and the harness results describe that retired viewer and its measurements, kept as the record behind the design. The presenter library (`native/presenter/`, [below](#the-presenter-library)) remains: the RDX app presents frames through it, and `presenter-native`, `presenter-parse` and `presenter-ios` in the release gate test it.

## How it works

```mermaid
flowchart LR
    N[WebRTC receiver: ICE, DTLS-SRTP, NACK, assembly] --> T[Script transform worker]
    T -->|original frame| C[Chromium jitter buffer, decoder, video element]
    T -->|copy over a MessagePort| M[Main process: NativePresenterHost]
    M --> A[Addon: parse, VideoToolbox decode]
    A --> L[CAMetalLayer view above the web contents]
    R[Renderer: layout, holes, visibility] --> M
```

**Transport stays WebRTC.** ICE, DTLS-SRTP, NACK and congestion control are untouched, and so are the SDP, the protocols, the media ABI and the component versions.

**The tee** (`viewer/src/native-presenter-worker.ts`, built to `dist/native-presenter-worker.js`) runs as the video receiver's `RTCRtpScriptTransform`. It posts each H.264 frame's bytes, its RTP timestamp and whether it is a key frame to its MessagePort, then passes the original frame on unchanged. Chromium keeps decoding and presenting exactly as before. The worker also calls `sendKeyFrameRequest()` when the main process asks.

**Attaching in time.** Chromium 152 routes a receiver's frames through a transform only if the transform is set in the same task as `addTransceiver`. The renderer (`viewer/src/native-presenter-view.ts`) therefore asks the preload for its ports at page load, waits for the main process's answer on it (at most `STATUS_WAIT_MS`, normally long done), and when a session authenticates, creates the worker and the transform before the peer's transceiver and assigns it right after. The transform is attached only when the main process answered `available` and the host reports macOS, whether or not the document also has Direct media (see [Direct media](#direct-media)). A host that does not report its platform gets no tee: over LAN that is any host older than the platform report (an older Windows host sends VP8), and over Tailscale a peer whose whois `Hostinfo.OS` is missing or unrecognised. An older macOS host therefore goes without the presenter until it is upgraded. A macOS host that ends up negotiating VP8 still pays the tee's cost for nothing.

**The port path.** The preload creates two `MessageChannel`s, the main port and the tee's port (`docs/direct.md` §13.6). Both main-process ends go to the main process in one `ipcRenderer.postMessage` with the document's token; both page ends go to the page in one `window.postMessage`, and the tee's from there into the worker in the transform's options. The main process accepts exactly two ports, once per document, only from the trusted main frame with the current token (the same checks as every other channel), and answers on the main port with `{kind: "status", status, direct_media}`. It keeps the tee's port only for `available` and the main port only when Direct media is available, and closes the others.

**The main process** (`viewer/src/native-presenter-host.ts`, one `NativePresenterHost` per document) loads the addon lazily, creates the native view when the renderer reports the video track and that the tee attached (`{kind: "track", tee: true}`), pumps validated frames into `submit()`, forwards layout with the window's zoom factor, and sends key-frame requests back to the worker. Frame bytes are copied by structured clone: an ArrayBuffer in the transfer list arrives in Electron's `MessagePortMain` as `{}`.

**The addon** (`viewer/native/macos-presenter.mm`, `dist/macos-presenter.node`, arm64 only), built on [the presenter library](#the-presenter-library):

- `create(handle)` takes the content NSView from `BrowserWindow.getNativeWindowHandle()` and adds a layer-hosting view as its last subview. `hitTest:` returns nil, it never becomes first responder, adds no cursor rects and is hidden from accessibility, so mouse, scroll, keys, focus and the cursor stay with Chromium. `setLayout` re-raises it when a view that is not a presenter view lies above it (`native/presenter/src/presenter-order.h`, applied by the library's AppKit part), so it stays above views Electron adds later but never re-raises against Direct media's view in the same window.
- `submit()` parses the Annex-B access unit with the bounds-checked code in `h264-parse.h`: NAL splitting, SPS (with VUI colour), PPS and the slice header up to `frame_num`. Parameter sets become a `CMVideoFormatDescription`; a change of SPS or PPS starts a new decompression session at the next IDR. Slices go to VideoToolbox as AVCC on a user-interactive serial queue, in real-time mode, out as IOSurface-backed, Metal-compatible NV12 (`420YpCbCr8BiPlanarVideoRange`, or `FullRange` when the format description says full range). A stream without a colour description is tagged BT.601 limited range, as the host converts; the matrix and range the shader applies are those VideoToolbox attaches to each decoded buffer (see [NV12](#nv12-decode)).
- Reference gaps follow H.264's `frame_num` rule: a picture's `frame_num` must equal PrevRefFrameNum or its successor modulo MaxFrameNum, PrevRefFrameNum follows reference pictures only, and an IDR resets it. On a gap or a decode error the layer hides until the next IDR, and a key-frame request goes to the worker at most once a second. Chromium's own receiver sends a PLI on the same gaps, so both paths resync on the same IDR. Every IDR carries its parameter sets to the decode queue, which alone decides whether to open a session: when none is open, when opening the last one failed, when VideoToolbox rejected a frame since (for example a session invalidated across sleep), or when the sets changed. A healthy session keeps decoding IDRs with the same sets. A failure reported for a generation that a resync has already ended is ignored, so it cannot discard the good IDR that followed. After four failed resyncs with no decoded frame between them, the presenter stops requesting key frames and only tries the IDRs that arrive anyway; one decoded frame restores requests. This bookkeeping is in `native/presenter/src/decoder-state.h` and runs in the sanitizer test.
- Presenting: the latest decoded frame wins. A render queue takes a drawable first and the newest frame after it, draws it from two Metal textures of the one NV12 buffer (luma nearest when the frame and the layer have the same device-pixel size, linear otherwise; chroma bilinear), converts Y'CbCr to RGB in the fragment shader, and presents. The `CAMetalLayer` uses `presentsWithTransaction` off, `maximumDrawableCount` 2, `allowsNextDrawableTimeout` on, the backing scale and sRGB, and **`displaySyncEnabled` off**: the spike measured the brief's setting (on) about two refreshes slower from decode to screen. `addPresentedHandler` records `presentedTime`.
- Input limits: frames of at most 8 MiB, at most 240 submits a second, finite and bounded layout values, at most 32 holes; a 512-entry journal ring.
- API: `version()`, `nowMs()` (mach host time in ms), `refreshRange(handle)`, `create(handle)` → `setLayout`, `submit`, `requestedKeyFrame`, `setProbeRect`, `takeJournal`, `stats`, `destroy`.

**Geometry.** The renderer reports, in CSS pixels, the `object-fit: contain` rect of the `<video>`, a hole for every visible HTML element over it, and a visibility flag for each layer (`tee`, `direct`); main gives each presenter its own flag as `visible` (toolbar, toolbar tab, hints, status). An element counts as visible while it is rendered with non-zero opacity or has a transition running, so fades keep their hole until they end. Holes become an even-odd `CAShapeLayer` mask. Reports go out on ResizeObserver callbacks, attribute and text changes under `main`, transitions, video size changes and device-pixel-ratio changes, and only when something changed.

## The presenter library

Decode and present live in a library, `native/presenter/`, that the addon links; the addon keeps the tee's submission rules, the Direct media endpoint and all Node-API glue. The library has a C interface, `include/rdx_presenter.h`, a portable part and a part for each platform:

- **Portable** (`src/video.{h,mm}`, `src/direct-presenter.mm`, with `h264-parse.h`, `decoder-state.h` and `direct-media-backlog.h`): the VideoToolbox decoder, the Metal shader, the layer stack on a `CAMetalLayer` with its mask and layout, and the Direct media presenter's ingest, decode backlog, journal, probe sample, visibility rule, glass clock, stall watch and `decode_error` fault. It uses no AppKit and no UIKit and compiles for the iOS SDK.
- **AppKit** (`src/appkit-display.{h,mm}`, `include/rdx_presenter_appkit.h`): the presenter view in a window's content view and kept above sibling views added later, `displaySyncEnabled` off, the `CVDisplayLink` and its stamps, the display link that asks a variable-refresh display for the stream's rate (`src/frame-rate-hint.h`, [Variable refresh](#variable-refresh)), `NSScreen` and variable refresh, the window's move to another display, and window loss.
- **UIKit** (`src/uikit-display.mm`, `include/rdx_presenter_uikit.h`): the presenter view over a host view on iOS, the `CADisplayLink` of the window's screen and its stamps, `UIScreen` and variable refresh, and the layout that fits a picture into the host view's safe area. See [The presenter on iOS](#the-presenter-on-ios).

The portable part reaches a platform part only through the display interface of `rdx_presenter.h` (`rdx_presenter_display`): attach or detach the layer, start or stop refresh stamps, variable refresh, the scale, a hook before each layout, and release; the platform part calls `rdx_presenter_display_refresh` (a stamp with the display's nominal period), `rdx_presenter_display_changed` and `rdx_presenter_display_lost`. The UIKit part supplies the same on iOS.

The library creates no endpoint. Its owner submits frames (`rdx_presenter_frame_submit`, the fields of `rdx_dm_frame`), tells it where an attempt stands (`rdx_presenter_attempt_begin`, `_presenting`, `_ended`) and receives five reports: decoded (with the picture's width and height), presented, decode failed, decode stalled, request key frame. A sixth, optional callback, `display_refresh_hz`, tells the display's refresh rate (whole hertz from the stamps' nominal period) once for each change; it belongs to no attempt, so `rdx_presenter_reports_end` does not stop it, and it stops at `rdx_presenter_close`. The other reports are made only for the current attempt and only between `rdx_presenter_attempt_begin` and `rdx_presenter_reports_end`, both of which wait for a report that is running; that is the rule the addon's endpoint gate had, so the owner may destroy its endpoint once reports have ended. The library stamps with the owner's clock (`now_us`), which on Apple platforms must be the mach host clock, because `presentedTime` and the display's stamps arrive on it; `rdx_presenter_create` refuses a clock more than a second away.

The addon's tee presenter is built from the library's Objective-C++ pieces (`RDXLayerStack`, `RDXDecoder`, `RDXHostView`) and keeps its own submission and visibility rules. Its Direct media side goes through the C interface: `createDirectMedia` makes the display with `rdx_presenter_appkit_display`, creates the presenter and the endpoint, passes each endpoint frame on, and fills the five reports with `rdx_dm_viewer_decoded`, `_presented`, `_decode_failed`, `_decode_stalled` and `_request_keyframe`. Size events are raised from the decoded report. Teardown keeps its order: `rdx_presenter_close` hides the layer and takes it out of the window, then the endpoint's threads are joined, then the presenter is freed.

Checks, on a Mac:

```sh
node native/presenter/test-presenter.mjs     # the portable part through its C interface, ASan and UBSan, no window
node native/presenter/test-parse.mjs         # the HEVC and H.264 parsers and the Direct ingest, 100 000+ mutated units each, ASan and UBSan
node native/presenter/build.mjs ios-check    # the portable and UIKit parts compiled for the iOS SDK and its simulator; exit 77 without them
node native/presenter/test-presenter-ios.mjs # the xcframework, and the UIKit part in an iOS simulator; exit 77 without one
```

The first drives a presenter with a display that only records what it is asked and with frames from a VideoToolbox encoder: decoded reports on the owner's clock, the probe sample, the journal, a key-frame request for a stream error, the end of reports, and the `decode_error` fault. Nothing is drawn there; the harness below covers presentation. The second (`test/parse-mutation-test.mm`) gives each of `hevc-parse.h` and `h264-parse.h`, and the Direct ingest of `decoder-state.h` that calls them, at least 100 000 truncated, mutated and random access units, seeded from units VideoToolbox encodes on the Mac (cropped, colour-tagged and with reordering among them) and from written ones that reach what VideoToolbox does not write (scaling lists, PCM, predicted and long-term reference picture sets, sub-layers); a directory of captured `.h264` and `.h265` units adds theirs. It holds the H.264 mutation test of `viewer/native/h264-parse-test.cc` too, so that the parser keeps its test when the Electron viewer goes. The first three run in the release gate (`viewer-native`, `presenter-parse`, `presenter-ios`); the simulator test does not yet.

### The presenter as a frame sink

The native viewer ([the native viewer](native-viewer.md)) shows frames through this library without Electron or Node. Its viewer core owns the Direct endpoint and hands each frame to a sink through a plain C header, `crates/rdx-viewer-core/include/rdx_frame_sink.h` (ABI version 2, which added each frame's codec and the sink's hardware decoders; fixed-width integers and no platform type, so that one header can serve a VideoToolbox presenter and, later, a MediaCodec one). The library provides the sink: `native/presenter/include/rdx_presenter_sink.h` and `src/presenter-sink.mm`, in the portable part, which call nothing of the core.

- **Frames.** `rdx_frame` carries the fields of the endpoint's frame (`rdx_dm_frame`): `frame_id`, `flags` (`RDX_FRAME_KEY`, `RDX_FRAME_RECOVERY`), `layout_gen`, the Annex-B access unit (valid only during the call), the host's stage times on the viewer clock when known, and the viewer-clock receive and completion times. The sink copies them into `rdx_presenter_frame` and submits.
- **The clock.** `rdx_viewer_now_us()` is the core's clock in microseconds; a presenter stamps every time it reports with it and with no clock of its own, so that all stages of a frame are on one. On Apple platforms it is `CLOCK_UPTIME_RAW` read as it is, the mach host clock a display stamps its refreshes on, so it agrees with the display's clock after the computer slept too. It takes no session and stays callable for the life of the process.
- **Attempts.** A retry or a move to another address is a new attempt, and frame ids, parameter sets and the decode-stall report start over with each. The sink is told where an attempt stands, in order with its frames: `attempt_began` (before the first frame the sink is given of it, so an attempt that never delivers one is never begun, and the picture of the attempt before stays), `attempt_presenting` and `attempt_ended` (with the reason code of §3.7 of `docs/direct.md`, 0 when the end was noticed only as the next attempt began). In the sink these call `rdx_presenter_reports_end` then `rdx_presenter_attempt_begin`, `rdx_presenter_attempt_presenting` and `rdx_presenter_attempt_ended`.
- **Reports.** `rdx_frame_reports` is what the presenter reports back, five callbacks (decoded, presented, decode failed, decode stalled, request key frame) that the core fills in when a sink is attached and keeps valid until it is detached. A report counts for the attempt last begun and is dropped while there is none, so the presenter ends the reports of the attempt before inside `attempt_began`. `display_refresh_hz` is a sixth, not tied to an attempt: the refresh rate of the presenter's display in Hz (0 unknown), told when the presenter learns it and when it changes, kept by the core across attempts, reset to unknown at attach and detach, and sent to the host in each quality report (clamped to a byte). The presenter's frame-sink adapter (`presenter-sink.mm`) holds the last rate and tells it to the core as it attaches, since the display's stamps start when the presenter is made. The optional `sample` returns the mean luma of a rectangle of a decoded frame; only development builds of the core call it, for the latency probe.
- **Threads.** The core calls a sink's functions one at a time, never two at once: an attempt's calls come from that attempt's receive thread, and the end of an attempt whose thread is gone comes from the session's thread. A presenter that holds a `frame` call for 3 s while its attempt presents has that attempt ended as `no_video`.
- **Attach and detach.** `rdx_viewer_session_attach_frame_sink` takes a copy of one sink per session (nonzero when the session has one already or the sink is malformed). `rdx_viewer_session_detach_frame_sink` returns once no function of the sink is running and none is called again, waits for a call that is running and so must not be called from inside one, and is idempotent. The shutdown order is: `rdx_presenter_close` on the main thread, so that a frame still on its way is dropped and no sink call waits for the main thread; then detach; then `rdx_presenter_sink_destroy`; and last the session's handle is released. The sink API is `rdx_presenter_sink_create` (a display, the core's clock and an optional `picture_size` callback, main thread), `rdx_presenter_sink_presenter` (for the layout and the settings; never destroy it or begin an attempt on it), `rdx_presenter_sink_frame_sink` and `rdx_presenter_sink_destroy`.
- **Keeping the last frame.** `rdx_presenter_keep_last_frame` is for an owner with no other picture underneath its layer, as the native viewer's window has (the Electron addon keeps Chromium's `<video>` there). A frame that was drawn then stays shown after its attempt ended and while the next begins, until that attempt's first drawable replaces it, in place of the one second after which the layer hides, and of the hiding at `rdx_presenter_attempt_begin`. The layout, `rdx_presenter_close` and `rdx_presenter_display_lost` still hide it. It holds for good and is called before the first attempt; the shell calls it as it makes the presenter.

`rdx-viewer-core`'s `tests/header.rs` compiles the header as C and C++ and compares its struct sizes, field offsets and constants with the Rust mirrors; the presenter's C-interface test (`node native/presenter/test-presenter.mjs`) covers the sink without a window. Neither has run with a window and a real host.

### The presenter on iOS

The phone shows a remote screen through the same library: the portable part and the frame sink, with the UIKit part as the display (`include/rdx_presenter_uikit.h`).

- **The display.** `rdx_presenter_uikit_display(host_view, &display)` takes a `UIView` that is in a window, on the main thread, and refuses anything else with nothing added. At attach the presenter's view becomes the host view's top subview, fills it and follows its size; it takes no touches and is hidden from accessibility, and views the shell adds later lie above it (it is never raised again). Its layer is not flipped, since UIKit's layers already have their origin at the top left. Stamps come from a `CADisplayLink` of the window's screen on the main run loop (`targetTimestamp`, with the nominal period 1 / `maximumFramesPerSecond`), the scale is `nativeScale`, and a screen above 60 Hz counts as variable refresh. On such a screen the same link asks for the stream's frame rate while frames arrive and pauses while the stream is still, by the rule of [Variable refresh](#variable-refresh); glass there is the presented time, so the pause loses no glass time. A fixed-refresh screen's link runs as before. A screen-mode change or a move to another screen is followed; the host view leaving its window hides the picture for good.
- **The layout.** Layouts are in the host view's points, y down, as on macOS. `rdx_presenter_uikit_fit_layout(host_view, width, height, &layout)` gives the largest whole-picture layout inside the safe area, centred, with its edges on the screen's pixels; the shell calls it and `rdx_presenter_set_layout` again whenever the host view's size or safe area changes. A shell may lay the picture out larger than the view, as the phone's pinch to zoom does (up to four times the fit): the layer then takes the whole zoomed rectangle, clipped by the container, and its drawable has no more pixels than the newest decoded frame and a 4K frame (`kMaxZoomedDrawablePixels`), never fewer than the view's in the picture's shape, in quarter-stop steps so that a pinch does not make a new drawable at every step (`DrawableSize` in `src/video.h`), and is sized again on the main thread when a frame of another size is decoded. A layout inside the container, every layout of the macOS shell, is drawn at its own pixels, and so is every layout of the addon's tee. A true crop, drawing only the part inside the view, is a follow-up (`docs/superpowers/specs/CONTRACTS.md`).
- **Building it.** `node native/presenter/build.mjs xcframework [<dir>]` writes `RDXPresenter.xcframework` (default `target/presenter-ios/` at the repository's root) with two static slices, `ios-arm64` and `ios-arm64-simulator` (arm64 only, no x86_64 simulator), for iOS 16.0 or later. Each slice carries `rdx_presenter.h`, `rdx_presenter_sink.h`, `rdx_presenter_uikit.h`, the core's `rdx_frame_sink.h` and a module map, so Swift says `import RDXPresenter` and links libc++ and the frameworks it needs (`build.mjs frameworks ios`) by itself. An Xcode project adds it as a framework dependency without embedding it (it is a static library). `RDX_PRESENTER_DEVELOPMENT=1` builds the `decode_error` fault in, for development builds only.
- **Using it.** As the macOS shell does: `rdx_presenter_uikit_display`, `rdx_presenter_sink_create` with `rdx_viewer_now_us`, `rdx_presenter_keep_last_frame`, a fit layout, then the session's presenter port; teardown in the frame sink's shutdown order. For more than 60 Hz on an iPhone the app's `Info.plist` needs `CADisableMinimumFrameDurationOnPhone`. The library does not pause in the background: the shell ends or suspends its session there.
- **The simulator.** The simulator's Metal has no presented time, so there the `presented` report carries the time the GPU finished the commands that present the frame, earlier than the screen; device builds use `presentedTime`.
- **Evidence.** `node native/presenter/test-presenter-ios.mjs` builds the xcframework, checks each slice's platform and minimum iOS, links a test app against the simulator slice alone and runs it in a simulator made for the run: the refusals, the fit layout on the pixel grid with extra safe-area insets, and frames through the frame sink read back from the screen (the picture where its off-centre layout puts it, a hole showing the host view, the refresh rate reaching the core, window loss). It has not run on an iPhone, with a real session, through a rotation or on an external screen.

### The scaling filter (quality controls, step 3)

The native viewer chooses how the presenter enlarges a frame that is smaller than its drawable (the `Filter` row of the quality popover; `docs/superpowers/specs/2026-10-07-quality-controls-design.md`, section 7). The core calls the frame sink's optional trailing `set_filter` slot with `RDX_FRAME_FILTER_AUTO` 0, `BILINEAR` 1 or `SHARP` 2 when the settings are settled and at each change, and `presenter-sink.mm` passes it to `rdx_presenter_set_filter` of the library; a sink with a NULL slot (the Windows presenter) draws as it always did. The Electron addon calls nothing and keeps bilinear.

- **Which scaler.** At 1:1 a frame is copied (nearest) whatever the filter says. A drawable smaller than the frame in either axis is sampled bilinearly. `sharp` enlarges with EASU, an edge-adaptive spatial upscale, and sharpens with RCAS, a contrast-adaptive sharpen at `RCAS_SHARPNESS` 0.2 stops. `auto` is `sharp` from a drawable-to-frame ratio of 1.15 on the long edge (`kAutoSharpPercent` 115) and bilinear below it.
- **Luma domain, a departure from the design.** The design converts to RGB into an intermediate texture and runs both passes there. Here EASU and RCAS run on the Y plane, normalised between the stream's black and white, and the pass that applies RCAS adds the frame's chroma (bilinear) and converts. In RGB the filter cost 1.5 ms at p90 at 3456x2234 on the build Mac (an M3 Max) against 0.8 ms for the luma form, over the design's 1.0 ms budget (`SHARP_FILTER_BUDGET_MS`); these two figures are from the unit's own measurement run, not a kept record. For neutral grey the two forms give the same pixels; colour edges are not measured (the PSNR check is on luma).
- **The cost is GPU time, a second departure.** The design measures the filter as `dm_decoded_to_present` p90 from the presenter harness. The check here is the GPU time of the draw's command buffer: `node native/presenter/test-presenter.mjs --measure [--filter sharp]` prints what the filter adds at p90 to bilinear's at two frame sizes and never fails on it, because a wall-clock budget gate failed on a busy build Mac (the luma form added 0.8 to 1.2 ms at p90 there). The unit's own measurement run on the build Mac (not a kept record) gave 0.36 to 0.83 ms added at p90, and the PSNR check (the text page against the native-size render) put `sharp` 2 dB above bilinear. These two figures are from the unit's own runs, not from a session; the harness measurement of the design (`viewer/native/presenter-harness`) has not been taken.
- **A presenter that cannot build the filter still presents.** The two shader pipelines are a separate Metal library; a compiler that refuses them leaves the presenter drawing bilinear, and the draw falls back at the call. That fallback has no test (it needs a seam in the library that nothing else wants).
- **Notice.** The algorithms are AMD FidelityFX Super Resolution 1's (EASU and RCAS); the shaders are written for this project and are not copies. The notice is `THIRD-PARTY-NOTICES.md` at the repository root, which the RDX app's assembly (`scripts/app/bundle.py`) puts in the app's `Contents/Resources`.
- **Windows is a follow-up.** The Windows presenter (Media Foundation and D3D11) has no filter: it leaves `set_filter` NULL and the Windows popover hides the Filter row. A port is the same two passes over the luma plane in D3D11 pixel shaders, with the `auto` rule and the same budget, and a Windows display interface that reports a refresh rate (it reports none today, so the viewer's report says 0).

## Direct media

With RDX Direct (`docs/direct.md`) the same addon receives frames without Chromium: the `rdx-direct-media` viewer endpoint is linked into it statically, and `createDirectMedia(handle, events, options)` (`directMediaVersion()` is 1) returns a `DmPresenter` with the §13.5 methods. The tee API and `version()` are unchanged. Since round 7 one document can run both (`docs/direct.md` §2.8):

- The tee attaches by its own rules whatever Direct media does, so a variable-refresh viewer keeps the tee on Tailscale paths, with hosts without Direct media, during attempts that never present and after every fallback.
- Main creates the tee's presenter first and Direct media's second and lays them out in that order, so Direct media's view lies above the tee's.
- The tee's layer shows until Direct media presents and again once the fallback hold ends; it is not hidden while an attempt starts, validates or is active. While Direct media presents the host pauses WebRTC video, so the tee then costs Chromium's path nothing.
- After an attempt that presented, main keeps the tee's layer hidden until its `presented` + `not_presented` count advances past the value at the attempt's end, so the layer never shows its frame from before the attempt; `<video>` covers the gap.
- Failures are scoped: a malformed tee frame or tee addon error ends the tee, a malformed DM message or Direct media addon error ends Direct media, and the document's end ends both.

- **Threads.** The endpoint's receive thread calls the frame callback, which parses the access unit (`DirectIngest` in `decoder-state.h`: per-source parameter sets, `frame_num` tracking, generations) and builds the decode job, the one copy. Decoding runs on its own serial queue, drawing on a render queue, layer visibility on a third, endpoint calls that start on the receive thread on a fourth. None of them runs on, waits for, or takes a lock held by the Electron main thread across a blocking call, which destroys the endpoint (`rdx_dm_viewer_destroy` joins its threads). Decode, render and presented handlers reach the endpoint through the presenter library's report gate, which holds a shared lock across each report; main takes it exclusively only to end reports or begin an attempt, never across an `rdx_dm_*` call, and every report carries its attempt, so a late completion never reaches the next attempt's endpoint.
- **Events.** `viewer/native/direct-media-events.h` and `direct-media-napi.h`: one Node-API threadsafe function with `max_queue_size` 0, called nonblocking, fed by a lock-free list. One control wake stays pending until `takeControl()` finds the queue empty, and the flag is cleared before each take, so a wake raised right after an empty take is never lost. The newest size sits in an atomic behind one pending wake; state and input events are kept in order. Each producer (the endpoint's threads, the presenter's reports) holds a reference, and the last release frees the relay on the JavaScript thread. Nothing reaches JavaScript after `destroy()`.
- **Ingest.** A `frame_num` gap, missing or changed parameter sets on a non-IDR, a parse failure, a frame over 8 MiB or over 240 a second: `rdx_dm_viewer_request_keyframe(frame_id, stream_error)` once per resync, and the layer holds its last frame. The decode backlog (`native/presenter/src/direct-media-backlog.h`) is exceeded when the oldest job not yet handed to VideoToolbox has waited DECODE_BACKLOG_WAIT (100 ms), or when more than DECODE_BACKLOG_MAX_JOBS (16) wait: the queued jobs are dropped and the key frame is requested with `decode_backlog`, once per resync; an IDR arriving then is decoded, unless 16 jobs are already queued (a decoder that stopped completing), when it is dropped the same way. Jobs a resync made stale no longer count as waiting. See [the backlog rule](#the-decode-backlog-rule). After a decode error the endpoint requests the key frame itself, so the addon only resyncs.
- **Decode.** VideoToolbox as for the tee (the same session rules). `rdx_dm_viewer_decoded(frame_id, decoded_us, hidden)` follows each decoded frame, `hidden` being the renderer's layout; each error calls `rdx_dm_viewer_decode_failed`. A timer off the decode queue reports a job handed to VideoToolbox without a completion for 500 ms once per attempt (`rdx_dm_viewer_decode_stalled`); a job still hung when the next attempt starts is reported against that attempt, since the blocked decode queue hands no other. The decoded size of each IDR, and of each attempt's first, raises a `size` event.
- **Present and visibility** (`DirectVisibility`). Newest frame wins, display sync off, as for the tee. The layer is hidden until the attempt's first drawable and shown with it; after that it shows while the layout is visible and the attempt runs. It is not hidden while waiting for a key frame or during a resize (the newest frame is scaled until one of the new size arrives). The layer keeps drawing while the layout hides it, so it shows the newest frame when the layout shows it again. When an attempt that presented fails or stops, nothing new is drawn and the last frame stays until the layout hides it or 1 s passes (the fallback hold); an attempt that never presented has no hold. Destruction and window loss hide it at once.
- **Glass times** (§11.6). A `CVDisplayLink` on the window's display runs while a Direct media presenter exists, on its own thread, and feeds `GlassClock` its stamps and the display's nominal refresh period. The clock learns the grid only from calm stamps and holds it otherwise; once the presenter's layer has presented (the render queue tells the clock before its first commit), only a long calm run learns one, so after another display, a mode change or a first drawable that came before the grid was learned, glass is unknown until the presents pause long enough for the link to settle (see [the glass clock](#the-glass-clock)). `glass_us` is the first refresh at or after the presented time, a presented time within GLASS_ON_GRID_TOLERANCE (20 µs) after a refresh being that refresh; the presented time itself on a variable-refresh display (minimum and maximum refresh intervals differ); and 0 when no grid is known or no display-link callback came for a second. The presenter follows the window to another display, and a display's mode change, from the window's screen-change and the application's screen-parameters notifications as well as from `setLayout`.
- **Faults** (development). `options.fault` `drop_all`, `drop_ratio` and `size_ceiling` go to `rdx_dm_viewer_set_fault` for every attempt; `decode_error` is the addon's own: from `afterMs` after PRESENTING every delivered frame is reported as a decode error, and its onset is that moment, as the endpoint records its own faults' onset. `stats()` reports `fault_onset_ms` and `terminal_ms`.
- **Targets.** `offer(address, iceRttMs)` takes an IPv4 dotted quad or an IPv6 literal without a zone (`direct-media-address.h`); loopback only with `allowLoopback`. The endpoint checks the address classes. A failed or stopped attempt's endpoint is destroyed and replaced by a new one; a running one makes `offer` throw.
- **Journal.** 512 `DmJournalEntry` records, one per delivered frame, taken once presented, not presented, skipped or failed, or 1 s old. A drawable on a hidden layer is not presented, except the attempt's first, which unhides it. Besides the §13.5 fields each entry carries the present path on the addon clock, each null for a frame that was never rendered: `render_ms` (its render block started on the render queue), `drawable_ms` (`nextDrawable` returned) and `gpu_done_ms` (the command buffer's completed handler ran). The newest frame is taken after the drawable wait, so `render_ms` can precede `decoded_ms`. `sample()` is the newest decoded frame's probe-rect luma: the Y plane's mean, limited range rescaled to 0-255, so a neutral grey reads as it did from BGRA.

Building links `librdx_direct_media.a`: `RDX_DIRECT_MEDIA_STATICLIB` when set (with its `native-static-libs` recorded beside it as `<library>.native-static-libs`, which `scripts/beta/build.py` writes), otherwise `cargo rustc --locked --release -p rdx-direct-media --lib -- --print native-static-libs` from the repository root, honouring `CARGO_TARGET_DIR`; rustc prints the list only when it links, so a cached build is rebuilt once. The addon and the library target macOS 13.0, the viewer's minimum. The module check also requires `directMediaVersion() === 1` and `createDirectMedia`.

Tests: `node native/presenter/test-h264-parse.mjs [frames]` (the Direct ingest and decode backlog, visibility and hold, glass and stall rules, the Y'CbCr conversion and chroma siting, under AddressSanitizer and UBSan, and the fuzz inputs through the Direct ingest) and `node native/presenter/test-av1-parse.mjs [directory of .av1 temporal units]` (the AV1 OBU and sequence header parser, the `av1C` record and the Direct ingest's AV1 rules, with at least 100 000 mutated and random temporal units; both run on Linux too, with `CXX=g++` where clang has no sanitizer runtime). The release gate's `presenter-native` step runs it with `native/presenter/test-presenter.mjs`. The event relay and Node-API tests and the z-order rule's test went with the Electron addon.

## Fallback rules

The native layer is hidden, and Chromium's `<video>` underneath shows the session, whenever:

- the session is not running, or a status covers the desktop (connecting, reconnecting, connection lost, disconnecting, closed);
- no native frame of the current decode generation has been presented yet (start, and after every gap or error until the next IDR is on screen);
- the video box is changing size, until it has held still for `RESIZE_SETTLE_MS` (200 ms);
- the renderer's document changes, its process goes away, the window closes, or the session enters recovery: the main process destroys the presenter.

Any malformed frame from the worker, and any tee addon error, destroys the tee's presenter; a malformed track or layout report destroys every presenter of the document. The session continues on Chromium's path, and Direct media, when the document has it, keeps running beside a destroyed tee.

With Direct media in the document the tee's layer is also hidden while Direct media presents or holds its last frame, and after such an attempt until a tee frame received after its end went through presentation (`docs/direct.md` §2.8). Direct media's own availability and default never decide whether the tee attaches. There is no presenter at all for VP8 (Windows hosts), for hosts that do not report macOS, for viewers on Windows or Linux, for x64 Macs, without `RTCRtpScriptTransform`, when the main process does not answer within `STATUS_WAIT_MS`, and on fixed-refresh displays unless forced on.

While the tee is attached, Chromium's own path is slower (see [the metronome finding](#findings-that-shape-the-design)), so every hidden moment shows frames later than a viewer without the tee would.

## Measuring

**Component level: the harness** (below) compares `presentedTime` with Chromium's `expectedDisplayTime` for the same frames, and reports decode time, the worker-to-main hop, `submit()` time, stale frames, CPU, colour and text sharpness.

**End to end: the latency probe** (`docs/latency.md`). With a presenter build and the probe compiled in:

- `armed` records `native_presenter`: `direct_media` (Direct media presents), `active` (the tee's frames on screen), `inactive` (a presenter exists but shows nothing yet), `disabled` (user default or a fixed-refresh display) or `unavailable`, and `tee_presenter`, whether a tee presenter existed at arming. A run armed `inactive` also records `direct_media_presenter`: true only for a Direct media presenter without a tee (`docs/direct.md` §13.7).
- The tee and Direct media can share a document. A run without `require_direct` arms on the tee's `active` and measures Direct media's trials once it presents; a run with `require_direct` waits for `direct_media` even while the tee shows frames. Each Direct media trial in a document with a tee records `tee_shown`, the tee layer's state at the trial's end, which must be false; it is recorded only while Direct media's layer still shows a frame (presenting or holding) at that read, so a trial read after Direct media fell back records none.
- When a tee presenter exists, the probe sets the addon's probe rect (which goes to both presenters) to its sampled square, syncs the renderer's clock to the addon's mach clock with twenty pings (the error is half the best round trip), and drains the addon's journal before each press.
- Each `trial` then adds `native = {present_ms, decoded_ms, submitted_ms, matched, clock_error_ms}`: times after the press on the viewer's clock, or null. `matched` is `luma` when the frame is the first native frame after the press whose probe-rect mean luma crossed the midpoint toward the expected shade, `rtp` when it was found by the RTP timestamp of Chromium's first changed frame, and `none` otherwise. The journal hands a frame over only once it went through presentation (at the latest 1 s after submission), which can come after Chromium's callback ended the trial, so the probe keeps draining it every 10 ms until the trial's frame answers, for at most 1 s and never past the trial's timeout (the driver's per-trial budget). Before round 7b it read the journal once; forced-tee runs since round 3 recorded `none` on 8-30 % of trials, mostly ones whose Chromium callback came early. With the wait, round 7b's forced-tee runs on the fixed 60 Hz viewer matched 40 of 40 trials over Tailscale and 37 of 40 on LAN (`docs/direct.md` §2.8); that is one run each, not an established rate. `native` is null when there is no tee and for Direct media's trials.
- `input_to_native_present` is `native.present_ms`, an OS-reported presentation time. Chromium's `input_to_display` from the same trial is an estimate, and with the presenter attached it includes the tee's delay: never compare it across runs with and without the presenter.
- A request may carry `window: {width, height}` (480–3840 by 320–2160 points). The parent resizes the window's content to it before the probe arms and records it in `journal_started`. Requests without it parse exactly as before.

## Security

- The renderer stays sandboxed with context isolation. It gains two MessagePorts, bound to its document's token, and three narrow bridge calls (open, track, layout), plus probe hooks in probe builds. The main process validates every message's exact shape and bounds, and a malformed one ends the presenter it concerns, or both for a malformed bridge call.
- Frame bytes are untrusted network data. The addon parses them with bounds-checked code that runs under AddressSanitizer and UBSan against more than 100 000 random, truncated and mutated inputs and real captured frames (`node viewer/native/test-h264-parse.mjs [frames]`). Decoding itself runs in VideoToolbox's service.
- Nothing new listens on the network or leaves the machine.
- The addon is development-only. `scripts/package_macos_viewer.mjs` builds it only for development viewers on arm64, and release viewers contain neither the addon nor the worker. `@electron/osx-sign` signs it like any other Mach-O in the bundle, with the hardened runtime, and the signed app loads it under library validation.

## Building, packaging and signing

- `RDX_DEVELOPMENT_NATIVE_PRESENTER=1` (or unset; anything else fails the build) compiles the presenter code, bundles the worker and, on macOS arm64, builds `dist/macos-presenter.node` with `xcrun --sdk macosx clang++` (`-fobjc-arc`, AppKit, QuartzCore, Metal, CoreVideo, CoreMedia, VideoToolbox; `node_api.h` from `RDX_NODE_API_HEADERS` or the running node's `include/node`). Without it, any leftover worker or addon in `dist` is removed.
- `viewerBuildEnv` sets the flag for development staging and removes it for release. `viewerAssets` lists the worker, and on arm64 the addon, for development only, and staging refuses a bundle whose `dist` differs from that list.
- Verified on the build Mac with the beta signing job: the staged development viewer's `macos-presenter.node` was signed with the owner's certificate and the hardened runtime (`flags=0x10000(runtime)`, same Team ID as the app), `codesign --verify --deep --strict` passed on the app, and the signed app's own binary (`ELECTRON_RUN_AS_NODE=1`) loaded the signed addon. A release-channel staging contained none of the presenter files. That load cannot be repeated that way any more: since the 2026-10-20 security review, packaging turns off Electron's RunAsNode, `NODE_OPTIONS` and inspect-argument fuses in both channels (`scripts/electron_fuses.mjs`), so the viewer's binary no longer runs as Node; a session that presents through the addon is the evidence now.

## Spike (phase A)

`viewer/native/presenter-harness/` is a development-only Electron app that is never packaged. One page holds two peer connections:

- the sender: a canvas, sized to the window in device pixels (1670×1080 in an 835×540 window on a 2× display), showing fine text, colour patches and a moving square, captured at 60 fps and sent as H.264;
- the receiver: the viewer's receive-only transceiver with the encoded-frame tee, under the viewer's CSP.

Its main process runs the production addon (`viewer/native/macos-presenter.mm`, with the presenter library) and a harness-only event helper (`harness-events.mm`), which posts in-process AppKit events to its own window and inspects the view tree. Neither needs a permission.

Run it on a Mac with a GUI session:

```sh
cd viewer && npm ci && node native/presenter-harness/build.mjs
open -n -W node_modules/electron/dist/Electron.app --args "$PWD/native/presenter-harness" --mode=run --out=/tmp/harness.json --seconds=90
```

Options: `--measure=<s>` (default 20), `--warmup=<s>` (default 6), `--presenter=0` (no tee, Chromium only), `--a3=0` (skip the input checks), `--quality=0` (skip colour and text), `--width`/`--height` (window content size in points), `--dump=<dir>` (keep the first `--dump-count` frames, default 240, as `.h264` files for the parser test). `--mode=tee --list=hop` times the encoded-frame hop for several attachment styles. The window closes itself before `--seconds`.

Direct media mode replays a frame directory (`docs/direct.md` §13.8) through `dm_replay send` on loopback into the addon's Direct media presenter over the harness window:

```sh
RDX_BUILD_CHANNEL=development cargo build --release -p rdx-direct-media --features sim --example dm_replay
node native/presenter-harness/make-manifest.mjs <dir> --width=1280 --height=828   # for --dump frames
open -n -W node_modules/electron/dist/Electron.app --args "$PWD/native/presenter-harness" --mode=direct \
  --frames=<dir> --width=640 --height=414 --loop=20 --measure=25 --out=/tmp/direct.json --seconds=150
```

It relays the hex DM_OFFER, DM_ANSWER and DM_STATE lines, reruns A3 with the Direct media layer shown, and reports per-stage percentiles from the journal (replay send, send to receive, reassembly, complete to decoded, decoded to presented, presented to glass), counts, decode errors, key requests, the endpoint's stats and main-process CPU. `--fault=<kind>:<after_ms>[:<param>]` adds the detection time (`terminal_ms − fault_onset_ms`) and the state and visibility transitions of the fallback hold. `--replay=<path>` overrides the `dm_replay` binary (default under `CARGO_TARGET_DIR`). `--journal=1` keeps every journal entry in the output. `--page=session` (with `--frame=<w>x<h>`, the replayed frame size) replaces the plain page by the viewer's own session page: `viewer/src/style.css` and the viewer's markup (`session.html`), with its overlay and presenter-view code bundled from `viewer/src/overlay.ts` and `viewer/src/native-presenter-view.ts` (`page-session-entry.mjs`, built by `build.mjs`): `<video>` at opacity 0, the autohiding toolbar, tab and hints with their transitions, and every visible overlay reported to the addon as a hole. `--trials=key|click|move` dispatches the latency probe's inputs on `<video>` during the measurement as `viewer/src/latency-probe-runner.ts` does (F13 down and up; a click at the activation point; a move alternating between it and 5 thousandths to the right), drains the journal every 10 ms for 120 ms after each and waits 200-600 ms. `--lead=<ms>` waits that long between creating the presenter and offering (default 300): the viewer creates the presenter when the session's video track arrives and offers only once a WebRTC frame is displayed, so the glass clock has learned the display's grid before the first drawable. `--lead=0` races it: in 2 of 18 such runs no measured frame had a glass time (see [the glass clock](#the-glass-clock)).

### Environment

| | Harness display (build Mac) | Viewer Mac |
| --- | --- | --- |
| Machine | M3 Max | M4 |
| Display | built-in, 120 Hz, variable refresh (`minimumRefreshInterval` 8.33 ms, `maximumRefreshInterval` 41.67 ms) | 1920×1080 at 59.95 Hz, fixed (both intervals 16.68 ms); a KVM capture output, not a panel |
| Backing scale | 2 | 1 |
| Stream | 1670×1080 in an 835×540 window, shown 1:1 | 1236×800 in a 1236×800 window, shown 1:1 |

Both run Electron 44.2.0 (Chromium 152.0.7977.76). The sender is Chromium's OpenH264 at 60 fps. The build Mac was shared with other agents' builds during the runs (load average about 7).

### A1: the tee sees H.264 frames (pass)

- 1337 of 1337 frames reached the main process in Annex-B form, each with `rtpTimestamp`, `type`, `mimeType` (`video/H264`), `width` and `height`.
- Every key frame carried SPS, PPS and IDR NAL units (types 7, 8 and 5).
- Pass-through kept `<video>` decoding and presenting (1337 decoded, 0 dropped).

### A2: worker to main process (pass)

A structured-clone copy of the frame goes through the MessagePort to Electron's `MessagePortMain`. Over 1227 frames the hop took 0.12 ms p50 and 0.19 ms p90, and `submit()` returned in 0.02 ms p50.

### A3: the overlay leaves input to Chromium (pass, cursor partial)

The presenter's view is the last subview of the content view (`ViewsCompositorSuperview, WebContentsViewCocoa, RDXPresenterView`), its Metal layer is shown and the window is visible. With the native layer on screen:

- `hitTest:` at the video returned `RenderWidgetHostViewCocoa`, never the presenter's view;
- synthetic mouse down and up reached the page as `pointerdown`, `pointerup` and `click` on the video, which took focus;
- a synthetic scroll-wheel event reached the page as `wheel` on the video, with and without the overlay;
- key down and up reached the focused video;
- a click inside a masked HTML element reached that element;
- the window's first responder stayed `RenderWidgetHostViewCocoa` throughout;
- `NSCursor.currentCursor` followed the CSS cursor of the element under the pointer (`crosshair` on the video, `pointer` on the HTML element).

Synthetic `mouseMoved` events do not exercise the tracking-area `cursorUpdate:` path, so the cursor check is partial. Real cursor shapes over the overlay remain a hands-on check.

### A4: native presentation against Chromium's estimate

See [Gate result](#gate-result).

### Findings that shape the design

- **The transform must be attached in the same task as `addTransceiver`.** Chromium 152 short-circuits a receiver's encoded frames for good if its transform is not set before a posted task runs. A transform set after 200 ms, after the answer or on `connected` never sees a frame. The viewer therefore creates the worker, the port and the `RTCRtpScriptTransform` before it creates the peer.
- **The worker runs from a file under the existing CSP.** `new Worker("native-presenter-worker.js")` works from the viewer's `file://` page with `script-src 'self'`; a `blob:` worker is refused. `index.html` needs no change.
- **Do not transfer the frame buffer.** A message whose ArrayBuffer is in the transfer list reaches Electron's `MessagePortMain` as `{}`. The worker posts `frame.data` without a transfer list; structured clone copies it.
- **Chromium delivers encoded frames to the transform on its 64 Hz WebRTC metronome.** Arrival times phase-lock to 15.625 ms (concentration 0.98 for every variant) and the hop from `receiveTime` to the worker is 8.4 to 9.9 ms p50 and about 15 ms p90. The legacy `createEncodedStreams` API on the main thread behaves the same, and `--disable-features=WebRtcMetronome` changes nothing. Because the transformed frame goes back into Chromium's receiver, the tee also delays Chromium's own path: its jitter-buffer delay rises from 0.7 ms to 9.3 ms, and receive to expected display rises from 27.4 ms to 42.6 ms p50. Whenever the native layer is hidden, the user sees that slower path. A transport that hands frames to `submit()` directly (the planned RDX Direct) would remove this hop.

## Gate result

The gate asks for A1 to A3 to pass and for native presentation to be earlier at p50 by at least half the harness display's refresh interval: 4.2 ms at 120 Hz. It compares `presentedTime`, which the OS reports, with `expectedDisplayTime`, which Chromium estimates.

**Result: passed on the harness display, with `displaySyncEnabled` off. Not met on the 60 Hz viewer Mac.**

The honest baseline is Chromium without the tee, because attaching the tee slows Chromium's own path (see the metronome finding). All numbers are p50 / p90, in ms, from `receiveTime` (the last packet of the frame) to presentation.

| Harness display, 120 Hz | Native, sync off | Chromium, no tee | Gain |
| --- | --- | --- | --- |
| Session A | 17.6 / 24.0 | 27.4 / 28.8 | 9.8 |
| Session B | 16.3 / 22.9 | 33.1 / 44.7 | 16.8 |
| Round 1 (alternating runs) | 17.4 / 24.3 | 32.0 / 36.6 | 14.6 |
| Round 2 (alternating runs) | 16.4 / 23.6 | 28.0 / 29.6 | 11.6 |
| Production addon (final) | 17.2 / 24.1 | 36.2 / 37.0 | 19.0 |

- Paired over the same frames against Chromium *with* the tee, the gain is 23.3 to 23.7 ms. That number includes the tee's penalty on Chromium, so it is not the headline.
- With display sync off, `presentedTime` is off the 8.33 ms grid, and so are Chromium's own expected-display and frame-callback times whenever such a layer is on screen (on-grid share 0.02 to 0.06, against 0.97 to 1.0 without it). The display has variable refresh, so off-grid times can be real on-glass times. If they were composite times instead, the expected correction is half a period, 4.2 ms. Every gain above stays at or above 4.2 ms after it.
- With display sync on, the brief's configuration measured slower: decoded to presented took about two refreshes (21.3 ms p50), native was 31.5 ms p50, at or behind Chromium without the tee.

| Viewer Mac, 60 Hz fixed | p50 / p90 |
| --- | --- |
| Native, sync off | 18.4 / 27.6 |
| Chromium, no tee | 23.9 / 24.9 |
| Chromium, with the tee | 56.4 / 68.4 |
| Native, sync on | 47.7 / 48.4 |

- The gain before any correction is 5.5 ms, below this display's 8.3 ms. The display's refresh is fixed, so an off-grid `presentedTime` (on-grid share 0.38) cannot be scanout; pixels appear at the next refresh, on average half a period (8.3 ms) later. With that correction the native path is neutral or about 3 ms worse.
- While the tee is attached, every moment the native layer is hidden (resize, recovery, before the first key frame) shows Chromium's slower path: 16 to 32 ms worse than today on this display.

This is the opposite of the brief's expectation that a 60 Hz viewer would show a larger gap. The tee's metronome cost is fixed, and the native path waits longer for the refresh. The viewer therefore enables the presenter by default only on displays with variable refresh; see [Fallback rules](#fallback-rules).

### Other spike measurements

| | Harness display | Viewer Mac |
| --- | --- | --- |
| Tee hop, `receiveTime` to worker | 8.8–9.9 / 15.6–16.0 | 9.6–10.0 / 15.3–15.8 |
| Chromium jitter buffer, without / with the tee | 0.6 / 9.1–9.5 | 0.5 / 9.0–9.7 |
| Worker to main process | 0.0–0.17 / ≤0.23 | 0.0 / ≤0.07 |
| `submit()` on the main thread | 0.01–0.02 | 0.01 |
| Native decode (VideoToolbox, BGRA) | 1.6–2.2 / 2.0–2.7 | 1.1 / 1.3 |
| Decoded to presented, sync off | 4.7–5.0 / 8.3–9.8 | 6.4 / 14.8–15.7 |
| Frames replaced before render (stale) | 1–6 per ~1300 | not recorded |
| Drawables never presented | 4–13 per ~1300 | 3–9 per ~1100 |

The final run with the production addon (1214 frames, harness display) matched these: worker to main 0.21 / 0.27 ms, `submit()` 0.02 ms p50, decode 2.0 / 2.6 ms, decoded to presented 4.9 / 9.1 ms, no stale frames, 12 drawables never presented, no decode errors, gaps or key-frame requests. Its `submit()` p90 of 0.27 ms includes writing the first 240 frames to disk for the parser test.

- **CPU at 60 fps:** the main process rose by about 2.2 to 2.7 % of one core with the presenter. The GPU and renderer (Tab) processes changed less than the harness sender's own encoding varies between runs, so no difference is claimed for them.
- **Colour:** for black, white, red, green, blue and mid-grey patches, the decoder's own output (the addon's probe-rect luma) matched Chromium's `<video>` readback within 0.1 code values on both Macs. VideoToolbox applies the stream's matrix; streams without a colour description are tagged BT.601 limited range, as the host converts. An own-window capture includes the display's colour conversion (the blue patch's red channel read 38 against 1 on the viewer Mac), so capture RGB cannot serve as a ±2 check.
- **Text at 1:1:** the native layer against Chromium's `<video>` over a static text region was 52.2 dB (viewer Mac) and 55.5 dB (harness display). Against the source canvas both paths scored the same, 29.8 dB and 18.2 dB, limited by the sender's encoder.
- **Layering:** an own-window capture includes the presenter's Metal layer but not Chromium's content. With `<video>` hidden, the capture showed the moving picture in the video area and the window background in the masked hole, so the mask cuts the native layer. Whether the layer sits above Chromium's content on screen could not be captured; the view order says it does, and seeing it remains a hands-on check.

## Direct media harness results

The harness in Direct media mode, replaying P2's text-and-motion frame directories (§13.8, 152 frames each, one key frame) through `dm_replay send --fps 60 --loop 20` over UDP loopback into the production addon, shown 1:1:

```sh
open -n -W node_modules/electron/dist/Electron.app --args "$PWD/native/presenter-harness" --mode=direct \
  --frames=<dir> --width=640 --height=414 --loop=20 --measure=25 --out=/tmp/direct.json --seconds=150
```

Windows were 640×414 points for 1280×828 and 1280×827 points for 2560×1654 on the build Mac (backing scale 2), and 1280×828 on the viewer Mac (scale 1). Each run covers 1500 to 1504 frames from a 25 s measurement window, with the journal drained every second. Numbers are p50 / p90 in ms on the addon clock. Ranges span the runs listed. The build Mac was shared with other agents' builds.

- Build Mac, 1280×828: `direct-1280` and `direct-1280b` with A3, and one run with A3 off and `sample` attached, which sets the low end of the ranges.
- Build Mac, 2560×1654: two runs with A3.
- Viewer Mac, 1280×828: two runs with A3.

| Stage | Build Mac, 120 Hz variable, 1280×828 (3 runs) | Build Mac, 120 Hz variable, 2560×1654 (2 runs) | Viewer Mac, 60 Hz fixed, 1280×828 (2 runs) |
| --- | --- | --- | --- |
| Replay send, first to last shard | 0.12–0.20 / 0.26–0.37 | 0.17–0.19 / 0.32 | 0.10 / 0.17 |
| Last shard sent to received | 0.08–0.09 / 0.22–0.27 | 0.09 / 0.26 | 0.05–0.06 / 0.14–0.15 |
| Complete to the frame callback (endpoint hand-off) | 0.04–0.05 / 0.06–0.08 | 0.05–0.06 / 0.08 | 0.03 / 0.05 |
| Complete to decoded (parse, the one copy, queue, decode) | 1.95–2.79 / 3.04–3.19 | 4.85–4.92 / 5.25–5.35 | 2.45–2.52 / 2.83–2.85 |
| Decoded to presented | 2.78–4.45 / 3.78–5.08 | 4.92–4.94 / 5.45–5.52 | 8.17–8.78 / 15.2–18.0 |
| Presented to glass | 0 (variable refresh: glass is the presented time) | 0 | 9.47–10.17 / 15.5–15.8 |
| Complete to glass | 4.80–7.24 / 6.59–8.18 | 9.84 / 10.60–10.95 | 21.6–21.8 / 29.4–30.8 |
| Frames replaced before render, drawables never presented | 0, 0 per ~1500 | 0, 0 | 0, 0 |
| Main-process CPU, % of one core (absolute) | 9.5–13.3 | 13.2–13.5 | 9.3–9.4 |

- Every journalled frame was decoded and presented. There were no decode errors, no key-frame requests from the addon and no loss events. The replay's one key-frame request per run came from the host controller, not from the addon.
- The Chromium-encoded frames that `--dump` wrote (1500 frames at 1280×828, one run) gave complete to presented 6.81 / 8.28. The 2560×1654 dump cannot be replayed. It has only two key frames, of 925 KB each. After the host's first key-frame request, the replay found its admission gate closed at every key frame and skipped every loop.
- **Against the tee on the harness display.** The tee's receive to presented was 16.3–17.6 / 22.9–24.3 for a 1670×1080 stream. Direct media's last packet to presented is 4.8–7.2 / 6.6–8.2 at 1280×828. That is about 10 ms lower at p50 and 16 ms lower at p90. The tee's decode was 1.6–2.2 / 2.0–2.7 and its decoded to presented 4.7–5.0 / 8.3–9.8. Those stages are of the same order here, at a different stream size. What is gone is the tee's 9 ms metronome hop.
- **The 60 Hz fixed display.** Only 4 of 1500 presented times fell on a refresh: with display sync off, `presentedTime` lands between refreshes, and glass adds about 10 ms p50.
  - To presented, the two paths compare like this: Direct media 10.7–11.1 / 17.8–20.2, the tee 18.4 / 27.6 (native, sync off).
  - To glass, Direct media takes 21.6–21.8 / 29.4–30.8. On this display, Chromium without the tee measured 23.9 / 24.9 to its own display estimate. Direct media to glass is ahead at p50 and about 5 ms behind at p90.
- **CPU.** The tee's 2.2–2.7 % was a delta over a WebRTC session. Direct media's figures are absolute, from a harness with no WebRTC session, and the main process now also runs the endpoint. A 4 s `sample` of a 1280×828 run found these threads busy: receive about 0.6 %, decode queue about 0.5 %, Metal's completion queue about 1.3 %, JavaScript about 1 %. The rest of the Electron metric is unattributed.
- **A3 with the Direct media layer shown** passed as it did for the tee:
  - `hitTest:` returned `RenderWidgetHostViewCocoa`.
  - Pointer, wheel and key events reached the page.
  - A click in the masked hole reached its element.
  - The first responder did not change.

  The cursor check is partial, as before.

Fault runs used 1280×828 on the build Mac, with A3 off. Each fault started 3000 ms after PRESENTING. Detection is `terminal_ms − fault_onset_ms`.

| Fault | Reason | Detection |
| --- | --- | --- |
| `drop_all` | `liveness_timeout` | 599 ms |
| `drop_ratio:40` | `loss_storm` | 264 ms |
| `size_ceiling:1000` | `liveness_timeout` | 596 ms |
| `decode_error` | `decode_failure` | 51 ms (3 frames) |

In each run the layer stayed shown with its last frame after the failure. It hid by itself 0.98–1.09 s later, sampled every 50 ms; the harness never hides the layout. Every run, fault or not, ended with `destroy()` while `dm_replay` was still sending.

## Round 5: the present path

Measured on the viewer Mac (60 Hz fixed KVM display, backing scale 1) with the Direct media harness, a 1280×828 window showing the 1280×828 frame directory 1:1 at 7 fps (the pace of desktop changes), 40 s per run. Numbers are p50 / p90 in ms on the addon clock unless stated; "slow" is the share of presented frames with decoded to presented over 17 ms. The harness's `presentedTime` on this display is WindowServer's composite time, so absolute glass numbers here need care; A/B comparisons between runs are valid.

### What the present path costs, and the settings that were tried

The presenter's own work, decoded to the command buffer completing, is about 1.5 ms (render block 0.04, `nextDrawable` 0.06, GPU 1.5). The rest of decoded to presented, 6.5 to 7.6 ms at p50, is between GPU completion and `presentedTime`: WindowServer's immediate path for a display-sync-off layer. Frame rate does not change it.

| Setting (2 alternating runs each, 530 frames) | Decoded to presented, p50 / p90 / p99 | Slow | Verdict |
| --- | --- | --- | --- |
| Shipped: display sync off, 2 drawables, masked container, own view | 8.6 / 12.4 / 49.1 | 7.2 % | stays |
| Display sync on | 25.5 / 31.4 / 33.2 | 98.7 % | rejected |
| `presentsWithTransaction` (present in a transaction) | 25.4 / 31.7 / 33.6 | 99.8 % | rejected |
| Simple fullscreen window, sync off, no mask (1920×1080) | 13.1 / 18.1 / 42.3 | 13.2 % | rejected (sync on: 33.4 / 46.5) |
| 3 drawables | 8.4 / 11.7 / 42.0 | 5.8 % | noise |
| Taking the next drawable ahead of time | 8.5 / 18.4 / 50.8 | 10.8 % | noise |
| Publishing the frame before the probe's luma read (render first) | 8.3 / 11.0 / 30.3 | 3.6 % | noise |
| No mask | 8.2 / 13.9 / 46.9 | 8.5 % | noise |
| Layer colour space nil, or the display's | 8.6 / 12.1 / 56.0; 8.3 / 11.7 / 38.2 | 7.0 %, 4.9 % | noise |
| The layer in a borderless child window | 8.5 / 11.3 / 31.9 | 3.4 % | noise |
| Another window animating at 60 Hz on the display | 16.2 / 31.8 / 48.4 | 46.4 % | the load that matters |

Base and variant runs alternated; run-to-run variation of the slow share in identical runs is 1 to 18 %. A 64×64 display-sync-off `CAMetalLayer` probe on the same display took 6 to 9 ms from commit to `presentedTime` when opaque and 35 to 43 ms when not opaque, in every state: the presenter's layer is opaque, and anything that made WindowServer treat it as non-opaque would lose the immediate path.

### The decode backlog rule

After a link blackout of 80 to 91 ms (a host on Wi-Fi) about seven busy frames arrive back to back. The old rule (more than 4 jobs waiting) dropped them and forced a key frame each time; in the simulator's Wi-Fi-busy case it forced about 290 key frames in 150 s at a limit of 4, 45 at 8 and none at 16. The rule is now time-based (`direct-media-backlog.h`, both platforms): exceeded when the oldest job not yet handed to the decoder has waited DECODE_BACKLOG_WAIT (100 ms), or when more than DECODE_BACKLOG_MAX_JOBS (16) wait. Seven jobs at once with 4.7 ms serial decode never exceed it; 13 ms arrivals with 30 ms decode exceed it once the oldest job has waited 100 ms. Everything else is unchanged: jobs decode in order, only the newest decoded frame is presented, an exceeded backlog drops the queued non-IDR jobs (macOS: every queued job, through a new generation), resyncs and asks for one key frame (`decode_backlog`), an IDR ends a backlog, and on macOS an IDR is dropped only when 16 jobs are already queued. Jobs a resync made stale leave the count at once, so the first frames after the IDR cannot start another resync while stale jobs drain.

### NV12 decode

VideoToolbox outputs NV12 in the range of the format description (`420YpCbCr8BiPlanarVideoRange` or `FullRange`), and the fragment shader converts: two `CVMetalTexture`s from the one texture cache (R8 luma, RG8 chroma), luma nearest at 1:1 and linear when scaled, chroma bilinear with the shift its siting needs (H.264's default, left, sits chroma on even luma columns: half a luma pixel to the right of the plain mapping; `kCVImageBufferChromaLocationTopFieldKey` when present), then the matrix VideoToolbox attached (`kCVImageBufferYCbCrMatrixKey`: BT.709, BT.2020, SMPTE 240M; BT.601 when absent or unrecognised, and untagged streams are tagged BT.601 limited as before) and the range. The conversion is `ConversionFor` in `decoder-state.h`, tested against the encoder's forward equations. Direct media streams are tagged BT.709 with the sRGB transfer (`docs/direct.md` §8.1); like VideoToolbox's BGRA output, the shader applies no transfer curve.

| Complete to decoded (parse, copy, queue, decode), 7 fps | r5-base, BGRA | NV12 | Change |
| --- | --- | --- | --- |
| 1280×828, 2 runs each, 560 frames | 3.53 / 3.92 | 2.46 / 2.78 | −1.07 |
| 1920×1080 (Chromium's frames, window 1280×720), 2 runs each | 4.40 / 4.81 | 2.64 / 2.98 | −1.76 |
| Tee decode (submitted to decoded, 60 fps, 1236×800) | 1.15 / 1.49 | 0.62-0.69 / 0.79-1.13 | −0.5 |

Quality (run mode, the tee, 1236×800 at 1:1, 2 runs per arm; the tee and Direct media share the decoder and the drawing):

- Text: the native layer against Chromium's `<video>` over static text, 52.22 dB with BGRA and 53.70-53.71 dB with NV12; against the source canvas 29.78 and 29.76-29.81 dB (limited by the sender's encoder).
- Colour patches: an own-window capture of the native layer is within 1 code value of the BGRA path's for black, white, red, green, blue and mid-grey (the largest difference, 0.9, in blue). That capture includes the display's colour conversion, so it is compared between the two paths, not against the source (its blue patch reads red 38 on both).
- The probe's luma is the Y plane's mean, limited range rescaled to 0-255. For neutral patches it matches the BGRA path within 0.2 (black 1.2 against 1, grey 126.9 against 127, white 255) and the source within 1.2, so the latency probe's midpoint means what it did. For saturated colours it is the stream's own luma (Chromium tags its stream BT.709: red reads 54.7, not the BT.601 luma of the RGB, 76.8); the probe uses only black and white.

### The glass clock

The old clock extrapolated the newest display-link stamp with the rate-scaled period (`videoRefreshPeriod / videoTimeScale / rateScalar`). A probe of the display link on this display, with a 20 Hz display-sync-off layer presenting (`dlprobe`, 60 s after a 3 s calm start): in 90 % (7 fps presents) and 95 % (60 fps) of callbacks the stamp was not one nominal period after the one before; the rate-scaled period read 11.3 to 30.6 ms against a nominal 16.680 ms (non-nominal by more than 0.5 % in 79 % and 90 % of callbacks), and the stamps' phase against the nominal period was close to uniform. On the idle desktop the same link is exact: spacing 16680.3 to 16680.5 µs, the phase within 17 µs over 6.7 s. Glass times from the old clock were off the grid (successive glass times on one lattice of nominal periods: 0 to 3 % of steps) and up to 23 ms after the presented time.

A median of the last 16 stamps' phases, however gated, does not recover the grid from such stamps: against the grid the link showed before the first present, it was off by 3.6 to 4.3 ms at p50 and 6.8 to 7.9 ms at p90 in both traces. The clock therefore learns the grid only from calm stamps and holds it otherwise:

- the period is the display's nominal one (`CVDisplayLinkGetNominalOutputVideoRefreshPeriod`, else `videoRefreshPeriod / videoTimeScale`), never rate-scaled;
- a stamp is calm when it follows the one before by one nominal period and lies on the nominal lattice through the oldest of its run's last 16 stamps, each within 5 µs plus the drift of a display GLASS_CLOCK_OFFSET (50 ppm) off its nominal period against the host clock (this one: 2.6 ppm), so up to 17.5 µs over 15 periods at 60 Hz. The second test catches a link slewing back to the grid (below): over 8 spacings at 60 Hz it rejects a steady slew of more than 1.46 µs per refresh, while a display within 50 ppm stays calm. A display more than about 87 ppm off would look like such a slew: no run of 8 once the layer presents, and the held grid drifting by its offset each refresh; the grid's phase is the circular median of the last 16 calm stamps of a calm run (relative to the newest, so a wrap cannot split them);
- otherwise the grid learned last is held and extrapolated with the nominal period. GLASS_SEED_REFRESHES (3) calm spacings learn the first grid, but only until the presenter's layer presents: the render queue tells the clock before it commits a drawable, ahead of any stamp that drawable can disturb (the link prepares refreshes about 24 ms ahead). From then on every grid needs GLASS_CALM_REFRESHES (8), the first one too: after another display, a mode change, or a first drawable that came before the seed. While a sync-off layer presented, the two traces show calm runs of up to 4 spacings (5 stamps), 4 of the 5 runs of 3 or 4 spacings 0.8 to 6.2 ms off the grid, and none of 8;
- glass is the first grid refresh at or after the presented time, a presented time within GLASS_ON_GRID_TOLERANCE (20 µs) after a refresh being that refresh (itself), so presented to glass is in [0, period + 20 µs); a new nominal period or another display starts over, with glass unknown (null) until the new grid is learned; glass is also unknown when no display-link callback came for a second; on a variable-refresh display glass is the presented time.

**Phase evidence.** Successive glass times on one nominal lattice (the table below) show consistency, not phase: glass from a grid learned at a wrong phase stays on one lattice too. The phase was checked by replaying display-link traces through the clock, with the grid forgotten while the layer presents (as another display or a mode change does), against the grid the link showed before the first present (fitted with the calm link's own period, 16680.37 µs):

- the two traces above (`dls`, presents at 7 and 60 Hz to the end, grid forgotten at 3.5, 10, 20, 30 or 45 s): the previous rule, 3 calm spacings for any first grid, learned grids 0.8 to 1.8 ms off in 5 of the 10 cases (1 µs off in one more) and held them to the end; the clock now leaves glass unknown to the end in all 10;
- `burst_probe` traces (one process: the display link and a 1280×828 opaque display-sync-off layer; 3 s calm, then 3 s bursts at 7 or 60 Hz separated by pauses of 200, 400, 600 and 2000 ms, three times, then 5 s idle; 3 runs): the previous rule learned grids up to 7.2 ms off after a forgotten grid; the clock now learns one only after a pause, 0 to 5 µs off, or 96 µs for one learned at the tail of a slew. Pauses of up to 0.86 s never gave 8 calm spacings: after presents stop the link slews back to the grid over 1 s to more than 5 s. Two of six 2-s pauses gave a grid (1.3 and 1.6 s after the last present, replaying the clock as built), and one of the three 5-s idle ends;
- one 60 Hz burst run shows why calm also needs the lattice test: while presenting, the link slewed for 3.8 s with every spacing 1.8 to 4.5 µs short of nominal, 0.9 to 0.3 ms off the grid. With the per-spacing test alone, those stamps replaced a correct grid (glass off by 0.35 ms at p50 and 0.87 ms at most over that run). With the lattice test, every replayed case keeps glass within 0.19 ms of the pre-present grid, all of it the hold's drift over these 52 to 68 s traces (next paragraph), or unknown.

So after another display, a mode change or a first drawable that came before the seed, glass stays unknown (null) while presents continue, possibly for the rest of a session that keeps presenting; it is not taken from a disturbed or slewing link. At startup the seed comes first when the first drawable follows the display link's start by more than about 4 refreshes (67 ms at 60 Hz).

The assumption is that the physical scanout grid of a fixed-refresh display is the one the link shows while calm; there is no photodiode here to confirm it. The nominal period differs from the calm link's own spacing by about 0.044 µs per refresh (about 2.6 µs per second, 0.16 ms per minute of hold).

| Presented to glass, 7 fps | r5-base clock | New clock |
| --- | --- | --- |
| Idle, 2 runs | 8.75 / 14.31, max 23.07 | 5.23-6.15 / 12.9-13.3, max 14.6 |
| With a 60 Hz window animating | 8.91 / 14.20, max 17.25 | 2.81 / 12.40, max 13.87 |
| Successive glass times on one nominal lattice (20 µs) | 0-2.5 % | 99.6-100 % |

A first version that also needed 8 calm stamps to learn the first grid learned none in 2 of 5 harness runs (the first drawable 50 ms after the presenter was created), leaving glass null throughout; with 3, all 4 runs without a lead since (3 idle at 1280×828, 1 at 1920×1080) learned it, and every glass time of theirs fell on one lattice. With the layer-presents rule and the lattice test, in 16 of 18 more runs without a lead (2 idle, 16 with the probe's key or move inputs) every measured frame had a glass time, all on one lattice; in the other 2 no measured frame had one. The journal starts after the warm-up, so the first drawable itself is not seen: the inference is that in those 2 it came before the seed, since at 7 fps no run of 8 calm spacings appears while presenting. In a session the presenter is created when the video track arrives and Direct media is offered only once a WebRTC frame is displayed, so the harness now waits 300 ms before offering by default; in 6 runs with that lead every measured frame had a glass time.

### Present-path stamps

`render_ms`, `drawable_ms` and `gpu_done_ms` (see [Direct media](#direct-media), Journal) split decoded to presented into decoded to render, render to drawable, drawable to GPU done and GPU done to presented; the harness summary (`direct-summary.cjs`) reports them and the slow share. On this display, idle: 0.04 / 0.05, 0.06 / 0.07, 1.49 / 1.80, 6.91 / 10.73. In every one of the 951 slow presents of these runs, GPU done to presented took more than 15 ms, and decoded to GPU done at most 3.1 ms: the time is WindowServer's.

### The session present penalty

In baseline sessions 22 to 72 % of Direct media's matched change frames took more than 17 ms from decoded to presented, against 3 to 16 % in idle harness runs. Three explanations were open: (a) the viewer's page composites around each trial (overlay fades, timers, the cursor, layouts with new holes that change the mask); (b) a session configuration loses the immediate path (the mask with holes, the container, hide and show, anything non-opaque); (c) other windows or GPU work on the viewer's display.

The harness reproduced the session page (`--page=session`, above) and the probe's inputs (`--trials`), alternating with the plain page:

| Slow share (runs) | Plain page | Session page |
| --- | --- | --- |
| key, 4 runs each | 6.3 % (14.4, 1.1, 5.7, 3.9) | 11.4 % (14.2, 12.3, 12.8, 6.4) |
| click, 4 runs each | 10.7 % (5.0, 9.9, 18.0, 9.9) | 13.5 % (12.9, 14.5, 7.5, 19.2) |
| move, 2 runs each | 13.7 % (7.5, 19.9) | 18.8 % (10.3, 27.3) |
| no inputs, 2 runs each | 12.9 % (18.2, 7.5) | 7.3 % (8.6, 6.1) |

- The session page sent 7 or 8 layouts per run, all in its first 5 s (the intro peek and tip fading out, 4 holes down to 1), and none around trials: the probe's inputs at the activation point never reveal the toolbar or change a hint, and a mutation that leaves the geometry unchanged sends nothing. Its idle runs, with the mask's holes, were no slower than the plain page's, so (b) through the mask, the container or the hole changes does not show here.
- With inputs, the session page's pooled slow share in these runs was 2.8 points higher than the plain page's for click, within the acceptance's 5, and 5.1 points higher for key and for move, outside it. Run-to-run variation is large (identical plain key runs: 1.1 to 14.4 %), so more alternating pairs were run (a 152-frame directory of the same size, 136 measured frames per run, no other change):

| Slow share, follow-up pairs | Plain page | Session page | Session − plain, per pair |
| --- | --- | --- | --- |
| key, 4 pairs | 11.6 % (16.2, 12.5, 12.5, 5.1) | 8.5 % (11.8, 6.6, 8.1, 7.4) | −4.4, −5.9, −4.4, +2.3 |
| move, 4 pairs | 8.6 % (13.2, 3.7, 5.9, 11.8) | 7.0 % (3.7, 7.4, 13.2, 3.7) | −9.5, +3.7, +7.3, −8.1 |

- Over all 8 key pairs, session minus plain was −5.9 to +11.2 points, 4 pairs each way, +1.0 on average; over all 6 move pairs, −9.5 to +7.4, 4 up and 2 down, +0.6 on average. So for key and move the result is inconclusive: the harness shows no page effect at its resolution, but cannot exclude one of a few points, as variation between identical runs is about as large. No page change was made, and item 5 stays open for these two modes. Neither page came near the baseline's 22 to 72 % without other load.
- The GPU split does not explain the key-mode difference. Of the first 29 runs with the new addon, the 5 in which the GPU finished the presenter's command buffer in under 1.1 ms at p50 (against 1.35 to 1.60 ms in the other 24) had 14.5 to 27.3 % slow presents, 19.8 % on average, against 10.0 % in the others. But none of them was a key-mode run (all 16 key runs: 1.35 to 1.53 ms), and the split does not detect other windows: the run with a 60 Hz window animating had a usual split (1.45 ms) and 35.7 % slow presents. What the harness did show is that one window animating at 60 Hz took the plain page to 27 to 46 %, within the baseline's range: (c) is the one mechanism shown to reach it, and (a) at a few points is not excluded.

For the Measure stage: keep other windows off the viewer's display and record which windows were on it, compare runs only with the same display state, and record the slow share and the four present-path splits per run. The drawable to GPU-done split does not tell whether other windows were animating.

### CAMetalDisplayLink

Not attempted this round (optional; a macOS 14 `CAMetalDisplayLink` with `preferredFrameLatency` 1). No code and no numbers. The variable-refresh work below chose against it.

## Variable refresh

The host samples a 120 Hz display at up to 120 fps (240 in a Direct session without a WebRTC peer), so on a ProMotion viewer the viewer's display is the ceiling. The presenter presents each frame as it decodes on a display-sync-off layer, but Core Animation chooses a ProMotion display's refresh from what the app asks for, and a window that only presents drawables may be refreshed at less than the stream's rate.

**What Apple documents.** "Core Animation arbitrates the animations it presents onscreen and determines the refresh rate", and an app gives it hints through a display link's `preferredFrameRateRange`; "you can't force a ProMotion display to show your content at any specific rate", and higher rates cost power ([Optimizing iPhone and iPad apps to support ProMotion displays](https://developer.apple.com/documentation/quartzcore/optimizing-iphone-and-ipad-apps-to-support-promotion-displays)). `CADisplayLink` and its `preferredFrameRateRange` exist on macOS from 14, made by `NSView`, `NSWindow` or `NSScreen` `displayLinkWithTarget:selector:`; the view's link follows the view to another display and is not called while the view is on none (SDK headers, macOS 27 SDK). `CVDisplayLink` is deprecated from macOS 15, with those three as the replacement. `CAMetalDisplayLink` (macOS 14) asks the app for a frame in its callback, at a time set by `preferredFrameLatency`: it renders on the link's schedule, not on decode.

**The choice: keep presenting on decode, and add a display link that only asks.** Present-on-decode with display sync off was measured as the lowest-latency setting here ([Round 5](#round-5-the-present-path); display sync on and presenting in a transaction cost 17 ms at p50). A `CAMetalDisplayLink` would make each frame wait for the link's callback, which is what display sync on measured, so it was not built. Instead, from macOS 14, the AppKit part keeps a `CADisplayLink` of the presenter's view (`RDXFrameRateLink` in `appkit-display.mm`) that presents nothing and only asks; macOS 13 keeps the old behaviour.

- **The hook.** The layer stack's Metal layer is an `RDXMetalLayer`, whose optional `drawn` block runs each time `draw:drawable:` presents a drawable (`video.h`, `video.mm`: one call after the commit). The tee and Direct media both draw through it, so both are followed; the AppKit part sets it while the view shows the layer and clears it at removal.
- **The rule** (`src/frame-rate-hint.h`, `FrameCadence`): the stream's rate is the frames drawn over the last 500 ms; while it has at least two frames there and the newest is under 250 ms old, the link asks for a minimum of 60 Hz and a preferred and maximum rate of `NSScreen.maximumFramesPerSecond`. Preferred is the screen maximum while frames arrive, whatever the incoming rate, because the latency to the glass is set by the refresh, not by the incoming rate: a frame waits for the next refresh, so a stream at 30 or 60 fps still reaches the glass up to about 8 ms sooner on a 120 Hz panel than at a preferred 60 Hz. A display whose refresh does not vary, or whose maximum is 60 Hz or less, is never asked.
- **The viewer's frame-rate cap.** A shell that caps the stream (the RDX app's saved frame-rate cap, `viewer-settings.json`) tells the presenter with `rdx_presenter_set_frame_rate_cap`; the cap rides on the stack's `RDXMetalLayer` (`frameRateCap`), and each ask takes the lower of it and the screen maximum for the preferred and maximum rate, with a minimum of 60 Hz or the cap where that is lower. A stream capped at 60 fps has a 120 Hz panel asked for 60, not for 120; 0, the display maximum, asks as above. The macOS app sets it from the saved setting as a session's presenter starts; the iOS app has no cap setting, so its presenter asks for the screen maximum.
- **Power.** The link starts paused, and pauses again when the newest frame is 250 ms old or only one frame lies in the window, so a still screen (the host's refresh of it about once a second included) never holds the display above what it would choose by itself. The next frame drawn wakes it once (one dispatch to the main thread per sleep, not per frame); on a display it cannot ask, frames wake it no more until the window moves to another display or the screens change.
- **Glass stamps stay on the `CVDisplayLink`.** The glass clock's calm and lattice rules were measured on its stamps, on its own thread, at every refresh ([The glass clock](#the-glass-clock)). The new link fires at the rate it asks for, on the main run loop, and pauses when the stream is still, so its stamps would neither come every refresh nor keep the grid; on a variable-refresh display glass is the presented time anyway. Moving the stamps off the deprecated `CVDisplayLink` needs the clock measured again on a `CADisplayLink` running at the display's rate, and stays open.
- **iOS.** The UIKit part's stamp link follows the same rule on a variable-refresh screen (`preferredFrameRateRange` at the screen maximum while frames arrive, paused while still). The app's `Info.plist` already sets `CADisableMinimumFrameDurationOnPhone`.

Tests: `node native/presenter/test-presenter.mjs` checks the rule (the range for streams at 30, 60, 90, 120, 144 and 240 fps, a still stream and its single wake, the host's once-a-second refresh never asking, a fixed display never asked and its frames not waking the link, and the cap set through `rdx_presenter_set_frame_rate_cap`: 60 on a 120 Hz panel asks for 60, 0 for 120) and that the stack's layer is told of each drawable it presents. The AppKit and UIKit links themselves have no test without a window.

**Not measured.** This viewer Mac has a fixed 60 Hz display, so nothing here has been seen on ProMotion hardware: whether a windowed display-sync-off layer is held below 120 Hz without the link, whether the link raises it, the presented-time cadence and `dm_decoded_to_present` at 120 fps, and the power of a still session are all to be measured on a ProMotion Mac. The iOS change is compile-checked only.
