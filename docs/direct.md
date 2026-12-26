# RDX Direct: native media and input path

This document is the normative specification of RDX Direct, the direct media path: encoded frames go from a host-owned hardware encoder over RDX's own authenticated, encrypted UDP transport to native receive, native decode and presentation on arrival, never through Chromium's media pipeline, together with a low-latency input lane. It states targets, wire formats, interfaces and state machines. Measured results are recorded in `docs/latency.md`; this document keeps only the few that justify a rule.

Conventions:

- "Must" is normative. Integers are big-endian and unsigned unless stated. `u48` is six bytes.
- Times are microseconds (`_us`) or milliseconds (`_ms`). "Host clock" and "viewer clock" are each machine's monotonic clock: on macOS `mach_absolute_time` (the clock of `rdx_desktop_host_time_us`, `CACurrentMediaTime` and `CLOCK_UPTIME_RAW`), on Windows `QueryPerformanceCounter`, on Linux `CLOCK_MONOTONIC`.
- In code, wire names and preferences the feature is called "direct media" (`dm`), because "direct" already means direct join in this repository.
- Section numbers are stable; code comments and other documents cite them.
- Sections 1 to 18 describe version 1, an attempt beside a WebRTC peer, unless one says otherwise. Version 2, for a session with no WebRTC peer, is section 19, with pointers from the sections it changes. Sound over a version 2 session is section 20.
- Since issue 402 no host runs a WebRTC session or version 1: a macOS, Windows or Linux host serves only `direct` sessions (version 2) and answers any other request `Unavailable`. Sections 1 to 18 stay as the record of version 1 and as the parts version 2 reuses; where they describe a host beside a WebRTC peer, that host no longer exists.

## 1. Goals and latency budget

### 1.1 Goals

1. Video: host encoder → Direct media UDP → native receive → native decode → present on arrival. No jitter buffer, no Chromium metronome, no WebRTC pacer on this path.
2. Input: an optional lane for the existing RDXI input packets with no SCTP head-of-line blocking, 2 ms pointer updates and fast acknowledgement, under the existing lease authorization.
3. Security equal to the session: keys agreed inside the DTLS-protected `rdx-control` data channel of the authenticated session, AEAD on every packet, replay protection, no reply to unauthenticated packets, bounded memory and rate, fail closed.
4. Optional and backward compatible: negotiated per session; old viewers and hosts keep today's path; any Direct media failure returns to WebRTC video within 1 s of its onset without ending the session.
5. Text quality does not regress; viewport-sized capture stays.

### 1.2 Non-goals this round

Audio over a version 1 attempt (a version 2 session carries it: §20), reference-picture (LTR) recovery, spare recovery shards, temporal layers, slice streaming, release-channel enablement, Linux release hosts and Linux beside a WebRTC peer (a Linux development host serves version 2, §23). See §15.

### 1.3 Latency budget

Reference measurements, round 3 final build, LAN with the host on Wi-Fi, the owner's viewer Mac on a fixed 60 Hz display, 1280x800 window, `key/solid` unless stated:

- WebRTC: key press to Chromium's estimated display (`input_to_display`) 64 ms p50 (63-67 across runs), of which press to receive 34 ms and receive to estimated display 28 ms. Chromium's estimate lies on the refresh grid when no display-sync-off layer is on screen (on-grid share 0.97-1.0, `docs/native-presenter.md`).
- Host latency line: input posted to capture presentation (`input_post_to_presentation_us`) 17 ms p50 (15-19 ms across the key, click and text runs), 21-23 ms p90; capture delivery 1 ms p50, 2 ms p90; libwebrtc's VideoToolbox encode 3.75 ms p50 at the viewport-sized capture.
- Native presenter on the same viewer Mac: VideoToolbox decode 1.1 ms p50; decoded to OS-reported presentation 6.4 ms p50 with display sync off. On a fixed-refresh display that OS time is off the refresh grid (on-grid share 0.38), so it is a composite time: the pixels reach the glass at the next refresh, half a period (8.3 ms) later on average.

The headline is therefore measured to the glass: `input_to_dm_glass`, key press to the first display refresh at or after the OS-reported presentation of the Direct media frame (§11.6). On variable-refresh displays the glass time equals the OS-reported time.

Budget for `key/solid`, 1280x800 window, viewport-sized capture, macOS host sampling at 120 Hz, fixed 60 Hz viewer display. S1 and S8 are wired-LAN values; on Wi-Fi both the WebRTC and the Direct media path pay the same air time there.

| # | Stage | Clock | Basis | p50 |
| --- | --- | --- | --- | --- |
| S1 | press → host input posted (`dm` lane) | cross (§11.1) | renderer → main → UDP → host main thread | ≤ 1.5 ms |
| S2 | input posted → capture presentation (responder redraw, WindowServer, capture sampling) | host | measured; Direct media does not change it | 17 ms |
| S3 | capture presentation → capture callback | host | measured | 1 ms |
| S4 | capture callback → encoder submit | host | zero copy | ≤ 0.3 ms |
| S5 | encode, ≤ 1.3 MP, BGRA input | host | 3.75 ms measured, plus up to 1 ms for BGRA input (§8.1) | ≤ 4.5 ms |
| S6 | encoder output → first shard sent | host | FEC and sealing of the first burst | ≤ 0.5 ms |
| S7 | first → last shard sent | host | `key/solid` frames fit one 16-shard burst (≤ 21.6 KB); at 300 Mbps 64 KB takes 1.4 ms and 400 KB 11 ms | ≤ 1 ms |
| S8 | last shard sent → received | cross | wired LAN | ≤ 1 ms |
| S9 | last shard received → frame complete | viewer | | ≤ 0.3 ms |
| S10 | complete → decoded | viewer | 1.1-2.2 ms measured | ≤ 2 ms |
| S11 | decoded → OS-reported presentation | viewer | 6.4 ms measured, display sync off | ≤ 6.5 ms |
| S12 | OS-reported presentation → glass | viewer | half a 60 Hz period on average | 8.3 ms |
| H | press → glass (`input_to_dm_glass`) | viewer | sum of S1-S12: 43.9 ms | ≤ 45 ms |

The relative target comes from the same arithmetic. Press to last shard received is S1-S8, 26.8 ms on wired LAN, against WebRTC's 34 ms press to receive on the Wi-Fi host; that 34 ms includes air time the wired figure leaves out, and on one link both paths pay it. What Direct media removes before receive is the SCTP input hop, the BGRA copy and I420 conversion, libwebrtc's cadence adapter and encoder queue, and its pacer: an estimated 2-5 ms. Receive to glass is S9-S12, 17.1 ms, against Chromium's 28 ms receive to estimated display: 11 ms. The expected gain is 13-16 ms at p50; the target is 12 ms.

Round-5 measurement of S11: 8.6 ms p50 in the presenter harness on an idle desktop at a fixed 60 Hz. The presenter's own work is about 1.5 ms; the rest is WindowServer's immediate path. While another window animates on the same display S11 is 11-16 ms p50 and 25-32 ms p90. The expected receive-to-glass gain over Chromium is therefore about 9-11 ms, on an idle desktop only.

Acceptance targets for the Measure phase:

1. Wired LAN, both Macs on Ethernet: `key/solid` `input_to_dm_glass` ≤ 45 ms p50 and ≤ 60 ms p90.
2. Replaced in round 5 by the pre-registered default-on rule (revision 2) in `docs/latency.md`, judged per platform pair and runtime class (§2.7). Until the wired-interface preference lands (§15; implemented in round 6), the wired-lan class is unmeasured, and a LAN default also needs the Tailscale reference to pass. Round 5 decided OFF (§2.7). The round-4 form of this target was: in every bench mode, the Direct media `input_to_dm_glass` p50 at least 12 ms below the `input_to_display` p50 of the same build with Direct media off, in alternating runs on the same setup, and its p90 not worse.
3. Fallback: every trigger of §12.4 returns a live WebRTC picture within its bound, with the session and input intact, measured with the development fault injection (§8.7, §13.5, §16.6).
4. Quality: settled still-screen text PSNR within 0.5 dB of the WebRTC path at the same size; colour patches within ±2 code values (§16.5).
5. Old peers: a viewer or host without Direct media behaves exactly as before (§3.1).

### 1.4 Terms

- **Attempt**: one DM_OFFER/DM_ANSWER exchange with its keys, socket and threads. A retry is a new attempt.
- **Endpoint**: the `rdx-direct-media` code on one side of an attempt: the host controller (§12.2) or the viewer endpoint (§12.1).
- **Presenting**: the viewer endpoint has passed the RTT gate (§6.1) and shown at least one Direct media frame of the current attempt, or decoded one while the layer was hidden (§9.3).
- **Lane**: the path that carries RDXI input packets, `sctp` (the `rdx-control` data channel) or `dm` (§10).
- **Full-size packet**: HELLO, PING, PONG or VIDEO, each exactly datagram_size bytes (§5.2).
- **Loss event**: one lost frame of which at least one shard arrived, or one maximal run of consecutive frame ids none of whose shards arrived (§7.6).
- **Glass time**: the first display refresh at or after the OS-reported presentation (§11.6).

## 2. Architecture

### 2.1 Ownership

| Piece | macOS host | macOS viewer | Windows viewer | Windows host | Linux host (version 2 only, §23) |
| --- | --- | --- | --- | --- | --- |
| Capability and DM control messages | media worker (`VideoSender`, `ControlMailbox`) | renderer relays bytes; the endpoint in the main-process addon builds and parses them | same as macOS viewer | media thread (`windows_owned.rs`) | the session's media thread (`linux_direct.rs`) |
| Key agreement, UDP socket, protocol threads | `rdx-direct-media` host controller in the host process | `rdx-direct-media` viewer endpoint, statically linked into the addon, in the Electron main process | same as macOS viewer | as macOS host | as macOS host |
| Encoder | Direct-owned VideoToolbox session (`direct_encoder.m`) fed from ScreenCaptureKit pixel buffers | - | - | Media Foundation hardware H.264 MFT fed from Desktop Duplication textures; Microsoft's software H.264 MFT where no hardware one is found (§8.6) | VA-API through `rdx-vaapi`, else the system's Cisco openh264 (never FFmpeg), fed BGRA pictures from `rdx-x11` (§23.3) |
| Decode and present | - | addon: VideoToolbox → CAMetalLayer, display sync off | addon: MF H.264 decoder → D3D11 flip-model swap chain | - | - |
| Input injection | existing main-thread `Controller` through the lane-tagged input mailbox (§10.4) | - | - | existing `PublicInputWorker`, fed by the media thread from the dm sink's own queue (§10.4) | `rdx-x11`'s desktop, fed by the session's pump from the dm sink's own queue (§23.6) |
| Audio, cursor, clipboard, viewport hints, input grants | unchanged: WebRTC and `rdx-control` | unchanged | unchanged | unchanged | over the session (§19); no audio and no cursor |

The Electron main (JavaScript) thread never handles Direct media frames. It relays DM control messages and input packets and forwards layout.

A Windows development host also serves version 2 sessions, with no WebRTC peer, from the same loop as a macOS host (§21), and so does a Linux development host built with `linux-direct-session` (§23).

### 2.2 Data flow

```mermaid
flowchart LR
    subgraph Host
        SCK[ScreenCaptureKit BGRA IOSurface] -->|pixel callback| ENC[Direct encoder: VideoToolbox]
        SCK -->|BGRA copy while WebRTC video runs| VS[VideoSender and libwebrtc]
        ENC -->|Annex-B access unit| HC[rdx-direct-media host: admission, FEC, seal, pace]
        HC -->|admission kick| ENC
        HC -->|RDXI packets from the dm lane| MB[lane-tagged input mailbox, main thread, CGEvent]
        CM[ControlMailbox DM intercept] <--> HC
    end
    HC <-->|UDP: video, pong, acks / hello, ping, feedback, recover, input| RX
    subgraph Viewer
        RX[rdx-direct-media viewer: open, FEC, reassembly] -->|access unit| AD[addon: ingest, decode, present]
        R[renderer] <-->|port: dm_*| M[main process glue] <--> AD
        R <-->|rdx-control: DM messages, grants, cursor, viewport| DC[Chromium data channel]
    end
    VS <-->|WebRTC: audio, rdx-control, paused video| DC
```

### 2.3 Encoder ownership

The macOS host runs its own `VTCompressionSession` (the Direct encoder) fed with ScreenCaptureKit's IOSurface-backed BGRA pixel buffers straight from the capture callback: no Rust copy, no libyuv conversion, no libwebrtc cadence adapter, encoder queue or pacer. libwebrtc's encoder keeps serving the WebRTC path and is not tapped. `native/webrtc`, its patches, the media ABI and the media library are unchanged; no package rebuilds libwebrtc.

Owning the encoder gives Direct media its own bitrate, QP cap, key frames on request, admission and size changes, and a zero-copy input. Tapping libwebrtc would keep both host copies, both conversions and libwebrtc's rate control, which goes blind once WebRTC video stops.

### 2.4 WebRTC video while Direct media runs

1. WebRTC video keeps flowing until the viewer presents Direct media. This is make-before-break.
2. The host pauses WebRTC video only after both the viewer's DM_STATE presenting (on `rdx-control`) and an authenticated FEEDBACK with the presenting flag from the validated address (§5.11) arrived, in either order. The renderer relays the first but cannot forge the second, so a compromised or defective renderer cannot black out the WebRTC picture. While paused the host submits no captures, repeats or retries to libwebrtc and stops copying BGRA out of the capture callback. The peer, its transports, the data channel, audio and the video transceiver stay negotiated. Nothing is renegotiated.
3. On fallback the host resumes: it publishes a BGRA copy of the newest captured buffer into the capture mailbox at once (§8.5), because ScreenCaptureKit delivers only on damage, then resumes normal submission. libwebrtc's reference chain is intact because it received no frames while paused, so no key frame is forced; libwebrtc sends one itself when the capture size changed meanwhile.
4. While paused, Chromium's `<video>` keeps its last WebRTC frame. `media-health.ts` treats missing video bytes as an idle desktop and does not start recovery.
5. On fallback the viewer keeps the last Direct media frame on screen until the first WebRTC frame received after the failure is displayed (§9.3), so the picture never steps back to the stale `<video>` frame.

### 2.5 What stays on WebRTC and rdx-control

Audio stays on WebRTC in its own sync group (a version 2 session has no WebRTC peer: its sound is §20). Input grants, cursor messages, viewport hints, clipboard signaling and DM control messages stay on `rdx-control`. Only video frames, feedback, clock pings and, while the `dm` lane is selected, RDXI input packets use Direct media.

### 2.6 Consumers of `<video>` while WebRTC video is paused

| Consumer | Reads | While Direct media presents | Package |
| --- | --- | --- | --- |
| `input-controller.ts` `imagePoint`, `clampedImagePoint` | `videoWidth`, `videoHeight` | the Direct media frame size (§9.4), also during the fallback hold | P5 |
| `native-presenter-view.ts` `presenterLayout` | `videoWidth`, `videoHeight` | the Direct media frame size, also during the fallback hold | P5 |
| renderer rVFC `frame()`: first frame, `desktop_ready`, input `frame()` | rVFC | unchanged: an attempt starts only after the first WebRTC frame was displayed | - |
| client-owner first-frame transfer gate | displayed flag | unchanged, same reason | - |
| latency probe `stableShade` and `sample` (WebGL readback), `nextFrame` (rVFC) | `<video>` pixels | `dm_sample` and `dm_journal` (§11.5) | P6 |
| development video and session observation | getStats, rVFC | report the WebRTC path only (documented limitation) | - |
| stale frame behind translucent overlays, during resize and after a failure | pixels | `<video>` opacity 0 while presenting and during the fallback hold; the Direct media layer is not hidden during a resize (§9.3) | P5, P3, P7 |
| `media-health.ts` | getStats | unchanged | - |

### 2.7 Channel gating and preferences

- Development channel only, at both ends. Release viewers contain no addon (existing packaging rule) and never offer. Release hosts (`RDX_RELEASE_HOST=1` native builds, `RDX_BUILD_CHANNEL=release`) never answered version 1's capability, and since issue 402 no host does (its predicate, `answers_beside_webrtc`, was removed with it). Version 2 has a predicate of its own, `serves_direct_sessions`, which a release host passes because the release switch `RELEASE_SERVES_DIRECT_SESSIONS` is on (since 2026-10-23, §22).
- Host preference: the development host's user default `RDXDirectMedia` (boolean; absent means on); Windows and Linux hosts the environment variable `RDX_DIRECT_MEDIA` (`"0"` off). Off: the host never echoes the capability, and a Windows or Linux host serves no version 2 session.
- Viewer preference: macOS development user default `RDXDirectMedia` (string; `"1"` on, `"0"` off, anything else or absent: the default below); Windows environment variable `RDX_DIRECT_MEDIA` (`"1"` on, `"0"` off). Integration change: the specification had absent mean on. In the first Measure phase, against the owner's Wi-Fi host, Direct media did not meet the §1.3 relative target in any bench mode and was far slower on large changes (`key/text`, `key/busy`), so it was made opt-in. The switch is the viewer's, so a viewer without a default for the session (below) never offers; hosts keep answering. The tee follows its own rules either way (§2.8). Since round 6, LAN from macOS arm64 to macOS hosts has such a default.
- Default (round 5; superseded for LAN from macOS arm64 to macOS hosts by the round-6 owner decision below, which is not a pass of the rule): Direct media stays opt-in until the pre-registered default-on rule (revision 2, `docs/latency.md`) passes for a platform pair and runtime class. The viewer enforces the default. It uses Direct media by default (offers the capability and starts attempts) only when both hold:
  - the session's authenticated `host_platform`, which comes from `rdx-control` and which the renderer has before it creates the peer connection, names a host platform whose pair passed;
  - the decision covers the runtime class of the selected pair at attempt start.
  An absent `host_platform`, as older hosts send, counts as unmeasured. An explicit viewer preference, `"1"` or `"0"`, always overrides the default. Windows viewers stay opt-in unless their pair passed. A Windows host that treats an absent `RDX_DIRECT_MEDIA` as off is defence in depth only: today's Windows hosts, installed ones included, answer the capability unless it is `"0"`. Until round 6, absent meant off everywhere.
- Default (round 6): `viewer/src/direct-media-default.ts` holds the rule's decision table, keyed by platform pair (`macos-arm64/macos`, `windows-x86_64/macos`, `macos-arm64/windows`), with the values `lan`, `wired-lan`, `tailscale` or `global`. It was empty until 2026-10-02 and now holds one entry, `"macos-arm64/macos": "lan"` (the owner's round-6 decision below).
  - With the viewer preference absent or not `"1"`/`"0"`, main makes Direct media available only when the table has an entry for the viewer's platform.
  - The renderer offers only when the authenticated `host_platform` completes a pair in the table; an absent `host_platform` is unmeasured. It starts an attempt only when the selected remote host candidate is in the covered runtime class: `lan` means outside Tailscale's 100.64/10 and fd7a:115c:a1e0/48, `tailscale` means inside, `global` means either. Otherwise it records the renderer-only reason `not_default` and waits for a pair change (§3.8).
  - `wired-lan` (round 7, prepared and not in the table): the selected pair is covered only when all of these hold: the remote host candidate is in the `lan` runtime class; the host signalled network cost 0 for that candidate (a candidate line without `network-cost` counts as 0; no matching line means not covered), which macOS hosts give wired interfaces and not Wi-Fi (10) or Tailscale (50); and the viewer's local candidate's `networkType` is not `wifi` or `cellular`. Electron 44 reports `unknown` for every local candidate, which is accepted, so on today's viewer the decision rests on the host's side alone; `vpn` is accepted too. If the round-7 Wi-Fi rule decides to restrict the default, the only runtime change is the one entry, `"macos-arm64/macos": "wired-lan"`.
  - `"1"` always offers and starts; `"0"` never does, whatever the table's value.
  - A document whose host is not covered runs without Direct media: the tee where its rules allow, plain Chromium otherwise (§2.8).
  - With the table empty, behaviour is exactly round 5's. After a decision, the only runtime change the freeze allows is one table entry.
- Round-5 decision: OFF for the only measured pair (macOS arm64 viewer, macOS host), in both runtime classes. Every mode was INVALID (desktop checks and host load over their limits), so no pair was counted; wired-lan is unmeasured. Results and the diagnostic numbers are in `docs/latency.md` (Round-5 result). Direct media therefore stays opt-in, and the viewer code is unchanged: absent means off.
- Round-6 decision (build `2577cca`). Two lines, both computed on the same inputs, and the owner's decision, which the viewer follows:
  - Rule as written: **off** for macOS arm64 viewer to macOS host, in both runtime classes. G2 failed: G2(iii) as written is two-sided, and Direct's settled text PSNR is +3.83 dB (1280x828) and +5.99 dB (1920x1240) above WebRTC's, which it reads as outside 0.5 dB (the decision run's own assembly also refused r5-base encoder runs that differed at 1920x1240, 53.49 against 53.55 dB, which left no QUALITY.json). Independently of G2, three groups were INVALID because host load at run end exceeded 4.0 (LAN click/solid, LAN key/busy, Tailscale key/busy). That left wired-lan unmeasured, so LAN fails, and Tailscale no-regression incomplete.
  - G2(iii) ruling (owner, 2026-10-01; revision 3, a post-hoc amendment of a criterion already seen to fail): one-sided. Direct fails only when its settled text PSNR is more than 0.5 dB below WebRTC's at a measured size. With it, and with the encoder deltas taken as the worst case over every pairing of runs (1920x1240: -0.06 dB), G2 passes; the amended evaluator still decides **off** ("no enabling outcome"), because the INVALID groups leave LAN and Tailscale no-regression failing.
  - Owner decision (2026-10-02, post-hoc): **lan**. Direct media is the default on LAN paths from the macOS arm64 development viewer to macOS hosts; Tailscale stays opt-in (its busy mode is a tie, dp50 -2.0 ms [-7.5, +1.3]), and Windows and Linux pairs stay opt-in. The evidence: every evaluated mode passed WIN, NOT-WORSE, TAILS and ROBUST (wired-lan key/solid, key/text, move/solid; Tailscale key/solid, click/solid, key/text, move/solid; dp50 between -13 and -71 ms); the two voided LAN modes also favour Direct diagnostically (click/solid dp50 -14.3 ms [-17.0, -11.4], key/busy -11.8 ms [-15.3, -7.6]); G1 passed; Direct text is 3.8-6.0 dB sharper. All 33 LAN runs were wired-lan at both ends. This is not a pass of the pre-registered rule.
  - Under the decision freeze the only runtime change after the run is the table entry (`a4951bd`); the host and CLI stay on `2577cca`. Confirmed in the default configuration (preference absent): a LAN session ran Direct media on wired-lan, a Tailscale-forced session stayed on Chromium, and `"0"` kept a LAN session on Chromium. Details are in `docs/latency.md` (Round-6 result).
- Round-7 Wi-Fi check (2026-10-02, build `476cc11`): the pre-registered Wi-Fi rule (`docs/latency.md`, Round-7 Wi-Fi rule) decided **keep**. On verified wifi-lan (host forced onto Wi-Fi, viewer wired), Direct media beat WebRTC in every mode (dp50 -16.8, -15.8, -2.5 and -74.0 ms for key/solid, click/solid, key/busy and key/text; dp90 all negative) with 0 Direct fallbacks, so the table keeps `"macos-arm64/macos": "lan"` and `wired-lan` stays prepared and unused. Details are in `docs/latency.md` (Round-7 Wi-Fi result).
- Viewer availability: a development build with the presenter compiled (`RDX_DEVELOPMENT_NATIVE_PRESENTER=1`), macOS arm64 or Windows x64, the addon loaded with `directMediaVersion() === 1`, preference not off. Display refresh is not a condition.
- Development fault injection (§8.7, §13.5): viewer `RDXDirectMediaFault` (macOS user default) or `RDX_DIRECT_MEDIA_FAULT` (Windows environment); host `RDXDirectMediaFault` (macOS host user default) or `RDX_DIRECT_MEDIA_FAULT` (Windows and Linux environment, development channel only). Release builds contain no fault code.

### 2.8 Direct media and the encoded-frame tee

Since round 7 they share a document, so every session gets the best presenter path available to it: Direct media while it presents, the tee wherever its own rules allow whenever Direct media does not, and plain Chromium otherwise. (Rounds 5 and 6 made them exclusive per document; with the round-6 LAN default, §2.7, that took the tee from every macOS arm64 development document without an explicit preference, also where Direct media never ran: Tailscale paths, hosts without Direct media, attempts that never presented, and every fallback.)

- Attaching. The tee attaches by its own rules (`docs/native-presenter.md`), independent of Direct media's availability, offer, coverage or state: the presenter status `available` (variable refresh by default, `RDXNativePresenter` `"1"`/`"0"` overrides), `RTCRtpScriptTransform` present and `host_platform` `macos`. The transform is still set in the same task as `addTransceiver`. Direct media's availability, offer and starts are exactly as in §2.7.
- Ports. The handshake hands the document two MessagePorts in one step, `[main, tee]` (§13.6): the main port carries the status and then DM messages, the tee's port the worker's frames. Main keeps the tee's port only when the status is `available` and the main port only when Direct media is available, and closes the other. A Windows viewer (status `unavailable`) runs Direct media on the main port alone.
- Presenters. The renderer's track report says whether the tee attached. Main creates the tee presenter only when it did and its port is held, and the Direct media presenter when Direct media is available, the tee first and Direct media second, and lays them out in that order every time.
- Layers. One layout report carries the geometry and a visibility flag per layer. Direct media's layer follows §9.3: shown while an attempt runs or holds its last frame, kept through resizes while presenting. The tee's layer shows while the session shows the desktop, the video box is not resizing, and Direct media is neither presenting nor holding its last frame; it is not hidden while an attempt starts, validates or is active, or for attempts that never present. The geometry goes to both; the frame size is Direct media's while it presents or holds (§9.4).
- Cost. The tee delays Chromium's own path (a WebRTC metronome hop and a larger jitter buffer; `docs/native-presenter.md`, the metronome finding) only while its layer is hidden and Chromium's `<video>` is what shows. While Direct media presents the host pauses WebRTC video (§2.4), so the tee attached beside it costs nothing then.
- Freshness. While Direct media presents the tee receives no frames, so its layer keeps a frame from before the attempt. When an attempt that presented ends (main posts its terminal `dm_state`, which starts the renderer's hold, or Direct media's presenter is ended), main records the tee's drawable count, `presented` + `not_presented` (a drawable presented to a hidden layer reports `presentedTime` 0 but becomes the layer's contents). Until that count advances, main keeps the tee's layer hidden even when the layout shows it. It re-checks every 16 ms for at most 1 s after the layout asks to show the tee, and on every tee frame after that, and applies the pending visibility once the count advanced. `<video>`, back at opacity 1 when the hold ends (§9.3), covers the gap. The tee is never destroyed and recreated for this: a new tee needs an IDR, which would force a PLI and a key frame at every fallback.
- Z-order. A presenter view moved itself to the top only when a view that was not a presenter view lay above it (`presenter-order.h`, deleted with the Electron tee; a window now holds one presenter view, which moves to the top whenever it is not the last subview). With main's order, Direct media's view stays above the tee's and both above Chromium's views; the old rule (re-raise whenever not the last subview) would have made the two views re-raise against each other on every layout.
- Failure scope. A malformed tee frame or a tee addon error ends the tee alone. A malformed DM message, a Direct media addon error or the end of Direct media's presenter ends Direct media alone, with the messages of §13.6 to the renderer. The document's end, window loss, recovery and a malformed bridge message (track, layout) end both.
- Hardware (round 7, build `476cc11`, this Mac's fixed-refresh viewer with the tee forced on; `docs/latency.md`, Round-7 presenter and recovery runs): on LAN, Direct media presented beside an attached tee with the tee's layer hidden on every Direct trial, and `RDXNativePresenter` `"0"` attached no tee. After `drop_all` fallbacks the tee matched 23 of 26 Chromium-path trials (24 of 26 in a repeat), one fallback took 968 ms against 900, and the two Direct trials in flight when the fault fired recorded `tee_shown` true. Over Tailscale the tee matched 15 and 14 of 20 trials against 18 required. The variable-refresh viewer run is pending.
- Round-7b reading of those runs (no new hardware):
  - `tee_shown` true is not a glitch. Both trials pressed about 170 and 480 ms after the fault's onset, and the probe read the tee's layer at their 2 s timeout, 1.5 s after the first WebRTC frame and 1.6-1.9 s after Direct media's terminal state. The renderer asks for the tee only when Direct media neither presents nor holds; in the report that ends the hold, main shows the tee before it hides Direct media's layer, which lies above the tee's, so the tee is never visible over a Direct media frame. The raw events carry no layer timestamps, so this rests on that timeline and the code path. The probe now records `tee_shown` only while Direct media's layer shows a frame, presenting or holding (§13.7).
  - The 968 ms fallback: detection (onset to terminal) 568 ms against 565 for the run's other fallback, notice 0.7 ms, and recovery (failure to first WebRTC frame) 399 ms against 74. That trial's receiver statistics show 321 ms of frame assembly, the first resumed frame's RTP packets arriving over 321 ms, and 57 ms of jitter buffer, without NACK, PLI or loss. Assembly precedes the tee's transform, so the tee cannot cause it; its share is the documented cost on Chromium's path while its layer is hidden (about 10-20 ms). Second fallbacks were slower without a tee too (assembly 13-85 ms and drop_all recovery up to 158 ms in rounds 4-6). What delays the resumed frame on the host (pacing at the bandwidth estimate after the pause, or the frame's size) is not measured yet.
  - The Tailscale share is not a regression. The 79-83 % it was compared with came from round-3 LAN runs (no Tailscale forced-tee run existed before round 7), and 15 and 14 of 20 are ordinary at that rate (at 80 %, at most 15 of 20 has probability 0.37, and 18 or more only 0.21). Most unmatched trials since round 3 had early Chromium callbacks: the probe read the tee's journal once, before the trial's frame was handed over. The probe now waits for it (`docs/native-presenter.md`, Measuring).
- Hardware (round 7b, build `018e8e9`, same viewer and host, tee forced on): in one 40-trial run over Tailscale the tee matched 40 of 40 trials (`present_ms` p50 42 ms), against 15 and 14 of 20 in round 7, consistent with the probe's journal wait removing the early-callback misses; one run does not establish a rate. On LAN with Direct media off it matched 37 of 40: the first trial matched by RTP timestamp, and two trials timed out on Chromium's path too, with frames arriving but no shade change. Seven `drop_all` suites, four with `RDXNativePresenter` `"1"` and three with `"0"`, alternating, gave 13 fallbacks, all within the bound (508-706 ms). Recovery after the first fallback was 59-69 ms with the tee and 35-64 ms without; after the second, 64, 92 and 149 ms with the tee and 58-81 ms without, with frame assembly on the trial in flight at most 30 ms and no NACK or PLI. That difference is within the run-to-run spread seen before (recovery up to 158 ms in rounds 4-6) and far from round 7's 399 ms, so the tee is not clearly implicated; the 968 ms fallback did not recur, and what delays a resumed frame on the host stays unmeasured. `tee_shown` was recorded on 46 Direct trials and was false on all of them; the 7 trials in flight when a fault fired recorded none, as the probe now intends, so these runs cannot show what the layers did during a fallback, and the reading above that `tee_shown` true was not a glitch still rests on the timeline and the code path. One `"1"` suite, the only one that armed while the tee presented before Direct media, saw one Direct media attempt instead of two (host `dm_attempts=1`) and so one fallback; its repeat made two. The cause is not established.

## 3. Negotiation and control plane

### 3.1 Capability

- Session-level SDP line, exact: `a=x-rdx-direct-media:1`.
- The viewer adds it, when Direct media is available (§2.7), to every offer it sends; only the copy sent to the host is marked, as with `a=x-rdx-viewport:1`.
- A host that implements Direct media, is enabled (§2.7) and saw the line in the viewer's first offer echoes it in every answer, ICE-restart answers included.
- The viewer reads the capability from the host's own text of the first answer.
- Neither side sends a DM message (§3.2) unless the viewer's first offer and the host's first answer both carried the line. Hosts treat unknown `rdx-control` packets as malformed input and viewers release input on unknown host messages, so this gate is what keeps old peers safe.

### 3.2 DM control messages on rdx-control

Every DM control message is an RDXI version 1 message with a common 12-byte prefix, then a body. Kinds follow the existing rule: below 0x80 from the viewer, 0x81 and above from the host. They do not collide with the input message types (1-7), cursor mode (0x40), viewport (0x41), the input grant (0x80) or the cursor messages (0x81-0x84).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `"RDXI"` |
| 4 | 1 | 0x01 |
| 5 | 1 | kind |
| 6 | 1 | dm_version = 1 |
| 7 | 1 | per kind: flags, status or state |
| 8 | 4 | offer_id |

| Kind | Name | Direction | v1 length |
| --- | --- | --- | --- |
| 0x42 | DM_OFFER | viewer → host | 72 |
| 0x43 | DM_STATE | viewer → host | 16 |
| 0x85 | DM_ANSWER | host → viewer | 56 |
| 0x86 | DM_HOST_STATE | host → viewer | 20 |

Every later dm_version keeps this prefix and at most 128 bytes, and may change everything after the prefix. Version 2 (`dm_version` 2) keeps DM_OFFER and DM_ANSWER at their lengths, leaves the offer's target fields zero and adds DM_PATHS (0x87, host → viewer, 14 + 19 × count bytes); see §19. No `direct` signal carries the quality kinds 0x44 (QUALITY_REQUEST, viewer) and 0x88 (QUALITY_STATE, host): a `control` signal carries them, only on a direct session that settled `quality`, each from its own end (`docs/session-signaling.md`, "Signals of a `direct` session"). Their layouts (`rdx-input`, `quality.rs`) have their own `quality_version`, and a later version may only append bytes: it cannot give a meaning to the bits and bytes that version 1 holds at zero (QUALITY_REQUEST byte 7 bits 5-7 and bytes 18-19, QUALITY_STATE byte 7 bit 7 and byte 39 bits 3-7), because a receiver checks the version-1 prefix of every version by the version-1 rules and refuses a message that sets one (`Malformed`, which ends the session `quality_invalid` when a host reads it from a request). A new field goes after the version-1 length, and a new flag in an appended byte.

Host intercept. It runs first in `ControlMailbox::receive` (Windows: the input control's `receive`), before viewport, cursor and input, and only when the capability was negotiated; without negotiation the bytes fall through unchanged. A DM message is a byte string that starts with `"RDXI"`, 0x01 and kind 0x42 or 0x43 (`is_dm_control`, §13.1); every other byte string falls through to the viewport, cursor and input paths and their existing rules. The intercept never ends the session. Parse order:

1. Length below 12 or above 128: Direct media turns off for the session; nothing is answered.
2. dm_version ≠ 1: a DM_OFFER is answered with DM_ANSWER `unsupported`, its offer_id echoed; a DM_STATE is ignored. Direct media stays on.
3. dm_version 1 with the wrong length, nonzero reserved bytes, unknown flag bits, or an unknown state or reason: a DM_OFFER is answered `invalid_offer` with its offer_id echoed; in every case Direct media then turns off for the session.
4. Otherwise the host controller handles the message (§3.9, §12.2).

Direct media off for the session: a running attempt stops (§12.2, reason `invalid_offer`), every later DM_OFFER is answered `unsupported` and every later DM_STATE is ignored. The rest of the session is unaffected.

`next_message()` order: input grant, then queued DM messages, then cursor messages. Queuing a DM message wakes the media worker.

Viewer:

- A data-channel listener recognizes RDXI version 1 kinds 0x85 and 0x86 of 12-128 bytes and relays them unchanged to the main process (§13.6); other lengths are dropped and counted. The input controller's and cursor sync's listeners skip them; today any non-cursor message reaches `InputController.receive`, whose failed grant parse releases input.
- The endpoint parses in the same order: a DM_ANSWER with dm_version ≠ 1 for the current offer counts as `unsupported`; a DM_HOST_STATE with dm_version ≠ 1 is ignored; a malformed version 1 message fails the attempt with `invalid_answer`.
- DM_OFFER and DM_STATE bytes produced by the endpoint are sent unchanged. If the channel is not open, the attempt stops with `session_ending`.

A DM_STATE or DM_HOST_STATE whose offer_id is not the current attempt (the viewer's latest offer, the host's latest accepted offer) is ignored, not malformed. A terminal attempt stays current until a newer offer, so a late DM_HOST_STATE still delivers its reason and input_last_order.

### 3.3 DM_OFFER, viewer → host, 72 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 12 | prefix; byte 7 flags: bit 0 input lane wanted, bits 1-7 zero; offer_id random and nonzero |
| 12 | 4 | viewer_conn_id, random, nonzero: the id the host puts on packets to the viewer |
| 16 | 32 | viewer X25519 public key |
| 48 | 1 | target_family: 4 or 6 |
| 49 | 1 | reserved, 0 |
| 50 | 2 | max_datagram: 1200 or 1400 (§3.8) |
| 52 | 16 | target_ip: IPv6 bytes, or IPv4 in bytes 52-55 with 56-67 zero |
| 68 | 2 | supported decoder bits (id − 1): 1 H.264, 2 HEVC, 3 AV1 (wire id 4, bit 3, is reserved and rejected as unknown); bits 3-15 zero |
| 70 | 1 | preference: 0 Automatic, else the codec id 1-3 (wire id 4 is reserved and rejected as unknown) |
| 71 | 1 | reserved, 0 |

The viewer core offers the codecs its attached presenter decodes in hardware (`rdx_frame_sink.decoders` in `crates/rdx-viewer-core/include/rdx_frame_sink.h`, frame sink ABI version 2), and H.264 always, which every presenter decodes; an attempt offered while no presenter is attached offers H.264 alone, and so does the Electron viewer's endpoint (§13.2), which never sets codecs. An offer may leave H.264 out. The preference comes from `StartOptions::codec` (None is Automatic). An offer with a codec bit above bit 2 (including reserved bit 3 for wire id 4) or a preference above 3 (including reserved wire id 4) is malformed (`invalid_offer`).

The host chooses one codec (`choose_codec`, `crates/rdx-direct-media/src/codec.rs`): the preferred codec when the viewer offered it and the host encodes it; otherwise the best codec both have, AV1 first, then HEVC, then H.264. So HEVC is the default between two Macs, AV1 runs only where the host has a hardware AV1 encoder and the viewer a hardware AV1 decoder, and H.264 is the fallback. A preference the host cannot honour falls back the same way, and the answer names what was chosen. A host that shares no codec with the offer answers `unsupported`. The host encodes: H.264 and HEVC on a Mac (§8.1), H.264 on Windows and HEVC and AV1 each where its adapter has a hardware encoder transform of the codec that opens a session (§8.6), and H.264 alone on Linux (§23). No Mac encodes AV1, and a GPU that decodes AV1 may still have no AV1 encoder, so only the encoder's own probe decides. AV1 is a Direct media codec only: a WebRTC session never carries it (the desktop encoder factory offers H.264 and VP8), and guest links carry it in the Direct form where a Windows host encodes it (`docs/superpowers/specs/2026-10-24-guest-video-smooth-design.md`, "AV1").

The host stops answering with a codec its encoder turns out not to encode. When the encoder fails in an attempt before it handed the attempt one frame of the attempt's codec (it refused the codec at `StartCapture`, or its hardware session of the codec did not open, §8.7), the attempt ends with `encoder_failure` and, unless the codec is H.264, no later answer of the session names it (`HostController::encoder_failed`): the viewer's next offer is answered in the best codec both still have, H.264 at worst, instead of failing every attempt the same way. A failure after frames of the codec went out leaves the codec as it was, and H.264, which every host encodes, is never left out, so an H.264 failure is handled as before.

The viewer does the same for a codec it turns out not to decode. When an attempt ends in `decode_failure` in HEVC or AV1, no later offer of the session holds that codec (`Run::give_up`, `crates/rdx-viewer-core/src/run.rs`; the log says `attempt <n>: <codec> could not be decoded, so later attempts do not offer it`): the next attempt runs in the best codec both still have, H.264 at worst, instead of three attempts failing alike and the session ending. H.264 is never given up, and the next session offers every codec the presenter reports again. A guest link gives a codec three tries instead (the guest video design, "Failure"): a Direct attempt that ends in `decode_failure` has already asked for key frames and failed, so one such attempt is enough, and a session that wrongly gave a codec up keeps running in H.264 or HEVC. The statistics panel's Codec row and the `--stats` line's `codec` say the codec of the attempt that runs (`SessionStats::codec`).

### 3.4 DM_ANSWER, host → viewer, 56 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 12 | prefix; byte 7 status: 0 accepted, 1 unsupported, 2 bind_failed, 3 rate_limited, 4 invalid_offer, 5 target_refused; offer_id echoed |
| 12 | 4 | host_conn_id: random nonzero when accepted, else 0; the id the viewer puts on packets to the host |
| 16 | 32 | host X25519 public key; zero unless accepted |
| 48 | 2 | udp_port; 0 unless accepted |
| 50 | 2 | datagram_size = min(max_datagram, 1400) when accepted, else 0 |
| 52 | 1 | flags: bit 0 input lane accepted; bits 1-7 zero |
| 53 | 1 | codec: the id of the codec the host chose (§3.3) when accepted, else 0 |
| 54 | 2 | reserved, 0 |

A DM_ANSWER whose offer_id is not the viewer's current offer is ignored. An accepted answer with host_conn_id 0, udp_port 0, a datagram_size other than 1200 or 1400 or above max_datagram, or a codec the viewer did not offer fails the attempt with `invalid_answer`.

The codec holds for the attempt. When the attempt validates, the host's `StartCapture` names it, and the host switches its encoder to it before capture runs; an encoder that cannot switch is an encoder failure (§8.7), after which the host no longer answers with that codec unless it is H.264 (§3.3). The session reports the codec: the viewer core's `SessionStats::codec` and its validated log line (`attempt N validated, path class C, codec hevc`), the endpoint's `ViewerEndpoint::codec`, the host's `HostStats::codec` (the newest accepted offer's) and the host latency line's `dm_codec` after `dm_nv12` (the codec id, 0 before an answer).

### 3.5 DM_STATE, viewer → host, 16 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 12 | prefix; byte 7 state: 1 presenting, 2 failed, 3 stopped, 4 input_lane_off, 5 input_lane_on |
| 12 | 1 | reason (§3.7); 0 with presenting and input_lane_on |
| 13 | 3 | reserved, 0 |

### 3.6 DM_HOST_STATE, host → viewer, 20 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 12 | prefix; byte 7 state: 1 webrtc_paused, 2 stopped, 3 input_lane_off, 4 input_lane_on |
| 12 | 1 | reason (§3.7); 0 with webrtc_paused and input_lane_on |
| 13 | 3 | reserved, 0 |
| 16 | 4 | input_last_order: with stopped and input_lane_off, the highest lane order the host forwarded to its input sink in this attempt (§10.4), 0 when none; zero with the other states |

### 3.7 Reason codes

| Code | Name | Meaning |
| --- | --- | --- |
| 0 | none | |
| 1 | handshake_timeout | viewer: no valid CHALLENGE in time (§6.1); host: HELLOs arrived but no CHALLENGE_ACK completed (§6.2) |
| 2 | liveness_timeout | the peer went silent, or full-size packets stopped arriving, or FEEDBACK stopped (§6.4) |
| 3 | loss_storm | §7.8 |
| 4 | decode_failure | decode errors or a decoder stall (§9.2) |
| 5 | encoder_failure | the host encoder failed or stalled (§8.7) |
| 6 | no_video | no key frame after validation, a key frame awaited too long, or no frame while presenting (§12.1) |
| 7 | closed_by_peer | CLOSE received, or the peer's state message said stopped |
| 8 | internal_error | an invariant broke, or an authenticated body failed to parse |
| 9 | rate_limited | offer budget exhausted (§3.9, §6.5) |
| 10 | disabled | preference off or unsupported build |
| 11 | session_ending | the session or its data channel is closing |
| 12 | rtt_too_high | the handshake's minimum RTT exceeded RTT_GATE (§6.1) |
| 13 | unsupported | the host answered unsupported |
| 14 | bind_failed | the host could not bind the target address |
| 15 | invalid_answer | malformed or inconsistent DM_ANSWER or DM_HOST_STATE, or an all-zero shared secret |
| 16 | user_stopped | the viewer document or window is closing |
| 17 | superseded | a newer offer replaced this attempt |
| 18 | answer_timeout | no DM_ANSWER within ANSWER_TIMEOUT |
| 19 | invalid_offer | the host refused the offer's contents |
| 20 | socket_error | a persistent or non-temporary socket failure (§5.16) |
| 21 | path_mtu | a send failed as too large (§5.16) |
| 22 | no_hello | host: no valid HELLO arrived during the attempt (§6.2); points at a firewall (§15) |
| 23 | target_refused | the target is not one of the host's ICE host candidates for this session, or not currently assigned (§3.9) |
| 24 | input_stalled | no input acknowledgement progress for INPUT_LANE_FAIL (§10.3) |
| 25 | input_limit | the viewer's input lane queue overflowed (§10.3) |

JavaScript uses the names as strings (`DmReason`, §13.5).

### 3.8 Target address and datagram size

- The renderer takes the remote address of the ICE transport's selected candidate pair (`transport.selectedCandidatePairId` → candidate pair → `remoteCandidateId` → remote candidate `address`), only when the pair has succeeded, both candidates' `protocol` is `udp` and the remote candidate is a `host` candidate (the only kind the host accepts, §3.9), and the pair's `currentRoundTripTime` (converted to ms; null when absent) for the RTT gate (§6.1). The local candidate's type and address do not matter: Direct media never binds it, and over a VPN such as Tailscale it is often peer-reflexive with its address hidden, which transport observation's `projectSelectedPair` reports as `address_not_literal`. `selectedDirectMediaPair` in `viewer/src/direct-media.ts` reads the pair.
- When no usable remote literal exists, no attempt starts; the renderer records the renderer-only reason `no_address` in its Direct media state (§12.3) and retries on the backoff schedule, so a missing address is visible rather than silent.
- Validation, authoritative in Rust and repeated as a pre-check in the renderer: an IP literal (IPv4 dotted quad or IPv6 without zone). Rejected: unspecified, loopback (unless the harness-only `allowLoopback` option, §13.5), IPv4 and IPv6 link-local, multicast, the IPv4 limited broadcast address, IPv4-mapped and IPv4-compatible IPv6. Host names, including mDNS `.local` names, are not literals and are rejected.
- The host additionally requires the target to be one of its own ICE host candidates for the session (§3.9).
- The address is never logged, journaled or reported. It exists only in DM_OFFER, the endpoints and the sockets.
- Datagram size, chosen by the viewer from the target: 1400 for IPv4 RFC 1918 addresses and for IPv6 unique local addresses outside Tailscale's IPv6 /48; 1200 for everything else, including Tailscale's RFC 6598 shared address range and its IPv6 /48. Tests build such addresses from octets; the privacy check rejects private dotted literals in files.

Following the selected pair (round 6, viewer package):

- On each media-health sample (2 s), and every 500 ms while in backoff or waiting, the renderer compares the transport's `selectedCandidatePairId` with the last one seen. On a change it re-reads the pair, with each end's network cost: the local candidate's `networkType` mapped to libwebrtc's costs (ethernet 0, wifi 10, cellular 900, vpn and unknown 50), and the host candidate line's `network-cost` (absent means 0).
- In backoff, or waiting after `not_default` (§2.7), a usable new pair starts an attempt early only when all of these hold: the session has not ended (an ended or disabled session is never revived), the last attempt did not end `rate_limited`, the new remote address has not failed since the failure count was last reset, the renderer's mirror of the window offer bucket holds at least 2 tokens, and 5 s have passed since the last start (otherwise it waits until then and checks again). An early start is not a failure. Otherwise the §12.3 backoff schedule decides, as before.
- While an attempt runs, the renderer re-pins only on a strict upgrade (a lower local plus remote cost), when the new pair has been selected for 2 s, 5 s have passed since the last start, no upgrade re-pin happened in the last 60 s, and the bucket mirror holds at least 2 tokens. It stops the attempt with the wire reason `superseded`, waits for that attempt to end, and starts on the new pair. This is not a failure: no backoff, the handshake and bind streaks unchanged, and the renderer-only reason `path_changed`.
- Any other change while running is left to Direct media's liveness, also a pair the default stops covering.
- On the default (§2.7) the decision reads the selected pair, not only its address: the remote host candidate's address (its runtime class), the local candidate's `networkType` as Chromium reports it (absent reads as empty), and the network cost the host signalled for the remote candidate, null when no candidate line matched. They are kept in memory only and never logged. In backoff or waiting after `not_default`, a change to a pair the decision covers starts early as above, so under `wired-lan` a session parked on the host's Wi-Fi candidate starts when the host's wired candidate is selected. While an attempt runs, a move still needs a strictly cheaper pair.
- Details of the implementation: the 5 s gap is checked with a 250 ms margin, because main measures it on its own clock after the message crosses the port. A re-pin waits for main's DM_OFFER of the running attempt. Before its DM_OFFER, a start is ended only by `rate_limited`, `internal_error` or `disabled`; any other end is the previous attempt's late host reason and is ignored. When the old attempt's input lane was ready, the next start waits for main's `dm_input_unacked` of the old attempt's fence, or FENCE_WAIT_MAX (500 ms), because the new offer replaces the endpoint that would take the host's DM_HOST_STATE stopped. A re-pin's visual hold writes no `dm_fallback` record. An attempt that presented for at least 60 s resets the failure count and streaks (§12.3) before it moves; the move itself counts nothing.

So after an unplug, Direct media resumes within about 0.5 s of Chromium switching pairs (Chromium needs about 2.5 s to declare the old pair weak), instead of after the 5 s retry. A wired path that appears mid-session carries Direct media and its input lane. A pair that flaps while attempts fail never starts more than the backoff schedule plus one early start per address, and never drains the offer bucket.

### 3.9 Host acceptance

The host keeps, per session, the set of its own ICE `host` candidate addresses: the connection address of every local candidate line of type `host` that the session signaled to the viewer, IP literals only (mDNS names are skipped), accumulated across ICE restarts (`VideoControl::local_candidate`, §13.4, feeding `HostController::allow_target`, §13.1).

The host answers, checking in this order:

1. `unsupported` when Direct media is disabled or off for the session (§2.7, §3.2), dm_version ≠ 1, or the offer's codecs and the host's encoders (`HostConfig::encoders`; none without a hardware encoder, `rdx_direct_encoder_codecs`, §13.3) share no codec (§3.3).
2. `invalid_offer` for a structurally malformed version 1 offer (§3.2), a target that fails the §3.8 class rules, or a max_datagram other than 1200 or 1400.
3. `rate_limited` when less than 2 s passed since the last accepted offer or the session's offer bucket is empty (burst 8, refilled at 1 per 60 s).
4. `target_refused` when target_ip is not in the candidate set, or is not currently assigned to an interface that is up (`getifaddrs`; Windows `GetAdaptersAddresses`).
5. `bind_failed` when the bind below fails.
6. Otherwise `accepted`.

Accepting first stops a running attempt with `superseded`: its sockets are closed and its threads are joined before the new bind (§12.2). The host then binds a UDP socket, the attempt's listener, to (target_ip, `rdx_control::PUBLIC_PORT` = 49379) without `SO_REUSEADDR` or `SO_REUSEPORT` (Windows: with `SO_EXCLUSIVEADDRUSE`), so no socket that holds the port already can share it. Round 6: after that bind a macOS listener sets `SO_REUSEPORT`, so the attempt's connected socket can bind beside it (§5.3); a later bind that does not ask for the option, such as another session's listener, still fails. When the port is taken, macOS and Linux hosts bind (target_ip, 0) instead; Windows hosts answer `bind_failed` and never fall back to an ephemeral port (§15). The input lane is accepted only when the offer asked for it and the session has input (not view-only). An offer repeating the current offer_id is ignored.

Round 6 (wired-native package): macOS hosts gather continually (`GATHER_CONTINUALLY`), so interfaces that appear mid-session are signalled. The candidate set above keeps accumulating them, and check 4 (currently assigned and up) still applies.

Why the target is tied to the host's ICE candidates, not to the listener that admitted the session: the admitting listener's addresses are not the addresses media uses. In the final round-3 runs, ICE selected the host's global IPv6 host candidate in three of the five LAN modes and a private IPv4 one in the other two, while the LAN listener binds only private IPv4 addresses; the five Tailscale-admitted modes selected the same kind of LAN pairs (two global IPv6, three private IPv4), never a tailnet address. Requiring the admitting listener's addresses would refuse most LAN offers, and would move Tailscale-admitted Direct media onto WireGuard (1280-byte MTU, 15-18 ms average ping on the owner's network), slower than the WebRTC path it replaces. WebRTC media already follows these candidates today (`native/webrtc` sets no `network_ignore_mask`), so holding Direct media to the same set, as the host itself signaled it, adds no path and removes the renderer's ability to name any other host address.

## 4. Keys and packet protection

### 4.1 Key agreement

- Each side generates a fresh X25519 ephemeral key pair per attempt (`ring::agreement::EphemeralPrivateKey::generate(&X25519, &SystemRandom)`). The viewer's public key travels in DM_OFFER, the host's in DM_ANSWER.
- Binding: both messages travel on `rdx-control`, inside the DTLS association whose fingerprints were exchanged over the authenticated signaling session (same-owner Tailscale identity or OPAQUE LAN pairing). A network attacker without that association can neither read nor change them. On the viewer the messages pass through the renderer, which relays them as opaque bytes, so the exchange is bound to the session as strongly as the renderer is trusted: the same-user model `docs/client-owner.md` accepts (§14). The transcript hash (§4.2) binds both messages into the keys, and fresh ephemerals per attempt prevent replay of earlier traffic.
- `shared = X25519(own_private, peer_public)`. An all-zero result fails the attempt: the host answers `invalid_offer`; the viewer fails with `invalid_answer`.

### 4.2 Key schedule

```
transcript = SHA-256("rdx-direct-media/1 transcript" || DM_OFFER (72 bytes) || DM_ANSWER (56 bytes))
prk        = HKDF-Extract(salt = transcript, ikm = shared)                 (HKDF-SHA256)
key_v2h    = HKDF-Expand(prk, "rdx-direct-media/1 key v2h", 32)
key_h2v    = HKDF-Expand(prk, "rdx-direct-media/1 key h2v", 32)
iv_v2h     = HKDF-Expand(prk, "rdx-direct-media/1 iv v2h", 12)
iv_h2v     = HKDF-Expand(prk, "rdx-direct-media/1 iv h2v", 12)
```

Version 2 uses the labels `rdx-direct-media/2 …` and hashes the session's binding and the host's address list into the transcript as well (§19.2). Labels are ASCII without a terminator. Each side hashes the exact bytes it sent and received; the renderer relays them unchanged, so both transcripts match. A renderer that alters either message makes the transcripts, and so the keys, differ; the attempt then fails its handshake.

### 4.3 AEAD and nonces

- ChaCha20-Poly1305 (RFC 8439, `ring::aead::CHACHA20_POLY1305`), 16-byte tag, `LessSafeKey`.
- AAD: the 12-byte clear header (§5.1). Plaintext: the packet body.
- Viewer → host packets use `key_v2h` and `iv_v2h`; host → viewer packets use `key_h2v` and `iv_h2v`.
- Nonce = iv XOR (six zero bytes ‖ pn as six bytes, big-endian).

### 4.4 Packet numbers

Per direction, starting at 0 and incremented for every transmitted packet, including HELLO retries, retransmitted input, repeated RECOVERs and each of the repeated CLOSEs. Never reused. A packet number is allocated when the packet is sealed, immediately before its own send call (§7.3), so numbers follow send order across threads. Several threads send, so numbers come from one atomic counter per direction. A sender about to use 2^48 − 1 stops the attempt with `internal_error`.

### 4.5 Replay window

Per receiving direction, a 4096-packet sliding window (RFC 6479 style): the highest accepted pn and a bitmap. Before AEAD, drop when pn + 4096 ≤ highest or its bit is set. Only after a successful open: set the bit and advance. Once an attempt has validated a source, the host keeps a second window for packets from every other source and listener, and folds it into the first when the attempt moves to a new source (§6.3, §22.1). AEAD failures are counted, never answered and never change state. Logging is at most one line per 10 s with counts only, never packet contents or addresses.

### 4.6 Key lifetime

Keys belong to one attempt and are zeroized (`zeroize =1.9.0`) when its endpoint stops. There is no rekeying in v1: ChaCha20-Poly1305's limits exceed any session. The key-phase bit (§5.1) is reserved. A retry is a new DM_OFFER with new keys and connection ids.

## 5. UDP wire format

### 5.1 Common header, 12 bytes, sent in the clear and authenticated as AAD

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | vflags: bits 7-6 version = 0b01; bit 5 key_phase = 0; bits 4-0 zero. v1 value: 0x40. Direct version 2 (§19) sets the version bits to 0b10: value 0x80 |
| 1 | 1 | type (§5.2) |
| 2 | 4 | conn_id: the receiver's id (host_conn_id on viewer → host packets, viewer_conn_id on host → viewer packets) |
| 6 | 6 | pn (u48) |

Then the ciphertext of the body and the 16-byte tag: 28 bytes of overhead.

### 5.2 Packet types

| Type | Name | Direction | Body bytes | Packet bytes |
| --- | --- | --- | --- | --- |
| 0x01 | HELLO | viewer → host | datagram_size − 28 | datagram_size |
| 0x02 | CHALLENGE | host → viewer | 32 | 60 |
| 0x03 | CHALLENGE_ACK | viewer → host | 16 | 44 |
| 0x08 | PING | viewer → host | datagram_size − 28 | datagram_size |
| 0x09 | PONG | host → viewer | datagram_size − 28 | datagram_size |
| 0x10 | VIDEO | host → viewer | datagram_size − 28 | datagram_size |
| 0x11 | VIDEO_RETX | host → viewer | datagram_size − 28 | datagram_size |
| 0x20 | FEEDBACK | viewer → host | 64 | 92 |
| 0x21 | INPUT | viewer → host | 2 + items, ≤ 818 | ≤ 846 |
| 0x22 | HOST_ACK | host → viewer | 21 | 49 |
| 0x23 | NACK | viewer → host | 72 | 100 |
| 0x24 | RECOVER | viewer → host | 12 | 40 |
| 0x25 | GRANT (version 2 only) | host → viewer | 24 | 52 |
| 0x30 | AUDIO (version 2 only, §20) | host → viewer | 21 to 820 | 49 to 848 |
| 0x3F | CLOSE | both | 4 | 32 |

HELLO, PING, PONG, VIDEO and VIDEO_RETX are the full-size packets. NACK and VIDEO_RETX exist in both versions; a host built before them drops a NACK before AEAD as a type it does not know, and the viewer then recovers by RECOVER once its NACKs time out (§7.6). Reserved: 0x31 to 0x37 (0x31 for a microphone, viewer → host, which neither end sends or accepts). GRANT (§19.6) and AUDIO (§20.2) exist in version 2 only; a version 1 endpoint drops them as it drops any other type, and a version 2 endpoint drops an AUDIO in a session that did not settle `audio`, before AEAD. Every other type, and a type sent in the wrong direction, is dropped before AEAD.

### 5.3 Datagram size and sockets

- datagram_size (§3.4) is 1400 or 1200. Every packet is at most datagram_size. The full-size packets are exactly datagram_size, so a completed handshake proves the path carried that size, and the PING/PONG exchange keeps proving it for as long as the attempt runs (§6.4).
- Don't-fragment on every socket: macOS `IP_DONTFRAG` (28) and `IPV6_DONTFRAG` (62); Windows `IP_DONTFRAGMENT` (14) and `IPV6_DONTFRAG` (14); Linux `IP_MTU_DISCOVER`/`IPV6_MTU_DISCOVER` set to `PMTUDISC_DO`. Define constants that `libc` or `windows-sys` lack from the SDK headers, with a test pinning each value.
- Buffers: host `SO_SNDBUF` 4 MiB, `SO_RCVBUF` 1 MiB; viewer `SO_RCVBUF` 8 MiB, falling back to 4 then 2 MiB where refused, `SO_SNDBUF` 1 MiB.
- macOS service type, `SO_NET_SERVICE_TYPE` (0x1116): host `NET_SERVICE_TYPE_VI` (3), viewer `NET_SERVICE_TYPE_VO` (4). Failures are counted and ignored. Windows sets none this round.
- Windows: disable `SIO_UDP_CONNRESET` on both ends.
- Viewer socket: `connect()` to (target_ip, udp_port) without an explicit bind. Host listener: bound per §3.9 without address-reuse options (Windows: `SO_EXCLUSIVEADDRUSE`), not connected; the validated peer address is tracked in software.
- Host sockets, round 6, macOS only. The listener stays bound to the exact (target, port), unconnected, for the whole attempt. When a source is validated (§6.2, §6.3) the host opens one connected socket for it: `SO_REUSEPORT`, bound to the same exact (target, port), then `connect()` to the source. The bind never becomes a wildcard: no host socket ever calls `connect()` with `AF_UNSPEC`, which on macOS disconnects a UDP socket and also resets its local address to the wildcard address (`INADDR_ANY` or its IPv6 equivalent), so it would receive on every interface and its egress would follow the routing table instead of the bound interface.
  - Delivery: XNU hands a datagram whose 4-tuple matches the connected socket to that socket, and every other source to the listener. Between the connected socket's bind and its connect, macOS hands unconnected datagrams for the address and port to the most recently bound unconnected socket, the new one; they stay readable after the connect. So the receive thread watches every socket of the attempt and reads each with `recvfrom`, feeding (source, datagram) to the engine whatever socket it arrived on.
  - Sending: a datagram for the connected socket's peer goes out on it with `send()`; everything else (a CHALLENGE to a new source, anything before validation) goes out on the listener with `sendto`. There is no disconnect, so `EISCONN` and `ENOTCONN` cannot occur; either would be an `other` socket error (§5.16), never retried around.
  - Why: an unconnected `sendto` costs 32-45 µs p50 per datagram on the owner's build Mac towards the viewer (runs of 28-58 µs, p99 75-124 µs), against 12-17 µs for `send()` on a connected socket at pace 900 Mbps, probably the per-call route and network-policy evaluation of unconnected sends (not proven). A 645 KB text frame of 478 data shards took 24-30 ms from encoded to last shard sent at p50 with the pace at 900 Mbps, an effective 171-213 Mbps. AEAD sealing (0.93 µs a packet), Reed-Solomon (0.22-0.29 µs a shard, off the send thread) and the engine step (3 µs p50) are not the limit.
  - Component measurement (`dm_loopback_bench`, §16.5): see the round-6 rows in §16.5. Its `lan4` and `global6` targets send to the machine's own address, which travels over loopback, so the listener's `sendto` there costs about 16-29 µs on average, not the 32-45 µs measured towards the viewer on the wired interface: the bench understates the gain, and the merge measurement takes the real path.
  - Every host socket gets the options above: don't-fragment, the 4 MiB send buffer, the service class and receive timestamps. Each macOS waiter watches several sockets (§5.3 threads); a replaced socket is removed from the kqueue before it is closed.
  - Windows hosts keep one unconnected socket: Windows send cost is unmeasured. A Linux host serves version 2 only (§23), with the portable runtime's sockets.
- Threads: dedicated threads with blocking sockets; no async runtime. Each protocol thread waits for its socket, a wake and its next timer together: macOS in `kevent` on a kqueue with the socket's `EVFILT_READ` and an `EVFILT_USER` wake, Linux in `ppoll` on the socket and an `eventfd`, each with a timeout from the next timer (nanosecond resolution). A read timeout (`SO_RCVTIMEO`) cannot be used there, because the caller's thread (input, control, stop) and the other protocol thread must wake a waiting thread at once, which a blocking `recv` does not allow. Windows threads wait in `WaitForMultipleObjects` on a `WSAEventSelect` socket event, a wake event and a `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` timer, never on `SO_RCVTIMEO` or `select` timeouts, which follow the system tick (about 15.6 ms unless raised). §16.5 measures the wake jitter on each platform.

### 5.4 Receive checks, in order, before any state change

1. Length ≥ 28 and ≤ datagram_size (receive into a buffer of datagram_size + 1 bytes; a full buffer means oversize).
2. vflags equals the attempt's version: 0x40 for version 1, 0x80 for version 2. A key holds its version's vflags, so a packet marked for the other version stops here.
3. Type valid for this direction.
4. conn_id equals the receiver's own id.
5. Full-size packets exactly datagram_size; CHALLENGE, CHALLENGE_ACK, FEEDBACK, HOST_ACK, NACK, RECOVER, CLOSE and (version 2) GRANT exactly their packet size; INPUT at most 846; (version 2) AUDIO from 49 to 848.
6. Replay pre-check (§4.5).
7. AEAD open.
8. Replay window update.
9. Body parse by §5.5-§5.15, §5.17 and §5.18. A body that fails to parse after a successful open fails the attempt with `internal_error`: the peer holds the key, so this is a defect, and the endpoint fails closed.

Host source rule, after step 8: before validation only HELLO and CHALLENGE_ACK are processed (§6.2). After validation, a packet from a source other than the validated address is not acted on (no liveness, consent, unpause, PONG, INPUT forwarding, FEEDBACK, NACK or RECOVER use); it only triggers the rate-limited CHALLENGE of §6.3, and a CHALLENGE_ACK from that source is processed per §6.3.

### 5.5 HELLO body

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | viewer_send_us (viewer clock) |
| 8 | 1 | attempt, 0-9 |
| 9 | rest | padding; sent as zero, ignored on receipt |

### 5.6 CHALLENGE body, 32 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | token, random per CHALLENGE |
| 16 | 8 | echoed viewer_send_us |
| 24 | 8 | host_send_us (host clock) |

### 5.7 CHALLENGE_ACK body, 16 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | token |

### 5.8 PING and PONG, both datagram_size

PING body:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | t1: viewer_send_us |
| 8 | 4 | ping_seq |
| 12 | rest | padding; sent as zero, ignored on receipt |

PONG body:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | echoed t1 |
| 8 | 4 | echoed ping_seq |
| 12 | 8 | t2: host_recv_us |
| 20 | 8 | t3: host_send_us |
| 28 | 4 | last_sent_frame_id: the highest frame_id whose sending ended, completed or abandoned (§7.1), 0 when none |
| 32 | rest | padding; sent as zero, ignored on receipt |

A PONG is exactly as large as the PING it answers, so the exchange never amplifies.

### 5.9 VIDEO body

A 20-byte shard header, then one shard of shard_size = datagram_size − 48 bytes (1352 or 1152; even, as the FEC library requires).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | frame_id |
| 4 | 1 | flags: bit 0 KEY, bit 1 RECOVERY, bit 2 PARITY; bits 3 (SPARE) and 4 (LTR) reserved for phase 2; bits 3-7 zero |
| 5 | 1 | discarded_before: how many frame ids immediately below this one the host accepted but never started sending (§7.4); 0 unless this is the first frame sent after such a discard, which is always a KEY frame |
| 6 | 2 | shard_index: 0..k−1 data, k..k+m−1 parity |
| 8 | 2 | k, data shards, 1-3072 |
| 10 | 2 | m, parity shards, 2-1024; k + m ≤ 4096 |
| 12 | 4 | frame_bytes: prefix plus access unit; (k − 1) × shard_size < frame_bytes ≤ k × shard_size |
| 16 | 4 | send_us: low 32 bits of the host clock read when this shard was sealed, immediately before its own send call (§7.3) |

Every shard of a frame carries the same frame_id, flags other than PARITY, discarded_before, k, m and frame_bytes; PARITY is set exactly when shard_index ≥ k. A shard that disagrees with earlier shards of its frame makes the frame lost (§7.6).

### 5.10 Frame blob and prefix

The blob is a 24-byte prefix followed by one access unit of the attempt's codec. Guest links carry AV1 in the same form (`docs/superpowers/specs/2026-10-24-guest-video-smooth-design.md`, "AV1"). H.264 and HEVC are Annex-B with 4-byte start codes: an H.264 IDR carries SPS and PPS before its slices, and an HEVC key frame (an IRAP picture) carries VPS, SPS and PPS before its slices. AV1 is one temporal unit of OBUs in the low-overhead format, with the sequence header OBU first on every key frame. It is cut into k data shards of shard_size bytes; the last is zero-padded. At most 4 MiB + 24 bytes.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | capture_us: host clock, capture presentation time |
| 8 | 8 | encoded_us: host clock, encoder output |
| 16 | 1 | codec: the attempt's codec id (1 H.264, 2 HEVC, 3 AV1) |
| 17 | 1 | kind: 1 IDR, 2 P; 3 LTR-P reserved |
| 18 | 2 | layout_gen: incremented when the encoded size changes, or when the picture's source changes (§8.4) |
| 20 | 4 | reserved, 0 |

kind is 1 exactly when the KEY flag is set. A prefix that breaks these rules makes the frame lost, and so does a codec other than the one the answer named. The host never sends one: its controller refuses to admit a frame whose codec is not the attempt's (`EncodedFrame::codec`), so the encoder's frames of the codec before a switch are dropped and the switch's first frame is a key frame.

layout_gen is the host controller's and holds across attempts. It rises when the encoded size changes, and at `HostController::begin_layout`, which a host calls when the picture's source changes without the size changing, such as capture pointed at another display: the next frame carries the value it returned whatever its size, and that frame's size does not raise it again. So a frame whose layout_gen is at or after a value (16-bit, wrapping: (a − b) mod 65536 < 32768) shows that layout's picture. A host that never calls `begin_layout` sends the same values as before.

### 5.11 FEEDBACK body, 64 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | last_complete_frame_id |
| 4 | 4 | highest_seen_frame_id |
| 8 | 4 | host_sent_frame_id: the highest last_sent_frame_id received in a PONG or HOST_ACK, echoed |
| 12 | 4 | frames_complete, cumulative |
| 16 | 4 | frames_recovered: completed with at least one parity shard, cumulative |
| 20 | 4 | loss_events, cumulative (§7.6) |
| 24 | 4 | shards_received, over retired and lost frames (§7.5), cumulative |
| 28 | 4 | shards_expected, cumulative: k + m for each retired completed frame; for each lost frame its shards through the highest index seen, never fewer than it received (§7.2) |
| 32 | 4 | owd_frame_id: the latest completed frame whose completing shard came in its own transmission, not in a VIDEO_RETX copy (§7.6), 0 when none |
| 36 | 4 | owd_us (i32): low 32 bits of the viewer clock at that frame's completing shard's arrival, minus that shard's send_us, wrapping |
| 40 | 4 | sample_frame_id: the frame of the sample the viewer kept last: of the frames with sample_shards ≥ 8 that completed or were lost in transit (below), the latest to be decided, not the highest id, and where one reassembly pass decides both, the newest lost frame's sample replaces a completion's; 0 when none |
| 44 | 2 | sample_shards: n, the shards of that frame that arrived from its first arrival through its completing shard (a lost frame: its last arrived shard), both included |
| 46 | 2 | reserved, 0 |
| 48 | 4 | sample_recv_spread_us: arrival of the completing (or last arrived) shard minus arrival of the first shard, minus the frame's stall time (below), at least 1 |
| 52 | 4 | sample_send_spread_us: send_us of the completing (or last arrived) shard minus send_us of the first-arrived shard, wrapping |
| 56 | 4 | srtt_us from PING/PONG, 0 until known |
| 60 | 1 | flags: bit 0 presenting |
| 61 | 3 | reserved, 0 |

Sent after each completed frame, after each loss event and at once on entering PRESENTING, at most once per FEEDBACK_MIN_INTERVAL, carrying the latest state. Both spreads cover exactly the same two shards, so their ratio compares like with like (§7.3).

Lost frames measure too. A frame declared lost while incomplete (by any rule of §7.6 or §7.5) gives a sample from the shards that arrived before its loss, when they are at least 8: n is their count and both spreads run from its first arrived shard to its last arrived one. The FEEDBACK its loss event sends carries it. The viewer keeps one sample to send, the one of the last frame decided: when a single pass of reassembly completes a frame and loses another (a burst that tears one frame while a later one finishes), the lost frame's sample replaces the completion's, so the row above names that frame, whatever the order of the ids. A host that reads the sample cannot tell the two kinds apart and does not need to (§7.3). Before this, only a completed frame gave a sample, and a link too slow for the start pace never completed one: on `rate8` (8 Mbps behind a 100 KB queue) a 0.4-1.1 MB key frame sent at 300 Mbps overflows the queue within its first bursts, the frame is lost, the pace is never cut, and every retry starts at the same overshoot (§7.3). What arrived of such a frame came through the bottleneck at its rate, so its spreads read the capacity as a completed frame's do. The layout is unchanged: an older host reads the sample as any other, and an older viewer simply sends none for lost frames. This holds for every session, step 1's and the Electron viewer's included.

Stall trim: an excess is (arrival gap − send gap) over two consecutive arrivals of a frame's shards, where it exceeds STALL_EXCESS_MIN (3 ms); the send gap is the difference of the two shards' send_us, 0 when negative. A stall is an excess longer than what is left of the frame's arrival spread without it, taking the excesses longest first. A link that holds datagrams (a Wi-Fi radio off channel or deferring, 80-95 ms on the owner's network) stretches the receive spread without saying anything about capacity, so the hold is taken out. The excesses left are jitter, and what is done with them depends on what is left of the spread. Behind a bottleneck every shard waits its turn, and a shard that jitter holds back is made up by those queued behind it, which then arrive together: there they are a small part of a long spread and stay in. Where what is left of the spread is less than STALL_JITTER_SPREAD (3) times the longest of them, the spread is jitter alone (a frame that crossed no bottleneck arrives in a few long gaps, each opened by a shard later than all before it, as on `jitter30`) and they are taken out too. The frame's stall time is the sum of the excesses taken out. Taking every excess out, as before, counted the bottleneck's time twice: through the simulator's `relay` impairment (8 Mbps, 10 ms jitter) a key frame's sample read about three times the link's rate, the pace stayed above it, and the session never presented (issue #169). Until then every excess above STALL_EXCESS_MIN was trimmed; on frames whose spread is jitter alone the rule still does that, and the simulator's `jitter30` sessions cut their pace as before in 29 of 30 seeds. Old hosts reading a trimmed spread only see fewer false bottlenecks; new hosts reading an old viewer's untrimmed spread still apply the excess floor (§7.3).

A version 2 viewer that is presenting repeats its last FEEDBACK every 250 ms when nothing asked for one, so that every GRANT has room in the host's reply budget (§19.7). The host applies a FEEDBACK only when its packet number is above that of the newest FEEDBACK it applied; one overtaken on the path is ignored whole, because its cumulative counts would rewind the host's totals (a reordered FEEDBACK added 2^32 to `dm_loss_events` in a round-5 Tailscale run).

### 5.12 RECOVER body, 12 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | last_good_frame_id: last frame delivered to the decoder, 0 if none |
| 4 | 4 | lost_frame_id |
| 8 | 1 | reason: 1 frame_lost, 2 frame_gap, 3 decode_error, 4 decode_backlog, 5 stream_error |
| 9 | 3 | reserved, 0 |

Every RECOVER is sent twice, about 1 ms apart, each copy with its own pn.

### 5.13 INPUT body

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | item_count, 1-17 |
| 1 | 1 | reserved, 0 |
| 2 | … | items, strictly ascending by order |

Item:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | class: 1 reliable, 2 latest |
| 1 | 4 | order: lane creation counter (§10.3) |
| 5 | 4 | lane_seq: reliable items 1, 2, 3, … contiguous; latest items 0 |
| 9 | 1 | length, 30-38 |
| 10 | length | one RDXI input packet |

At most 16 reliable items and at most one latest item per datagram. The class follows from the RDXI message type (byte 5 of the packet): types 2 (Heartbeat) and 4 (Move) are latest; types 1 (Reset), 3 (Release), 5 (Button), 6 (Key) and 7 (Wheel) are reliable. Both endpoints derive it; neither takes it from a caller.

### 5.14 HOST_ACK body, 21 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | acked_lane_seq: highest contiguous reliable lane_seq forwarded |
| 4 | 4 | acked_order: highest order forwarded or superseded |
| 8 | 8 | host_recv_us: host clock when the INPUT datagram that advanced this ack arrived |
| 16 | 4 | last_sent_frame_id, as in PONG |
| 20 | 1 | flags: bit 0 backpressure |

### 5.15 CLOSE body, 4 bytes

Offset 0 reason (1, §3.7), offset 1 reserved (3). Sent three times, 10 ms apart, each with its own pn. A received CLOSE ends the attempt with `closed_by_peer`.

### 5.16 Socket errors

| Class | macOS, Linux | Windows | Handling |
| --- | --- | --- | --- |
| Temporary | `ENOBUFS`, `EAGAIN`/`EWOULDBLOCK`, `EINTR`, `EHOSTUNREACH`, `ENETUNREACH`, `EHOSTDOWN`, `ENETDOWN`, `ECONNREFUSED` | `WSAENOBUFS`, `WSAEWOULDBLOCK`, `WSAEINTR`, `WSAEHOSTUNREACH`, `WSAENETUNREACH`, `WSAENETDOWN`, `WSAECONNRESET` | count it; wait 0.5 ms; retry that datagram once; if the retry fails too, drop it: a VIDEO shard becomes loss for FEC to cover, a control packet is resent by its own timer |
| Address gone | `EADDRNOTAVAIL` | `WSAEADDRNOTAVAIL` | viewer: reopen the socket (§6.3); host: temporary |
| Too large | `EMSGSIZE` | `WSAEMSGSIZE` | fail with `path_mtu`; on a connected socket an ICMP-raised one is first retried at once (below) |
| Other | anything else | anything else | fail with `socket_error` |

- Persistence: temporary or address-gone errors with no successful send for SEND_ERROR_FAIL (200 ms) fail the attempt with `socket_error`.
- Local queue overflow (`ENOBUFS`, `EAGAIN`, `WSAENOBUFS`, `WSAEWOULDBLOCK`): three within 100 ms cut the pace × 0.8, at most once per 100 ms and not below PACE_MIN, and mark the path constrained (§7.3, §7.7).
- Receive: temporary errors are counted and the loop continues; other errors fail the attempt with `socket_error`.
- An ICMP-induced `ECONNREFUSED` on the viewer's connected socket is temporary: it can be spoofed, and liveness (§6.4) detects a host that is really gone.
- Round 6, macOS host: ICMP errors on the host's connected socket (§5.3). XNU's `udp_ctlinput` and `udp6_ctlinput` match an ICMP error to a socket by its full 4-tuple, so only a connected socket receives one; the unconnected listener never does, and round 5's host never saw any. The errnos are the union of XNU's `inetctlerrmap` and `inet6ctlerrmap`: `ECONNREFUSED` (port unreachable), `ENOPROTOOPT` (parameter problem), `EHOSTUNREACH`, `ENETUNREACH` and `EHOSTDOWN` (host or net unreachable, time exceeded) and `EMSGSIZE` (fragmentation needed, packet too big). Anyone who can quote the 4-tuple can forge one; with the host port fixed, an off-path sender only has to sweep the viewer's ephemeral ports. A viewer that closed its old port before rebinding triggers real port unreachables (§6.3). XNU keeps one pending error per socket and reports it once, to whichever call comes next: a send returns it instead of sending (`sosendcheck`), a receive only when no datagram is queued (`soreceive`).
  - Send on the connected socket: any of these errnos is counted and the datagram retried at once, without the 0.5 ms wait. The retry normally sends it, so a forged ICMP error costs one extra call and no datagram.
  - When the immediate retry fails too, `EMSGSIZE` again is the local route's or interface's MTU, a synchronous error, and fails the attempt with `path_mtu` as before. Any other of these errnos drops the datagram, which counts toward SEND_ERROR_FAIL only once authenticated packets from the validated address have stopped for HOST_CONSENT_PAUSE: consent (§6.4) ends an attempt whose viewer is really gone. So a real local route failure on the connected socket ends the attempt within HOST_CONSENT_FAIL of the viewer's last authenticated packet, instead of SEND_ERROR_FAIL after the first failed send; fallback stays within about 1 s.
  - A retry's `EMSGSIZE` after the 0.5 ms wait of another error is an ICMP error that arrived during the wait: the datagram is dropped as above.
  - Receive, on either end: these errnos are temporary (`EMSGSIZE` counts as oversize) and never fail the attempt.
  - The listener's sends keep the table's classes.
  - The viewer's connected socket retries `EMSGSIZE` and `ENOPROTOOPT`, which the table makes fatal, at once as the host does. `EMSGSIZE` again on that retry is the local MTU and fails with `path_mtu`. `ENOPROTOOPT` again drops the datagram, which counts toward SEND_ERROR_FAIL only once no full-size host packet has arrived for HOST_CONSENT_PAUSE. The other ICMP errnos keep the table's classes: `ECONNREFUSED` is temporary, and `EHOSTUNREACH`, `ENETUNREACH` and `EHOSTDOWN` reopen the socket after UNREACHABLE_REOPEN (§6.3). On Windows `WSAECONNREFUSED` is retried at once the same way.
  - A router's real fragmentation needed is then indistinguishable from a forged one: the retry sends the datagram and the router drops it again. So the viewer remembers an `EMSGSIZE` on a first try, and an attempt (or a probe's handshake) that then ends because the path fell silent, with `liveness_timeout`, `handshake_timeout` or `no_hello`, ends with `path_mtu` instead when such an error came after the host's last full-size packet (or in the handshake), so the retry at the 1200-byte cap follows at once (§19.8). A forged error alone ends nothing; it can at most relabel a real silence, which caps that session at 1200 bytes. A probe's address keeps its probing after such an error rather than being dropped at once. Only the attempt's own sends and the handshake's probes count: an upgrade probe while presenting (§19.5) says nothing of the route in use and labels nothing. On IPv6 XNU also lowers the destination's host route MTU on any Packet Too Big, whatever the protocol (`icmp6_notify_error` calls `icmp6_mtudisc_update`, not below 1280); IPv4 has no such update for UDP (`icmp_input` only calls `udp_ctlinput`, which sets the socket error). If a send with `IPV6_DONTFRAG` above that route MTU then fails with `EMSGSIZE` on every try (not yet checked in `ip6_output` or on hardware), a forged Packet Too Big still ends an IPv6 attempt with `path_mtu`; its retry at the 1200-byte cap fits 1280 and goes on.

### 5.17 NACK body, 72 bytes

The shards of one frame the viewer asks for again (§7.6).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | frame_id, not 0 |
| 4 | 1 | run_count, 0-16; 0 asks for every shard of the frame |
| 5 | 3 | reserved, 0 |
| 8 | 64 | 16 runs of (first_index u16, count u16): the first run_count used, in ascending order with at least one index between two runs, each count ≥ 1 and first_index + count ≤ 4096; the unused runs 0 |

A NACK is sent once per request, under the viewer send cap (§6.5), and repeated only by its own timer (§7.6).

### 5.18 VIDEO_RETX body

The body of a VIDEO (§5.9), for one shard a NACK asked for: the frame's own frame_id, flags, discarded_before, k, m and frame_bytes, the shard's index, its bytes, and send_us read when this copy was sealed. It is sealed under a new packet number like every packet (§4.4); no ciphertext is ever sent twice. A viewer takes it only for a frame it asked for and has not resolved, and ignores it otherwise; it opens no frame id and marks no reordering (§7.6).

## 6. Path validation, anti-amplification and liveness

### 6.1 Viewer handshake and RTT gate

1. On an accepted DM_ANSWER: derive keys, open the socket, send HELLO attempt 0 at once, then one every HELLO_INTERVAL (50 ms), up to 10 attempts, each with a fresh pn and viewer_send_us.
2. Each valid CHALLENGE gives an RTT sample (now − echoed viewer_send_us) and is answered with CHALLENGE_ACK. The first one makes the endpoint ACTIVE: HELLOs stop, and it sends PING_BURST (5) PINGs PING_BURST_INTERVAL (10 ms) apart, then one every PING_INTERVAL (100 ms). Until the first valid PONG arrives, every PING is preceded by a copy of that CHALLENGE_ACK (fresh pn, same token): the host only challenges in answer to a HELLO, so one lost CHALLENGE_ACK would otherwise leave the host dropping PINGs from a source it never validated.
3. RTT gate: when the fifth burst PONG arrives, or 100 ms after ACTIVE if earlier, min_rtt = the minimum over the CHALLENGE samples and the burst PONG samples. RTT_GATE = max(50 ms, 1.5 × ice_rtt), where ice_rtt is the selected ICE pair's `currentRoundTripTime` passed with the offer (§3.8); without it, RTT_GATE = 50 ms. min_rtt > RTT_GATE fails the attempt with `rtt_too_high`. The endpoint enters PRESENTING and reports INPUT ready only after the gate passed. Version 2 has no gate: there is no ICE round trip to compare with (§19.2).
4. No valid CHALLENGE within HANDSHAKE_TIMEOUT (600 ms after the first HELLO): fail with `handshake_timeout`.
5. Later CHALLENGEs (§6.3) are answered with CHALLENGE_ACK at any time.

The gate compares the Direct media path with the path ICE already uses between the same two machines. It is relative and uses the minimum of several samples because the owner's Wi-Fi host has an RTT p90 of about 40 ms with peaks near 190 ms, and a first packet often carries a power-save wake-up delay. A relayed or throttled path is detected by its behaviour instead: loss storm, missing video or silence (§6.4, §7.8, §12.1).

### 6.2 Host handshake

1. After an accepted DM_ANSWER the socket is open and the host sends nothing until a valid HELLO.
2. A valid HELLO from source S that is not validated: send a CHALLENGE to S unless one went to S in the last 20 ms or 20 CHALLENGEs were sent this attempt. The CHALLENGE (60 bytes) is smaller than any HELLO (≥ 1200), so amplification is below 1.
3. Keep the last 4 tokens with their source and a 1 s expiry. A valid CHALLENGE_ACK from S with an unexpired token issued to S validates S: state VALIDATED, actions StartCapture and RequestKeyframe (§12.2). A further CHALLENGE_ACK from an already validated source is a no-op and is never answered.
4. No validation within HOST_HELLO_WAIT (5 s) after the answer: stop with `no_hello` when no valid HELLO arrived at all, else with `handshake_timeout`.
5. The host records whether any valid HELLO arrived in the attempt. When the viewer ends an attempt that never saw one (DM_STATE failed with `handshake_timeout`), the host's DM_HOST_STATE stopped carries `no_hello`, and the host's own output names the firewall guidance (§15).

### 6.3 Source address changes

After validation, an authenticated packet from a new source S′ (NAT rebinding, roaming) is not acted on (§5.4). The host keeps sending to the validated address V and sends a CHALLENGE to S′, at most one per 50 ms and ten per minute. A valid CHALLENGE_ACK from S′ with its token makes S′ the validated address. A 60-byte CHALLENGE answers packets of at least 40 bytes, bounding amplification at 1.5 for at most ten packets a minute. Because packets from S′ do not refresh consent (§6.4), a sender that keeps using S′ without answering the CHALLENGE stops the video to V within HOST_CONSENT_PAUSE and ends the attempt at HOST_CONSENT_FAIL.

Round 6, macOS host: a viewer that rebinds to S′ is heard at once on the listener (§5.3), so there is no deaf window and no ICMP port unreachable for S′; the CHALLENGE to S′ goes out on the listener. After S′ validates, the host opens a new connected socket to S′, then closes the one connected to the old address. The consent timers are unchanged, and revalidation takes about one challenge round trip (on loopback, video resumed 0.10-0.13 s after the rebind, three frame intervals and the proxy's own rebind included).

The viewer's socket is connected. When sends fail because the local address went away (`EADDRNOTAVAIL`, or unreachable errors lasting 50 ms), the viewer opens a new socket (new ephemeral port) up to 3 times per attempt and continues with the same keys and packet numbers; the host revalidates the new source.

### 6.4 Liveness and consent

- The viewer sends a PING every PING_INTERVAL (100 ms) from ACTIVE on, after the burst of §6.1, plus the tail-loss PINGs of §7.6, which never delay that schedule. Every PING and PONG is exactly datagram_size.
- Viewer silence: no authenticated full-size packet (VIDEO or PONG) for VIEWER_SILENCE_FAIL (600 ms) from ACTIVE on fails the attempt with `liveness_timeout`. CHALLENGE and HOST_ACK do not count, so a path that still passes small packets but drops full-size ones (a lower MTU after a VPN change or a roam, a middlebox dropping large don't-fragment datagrams) fails like a silent path.
- Host consent: only authenticated packets from the validated address count. With none for HOST_CONSENT_PAUSE (250 ms) the host pauses: the send thread abandons the frame it is sending, discards unsent frames (§7.4) and sends no VIDEO, and `FrameSink::ready()` is false. The next authenticated packet from the validated address unpauses and requests a key frame. With none for HOST_CONSENT_FAIL (750 ms) the host stops with `liveness_timeout`, which resumes WebRTC video within the 1 s goal even when only the viewer → host direction is blocked (§12.4).
  - Consent is counted from when a packet arrived (§11.2), not from when the host read it, and it is judged by what has arrived, not by what a thread has got round to reading. A host that stood still itself (a capture, an encode or a send of several hundred milliseconds on a loaded machine) used to find the consent timer due on the session's thread while the viewer's PINGs waited unread in the socket, and paused, discarded its frames and sent a full key frame for a silence that was its own. So whichever thread finds the consent timer due first reads the attempt's sockets without blocking and then judges at the instant it found the timer due: every packet that had arrived by then has been counted.
  - The bound itself is no looser. The send thread gives out no VIDEO from the moment HOST_CONSENT_PAUSE has passed since the newest counted arrival, whether or not a timer has marked the pause yet (before, video went on until a timer ran, and counted from the reading). A packet that arrived HOST_CONSENT_PAUSE or more after the one before it came after the pause was due, so the host makes that pause before it takes the packet, however late it reads it; nothing read afterwards takes a due pause back. HOST_CONSENT_FAIL is judged the same way: a packet that arrived HOST_CONSENT_FAIL or more after the one before it came after the attempt's end was due, and the attempt ends with `liveness_timeout` when the host takes that packet, as it would have had a timer run in time. So no consent rule is decided by how the host's threads were scheduled. The two ends agree: a viewer that the host has not heard for that long has had no PONG for its PINGs and no VIDEO since the pause, so its own VIEWER_SILENCE_FAIL (600 ms without a full-size packet) has ended the attempt already or does so within about 100 ms, and the host's CLOSE tells it in any case.
  - A source counts from its own packets. The first validation counts from the arrival of its CHALLENGE_ACK, and a source that takes over (§6.3) from the arrival of its own, after what the silence before it made due: what the source before it was heard for is not credited to it.
  - For consent a packet counts from its kernel receive time however old that is, held to the time it was read when the stamp is later; §11.2's arrival time, which takes the dequeue time for a stamp more than 1 s old, is not used here, because it would credit a packet that waited through a long stall of the host as if it had just arrived. An old stamp can only fail closed.
  - Where the kernel gives no arrival time (Windows, Linux) a packet counts from its reading, so a host that stood still for HOST_CONSENT_PAUSE pauses there as before, and one whose reading stood still for HOST_CONSENT_FAIL ends the attempt.
- Host feedback watchdog: when frame F's sending ended more than FEEDBACK_SILENCE_FAIL (1000 ms) ago and no FEEDBACK from the validated address has since reported last_complete_frame_id ≥ F or host_sent_frame_id ≥ F, the host stops with `liveness_timeout`. The viewer learns of every sent frame from PONG and HOST_ACK (§7.6), so a live viewer always accounts for F in time.
- PONG answers only a PING from the validated address, at most 50 per second. PONG and HOST_ACK bytes sent in any second never exceed the bytes received from the validated address in the second up to and including the packet being answered, so the burst PONGs right after validation are within budget. In version 2, GRANT bytes count toward that budget too (§19.6).

### 6.5 Hard caps

| Cap | Value |
| --- | --- |
| Host average send rate | ≤ 200 Mbps over any 100 ms: token bucket of 20 Mbit refilled at 200 Mbps; bursts wait, never drop |
| Host burst rate | ≤ PACE_MAX (§7.3) |
| Host replies | PONG ≤ 50 per second; PONG, HOST_ACK and (version 2) GRANT bytes ≤ bytes received from the validated address in the second up to and including the packet answered |
| Viewer send rate | ≤ 2000 packets/s: token bucket of 200 packets; input retransmissions yield first |
| Viewer reassembly | ≤ 8–24 frames (dynamically scaled from `srtt + jitter` and observed frame cadence) and ≤ 8 MiB tracked, every shard held counted (VIDEO_RETX copies too) and checked as it is added; a frame whose first shard is REASSEMBLY_AGE (2.5 s) old is dropped (a memory bound; loss detection is §7.6) |
| Host frame queue | ≤ 2 unsent frames (§7.4) |
| Host retained frames (NACK) | frames whose sending completed, for NACK_RETAIN (500 ms), ≤ 64 frames and ≤ 8 MiB, oldest let go first; each sent again at most once over (k + m shards in all, however often it is asked for), through the pacer and the average-rate cap above; those up to the frame a RECOVER names dropped at any RECOVER, and all of them at an honored RECOVER, a consent pause and the close wait (§7.6) |
| Viewer NACKs | ≤ 4 frames asked for at once, each at most twice (§7.6); under the viewer send rate |
| Host challenges | ≤ 20 per attempt before validation; ≤ 10 per minute after |
| RECOVER-driven key frames | ≤ 10 per second (§7.6) |
| Accepted offers, per session at the host | Version 1: ≥ 2 s apart; token bucket of 8 refilled at 1 per 60 s. Version 2: ≥ 100 ms apart; bucket of 12 refilled at 1 per 5 s (§19.4) |
| Offers, per viewer window (Electron main process) | ≥ 5 s apart; token bucket of 4 refilled at 1 per 60 s; kept on the window, not the presenter; a document whose Direct media presenter was disposed gets no new presenter (§12.3, §13.6) |
| Offers, per viewer process | token bucket of 8 refilled at 1 per 7.5 s, across all windows |
| Access unit | ≤ 4 MiB |

## 7. Video transport

### 7.1 Frame ids and packetization

- `FrameSink::submit` accepts or refuses each encoded frame (§7.4). The first accepted frame of an attempt has frame_id 1 and is a KEY frame; each accepted frame gets the next id. Refused frames get no id, so a frame id the viewer never sees was either lost in the network or discarded by the host after acceptance, and the host announces the latter with discarded_before.
- An accepted frame's sending ends when its last shard was sent, or when the send thread abandons it (consent pause, an honored RECOVER naming it or an older frame, attempt stop). last_sent_frame_id (PONG, HOST_ACK) is the highest id whose sending ended.
- An accepted frame discarded before any of its shards was sent (consent pause, an honored RECOVER, attempt stop) keeps its id. The next frame sent is a KEY frame whose discarded_before counts those ids.
- k = ceil(frame_bytes / shard_size). Parity per §7.2. Each shard is sealed separately with its own pn, and so is each copy a NACK asks for (§5.18).
- Sending order: frames in frame_id order; within a frame, data shards by index, then parity shards by index. A new frame never preempts a frame in flight. Parity may be computed while the data shards are being sent; it is complete before the first parity shard is sent.
- frame_id wrap-around stops the attempt with `internal_error`.

### 7.2 FEC

- Systematic Reed-Solomon, one block per frame, with `reed-solomon-simd =3.1.0` (MIT AND BSD-3-Clause; GF(2^16), any count up to 32768): original_count = k, recovery_count = m, shard bytes = shard_size. Encoded over plaintext shards before sealing.
- m = max(2, ceil(k × r)), clamped to 1024 and to k + m ≤ 4096.
- r from p_level, the largest pre-FEC shard loss of the 200 ms windows in the last 10 s. A window's loss is 1 − Δshards_received / Δshards_expected from FEEDBACK; windows with Δshards_expected < 50 are ignored. A loss increase applies within 200 ms, a decrease only after 10 s.
- Shard accounting (§5.11, §7.5). A completed frame counts k + m expected when it retires. A lost frame counts at its loss, so r reacts at once: received the shards that arrived, expected max(received, min(k + m, highest_index_seen + 1)). Its retiring entry stays LOST_RETIRE_AFTER (100 ms) and credits late shards (index < k + m, not yet seen), each adding to shards_received and, when it raises the highest index seen, to shards_expected. Shards the host abandoned after an honored RECOVER (§7.6), or never sent, therefore never count as network loss. Before round 5 a lost frame counted k + m at once and ignored its late shards, so one false loss of a 450-shard frame read as more than 3 % loss and held r at 0.5 for 10 s. The trade-off: a pure tail drop (the frame's last shards lost, parity included) counts slightly lower, so r reacts to such losses later.

| p_level | r |
| --- | --- |
| < 0.1 % | 0.10 |
| < 1 % | 0.20 |
| < 3 % | 0.30 |
| ≥ 3 % | 0.50 |

- Shards sent again for a NACK (§5.18) are in neither count. A frame a NACK completed counts as received what arrived in its own transmission and k + m as expected when it retires, so the shards the path lost still raise p_level, and the copies sent again neither lower it nor count twice.

- KEY frames, including RECOVERY frames, use r ≥ 0.30 whatever k is: losing one costs a round trip and another large frame.
- Non-key frames with k > 200 use r ≤ 0.20 unless p_level ≥ 1 %.
- The receiver reconstructs as soon as k distinct shards of a frame arrived; with every data shard present it reconstructs nothing.

### 7.3 Pacing

- Each shard is sealed (pn allocated from the direction's atomic counter, send_us read) immediately before its own send call. A burst is up to 16 shards (at most 64 KB) sent back to back. The next burst starts no earlier than burst start + burst bytes × 8 / pace_bps.
- pace_bps starts at PACE_START (300 Mbps) and stays within PACE_MIN (20 Mbps) and PACE_MAX (900 Mbps at datagram_size 1400, 400 Mbps at 1200).
- Samples come from FEEDBACK (sample_shards n ≥ 8): ratio = sample_recv_spread_us / max(sample_send_spread_us, 1); capacity = (n − 1) × datagram_size × 8 / sample_recv_spread_us. Both spreads cover the same two shards and the capacity divides n − 1 intervals, so neither parity shards sent after the completing shard nor the fence-post error bias them. A sample from a frame lost in transit (§5.11) counts like any other: on a link that loses every frame at the start pace, these are the samples that cut it.
  - Bottleneck sample: ratio > 1.30 and sample_recv_spread_us − sample_send_spread_us ≥ BOTTLENECK_EXCESS_MIN (2 ms). Any other sample resets the consecutive count. About 1 ms of jitter on a frame of 2-3 bursts reads as a ratio above 1.30 while its excess stays below 2 ms; a real bottleneck's excess grows with the frame (at 100 Mbps behind a 300 Mbps pace, 0.75 µs a byte), so large frames still show it.
  - Bottleneck: 3 consecutive bottleneck samples → capacity_est = the median of their capacities, measured = clamp(0.9 × capacity_est, PACE_MIN, PACE_MAX). A run whose measured is below the pace lowers the pace to it. One that would raise the pace raises it only when each of its three capacities is within BOTTLENECK_AGREEMENT (1.25 ×) of capacity_est, and then by at most BOTTLENECK_RAISE_MAX (1.25 ×, the up-probe's step): pace = min(measured, 1.25 × pace); a run whose samples disagree leaves the pace as it was. Either way it counts as a cut and the up-probe window restarts. The path counts as constrained (§7.7) for the next 10 s only when the pace after the cut is below CONSTRAINED_BELOW_PACE (150 Mbps). The pacer takes no bitrate target or FEC ratio for this decision.
  - Why a run raises the pace by one step at most, and only when its samples agree (issue #169): a frame of one or two bursts on a jittery link does not measure a rate. Through the simulator's `relay` impairment (8 Mbps behind a 100 ms queue, 10 ms jitter) the hardware's key frames step an auto session's size down, and the frames of 8-16 shards that follow, sent in one burst, arrive bunched behind a shard the jitter held back, each reading a different rate, most of them above the link's. Before, any run set the pace to what it measured: three such samples raised it from 6.5 to 25.4 Mbps and from 7.5 to 19.4 Mbps, the link's queue overflowed and the attempt ended `no_video`, and 5 of 60 fixed seeds of the auto busy session ended an attempt after presenting. Asking two of the three samples to agree left 2 of 60 (`loss_storm`); asking all three still let a run that agreed by chance raise 6.8 to 13.4 Mbps, with attempts ending `loss_storm`. With the one-step bound no attempt ends after presenting in any of the 60 seeds, auto or manual, busy or text. A link that got faster shows it in every sample of every run, and each agreeing run and each clean up-probe window raises the pace one step: in the pacer's unit test eight agreeing runs at 46-50 Mbps take an 8.2 Mbps pace to 45 Mbps, and the simulator's `ratestep` and `jitter30` tests, which a run that could only lower the pace failed, pass. Lowering is unchanged.
  - Up-probe (round 6): only samples that span more than one burst (n > 16) count. A counted sample spoils its window when ratio > 1.10 and sample_recv_spread_us − sample_send_spread_us ≥ PROBE_EXCESS_MIN (400 µs), or the path's jitter J (below) when that is larger (issue #169). A window that holds ≥ 5 counted samples, none spoiled, raises the pace: pace = min(1.25 × pace, PACE_MAX). A window closes at its first sample at least 2 s after it started; a clean window with fewer than 5 counted samples stays open until it has them, while a spoiled one closes and restarts on time.
  - Why single bursts do not count: their spreads compare the send loop with the bottleneck's serialization of 16 back-to-back datagrams, not the pace with the path's capacity. With connected sends they read above 1.10 in 27 % of samples (excess p90 256 µs), and at about 110 samples a second a busy stream left nearly every window spoiled, so the pace held at 300-375 Mbps for 60 s with no cut. The same holds, smaller, for the last burst of a multi-burst sample: its serialization exceeds the send loop's time for it by (b − 1) × (serialization − send call), about 55 µs at 600 Mbps and 1400 bytes.
  - Why PROBE_EXCESS_MIN is 400 µs: below it sits that jitter (excess p90 256 µs on connected sends) and the last burst's serialization; above it a pace that really exceeds the path shows on any frame large enough to matter. At 1.25 × a 600 Mbps capacity the excess is 3.3 µs per 10 kbit, so a frame from about 150 KB on spoils its window (busy changes are 206 KB at p50, a full-screen text flip 603-735 KB); on the simulated 600 and 300 Mbps paths the pace settled at 1.22-1.25 × the capacity, with no cut and no loss. A window raises only if every counted sample in it is clean, so with N counted samples and a spurious-spoil probability p per sample it is clean with probability (1 − p)^N: about 0.8 at p = 0.1 % and N = 220 (a busy window), 0.1 at p = 1 %. The share of multi-burst samples on the owner's wired path whose excess reaches 400 µs is not measured yet; the merge measurement checks that the pace reaches at least 0.9 × the measured capacity after warm-up.
  - The path's jitter J (issue #169): the pacer keeps its newest JITTER_SAMPLES (16) samples of at most JITTER_SAMPLE_SHARDS (48, three bursts) shards, none older than JITTER_HISTORY (30 s), each with its excess (receive − send spread) and the capacity it read. With at least JITTER_SAMPLES_MIN (8) of them, and their capacities disagreeing (the second highest above BOTTLENECK_AGREEMENT² ≈ 1.56 × the second lowest), J is the spread of their excesses from the second lowest to the second highest; otherwise J is 0. A sample is judged by the J told before it. The spoil threshold is max(PROBE_EXCESS_MIN, J), and a bottleneck sample whose excess is below J still counts towards a run but does not restart the up-probe window; a completed run restarts it as before. BOTTLENECK_AGREEMENT and BOTTLENECK_RAISE_MAX are unchanged, and J is not carried across attempts.
  - Why the spoil threshold follows the path's jitter (simulator evidence only, not run on hardware): on the `relay` impairment's 10 ms jitter a frame's excess does not depend on its size (p50 about 4.3 ms, p90 about 8.6 ms on the link after it stepped from 8 to 50 Mbps), so about 29 % of multi-burst samples spoiled their window and about 17 % were bottleneck samples that restarted it, and the pace hardly climbed: of 30 seeds per mode none reached 35 Mbps within 60 s of the step (at 60 s auto paced 6.8-17.0 Mbps, p50 9.5, manual 10.9-34.4, p50 16.9). With J, 24 of 30 auto and 30 of 30 manual seeds reach 35 Mbps (median 38.4 s and 32.6 s after the step), and at 60 s auto paces 13.6-65.2 Mbps (p50 43.0), manual 16.0-66.6 (p50 43.1). Small samples tell the jitter because a pace above capacity shows little in their excess while the capacities they read scatter on a jittery path. At a slow bottleneck without that jitter (`rate8`) their excesses spread as well, by the bottleneck's serialization of frames of different sizes (11-25 ms), but the capacities they read agree, which is what the agreement gate tells apart; without the gate the simulator's `rate8` sustained-run test failed. A large frame over capacity on a jittery path still spoils, since its excess grows with its size past J. The cost, measured on the same 60 runs (30 seeds, auto and manual) with the code before this change and with it: the pace's peak after the step was 6.8-34.4 Mbps (p50 13.7) before and is 13.8-76.4 Mbps (p50 57.4) now, 76.4 being 1.5 × the 50 Mbps link; the link's queue dropped datagrams after the step in none of the 60 runs before and in 7 now (1 auto, 6 manual; up to 1094 datagrams); the loss events the viewer reported in FEEDBACK in the 60 s after the step were 0 before and 0-17 now (auto 0-8, manual 0-17). No attempt ended after presenting, before or after. On paths without that jitter J stayed at or below PROBE_EXCESS_MIN (400 µs), so the threshold was unchanged (simulator evidence): the 5-seed `transport_sweep` printed the same lines before and after, and in the 60 fixed seeds of `relay` (auto and manual, busy and text) no attempt ended after presenting, failed or presented late, before and after. J is not 0 on a clean path while the pace is well below capacity (a 300 Mbps start on a 1 Gbps LAN): single-burst samples read the link rate and those of 17-48 shards read the pace, so their capacities disagree and J is a few hundred µs. Jitter on hardware (Wi-Fi, scheduler stalls) is unmeasured.
  - Why a short window stays open: a full-screen text page changes about every 533 ms and its other captures are a few kB (fewer than 8 shards, no sample), so a 2 s window held four samples and, restarting empty, never raised the pace.
  - The send spread a sample is judged by (issue #200). For the frames of more than one burst it sent within the last SENT_KEPT_FOR (REASSEMBLY_AGE + FEEDBACK_SILENCE_FAIL, 3.5 s) plus two of the viewer's smoothed round trips, at most SENT_SHARDS_KEPT (2^18) send times in all, oldest dropped first, the host keeps the time it sent each shard, in the order sent. For a sample of such a frame it counts the shards it sent in the sample's spread, s: from the frame's first to the first sent at sample_send_spread_us after it. When the path lost L = s − n ≥ JUDGED_LOSS_MIN (16, a burst) of them and at least 1 in JUDGED_LOSS_SHARE_IN (10), the sample is judged, for the bottleneck rule, the up-probe and J alike, with sample_send_spread_us × (n − 1) / (s − 1) as its send spread; otherwise, or for a frame the host no longer holds, with the viewer's. The capacity is unchanged, and so are FEEDBACK and every other message. Why (simulator evidence only, not run on hardware): the viewer's send spread spans the send times of the first and last of the n shards it received, and the shards the path lost between them were sent in that span too. A queue that overflows lets through about a link's worth of a frame sent above its rate, so the receive spread of what arrived matches the send spread of all that was sent, and the ratio reads about 1.0: the sample is clean, it counts towards the up-probe, and no bottleneck run cuts. Scaled, the send spread is the time those n shards take at the pace, and the ratio reads the pace against the link: a queue that drops a third reads 1.5. Before, on `rate8` the up-probe raised the pace from 7.2 to 9, 11.25 and 14.1 Mbps while the queue dropped a third of every key frame, and the attempt ended `no_video` 93 s in and every next attempt, starting at the carried pace, the same way (a gate's seeds, now a fixed row of `the_rate8_sustained_runs_keep_video_in_both_modes`); on `ratestep`, whose queue is 100 ms at 8 Mbps also while the link runs at 50 Mbps, the busy screen's 980 kB start key frames overflowed it at the start pace and no session presented (30 of 30 seeds per mode, every attempt `loss_storm` with the pace at 300 Mbps). The judgement applies to any sample from a frame of more than one burst (16 shards) whose send times were kept, including a sample of 8 to 16 shards; such a sample can now be scaled and feed the bottleneck rule and the jitter measure. The count of shards sent within the viewer's span stops at the first shard sent at the span's end time, so burst-mates sent in the same microsecond are not counted; this can under-count by up to 15, which only ever lowers the measured loss, so it never makes a cut but can miss a marginal overflow of 16 to 31 lost shards.
  - Why only for a loss that random loss does not explain: random loss leaves the shards that arrive at their places, so the receive spread already matches the viewer's send spread, and the last burst's arrivals are the link's serialization, not the send loop's, which the scaled spread no longer offsets. Scaled for every loss, a 17-shard sample that lost one at 45 Mbps behind a 50 Mbps link read 1.12 with an excess of 445 µs and spoiled the up-probe's window; an earlier form of this rule, the time the first n shards took to leave, read a loss across a burst's boundary as a burst interval of excess. On a 400 Mbps link with `loss1` or `bursty3` and the pace cut to 45 Mbps (`a_lossy_link_faster_than_the_pace_lets_the_pace_climb`), 20 s after the step the pace was 214-419 and 268-419 Mbps over 20 seeds before this rule, 137-214 and 87-335 with that earlier form, and is 214-419 and 214-419 with the gate, with no cut after the step in any run of the three. Random loss of a few percent, in bursts of a few packets as `bursty3`'s (mean about 4), loses fewer than 16 shards of a sample; a queue that overflows under a pace a tenth or more above its rate loses more from a frame of a few bursts. A pace less than a tenth above the link is not scaled for, and a key frame over a slower overflow is judged as before. Over 20 seeds the outcomes on `awdl`, `jitter1` and `jitter30` (the same step from 50 Mbps) were the same with each of the three forms, the lossless links giving no sample a loss to judge.
  - Otherwise unchanged. The receive spread counts as capacity only when it clearly exceeds the send spread of the same shards, so a sender-limited stream cannot ratchet the pace down.
  - Taking a cut back on a quiet path (frame pacing, 2026-10-19). A bottleneck run that lowers the pace remembers the pace it lowered. Until the pace is back there, each counted sample (n > 16) that kept up with the pace (ratio ≤ 1.10, whatever its excess), of a frame sent at the pace (its first shard sent no earlier than the pace's last change by a sample or an overflow), taken while the path is quiet, raises the pace one up-probe step at once: pace = min(RECOVERY_STEP (1.25) × pace, the pace the run lowered, the highest pace that such samples kept up with in the last KEPT_UP_HISTORY (30 s)), and the up-probe's window starts again from it. Above that pace only the up-probe raises, as before. A sample of a frame whose send times the host no longer holds (§7.3, issue #200), as every frame of one burst, takes nothing back. The path is quiet when it lost nothing in the last QUIET_LOSS_FREE (10 s, the span of p_level): no shard before FEC (p_level 0, §7.2, and no FEEDBACK whose counts show a shard lost since the one before, however few shards its window expected, since p_level leaves out a window of fewer than FEC_MIN_EXPECTED, 50) and no loss event in a FEEDBACK; and when the newest delay sample (§7.7), no older than QUIET_DELAY_AGE (1 s), met no queue: its owd within QD_LOW (3 ms) of the minimum over the last 10 s. Without such a delay sample the path is not quiet. A later run that lowers the pace again replaces the pace to take back with its own; when the pace it lowered was one a take-back step set, it also drops the paces kept up with from that pace up, since the path no longer carries them, so the next take-back stops below it and each slowdown is taken back once rather than back and forth. A run that holds or raises the pace leaves the pace to take back as it was. A local queue overflow cut (§5.16), a new loss event in a FEEDBACK, or a FEEDBACK that shows a shard lost ends the taking back of that cut: a path that is quiet again 10 s later is quiet for the next cut, not for this one. Nothing of it is carried to the next attempt. Why: on the owner's routed wired LAN (2026-10-19, `dm_replay` between two Macs, 600 kB frames at 2 per second, no loss in any run) the path carried 285-654 Mbps from one frame to the next. One run of three samples, the last reading 384 Mbps, cut the pace from 586 to 297 Mbps, and at the end of the 20 s run the windows had raised it to 464 only: frames took 14.8 ms from encoded to complete at p50 against 12.2 ms with the pace fixed at 900 Mbps. A window needs 2 s and five counted samples, which a full-screen text page gives in 2.7 s, so three steps took about 8 s. Taking back is safe only where the cut cost nothing: a path that lost a shard or a frame in the last 10 s, or whose newest frame queued, keeps the windows; on a shallow bottleneck that the raise would overflow (`rate8`), its first lost shard or loss event ends the quick steps for that cut, so the pace returns no faster than the up-probe raises it, and only a later cut, on a path quiet again, is taken back. Why the three conditions on the sample (simulator evidence): taken back by any sample that did not spoil, the pace on the 100 Mbps bottleneck (`bneck100`, busy) went from the cut's 90 Mbps to 174-177 Mbps within 1-2.5 s, where a second cut caught it, and then held about 140 Mbps, so `bottleneck_100mbps_still_detected` (the mean pace after the first cut within 80-120 Mbps) failed in 40 of 40 random seeds. A link slower than the pace by little shows it in the ratio of each multi-burst sample while a small sample's excess stays below PROBE_EXCESS_MIN, so the sample must keep up; the samples of frames sent before a step come in after it and read the old pace as kept up with, so the frame must have been sent at the pace; with both the test still failed in 38 of 40. And a step from below a link to 1.25 × above it reads a ratio below BOTTLENECK_RATIO, so no run cuts it back: on a 25 Mbps link with an 800 kB queue, cut to 22.5 Mbps from the start pace, one step to 28.1 Mbps read 1.22 thereafter and filled the queue until the attempt ended `loss_storm` (`admission_holds_at_most_two_unsent_frames_and_never_requests_key_frames`, 40 of 40 seeds). So the pace is taken back only to one the path was seen to carry. With the three conditions both tests pass in 40 of 40 seeds. A link that slows for good still leaves the paces it kept up with before within KEPT_UP_HISTORY: on a 600 Mbps path that fell to 300 Mbps behind an 800 kB queue (`a_path_that_slows_for_good_keeps_the_pace_near_it`), full-screen text cut the pace from 732 to 272 Mbps, and one step took it to 340 Mbps, which reads 1.13 on the slower link: no further step, and no run cuts it. The up-probe settles there too, one clean window later (with the take-back disabled the pace reached the same 340 Mbps), as on any 300 Mbps path (`the_pace_settles_near_a_300_megabit_path`: 260-390 Mbps, §16.4), so with or without the take-back the pace does not settle at or below such a link; nothing was lost and no attempt ended. Undoing a step that the first counted sample of a frame sent at it read slower than the path (ratio above PROBE_RATIO), and taking that cut back no further, was tried and rejected: a step taken while a slow phase lasted ended the take-back, so `a_quiet_path_takes_a_cut_back_once_it_is_fast_again` failed in 40 of 40 seeds, and so did `the_session_clocked_ratestep_keeps_video_through_the_slow_window_in_both_modes` (in the seed looked at, its attempts ended `loss_storm` after the cut to 8 Mbps), against 40 of 40 passing without it. Simulator: `a_quiet_path_takes_a_cut_back_once_it_is_fast_again` (a 600 Mbps path with a 4 MB queue at 300 Mbps for 2.5 s, back at 0.9 × the lower of the path and the pace it cut within 4 s; with 1 % loss the windows alone), `a_path_that_slows_for_good_keeps_the_pace_near_it` (the pace within 260-390 Mbps over the last 10 s of 40, no loss event, no ended attempt), the pacer's `a_cut_on_a_quiet_path_is_taken_back_per_clean_sample`, `a_cut_is_taken_back_no_higher_than_the_path_kept_up_with` and `a_cut_of_a_taken_back_pace_is_taken_back_no_higher_than_below_it`, and `a_lost_shard_shows_however_sparse_its_window` (§7.2's counts). Not yet run on hardware.
- The bottleneck rule and CONSTRAINED_BELOW_PACE are unchanged in round 6; a single-burst sample that is not a bottleneck sample still resets the consecutive count. No hold after a cut was needed: on the simulated capacity-limited paths the up-probe settled below the bottleneck ratio instead of raising into a cut (§16.4).
- Carried across attempts (`quality` sessions only). When a validated attempt of a session that settled `quality` ends, the host engine keeps what its pacer learned: the pace, the bottleneck samples of a run not yet acted on, and the end of its constrained hold. The session's next attempt takes it up at its validation, before its first SetBitrate, when it validated on the same path (the same datagram_size, the same host address it sends from, the same viewer address; the viewer's port is not compared, since every attempt has a new endpoint) and no more than LEARNED_KEPT (30 s) after the earlier attempt ended: its pace is the kept pace, never above PACE_START and within its own bounds (an earlier attempt that the up-probe had raised past PACE_START still gives a retry that starts at PACE_START), its bottleneck run continues with the kept samples, and it is constrained at least until the kept hold ends. Only the start is bounded by PACE_START: the kept samples are bottleneck samples, and the cut they complete moves the pace as every cut does (down to 0.9 × the median, within the pacer's bounds, or up by at most one step of 1.25 × when its samples agree), so a carried run may raise the pace one step above the kept one, and above PACE_START from a kept pace near it; it never raises it past the measured capacity, except at the pacer's floor (the clamp to PACE_MIN, QUALITY_PACE_MIN in a `quality` session, which a very slow measured capacity is lifted to). Discarded: on another path, after LEARNED_KEPT, with the session (the record lives in the session's host engine), and in step 1's sessions, which start every attempt fresh as before. An attempt that never validated learned nothing and leaves the earlier record as it was; one that validated replaces it. The up-probe window is not carried, so a carried pace rises by the up-probe as from any cut. Why: an attempt that ends with `loss_storm` or `no_video` on a slow path (§7.8) has usually just measured the path; a retry that started again at 300 Mbps would overflow it again with its first key frame, and on `rate8` no attempt ever presented. With the pace carried, the next attempt sends its key frame at the measured rate; the simulator's `rate8` rows present within the native viewer's retry ladder and then settle (quality controls design, §15). Why 30 s: the native viewer gives up a session that has not presented for that long, so a record older than that belongs to a path no retry has been on.
- The close wait (`quality` sessions only). The viewer tells a failure twice, by its CLOSE on the media path and by DM_STATE failed on the session's control, and the FEEDBACK it sent before failing is on the media path ahead of its CLOSE. Where control is the faster path, DM_STATE overtook that FEEDBACK, the host ended the attempt before it read the measurement, and every retry started again at PACE_START: through the simulator's `relay` impairment, whose control is not delayed, as under the viewer's `--fault route:relayed`, no attempt presented (issue #169). So a validated attempt that hears DM_STATE failed first sends no more video (the frame being sent is abandoned and unsent frames are discarded, as at HOST_CONSENT_PAUSE, §6.4), ignores RECOVER and INPUT, and goes on reading FEEDBACK until the viewer's CLOSE arrives or QUALITY_CLOSE_WAIT (250 ms) passes. It then ends with the reason DM_STATE gave, whatever ended the wait, and sends no CLOSE of its own. Its stop (StopCapture, the input lease, DM_HOST_STATE stopped) comes up to QUALITY_CLOSE_WAIT later when no CLOSE arrives. Meanwhile keys and buttons the viewer held stay down on the host until that stop revokes the lease, at most QUALITY_CLOSE_WAIT after the DM_STATE; a PING is still answered and a pending HOST_ACK may still go out, since neither is video; and the viewer's next offer, which the native viewer's retry ladder sends as soon as 150 ms after a failure, supersedes the attempt and so ends the wait early, still with the reason DM_STATE gave. DM_STATE stopped, and DM_STATE failed in step 1's sessions or for an attempt that never validated, end the attempt at once as before.
- Only the bottleneck rule and local queue overflow (§5.16) lower the pace, and no bitrate-derived floor overrides a measured capacity: a slow link is paced at its measured rate. A large key frame then simply takes longer to send; its shards keep arriving, so the tail-loss probe of §7.6 rule 3 never fires on it.
- Constrained only when slow. Before round 5 every bottleneck cut constrained the path, and the design treated a link slower than 3 × the bitrate target as constrained. The target is application-limited (it starts at 25 Mbps and rises only while media fills half of it, up to its ceiling, 50 Mbps unless the viewer asks for up to what its path and codec carry, 200 Mbps for H.264, HEVC and AV1), so a test against it moves 4× with the content: at the start target a real 100 Mbps bottleneck would not count, at the ceiling a 330 Mbps link would. The test is therefore the pace after the cut against the fixed CONSTRAINED_BELOW_PACE, which the sweeps validated. A local-queue-overflow cut (§5.16) constrains as before.
- Shards sent again for a NACK (§7.6) take the pace and the average-rate cap like any shard, ahead of the frame in flight. They give no spread sample, the host keeps no send times for them (the record above holds the frame's own shards), and a frame a NACK completed gives the sample of its own transmission, as a lost frame does (§5.11). A frame sent while copies go out between its bursts has them inside both of its spreads, since the host's send times for its shards span them too, so its ratio is not skewed by them.
- The average-rate cap (§6.5) applies after pacing.
- The send thread runs at `QOS_CLASS_USER_INTERACTIVE` on macOS and `THREAD_PRIORITY_HIGHEST` on Windows (§5.3). A pacing wait sleeps on the timer until a spin margin before its deadline and spins the rest: 200 µs on macOS and Linux, 1 ms on Windows, whose `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` timer still wakes 0.4-0.6 ms late (§16.5); with a 200 µs margin the Windows send thread reached about half the pace for frames longer than one burst.

### 7.4 Host frame admission

Frames are skipped at the encoder input, never in a send queue: a skipped capture only replaces the pending buffer, which keeps the reference chain intact and needs no key frame.

- `FrameSink::ready()` is true when the controller is validated, not paused and not stopping, and at most one accepted frame is unsent (unsent: accepted and its sending not ended).
- The Direct encoder asks this admission gate before it starts any encode (§8.2). A capture that arrives while the gate is closed becomes the pending buffer, replacing an older one. When `ready()` turns true (the send thread finished a frame, the controller validated or unpaused), the controller calls `HostConfig::admission` on that thread; the integration then kicks the encoder, which encodes the newest pending buffer.
- `submit` accepts the frame (assigning its id, §7.1) unless:
  1. the controller is not validated, is paused or is stopping: refused;
  2. two frames are already unsent, which happens only when the encoder bypassed the gate: refused and counted in `dm_host_drops`; the controller then refuses non-key frames until a key frame and emits RequestKeyframe unless a key frame is already requested, unsent or being sent;
  3. the frame is not a key frame while the controller awaits one (after rule 2, after unpausing, after an honored RECOVER, at start): refused, so a requested key frame never queues behind P-frames the viewer would drop anyway.
- Hard cap: 2 unsent frames and 8 MiB. Consent pause and stop discard unsent frames (§6.4, §7.1).
- Start hold (`quality` sessions only). When an attempt validates while the quality policy waits for a size reduction it gave (SetQuality with a smaller long edge, not yet applied by the owner: quality controls design, §6), its start key frame is not admitted at the size the reduction replaces: such a key frame is refused and spends the start request, because the owner's new encoder session at the new size begins with a key frame of its own (§8.4), which becomes the attempt's first frame. A key frame of any other size ends the hold. The hold lasts at most until the policy stops waiting (QUALITY_SWITCH_WAIT, 1 s after the SetQuality); then the attempt requests a key frame at the size it has, unless one is requested or queued. Why: on a slow path the policy reduces the size before the first frame of a retry is sent, and a native-size key frame (0.4-1.1 MB on `rate8`) would take longer to send than the attempt can wait for its first frame. Two edges of the hold are known and left as they are. A reduction the policy withdraws while an attempt holds (a size request or a window change that cancels it) does not release the hold: the attempt goes on refusing start key frames at the size the reduction replaced until `until`, at most QUALITY_SWITCH_WAIT (1 s) after the SetQuality, and then requests a key frame at the size it has. And the hold counts against the viewer's no-video limit (NO_VIDEO_TIMEOUT, 1.5 s from validation for the first complete key frame, §12.1): a hold that runs its whole second, the owner's new encoder session and the key frame's own sending can pass 1.5 s together, and the attempt then ends `no_video` and costs the viewer a rung of its retry ladder (the first rung is 150 ms) before the next attempt starts at the size the policy settled on.
- What the gate's wait is not (`quality` sessions only). The quality policy's `host_busy` (quality controls design, §5: capture → encoded p90 over 2 s above 0.75 × the frame interval, or over 20 % of captures replaced, "while the pace is not the limit") is to read the encoder. The attempt keeps the spans in which its gate was closed (from its start, which is unvalidated, through every pause and every time two frames were unsent), and each first encode's sample for the policy leaves out the part of capture → encoded that its capture spent at the closed gate: that wait is the pace's. The encode that opens an encoder session (the attempt's first, and the first of each new size), and the captures taken before it was out, are not samples either. The share of captures replaced is counted from that opening on, once a whole 2 s window has passed since it, because the captures behind an opening replace each other while it runs. Nor does it count captures that replaced each other while the gate was closed: both encoders leave a replacement out of `replaced_pending` (§8.2) when the pending buffer it replaced was one the closed gate refused, until the next encode starts (the Windows encoder also ends that hold when its transform asks for no input, a new one warming up included), as they already left out one the frame-rate cap held; a replacement behind an encode in flight, or before the encoder asked the gate, still counts. A capture the pace holds is the pace's, whatever the condition's `limited` and `constrained` say. `dm_capture_to_encoded_us` still records the whole time, gate wait included. Before (issue #169), both measures read the pace and the openings as a slow encoder. On the text page, whose 603 kB changes and key frames take longer than a capture interval to send, a session in auto stepped down for `encoder_slow` within its first second in the simulator, and every size step opened a session whose replaced captures gave the next one 2 s later, down to the floor. The hardware rerun of 2026-10-15 stepped down on the text page on a clean link, and at the start on `jitter30`, `bursty3` and `relay`, also on the busy screen. The simulator's tests are `a_capture_held_at_the_admission_gate_is_no_slow_encoder` (the text page on a clean link and on `bursty3`), `the_start_of_a_clean_session_is_no_slow_encoder` and `a_sustained_slow_encode_steps_down_with_encoder_slow`. The busy screen's start step-down was not reproduced in the simulator. Not yet rerun on hardware. After that rerun (`docs/latency.md`, "Since the rerun: the replaced share and the text page"): `ratestep`'s `encoder_slow` 2.1-2.7 s into a new attempt came when the replaced share's first window closed, which the code attributes to captures replaced at the closed gate, and those are now left out (above); the simulator did not reproduce that step-down, before or after. The text page's four step-downs per run are not changed by that, and the code and the simulator point to a different cause: the encode of a full-screen change itself. Such a change encodes more slowly than anything else on the page (16.8 ms submit → output after idle at 1236x800 on the M3 Max, §8.1's companion probe), and on the text page the changes are more than a tenth of the captures, so the encode p90 is theirs; once it is above 0.75 × the interval (12.5 ms at 60 Hz, 6.25 ms at 120 Hz) the condition holds with no capture waiting behind those encodes. In the simulator, with each encode taking 3 ms plus 12 ms per MB of frame (10.2 ms for a 603 kB change), the text page in auto at 120 Hz stepped down four times on `clean` and on `jitter30` in each of two runs, with or without the gate's replacements, and its step-up was reverted (`probe_failed`) when the condition held again, which is also the hardware's last reason on `jitter30`; with a 3 ms encode, or at 60 Hz with the same model, it did not step down. The rerun's results do not record its host's capture rate (the host desktop of the quality rule's first run, 2026-10-10, captured at 60 Hz, `capture_fps` 60), and no capture → encoded figure of the text page's changes at 1920x1080 on that host is recorded, so this is the cause the code and the simulator show, not one measured there. By the owner's decision of 2026-10-15 (the quality design's §5), an encode's sample counts in the p90 only when a capture waited behind it, one taken before that encode was out, which the attempt sees as the next first encode comes out; a sample nothing waited behind counts as none. The median of all the samples, at least 10 of them, above the same 0.75 × the interval holds the condition too: an encoder whose typical encode is too slow for the rate is slow whether or not anything waited. In the simulator the bench's text flip alone (`a_long_encode_no_capture_waited_behind_is_no_slow_encoder`, 10.2 ms per flip at 120 Hz) no longer steps down on `clean` or `jitter30`, a 12 ms encoder still steps down on the busy screen and the text page before 2.17 s, and every sixth encode taking 20 ms on the busy screen, with captures waiting behind it, steps down by the waiting half alone; each passed 40 runs of random seeds. The rule takes `capture_us` as when the capture reached the encoder; a host that stamps it earlier makes a capture that came just after an encode finished count as waiting behind it, which is not measured on hardware. Not yet rerun on hardware.
- Admission never requests a key frame. Key frames are requested at StartCapture, at unpause, after a rule 2 refusal, for an honored RECOVER (§7.6) and by the encoder itself on a size change (§8.4).

### 7.5 Receiver reassembly and ordered delivery

- The expected frame id at attempt start is 1.
- Per frame: the arrival time (§11.2) and send_us of the first and the completing shard, the received set, the highest index seen, the stall time (§5.11) and whether a tail-loss PING was asked for since its last shard (§7.6). At most 8 frames or 8 MiB, counting every shard held, VIDEO_RETX copies included (§7.6), and checked for each shard added: a new frame beyond either limit, or a shard of a tracked frame beyond the 8 MiB, makes the oldest incomplete frame lost, as often as it takes; when no incomplete frame is left to lose, the shard is dropped. A frame lost or passed over while room was made is not tracked again. Until the NACK review the bytes were checked only when a new frame began, so frames that went on growing, in their own shards or in copies, could hold more than 8 MiB (9.3 MB in the reassembly fuzz). A frame whose first shard arrived REASSEMBLY_AGE ago is lost, whether or not its shards still arrive (memory bound). REASSEMBLY_AGE is FRAME_SILENCE_FAIL (2.5 s): a frame whose shards stop is lost by the backstop (§7.6 rule 3) long before, so the age is only the hard cap on how long a frame that trickles in holds what it sent, and since nothing newer is delivered while a frame is tracked, a presenting attempt fails for FRAME_SILENCE_FAIL no later than the cap could end its frame. Until issue #169 the age was 500 ms, counted from the first shard while the shards were still arriving: at a 7 Mbps pace no frame above about 420 kB could complete, the hardware's busy key frames under the constrained cap (402-416 kB) sat at that edge, and on `rate8` every attempt of both quality modes ended `no_video` once one larger frame was lost (`docs/latency.md`, the issue #169 rerun). Not yet rerun on hardware.
- Complete when k distinct shards arrived: reconstruct if needed, trim to frame_bytes, check the prefix (§5.10); a failure makes the frame lost.
- A KEY frame with discarded_before d marks ids F − d … F − 1 as discarded: not lost, not counted, no RECOVER. A shard of it marks them whether it came in VIDEO or in a VIDEO_RETX copy.
- Delivery is strictly in frame_id order. A complete frame waits while an older frame is neither delivered, lost nor discarded, also while a NACK for the older frame waits for its answer (bounded by §7.6 and the memory bound).
- After a loss, non-key frames are dropped (counted `frames_dropped_waiting`) until a complete KEY frame with an id above the lost id; it resets the expected id and is delivered.
- Delivered frames go to the frame callback on the receive thread (§13.2).
- A completed frame retires 2 ms after a newer frame's first shard arrived, also when it was delivered before that shard, or RETIRE_AFTER_COMPLETE (100 ms) after it completed, whichever is first; its counts then enter shards_received and shards_expected. The 100 ms (50 ms before round 5) lets parity held behind a link blackout of up to 95 ms count as received. A lost frame counts at its loss and retires LOST_RETIRE_AFTER (100 ms) later, crediting late shards until then (§7.2). Shards of retired frames are ignored.

### 7.6 Loss detection and recovery

A frame F that is neither complete nor discarded is missing when rule 1, 2 or 4 holds, and lost when rule 3 or 5 holds or when it is missing and may not be asked for again (NACK, below):

1. a shard of a newer frame arrived at least REORDER_GRACE (2 ms) ago (the host sends frames in order, so F's remaining shards were already sent);
2. speculative: received(F) + (k + m − 1 − highest_index_seen(F)) < k, meaning F cannot complete even if every higher-index shard arrives, and no reordering was seen in the last 5 s (reordering: a shard with an index below its frame's highest seen index, or a shard of an older frame after a newer frame's shard);
3. backstop: shards of F arrived, but none for TAIL_PROBE_BACKSTOP (200 ms), below KEY_WAIT_TIMEOUT;
4. a PONG or HOST_ACK whose last_sent_frame_id ≥ F arrived at least REORDER_GRACE ago; this covers frames of which no shard arrived at all, and frames whose tail was lost (below);
5. the memory bound of §7.5.

NACK. A missing frame is asked for again instead of lost when the viewer knows its smoothed round trip, fewer than NACK_FRAMES (4) other frames are asked for, it was asked for fewer than NACK_ROUNDS (2) times, it can still be delivered (while the viewer waits for a key frame, only a key frame can), no lost frame cuts it off (a lost frame before it with no key frame known in between, or any lost frame after it, both of which lose it at once, below), and its answer can arrive within NACK_WAIT_MAX: 2 × srtt + asked × g + NACK_MARGIN ≤ NACK_WAIT_MAX, so a frame that lacks more shards than the link carries in that time is replaced by a key frame instead. The NACK (§5.17) names the frame's missing indices from the lowest, as many as it lacks to reach k and a margin of ceil(lacking × m / k), in at most 16 runs; a frame of which no shard arrived is asked for whole. Its own k is unknown, so asked is then the k of the newest frame whose shards began to arrive; the host answers a whole NACK with the frame's k data shards (below), which leaves its parity for a second round. It then waits clamp(2 × srtt + asked × g + NACK_MARGIN (2 ms), NACK_WAIT_MIN (3 ms), NACK_WAIT_MAX (150 ms)) for the answer, g being the shard-gap EWMA below. Meanwhile rules 1-4 and the tail-loss probe do not apply to the frame; the memory bound does, and the frames behind it wait (§7.5). When the wait ends with the frame still incomplete it is asked for once more, and after that wait it is lost, which starts the RECOVER below. A loss of any frame, by any rule, also loses at once every frame a NACK asked for that comes before it, or after it with no key frame known in between: the loss costs a key frame, those frames could no longer be delivered, and waiting for their answers would only hold back the RECOVER and pile the losses behind them into one burst (in the simulator every first attempt of a `rate8` or `relay` quality session ended `loss_storm` that way, §16.4). A NACK for a frame that the same pass then loses this way is withdrawn before it is sent, and counts neither as sent nor as expired: before the NACK review a pass could send a NACK for a frame it lost a moment later. A shard that arrives in VIDEO_RETX completes the frame like any other; it is no reordering, opens no id, and enters no count (§7.2) and no sample (§5.11). A frame a copy completed gives no delay sample, since the copy's send_us is from its first transmission (§5.11 owd_frame_id); FEEDBACK keeps naming the latest frame that gave one. An original that arrives late at an index a copy already filled counts as received. Copies count toward the memory bound (§7.5), and a key frame's copy marks the frames its discarded_before names (§7.5). Rule 2 does not lose a frame that is asked for, or that may be asked for by the tests that cost nothing (round trip known, a round left, room among the NACK_FRAMES, deliverable): it leaves it to rules 1 and 4, which find it once its sending has ended and the host holds all of it, and which lose it then if the costlier tests (cut off by a loss, answer beyond NACK_WAIT_MAX) refuse the NACK. Rule 2 is checked for every shard, so it does not build a NACK to decide. A frame lost at the backstop (rule 3) is not asked for: no shard and no PONG came for TAIL_PROBE_BACKSTOP, so the path, not the frame, is in doubt. The NACK sweep of §16.4 sent no RECOVER in any case's measured window once NACK was in, so the backstop lost no frame there and asking at it would change nothing measured.

A frame a NACK brought back is no loss: no loss event (FEEDBACK, the bitrate rule, the loss storm), no RECOVER, no key frame. The viewer counts NACKs sent, frames a NACK brought back and frames lost although a NACK asked for them (`ViewerStats::nacks_sent`, `nack_recovered`, `nack_expired`). Against a host that does not answer NACKs, a loss reaches RECOVER after the two waits, up to 2 × NACK_WAIT_MAX later than before; no version number changed, since this is a development build.

Silence alone never loses a frame. Rule 3 is a tail-loss probe: when a tracked frame F with at least one shard has had no shard for SILENCE = max(SILENCE_MIN (20 ms), 4 × g), where g is an EWMA (gain 1/16) of the gaps between consecutive shard arrivals within a frame, counting gaps under 50 ms, and F was not probed since its last shard, the endpoint marks F probed and sends a tail-loss PING. A new shard of F clears the mark, so every silence probes once. The PONG answering it carries last_sent_frame_id, so a real tail loss is declared by rule 4 about one round trip after the silence. The host sends PONGs from the same socket and service class as VIDEO, so a PONG sent while the uplink holds datagrams (a Wi-Fi radio off channel) queues behind F's held shards and cannot declare F lost: before round 5, rule 3 declared each such hold a loss (on the owner's Wi-Fi host, 80-91 ms every 520-533 ms: 21-23 loss events and about 100 forced key frames in 53 s of a busy desktop). A large frame on a slow link keeps arriving and is never cut off by its age.

Tail-loss PINGs are ordinary PINGs (§5.8): their PONGs feed RTT and the clock (§11.1). A requested PING goes out at once, unless any PING went out in the last PROBE_PING_SPACING (5 ms), and then at that boundary; a periodic PING sent meanwhile answers the request. They take tokens from their own bucket of 3, refilled at 30 per second, and wait for a token. Periodic PINGs keep their schedule (§6.1, §6.4) and are never delayed by tail-loss PINGs. All PINGs therefore average at most 40 per second, and stay below the host's PONG limit of 50 per second (§6.4) even in the worst second (3 + 30 tail-loss PINGs and 10 periodic, 43; 42 measured with a probe requested every millisecond, §16.4). Above that limit rule 4 would silently degrade to the backstop.

Loss events: a lost frame of which at least one shard arrived is one event; a maximal run of consecutive lost ids of which no shard arrived is one event. FEEDBACK loss_events, the bitrate rule (§7.7) and the loss storm (§7.8) count events, so one outage counts once.

On the first loss while not already waiting: wait for a key frame (§7.5); send RECOVER {last_good, lost, reason} (twice, §5.12); resend it every clamp(3 × srtt + 2 × frame_interval, 50, 200) ms (frame_interval from the last 16 frames' arrival spacing, else 16.7 ms) until a complete KEY frame with a higher id arrives. While waiting, every new loss event sends a RECOVER at once naming its newest lost id, so a lost recovery key frame is re-requested without waiting for the resend timer. Decode errors and stream errors reported by the addon (§9.2) enter the same state with their reasons and the addon's frame id as lost_frame_id. Waiting longer than KEY_WAIT_TIMEOUT (700 ms) fails the attempt with `no_video`, unless a key frame with an id above the lost id is being received then (tracked and not lost: its shards still arrive): the wait then goes on, and fails as soon as no such frame is arriving (the one that was is lost by the speculative rule, the backstop or the memory bound, with no newer key frame behind it), and at the latest once the wait has run REASSEMBLY_AGE (2.5 s), whichever key frames arrive: that cap bounds a chain of key frames that each arrive and never complete as well as one frame, also in ACTIVE once a key frame was delivered, where neither NO_VIDEO_TIMEOUT nor FRAME_SILENCE_FAIL runs. The cap counts the wait's running time as KEY_WAIT_TIMEOUT does: the time a key-wait hold kept the wait from counting is left out, so a wait that began under a display switch's hold has the same time for an arriving key frame after the release, and a hold adds at most KEY_WAIT_HOLD_MAX (2 s) to it. Before, the cap counted from the wait's start: in the simulator a wait begun under a hold released 1.8 s later, with a key frame always arriving in ACTIVE, failed `no_video` 700 ms after the release; it now fails 2.5 s after it. FRAME_SILENCE_FAIL and NO_VIDEO_TIMEOUT run as usual, and no hold moves them: in PRESENTING a wait delivers no frame, so FRAME_SILENCE_FAIL ends it at the latest 2.5 s after the last frame delivered, hold or not. Why: on a slow link a key frame can take longer to send at the pace than KEY_WAIT_TIMEOUT leaves after the RECOVER's round trip, the encode and a frame in flight ahead of it, and a new attempt would only send the same picture's key frame again at the same pace. On `rate8` at the full size with the hardware's key frame sizes (441 kB busy under the constrained cap), the simulator's key-frame waits (a decode error every 3 s, busy and text screens) took 300-670 ms, and one to three of every twenty passed 700 ms and ended their attempt while the key frame was arriving (issue #169). Until then the wait failed at its deadline whatever arrived. Not yet run on hardware.

Key-wait hold: a viewer that knows the host is switching its display (the display-switch design, section 6) holds this limit with `ViewerEndpoint::hold_key_wait`, so a loss just before or during the switch does not fail the attempt before the new display's key frame can land. Time under a hold does not count toward KEY_WAIT_TIMEOUT, for at most 2 s from the hold's start; then the limit runs as usual, also for a wait that began under the hold. Holding again while held does not restart the 2 s, and a release lets a running wait go on with the held time left out. The hold changes nothing else: RECOVERs are sent and resent as above, and NO_VIDEO_TIMEOUT, FRAME_SILENCE_FAIL and VIEWER_SILENCE_FAIL (§12.1) run as usual. An endpoint is one attempt, so a new attempt starts without a hold.

Host, on a RECOVER from the validated address naming frame L, it first lets go of the held frames up to L and their queued copies (NACK, below), whichever rule then applies: the viewer has lost L and drops every frame before the next key frame, so those copies would only take the pace. Until the NACK review a RECOVER ignored by rule 1 kept them.

1. Ignore it when a requested key frame has not yet been accepted by the sink, or the last accepted key frame K is newer than L (K > L): recovery is already under way.
2. Otherwise emit RequestKeyframe at once and set RECOVERY on the resulting key frame, unless 10 RECOVER-driven key frames were requested in the last second (then at the end of that second). If frame L or a later one is being sent, the send thread abandons its remaining shards; unsent frames after L are discarded (announced by the key frame's discarded_before), since the viewer would drop them. A later frame being sent is not a key frame (that would be K > L, rule 1); it is being sent when a decode error names the last frame delivered, or a loss names an older frame than the one in flight. Why: on a slow link the rest of a large frame held the key frame back. On `rate8` in the simulator a busy screen's change frame of about 900 kB, being sent when a decode error's RECOVER came, took 730 ms, and the key frame behind it had not begun to arrive when KEY_WAIT_TIMEOUT failed the attempt; with the frame abandoned, that key frame came 496 ms after the request. Until then only frame L was abandoned.
3. When frame L was a KEY frame, the new key frame uses the constrained QP cap (§7.7): SetBitrate with max_qp 44 before RequestKeyframe, restored after that key frame is accepted unless the path is constrained.

Host, on a NACK from the validated address (ignored, like RECOVER, during the close wait of §7.3): a frame whose sending completed is held for NACK_RETAIN (500 ms), within 64 frames and 8 MiB (§6.5); a frame the send thread abandoned is not held. The host queues the shards a NACK names of a held frame (the k data shards for a NACK without runs; before the NACK review, all k + m), each at most once at a time and at most k + m in all for the frame however often it is asked for, and sends them ahead of the frame in flight through the pacer and the average-rate cap, each as a VIDEO_RETX under a new packet number (§5.18). A NACK for a frame it does not hold is counted (`nack_unheld`) and changes nothing. Any RECOVER lets go of the held frames up to the one it names, and an honored RECOVER, a consent pause and the close wait of every held frame and queued copy: the viewer then drops every frame before the next key frame. HostStats counts `nacks`, `nack_unheld` and `retx_shards`; the copies' bytes are in `bytes`, not in `parity_bytes`.

Duplicates and resends of one loss are absorbed by rule 1; a lost recovery key frame (L ≥ K) is re-requested at once; rule 2 bounds the rate.

VideoToolbox decodes a P-frame whose reference is missing without reporting an error, so transport sequence numbers are the only loss signal. The ordered delivery above guarantees the decoder never receives a P-frame after a gap.

### 7.7 Bitrate control

The host controller keeps the encoder's media bitrate target (FEC not included) and its QP cap:

- Target: start 25 Mbps, floor 4 Mbps, ceiling 50 Mbps on every path. A `quality` request's `max_bitrate_kbps` above 50 Mbps raises the path's ceiling up to what the path carries: what its datagram size carries, 1 Gbps at datagram_size 1400 and 200 Mbps at 1200 (Tailscale), and no more than the attempt's codec's encoder takes, 200 Mbps for H.264, HEVC and AV1 (`VideoCodec::encoder_max_bps`); a request above that is clamped and reported so (`bitrate_clamped`). A request below 50 Mbps lowers it. The priority's share (quality controls design, §6) is taken one of two ways. With no ceiling asked, it is the share of what the path carries, held to 50 Mbps (issue #166), so priorities 0 and 1 keep 50 Mbps on every path. With one asked, it is the share of the ask within what the path carries (priority 0 asking 80 Mbps gets 40), since a share of a gigabit would stand above most asks and leave the priority no effect. In auto the relayed, expensive and constrained caps then apply. A new attempt on a 1400-byte path whose ceiling a person raised above 50 Mbps starts at half that ceiling where that is above the start (still under a lower target the last attempt on the path learned). The encoder is given that start with StartCapture, the first FEEDBACK's evaluation then holds the target to what the start pace carries, PACE_START / (1 + r), about 270 Mbps at r = 0.1, and it rises past that only as the pace does, in ×1.08 steps, rather than climbing the whole way from 25 Mbps; the start where nothing was raised, and on any 1200-byte, relayed, metered or constrained path, is as before. A Direct session also holds every SetBitrate to what the encoder of its codec takes (200 Mbps), and the macOS and Windows encoders give a VideoToolbox session or Media Foundation transform at most 200 Mbps, so no encoder refuses a rate and keeps its old one. What is sent tops out near what the pace carries, pace / (1 + r), and the pace stops at PACE_MAX_LAN (900 Mbps). A target that the content fills climbs to that carry and is clamped there, which keeps `limited` true for as long (quality controls design, Auto policy), so the auto policy's host_busy and lossy signals, which hold only while the path is not limited, stay off; the pacing is unchanged by the raise. History: until 2026-10-27 the raise went to 100 Mbps at 1400 bytes and not at all at 1200, an asked share was of what the path carried under the ask (priority 0 asking 80 Mbps on a 1400-byte path got 50), and a 1200-byte path carried 50 Mbps so its priorities 0 and 1 got 25 and 37.5 with none asked (simulator and unit evidence only; nothing above 100 Mbps has run on hardware). Until 2026-10-14 the ceiling was 100 Mbps at 1400 and 50 at 1200 with no raise, so a version 2 session on a wired LAN (IPv4, 1400 bytes) ran 50 Mbps above one that took the host's IPv6 address; the owner made the ceiling the user's, with this default (issue #166, `docs/latency.md`, decision 2 of its results).
- Carried across attempts (`quality` sessions only, under the same conditions as the pace, §7.3): the target the last attempt ended with, when it is below the start, and the times of its last decrease and its last carry-cap clamp. The new attempt's first target is the lower of the start and the kept target, within the floor and the ceiling, and its later starts (a new start from the policy before the first evaluation) are never above the kept target either. The kept times mean the target stays `limited` (quality controls design, §5) as long as it would have, and rises no sooner than the increase rule allows. Not carried: the delay history, the jitter, the loss counts and the FEC ratio, which the new attempt measures afresh.
- Delay samples: one per frame the attempt numbered, from the first FEEDBACK whose owd_frame_id names it. Id 0, an id not yet numbered, an id already sampled, or one more than 64 frames older than the newest sampled gives none. The history keeps the last 10 s and at most 4096 samples. base = the minimum owd_us over that history (wrapping i32 arithmetic), kept as a sliding-window minimum; qd = owd_us − base.
- Path jitter J = p90(qd) − p10(qd) over the last 10 s. Thresholds scale with it, so ordinary Wi-Fi jitter (RTT p90 about 40 ms on the owner's host) does not read as congestion, while a standing queue does.
- Overuse: p50(qd over the last 300 ms, at least 3 samples) − p10(qd over 10 s) > max(QD_HIGH, J), QD_HIGH = 8 ms, on 3 consecutive evaluations (one per delay sample). A decrease for overuse needs a delay sample that no decrease has answered yet: evaluation runs on every FEEDBACK, and a version 2 viewer repeats its FEEDBACK without a new sample (§19.7), so a streak lowers the target once per sample.
- Decrease × 0.85, at most once per 150 ms, on overuse, or when loss events exceed 1 % of frames over the last second with at least 20 frames (or, below 20 fps, over a cadence-adaptive lookback up to 3 s, lowering the floor to 8 frames once ≥ 2 s elapsed so 5–15 fps streams detect loss without idle-heartbeat false triggers) and a loss event arrived since the last loss-driven decrease: each loss event lowers the target at most once, however long it stays in the window.
- Increase × 1.08, at most once per 500 ms, when over the last 500 ms p90(qd) − p10(qd over 10 s) ≤ max(QD_LOW, J), QD_LOW = 3 ms, pre-FEC shard loss < 0.5 %, no decrease happened in the last second, and the media rate sent over the last second was at least half the target (not application-limited). From the floor to the start rate takes about 12 s.
- Carry cap: the target never exceeds pace_bps / (1 + r), with r the non-key FEC ratio of §7.2, which is what the pace can send with its parity. The cap stops increases there and clamps the target at once when the pace drops. Pacing at 0.9 × a measured capacity removes the network queue and with it the delay signal, so without the cap the target would climb to the ceiling while frames wait at the host and captures are skipped.
- Loss without overuse raises r (§7.2) and never lowers the bitrate, except through the carry cap: on a rate-limited, lossy path a higher r lowers the cap, because the media and its parity must both fit the pace.
- Constrained: the target is below 8 Mbps, or in the last 10 s a bottleneck cut left the pace below CONSTRAINED_BELOW_PACE (150 Mbps) or local queue overflow cut it (§7.3, §5.16). max_qp is MAX_QP_CONSTRAINED (44) while constrained and MAX_QP (36) otherwise. Under a binding QP cap the encoder overshoots its target, so lowering the bitrate alone would barely shrink frames on a congested path. Leaving the constrained state re-arms the refresh schedule (§8.3), which restores sharp text within 100-300 ms.
- SetBitrate { bps, max_qp } is emitted when the target moved ≥ 5 % from the last emitted value, max_qp changed, or the last emitted value is above the rate the ceiling now allows, so a ceiling lowered by less than 5 % still reaches the encoder (since 2026-10-28).

### 7.8 Loss storm

Viewer, evaluated at each completed frame and each loss event: window A holds the frames and loss events of the last 250 ms, window B those of the 250 ms before. With at least 8 entries in A and ≥ 30 % of them loss events, or at least 8 entries in each of A and B and ≥ 15 % loss events in each, the attempt fails with `loss_storm`. At 32 frames per second or more this detects a storm within 250 ms (≥ 30 %) or 500 ms (≥ 15 %) of its onset; at lower frame rates KEY_WAIT_TIMEOUT and the liveness rules bound detection instead (§12.4).

## 8. Host encoder

### 8.1 macOS encoder configuration

- One `VTCompressionSession` per capture size, created on the encoder's own serial queue, never on the capture queue; captures arriving meanwhile replace the pending buffer (§8.2).
- H.264, High profile with AutoLevel, `AllowFrameReordering` false, `RealTime` false (the libwebrtc path measured real-time pacing delaying sparse desktop submissions), `RequireHardwareAcceleratedVideoEncoder` true at creation. No periodic key frames: key frames only at session start, on a size change and on request.
- Rate control: the low-latency rate-control encoder specification (`kVTVideoEncoderSpecification_EnableLowLatencyRateControl`) by default, with the default session as the measured alternative (§16.5). Under low-latency rate control `UsingHardwareAcceleratedVideoEncoder` does not read true although creation required hardware, so the Direct encoder must not gate on that property. The choice is a named constant plus the development host user default `RDXDirectMediaLowLatencyRC` (boolean).
- Companion session (sessions without a WebRTC peer only, §19). For as long as its encoding session is open, the encoder also keeps one small hardware H.264 session with default rate control open (640x400), which encodes one blank frame when it opens and is idle from then on. It exists because of behaviour seen on this hardware and OS (M3 Max, macOS 27.0, 2026-10-08), which nothing documented promises: the low-latency session encodes markedly faster while a default-rate-control session that has encoded a frame exists in the same process. Beside a WebRTC peer libwebrtc's own encoder is such a session, which is why the peerless session was the slower one; a second low-latency session does not help, and neither does a default session that was only prepared and never encoded (measured: no difference). `direct_encoder_probe --companion on` against the same encoder alone, 1236x800 at 25 Mbps, six interleaved runs each, medians of the runs' p50 submit-to-output with the range of the runs: full-screen text flip after idle 16.8 ms (16.7-17.1) against 30.9 ms (30.9-32.6); typing frame 5.2 ms (5.0-5.6) against 8.0 ms (7.9-9.2); 50 kB change 5.4 ms (4.7-6.9) against 8.0 ms (7.7-8.3). The first key frame of a new session does not gain (173 ms against 164 ms, ranges overlapping). The companion is owned by the encoder object and lives on its queue: it opens right after an encoding session opens and closes in the one function that closes that session, so a size change, a stop, a failure and the encoder's destruction each end it, and there is never more than one. One that cannot be opened is no failure; the encoder runs without it. The development host user default `RDXDirectEncoderCompanion` (`"0"` off, absent or `"1"` on, any other value off, read when a session starts) lets both ways be measured with one build, and the latency line's `dm_companion` says whether a session's last encoding session had it. It costs about 9 ms at every opening of an encoding session, size changes included, and must be measured again after an OS update and before any release build carries it. Never leave it set after a measurement.
- Entropy coding (sessions without a WebRTC peer only, on by default). Asked for CAVLC (`EncoderSettings::cavlc`, flag `RDX_DIRECT_ENCODER_CAVLC`), the encoder sets `H264EntropyMode` = CAVLC on every encoding session it opens, best effort after the other properties: a session that refuses it codes CABAC, which its PPS says, and the encoder's stats and the latency line's `dm_cavlc` (after `dm_companion`) say which its newest session took. A session without a peer asks for it unless the development host user default `RDXDirectEncoderCAVLC` is the string `"0"` (`"1"` is on, absent or any other value is the default, on; read when a session starts); a session beside a WebRTC peer and the Windows encoder never do. Why: CABAC's serial arithmetic coding bounds large frames at both ends (round 6's figures, branch `r6-cavlc`). On a real peerless session (issue #166, M4 host, M3 Max viewer, wired LAN, A1 B1 B2 A2 by the default) the text modes went from 113-121 to 72-83 ms and the busy modes from 80-86 to 60-64 ms at p50, with the host's encode and the viewer's decode both shorter, no mode worse beyond the guard's thresholds and no attempt ended in a 10-minute busy run. The owner decided on issue #166 to turn it on by default for these sessions (the encoder probe's figures on picture quality and bitrate are in `docs/latency.md`, "Issue #166"); a by-hand session on a busy screen on the real host is still owed. Never leave the default set after a measurement.
- Codec. The encoder codes H.264 (High, AutoLevel) or HEVC (Main, `kVTProfileLevel_HEVC_Main_AutoLevel`, 4:2:0 8-bit), one codec per encoding session (`EncoderSettings::codec`, `DirectEncoder::set_codec`; C `rdx_direct_encoder_set_codec`). Both take the same properties: no frame reordering, low-latency rate control (VideoToolbox accepts the low-latency specification for HEVC on the M4), `MaxAllowedFrameQP`, `DataRateLimits`, the colour tags below and NV12 or BGRA input. CAVLC applies to H.264 only; HEVC has no CAVLC. A new codec closes the open session before the next encode, whose output is a key frame of the new codec. The companion session (above) is of the encoding session's codec. `rdx_direct_encoder_codecs()` reports the codecs a hardware session can be created for, checked once per process: H.264 and HEVC on Apple silicon; VideoToolbox creates no AV1 encoder there (status -12908), so a Mac never hosts AV1. `direct_encoder_probe --codec h264|hevc` measures either. Measured on an M4 Mac on 2026-10-19 with low-latency rate control at 25 Mbps and max_qp 36, NV12 input, four interleaved rounds of H.264 (companion on, CAVLC) and HEVC (companion on, and off), with the load average at 3.5-23 from other builds; medians of the runs' p50 and p90 submit-to-output, in ms, and the bytes of a frame:

  | 1280x828 | H.264 CAVLC | HEVC |
  | --- | --- | --- |
  | Typing p50 / p90 | 3.41 / 3.60 | 3.51 / 3.75 |
  | Typing bytes | 589 | 216 |
  | Full text change p50 / p90 | 3.48 / 3.58 | 3.57 / 3.64 |
  | Full text change bytes | 71 123 | 67 872 |
  | Full-screen flip after idle p50 / p90 | 4.37 / 7.92 | 4.05 / 4.81 |
  | Flip bytes | 722 373 | 671 833 |
  | First key frame bytes | 149 845 | 142 902 |
  | Settled text PSNR | 53.08 dB | 54.57 dB |
  | Flip, settled PSNR | 46.13 dB | 45.74 dB |
  | Colour patch error, most | 2 | 2 |

  | 1920x1240 | H.264 CAVLC | HEVC |
  | --- | --- | --- |
  | Typing p50 / p90 | 6.37 / 7.53 | 6.75 / 6.93 |
  | Typing bytes | 595 | 455 |
  | Full text change p50 / p90 | 6.50 / 6.72 | 6.88 / 6.94 |
  | Full text change bytes | 172 592 | 169 477 |
  | Full-screen flip after idle p50 / p90 | 6.75 / 6.98 | 6.97 / 7.19 |
  | Flip bytes | 1 351 661 | 1 246 676 |
  | First key frame bytes | 306 195 | 299 878 |
  | Settled text PSNR | 53.53 dB | 55.23 dB |
  | Flip, settled PSNR | 47.04 dB | 47.10 dB |
  | Colour patch error, most | 2 | 2 |

  HEVC is within 0.4 ms of H.264 CAVLC on every p50 and faster on the smaller flip, codes 2-63 % fewer bytes for the same pictures, and settles text 1.5-1.7 dB higher. The companion helps HEVC a little and is kept for it: without it typing p50 was 3.58 and 6.96 ms (p90 3.66 and 8.00 ms), a full change 3.63 and 6.85 ms, the flip 3.93 and 6.99 ms. Its gain on this Mac is far below what the M3 Max showed for H.264 (above), and, as for H.264, it must be measured again before a release build carries it.
- `AverageBitRate` = the target (§7.7); `DataRateLimits` = [2 × target / 8 bytes, 1 s] where supported; `MaxAllowedFrameQP` = max_qp (36, or 44 while constrained, §7.7), applied from the next encode; `ExpectedFrameRate` = min(capture sampling rate, 240), 60 while the sampling rate is unknown, lowered to the rate H.264 level 6.2 allows the session's size, so AutoLevel names a level the encodes keep. 36 is the text-quality cap patch 0002 uses above 750 kbps.
- Level. Hosts encode within H.264 level 6.2 (`capture_level.h`: 139 264 macroblocks a frame, 16 711 680 a second). Capture sizes are fitted at 60 frames a second (`capture_size_rules.h`), and a picture can pass the level's macroblock rate at a faster sampling rate only above 69 632 macroblocks at 240. The encoder then starts encodes no more often than the level allows the session's size (`rdx_capture_level_fps`), holding early captures as the frame-rate cap does (§8.6), and keeps the size: 6016x3384 at 209, 7680x4320 at 128. Every size a host captures (at most 3840 a side, so at most 57 600 macroblocks) keeps every rate up to 240, 3456x2234 and 3840x2160 included. The Windows encoder applies the same rule. Level 5.2, used before, held 3456x2234 to 68 and 3840x2160 to 64 at 240, and a decoder now has to take level 6.x streams at those rates; no viewer has decoded one on hardware yet. A display of 120 Hz or more is sampled at its refresh, up to 240 (`RDX_CAPTURE_MAX_FPS`), in a session without a WebRTC peer, and up to the media library's limit beside one (`docs/video-path.md`).
- No idle-change QP relaxation. Measured on the M3 Max (round 5, `direct_encoder_probe flip`): with low-latency rate control an idle session sits at an implicit QP floor of 16 (`MinAllowedFrameQP` reads -1, and writing -1 back does not restore it), so a full-screen text flip after idle is coded at first-slice QP 16 and a per-frame cap of 44 changes nothing, at 25 and at 100 Mbps. A per-frame `MinAllowedFrameQP` floor (declared from macOS 13.0) takes effect on the next frame and shrinks the flip (floor 28: 44 % of the bytes at 1188x768, 45 % at 1920x1240), but rate control then lowers QP by at most 4 per frame, so the +100 ms refresh (§8.3) is 7-8 dB below the unrelaxed stream, sharpness returns only at the +500 ms refresh, and typed glyphs are floored too. Floor 20 keeps the +100 ms refresh within 0.1 dB only at 1188x768 and keeps 71 % of the bytes.
- Input: IOSurface-backed BGRA or 420v (NV12 in video range) straight from the capture buffer; any other format is refused. A session beside a WebRTC peer captures BGRA, which VideoToolbox converts itself; a session without one captures NV12 (§8.2), which it encodes as it comes. `direct_encoder_probe --input nv12` hands the encoder the same screens converted on the CPU before submission (BT.709 in video range, chroma averaged over each 2x2 block, tagged as capture tags its samples). Measured on an M4 Mac on 2026-10-18 with low-latency rate control at max_qp 36, the companion and CAVLC on, six interleaved runs of each input (other builds ran on the Mac during most of them), medians of the runs' p50 submit-to-output, BGRA against NV12: a typing frame 7.3 against 6.4 ms at 1920x1240, 11.4 against 10.4 ms at 2560x1654 and 19.1 against 18.0 ms at 3456x2234; a full-screen text change 7.4 against 6.5, 11.2 against 10.4 and 18.9 against 18.2 ms; the latency bench's text flip after idle 3.8 against 3.3 ms at 1188x768 and 7.6 against 6.8 ms at 1920x1240. At 1280x828 the quiet runs were equal (3.5 ms), and BGRA's typing p90 was 7.7 ms against 3.6 ms. Settled text PSNR was equal or up to 0.03 dB higher with NV12 at 1280x828 to 2560x1654 and 0.02 dB lower at 3456x2234, inside the runs' spread (54.61-54.70 dB against 54.63-54.75 dB); the flip's settled PSNR was 0.01-0.02 dB higher. A full-screen change coded 6-7 % more bytes from NV12 and a flip 4-5 % fewer; how much of that comes from the probe's box-filtered chroma rather than ScreenCaptureKit's own conversion is not measured. The probe does not see what NV12 output costs ScreenCaptureKit, nor GPU or memory bandwidth, and no host session has run with NV12 yet.
- Colour: ScreenCaptureKit delivers sRGB BGRA; set `ColorPrimaries` and `YCbCrMatrix` to ITU-R BT.709 and `TransferFunction` to IEC sRGB (`kCVImageBufferTransferFunction_sRGB`) so the SPS VUI carries the content's colour. With a BT.709 transfer function VideoToolbox colour-matches sRGB-tagged input from the sRGB curve to the BT.709 curve (mid-grey 128 decoded as 116); with the sRGB transfer function it converts no curve, and every colour patch decodes within ±2 code values of its source, from BGRA (at most 1 in the probe's runs) and from NV12 tagged so (at most 2, on green). The viewer honours VUI colour; untagged streams would be read as BT.601 limited range.
- Output: one Annex-B access unit per output callback, SPS and PPS from the format description before every IDR, copied once out of the `CMBlockBuffer`.

### 8.2 Capture feed, admission and buffer budget

- ScreenCaptureKit keeps BGRA sRGB output for the WebRTC path. An optional pixel callback (§13.3) runs for every complete screen sample on the capture queue, before the BGRA frame callback, and returns whether the frame callback also runs for that sample.
- A session without a WebRTC peer (§19) captures NV12 instead. The host knows the session's transport before it configures the stream, so the stream is configured once and never changed while it runs: `rdx_desktop_capture_set_pixel_format` before `begin` asks for 420v (`kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`) with `colorSpaceName` sRGB and `colorMatrix` ITU-R BT.709. A re-pointed or restarted stream, and a stream of one application's windows (`rdx stream`), take the same configuration. Before the pixel callback sees a sample, capture tags it as the encoder tags its session (BT.709 matrix and primaries, sRGB transfer function) and logs the tags ScreenCaptureKit gave the first sample once (`capture_nv12`). VideoToolbox colour-matches a 420v buffer whose tags differ from its session's: measured on an M4 Mac, a BT.709 transfer function moved mid-grey by 10 code values and a BT.601 matrix moved the primaries by up to 31, while matching or absent tags passed every patch through unchanged. Only the pixel callback sees a 420v sample; the frame callback, which copies BGRA, runs for none. Such a session never resumes WebRTC video, so it never needs a resume frame (§8.5), and the encoder refuses to make one from 420v. A session beside a WebRTC peer, and the development harness `rdx_run_video_app`, keep BGRA. The development host user default `RDXDirectCaptureNV12` `"0"` keeps BGRA for a session without a peer (`"1"`, absent or any other value: NV12; read when a session starts), so both can be measured with one build, and the latency line's `dm_nv12` (after `dm_cavlc`) says whether the session's newest encode took NV12. Never leave it set after a measurement.
- Capture begins at authentication, before the viewer's first offer is applied, so whether the viewer offers Direct media is not yet known. The host therefore installs the pixel callback before `begin` whenever it could answer the capability: a development build, the `RDXDirectMedia` preference on, and `rdx_direct_encoder_available()` true. Until an attempt starts, the callback only hands the buffer to the stopped encoder, which keeps it as the newest buffer, and returns 1.
- With a pixel callback installed the stream's `queueDepth` is 4 (3 otherwise).
- Host latency stages continue while WebRTC video is paused: with a pixel callback installed, the integration records each sample's presentation for `input_post_to_presentation_us` from the pixel callback and the frame callback does not, so every sample is counted exactly once; the capture adapter records the delivery age for every sample whether or not the frame callback runs.
- The Direct encoder holds at most two capture buffers: the one in flight in VideoToolbox and the newest (pending or retained). The newest buffer is the source for refreshes, forced key frames and the WebRTC resume frame. Nothing else retains capture buffers.
- Admission: at most one frame in flight, and an encode starts only when the admission gate (`FrameSink::ready()`, §7.4) is open. A buffer that cannot start becomes pending, replacing an older pending one (counted in `replaced_pending`, except when the one replaced was held by the frame-rate cap or refused by the closed gate with no encode started since, issue #169; one replaced before the gate was asked still counts). The encoder retries the pending buffer when its output callback finishes and when the integration kicks it after the gate opens.
- While the encoder is not running (before StartCapture, after StopCapture) the pixel callback only keeps the newest buffer, so StartCapture can encode a key frame at once even on a still screen.

### 8.3 Refresh and heartbeat

- While running, after each captured frame is submitted, the host re-encodes the newest buffer at +100 ms, then every 200 ms, until 5 s after the last capture, and not after that.
- Leaving the constrained state (§7.7) re-arms the same schedule as if a capture had just arrived, and so does each StartCapture: the attempt's first key frame is encoded from the newest buffer, and on a still screen no capture follows it. Its first drawable on a newly shown layer reports no presentation time, so without these refreshes such an attempt would not reach PRESENTING (§9.3) until the screen changed.
- Heartbeat: while the controller is PRESENTING (`HostController::is_presenting`), when no frame was accepted for HEARTBEAT_INTERVAL (1 s), the host re-encodes the newest buffer. The viewer can then tell a stalled host from an idle desktop (FRAME_SILENCE_FAIL, §12.1).
- A refresh or heartbeat while a frame is in flight or pending, or while the admission gate is closed, is skipped and retried at the next tick. A refresh or heartbeat under the frame-rate cap (both encoders; §8.6 for Windows) is skipped while the interval runs, but once started it spends none of the interval: it re-encodes a picture the viewer already has, so a change that arrives just after an idle refresh is encoded at once instead of waiting half an interval or more (8 ms under the 60 fps cap of a 60 Hz viewer). A forced key frame is not such a refresh: it is never held, and it spends the interval like a capture. Refreshes come 100 ms or more after the last capture, so encodes still average at most the cap for caps of 15 fps and up, the quality policy's own rungs. That does not hold below about 10 fps, whose interval is longer than the 100 ms: under such a cap (a viewer's `max_fps` can ask for as few as 5, and the encoder's API takes any), a refresh can add an encode within an interval. The schedule lives in the host integration and is driven through `VideoControl::poll_within`, like the WebRTC path's idle refresh.

### 8.4 Size changes

A buffer of a new size waits for the in-flight frame, invalidates the session and creates one for the new size; its first output is an IDR and the host controller increments layout_gen. Viewport hints still travel on `rdx-control` and are applied by capture as today.

A change of the picture's source, such as capture pointed at another display, raises layout_gen whether or not the size changes: once no frame of the old source can be submitted any more (the encoder's feed closed, a frame in flight finished), the host calls `HostController::begin_layout` and the next submitted frame carries the value it returns, whatever its size (§5.10). A new size then makes a new encoder session and an IDR as above without raising layout_gen a second time; the same size keeps the session, and the host asks for a key frame itself. In a session that settled `quality`, the first key frame of a new layout_gen carries the size switch's parity ratio (QUALITY_SWITCH_KEY_FEC) whether or not its size changed, since the whole picture is new; only a key frame of a new size releases the quantiser cap armed for a size change, so a same-size new picture leaves that cap to the new size's key frame.

### 8.5 Resume frame

On ResumeWebrtcVideo the host copies the newest buffer to tightly packed BGRA and publishes it into the capture mailbox as a capture stamped max(buffer capture time, previous mailbox stamp + 1 µs), then re-enables BGRA delivery and clears the pause.

### 8.6 Windows encoder

- Codec: H.264, and HEVC (Main, 4:2:0 8-bit, `eAVEncH265VProfile_Main_420_8`) when the primary adapter has a hardware HEVC encoder transform that opens a session. `rdx_win_encoder_codecs()` reports the codecs, probed once per process: H.264 by the `MFTEnumEx` hardware enumeration, HEVC by the same enumeration and then one session opened on a device of the primary adapter as an encoding session is opened (the asynchronous transform on a device manager, low-latency mode, the Main profile output type with the BT.709 tags, NV12 input), short of streaming, and shut down again; a failure is logged to stderr. The first HEVC session that then fails to open in a session (its transform's activation, configuration, types or start of streaming, on a device that was not removed) leaves HEVC out of `rdx_win_encoder_codecs()` for the rest of the process, logged once, besides leaving it out of that session's later answers (§3.3). `encoder_codecs()` follows it as each session is made, so a host without a working transform answers with H.264. One codec per encoding session (`EncoderSettings::codec`, `DirectEncoder::set_codec`; C `rdx_win_encoder_set_codec`): a new codec closes the open session before the next encode, whose output is a key frame of the new codec, and a codec without hardware is refused (the attempt then fails as `encoder_failed`). HEVC takes the same settings as H.264 (low-latency mode, CBR, no B-frames, the long GOP, forced key frames, mean bit rate, max QP). Each HEVC IRAP picture (NAL types 16-21) leaves the host with VPS, SPS and PPS before its slices, taken from `MF_MT_MPEG_SEQUENCE_HEADER` when the transform does not carry them in band (`crates/rdx-win-desktop/src/annexb.rs`). AV1 (subtype `AV01`, the transform's default Main 8-bit 4:2:0 profile for NV12 input, no profile set on the output type) is offered on the same terms as HEVC: a hardware AV1 encoder transform listed for the primary adapter's vendor, and a session of it that opens on that adapter the way an encoding session opens, probed once per process and left out for the rest of the process when a later session fails to open. It takes the same settings (low-latency mode, CBR, the long GOP, forced key frames, mean bit rate, max QP); AV1 level 6.3 allows the same luma sample rate and picture size as H.264 level 6.2, so `capture_level.h` holds it too. Its output is one temporal unit per sample, which `crates/rdx-win-desktop/src/obu.rs` puts in the wire's form (§3.4, §5.10): temporal delimiter and padding OBUs dropped, every OBU given its size field, and the sequence header OBU first on every key frame, taken from `MF_MT_MPEG_SEQUENCE_HEADER` (raw OBUs, or an `av1C` record) when the unit carries none. Whether a unit is a key frame is read from its first frame header (a shown `KEY_FRAME`), not from the transform's clean-point mark. AV1 on Windows is in code only: no AV1 encoder has run yet, so its latency, bytes and picture quality are unmeasured. HEVC on Windows, encoding here and decoding in §9.5, is in code only: no Windows machine has encoded or decoded it yet, so its latency, its bytes and what its transforms write in the SPS are unmeasured.

- Desktop Duplication frames stay on the GPU: copy each into an owned `ID3D11Texture2D` on the capture device and release the duplication frame at once. The CPU staging path remains for WebRTC while it runs.
- Media Foundation hardware H.264 encoder MFT: `MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER`, asynchronous MFT events, `MFT_MESSAGE_SET_D3D_MANAGER` with an `IMFDXGIDeviceManager`, BGRA → NV12 through `ID3D11VideoProcessor`, `CODECAPI_AVLowLatencyMode` true, no B-frames, a GOP long enough that key frames come only on request, `CODECAPI_AVEncVideoForceKeyFrame` on request, `CODECAPI_AVEncCommonMeanBitRate` and `CODECAPI_AVEncVideoMaxQP` from SetBitrate, rate-control mode measured (CBR or low-delay VBR).
- Same admission gate, refresh, heartbeat, watchdog and resume rules as macOS. Output Annex-B with SPS and PPS before every H.264 IDR, VPS, SPS and PPS before every HEVC IRAP picture.
- Measured on the NVIDIA H.264 transform (P8): under low-delay VBR a new `CODECAPI_AVEncCommonMeanBitRate` is accepted and ignored, under CBR it takes effect within a few frames, so the rate control is CBR. `CODECAPI_AVEncVideoMaxQP` takes effect only when a transform session is created, so a new QP cap applies from the next key frame (a new session) and never forces one: the §7.6 rule 3 recovery key frame carries the raised cap, and the restore after it waits for the next key frame The new session delays that key frame: at 2560x1440 a forced key frame took p50 5.1-5.3 ms from request to output and one with a new cap p50 43.6-44.6 ms (p90 45.3-46.3 ms, two runs). Step 5's probe times a key frame from the request: two release runs, with the PC in use by its owner, gave a forced key frame p50 4.5-4.7 ms and one with a new cap p50 64-68 ms.
- The host never imports Media Foundation: `crates/rdx-win-desktop/native/mf_runtime.h` resolves the `mfplat.dll` entry points from System32 at run time. Without them (a Windows N edition without the Media Feature Pack) `rdx_win_encoder_available` reports no encoder, the host never answers the capability and WebRTC video is unchanged. Host staging refuses a host that imports `mfplat.dll`.
- NVENC's native API is deferred (§15).
- Step 5 (version 2 sessions on a Windows host, §21) added these, all in `direct_encoder.cpp` and its Rust wrapper:
  - **Output size.** `rdx_win_encoder_set_output_size` gives the encoded picture a size apart from the texture's: the video processor scales and converts in the one blit, so the host encodes a viewport-sized or quality-scaled picture although Desktop Duplication cannot capture at a smaller size. A new size opens a new transform session whose first frame is an IDR; odd sizes are cropped to even; a size outside 2 to 8192 is refused and leaves the size alone. The host chooses the size by the rules a Mac captures by (`capture_size_rules.h`: fit, viewport, quality; 960-pixel floor; H.264 level 6.2 limits of 139 264 macroblocks a frame and 16 711 680 a second, which lower the frame rate before the size).
  - **Frame-rate cap.** Encodes start at most `max_fps` times a second. There is none until set, and the quality policy's 0 lifts it; capture then bounds the rate, sampling the output at its refresh up to 240 (§21.3). A picture too large for H.264 level 6.2 at that rate is held to the rate the level allows its size, as on macOS (§8.1), and its media type's frame rate (`MF_MT_FRAME_RATE`) says that rate. A capture that arrives early waits as the pending texture, replaced by a newer one, and is started a little after the interval ends; a refresh within the interval is busy, and a refresh that starts spends none of the interval (§8.3); a forced key frame is never held.
  - **Quantiser cap.** A new `max_qp` is stored and applied when the next session opens, which only a size change or a requested key frame causes; it never forces a session by itself. The host's QUALITY_STATE therefore leaves bit 1 (max_qp) clear and sets bits 0 and 2.
  - **A starved session.** A transform session that asks for no input for 500 ms while a frame waits (probe P1 once waited more than 3 s for a fresh session's first key frame) is replaced once by a new session that starts with a key frame; a replacement that starves too before anything comes out is a stall (`STATUS_STALLED`, §8.7). The count is `EncoderStats::starved`; the development fault `starve` reaches the path.
  - **Closing a session.** An asynchronous transform may still work on a frame from its own work queue, and the NVIDIA transform released with a frame in flight ran that work after its destruction (an access violation on a Media Foundation work-queue thread: 7 in 448 teardowns of a stress run that dropped the encoder at a random moment of an encode, none in 1200 after the change; development builds, one PC). Closing therefore takes the output a held frame still owes (at most until the frame has been in the transform 500 ms), signals end of stream and drain, waits for the drain to complete for at most 100 ms, ends streaming, retires the session's events, shuts the transform down, and only then shuts down the activation object it came from and releases both.
  - **A wedged session is left open.** A transform that still holds a frame after that wait is not shut down or released, nor is its activation object, and the Media Foundation platform stays started for it, so its own work never meets freed memory. The encoder reports a failure before it closes. Each such session costs its memory and, on NVIDIA, one of the driver's encoding sessions for the life of the process; they are counted (`EncoderStats::leaked_sessions`), each one is logged with the number left open in the process so far, and RDX caps none: the driver's own limit on concurrent encoding sessions is the only cap, and it cannot be queried (the log line says so). Not exercised on hardware: a wedged close has not been provoked on the PC.
  - **Times.** The encoder takes the capture time from its caller in `now_us` units. Duplication's `LastPresentTime` goes through `rdx_win_qpc_to_us`, which reads the same counter, so there is one clock.
- **Software fallback.** A Windows host that finds no hardware H.264 transform on the adapter that drives the primary display encodes its sessions without a WebRTC peer with Microsoft's software H.264 transform (`CLSID_MSH264EncoderMFT`, made by its class id, so no other software encoder installed on the computer is ever taken; no openh264 or x264). Hardware stays preferred.
  - **Choice.** `direct_media::encoder_backend` chooses once per process (`EncoderSettings::backend`, `Backend::Hardware` or `Backend::Software`): the hardware transforms wherever their H.264 one is found; the software transform only where none is, the video processor of that adapter converts for it, and a session of it opens (`rdx_win_encoder_software_available`, probed once: on a device of that adapter made with video support, as capture makes one, the video processor is made to convert a BGRA texture, whose format it must take as input, to NV12 surfaces at 1920x1080, and their staging read-back is made; then the transform configured as a session is, low-latency mode, CBR, the QP cap of 36, the High profile output type with the BT.709 tags and NV12 input, short of streaming; it is missing on a Windows N edition without the Media Feature Pack; a probe that fails logs which part failed); otherwise none, and the host answers `Unavailable` as before. Development builds read `RDX_DIRECT_MEDIA_ENCODER`: `software` (exactly) has the host use the software transform although it has hardware, to try the path on such a machine. A host told so whose software transform does not open serves no Direct session and says so once; it never falls back to the hardware it was told not to use. Version 1 beside a WebRTC peer stays hardware-only.
  - **Codec.** H.264 alone: `encoder_codecs()` answers H.264 only (§3.4), so a viewer is never offered HEVC from it, and the encoder refuses HEVC at creation and as a change (`rdx_win_encoder_set_codec` answers unavailable).
  - **Pictures.** The video processor still converts BGRA to NV12 and scales on the GPU. The transform is not Direct3D-aware: each NV12 picture is copied to a staging texture, mapped (which waits for the conversion) and read into a memory buffer row by row without the texture's padding (`MF_MT_DEFAULT_STRIDE` is the picture's width). The transform is synchronous: the encoder thread hands it the frame and takes the output at once, one out for one in under low-latency mode; a frame it kept back without output would stay in flight and the watchdog (§8.7) would end it as a stall. One that refuses a frame (`MF_E_NOTACCEPTING`, never seen) has whatever output it holds taken and dropped, since no frame in flight owns it (at most 4), and is given the frame once more as a key frame, so the viewer needs nothing the dropped output carried; refused again, the frame waits as on hardware and the starved-session replacement (§8.6) takes over. It raises no events, gets no device manager, and is closed without a drain. Each sample's time is when its encode started rather than its capture time, which a refresh repeats: the transform appears to share its bits out by the samples' times (test captures stamped 1 µs apart gave frames that shrank when the bitrate rose tenfold).
  - **Settings.** As on hardware: low-latency mode (required), CBR, no B-frames, the long GOP, forced key frames, the QP cap, Annex-B with SPS and PPS before every IDR. A new bitrate is the exception. Measured on the PC (session 1, debug build, 1280x720 page flips paced at 30 fps): the transform accepts a new mean bit rate mid-stream and keeps its frames the size they were (20 Mbps lowered to 300 kbps: 6740 B, then 6762 B, and 6720 B after a forced key frame in the same session). So it is not asked mid-stream: a new bitrate waits for the next key frame, which opens a new session at it (2221 B), as a new QP cap does on hardware. A key frame asked for together with the new bitrate, before any frame was encoded after it (§7.6 rule 3's recovery with its SetBitrate), is that key frame. Until then (a loss recovery key frame, §7.6, a new size, a forced key frame) a software session codes at the bitrate its session was opened with whatever SetBitrate says, and nothing reports the wait. So a host on the software transform responds to congestion more slowly than one on hardware, since a lower bitrate takes effect only at the next key frame; how much slower is a measured follow-up for the benchmarking thread. A hardware transform that refuses a bitrate mid-stream now waits for the key frame the same way (none has been seen to refuse one). The encoder says when a bitrate waits for a session (`DirectEncoder::is_rate_waiting`, native `rdx_win_encoder_rate_waiting`; a refusal is known only once the encode that gave it the bitrate has started), and a guest's video asks for the key frame that carries it at its next frame; the Direct host does not read it. A guest's bitrate-only change costs no key frame where the open session is shown to follow one mid-stream (`bitrate_follows_mid_stream`): H.264 on hardware, whose frames followed 2 to 20 Mbit/s with no key frame and no new session on the owner's NVIDIA RTX 4090. HEVC and AV1 on hardware, whose frames did not move within 20 frames there, and the software transform still take a key frame for each, as does a new QP cap anywhere (`docs/guest-stream-performance.md`, "Windows key frames per rate step").
  - **Ceilings.** A session on the software transform encodes at most 30 frames a second (`SOFTWARE_MAX_FPS`): the encoder's frame-rate cap from the first frame, the quality policy's cap held within it and its "none" taken as it, and capture's sampling rate and the encoder's frame-rate hint held to it, so the rate reported to the controller is the held one. Its picture's longest edge is at most 1920 (`SOFTWARE_MAX_LONG_EDGE`): the viewer's box, native included, is held within a 1920-pixel square before the capture size rules fit the display into it, and the fit and the size reported to the controller are the held ones. Both numbers are guesses, not measured: the encode time and CPU load at them, and whether a slower CPU keeps up, are unknown.
  - **Log.** As a session's encoder starts, the host log says which one it uses: "direct media: this session encodes with the hardware encoder of PCI vendor 0x10de" (the primary adapter's vendor id, a number) or "... with Microsoft's software H.264 encoder". The latency file does not carry it.
  - **Evidence and gaps.** `rdx-win-desktop`'s tests on the PC, which has hardware, the software transform chosen by the test's settings (debug build): in session 0, which has no desktop and so no adapter that drives a primary display, it is not offered and no encoder of it is made (the probe's own test, seen failing before the probe required the video processor); in session 1, an encoder of it refuses HEVC at creation and as a change, its first frame is a decodable IDR led by SPS and PPS, every frame gives one output and key frames come only on request; a 1000x562 picture of two colours (0xc03030 and its complement) scaled by the video processor is read back and decodes at its size, each half within 3 of its BT.709 limited-range luma and 4 of its chroma (the test was seen failing against a read-back at the picture's width instead of the row pitch, and against a chroma plane read from the wrong place); no key frame comes in 150 frames paced as at 60 fps, more than the frames or seconds of a default group of pictures (so `CODECAPI_AVEncMPVGOPSize` is taken or its default is as long, which the run cannot tell apart; its value was not read back); a key frame asked for with a new bitrate opens a session at it; and the bitrate measurement above. Not run: a host session on the software path end to end (forced or on a computer without hardware), encode times and CPU, and a computer that really has no hardware encoder, such as a virtual machine with a basic display adapter, where the D3D11 video processor itself may be missing: the probe should then find no conversion and the host answer `Unavailable`, but no such computer has been tried. The probe makes the conversion's objects at one size; a session whose processor fails at another size still ends its attempt as `encoder_failure`.

### 8.7 Encoder watchdog and host fault injection

- Watchdog: an encode without output for ENCODER_STALL (500 ms) stops the encoder and reports a failure with status `RDX_DIRECT_ENCODER_STATUS_STALLED` (§13.3); the integration calls `HostController::encoder_failed`, which ends the attempt with `encoder_failure` and resumes WebRTC video. A failure of any kind before the attempt's first frame of a codec other than H.264 also leaves that codec out of the session's later answers (§3.3). The host counts an attempt whose codec the encoder refused as one whose capture never started: neither its start nor its end reaches the input lease, so the next attempt's start connects control.
- Development fault injection, development builds only: the macOS host user default `RDXDirectMediaFault`, or on Windows the environment variable `RDX_DIRECT_MEDIA_FAULT`, holds `<kind>:<after_ms>`. `encoder_fail`: `after_ms` after the attempt started presenting, the integration calls `encoder_failed`. `encoder_stall`: from then on the encoder discards its VideoToolbox (or MF) outputs (`rdx_direct_encoder_inject_stall`, §13.3), so its watchdog fires. Anything else is ignored and logged once.

## 9. Viewer receive, decode and present

### 9.1 Threads

| Thread | Owner | Work |
| --- | --- | --- |
| receive (user-interactive QoS; Windows `THREAD_PRIORITY_HIGHEST`) | rdx-direct-media | receive loop, open, reassembly, FEC, ordered delivery, timers (HELLO, PING, RECOVER, input retransmission, liveness), frame callback; Windows waits per §5.3 |
| caller | addon, on the Electron main thread | control, input (sent at once with the atomic pn), stop |
| ingest | addon | access unit parse, `frame_num` tracking, decode job; inside the frame callback or on its own serial queue, never on the Electron main thread |
| decode | addon | VideoToolbox (macOS) or MF decoder (Windows) |
| render | addon | newest decoded frame → drawable → present |
| display link (macOS) | addon | the window's display refresh grid for glass times (§11.6); runs only while a Direct media presenter exists, never on the Electron main thread |

### 9.2 Ingest and decode

- Parse the borrowed access unit in the frame callback (`AnalyzeAccessUnit`) and build the decode job (`ToAvcc`): the one copy.
- Parameter sets, `frame_num` tracking and generations are per Direct media source; the tee's submission path is not used.
- A `frame_num` gap, missing parameter sets on a non-IDR or a parse failure → `rdx_dm_viewer_request_keyframe(frame_id, stream_error)`. The layer keeps its last presented frame until the next IDR decodes.
- Decode backlog (round 5; DECODE_BACKLOG_WAIT 100 ms, DECODE_BACKLOG_MAX_JOBS 16; it replaces "above 4 queued jobs", which turned each large key frame into about five forced key frames): the addon decodes queued jobs in order and presents only the newest decoded frame. When the oldest decode job not yet handed to the decoder has waited DECODE_BACKLOG_WAIT, or more than DECODE_BACKLOG_MAX_JOBS jobs wait, it drops queued non-IDR jobs and requests a key frame (reason decode_backlog), once per resync. An IDR ends a backlog and is decoded, unless 16 jobs are already queued (macOS). Jobs a resync made stale no longer count as waiting. The same rule applies to the Windows addon, checked before a job is queued.
- After each successful decode the addon calls `rdx_dm_viewer_decoded(frame_id, decoded_us, hidden)`, hidden = 1 when the renderer's layout hides the layer at that moment.
- Each VideoToolbox (or MF) decode error → `rdx_dm_viewer_decode_failed(frame_id)`; the endpoint requests a key frame and fails with `decode_failure` after 3 consecutive failures without a decoded frame.
- Decoder stall: a decode job handed to the decoder without a completion for DECODE_STALL (500 ms) → `rdx_dm_viewer_decode_stalled()`; the endpoint fails with `decode_failure`.
- Development fault `decode_error` (§13.5): from its onset the addon reports every delivered frame as a decode error instead of decoding it.
- Different SPS or PPS at an IDR open a new decompression session (existing `DecoderSession` rule).
- HEVC (macOS, `hevc-parse.h`): the same rules with an IRAP picture (NAL types 16-21) for an IDR and its VPS, SPS and PPS for the parameter sets. The decompression session is made with `CMVideoFormatDescriptionCreateFromHEVCParameterSets`, and different VPS, SPS or PPS at an IRAP open a new one; a stream whose SPS carries no colour description is tagged BT.601 limited range, as H.264 is. There is no `frame_num` for HEVC, so the presenter has no gap rule of its own: the endpoint delivers no frame after a lost one until a key frame (§7), and a picture whose parameter sets differ from its key frame's, a parse failure or a picture before the attempt's first key frame is a stream error. The presenter's frame names its codec (`rdx_presenter_frame.codec`; 0 is H.264), and a frame of a codec the presenter does not decode is a stream error.
- The macOS and iOS presenters always offer H.264. They offer HEVC when VideoToolbox reports hardware decode support. Both require the same hardware signal for AV1. On macOS, the presenter and the CLI also open a hardware-only AV1 Main session with an 8-bit 4:2:0 Metal-compatible IOSurface. Some virtual Macs report AV1 support even when they cannot open that session. The presenter caches the codec mask for the process. The CLI checks again when it reads the available codecs. The core offers the resulting set (§3.3).
- An AV1 key frame's decoder session opens from a format description of codec type `av01` whose `av1C` sample description atom is made from the key frame's sequence header OBU (`rdx_av1::ConfigRecord`, AV1-ISOBMFF §2.3), tagged BT.709 when the sequence header's matrix coefficients are 1 and BT.601 limited range otherwise, with its colour range. AV1 ingest follows §9.2's HEVC rules with a shown key frame, its sequence header OBU first, for the IRAP picture: a unit that carries another sequence header than its key frame's is a stream error, and a different sequence header at a key frame opens a new session (`native/presenter/src/av1-parse.h`, `decoder-state.h`).

### 9.3 Present and visibility

- Presentation as the existing addon: newest decoded frame wins; VideoToolbox outputs NV12 in the stream's range and the fragment shader converts Y'CbCr to RGB with the matrix VideoToolbox attached (BT.601 for untagged streams), luma nearest at 1:1, chroma bilinear at its siting; CAMetalLayer with display sync off, two drawables, `presentedTime` recorded. The presented handler calls `rdx_dm_viewer_presented(frame_id, presented_us, glass_us)` (§11.6).
- The layer stays opaque. In the architect's probe on the viewer Mac, an opaque display-sync-off CAMetalLayer took 6-9 ms from commit to `presentedTime`, and the same layer non-opaque took 35-43 ms.
- The endpoint enters PRESENTING, once the RTT gate passed (§6.1), on the first presented frame, or on the first frame decoded while the renderer's layout hides the layer. An overlay or a status covering the desktop therefore never costs the attempt, and the layer shows the newest frame as soon as the layout shows it again.
- The Direct media layer is hidden until it has a frame: the render thread unhides it together with the first drawable of the attempt. It then shows while the renderer's layout says visible and the attempt is ACTIVE or PRESENTING, and during the fallback hold below.
- It is not hidden during a resize (it draws the newest frame scaled until a frame of the new size arrives) nor while waiting for a key frame (it holds the last frame).
- Fallback hold: when the attempt fails or stops after presenting, the addon stops drawing new frames and keeps the last one on the layer until the renderer's layout hides it or FALLBACK_HOLD_MAX (1 s) passes. That frame is newer than the last WebRTC frame in `<video>`, which may be minutes old. Destruction and window loss hide the layer at once.
- Renderer: while Direct media presents, `<video>` has `opacity: 0`; it keeps its layout, focus and input listeners. When the attempt fails or stops after presenting, the renderer keeps opacity 0 and the Direct media frame size (§9.4) until the first `requestVideoFrameCallback` callback after the failure, which is a WebRTC frame received after the host resumed because none arrive while paused. In that callback's task it restores opacity and hides the layer (`setLayout` with visible false). At most FALLBACK_HOLD_MAX after the failure it does so anyway. An attempt that fails before presenting has no hold.
- Existing renderer rules still hide the layer: a status covering the desktop, recovery, window loss.

### 9.4 Frame size, layout and input mapping

- The addon emits `size` when the decoded Direct media frame size changes (from the SPS of an IDR).
- While Direct media presents and during the fallback hold, the renderer's frame size is the last Direct media size; otherwise `<video>`'s `videoWidth` and `videoHeight`. Both `presenterLayout` and the input controller's point mapping use this frame size.

### 9.5 Windows presenter

- Decode: H.264 through the Media Foundation "Microsoft H264 Video Decoder MFT"; HEVC through the first synchronous HEVC decoder transform `MFTEnumEx` lists (HEVC in, NV12 out) that is D3D11-aware, usually the HEVC Video Extensions. Both are D3D11-aware (`MF_SA_D3D11_AWARE`, an `IMFDXGIDeviceManager` on the adapter that drives the window's output, device created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` and multithread protection), `MF_LOW_LATENCY` and `CODECAPI_AVLowLatencyMode` true, NV12 texture output. The H.264 decoder must take `CODECAPI_AVLowLatencyMode`; an HEVC decoder that refuses it runs with `MF_LOW_LATENCY` alone, and the refusal is written to the debugger's output (`rdx presenter: ...`, as the RDX app writes its log). When an HEVC decoder opens, the presenter writes the key frame's `sps_max_num_reorder_pics` there (of the highest sub-layer, read by `hevc-parse.h`), and a warning when it is above 0: such a stream lets the decoder hold pictures back, which delays them. Unlike an H.264 SPS (`windows-dm-sps.h` rewrites one to say `max_num_reorder_frames` 0), an HEVC SPS is not rewritten to say 0; Direct media's encoders reorder nothing and VideoToolbox's HEVC says 0 (tested), and what the Windows HEVC encoder transforms write is not yet seen.
- Present: NV12 → BGRA with `ID3D11VideoProcessor` (nearest at 1:1) into a flip-model swap chain: `DXGI_SWAP_EFFECT_FLIP_DISCARD`, two buffers, `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` with `SetMaximumFrameLatency(1)`, and `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING` with `Present(0, DXGI_PRESENT_ALLOW_TEARING)` where `DXGI_FEATURE_PRESENT_ALLOW_TEARING` is reported.
- Placement: `IDCompositionDevice::CreateTargetForHwnd(topLevel, TRUE)` on the BrowserWindow's top-level handle with a composition swap chain (`DXGI_ALPHA_MODE_PREMULTIPLIED`) and holes as transparent pixels. The `WS_CHILD` window fallback was not needed and is not built (`docs/windows-viewer-preview.md`, "Spikes"). Input, focus and the cursor stay with Chromium.
- Layout: CSS pixels × zoom × `GetDpiForWindow(hwnd) / 96`; re-layout on DPI and move changes.
- Presented time: DXGI frame statistics for the present that reached the screen (`SyncQPCTime`, a vertical-blank time), converted to the addon clock (QPC milliseconds); null when unavailable. It is already a refresh time, so glass_us = presented_us on Windows.
- The same ingest, decode, stall, fallback-hold and event rules as macOS (§9.2, §9.3, §13.5).
- Codec: the Windows presenter's `rdx_frame_sink.decoders` names H.264 and, when both the window's device offers the `D3D11_DECODER_PROFILE_HEVC_VLD_MAIN` profile with NV12 output and an HEVC decoder opens on a device manager of that device with every step a stream's key frame takes (a D3D11-aware HEVC decoder transform given the manager, the HEVC input type, NV12 output and D3D11 samples, then closed again; once for each device, `DecodesInHardware`), HEVC; and AV1 on the same terms with the `D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0` profile and a synchronous D3D11-aware AV1 decoder transform (the AV1 Video Extension's). Without the HEVC Video Extensions and the AV1 Video Extension its attempts offer H.264 alone. The core keeps `decoders` while the sink stays attached, so after the presenter moves to another device the session can still offer HEVC; an HEVC key frame whose decoder then does not open fails as a decode error (`rdx_presenter_windows.h`). HEVC ingest follows §9.2's HEVC rules: an IRAP picture is the key frame, there is no `frame_num` gap rule, and different VPS, SPS or PPS at an IRAP, or a key frame of the other codec, open a new decoder. AV1 ingest follows the same rules as on macOS (§9.2, `av1-parse.h`), and the decoder is given each temporal unit without temporal delimiters and padding. A frame of a codec the presenter does not decode is a stream error. AV1 decode on Windows is in code only and has not run.
- Node-API: link against an import library for `node.exe` with `/DELAYLOAD:node.exe` and a delay-load hook that resolves it to `GetModuleHandle(NULL)`, as node-gyp does for Electron. Generate the `.def` at build time from the `NAPI_EXTERN` declarations in the Node-API headers and run `lib /def:`; no new npm dependency.
- Firewall: the viewer's socket connects without an explicit bind, and Windows Defender Firewall did not prompt for it (measured with the retired Electron viewer). Direct media is opt-in on Windows viewers because no Windows pair has been measured to pass (§2.7), not because of the firewall.

## 10. Input lane

### 10.1 One lane at a time

This section and §10.2 to §10.5 are version 1. Version 2 has one lane, the `dm` lane, which lives and ends with its attempt: no lane switch, no fence, no replay, no `input_lane_on` or `input_lane_off`, and a lane failure ends the attempt (§19.6).

- The input controller produces RDXI packets as today (epoch, lease token, sequence) and sends each on exactly one lane: `sctp` or `dm`. The host's `Controller` ignores any sequence at or below the last applied one, and viewer sequences restart with each lease, so two lanes in parallel would reorder and silently lose input.
- Grants, cursor messages and viewport hints stay on `rdx-control` whatever the lane.
- The host runs its `Controller` unchanged; the `dm` lane only carries RDXI bytes. Lease, epoch, token and inactivity rules apply exactly as on SCTP.

### 10.2 Lane switch fence

The controller has a fence revoke, separate from `release()`: it sends Release on the current lease's lane (SCTP for both directions below) and waits for a new grant, but keeps focus, so no click is needed to regain control.

1. When the controller holds no lease that has sent Reset, switch at once.
2. `sctp` → `dm`, after INPUT ready (§10.3): only when no key and no button is held (checked again at each release). Fence revoke: Release on SCTP, which orders it after all earlier SCTP input; select `dm`. The next grant with a new epoch arms the controller, which sends Reset on `dm`.
3. `dm` → `sctp` (INPUT failed or fenced, the attempt failed or stopped, or DM_HOST_STATE input_lane_off or stopped): stop sending on `dm` at once. The DM_STATE the endpoint produced for the change (input_lane_off, failed or stopped) reaches `rdx-control` before the Release, because main posts `dm_control` before the state that caused it and the renderer sends relayed DM bytes on receipt (§13.6). Then fence revoke: Release on SCTP; the next grant with a new epoch arms Reset on SCTP. `dm` packets still in flight carry the old epoch and the host ignores them after the revoke.
4. Fence queue: input events created after a fence revoke and before the new lease's Reset are queued, at most FENCE_QUEUE_MAX (32) events for at most FENCE_WAIT_MAX (500 ms), which covers a Release round trip at the owner's Wi-Fi RTT peaks near 190 ms plus the host's 20 ms grant tick; the queue is discarded on timeout or when focus is lost. After the Reset they are sent on the new lane in creation order.
5. Replay after `dm` → `sctp`: the unacknowledged reliable items the endpoint still holds may or may not have reached the host. The host stops its lane before it reads input_last_order (§10.4) and reports it in DM_HOST_STATE stopped or input_lane_off; the endpoint then emits INPUT fenced, and `takeUnackedInput()` returns the held items with order > input_last_order, oldest first: exactly the ones the host did not forward. After the new lease's Reset the controller decodes them back to their events and sends them in the new lease, before the fence queue. When the host's state message has not arrived FENCE_WAIT_MAX after the new grant, the held items are dropped, never replayed blindly: a repeated key press is worse than a lost one.
6. In a new lease, a key or button up event is sent only when its down event was sent in that lease, live or replayed; others are dropped. Release on the old lease already released everything the host held.
7. The fence is ordered by grant arrival and the host's state messages, never by a timer; timers only bound the waiting.
8. Queue overflow keeps only the releases of keys and buttons pressed, or about to be pressed, in the new lease, so a press is never sent without its release. The replay and the queue go out at most 16 packets per 16 ms, keeping a switch made while typing well below the host's 32 queued SCTP packets (§10.4).

### 10.3 Viewer lane sender

- Classes follow the RDXI message type (§5.13): reliable = Reset, Release, Key, Button, Wheel; latest = Move, Heartbeat. The endpoint derives the class; callers pass only the packet.
- Every packet gets order = ++order_counter (u32); reliable packets also get lane_seq = ++reliable_counter.
- At most 64 reliable packets waiting and 16 outstanding (sent, unacknowledged). A 65th waiting packet makes `send_input` return LIMIT and fails the lane with `input_limit`.
- Latest slot: only the newest latest item is kept. A Move replaces the slot. A Heartbeat replaces it only when the slot holds no unsent Move.
- A datagram carries every outstanding reliable item (the oldest 16), then the latest item, which is included only when no reliable item with a smaller order is left out.
- A new reliable item that enters the active window (the oldest 16) is sent at once; items queued beyond 16 wait for an acknowledgement without re-emitting a redundant 16-item datagram. A new latest item (when not held behind older waiting reliable items) is sent at once when at least POINTER_INTERVAL (2 ms) passed since the last datagram carrying a latest item, otherwise at that boundary (only the newest). After the last Move the latest item is sent again at +4 ms and +16 ms, each time with a fresh pn.
- Retransmission: while reliable items are outstanding and no acknowledgement advanced for clamp(max(srtt + 4 × rtt_var, 1.5 × srtt), 3 ms, 500 ms), resend all outstanding items plus the latest item, doubling the interval up to 500 ms (never shrinking below the base interval).
- HOST_ACK: drop reliable items with lane_seq ≤ acked_lane_seq; clear the latest slot when its order ≤ acked_order; take last_sent_frame_id (§7.6).
- Lane failure: no acknowledgement progress for INPUT_LANE_FAIL (1000 ms) while items are outstanding (`input_stalled`), or LIMIT (`input_limit`). The 1000 ms count from the last progress, or from the moment an item becomes outstanding on an empty lane, whichever is later: a lane that only idled since its last acknowledgement has not stalled. The endpoint stops sending INPUT, keeps the unacknowledged reliable items for replay (§10.2), queues DM_STATE input_lane_off with the reason and emits INPUT failed. INPUT_LANE_FAIL is longer than VIEWER_SILENCE_FAIL, so a path outage fails the whole attempt first and moves input with it; the lane fails alone only when the host stops acknowledging while its packets still arrive.
- INPUT ready: when the endpoint enters PRESENTING and DM_ANSWER accepted the lane, and again after each re-arm.
- Re-arm: after a lane failure, when the attempt is PRESENTING, INPUT_REARM_DELAY (5 s) passed since the host's input_lane_off, and fewer than 3 re-arms happened in the attempt, the endpoint queues DM_STATE input_lane_on. On DM_HOST_STATE input_lane_on it restarts lane_seq at 1 (order continues) and emits INPUT ready. A stopped lane carries no INPUT, so no HOST_ACK can show the path working again; the re-arm is therefore timed, and a lane that keeps failing stays on SCTP after the third.

### 10.4 Host lane receiver

- State: next_lane_seq = 1, last_order = 0, lane on when DM_ANSWER accepted it.
- For each INPUT datagram from the validated source while the lane is on, items in order:
  - order ≤ last_order: skip, as duplicate or superseded;
  - an item whose class disagrees with its RDXI message type, or whose packet fails RDXI framing (magic, version, known type, length for that type): fail the attempt with `internal_error`, so a mis-tagged key-up is never coalesced away;
  - a reliable item with lane_seq ≠ next_lane_seq: stop processing this datagram (gap; the viewer resends);
  - `HostInputSink::forward(rdxi, latest)` returning false: stop processing and set the backpressure flag;
  - otherwise last_order = order, and for a reliable item next_lane_seq + 1.
- Then send HOST_ACK {next_lane_seq − 1, last_order, arrival time, last_sent_frame_id, flags} at once, at most one per 1 ms, the newest state winning, within the reply budget (§6.4).
- Lane stop: DM_STATE input_lane_off, every end of the attempt, and `Drop` stop the lane under a lock that the forwarding loop holds around each forward call. When the stop returns, no forward call is running or will start, and last_order is final; it is sent as input_last_order in DM_HOST_STATE input_lane_off or stopped. INPUT arriving while the lane is off is dropped without acknowledgement.
- Re-arm: DM_STATE input_lane_on while the lane was accepted and is off sets next_lane_seq = 1, keeps last_order, turns the lane on and sends DM_HOST_STATE input_lane_on. Otherwise it is ignored.
- macOS sink: entries in the existing input mailbox carry their lane. SCTP entries keep today's rule: at 32 queued SCTP entries the session ends (`input_queue_limit`), unchanged. `dm` entries have their own limit: with 24 queued `dm` entries `forward` returns false (backpressure), and they never end the session nor count toward the SCTP limit. The main thread drains entries in arrival order whatever their lane, at most 32 per drain as today. Coalescing happens only among `dm` entries: a latest Move replaces a latest `dm` entry at the mailbox tail; a latest Heartbeat is accepted and dropped when the tail is a latest `dm` entry. With input closed the sink accepts and drops, as the SCTP path does. After a push it wakes the main thread.
- Windows sink: `PublicInputWorker::enqueue` waits up to 500 ms for the worker's reply, so it never runs on the Direct media receive thread. The sink pushes into its own queue of at most 24 entries (with the same coalescing; `forward` returns false beyond that) and wakes the media thread, which drains the queue in order into `enqueue`. Each `enqueue` waits for its reply, so the worker's 32-slot queue never fills from this path, and the dm queue's limit never ends the session.

### 10.5 Failure and return

An INPUT failed or fenced event, the attempt failing or stopping, or DM_HOST_STATE input_lane_off or stopped moves the renderer back to SCTP (§10.2 step 3). The lane stays on SCTP until the next INPUT ready: a re-arm within the attempt (§10.3) or a new attempt.

## 11. Clock sync and telemetry

### 11.1 Clock offset

From PING and PONG: RTT = (t4 − t1) − (t3 − t2); offset (host − viewer) = ((t2 − t1) + (t3 − t4)) / 2, taken from the minimum-RTT sample of the last 2 s; error = that RTT / 2. srtt is an EWMA (gain 1/8) of all RTT samples. Host times convert to the viewer clock as host − offset; before the first PONG they are unknown.

### 11.2 Per-frame timeline, viewer clock

| Field | Source |
| --- | --- |
| capture_us, encoded_us | prefix, converted |
| sent_first_us, sent_last_us | send_us of the first data shard and of the completing shard, extended to 64 bits as capture_us + ((send_us − low32(capture_us)) mod 2^32), converted |
| recv_first_us, recv_last_us | arrival of the first shard and of the completing shard |
| complete_us | reconstruction done |
| submitted, decoded, presented, glass | addon (§11.6) |

Arrival times (round 5). On macOS both endpoints' sockets enable `SO_TIMESTAMP_MONOTONIC` and receive with `recvmsg`; the `SCM_TIMESTAMP_MONOTONIC` control message carries the kernel's receive time in `mach_absolute_time` units, converted to the endpoint clock (`rdx_dm_now_us`). That kernel time is the arrival time everywhere an endpoint uses one: on the viewer the reassembly arrivals (recv_first_us, recv_last_us, the gap EWMA of §7.6, both spreads and owd_us of §5.11), liveness (§6.4), PONG t4 and the arrival times of rule 4; on the host PONG t2 (§5.8), HOST_ACK host_recv_us (§5.14) and consent (§6.4). The dequeue time replaces it when the timestamp is absent, later than the dequeue or more than 1 s older (for consent an older stamp is kept, §6.4). The receive thread also reconstructs frames and runs the frame callback (§9.1), so dequeue times are late and stretch spreads. Windows and Linux keep dequeue times. Everything else an endpoint sends, rate-limits or refreshes (budgets, timers) uses the time it handles the datagram.

### 11.3 Viewer journal

A ring of 512 `DmJournalEntry` records (§13.5), one per delivered frame; entries are taken once presented, not presented, skipped or failed, or 1 s old, as the tee journal does.

### 11.4 Host latency line

In the existing grammar (`docs/macos-host.md`), as two lines of their own in the same subsystem and category, written back to back just before today's line whenever the host could answer the capability: first the stages below, then the forced key frames by source. os_log truncates a message beyond about 1 KB and today's line already fills more than half of that, so the Direct media stages cannot be appended to it without being cut off; each line stays under 1000 bytes with worst-case values, carries only `dm_` names, and a reader merges every `dm_` line within 1 s before the session's latency line:

- groups: `dm_capture_to_encoded_us` (capture → encoded, counted only for the first encode of a capture taken after the attempt started; refreshes, heartbeats, forced and start key frames that re-encode a retained buffer are not in it and are counted by the scalar `dm_reencodes`). Until round 7 the group was named `dm_encode_us` and counted every encode, so on still content it read the refresh schedule (about 300 ms p50), not the encode. `dm_queue_us` (encoded → first shard sent), `dm_send_us` (first → last shard sent), `dm_rtt_us` (srtt_us values from FEEDBACK);
- scalars: `dm_attempts`, `dm_validated`, `dm_reencodes`, `dm_presenting_ms`, `dm_frames`, `dm_key_frames`, `dm_forced_key_frames`, `dm_recover_requests`, `dm_host_drops`, `dm_loss_events`, `dm_recovered_frames`, `dm_bytes_kb`, `dm_parity_kb`, `dm_bitrate_kbps`, `dm_pace_mbps`, `dm_constrained_ms`, `dm_heartbeats`, `dm_send_errors`, `dm_input_items`, `dm_input_backpressure`, `dm_input_lane_offs`, `dm_failures` (attempts that ended in failure; an orderly stop, superseded, session_ending or user_stopped, is not one, also when it arrives as the viewer's CLOSE), `dm_last_reason`.

Round 5 adds a second numbers-only `dm_` line, written right after today's `dm_` line and before the session line, from the HostStats diagnostics (§13.1):

- `dm_rk_frame_lost`, `dm_rk_frame_gap`, `dm_rk_decode_error`, `dm_rk_decode_backlog`, `dm_rk_stream_error` (`recover_keys` by RECOVER reason, §5.12), `dm_unpause_keys`, `dm_consent_pauses`, `dm_drop_keys`, `dm_bottleneck_cuts`, `dm_start_keys`, `dm_oversize_keys`, then `dm_nacks`, `dm_nack_unheld` and `dm_retx_shards` (NACKs taken, those naming a frame no longer held, and the shards sent again, §7.6). `dm_forced_key_frames` always equals the sum of the five `dm_rk_` counts, `dm_unpause_keys`, `dm_drop_keys`, `dm_start_keys` and `dm_oversize_keys`.
- A Windows host ends the line with `dm_input_refused` (§21.6): input events Windows refused, or kept from a window in front that runs with more rights than the host. A macOS host writes no such name.

`capture_delivery_us` and `input_post_to_presentation_us` keep counting while WebRTC video is paused (§8.2). A press posted less than 50 ms after a capture presentation (including one delivered after the post) is not matched but counted in `ambiguous_posts`, so on continuously changing content `input_post_to_presentation_us` reports count 0 (unavailable) instead of the next frame. The success record's key set is unchanged. The `development_video_timing` record gains a `direct_media` object with the numbers of both lines, a `bottlenecks` array (one object per recorded cut with the seven note scalars below), the Direct encoder's counters (`encoder`), the size of the session's candidate set (`candidates`, and `skipped_candidates` for candidate lines that were not IP-literal host candidates) and `resume_failures`. The host also logs, in category `direct_media`, one note with the candidate-set size and attempt count at session end, one line when the last attempt ended with `no_hello`, and, after the latency lines, one note per entry of `HostStats.bottlenecks` (at most 16) carrying exactly `bottleneck_at_ms` (ms after the session started Direct media, host clock), `bottleneck_shards`, `bottleneck_recv_spread_us`, `bottleneck_send_spread_us`, `bottleneck_pace_before_mbps`, `bottleneck_pace_after_mbps` and `bottleneck_target_mbps`, each followed by one carrying exactly `bottleneck_judged_at_ms` and `bottleneck_judged_send_spread_us` (the send spread the pacer judged the cut's sample by, §7.3; `bottleneck_send_spread_us` is the viewer's); notes never carry an address.

### 11.5 Probe and bench

- Probe hooks: §13.7. While Direct media presents, the probe samples its square from `dm_sample`, detects the changed frame from `dm_journal` (the first frame after the press whose probe-rect luma crossed the midpoint), and reports `armed.native_presenter = "direct_media"`.
- Each trial adds `direct_media`: `{matched, frame_id, key, bytes, capture_ms, encoded_ms, sent_first_ms, sent_last_ms, recv_first_ms, recv_last_ms, complete_ms, decoded_ms, render_ms, drawable_ms, gpu_done_ms, present_ms, glass_ms, clock_error_ms}`, times in ms after the press on the viewer clock, null when unknown (`render_ms`, `drawable_ms` and `gpu_done_ms` are null unless the presenter stamps its present path).
- Summary fields: `input_to_dm_glass` (headline), `input_to_dm_present`, `input_to_dm_capture`, `dm_capture_to_encoded`, `dm_encoded_to_sent_last`, `dm_sent_last_to_recv_last`, `dm_recv_first_to_complete`, `dm_complete_to_decoded`, `dm_decoded_to_present`, `dm_present_to_glass`. Round 5 adds the split of decoded → present from the macOS addon's journal times (§13.5): `dm_decoded_to_render`, `dm_render_to_drawable`, `dm_drawable_to_gpu_done` and `dm_gpu_done_to_present`.
- Runs record their path (`chromium`, `tee` or `direct_media`). The headline per path is `input_to_display` for chromium, `input_to_native_present` for tee and `input_to_dm_glass` for direct_media. `latency_compare.py` compares headlines across paths only when asked explicitly (`--cross-path`), and never compares Chromium's estimate from a Direct media run.
- Fallback timing: with a viewer fault configured (§13.5), the `dm_fallback` probe hook (§13.7) reports the fault onset, the failure and the first WebRTC frame displayed after it on the addon clock. The suite reports detection (failure − onset) and recovery (WebRTC frame − failure) per trigger (§12.4).

### 11.6 Glass time

- macOS: the addon runs a `CVDisplayLink` on the display that shows the window while a Direct media presenter exists, with the display's nominal refresh period (`CVDisplayLinkGetNominalOutputVideoRefreshPeriod`), never the rate-scaled one. A display-link stamp is calm when it follows the previous one by one nominal period within 5 µs; while a display-sync-off layer presents on a fixed-refresh display most stamps are not. The grid's phase is the circular median of the last 16 calm stamps, learned after GLASS_SEED_REFRESHES (3) consecutive calm stamps when no grid is known and replaced only after GLASS_CALM_REFRESHES (8); otherwise the grid is held and extrapolated with the nominal period. glass_us is the first grid refresh at or after presented_us, a presented_us within GLASS_ON_GRID_TOLERANCE (20 µs) after a refresh mapping to that refresh (itself). On a variable-refresh display glass_us = presented_us. With no grid known (after a mode or display change until one is learned) or no display-link callback for 1 s, glass_us is 0 and reports as null.
- Windows: glass_us = presented_us (§9.5).
- The same definition serves the harnesses (§16.5).

## 12. State machines and fallback

### 12.1 Viewer endpoint

| State | Event | Actions | Next |
| --- | --- | --- | --- |
| IDLE | offer | build DM_OFFER; start ANSWER_TIMEOUT (3 s) | OFFERED |
| OFFERED | accepted DM_ANSWER | derive keys, open socket, HELLO | VALIDATING |
| OFFERED | refused DM_ANSWER | - | FAILED (status → unsupported, bind_failed, rate_limited, invalid_offer, target_refused) |
| OFFERED | malformed or inconsistent DM_ANSWER, zero shared secret | DM_STATE failed | FAILED (invalid_answer) |
| OFFERED | ANSWER_TIMEOUT | DM_STATE failed | FAILED (answer_timeout) |
| VALIDATING | valid CHALLENGE | CHALLENGE_ACK; PING burst, each PING preceded by a CHALLENGE_ACK copy until the first PONG | ACTIVE |
| VALIDATING | HANDSHAKE_TIMEOUT | DM_STATE failed | FAILED (handshake_timeout) |
| ACTIVE | RTT gate: min_rtt > RTT_GATE (§6.1) | CLOSE, DM_STATE failed | FAILED (rtt_too_high) |
| ACTIVE | gate passed, and a frame presented or a frame decoded while hidden (§9.3) | DM_STATE presenting; FEEDBACK with presenting | PRESENTING (INPUT ready if the lane was accepted) |
| ACTIVE | no complete KEY frame delivered within NO_VIDEO_TIMEOUT (1500 ms) of validation | CLOSE, DM_STATE failed | FAILED (no_video) |
| ACTIVE, PRESENTING | waiting for a key frame for KEY_WAIT_TIMEOUT (700 ms, §7.6) with no key frame above the lost id still arriving, or for REASSEMBLY_AGE (2.5 s) whatever arrives, a hold's time left out of both | CLOSE, DM_STATE failed | FAILED (no_video) |
| PRESENTING | no frame delivered for FRAME_SILENCE_FAIL (2500 ms) | CLOSE, DM_STATE failed | FAILED (no_video) |
| ACTIVE, PRESENTING | no full-size packet for VIEWER_SILENCE_FAIL, loss storm, decode failure or stall, socket error, too-large send, internal error | CLOSE, DM_STATE failed | FAILED (reason) |
| VALIDATING, ACTIVE, PRESENTING | CLOSE, or DM_HOST_STATE stopped | - | FAILED (closed_by_peer; the host's reason is kept) |
| PRESENTING | lane failure (§10.3) | stop INPUT; DM_STATE input_lane_off; INPUT failed | PRESENTING |
| PRESENTING | DM_HOST_STATE input_lane_off | INPUT fenced (and failed, if not yet) | PRESENTING |
| PRESENTING | re-arm due (§10.3) | DM_STATE input_lane_on | PRESENTING |
| PRESENTING | DM_HOST_STATE input_lane_on | restart lane_seq; INPUT ready | PRESENTING |
| any non-terminal | stop(reason) | CLOSE if a socket exists; DM_STATE stopped | STOPPED (reason) |
| FAILED, STOPPED | DM_HOST_STATE stopped | record the host's reason and input_last_order; INPUT fenced if the lane was used | same |

FAILED and STOPPED are terminal and emit one STATE event each. A DM_HOST_STATE stopped for a non-terminal attempt ends it first (row above) and then delivers its input_last_order.

### 12.2 Host controller

| State | Event | Actions | Next |
| --- | --- | --- | --- |
| IDLE | DM_OFFER accepted (§3.9) | stop and join a previous attempt; bind; SendControl(DM_ANSWER accepted) | AWAITING_HELLO |
| IDLE | DM_OFFER refused | SendControl(DM_ANSWER with status) | IDLE |
| AWAITING_HELLO | valid HELLO | CHALLENGE | CHALLENGING |
| AWAITING_HELLO, CHALLENGING | HOST_HELLO_WAIT | close socket | IDLE (no_hello if no valid HELLO arrived, else handshake_timeout) |
| CHALLENGING | valid CHALLENGE_ACK | StartCapture, RequestKeyframe | VALIDATED |
| VALIDATED | DM_STATE presenting, and an authenticated FEEDBACK with the presenting flag from the validated address, in either order | PauseWebrtcVideo; SendControl(DM_HOST_STATE webrtc_paused) | PRESENTING |
| VALIDATED, PRESENTING | HOST_CONSENT_PAUSE | abandon the frame being sent, discard unsent frames, admission closed | same, paused |
| paused | authenticated packet from the validated address | RequestKeyframe | same, unpaused |
| VALIDATED, PRESENTING | DM_STATE input_lane_off | stop the lane; SendControl(DM_HOST_STATE input_lane_off, input_last_order) | same |
| VALIDATED, PRESENTING | DM_STATE input_lane_on (lane accepted and off) | reset the lane; SendControl(DM_HOST_STATE input_lane_on) | same |
| AWAITING_HELLO … PRESENTING | HOST_CONSENT_FAIL, FEEDBACK_SILENCE_FAIL, encoder failure or stall, socket error, DM_STATE failed (in a `quality` session after the close wait, §7.3) or stopped, CLOSE, superseded, Direct media off for the session, session ending | stop the lane; ResumeWebrtcVideo if WebRTC video was paused; StopCapture if capture started; join the threads and close every socket of the attempt, the listener and a connected socket, after the deferred CLOSE copies went out (each on the socket §5.3 picks); SendControl(DM_HOST_STATE stopped, reason, input_last_order) unless the session is ending | IDLE |

The host's stopped message carries the viewer's reason when the viewer ended the attempt, except `no_hello` when no valid HELLO arrived (§6.2). Actions are emitted in the order listed; ResumeWebrtcVideo precedes the state message, so WebRTC video is already resuming when the viewer learns of the end.

### 12.3 Renderer session

- States: unavailable, negotiating, waiting, starting, validating, active, presenting, backoff, done. Waiting also covers the wait after `not_default` (§2.7), which has no retry timer.
- Renderer-only reasons: `no_address` (§3.8), `not_default` (on the default, the selected pair's runtime class is not covered, §2.7) and `path_changed` (the attempt moved to a better pair, §3.8).
- In backoff and in the `not_default` wait the renderer reads the selected pair every 500 ms (one getStats per tick). When an early start (§3.8) is refused during the `not_default` wait, the normal retry is armed from the failure count, so the session never waits forever.
- An attempt starts when all hold: the first answer carried the capability; `rdx-control` is open; the first WebRTC frame was displayed; the peer is connected; the selected pair yields a valid address (§3.8).
- After a failed attempt, the next starts after 5 s, then 30 s, then 120 s, then 300 s for every further consecutive failure. An attempt that was PRESENTING for at least 60 s is not a failure: the backoff resets and the next attempt starts after 5 s.
- No further attempt in the session after `unsupported`, `disabled` or `invalid_offer`, after two consecutive `handshake_timeout` (a host `no_hello` included), or after two consecutive `bind_failed`. `rtt_too_high` counts toward the handshake rule only when min_rtt exceeded 2 × RTT_GATE.
- The renderer's schedule runs inside the main process's budgets (§6.5): per window, per process, and one Direct media presenter per document. Main answers any other `dm_start` with `dm_state` failed and reason `rate_limited` and sends nothing. The renderer is sandboxed and is not trusted to enforce the budgets itself.
- The renderer keeps its last reason, and the host's reason, visible in its Direct media state, including the renderer-only `no_address` (§3.8).
- When an ICE restart completes and the last failure was `liveness_timeout`, one immediate retry is allowed (counted).
- Recovery, close, page unload and window loss stop the attempt (`session_ending` or `user_stopped`) and destroy the presenter under the existing rules.

### 12.4 Fallback timing

After detection the path back to a live WebRTC picture is: DM_STATE failed over `rdx-control` (the host detects some triggers itself), ResumeWebrtcVideo with the resume frame (§8.5), one WebRTC frame delivery, and the renderer's first `requestVideoFrameCallback` after the failure (§9.3). RESUME_BUDGET for that path is 300 ms. Each trigger's detection plus that budget is its bound from onset:

| Trigger | Detected by | Detection after onset | Bound |
| --- | --- | --- | --- |
| UDP blocked, path silent | viewer: no full-size packet (§6.4) | 600 ms | 900 ms |
| Full-size datagrams dropped (lower MTU after validation) | viewer: no full-size packet | 600 ms | 900 ms |
| Viewer → host UDP blocked | host: HOST_CONSENT_FAIL (video pauses at 250 ms) | 750 ms | 1000 ms |
| Loss storm, ≥ 30 % | viewer: §7.8, at ≥ 32 frames per second | ≤ 250 ms | 550 ms |
| Loss storm, ≥ 15 % | viewer: §7.8 | ≤ 500 ms | 800 ms |
| Key frames keep getting lost | viewer: KEY_WAIT_TIMEOUT | 700 ms | 1000 ms |
| A key frame arrives, then its shards stop | viewer: KEY_WAIT_TIMEOUT once the backstop lost it (§7.6) | max(700 ms, last shard + 200 ms) from the wait's start; at most REASSEMBLY_AGE (2.5 s) of the wait's running time for any key frame or chain of key frames that keeps arriving without completing | + 300 ms |
| Frames vanish while PONGs pass | viewer: §7.6 rule 4, then KEY_WAIT_TIMEOUT; host: FEEDBACK_SILENCE_FAIL | ≤ 700 ms | 1000 ms |
| Decode errors | viewer: 3 consecutive (§9.2) | ≤ 300 ms | 600 ms |
| Decoder stall | viewer: DECODE_STALL | 500 ms | 800 ms |
| Encoder failure | host: failure callback | at once | 300 ms |
| Encoder stall | host: ENCODER_STALL | 500 ms | 800 ms |
| Host stalled with its watchdog also silent (backstop) | viewer: FRAME_SILENCE_FAIL | 2500 ms | 2800 ms |

Every trigger except the last backstop, which covers a double failure, meets the 1 s goal. A failure the host detects first sends DM_HOST_STATE stopped after resuming. The session and input stay intact throughout (§10). The §16.4 simulator times every row with a fake clock; §16.6 measures the rows the fault injection can cause.

## 13. Interfaces

These blocks are the contracts between packages. Implementations may add private items but must not change these signatures without updating this section.

### 13.1 rdx-direct-media host API (Rust)

Crate `crates/rdx-direct-media` (package `rdx-direct-media`, library `rdx_direct_media`, `crate-type = ["rlib", "staticlib"]`). Dependencies: `rdx-datagram` (the packet core it shares with the guest's datagram lane, on its `ring` backend; it brings `reed-solomon-simd =3.1.0`), `ring =0.17.14`, `zeroize =1.9.0`, `socket2 0.6`, `libc 0.2` (Unix), `windows-sys 0.61` (Windows). It builds on macOS, Windows and Linux (workspace default tests and clippy include it); platform socket options sit behind `cfg`.

```rust
pub mod host {
    use std::{net::IpAddr, sync::Arc, time::Instant};

    /// Called from Direct media threads. Must be cheap, non-blocking and safe to call repeatedly.
    pub type Wake = Arc<dyn Fn() + Send + Sync>;

    /// Receives RDXI packets from the dm input lane in lane order (§10.4), on the receive thread.
    pub trait HostInputSink: Send + Sync {
        /// `latest` is true for Move and Heartbeat; the lane receiver derives it from the RDXI message type.
        /// Returns false when the sink's dm entries are at their limit: the lane stops forwarding this datagram and
        /// leaves the rest unacknowledged. Must not block and must never end the session.
        fn forward(&self, rdxi: &[u8], latest: bool) -> bool;
    }

    pub struct HostConfig {
        /// False answers every offer `unsupported` (§3.9).
        pub enabled: bool,
        /// Callers pass `rdx_control::PUBLIC_PORT`.
        pub preferred_port: u16,
        /// Bind an ephemeral port when the preferred one is taken: true on macOS and Linux, false on Windows (§3.9).
        pub ephemeral_fallback: bool,
        /// Called whenever `poll` has work or a deadline moved.
        pub wake: Wake,
        /// Called, on the Direct media thread that opened it, whenever the admission gate opens (§7.4); the
        /// integration kicks the encoder.
        pub admission: Wake,
        /// None for view-only sessions; the input lane is then refused.
        pub input: Option<Arc<dyn HostInputSink>>,
        /// The codecs the host's encoder has. The host answers with one the viewer offered (`choose_codec`), and an
        /// offer that shares none with it is `unsupported` (§3.3).
        pub encoders: CodecSet,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum HostAction {
        /// DM_ANSWER or DM_HOST_STATE bytes for rdx-control, in order.
        SendControl(Vec<u8>),
        /// Run the Direct encoder in `codec`, the one the answer named (§3.3); its first output must be a key frame
        /// from the newest buffer (§8.2).
        StartCapture { codec: VideoCodec },
        StopCapture,
        /// Force a key frame on the next encode.
        RequestKeyframe,
        /// Media bitrate target and QP cap for subsequent encodes (§7.7, §8.1).
        SetBitrate { bps: u32, max_qp: u8 },
        /// Stop WebRTC video submissions and BGRA copies (§2.4).
        PauseWebrtcVideo,
        /// Publish the resume frame (§8.5) and resume WebRTC video.
        ResumeWebrtcVideo,
        /// Quality controls (`quality` sessions only): the capture's long edge in permille of the display's native
        /// long edge, and the frame-rate cap (0 for none).
        SetQuality { long_edge_permille: u16, max_fps: u8 },
        /// A QUALITY_STATE for the owner to encode and send as `control`.
        QualityState(rdx_input::quality::State),
        /// The quality policy's sound point, for the session's audio lane.
        SetAudioPoint(rdx_input::quality::SoundPoint),
    }

    /// One access unit from the platform encoder.
    pub struct EncodedFrame {
        /// At most 4 MiB. H.264 and HEVC: Annex-B, the parameter sets before every key frame. AV1: one temporal unit
        /// of OBUs, the sequence header first on every key frame.
        pub data: Vec<u8>,
        /// The codec the encoder ran in. A frame of another codec than the attempt's is refused.
        pub codec: VideoCodec,
        pub key: bool,
        /// Host clock, microseconds.
        pub capture_us: i64,
        pub encoded_us: i64,
        pub width: u32,
        pub height: u32,
    }

    /// Cloneable handle for the encoder's threads.
    #[derive(Clone)]
    pub struct FrameSink { /* private */ }

    impl FrameSink {
        /// The admission gate (§7.4): true when an encode may start now. Any thread, lock-free.
        pub fn ready(&self) -> bool;
        /// Never blocks. Accepts the frame and assigns its id, or refuses it without an id (§7.4).
        /// Returns whether it was accepted.
        pub fn submit(&self, frame: EncodedFrame) -> bool;
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Summary {
        pub count: u64,
        pub p50_us: u32,
        pub p90_us: u32,
        pub max_us: u32,
    }

    /// One pace cut by the bottleneck rule (§7.3).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct BottleneckCut {
        /// Host clock.
        pub at_us: i64,
        /// The third bottleneck sample's sample_shards and spreads (§5.11).
        pub shards: u16,
        pub recv_spread_us: u32,
        pub send_spread_us: u32,
        /// The send spread the sample was judged by (§7.3).
        pub judged_send_spread_us: u32,
        pub pace_before_bps: u64,
        pub pace_after_bps: u64,
        /// The media bitrate target (§7.7) at the cut.
        pub target_bps: u64,
    }

    /// Session totals for the latency line (§11.4).
    #[derive(Debug, Clone, Default)]
    pub struct HostStats {
        /// The codec of the newest accepted offer's answer; None before one.
        pub codec: Option<VideoCodec>,
        pub attempts: u64,
        pub validated: u64,
        pub presenting_ms: u64,
        pub frames: u64,
        /// Frames that re-encode a retained buffer (§11.4).
        pub reencodes: u64,
        pub key_frames: u64,
        /// Every RequestKeyframe emitted: always sum(recover_keys) + unpause_keys + drop_keys + start_keys + oversize_keys.
        pub forced_key_frames: u64,
        /// Key frames requested by honored RECOVERs (§7.6), indexed by RECOVER reason − 1 (frame_lost, frame_gap,
        /// decode_error, decode_backlog, stream_error), counted when RequestKeyframe is emitted, so a rate-limited
        /// RECOVER counts at the end of its second.
        pub recover_keys: [u64; 5],
        /// Key frames requested on unpausing after a consent pause (§6.4).
        pub unpause_keys: u64,
        /// Entries into the consent pause (§6.4).
        pub consent_pauses: u64,
        /// Key frames requested after an admission rule-2 refusal (§7.4).
        pub drop_keys: u64,
        /// Key frames requested at StartCapture when an attempt validates (§6.2).
        pub start_keys: u64,
        /// Key frames requested after a frame above the size caps was refused (§7.4).
        pub oversize_keys: u64,
        /// Pace cuts by the bottleneck rule (§7.3).
        pub bottleneck_cuts: u64,
        /// The session's last 16 bottleneck cuts, oldest first.
        pub bottlenecks: Vec<BottleneckCut>,
        pub recover_requests: u64,
        pub host_drops: u64,
        pub loss_events: u64,
        pub recovered_frames: u64,
        pub bytes: u64,
        pub parity_bytes: u64,
        /// NACKs taken, NACKs for a frame the host no longer held, and VIDEO_RETX shards resent (§7.6).
        pub nacks: u64,
        pub nack_unheld: u64,
        pub retx_shards: u64,
        pub constrained_ms: u64,
        pub send_errors: u64,
        pub input_items: u64,
        pub input_backpressure: u64,
        pub input_lane_offs: u64,
        /// Attempts that ended for any reason but superseded, session_ending or user_stopped; a CLOSE
        /// carrying one of those three ends the attempt with closed_by_peer without counting here.
        pub failures: u64,
        /// §3.7 code of the last failure or stop, 0 when none.
        pub last_reason: u8,
        /// The class code of the newest validated version 2 attempt's address, 0 for none and for version 1 (§19.5).
        pub path_class: u8,
        /// Validated attempts the viewer ended with `superseded` to move to a cheaper address (§19.5).
        pub upgrades: u64,
        pub bitrate_bps: u32,
        pub max_qp: u8,
        pub pace_bps: u64,
        pub capture_to_encoded: Summary,
        pub queue: Summary,
        pub send: Summary,
        pub rtt: Summary,
        pub quality: QualityStats,
        pub audio_sent: u64,
        pub audio_bytes: u64,
        pub audio_dropped: u64,
    }

    pub struct HostController { /* private; Drop stops the attempt, joins threads, zeroizes keys */ }

    impl HostController {
        pub fn new(config: HostConfig) -> Self;
        /// Version 2, audio and quality controls (§19, §20, `host/mod.rs`): `new_for`, `set_binding`, `set_paths`,
        /// `send_grant`, `enable_audio`, `audio_sink`, `enable_quality`, `set_quality`, `set_capture`, `set_audio`,
        /// `encoder_load`, `begin_layout`.
        /// One of the session's own ICE host candidate addresses (§3.9). Call it for every local host candidate the
        /// session signals, including after ICE restarts.
        pub fn allow_target(&mut self, address: IpAddr);
        /// A message for which `is_dm_control` is true, exactly as received on rdx-control. Never ends the session:
        /// malformed messages are handled as §3.2 says.
        pub fn control(&mut self, message: &[u8]);
        /// The next action in order; call until None after every wake and every due deadline.
        pub fn poll(&mut self) -> Option<HostAction>;
        /// When `poll` must run again without a wake.
        pub fn next_deadline(&self) -> Option<Instant>;
        pub fn frame_sink(&self) -> FrameSink;
        /// The platform encoder failed or stalled; the attempt stops with encoder_failure. One that
        /// failed before it handed the attempt a frame of the attempt's codec leaves that codec
        /// out of every later answer of the session unless it is H.264 (§3.3).
        pub fn encoder_failed(&mut self);
        /// The session is ending: stop without DM_HOST_STATE; actions still follow from `poll`.
        pub fn stop(&mut self);
        pub fn is_presenting(&self) -> bool;
        pub fn stats(&self) -> HostStats;
        /// Harnesses only (dm_replay, benches): accept loopback targets, which §3.8 otherwise rejects.
        pub fn set_allow_loopback(&mut self, allow: bool);
        /// With the `sim` feature only: DM_ANSWER names `port` instead of the bound one, so a `sim::UdpProxy` in
        /// front of the socket can impair the path (the host hashes the answer it sends, so the keys agree), and
        /// `bound_port` gives the proxy its upstream (§16.4).
        #[cfg(feature = "sim")]
        pub fn set_advertised_port(&mut self, port: Option<u16>);
        #[cfg(feature = "sim")]
        pub fn bound_port(&self) -> Option<u16>;
    }
}

/// Monotonic clock of this machine in microseconds (§ conventions); equals rdx_desktop_host_time_us on macOS.
pub fn now_us() -> i64;

/// RDXI version 1 with kind 0x42 or 0x43: a DM message from the viewer (§3.2). Length is not checked here.
pub fn is_dm_control(bytes: &[u8]) -> bool;

/// The connection address of an ICE candidate line of type `host` when it is an IP literal, else None (§3.9).
pub fn host_candidate_address(candidate: &str) -> Option<std::net::IpAddr>;
```

Constants the crate exports for tests and callers: `DM_VERSION = 1`, `KIND_DM_OFFER = 0x42`, `KIND_DM_STATE = 0x43`, `KIND_DM_ANSWER = 0x85`, `KIND_DM_HOST_STATE = 0x86`.

### 13.2 rdx-direct-media viewer C ABI

`crates/rdx-direct-media/include/rdx_direct_media.h`, implemented in the crate's `ffi` module over its `viewer` module. Addons link the static library (`librdx_direct_media.a` on macOS, `rdx_direct_media.lib` on Windows) plus the system libraries that `cargo rustc -p rdx-direct-media --release --crate-type staticlib -- --print native-static-libs` reports.

```c
#ifndef RDX_DIRECT_MEDIA_H_
#define RDX_DIRECT_MEDIA_H_
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

#define RDX_DM_ABI_VERSION 1u

typedef struct rdx_dm_viewer rdx_dm_viewer;

enum {
  RDX_DM_OK = 0,
  RDX_DM_INVALID_ARGUMENT = 1,
  RDX_DM_INVALID_STATE = 2,
  RDX_DM_BUFFER_TOO_SMALL = 3,
  RDX_DM_EMPTY = 4,
  RDX_DM_LIMIT = 5,
  RDX_DM_IO = 6,
  RDX_DM_INTERNAL = 7,
};

/* Create flags. */
enum {
  RDX_DM_WANT_INPUT_LANE = 1u,
  /* Harnesses only: accept loopback targets. A viewer never sets it. */
  RDX_DM_ALLOW_LOOPBACK = 2u,
};

enum { RDX_DM_FRAME_KEY = 1u, RDX_DM_FRAME_RECOVERY = 2u };

enum {
  RDX_DM_STATE_IDLE = 0, RDX_DM_STATE_OFFERED = 1, RDX_DM_STATE_VALIDATING = 2,
  RDX_DM_STATE_ACTIVE = 3, RDX_DM_STATE_PRESENTING = 4, RDX_DM_STATE_FAILED = 5,
  RDX_DM_STATE_STOPPED = 6,
};

/* Event kinds. CONTROL: at least one DM message waits in rdx_dm_viewer_take_control (detail 0); no further CONTROL
   event is raised until take_control has returned EMPTY. STATE: detail = state | reason << 8 (docs/direct.md §3.7).
   INPUT: detail = RDX_DM_INPUT_*. Producers coalesce, so a consumer's queue stays small. */
enum { RDX_DM_EVENT_CONTROL = 1u, RDX_DM_EVENT_STATE = 2u, RDX_DM_EVENT_INPUT = 3u };
/* FENCED: DM_HOST_STATE reported input_last_order; rdx_dm_viewer_take_unacked_input is now exact. */
enum { RDX_DM_INPUT_READY = 1u, RDX_DM_INPUT_FAILED = 2u, RDX_DM_INPUT_FENCED = 3u };

/* Development fault kinds for rdx_dm_viewer_set_fault. */
enum { RDX_DM_FAULT_NONE = 0u, RDX_DM_FAULT_DROP_ALL = 1u, RDX_DM_FAULT_DROP_RATIO = 2u, RDX_DM_FAULT_SIZE_CEILING = 3u };

typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_dm_frame) */
  uint32_t frame_id;
  uint32_t flags;                  /* RDX_DM_FRAME_* */
  uint16_t layout_gen;
  uint16_t reserved;
  const uint8_t *data;             /* Annex-B access unit, valid only during the callback */
  size_t length;
  /* Host times on the viewer clock; valid when has_host_times != 0. */
  int32_t has_host_times;
  uint32_t clock_error_us;
  int64_t capture_us;
  int64_t encoded_us;
  int64_t sent_first_us;
  int64_t sent_last_us;
  /* Viewer clock (rdx_dm_now_us). */
  int64_t recv_first_us;
  int64_t recv_last_us;
  int64_t complete_us;
} rdx_dm_frame;

/* A struct tag, not a typedef: the function rdx_dm_viewer_stats has the same name, which C and C++ allow only for a
   tag. Callers write `struct rdx_dm_viewer_stats`. */
struct rdx_dm_viewer_stats {
  uint32_t struct_size;            /* set by the caller to sizeof(struct rdx_dm_viewer_stats) */
  uint32_t state;                  /* RDX_DM_STATE_* */
  uint32_t reason;                 /* §3.7 */
  uint32_t host_reason;            /* from DM_HOST_STATE stopped; 0 when none */
  uint32_t datagram_size;
  uint32_t srtt_us;
  uint32_t min_rtt_us;
  uint32_t rtt_gate_us;            /* 0 until the gate was evaluated */
  int64_t clock_offset_us;         /* host minus viewer; valid when clock_error_us != UINT32_MAX */
  uint32_t clock_error_us;
  uint32_t input_srtt_us;
  uint64_t packets_received;
  uint64_t packets_rejected;       /* failed header, replay or AEAD checks */
  uint64_t frames_complete;
  uint64_t frames_recovered;
  uint64_t loss_events;
  uint64_t frames_dropped_waiting;
  uint64_t recover_requests;
  uint64_t bytes_received;
  uint64_t send_errors;
  uint64_t input_items_sent;
  uint64_t input_retransmits;
  uint64_t input_acked;
  uint64_t input_lane_offs;
  int64_t fault_onset_us;          /* viewer clock; 0 until a fault started */
  int64_t terminal_us;             /* viewer clock when the attempt became FAILED or STOPPED; 0 before */
};

/* Runs on an internal thread, never inside an rdx_dm_* call and never after rdx_dm_viewer_destroy returns.
   Keep it short: copy what is needed and hand off. rdx_dm_viewer_destroy joins the threads that run callbacks,
   and an owner may call it on its main thread (the retired Electron addon did), so a callback must never block on that thread: no
   dispatch_sync or SendMessage to it and no lock it may hold; hand off asynchronously (docs/direct.md §13.5). */
typedef void (*rdx_dm_frame_callback)(void *context, const rdx_dm_frame *frame);
typedef void (*rdx_dm_event_callback)(void *context, uint32_t kind, uint32_t detail);

uint32_t rdx_dm_abi_version(void);
int64_t rdx_dm_now_us(void);

int32_t rdx_dm_viewer_create(uint32_t flags, rdx_dm_frame_callback on_frame, rdx_dm_event_callback on_event,
    void *context, rdx_dm_viewer **out_viewer);
/* Builds DM_OFFER toward the target (family 4 with 4 address bytes, or 6 with 16). ice_rtt_us is the selected ICE
   pair's round-trip time, 0 when unknown (§6.1). Once per viewer. */
int32_t rdx_dm_viewer_offer(rdx_dm_viewer *viewer, uint32_t family, const uint8_t *address, size_t address_length,
    uint32_t ice_rtt_us, uint8_t *out, size_t capacity, size_t *written);
/* A DM_ANSWER or DM_HOST_STATE exactly as received on rdx-control. INVALID_ARGUMENT unless it is an RDXI version 1
   message of kind 0x85 or 0x86 with 12-128 bytes; malformed DM content fails the attempt (invalid_answer), returning OK. */
int32_t rdx_dm_viewer_control(rdx_dm_viewer *viewer, const uint8_t *message, size_t length);
/* Takes the next outbound DM_STATE; EMPTY when none. */
int32_t rdx_dm_viewer_take_control(rdx_dm_viewer *viewer, uint8_t *out, size_t capacity, size_t *written);
/* After each successful decode; hidden != 0 when the renderer's layout hid the layer (§9.3). */
int32_t rdx_dm_viewer_decoded(rdx_dm_viewer *viewer, uint32_t frame_id, int64_t decoded_us, int32_t hidden);
/* From the presented handler; glass_us 0 when unknown (§11.6). */
int32_t rdx_dm_viewer_presented(rdx_dm_viewer *viewer, uint32_t frame_id, int64_t presented_us, int64_t glass_us);
int32_t rdx_dm_viewer_decode_failed(rdx_dm_viewer *viewer, uint32_t frame_id);
/* A decode job got no completion for DECODE_STALL: the attempt fails with decode_failure. */
int32_t rdx_dm_viewer_decode_stalled(rdx_dm_viewer *viewer);
/* Stream error seen by the addon (frame_num gap, missing parameter sets, backlog): resync at the next key frame.
   recover_reason is a RECOVER reason 2-5 (§5.12). */
int32_t rdx_dm_viewer_request_keyframe(rdx_dm_viewer *viewer, uint32_t frame_id, uint32_t recover_reason);
/* One RDXI input packet (30-38 bytes); its class follows from its message type (§5.13). LIMIT when the lane is not
   ready or its queue is full; INVALID_ARGUMENT when the packet fails RDXI framing. */
int32_t rdx_dm_viewer_send_input(rdx_dm_viewer *viewer, const uint8_t *packet, size_t length);
/* After INPUT FENCED: the next held input item the host did not forward (order > input_last_order), oldest first.
   EMPTY when none are left; INVALID_STATE before FENCED. */
int32_t rdx_dm_viewer_take_unacked_input(rdx_dm_viewer *viewer, uint32_t *order, uint8_t *out, size_t capacity,
    size_t *written);
int32_t rdx_dm_viewer_stats(rdx_dm_viewer *viewer, struct rdx_dm_viewer_stats *out);
/* Development fault injection: kind RDX_DM_FAULT_*, starting after_ms after the attempt entered PRESENTING. param is
   the percentage of received datagrams dropped (DROP_RATIO) or the largest datagram passed (SIZE_CEILING). */
int32_t rdx_dm_viewer_set_fault(rdx_dm_viewer *viewer, uint32_t kind, uint32_t after_ms, uint32_t param);
/* Orderly stop: CLOSE and DM_STATE stopped. Idempotent. */
int32_t rdx_dm_viewer_stop(rdx_dm_viewer *viewer, uint32_t reason);
/* Stops, joins threads, zeroizes keys, frees. Accepts NULL. No callback runs after it returns. */
void rdx_dm_viewer_destroy(rdx_dm_viewer *viewer);

#ifdef __cplusplus
}
#endif
#endif
```

### 13.3 macOS host encoder

`crates/rdx-host/native/direct_encoder.h`:

```c
#ifndef RDX_DIRECT_ENCODER_H
#define RDX_DIRECT_ENCODER_H
#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct rdx_direct_encoder rdx_direct_encoder;
enum { RDX_DIRECT_ENCODER_OK = 0, RDX_DIRECT_ENCODER_INVALID = 1, RDX_DIRECT_ENCODER_UNAVAILABLE = 2,
       RDX_DIRECT_ENCODER_BUSY = 3, RDX_DIRECT_ENCODER_FAILED = 4 };
/* COMPANION: for as long as an encoding session is open, also keep one small H.264 session with default rate
   control open, which encodes one blank frame and is idle from then on (docs/direct.md §8.1). A host session
   without a WebRTC peer asks for it; beside a peer, libwebrtc's own encoder is such a session.
   CAVLC: ask every H.264 encoding session for CAVLC entropy coding instead of CABAC, best effort (docs/direct.md
   §8.1). HEVC has no CAVLC, and an HEVC session ignores the flag. */
enum { RDX_DIRECT_ENCODER_LOW_LATENCY_RC = 1u, RDX_DIRECT_ENCODER_COMPANION = 2u, RDX_DIRECT_ENCODER_CAVLC = 4u };
/* The codec of a session (docs/direct.md §3.3, §8.1), numbered as the wire's codec ids: H.264 High, or HEVC Main
   (4:2:0, 8 bits). The encoder codes Annex-B either way, with the parameter sets before every key frame. */
enum { RDX_DIRECT_ENCODER_CODEC_H264 = 1u, RDX_DIRECT_ENCODER_CODEC_HEVC = 2u };
/* Failure status of the watchdog: an encode without output for 500 ms (§8.7). VideoToolbox statuses are negative. */
#define RDX_DIRECT_ENCODER_STATUS_STALLED 1
typedef struct {
    uint32_t bitrate_bps;   /* 100000..=200000000 */
    uint32_t expected_fps;  /* 1..=240, a hint, held to the level's rate at the encoded size */
    uint32_t max_qp;        /* 0 none, else 1..=51 */
    uint32_t flags;         /* RDX_DIRECT_ENCODER_* */
    uint32_t codec;         /* RDX_DIRECT_ENCODER_CODEC_*: the first session's; set_codec changes it */
} rdx_direct_encoder_config;
/* On the encoder's output thread: one Annex-B access unit of `codec` (RDX_DIRECT_ENCODER_CODEC_*), valid only during
   the call. Every key frame carries its parameter sets first: SPS and PPS for H.264, VPS, SPS and PPS for HEVC. */
typedef void (*rdx_direct_encoder_output)(void *context, const uint8_t *data, size_t length, int32_t key,
    int64_t capture_us, int64_t encoded_us, uint32_t width, uint32_t height, uint32_t codec);
/* A VideoToolbox failure or a stall; the encoder stops running until rdx_direct_encoder_set_running(encoder, 1). */
typedef void (*rdx_direct_encoder_failure)(void *context, int32_t status);
/* The admission gate (§7.4): nonzero when an encode may start. Called before every encode start; it must be fast and
   must not call into the encoder. */
typedef int32_t (*rdx_direct_encoder_admission)(void *context);
/* 1 when a hardware H.264 encoder session can be created; checked once per process, any thread. */
int32_t rdx_direct_encoder_available(void);
/* The codecs a hardware encoder session can be created for, as bits 1 << (codec - 1): bit 0 H.264, bit 1 HEVC.
   Checked once per process, any thread. */
uint32_t rdx_direct_encoder_codecs(void);
uint32_t rdx_direct_encoder_create(const rdx_direct_encoder_config *config, rdx_direct_encoder_output output,
    rdx_direct_encoder_failure failure, rdx_direct_encoder_admission admission, void *context,
    rdx_direct_encoder **encoder);
/* Any thread. Borrowed IOSurface-backed BGRA or 420v pixels (docs/direct.md §8.1), retained as needed; any other
   format is INVALID. Not running: kept as the newest buffer only.
   Running: encoded now when nothing is in flight and the gate is open, otherwise pending (replacing an older
   pending buffer). replaced_pending leaves out a replaced buffer that the frame-rate cap held or the closed gate
   refused (it waits for the pace) until an encode starts; one replaced before the gate was asked still counts. */
uint32_t rdx_direct_encoder_submit(rdx_direct_encoder *encoder, CVPixelBufferRef pixels, int64_t capture_us);
/* Any thread. Starts an encode of the pending buffer when running, nothing is in flight and the gate is open. */
uint32_t rdx_direct_encoder_kick(rdx_direct_encoder *encoder);
/* Running starts with a key frame from the newest buffer when there is one. Stopping waits for the in-flight frame and
   releases the VideoToolbox session; the newest buffer is kept. */
uint32_t rdx_direct_encoder_set_running(rdx_direct_encoder *encoder, int32_t running);
/* Any thread. Releases the newest buffer, and a pending one, so neither a refresh, a start nor copy_newest uses it
   until a new submit (the display-switch design, section 5, switch step 1). */
uint32_t rdx_direct_encoder_drop_newest(rdx_direct_encoder *encoder);
/* Re-encodes the newest buffer. BUSY while a frame is in flight or pending, while the gate is closed, when not running,
   or with no buffer. force_key makes it an IDR; a key frame forced while busy applies to the next encode. */
uint32_t rdx_direct_encoder_refresh(rdx_direct_encoder *encoder, int32_t force_key);
/* The codec of the sessions opened from now on, RDX_DIRECT_ENCODER_CODEC_*. An open session of another codec is
   closed before the next encode, whose output is then a key frame of the new codec. UNAVAILABLE for a codec this
   Mac has no hardware encoder for, INVALID for an unknown one; either leaves the codec as it was. */
uint32_t rdx_direct_encoder_set_codec(rdx_direct_encoder *encoder, uint32_t codec);
/* Applies from the next encode. max_qp 0 none, else 1..=51. */
uint32_t rdx_direct_encoder_set_rate(rdx_direct_encoder *encoder, uint32_t bitrate_bps, uint32_t expected_fps,
    uint32_t max_qp);
/* The frame-rate cap, 0 none, else 1..=240 encodes a second (quality controls, "Host actuators"). Encodes start at
   most that often on average and never closer than half an interval; a capture that comes earlier stays the pending
   buffer (a newer one replaces it, and that replacement is not counted in replaced_pending) and is encoded when the
   interval ends, with no key frame. A refresh within the interval is BUSY unless it forces a key frame. A picture
   too large for H.264 level 6.2 at the cap, or at 240 without one, is held to the rate the level allows its size
   (capture_level.h) the same way, keeping its size. */
uint32_t rdx_direct_encoder_set_max_fps(rdx_direct_encoder *encoder, uint32_t max_fps);
/* Copies the newest buffer as tightly packed BGRA (width * 4 bytes per row). INVALID with *width and *height set when
   capacity is too small; BUSY when there is no buffer or it is 420v, which only a session without a WebRTC peer
   submits and which never needs a resume frame. */
uint32_t rdx_direct_encoder_copy_newest(rdx_direct_encoder *encoder, uint8_t *out, size_t capacity,
    uint32_t *width, uint32_t *height, int64_t *capture_us);
/* Development fault injection only: from now on discard VideoToolbox outputs, so the watchdog fires (§8.7). */
uint32_t rdx_direct_encoder_inject_stall(rdx_direct_encoder *encoder);
typedef struct {
    uint64_t submitted, encoded, key_frames, replaced_pending, refreshes, failures, sessions, gate_closed, stalls;
    /* companion: 1 when the newest encoding session that was opened got its companion session, else 0.
       cavlc: 1 when the newest encoding session that was opened took CAVLC entropy coding, else 0.
       nv12: 1 when the newest encode started from a 420v buffer, 0 from BGRA or before the first encode.
       codec: the RDX_DIRECT_ENCODER_CODEC_* of the newest encoding session that was opened, 0 before the first. */
    uint32_t encode_p50_us, encode_p90_us, encode_max_us, companion, cavlc, nv12, codec;
} rdx_direct_encoder_stats;
uint32_t rdx_direct_encoder_read_stats(rdx_direct_encoder *encoder, rdx_direct_encoder_stats *stats);
/* Stops, waits for output, releases every buffer. No callback runs after it returns. Accepts NULL. */
void rdx_direct_encoder_destroy(rdx_direct_encoder *encoder);
#ifdef __cplusplus
}
#endif
#endif
```

Additions to `crates/rdx-host/native/desktop_capture.h` that this section depends on:

```c
/* Optional; set on the main thread before begin. Runs on the capture queue for every complete screen sample, before
   the frame callback, with the sample's IOSurface-backed BGRA pixel buffer (borrowed; retain to keep) and its
   presentation time on the host clock in microseconds. Returns nonzero when the frame callback should also run for
   this sample. While set, the stream's queue depth is 4, and the delivery-age sample is recorded for every sample
   whether or not the frame callback runs (§8.2). */
typedef int32_t (*rdx_desktop_pixel_callback)(void *context, CVPixelBufferRef pixels, int64_t timestamp_us);
uint32_t rdx_desktop_capture_set_pixel_callback(rdx_desktop_capture *capture, rdx_desktop_pixel_callback callback,
    void *context);
/* What the stream delivers (docs/direct.md §8.2). BGRA (the default) is sRGB BGRA for both callbacks. NV12 is for a
   session without a WebRTC peer and takes effect only with a pixel callback: the stream delivers 420v, sRGB through
   the BT.709 matrix in video range, every sample tagged so (BT.709 matrix and primaries, sRGB transfer function), and
   only the pixel callback sees it; the frame callback, which copies BGRA, runs for no sample whatever the pixel
   callback returns. Main thread, before begin: BUSY once begun, INVALID for another value. */
enum { RDX_DESKTOP_PIXELS_BGRA = 0, RDX_DESKTOP_PIXELS_NV12 = 1 };
uint32_t rdx_desktop_capture_set_pixel_format(rdx_desktop_capture *capture, uint32_t format);
```

Rust wrapper, `crates/rdx-host/src/direct_encoder.rs`, declared in `crates/rdx-host/src/lib.rs` as `#[cfg(all(target_os = "macos", feature = "development-session"))] pub mod direct_encoder;`:

```rust
pub struct EncoderSettings {
    pub bitrate_bps: u32,
    pub expected_fps: u32,
    pub max_qp: u8,
    pub low_latency_rc: bool,
    /// Keeps the small companion H.264 session open beside the encoding session (§8.1).
    pub companion: bool,
    /// Asks every H.264 session for CAVLC entropy coding, best effort (§8.1).
    pub cavlc: bool,
    /// The codec of the first encoding session; `set_codec` changes it.
    pub codec: Codec,
}
pub enum Codec { H264, Hevc }
pub struct EncoderOutput<'a> {
    pub data: &'a [u8],
    /// The codec of the session that encoded it.
    pub codec: Codec,
    pub key: bool,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub width: u32,
    pub height: u32,
}
pub struct NewestFrame { pub bgra: Vec<u8>, pub width: u32, pub height: u32, pub capture_us: i64 }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission { Accepted, Busy }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderError { Unavailable, Invalid, Failed }
/// Status passed to the failure callback by the watchdog (§8.7).
pub const STATUS_STALLED: i32 = 1;
#[derive(Debug, Clone, Copy, Default)]
pub struct EncoderStats {
    pub submitted: u64, pub encoded: u64, pub key_frames: u64, pub replaced_pending: u64,
    pub refreshes: u64, pub failures: u64, pub sessions: u64, pub gate_closed: u64, pub stalls: u64,
    pub encode_p50_us: u32, pub encode_p90_us: u32, pub encode_max_us: u32,
    pub companion: bool, pub cavlc: bool, pub nv12: bool, pub codec: Option<Codec>,
}
/// Send + Sync; Drop destroys the native encoder.
pub struct DirectEncoder { /* private */ }
impl DirectEncoder {
    pub fn available() -> bool;
    /// The codecs a hardware encoder session can be created for.
    pub fn codecs() -> Vec<Codec>;
    pub fn new(
        settings: EncoderSettings,
        output: Box<dyn Fn(EncoderOutput<'_>) + Send + Sync>,
        failure: Box<dyn Fn(i32) + Send + Sync>,
        admission: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, EncoderError>;
    /// # Safety
    /// `pixels` is a valid `CVPixelBufferRef` for the duration of the call.
    pub unsafe fn submit(&self, pixels: *mut std::ffi::c_void, capture_us: i64);
    pub fn kick(&self);
    pub fn set_running(&self, running: bool);
    pub fn drop_newest(&self);
    pub fn refresh(&self, force_key: bool) -> Admission;
    pub fn set_codec(&self, codec: Codec) -> Result<(), EncoderError>;
    pub fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8);
    pub fn set_max_fps(&self, max_fps: u32);
    pub fn copy_newest(&self) -> Option<NewestFrame>;
    pub fn inject_stall(&self);
    pub fn stats(&self) -> EncoderStats;
}
```

### 13.4 rdx-media and rdx-host hooks

`crates/rdx-media/src/viewer_features.rs`:

```rust
/// The viewer can receive the direct media path (docs/direct.md). A host that implements it echoes the line in its
/// answers; only then may either side send DM control messages.
pub const DIRECT_MEDIA_ATTRIBUTE: &str = "a=x-rdx-direct-media:1";
pub fn offers_direct_media(description: &str) -> bool;
pub fn with_direct_media(description: &str) -> String;
```

`crates/rdx-media/src/video_sender.rs`, added to `VideoControl` with defaults, so hosts without Direct media are unchanged:

```rust
/// Reports whether the viewer's first offer carried `DIRECT_MEDIA_ATTRIBUTE` and returns whether this host answers
/// it; the sender then echoes the attribute in every answer.
fn viewer_direct_media_support(&mut self, _offered: bool) -> bool {
    false
}
/// While true the sender takes no captures and submits no repeats or retries, and arms no deadline for them.
fn video_paused(&mut self) -> bool {
    false
}
/// Every local ICE candidate line the sender signals to the viewer, in order, including after ICE restarts (§3.9).
fn local_candidate(&mut self, _candidate: &str) {}
```

`viewer_answer` gains the direct-media flag. `rdx_video_session_create` and `rdx_run_video_app` gain an `rdx_desktop_pixel_callback pixel` parameter, passed to `rdx_desktop_capture_set_pixel_callback` before `begin` under the §8.2 rule (NULL when this host could not answer the capability); the frame context is also the pixel callback's context.

### 13.5 Addon Direct media API (TypeScript)

The macOS addon (`dist/macos-presenter.node`) and the Windows addon (`dist/windows-presenter.node`) export this in addition to the tee API; `version()` stays 1. The Windows addon's `create` throws and its `refreshRange` returns null.

```ts
export type DmReason = "none" | "handshake_timeout" | "liveness_timeout" | "loss_storm" | "decode_failure"
  | "encoder_failure" | "no_video" | "closed_by_peer" | "internal_error" | "rate_limited" | "disabled"
  | "session_ending" | "rtt_too_high" | "unsupported" | "bind_failed" | "invalid_answer" | "user_stopped"
  | "superseded" | "answer_timeout" | "invalid_offer" | "socket_error" | "path_mtu" | "no_hello"
  | "target_refused" | "input_stalled" | "input_limit";
export type DmState = "validating" | "active" | "presenting" | "failed" | "stopped";
export type DmEvent =
  | { kind: "control" }                 // DM messages wait: call takeControl() until it returns null
  | { kind: "state"; state: DmState; reason: DmReason }
  | { kind: "size"; width: number; height: number }
  | { kind: "input"; state: "ready" | "failed" | "fenced" };
/** Times in ms on the addon clock (nowMs()); null when unknown. */
export type DmJournalEntry = {
  frame_id: number; key: boolean; bytes: number; width: number; height: number;
  capture_ms: number | null; encoded_ms: number | null; sent_first_ms: number | null; sent_last_ms: number | null;
  recv_first_ms: number; recv_last_ms: number; complete_ms: number;
  submitted_ms: number; decoded_ms: number | null; presented_ms: number | null; glass_ms: number | null;
  luma: number | null; clock_error_ms: number | null;
  /** Round 5, optional, macOS addon only (null or absent elsewhere): render start, drawable acquired and GPU
   *  completion of the frame's draw, addon clock. */
  render_ms?: number | null; drawable_ms?: number | null; gpu_done_ms?: number | null;
};
export type DmSample = { frame_id: number; luma: number | null; decoded_ms: number };
export type DmStats = {
  state: DmState | "idle" | "offered"; reason: DmReason; host_reason: DmReason; shown: boolean; input_ready: boolean;
  frames_complete: number; loss_events: number; frames_recovered: number;
  decoded: number; presented: number; decode_errors: number; key_requests: number; send_errors: number;
  input_lane_offs: number; srtt_ms: number | null; min_rtt_ms: number | null; rtt_gate_ms: number | null;
  clock_error_ms: number | null;
  fault_onset_ms: number | null; terminal_ms: number | null;
};
export type DmFault = { kind: "drop_all" | "drop_ratio" | "size_ceiling" | "decode_error"; afterMs: number; param?: number };
export type DmPresenter = {
  /** Starts a new attempt toward an IP literal and returns DM_OFFER. Throws while an attempt runs or for an
   *  invalid address; a failed or stopped attempt is replaced. */
  offer(address: string, iceRttMs: number | null): ArrayBuffer;
  /** A DM_ANSWER or DM_HOST_STATE exactly as received. Throws only for bytes that are not a DM message of
   *  12-128 bytes; malformed DM content fails the attempt instead. */
  control(data: ArrayBuffer): void;
  /** The next outbound DM message (DM_STATE), or null. */
  takeControl(): ArrayBuffer | null;
  /** One RDXI input packet onto the input lane; false when the lane is not ready or full. */
  input(data: ArrayBuffer): boolean;
  /** After an input "fenced" event: the held items the host did not forward, oldest first; null before it. */
  takeUnackedInput(): { order: number; data: ArrayBuffer }[] | null;
  setLayout(value: { x: number; y: number; width: number; height: number; zoom: number;
    holes: { x: number; y: number; width: number; height: number }[]; visible: boolean }): void;
  setProbeRect(value: { x0: number; y0: number; x1: number; y1: number } | null): void;
  takeJournal(): DmJournalEntry[];
  sample(): DmSample | null;
  stats(): DmStats;
  stop(reason: DmReason): void;
  destroy(): void;
};
export type DirectMediaAddon = {
  /** 1 when this addon provides the API below. */
  directMediaVersion(): number;
  /** Creates the hidden Direct media layer over the window (macOS content NSView, Windows top-level HWND, as
   *  returned by getNativeWindowHandle()) and an idle endpoint. `events` runs on the JS main thread.
   *  `allowLoopback` is for harnesses; `fault` is development fault injection. */
  createDirectMedia(handle: Buffer, events: (event: DmEvent) => void,
    options?: { allowLoopback?: boolean; fault?: DmFault }): DmPresenter;
};
```

Event delivery: the addon reaches JavaScript through one Node-API threadsafe function created with `max_queue_size` 0 (unbounded) and called nonblocking, so a call can never fail with `napi_queue_full` and drop an event. Producers coalesce, so that queue stays small: one pending `control` wake until `takeControl()` returns null; the latest size in an atomic with one pending `size` wake; `state` and `input` a handful per attempt. JavaScript handlers for `state` and `input` first call `takeControl()` until null, so DM bytes are relayed before the state change they caused. No callback ever blocks the Electron main thread.

Fault injection, development builds only: main reads the viewer preference (§2.7), `<kind>:<after_ms>[:<param>]` with kind `drop_all`, `drop_ratio` (param: percent), `size_ceiling` (param: bytes) or `decode_error`, and passes it as `fault`. The network kinds go to `rdx_dm_viewer_set_fault`; `decode_error` is the addon's own (§9.2). `after_ms` counts from PRESENTING.

Limits the addon enforces: frames ≤ 8 MiB, ≤ 240 frames per second, ≤ 32 holes, finite layout values, the same bounds as the tee.

### 13.6 Renderer ↔ main port messages

The preload's presenter MessagePorts, two per document, bound to its token: `open()` creates two channels and posts both main-process ends in one `ipcRenderer.postMessage` and both page ends in one `window.postMessage`, in the order `[main, tee]`. Main accepts exactly two ports, once per document, only from the trusted main frame with the current token, posts the status once on the main port, keeps the main port only when Direct media is available and the tee's port only when the status is `available`, and closes the others; a refused handshake closes every port it carried. The page keeps the main port for DM messages and hands the tee's port to the worker when the tee attaches (§2.8). The messages below travel on the main port; the tee's port carries only the worker's frames and main's key-frame requests (`docs/native-presenter.md`). Messages are posted without transfer lists (an `ArrayBuffer` in a transfer list reaches `MessagePortMain` as `{}`). Key sets are exact; anything malformed on the main port ends the document's Direct media (the tee, if any, keeps running), and the session continues on WebRTC.

Main → renderer:

| Message | Bounds |
| --- | --- |
| `{kind: "status", status: PresenterStatus, direct_media: boolean, direct_media_default?: "macos-arm64" \| "windows-x86_64"}` | first message, on the main port only; the main port stays open when direct_media is true, the tee's port when status is `available`. `direct_media_default` is present only when direct_media is true and the document runs on the default table (§2.7), not the explicit preference. Key sets are exact. |
| `{kind: "dm_control", data: ArrayBuffer}` | 12-128 bytes |
| `{kind: "dm_state", state: DmState, reason: DmReason, host_reason: DmReason, min_rtt_ms: number \| null, rtt_gate_ms: number \| null}` | the RTT fields from `stats()`, finite 0-60000 or null; the renderer's `rtt_too_high` rule needs them (§12.3) |
| `{kind: "dm_size", width: number, height: number}` | integers 1-16384 |
| `{kind: "dm_input_state", state: "ready" \| "failed" \| "fenced"}` | |
| `{kind: "dm_input_unacked", items: {order: number, data: ArrayBuffer}[]}` | right after `dm_input_state` fenced; ≤ 64 items, orders ascending integers 1 to 2^32 − 1, data 30-38 bytes: `takeUnackedInput()`'s items, then the packets `input()` refused (below) |

Renderer → main:

| Message | Bounds |
| --- | --- |
| `{kind: "dm_start", address: string, ice_rtt_ms: number \| null}` | address ≤ 45 characters; ice_rtt_ms finite, 0-10000 |
| `{kind: "dm_control", data: ArrayBuffer}` | 12-128 bytes |
| `{kind: "dm_input", data: ArrayBuffer}` | 30-38 bytes |
| `{kind: "dm_stop", reason: DmReason}` | |

Rules:

- The `rdx:native-presenter` IPC `{kind: "track", tee: boolean}` (exact keys, checked in the preload and in main) says whether the tee attached. Main creates the tee presenter when `tee` is true and the tee's port is held, then the Direct media presenter (hidden) when Direct media is available. `{kind: "layout", layout: {x, y, width, height, holes, tee, direct}}` carries one geometry and a flag per layer; main lays out the tee first and Direct media second, each with its own flag as `visible`, and applies the freshness gate of §2.8 to the tee's. A malformed track or layout message ends both presenters. The preload exposes the bridge on macOS and Windows.
- `dm_start` calls `offer` and answers with `dm_control` (the DM_OFFER). Beyond the budgets of §6.5 it answers `dm_state` failed with reason `rate_limited` instead and sends nothing.
- Budgets live on the `DesktopWindow` (per window) and in a module-level bucket (per process), never on the presenter. A document gets at most one Direct media presenter and one tee presenter: after its handshake, main refuses and closes any further presenter ports for that document, also once a presenter ended.
- Order: main drains `takeControl()` and posts every `dm_control` before it posts a `dm_state` or `dm_input_state`; the renderer sends a relayed `dm_control` on `rdx-control` synchronously on receipt (§10.2).
- Backstop: while an attempt is non-terminal, main polls `stats()` every 250 ms and posts `dm_state` when the state changed without an event. After the attempt ends it keeps polling until `host_reason` is set, for at most 2 s, and posts `dm_state` again when the host's reason arrives: the host's DM_HOST_STATE stopped can follow the viewer's failure without a new STATE event, and the renderer's `no_hello` rule needs it (§12.3).
- `input()` returning false: the packet never entered the endpoint, so `takeUnackedInput()` cannot return it. Main drains `takeControl()`, so the DM_STATE the endpoint queued for its lane change goes out first, then posts `dm_input_state` failed, once until the next ready. It keeps the refused Key, Button and Wheel packets, at most 32, and appends them to the next `dm_input_unacked` with orders continuing after the last held item. This holds because the endpoint refuses a packet only when it did not queue it (§13.2 `LIMIT`).
- A `dm_start` while the endpoint's attempt is not terminal is out of order and disposes the presenter; a `dm_start` before the track is answered `dm_state` failed with `internal_error`, as is an `offer()` that throws.
- The page opens its presenter ports whenever the bridge exists, script transform support or not, since Direct media needs no transform.

### 13.7 Probe hooks

`rdx:native-presenter-probe` (invoke), development probe builds only:

| Request | Answer |
| --- | --- |
| `{kind: "state"}` | `"direct_media"` while the Direct media attempt presents; otherwise the tee's `active` (its layer shows a frame) or `inactive` when a tee presenter exists; otherwise `inactive` when a Direct media presenter exists; otherwise the status (`inactive` for `available`, `disabled`, `unavailable`) |
| `{kind: "tee"}` | `{shown: boolean, direct: boolean}` while a tee presenter exists, else null: whether its layer shows a frame now and whether Direct media's layer does (presenting or holding its last frame), read in one task; the renderer accepts exactly that shape |
| `{kind: "clock"}` | `nowMs()` of the loaded addon |
| `{kind: "journal"}` | tee journal, unchanged |
| `{kind: "rect", rect}` | applies to both presenters |
| `{kind: "dm_journal"}` | `DmJournalEntry[]` with exactly 18 or 21 keys, validated again in the renderer |
| `{kind: "dm_sample"}` | `DmSample` or null |
| `{kind: "dm_fallback"}` | `{fault_onset_ms, terminal_ms}` on the addon clock, each null when unknown |

The renderer bridge `nativeBridge.probe` gains `dmJournal()`, `dmSample()`, `dmFallback()` and (round 7) `tee()`, each `Promise<unknown>`.

The probe (`viewer/src/latency-probe-runner.ts`) tells the presenters apart by these answers: a tee presenter exists while `tee` answers, a Direct media presenter while `dm_fallback` does. It arms on `direct_media`, or on a tee's `active` unless the run requires Direct media (`require_direct` waits up to 20 s for `direct_media` even while a tee shows frames). It keeps the tee's journal whenever a tee presenter exists and watches Direct media whenever a Direct media presenter exists; each trial is a Direct media trial while Direct media presents, otherwise a `<video>` trial with the tee's timings when a tee exists. Fields (contract with `scripts/latency_bench.py` and the Measure stage; older drivers ignore unknown keys):

- `armed.tee_presenter` (optional boolean): a tee presenter existed at arming; present whenever the presenter's probe hooks are.
- `armed.direct_media_presenter` (with `native_presenter` `inactive` only): true only when the inactive presenter is Direct media's and there is no tee, so `latency_bench.armed_path` classifies the run as Chromium; false for a tee without frames, with or without Direct media beside it.
- `trial.tee_shown` (optional boolean, Direct media trials in a document with a tee): the tee layer's shown state at the trial's end, recorded only when Direct media's layer still showed a frame at that read, presenting or holding (the `tee` answer's `direct`). It must be false wherever it is recorded, except in the instant main swaps the two layers at the hold's end (the tee shown first, under Direct media's layer, §2.8). A trial whose read comes after Direct media's layer was hidden records none: the tee shows again by design. Round 7's two `tee_shown` true trials were of that kind.

The parent validates these as booleans when present. The renderer's Direct media session records, on the renderer clock (`performance.now()`), when it learned of the latest failure after presenting and when the first `requestVideoFrameCallback` after it ran (§9.3). `viewer/src/direct-media.ts` exports them for the probe (§11.5):

```ts
/** The latest failure after presenting in this document, renderer clock; null before any. */
export function directMediaFallbackTiming(): { failed_ms: number; webrtc_frame_ms: number | null } | null;
```

### 13.8 Replay tool and frame directory

`crates/rdx-direct-media/examples/dm_replay.rs`, the component chain before host integration:

- `dm_replay send --frames DIR [--fps N] [--loop N] [--impair PROFILE] [--port N] [--seconds N]`: the host side on loopback. Reads one DM_OFFER as a hex line on stdin, prints DM_ANSWER as a hex line on stdout, then after validation submits the directory's access units at their manifest times (or every 1/N s with `--fps`) through a `FrameSink`, following `HostAction`s. Later DM_STATE hex lines on stdin and DM_HOST_STATE hex lines on stdout are relayed the same way. A replay cannot re-encode: a key frame request, or a closed admission gate at a frame's time, skips ahead to the next key frame in the directory, wrapping to its start. It exits after the last loop (and a short drain), when the attempt ends or at stdin EOF, and prints one JSON summary line, starting with `{`, at exit. `--port` defaults to 0 (ephemeral); `--impair` names a `sim::Impairment` profile (`clean`, `loss1`, `loss5`, `bursty3`, `reorder1`, `duplicate1`, `rate30`, `rate30deep`, and from round 5 `awdl` and `jitter1`, §16.4) applied both ways by a `sim::UdpProxy` in front of the host socket, and needs a build with the `sim` feature.
- `dm_replay receive --out DIR [--target ADDRESS] [--seconds N]`: the viewer side. Prints DM_OFFER as hex, reads DM_ANSWER as hex, writes each delivered access unit and a manifest with its timings, and prints a JSON summary.
- `dm_replay synth --out DIR [--count N] [--key-every N] [--bytes N] [--key-bytes N] [--fps N]` writes a synthetic frame directory, and `dm_replay roundtrip --frames DIR --out DIR [...]` runs `send` and `receive` as child processes relaying their hex lines, for the loopback round trip of §16.5.
- Frame directory: `manifest.json` = `{"schema_version": 1, "codec": "h264", "frames": [{"file": "000001.h264", "key": true, "capture_offset_us": 0, "width": 1280, "height": 828}, …]}` plus one Annex-B file per access unit. The macOS encoder probe writes this format from real VideoToolbox output; the harnesses replay it.

## 14. Security

This section is version 1's, beside a WebRTC peer and the Electron renderer. Version 2's threat model, and where the release review's findings stand, is §22.

Threat model: the network between viewer and host is hostile (LAN or tailnet peers can send, drop, reorder and replay UDP; an on-path attacker can observe). Both endpoints and the renderer run as the same OS user, the model `docs/client-owner.md` already accepts. The sandboxed renderer relays the key exchange and names the target. It is trusted as much as today's renderer, which already sees all input and video and whose tee already fed renderer bytes to the main process's parser, and no more: every bound below holds against a hostile renderer too.

| Property | Mechanism |
| --- | --- |
| Keys bound to the authenticated session | exchange inside the DTLS-protected `rdx-control` channel of the authenticated session; transcript hash in the key schedule; fresh ephemerals per attempt (§4.1, §4.2). On the viewer the renderer relays the exchange, so the binding is as strong as the renderer is trusted; a renderer that alters a message only breaks the attempt, because it cannot send or receive UDP itself |
| Confidentiality and integrity | ChaCha20-Poly1305 on every packet, header as AAD (§4.3) |
| Replay | per-direction packet numbers never reused; 4096-packet window updated only after AEAD success (§4.4, §4.5) |
| No reflection or amplification | the host binds only after an authenticated DM_OFFER, only to one of its own ICE host candidates for the session; sends nothing before an AEAD-valid HELLO from the address; answers with a smaller CHALLENGE; sends video only after the token returns from that address; revalidates new addresses under a rate limit; counts consent and answers PINGs only from the validated address; bounds its replies by the bytes it received (§3.9, §6). A NACK is taken only from the validated address and makes the host send at most the k + m shards of a frame it still holds once over, at the pace, and nothing for a frame it no longer holds (§7.6). |
| Pre-authentication work | fixed-size header checks and one AEAD open; nothing allocated, nothing answered, nothing logged per packet (§5.4) |
| Bounded memory and rate | §6.5 |
| Private and derived keys | stay in Rust inside the host process and the viewer's main process, never in the renderer, and are zeroized at the end of an attempt (§4.6) |
| Renderer-supplied target and offers | IP literals only, class rules, never logged; the host accepts only its own ICE host candidates for the session that are currently assigned, and binds its listener without address reuse (§3.8, §3.9). A hostile renderer can make the addon send at most 10 HELLOs of datagram_size bytes per offer; offers are capped per window (burst 4, 1 per 60 s, 5 s apart), per process (burst 8, 1 per 7.5 s) and at one presenter per document, all enforced in the main process (§6.5, §13.6); the host caps accepted offers per session (burst 8, 1 per 60 s, 2 s apart) |
| WebRTC picture | the host pauses WebRTC video only after DM_STATE presenting and an AEAD-authenticated FEEDBACK with the presenting flag, which the renderer cannot forge (§2.4) |
| Input authorization | RDXI packets keep epoch, lease token and sequence; the host's `Controller` is unchanged; lanes switch through an epoch fence with exactly-once replay (§10.2); the class comes from the packet type; `dm` entries have their own mailbox limit and never end the session (§10.4) |
| Untrusted media | the addon's parser (fuzzed under AddressSanitizer and UBSan) sees only frames that passed AEAD and reassembly; it is the boundary that matters should a renderer ever steer the key exchange |
| Control-plane robustness | a malformed or unknown-version DM message never ends the session: it is answered `unsupported` or turns Direct media off for the session (§3.2) |
| Fail closed | an authenticated malformed packet, a broken invariant or a persistent socket failure ends the attempt and falls back (§5.4, §5.16, §12); temporary send errors are retried, not fatal |
| Development only | release viewers have no addon; release hosts never answer the capability, whatever the version 2 release switch says (§2.7, §22); fault injection exists only in development builds, and a Windows host reads `RDX_DIRECT_MEDIA_FAULT` on the development channel only (§2.7) |
| Shared port, round 6 (macOS host) | after its exclusive bind the listener sets `SO_REUSEPORT` so its connected socket can bind beside it (§5.3). That also lets another local process of the same user, or root, bind the same address and port with `SO_REUSEPORT`. A process of another user cannot: XNU's `in_pcbbind` (`bsd/netinet/in_pcb.c`, read at apple-oss-distributions/xnu main) refuses a bind by a non-root UID of a specific address and port that a socket of another UID holds, with `EADDRINUSE`, unless the holder set `SO_REUSESHAREUID`, which RDX never sets; `in6_pcbbind` (`bsd/netinet6/in6_pcb.c`) makes the same UID comparison. This evidence is from the source only, not tested with a second account. A co-binding process cannot read or inject media, because every datagram is AEAD-sealed (§4.3). While it is the newest unconnected socket on the port it could take HELLOs and CHALLENGE_ACKs meant for the listener, a denial of service. A process of the same user can already end the host, so the trust boundary does not change. RDX's own sockets that do not ask for the option, such as another session's listener, still cannot co-bind, and every socket of an attempt is closed before the next attempt binds (§12.2) |
| Forged ICMP | an ICMP error that quotes the 4-tuple of the host's connected socket (port unreachable, parameter problem, host or net unreachable, time exceeded, fragmentation needed or packet too big), which anyone who can guess the viewer's ephemeral port can forge, costs at most one immediate retry of one datagram and never fails the attempt while authenticated packets arrive (§5.16). Only an `EMSGSIZE` on that immediate retry fails it, with `path_mtu`: XNU reports a pending error once, so that takes the local MTU, or a second forged error landing between two sends microseconds apart. The listener never receives ICMP errors. The viewer's connected socket receives them too. Its receives treat them as temporary, and its sends retry a parameter problem or fragmentation needed at once as the host's do, so neither fails the attempt (on IPv6 a forged Packet Too Big also lowers the route MTU, which may still end the attempt with `path_mtu` and cap the retry at 1200 bytes, §5.16). Unreachable errors keep the reopen rule (§6.3): only an error on every send for 50 ms forces a reopen, at most 3 per attempt, then `socket_error` |

## 15. Windows scope and deferred work

Windows, implemented:

- Windows viewer: Direct media receive, Media Foundation decode and D3D11 flip-model presentation in `windows-presenter.node`, driven by the same renderer and main-process code (P7, P5).
- Windows host: GPU-resident capture, Media Foundation hardware H.264 encode (Microsoft's software H.264 encoder where no hardware one is found, sessions without a WebRTC peer only, §8.6), the host controller wired into `windows_owned.rs`, and firewall handling (P8). Before a Windows host listens, RDX adds its own inbound Windows Defender Firewall rules for the host program, TCP and UDP on any port, on Private networks and on the Tailscale adapter when it is not Private ([automatic rules](cli.md#automatic-rules)); `rdx host allow-firewall` does the same on request. The rules admit the host program rather than a port, as Windows' own "Allow access" does, because the media connection's candidates use ephemeral ports too. Only development hosts serve Direct media (§2.7), so only development hosts report its UDP state; release hosts get the UDP rule for the media connection. Windows hosts never fall back to an ephemeral port (§3.9): a second concurrent session to the same host address is answered `bind_failed`, and a superseded attempt's socket is closed and its threads joined before a retry binds (§12.2). Without the rule the viewer's HELLOs are dropped: the viewer fails with `handshake_timeout`, the host reports `no_hello` and its output says Windows Defender Firewall or the network may be dropping UDP 49379, and after the second such failure the session stops trying (§12.3).
- Windows threads wait on high-resolution timers (§5.3).
- Windows host, version 2 (step 5): a Windows development host serves sessions without a WebRTC peer, with viewport-sized and quality-scaled pictures, input, cursor, clipboard and sound (§21, §20.9).

Deferred (wire fields and types stay reserved):

- Spare recovery shards (SPARE flag). A NACK is answered with the frame's own shards (§7.6): `reed-solomon-simd`'s recovery shards depend on the recovery count, so extra parity past index k + m could not be decoded with the frame's own k and m.
- LTR-P recovery with acknowledgements (LTR flag, prefix kind 3), which needs the presenter's gap rule relaxed for recovery frames.
- Temporal layers, slice streaming. (Audio over a version 1 attempt is not planned; a version 2 session has it, §20.)
- NVENC's native API and reference invalidation on Windows. Viewport-sized capture on Windows hosts (a version 1 attempt beside WebRTC captures the whole primary display; a version 2 session scales in the encoder's video processor instead, §8.6).
- A key-state snapshot beyond the epoch fence and lease expiry.
- Development video and session observation of Direct media frames.
- Release-channel enablement, Linux release hosts, Linux beside a WebRTC peer (a Linux development host serves version 2, §23), and detection of relayed paths beyond their behaviour (§6.1).
- Windows qWAVE traffic marking.
- AV1 and HEVC on Windows beyond the first hardware run. Stage 5 (HEVC on Windows: the Media Foundation HEVC encoder in `crates/rdx-win-desktop/native/direct_encoder.cpp` and HEVC decode in `windows-dm-decoder.cc`, each offered only where hardware is found, §8.6 and §9.5) is done in code, and is not yet run on Windows hardware. AV1 (issue 413) is done in code the same way: a Windows host encodes it where its adapter has a hardware AV1 encoder transform (§8.6), and the Windows, macOS and iOS presenters decode it where the hardware does (§9.2, §9.5). Still owed: a real AV1 session from a Windows host to each viewer, its comparison with HEVC and H.264 on the same hardware, and AV1 in guest links. Not planned: AV1 from a macOS host (VideoToolbox creates no AV1 encoder) or a Linux host (VA-API there is H.264 only), and AV1 over WebRTC. The viewer's codec setting (the macOS app's Settings, the Windows app's quality popover, `rdx viewer codec`, the TUI's Settings card; `viewer-settings.json`'s `codec`) lists Automatic and only the codecs the presenter decodes in hardware, and fills `StartOptions::codec` through `decodable_codec`, so a saved codec the presenter no longer decodes is asked for as Automatic. The offer is unchanged.
- ICMP-raised errors on the viewer's sends: the reopen rule's unreachable classes (§6.3) stay forgeable at one error per send, and on IPv6 a forged Packet Too Big lowers the route MTU (§5.16).
- A timer event with `NOTE_CRITICAL` (`EVFILT_TIMER`) for the macOS waiter, and a lower SPIN_BELOW (round 6, deferred). A kevent timeout wakes about 13 % of the wait plus 25 µs late; that is secondary once sends are fast.

Implemented in round 6:

- The wired-interface preference (wired-native package). macOS hosts inject a SystemConfiguration network monitor into libwebrtc through the modular factory. SystemConfiguration's Ethernet becomes ETHERNET (cost 0, no `network-cost` attribute), IEEE 802.11 becomes WIFI (`network-cost` 10), and everything else is classified by name as before (utun stays VPN, cost 50; bridges stay UNKNOWN). Wired candidates also sort first. Chromium, the controlling agent, compares cost before priority, so a dual-homed host's wired pair wins. Before round 6 every macOS host candidate signalled cost 50, and ICE chose the host's Wi-Fi in 58 of 58 LAN runs. Windows hosts already classify by IfType, and Chromium viewers classify their own interfaces. Direct media follows the selected pair through DM_OFFER's target, and re-pins with it (§3.8); its input lane lives inside the attempt. The viewer's Direct socket is connected without an explicit bind, so the OS picks its source by route priority, which is wired on both owner viewers; explicit binding is deferred. Host IPv4 egress follows the bound interface (measured); IPv6 is checked at merge. An unplug or replug needs a physical action by the owner.
- Recovery of a cut pace: see the round-6 up-probe in §7.3. Over Tailscale (round 5) every busy Direct run had one bottleneck cut, after which the pace stayed at 42-141 Mbps for the rest of the run.

## 16. Test strategy

### 16.1 Unit and property tests

Every module has unit tests. Randomized tests use a seeded PRNG inside the crate (no new dev-dependencies) and print the seed on failure. In `rdx-direct-media` each label a test seeds from is printed as `label: RDX_DM_SEEDS=label=seed`; `RDX_DM_SEEDS=a=1,b=2` replays each listed label on its own seed (labels are matched whole), a label it does not list takes `RDX_DM_SEED` (one seed for every label) or a system seed, and an entry that is not `label=seed` fails the test rather than run on another seed. To replay a failure, pass every seed line the failing test printed, joined with commas: a test can draw more than one seed (the simulator's quality rows draw `name` for the world and `name_frames` for the workload), and a label left out runs on a fresh system seed, so a replay of one line can pass where the failure was real (`a_rosy_report_raises_nothing_and_a_stale_one_lowers_nothing` failed in the release gate on `quality_rosy=17569819449327250974,quality_rosy_frames=6979700005174798390`, and passed when replayed on `quality_rosy` alone).

### 16.2 Parser fuzzing

Each parser (the UDP header, every body after decryption with a test key, the four DM control messages including other dm_versions and every length from 0 to 200, INPUT items, the frame prefix, ICE candidate lines, and reassembly driven by arbitrary shard sequences) runs at least 100 000 random and mutated inputs in `cargo test`, and 1 000 000 in release mode through the loopback bench's `--fuzz` mode. Required: no panic, bounded memory, and no state change before a successful AEAD open. The addon keeps its AddressSanitizer and UBSan parser test (`node viewer/native/test-h264-parse.mjs`).

### 16.3 Crypto vectors

- RFC 8439 §2.8.2 ChaCha20-Poly1305 vector through `ring`.
- RFC 5869 appendix A.1 HKDF-SHA256 vector.
- X25519 agreement round trip, and rejection of an all-zero shared secret using an all-zero peer key.
- A fixed key-schedule vector (shared secret, DM_OFFER and DM_ANSWER bytes → the four outputs) stored as a hex fixture, pinning both ends.
- Nonce construction for pn 0, 1 and 2^48 − 2.

### 16.4 Loopback simulator

An in-process link between the host controller and the viewer endpoint, plus a UDP proxy thread for real-socket runs, with seeded random loss, Gilbert-Elliott burst loss, reordering, duplication, delay and jitter, a rate limit with a queue, a datagram-size ceiling that can change mid-run, a black hole per packet type or size, a source-address change, and injected send errors. Every timer runs on a fake clock. Required cases:

- FEC recovery at 1, 5 and 10 % random loss; speculative loss; key-frame recovery after burst loss; strictly ordered delivery; no P-frame delivered after a gap;
- replay and duplicate rejection; a corrupted tag rejected without state change;
- handshake timeout; answer timeout; a lost first CHALLENGE_ACK, recovered by the copy sent with the next PING; the RTT gate: a slow first CHALLENGE with fast burst PONGs passes, only min_rtt above max(50 ms, 1.5 × ice_rtt) fails, and only above twice the gate does the failure count toward the stop rule;
- anti-amplification: before validation the host sends no more bytes than it received, and nothing before a valid HELLO; a PONG is never larger than its PING;
- consent from a non-validated source: a viewer that PINGs only from S′ and never completes the CHALLENGE gets no PONG, no INPUT forwarding and no FEEDBACK use; video to V stops within HOST_CONSENT_PAUSE and the attempt ends at HOST_CONSENT_FAIL;
- address change and revalidation;
- a datagram-size ceiling lowered after validation (full-size packets dropped, small ones delivered): the viewer fails with `liveness_timeout` within its §12.4 bound;
- IDR-only loss while presenting (every key frame dropped, P-frames delivered): fails with `no_video` at KEY_WAIT_TIMEOUT;
- frames black-holed while PONGs pass: §7.6 rule 4 declares them lost, RECOVER follows, and the attempt fails within its bound; the host's FEEDBACK watchdog;
- a 1 MB key frame over a 30 Mbps link completes and is delivered: no loss by age and no key-frame loop; the key frame requested for a lost key frame uses the constrained QP cap;
- admission: a slow link never holds more than 2 unsent frames, and skipped captures request no key frame;
- a consent pause during a busy stream: discarded ids are announced by discarded_before, not counted as lost, and cause no loss storm;
- the loss storm at 30 % and 15 % with the 250 ms windows;
- every row of §12.4, including an encoder that stops producing output while PINGs flow, a decoder that never completes and an encoder failure;
- send errors: `ENOBUFS` bursts, unreachable errors for 100 ms, `EMSGSIZE`: retried or dropped as §5.16 says, the pace cut on local queue overflow, persistent errors failing with `socket_error`, `EMSGSIZE` with `path_mtu`; `a_forged_icmp_error_on_a_viewer_send_never_ends_the_attempt` (a forged `EMSGSIZE` or `ENOPROTOOPT` on the viewer's first try, or `ENOPROTOOPT` on both tries for twice SEND_ERROR_FAIL, ends nothing; `EMSGSIZE` on both tries fails with `path_mtu`), `a_router_below_the_datagram_size_ends_the_attempt_with_path_mtu` and `a_router_below_the_probes_size_ends_the_handshake_with_path_mtu` (a router below the datagram size, which drops each and answers with a fragmentation needed, ends the attempt with `path_mtu` mid-session, in the version 1 handshake and in the version 2 probing), and `a_spares_fragmentation_needed_leaves_the_main_routes_silence_its_own` (a spare's fragmentation needed leaves a silence on the route in use `liveness_timeout`);
- capacity: at r = 0.5 on a rate-limited link the bottleneck is detected and the pace converges to about 0.9 × the link rate; a sender-limited stream never ratchets the pace down;
- bitrate: `honest_delay_samples_give_the_decisions_of_the_full_history` (in-order samples at 60 and 240 fps decide as the full 10 s scan did), `a_flood_of_delay_samples_keeps_a_bounded_history`, `a_delay_sample_comes_once_from_each_numbered_frame` (a late frame within 64 of the newest still gives its sample, one further back, a repeat, an alternation of two sampled frames or an unnumbered id gives none); decrease under a standing queue; no downward drift over 60 s with Wi-Fi-like jitter (queueing-delay p90 of 40 ms, no loss, no rate limit); no decrease under random loss; convergence to a rate-limited link; max_qp following the constrained state;
- input lane ordering, deduplication, backpressure and failure under loss and reordering; the class derived from the packet type, and a mismatch failing the attempt; the lane stop fencing forward calls and reporting input_last_order; re-arming; the epoch fence and exactly-once replay driven by a fake `Controller`: no keystroke lost or repeated across a switch made while typing at 15 characters per second, and no key left held after a `dm` failure;
- DM control messages: another dm_version answered `unsupported` with the offer_id echoed; a malformed version 1 message turning Direct media off for the session without ending anything.

Round 5 adds link blackouts (windows in which both directions hold packets and release them in order afterwards; window n starts at n × period plus a bounded offset, drawn from the profile's seed and n alone, so both directions of a profile share them through the UDP proxy as well), the named profiles `awdl` (blackouts of 80-95 ms every 515-535 ms, 350 Mbps with an 8 MB queue, 2 ms delay, no loss) and `jitter1` (1 ms jitter at 400 Mbps), a decoder stand-in that decodes serially under the §9.2 backlog rule, and the latency bench's busy and text workloads at 120 Hz (`sim/scenarios.rs`). These cases run in the normal suite:

- `awdl_blackouts_declare_no_loss`, busy and text: no loss event, no RECOVER, no forced key frame, the pace at or above 270 Mbps throughout, never constrained, parity/media at most 0.2, p_level below 0.1 % (so non-key r stays 0.10), and at most 40 PINGs in any second;
- `jitter_keeps_pace`, busy and text: the pace at or above 270 Mbps, no bottleneck cut and never constrained, whatever bitrate target the workload reaches (the rule reads no target; the pacer's unit tests cover the cut at the start target and at the most a LAN ceiling is raised to, 1 Gbps since 2026-10-27);
- `tail_loss_found_by_probe_ping`: the tail of one frame is black-holed before a quiet spell; it is lost within SILENCE + RTT + REORDER_GRACE + 2 ms of its last shard, a RECOVER follows and a key frame recovers;
- `tail_loss_without_pongs_hits_backstop`: with PONGs and HOST_ACKs black-holed the frame is lost TAIL_PROBE_BACKSTOP after its last shard, before KEY_WAIT_TIMEOUT;
- `probe_pings_within_pong_budget`: at most 40 PINGs in any second on the blackout and bottleneck profiles; and with a tail-loss PING requested every millisecond, PINGs stay 5 ms apart, the bucket allows 30-33 in a second, the periodic PING keeps its schedule and the total stays below 50;
- `bottleneck_100mbps_still_detected`, busy and text: the pace comes down from 300 Mbps to a mean of 80-120 Mbps from the first cut on, and the path counts as constrained (up-probes of × 1.25 are expected);
- one percent random loss declares no loss event; a decoder slower than the stream resyncs on the backlog wait; round trips use arrival times, not dequeue times;
- the HostStats key-frame sources add up to forced_key_frames in every case that requests key frames, and a rate-limited RECOVER counts under its reason when its key frame is requested.

Round 6 adds the capacity-limited wired profiles `rate600` (600 Mbps serialization with a 2 MB queue, 0.4 ms delay, 50 µs jitter) and `rate300` (300 Mbps, 1 MB queue), a host address of either §3.8 class so a run uses 1400-byte datagrams (PACE_MAX 900 Mbps) or 1200 (400 Mbps), and a per-datagram send cost of 15 µs in the scenarios (connected `send()` measured 12-17 µs; without it every shard of a burst left at one instant, and the completing burst's serialization read as excess on every sample). In the normal suite:

- `the_pace_reaches_a_600_megabit_path_within_ten_seconds`, busy and text: the pace reaches 0.9 × 600 Mbps within 10 s at 1400 bytes and the 400 Mbps ceiling at 1200, with no loss event and never constrained;
- `the_pace_settles_near_a_300_megabit_path`, both sizes, busy and text: the pace ends between 260 and 390 Mbps (0.9-1.3 × the capacity), with no loss event;
- the pacer's unit tests: single-burst samples neither count nor spoil; jitter below PROBE_EXCESS_MIN lets the pace reach PACE_MAX; a large frame over capacity still spoils, also on a jittery path; a bottleneck's own serialization is no jitter; a clean window short of samples stays open; a spoiled window restarts on time;
- `icmp_send_errors_never_fail_the_attempt_while_consent_holds`: ICMP-raised errors on the host's sends for twice SEND_ERROR_FAIL, on the first try only (`EMSGSIZE` and the others) or on both tries, end nothing, and first-try errors lose no shard; `EMSGSIZE` on both tries fails with `path_mtu`. Unit tests on the classification path take each errno of XNU's ICMP maps on a send and on a receive, and on real loopback (IPv4 and IPv6, macOS) a pending port unreachable costs one immediate retry, not the datagram; `a_viewer_send_retries_at_once_only_the_icmp_errnos_its_table_made_fatal` and, on real loopback, `macos_a_viewer_datagram_above_the_local_mtu_is_too_large` (the local MTU still fails with `path_mtu` after the immediate retry);
- on real loopback, IPv4 and IPv6 (macOS): a listener and a connected socket share the exact address and port and each receives only its own sources; datagrams that reach a socket between its bind and its connect stay readable; the waiter watches several sockets; and `a_viewer_that_rebinds_mid_stream_is_revalidated_on_exact_sockets` (the `sim` proxy closes its upstream socket and sends from a new port): video resumes within 600 ms, the attempt survives, the host's sockets on the port are exactly the listener and one connected socket, both on the exact target address, before and after, and once the attempt is joined the port binds again without `SO_REUSEPORT`.

The 5-seed × 30 s sweep over `awdl`, `jitter1`, `wired-real`, `bneck100`, `loss1`, `bursty3`, `rate600` and `rate300`, at both datagram sizes, is an ignored test (`transport_sweep`, `round5_sweep` before round 6) that lists every bottleneck cut with its spreads, pace, target and FEC ratio. Round 6 against r6-base, both with the send cost, means over 5 seeds (pace in Mbps, latency change → first delivered frame in ms):

| Profile | Size | Workload | Pace mean base → round 6 | Pace at the end | p50 | p90 | Loss events, constrained s |
| --- | --- | --- | --- | --- | --- | --- | --- |
| rate600 | 1400 | busy | 629 → 688 | 732 → 799 | 4.5 → 4.5 | 9.3 → 8.9 | 0, 0 both |
| rate600 | 1400 | text | 369 → 631 | 375 → 732 | 14.4 → 9.3 | 14.4 → 14.4 | 0, 0 both |
| rate600 | 1200 | busy | 392 → 392 | 400 → 400 | 5.8 → 5.8 | 10.6 → 10.6 | 0, 0 both |
| rate600 | 1200 | text | 369 → 390 | 375 → 400 | 14.5 → 13.7 | 14.6 → 14.5 | 0, 0 both |
| rate300 | 1400 | busy | 300 → 370 | 300 → 375 | 7.2 → 7.2 | 13.1 → 13.0 | 0, 0 both |
| rate300 | 1400 | text | 300 → 369 | 300 → 375 | 17.9 → 17.8 | 17.9 → 17.8 | 0, 0 both |
| rate300 | 1200 | busy | 300 → 370 | 300 → 375 | 7.3 → 7.3 | 13.1 → 13.1 | 0, 0 both |
| rate300 | 1200 | text | 369 → 369 | 375 → 375 | 18.0 → 18.0 | 18.0 → 18.0 | 0, 0 both |
| wired-real | 1400 | busy | 344 → 451 | 375 → 468 | 6.3 → 5.9 | 12.2 → 10.6 | 0, 0 both |
| wired-real | 1400 | text | 300 → 447 | 300 → 468 | 17.8 → 13.8 | 17.8 → 14.6 | 0, 0 both |
| loss1 | 1400 | busy | 482 → 764 | 538 → 900 | 4.9 → 4.0 | 9.8 → 8.2 | 0, 0 both |
| loss1 | 1400 | text | 369 → 726 | 375 → 900 | 14.7 → 8.1 | 14.7 → 14.7 | 0, 0 both |
| bursty3 | 1400 | busy | 670 → 759 | 900 → 900 | 4.3 → 4.2 | 9.0 → 8.4 | 434 → 434, 24.8 → 24.8 |
| bursty3 | 1400 | text | 519 → 733 | 736 → 900 | 13.3 → 9.7 | 16.4 → 16.4 | 25 → 25, 0 both |
| bneck100 | 1400 | text | 95 → 115 | 90 → 112 | 56.6 → 51.2 | 56.6 → 51.3 | 0, 10.1 both |
| jitter1 | 1400 | text | 300 → 441 | 300 → 468 | 24.9 → 20.9 | 25.0 → 22.9 | 0, 0 both |
| awdl | 1400 | text | 300 → 374 | 300 → 388 | 22.3 → 20.1 | 78.3 → 69.8 | 0, 0 both |

The rows not listed are unchanged or better (a higher pace, lower latency). On `awdl` text at 1400 bytes the higher pace met the 350 Mbps link: 4 bottleneck cuts over the 5 seeds (none before), no loss event and no constrained time. No profile gained a loss event or constrained time, and no p90 got worse.

NACK (§7.6) adds, in the normal suite:

- the NACK body's round trip and every rule of §5.17 (frame_id 0, more than 16 runs, a run of count 0, runs out of order, adjacent or overlapping, past MAX_SHARDS, non-zero reserved bytes or tail), and VIDEO_RETX and NACK passing the header checks only in their own direction and at their own size;
- reassembly: a frame missing shards is asked for from its lowest missing index, completes from the retransmission and is delivered in order with no loss, counting only its own transmission as received and expected; a NACK left unanswered is sent once more, then the frame is lost; a frame never seen is asked for whole and delivered in order; a retransmitted shard for a frame no NACK asked for is ignored; a frame that lacks more shards than could come back within NACK_WAIT_MAX is lost rather than asked for, and its loss loses at once the older frame a NACK waits on (`a_loss_ends_the_wait_for_an_older_nacked_frame`); a timer pass that loses a frame sends no NACK for it (`a_pass_sends_no_nack_for_a_frame_it_then_loses`), and a frame older than a loss is not asked for (`a_frame_older_than_a_loss_is_not_asked_for`); a key frame completed from copies discards the frames its discarded_before names; copies count toward the 8 MiB (`copies_count_toward_the_memory_bound`); a frame completed by a copy gives no delay sample and credits the originals that come after the copies; a whole-frame NACK's wait counts the newest frame's k;
- `the_host_answers_a_nack_from_what_it_holds_and_no_more`: the host sends the indices asked for, the k data shards for a whole-frame NACK, never more than k + m shards of a frame however often it is asked, each under a new and increasing packet number, and nothing for a frame it no longer holds;
- `a_frame_lost_past_its_parity_recovers_by_nack_without_a_key_frame`: six consecutive shards of one frame black-holed: no loss event, no RECOVER and no key frame; every frame is delivered, in order, the late one within 20 ms;
- `a_nack_from_a_source_not_validated_is_not_answered`, and `an_ignored_recover_drops_the_copies_it_makes_useless`: a RECOVER that rule 1 ignores still drops the copies queued for the frames up to the one it names, and not those after it;
- the fuzz cases send random NACKs to the host and VIDEO_RETX to the viewer, and drive reassembly with retransmitted shards and with round trips of none, 1 ms and 40 ms; every few thousand steps a flood fills up to four large frames past the newest id, in their own shards or in copies a timer asked for, and the bytes reassembly holds are checked against the 8 MiB after each; and the first frame delivered after a loss, or after a key frame was asked for, must be a key frame.

The black holes that stand for a path losing video take VIDEO_RETX as well as VIDEO (`carries_video`), and the viewer's test drop hooks apply to both. A NACK now repairs a short black hole without a key frame, so the tests that need such a loss to reach RECOVER (`idr_only_loss_fails_with_no_video_at_key_wait_timeout`, `the_key_frame_for_a_lost_key_frame_uses_the_constrained_qp_cap` and the key-frame wait hold tests) go on losing every copy after the hole lifts (`is_retransmission`). `tail_loss_found_by_probe_ping` takes the tail as found at the first NACK, within the bound that held for the RECOVER before, and the RECOVER follows the two NACK rounds, within twice the wait §7.6 computes from the link's round trip, the shards the frame lacks and the longest gap the host left between two shards of one frame.

The NACK sweep (`nack_sweep`, ignored by default: `cargo test --locked --release -p rdx-direct-media nack_sweep -- --ignored --nocapture`) runs a `quality` session with the busy workload for 30 s over each case towards the viewer, with a clean uplink, its attempts following the retry ladder, and measures from 2 s after it first presented: RECOVER datagrams, key frames admitted, bytes sent, frames admitted, those never delivered (lost, or dropped while waiting for a key frame), the longest time without a delivery and the admission → delivery latency, over 5 seeds. Before is `main` at 199453da with the sweep alone, after is with NACK as amended by the NACK review; each cell is before → after, one value where they are equal.

| case | RECOVERs | key frames | MB | frames | undelivered | longest gap ms | p50/p90/p99 ms | NACKs (shards resent), after |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| clean | 0 | 0 | 1074.4 | 16775 | 0 | 22 | 0.6/0.9/1.9 | 0 (0) |
| loss1 | 0 | 0 | 711.1 | 16775 | 0 | 22 | 0.3/0.4/2.0 | 0 (0) |
| loss5 | 0 | 0 | 751.5 → 807.9 | 16769 | 0 | 22 | 0.3/0.4 → 0.5/2.2 | 0 (0) |
| bursty3 | 318 → 0 | 176 → 0 | 233.0 → 808.8 | 10029 → 16774 | 245 → 0 | 125 → 26 | 0.0/0.2/6.8 → 0.3/0.5/4.7 | 110 (477) |
| jitter30 | 0 | 0 | 899.4 | 16085 | 0 | 127 | 36.8/47.3/55.0 | 0 (0) |
| rate8 | 0 | 19 → 20 | 114.5 → 115.4 | 11414 → 11555 | 0 | 339 → 371 | 22.2/38.7/99.9 → 22.3/37.7/98.4 | 0 (0) |
| relay | 0 | 14 | 106.8 → 105.5 | 11712 → 11688 | 0 | 517 → 518 | 78.0/95.6/197.4 → 79.9/96.3/186.2 | 0 (0) |

- `bursty3` is where NACK acts: no RECOVER and no key frame instead of 318 and 176, every frame delivered, and the longest gap a fifth. Its bytes rise because the bitrate rule no longer cuts at each loss (§7.7): the case now sends what `loss5` does.
- `loss5`: seeds 1000 and 1001 are the same to the byte. Seeds 1002-1004 each lost one frame before the window and so ran the window at a lower bitrate; with NACK that frame came back (one NACK each), and they send what seeds 1000 and 1001 do.
- `rate8` and `relay`: no frame was lost in their windows before or after, and none of their key frames was forced by the host (no RECOVER, no other forced key frame), so no NACK could save one. With the first NACK build both were unchanged to the byte. What moved them is the NACK review's rule 2 (§7.6), which now leaves a frame to rules 1 and 4 when the tests that cost nothing allow a NACK, also when its answer would not fit NACK_WAIT_MAX: such a frame, before the window, is lost a little later than rule 2 would have lost it, and the sessions take another course from there. With rule 2 deciding by the full test instead, every case of the sweep was the first NACK build's to the byte. Before the two rules of §7.6 that a loss ends the wait for older NACKed frames and that a frame is asked for only when its answer can come within NACK_WAIT_MAX, every first attempt of the simulator's `rate8` and `relay` quality sessions ended `loss_storm`: on `rate8` the start's key frame, lacking 578 shards, was asked for while the frames behind it lost their tails and piled up behind it.
- No case sent a RECOVER after NACK, so the backstop (§7.6 rule 3) lost no frame in a window and keeps losing directly.

Frame pacing (2026-10-19, §7.3: a cut taken back on a quiet path), simulator only: `transport_sweep` and `nack_sweep` with their fixed seeds, before (`perf/stream-stack` at 1f8c1fe7), with the take-back as first put up for review (8932a5f4), and now (a cut of a pace a take-back reached drops the paces kept up with from it up; a loss event or a lost shard, however sparse its window, ends the taking back). Every row not listed printed the same values in all three, and no attempt ended or failed in any. Means over the 5 seeds, cuts summed:

| Sweep, case | Before | 8932a5f4 | Now |
| --- | --- | --- | --- |
| transport, awdl 1400 text | cuts 4, pace mean 373.8 Mbps, pace at the end 388.2 Mbps | cuts 8, 372.6 Mbps, 375.0 Mbps | as 8932a5f4 |
| NACK, jitter30 | frames 16085, MB 899.4, p50/p90/p99 36.8/47.3/55.0 ms, longest gap 127 ms | 16572, 972.1, 34.3/41.1/48.9 ms, 133 ms | 16528, 955.6, 34.6/43.1/49.4 ms, 133 ms |

- `awdl` text at 1400 bytes: p50 20.1 ms and p90 69.8 ms with no loss event in all three. The up-probe raises the pace to 468.8 Mbps on the 350 Mbps radio link and a run cuts it to about 313; the take-back returns it at once to 375 Mbps, the highest pace its small frames had kept up with, and the up-probe raises it to 468.8 Mbps a window sooner than from 313, where a run cuts it again: 1-3 cuts per seed instead of 0-1. No run cut a pace a take-back had set, so dropping the kept-up paces changed nothing here (a trace of the pacer showed this; the text of 8932a5f4 said the pace was taken back to 468.8).
- `jitter30`: against before, the longest gap is better in 4 of 5 seeds (58, 107, 127 and 71 ms; now 36, 41, 56 and 54) and worse in one (seed 1002, 81 → 133 ms). Dropping the kept-up paces when a run cuts a pace a take-back set gave back 2 ms of the p90 gain (41.1 → 43.1 ms): on this path runs cut paces the take-back had set, and the take-back set them again. The loss rules changed nothing in either sweep.
- `rate8`, `relay`, `bneck100` and the lossy and bursty cases printed the same in all three.
- Seeds 1-40 (`RDX_DM_SEED`), 8932a5f4 and now alike: `admission_holds_at_most_two_unsent_frames_and_never_requests_key_frames`, `bottleneck_100mbps_still_detected`, `a_quiet_path_takes_a_cut_back_once_it_is_fast_again`, `a_path_that_slows_for_good_keeps_the_pace_near_it` and `the_session_clocked_ratestep_keeps_video_through_the_slow_window_in_both_modes` pass in 40 of 40; `auto_steps_down_within_five_seconds_and_is_back_at_the_fit_within_a_minute` in 39 (seed 34 fails `closed_by_peer` at 1f8c1fe7 too).
- A first form of the rule (any sample that did not spoil, on a quiet path, up to the pace the cut lowered) raised `bneck100` busy's mean pace from 104 to 151 Mbps with more cuts, and failed two simulator tests (§7.3). A second rule, which judged a bottleneck run whose samples disagree by the median of the recent bottleneck readings, was reverted: with it the auto `quality` session over `ratestep` (deep queue) closed its attempt in 10 of 40 random seeds against none without it.

### 16.5 Component measurements

| Package | Measurement |
| --- | --- |
| P1 | `dm_loopback_bench`: synthetic frames of 5 KB, 60 KB, 400 KB and 1 MB at 60 and 120 fps over real UDP loopback with each impairment profile, and through a 30 Mbps rate limit. Reports submit → complete p50, p90 and p99, loss events, key-frame requests, pacing spread against the target, AEAD and FEC cost per packet, and CPU per thread. A timer bench reports the receive and send threads' wake jitter against their deadlines on macOS and Windows, which must be under 1 ms at p90. Round 6: `--targets` picks loopback, IPv6 loopback, the machine's own private IPv4 address (1400-byte datagrams) or its own global IPv6 address (1200), never printing the address, and each row reports the host's mean send call on the listener and on the connected socket |
| P2 | encode time, full-change frame size and settled still-screen PSNR at 1280x828, 1920x1240, 2560x1654 and 3456x2234 for low-latency and default rate control, BGRA input, at max_qp 36 and 44; colour patches (black, white, red, green, blue, mid-grey) decoded through VideoToolbox within ±2 code values of the source; comparison with `video_quality_probe` from the build Mac's webrtc output directory when present; a frame directory (§13.8) of a text-and-motion workload; `direct_encoder_probe flip`: the latency bench's full-screen text flip (responder code page and its inverse) after idle at 1188x768 and 1920x1240, change size, first-slice QP, and PSNR at each §8.3 refresh tick (the full-change figure above, 46 kB at 1188x768, understates this flip, 733 kB, more than tenfold) |
| P3 | the presenter harness in Direct media mode replaying P2's frame directory (or the harness's `--dump` frames) through `dm_replay send` on loopback: replay send → complete → decoded → presented → glass on the build Mac's variable-refresh display and, when the harness runs there, a fixed-refresh display; CPU; the same numbers as the tee spike's table |
| P4 | a host pipeline bench: synthetic IOSurface BGRA text changes → Direct encoder → host controller → UDP loopback → an in-process viewer endpoint; capture → complete p50 and p90; pause, resume and fallback action sequences with timings; the same text flip every 1 s with the session's own refreshes, with frame size, pace, bitrate and QP cap |
| P5 | node tests with fake timers: attempt start conditions, budgets, retry schedule, fallback hold and opacity, lane-switch fence and replay ordering against a fake host `Controller` |
| P6 | fixture tests for the Direct media summary, glass headline, stage splits, fallback timing and cross-path comparison |
| P7 | a native Windows harness (session 1) replaying a frame directory through `dm_replay send` on loopback: receive → decoded → presented from DXGI statistics; Electron smoke test loading the addon over a BrowserWindow |
| P8 | a Windows encoder probe (session 1): Desktop Duplication → MF encode time, frame sizes, decode check through the MF decoder; host controller wiring tests |

Round-6 `dm_loopback_bench` on the build Mac, r6-base against round 6, `direct` profile, one host and viewer pair per row, 10 s per row at a forced pace (the class's PACE_MAX from the start, a scratch change applied identically to both builds and not committed) and 20 s with the adaptive pace; load average 1.7-5.9 during the runs. Submit → complete p50/p90/p99 in ms, the host's mean send call in µs (base: `sendto` on its one socket; round 6: `send()` on the connected socket), and the send thread's CPU in % of a core:

| Target, datagram | Frame, fps | Pace | Base | Round 6 | Send call | Send CPU |
| --- | --- | --- | --- | --- | --- | --- |
| `lan4`, 1400 | 645 KB, 10 | forced 900 | 13.8/18.9/30.2 | 8.1/8.7/9.4 | 25.4 → 11.3 | 15.3 → 8.6 |
| `lan4`, 1400 | 645 KB, 30 | forced 900 | 10.9/13.0/15.3 | 8.0/8.5/9.7 | 18.5 → 10.8 | 35.0 → 25.1 |
| `lan4`, 1400 | 474 KB, 30 | forced 900 | 10.3/12.0/15.2 | 6.2/6.8/8.7 | 23.6 → 11.6 | 32.6 → 19.5 |
| `lan4`, 1400 | 645 KB, 10 | adaptive | 15.6/24.9/33.4 | 9.4/14.7/18.2 | 28.9 → 12.3 | 17.8 → 10.7 |
| `lan4`, 1400 | 645 KB, 30 | adaptive | 11.3/17.8/20.6 | 9.1/14.6/18.5 | 15.7 → 10.1 | 35.0 → 28.3 |
| `lan4`, 1400 | 474 KB, 30 | adaptive | 10.6/13.2/16.6 | 6.6/11.3/13.3 | 22.3 → 11.4 | 33.1 → 22.8 |
| `global6`, 1200 | 645 KB, 10 | forced 400 | 17.4/19.3/23.0 | 13.8/14.1/14.6 | 25.5 → 13.7 | 18.5 → 14.6 |
| `global6`, 1200 | 645 KB, 30 | forced 400 | 13.2/13.3/13.7 | 13.2/13.2/13.7 | 6.9 → 4.6 | 36.0 → 31.3 |
| `global6`, 1200 | 474 KB, 30 | forced 400 | 10.4/12.5/16.5 | 10.1/10.6/12.6 | 18.2 → 13.8 | 35.0 → 32.0 |
| `global6`, 1200 | 474 KB, 30 | adaptive | 10.6/13.0/17.5 | 10.3/12.9/13.0 | 17.6 → 12.9 | 34.7 → 31.5 |

No row had a loss event, and every adaptive row ended at the class's PACE_MAX in both builds: loopback has no bottleneck, so the up-probe's effect shows in the simulator (§16.4), not here. At 1200 bytes a 645 KB frame needs 12.9 ms on the wire at 400 Mbps whatever the send cost, so the 30 fps rows there are pace-limited in both builds. The 474 KB rows at 60 fps (227 Mbps) are held by the 200 Mbps average-rate cap (§6.5) in both builds: about 33/40/41 ms, with 134-278 captures skipped at the gate. These targets reach the machine's own address over loopback, where `sendto` costs less than towards the viewer on the wired interface (§5.3), so the gain on the real path is larger than here.

### 16.6 End to end (Measure phase)

With development builds installed on both Macs:

- `scripts/latency_suite.py` on LAN and Tailscale with Direct media on and off (`RDXDirectMedia`), window size fixed, alternating runs; judged by §1.3 (wired LAN absolute and relative targets; the owner's Wi-Fi host relative target only).
- Fallback timing per §12.4 with the viewer faults `drop_all`, `drop_ratio` (40 %), `size_ceiling` (1000 bytes) and `decode_error`, and the host faults `encoder_fail` and `encoder_stall` (§8.7, §13.5), each reported as detection and recovery (§11.5).
- The text-quality workload (`docs/text-quality-workload.md`) through both paths.
- The Windows viewer against the macOS host, and the macOS viewer against a Windows host (which needs the UDP firewall rule, §15).

## 17. Constants and timers

| Name | Value | § |
| --- | --- | --- |
| DIRECT_MEDIA_ATTRIBUTE | `a=x-rdx-direct-media:1` | 3.1 |
| KIND_DM_OFFER, KIND_DM_STATE | 0x42, 0x43 | 3.2 |
| KIND_DM_ANSWER, KIND_DM_HOST_STATE | 0x85, 0x86 | 3.2 |
| DM_VERSION; DM prefix; DM message lengths | 1; 12 bytes; 72, 16, 56, 20 (accepted range 12-128) | 3.2 |
| UDP port | 49379 (`rdx_control::PUBLIC_PORT`); ephemeral fallback on macOS and Linux only | 3.9 |
| Host offer budget | 2 s apart; bucket 8, refill 1 per 60 s | 3.9 |
| DATAGRAM_LAN, DATAGRAM_DEFAULT | 1400, 1200 bytes | 3.8 |
| Header, tag, shard header, prefix | 12, 16, 20, 24 bytes | 5 |
| Shard size | datagram_size − 48 (1352, 1152) | 5.9 |
| Access unit maximum | 4 MiB | 5.10 |
| k maximum, m range, k + m maximum | 3072; 2-1024; 4096 | 5.9 |
| Replay window | 4096 packets | 4.5 |
| SEND_ERROR_FAIL; send retry wait; overflow pace cut | 200 ms; 0.5 ms; × 0.8 on 3 in 100 ms | 5.16 |
| HELLO_INTERVAL, HELLO attempts | 50 ms, 10 | 6.1 |
| HANDSHAKE_TIMEOUT (viewer) | 600 ms after the first HELLO | 6.1 |
| PING_BURST, PING_BURST_INTERVAL | 5, 10 ms | 6.1 |
| RTT_GATE | max(50 ms, 1.5 × ice_rtt), from the minimum of the CHALLENGE and burst samples; decided at the fifth burst PONG or 100 ms; none in version 2 | 6.1 |
| ANSWER_TIMEOUT (viewer) | 3 s | 12.1 |
| HOST_HELLO_WAIT | 5 s | 6.2 |
| CHALLENGE limits | 20 ms per source, 20 per attempt, tokens valid 1 s, last 4 kept; after validation 50 ms and 10 per minute | 6.2, 6.3 |
| PING_INTERVAL | 100 ms | 6.4 |
| Clock window | 2 s | 11.1 |
| VIEWER_SILENCE_FAIL | 600 ms without a full-size packet | 6.4 |
| HOST_CONSENT_PAUSE, HOST_CONSENT_FAIL | 250 ms, 750 ms | 6.4 |
| FEEDBACK_SILENCE_FAIL | 1000 ms | 6.4 |
| PONG limits | ≤ 50 per second; PONG and HOST_ACK bytes ≤ bytes received in the second up to and including the packet answered | 6.4 |
| NO_VIDEO_TIMEOUT | 1500 ms after validation, for the first complete KEY frame | 12.1 |
| KEY_WAIT_TIMEOUT | 700 ms; while a key frame above the lost id is still arriving, up to REASSEMBLY_AGE (2.5 s); both count the wait's running time, a key-wait hold's left out | 7.6 |
| FRAME_SILENCE_FAIL | 2500 ms while presenting | 12.1 |
| REORDER_GRACE | 2 ms | 7.6 |
| SILENCE (tail-loss probe) | max(SILENCE_MIN 20 ms, 4 × inter-shard gap EWMA); one tail-loss PING per silence, never a loss by itself | 7.6 |
| TAIL_PROBE_BACKSTOP | 200 ms without a shard of the frame | 7.6 |
| NACK_ROUNDS, NACK_FRAMES | 2 NACKs per frame; 4 frames asked for at once | 7.6 |
| NACK wait | clamp(2 × srtt + asked shards × shard gap + NACK_MARGIN 2 ms, NACK_WAIT_MIN 3 ms, NACK_WAIT_MAX 150 ms) | 7.6 |
| NACK_RETAIN, NACK_RETAIN_FRAMES, NACK_RETAIN_BYTES | 500 ms, 64 frames, 8 MiB held by the host; at least TAIL_PROBE_BACKSTOP + NACK_ROUNDS × NACK_WAIT_MAX | 6.5, 7.6 |
| Tail-loss PINGs | PROBE_PING_SPACING 5 ms after any PING; bucket of 3 refilled at 30 per second; never delay the periodic PING | 7.6 |
| Speculative-loss hold-off after reordering | 5 s | 7.6 |
| Reassembly limits | 8–24 frames (RTT/jitter/cadence-adaptive), 8 MiB, REASSEMBLY_AGE = FRAME_SILENCE_FAIL (2500 ms; 500 ms until issue #169) | 7.5 |
| Retirement | completed frames 2 ms after a newer frame's first shard, or RETIRE_AFTER_COMPLETE 100 ms after completion; lost frames counted at the loss and retired LOST_RETIRE_AFTER 100 ms later, crediting late shards | 7.5, 7.2 |
| FEEDBACK_MIN_INTERVAL | 4 ms | 5.11 |
| RECOVER | 2 copies about 1 ms apart; resent every clamp(3 × srtt + 2 × frame interval, 50, 200) ms | 5.12, 7.6 |
| RECOVER-driven key frames | ≤ 10 per second | 7.6 |
| Loss storm | 250 ms windows of ≥ 8 frames: ≥ 30 % in one, or ≥ 15 % in two consecutive | 7.8 |
| Decode failures | 3 consecutive; DECODE_STALL 500 ms | 9.2 |
| Decode backlog | DECODE_BACKLOG_WAIT 100 ms for the oldest waiting job, or more than DECODE_BACKLOG_MAX_JOBS 16 waiting | 9.2 |
| FEC ratio | table in §7.2; windows of 200 ms over 10 s; KEY frames r ≥ 0.30 | 7.2 |
| PACE_START, PACE_MIN, PACE_MAX | 300 Mbps; 20 Mbps; 900 Mbps (1400) or 400 Mbps (1200) | 7.3 |
| Burst | 16 shards, ≤ 64 KB | 7.3 |
| Pacing control | bottleneck samples at ratio > 1.30 and receive − send spread ≥ BOTTLENECK_EXCESS_MIN 2 ms, × 3 consecutive → 0.9 × median capacity, raising only when all three are within BOTTLENECK_AGREEMENT 1.25 × of the median and by at most BOTTLENECK_RAISE_MAX 1.25 ×; up-probe × 1.25 per window of ≥ 2 s with ≥ 5 counted samples (n > 16), none at ratio > 1.10 with an excess ≥ PROBE_EXCESS_MIN 400 µs (round 6) or the path's jitter when larger (issue #169); a sample judged by the share of the shards sent in its spread that arrived when it lost ≥ JUDGED_LOSS_MIN 16 of them and ≥ 1 in JUDGED_LOSS_SHARE_IN 10, send times kept SENT_KEPT_FOR 3.5 s plus two round trips, at most SENT_SHARDS_KEPT 2^18 (issue #200); a cut taken back on a quiet path (nothing lost in QUIET_LOSS_FREE 10 s, no shard counted lost however sparse its window, newest owd within QD_LOW 3 ms of its minimum, a delay sample no older than QUIET_DELAY_AGE 1 s) by RECOVERY_STEP 1.25 × per counted sample of a frame sent at the pace that kept up with it (ratio ≤ 1.10), up to the pace the cut lowered and no higher than the highest pace kept up with in KEPT_UP_HISTORY 30 s; a loss event, a lost shard or an overflow cut ends it, and a cut of a pace a take-back set drops the paces kept up with from that pace up | 7.3 |
| LEARNED_KEPT | 30 s | 7.3, 7.7 |
| QUALITY_CLOSE_WAIT | 250 ms | 7.3 |
| CONSTRAINED_BELOW_PACE | 150 Mbps: a bottleneck cut constrains the path only below it | 7.3, 7.7 |
| STALL_EXCESS_MIN, STALL_JITTER_SPREAD | 3 ms: arrival gaps beyond their send gaps by more are trimmed from sample_recv_spread_us when longer than the rest of the frame's arrival, or when the rest is less than 3 times the longest of those left | 5.11 |
| Host average cap | 200 Mbps, 20 Mbit bucket | 6.5 |
| Host frame admission | at most 1 unsent frame to start an encode; hard cap 2 unsent, 8 MiB | 7.4 |
| Viewer send cap | 2000 packets/s, 200-packet bucket | 6.5 |
| Bitrate | start 25 (half a raised ceiling on a 1400-byte path), floor 4, ceiling 50 Mbps, raised by a request up to 1000 (1400) or 200 (1200), and never above the codec's encoder (200 for H.264, HEVC, AV1); a priority's share of what the path carries held to 50, or of the ask within it when one is asked; × 0.85 at most every 150 ms; × 1.08 at most every 500 ms; QD_HIGH 8 ms, QD_LOW 3 ms, scaled by the 10 s jitter; windows 300 ms, 500 ms, 10 s | 7.7 |
| QP cap | MAX_QP 36; MAX_QP_CONSTRAINED 44 below 8 Mbps, within 10 s of a bottleneck cut below 150 Mbps or of an overflow cut | 7.7, 8.1 |
| Encoder | frame-rate hint = sampling rate ≤ 240 within level 6.2; refresh +100 ms then every 200 ms until 5 s; HEARTBEAT_INTERVAL 1 s while presenting; ENCODER_STALL 500 ms | 8.1, 8.3, 8.7 |
| Capture queue depth | 4 with a pixel callback | 8.2 |
| FALLBACK_HOLD_MAX | 1 s | 9.3 |
| GLASS_ON_GRID_TOLERANCE | 20 µs; grid period the display's nominal refresh period, phase the median of the last 16 display-link timestamps | 11.6 |
| RESUME_BUDGET | 300 ms | 12.4 |
| Viewer offer budgets | per window: 5 s apart, bucket 4, refill 1 per 60 s; per process: bucket 8, refill 1 per 7.5 s; one presenter per document | 6.5 |
| Viewer retries | 5 s, 30 s, 120 s, then 300 s; reset by an attempt that presented ≥ 60 s | 12.3 |
| Input lane | 16 outstanding, 64 queued; retransmit clamp(max(srtt + 4 × rtt_var, 1.5 × srtt), 3 ms, 500 ms) doubling to 500 ms; INPUT_LANE_FAIL 3000 ms (1000 ms in v1 docs) from the later of the last progress and the item becoming outstanding on an empty lane; pointer every 2 ms, repeats at +4 and +16 ms; HOST_ACK ≤ 1 per ms; dm mailbox limit 24; INPUT_REARM_DELAY 5 s, ≤ 3 re-arms per attempt | 10 |
| Lane fence | FENCE_QUEUE_MAX 32 events; FENCE_WAIT_MAX 500 ms | 10.2 |
| CLOSE | 3 copies, 10 ms apart | 5.15 |

## 18. Packages and file ownership

The table maps the parts of Direct to the files that implement them, under the names of the work packages P1 to P8 that the rest of this document cites. It is a map, not an ownership rule: any change may touch any of these files.

| Package | Files | Depends on |
| --- | --- | --- |
| P1 core | `crates/rdx-direct-media/**`; workspace `Cargo.toml` members; `Cargo.lock` additions for the crate | - |
| P2 macOS host encoder | `crates/rdx-host/native/direct_encoder.{h,m}`, new `crates/rdx-host/native/direct_encoder_*` helpers and native tests, `crates/rdx-host/native/desktop_capture.{h,m}`, `crates/rdx-host/src/direct_encoder.rs`, `crates/rdx-host/src/lib.rs`, `crates/rdx-host/build.rs`, `crates/rdx-host/examples/direct_encoder_probe.rs` | - |
| P3 macOS viewer native | `viewer/native/macos-presenter.mm`, `native/presenter/src/decoder-state.h`, `native/presenter/src/h264-parse.h`, `viewer/native/h264-parse-test.cc`, `viewer/native/test-h264-parse.mjs`, new `viewer/native/*direct*` files, `viewer/native/presenter-harness/**`, `viewer/build-macos-presenter.mjs`, `scripts/package_macos_viewer.mjs` and its test, `scripts/beta/build.py`, `docs/native-presenter.md` | P1 |
| P4 macOS host integration | `crates/rdx-host/src/development_session.rs`, `crates/rdx-host/src/direct_media.rs`, `crates/rdx-host/src/main.rs`, `crates/rdx-host/native/video_session.{h,m}`, `crates/rdx-host/Cargo.toml`, `crates/rdx-host/examples/dm_host_bench.rs`, `crates/rdx-media/src/viewer_features.rs`, `crates/rdx-media/src/video_sender.rs`, `Cargo.lock` edge for rdx-host, `docs/macos-host.md`, `docs/video-path.md` | P1, P2 |
| P5 viewer integration | `viewer/src/direct-media.ts`, `viewer/src/direct-media-wire.ts`, `viewer/src/renderer.ts`, `viewer/src/input-controller.ts`, `viewer/src/native-presenter.ts`, `viewer/src/native-presenter-view.ts`, `viewer/src/native-presenter-host.ts`, `viewer/src/desktop-window.ts`, `viewer/src/preload.ts`, `viewer/src/protocol.ts`, their tests, new `viewer/direct-media*.test.mjs`, `viewer/package.json` (test list), `docs/input-control.md` | - |
| P6 bench and telemetry | `viewer/src/latency-probe.ts`, `viewer/src/latency-probe-runner.ts`, `viewer/src/latency-probe-journal.ts`, new `viewer/src/direct-media-timing.ts`, their existing test files, `scripts/latency_bench.py`, `scripts/latency_compare.py`, `scripts/latency_suite.py`, their tests and fixtures, `docs/latency.md` | P5 |
| P7 Windows viewer | `viewer/native/windows-presenter.cc` and new `viewer/native/windows-*` files, `viewer/native/windows-harness/**`, `viewer/build-windows-presenter.mjs`, `viewer/build.mjs`, `scripts/package_windows_viewer.mjs` and its test, `scripts/windows/build_dev.ps1`, `scripts/windows/build_client_dev.ps1`, `docs/windows-viewer-preview.md` | P1 |
| P8 Windows host | `crates/rdx-win-desktop/**`, `crates/rdx-host/src/windows_owned.rs`, `crates/rdx-host/src/windows_capture.rs`, `crates/rdx-host/src/windows_session.rs`, `crates/rdx/src/windows_firewall.rs`, `docs/windows-host-preview.md` | P1, P2, P4 |

Cross-package seams, all defined above: the host API, `FrameSink::ready` and the admission wake (§13.1) between P1, P4 and P8; the encoder header with its admission gate, kick, stall status and QP cap (§13.3) between P2 and P4; the viewer C ABI (§13.2) between P1, P3 and P7; the addon API, event delivery and fault options (§13.5) between P3, P7 and P5; the port messages and budgets (§13.6) inside P5; the probe hooks (§13.7) between P5 and P6; `VideoControl::local_candidate` and `host_candidate_address` (§13.1, §13.4) between P4, P1 and P8.

## 19. Version 2: a session without a WebRTC peer

Everything above describes Direct version 1: an attempt beside a WebRTC peer, whose DM messages travel on the peer's data channel and whose address comes from ICE. Version 2 is Direct for a session that was admitted with the transport `direct` ([Tailscale signaling and admission](session-signaling.md#session-protocol-4)). There is no WebRTC peer and no ICE: the DM messages travel as `direct` signals of the admitted session, the host offers its own addresses, and the viewer probes them. This section says what differs. Where it is silent, version 2 is version 1: the packet types, packet protection, FEC, pacing, loss recovery, decode and present, and the constants of §17.

Evidence. Version 2 is verified by the `rdx-direct-media` unit, simulator and loopback tests, the key-schedule vector (`crates/rdx-direct-media/tests/fixtures/key_schedule_v2.hex`, computed outside the crate), and the host's and the viewer core's tests with stand-ins for the other end, all on the build Mac. It has also run between two Macs: over the tailnet address, and in one 15-second session over the host's routed wired address (`FEATURES.md`, "RDX Direct version 2"). Not run on hardware: an on-link LAN address, the viewer's upgrade to a cheaper address during a session, a failing input lane, and input from a person at the window.

### 19.1 One version per endpoint

A controller or an endpoint is made for exactly one Direct version (`DmVersion`, `HostController::new_for`, `ViewerEndpoint::new_for`) and keeps it for as long as it lives. It answers the other version `unsupported`, so a session cannot be moved from one to the other. The C ABI makes version 1 endpoints only and is unchanged (`RDX_DM_ABI_VERSION` 1); a call that belongs to version 2 on a version 1 endpoint is INVALID_STATE, and `take_grant` returns none.

Version 2 marks itself twice: `dm_version` 2 in every DM message (§3.2) and `vflags` 0x80 in every UDP packet (§5.1). A packet key holds its version's `vflags`, so a packet marked for the other version stops at the header checks (§5.4 step 2). DM_OFFER and DM_ANSWER keep their version 1 layouts and lengths.

### 19.2 Keys

The keys of an attempt are bound to the admitted connection and to the address list the host sent:

```
transcript = SHA-256("rdx-direct-media/2 transcript" || binding (32 bytes) || DM_PATHS || DM_OFFER (72) || DM_ANSWER (56))
prk        = HKDF-Extract(salt = transcript, ikm = shared)
key_v2h, key_h2v, iv_v2h, iv_h2v = HKDF-Expand(prk, "rdx-direct-media/2 key v2h" ... "iv h2v")
```

The `binding` is 32 opaque bytes from the admitted session, made as `docs/session-signaling.md` ("The binding") says; this crate does not look into them. The viewer gives them with `offer_standalone`, the host once with `HostController::set_binding`. `DM_PATHS` is the list exactly as it was sent and received. A host without a binding answers every offer `unsupported`, a host that has sent no list or has no address of it to listen on answers `bind_failed`, and a viewer whose answer finds no list fails the attempt with `invalid_answer`. An end that holds another connection's binding, or another list, derives other keys, and the attempt fails its handshake. No label of one version is a label of the other.

A version 2 DM_OFFER names no target: `target_family` and `target_ip` are zero (a version 2 offer that names one is malformed, because a viewer never chooses the address a version 2 host binds or answers on), and `max_datagram` (1200 or 1400) is the cap of the attempt. Version 2 has no RTT gate (§6.1 step 3): there is no ICE round trip to compare with.

### 19.3 DM_PATHS (kind 0x87)

The host sends its addresses to the viewer as DM_PATHS, a `direct` signal from the host. The layout:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 12 | prefix (§3.2): kind 0x87, `dm_version` 2, byte 7 zero, offer_id zero (a list belongs to the session, not to an attempt) |
| 12 | 1 | count, 1 to 6 |
| 13 | 1 | reserved, 0 |
| 14 | 19 × count | entries, ascending by cost |

An entry is the family (4 or 6), the class code, the cost and the 16-byte address as `target_ip` of §3.3. The class and its cost: wired 1 and 0, Wi-Fi 2 and 10, Tailscale 3 and 50, other 4 and 50 (the cost is the media library's network monitor ranking, and an entry whose cost is not its class's is malformed). Both ends hold a list to one set of rules (`decode_paths`): one to six entries, ascending by cost, no address twice; a tailnet address is class Tailscale and nothing else is; every other class holds a private IPv4 or a unique-local IPv6 address; no list names a global, loopback, link-local, multicast or unspecified address. A full list is exactly the longest DM message (128 bytes).

What the host offers (`rdx-host`, `direct_paths.rs`): its private and unique-local addresses on wired and Wi-Fi interfaces and its tailnet addresses, cheapest class first, IPv4 before IPv6 within a class, each once. An address in Tailscale's ranges is offered as a tailnet address only when the local Tailscale gave it to this host as its own and it sits on no Ethernet or Wi-Fi port. The host takes the six cheapest, **and always keeps one entry of the path the session was admitted over**: a host with six cheaper LAN addresses would otherwise offer a session that came over Tailscale no address it can reach, so that entry takes the place of the costliest of the six. This is a departure from the design, which keeps the six cheapest. The route setting of [Keeping media inside Tailscale](cli.md#keeping-media-inside-tailscale) takes the non-tailnet entries away before the six are taken, for a session admitted over Tailscale only.

The controller sends the first list at once (it is the session's first `direct` message) and a changed one no sooner than 5 s after the last; setting the list that was sent last sends nothing. A list outside the rules is refused and changes nothing. An address the new list withdraws is withdrawn by the call that sets it, however long the list then waits to go out: the listener on it closes, an attempt whose own address it is stops with `superseded`, and no later offer binds it. An address the list adds gets its listener when the list has gone out. A host that sends no list answers every offer `bind_failed`.

### 19.4 Listeners and the host's budget

An accepted offer binds one UDP listener per address of the newest sent list that is still assigned to an interface that is up, all on one port (49379, else an ephemeral one where the host allows the fallback, §3.9), and the controller never binds or answers on any other address; that is what keeps a viewer from naming one. A datagram is answered from the listener it reached. The socket rules of §5.3 hold per listener (a macOS host connects a socket to the validated source on the same exact address and port). When the host sends a newer list during an attempt, the listeners on withdrawn addresses close and an added address whose port something else holds gets none, which costs an upgrade and nothing else.

A version 2 session retries on a schedule that starts at 150 ms, so its offer budget (§3.9 check 3, §6.5) is 100 ms apart with a token bucket of 12 refilled at 1 per 5 s. The host's stats name the class of the address of the newest validated attempt (`path_class`, 0 for none and for version 1) and count the attempts that the viewer ended with `superseded` to move to a cheaper address (`upgrades`).

### 19.5 The viewer: eligibility, probing, choice and upgrade

The viewer's core decides, for each entry of a list, the local address it would send from and whether a router stands between, or none (`ViewerEndpoint::paths_via` takes one `Option<Via>` per entry, in the list's order; `paths` is the same call with no entry routed). The on-link rule (`rdx-viewer-core`, `onlink.rs`): a tailnet entry is used; the entry that is the address the signaling connection is connected to is used without the check, because the session was admitted over exactly that route; every other entry is used only when its address lies in the prefix of an interface of this computer that is up and no tunnel, and the system would send to it from an address of that same interface. Without the rule a viewer away from the host's network that accepts a subnet route to it would reach the host's LAN address through the tunnel and prefer that worse path for its lower cost. With the viewer's own route setting on, a session admitted over Tailscale uses tailnet entries only. The endpoint then sends to no address outside the newest list and to no skipped entry; a probe socket that would send from another local address than the one given counts as skipped.

**Routed private addresses** (owner decision, 2026-10-08). Two machines on two subnets of one site reach each other through the site's router, and the on-link rule alone left such a viewer on the tailnet address. So a session admitted over Tailscale also tries an entry that is not on-link, called *routed*, when all of this holds:

1. Its address is private-use: IPv4 of RFC 1918 (10/8, 172.16/12, 192.168/16) or unique-local IPv6 (RFC 4193) outside Tailscale's /48. Not the carrier-grade range 100.64/10, not a link-local address, not loopback, multicast or unspecified, and not a public address.
2. The entry's class is wired or Wi-Fi, and the system's routing table sends its address through a network card: `PlatformServices::route_interface` names an interface, and that interface is the one and only interface that holds the local address a UDP socket connected to the entry would have, is up, is no tunnel by the shell's mark, and is one the platform calls Ethernet or Wi-Fi (`InterfaceClass::Wired` or `Wifi` of `PlatformServices::local_interfaces`). The route's interface is asked for because the local address does not show it: a tunnel that carries IPv6 and holds only an IPv4 address (or the reverse) leaves a socket the card's address while its datagrams leave through the tunnel. Where the table gives no interface, where it gives another than the local address's, where no interface or more than one holds the local address, or where the interface is a tunnel or of another or no known class, the entry is skipped. The macOS shell asks a routing socket (`RTM_GET`, at most a fifth of a second, nothing sent to any network) and names a class only for a hardware port that SystemConfiguration calls Ethernet or IEEE 802.11; a shell that answers neither gets no routed entry, and `route_interface` answers none unless a shell implements it.
3. The viewer's route setting is off. With `--inside-tailscale`, or the host's setting on (it then lists no such entry), nothing changes: tailnet entries only.

A routed entry is probed and nothing more: the attempt uses it only when the host answers on it with the attempt's keys, which are bound to the session and to the list, and no datagram goes to an address the host did not list. Its socket is bound to the card before it is connected (`IP_BOUND_IF` or `IPV6_BOUND_IF`, in `net.rs`, also when the attempt's socket is opened again), so what it sends leaves through that card or not at all, whatever the routes become; on a platform where a socket cannot be bound so (every one but Apple's today) the socket is not made and the entry counts as skipped. A word that names another interface for an entry, or one where there was none, is another route, as another local address is: an attempt on it stops `superseded` and is offered again. A routed entry costs its class's cost plus 5 (`ROUTED_PENALTY`): wired 5 and Wi-Fi 15, against 0 and 10 on-link and 50 for the tailnet entry. So an on-link entry of its class always wins over it, whatever the round trips, and it wins over the tailnet entry. Its datagram size is its address's (1400 under the cap). The viewer says the class of the entry in use as before (`wired`, `wifi`), so such a session reads "media over the local network"; the log line of the validated attempt adds `, routed` and the session journal's `validated` record has `routed`. A session admitted over LAN keeps the on-link rule alone. **A public IPv6 address is still used only on-link**: the Electron viewer was seen taking a public IPv6 path between two machines of one site, and the decision covers private routed addresses only.

Two rules keep a routed entry from costing more than it can give. **Quiet**: a routed route is an address together with the card it is tried through. One that never answered gets, in an attempt, the HELLOs of its handshake (at most 10; 3 where another address answers at once) and two upgrade HELLOs 15 s apart, and then nothing. The two are counted for the route over the attempt's life, so a host that takes the address out of its list and lists it again draws no third. The endpoint closes the socket and names the route to the core (`ViewerEndpoint::silent_routed`, address and interface; at an attempt's end it names every routed route that never answered), and the core gives that address no routed word by that card in any later list and any later attempt of the session. So **at most 12 datagrams, each of at most 1400 bytes, go by one card to a routed address that is not the host's in a session**, until this computer's network cards change: an Ethernet or Wi-Fi card comes up or goes, or one stands in another network (the prefixes of its addresses change). A bridge, a tunnel or a card that is down coming or going, and one more address in a network a card already has (a temporary IPv6 address), change nothing. After a change the routes may be tried again by later attempts, 12 datagrams each at most; the attempt that found a route silent leaves it alone for its own life. The same address by another card is another route with a count of its own, and the same address with no router before it (a card on the host's own network came up) is on-link and probed as any on-link address is, so the attempt moves to it after two answered rounds. A host that was let in and keeps changing its list is held to the same count for each address and card; by naming new private addresses each time it draws upgrade HELLOs at the upgrade's own rate, two addresses per 15 s, as a list of on-link addresses always could. A routed address that has answered goes on being probed. The core remembers the newest 64 silent routes of a session, as many addresses its log was told of and as many routes taken from one attempt, so a host that names new private addresses for hours does not make the session's memory grow; a route that fell out of the 64 may be tried once more, 12 datagrams at most again. **Retreat**: when an attempt that validated on a routed address ends without having presented, or presented and then ends `no_video` or `liveness_timeout`, the session tries no routed address again (`Retry::ended_on_routed`; the log says so and the journal's `ended` record has `routed_retreat`). A site's firewall can let the small handshake through and drop the media, and a routed path can work briefly and die; the tailnet address, which worked before routed ones were tried, must not be lost to either, and a session must not go round on such a path. An end the viewer or the host chose (`superseded`, `user_stopped`, `session_ending`) is no retreat, and neither is another end of an attempt that presented (a decoder's failure, the host's close). A reading of the platform that was asked for before the retreat, or before a route went quiet, gives no routed word after it: its words are held to what the session knows when they are used (`onlink::withdraw`).

What this costs and discloses: a viewer that is away from the host's site sends its sealed HELLOs toward the host's private addresses through the network it is on: to that network's router and possibly beyond it, since many routers forward a private destination upstream, and to any machine on the way that holds such an address. They are at most 12 by one card to one address in a session (above; again after this computer's network cards changed), and nothing but the host can read or answer them. In its first attempt it waits the 100 ms window for them before it takes the tailnet address, where it took it at once before. The viewer's `--inside-tailscale` turns all of it off, and is the viewer's only switch: the viewer has no knowledge of its own of the host's setting, which the host enforces by what it lists and where it listens. What the route test cannot see: something that captures traffic on the card without changing a route (a content filter, a transparent proxy, a network extension, the site's own tunnel), and a VPN product whose adapter the system reports as Ethernet. Media that such a thing carries is still sealed by the session's keys and is still said as "media over the local network".

The platform is asked on a blocking task and never on the session's thread, which ticks the input lane: the interfaces, the hardware ports, the route of each private entry that is not on-link and a connected socket per entry are system calls of no known length. A reading is asked when a list arrives, when an offer comes due and at each 15 s round; its answer wakes the thread and is used only for the list it was read for. A list that arrives while an attempt runs is still given to the endpoint at once, in the order the host sent it, with the word each of its addresses had before and none for an address that is new, and again with the full words when the reading is back.

After the answer the endpoint probes every eligible entry, one socket each:

- HELLOs go out as in §6.1: one per HELLO_INTERVAL (50 ms) to each address, at most 10 to one address and 60 in all, each of its address's datagram size under the answer's cap (§3.8).
- The first valid CHALLENGE starts a 100 ms window. An address costs what its class costs, and 5 more when its entry is routed. The endpoint takes the address of the lowest cost that answered, the lower round trip breaking a tie, and at once when an address of the lowest cost still probed has answered, since nothing cheaper can. The chosen address's socket becomes the attempt's, the one CHALLENGE_ACK goes out on it, and the attempt is ACTIVE as in §6.1. Datagrams from a probe socket are never answered from there.
- With no eligible entry the attempt fails with `socket_error` before a socket is asked for or a packet is sealed: none of the host's addresses is one this computer may send to as its network stands. It is retried, where `bind_failed` would end the session after two. Each accepted offer still spends one of the host's 12 offer tokens, so a caller does not offer while the newest list has no eligible entry.

While presenting, the endpoint looks for a cheaper address. It probes at most two eligible entries strictly cheaper than the one in use, one HELLO per 15 s each, from spare sockets, and counts an address as reachable once it answered 2 rounds in a row. It then moves, with the attempt stopping `superseded`, when the attempt is at least 5 s old and no upgrade happened in the last 60 s, a time the session's owner carries across endpoints with `upgraded_at`. `superseded` is not a failure: the owner offers again at once with a new endpoint. A newer list that no longer offers the address in use, or skips it, stops the attempt with `superseded` the same way. "Cheaper" counts a router: an attempt on a routed wired address probes an on-link wired one and not Wi-Fi. A routed address that stays silent through two rounds is probed no more. The viewer shows the class of the path (wired, Wi-Fi, Tailscale, other) and never an address; nothing of this module prints or logs one.

### 19.6 GRANT and the single input lane

The host's input grant (the RDXI grant message, 24 bytes: `RDXI`, 0x01, 0x80, the epoch, the lease token, `ttl_ms` 1500) reaches the viewer as a UDP packet because a one-second TCP stall would trip the host's inactivity release. GRANT is packet type 0x25, host to viewer only, 24 bytes of body and 52 bytes in all (§5.2); receive check 5 requires exactly that. Rules:

- The host sends one GRANT per grant, 250 ms apart, to the validated address of the running attempt from that attempt's own listener. Nothing is kept or resent; the next grant replaces a lost one.
- GRANT bytes count toward the reply budget with PONG and HOST_ACK (§6.4, §6.5): a GRANT that would pass what the validated address sent in the last second is not sent (`OverBudget`).
- The viewer keeps the newest grant, latest wins: a GRANT is kept only when its packet number exceeds that of the last one kept, so one overtaken on the path never replaces a newer one. It is handed out once (`take_grant`, announced by the event kind `EVENT_GRANT`) and is dropped when the attempt ends. A viewer fails its attempt on a body that is not a grant.
- Not sent, and no fault of the session: `Unsupported` (a version 1 controller), `Malformed`, `NoAttempt` (no attempt has a validated address), `Paused` (consent-paused, §6.4), `OverBudget` and `EpochEnded`.

Version 2 has **one input lane**, the Direct lane (§10.3, §10.4), which lives and ends with its attempt. There is no SCTP lane to fall back to, no lane fence (§10.2), no replay, and no DM_STATE `input_lane_on` or `input_lane_off` or DM_HOST_STATE counterpart: a viewer fails its attempt with `invalid_answer` when a host sends one. A lane failure (`input_stalled`, `input_limit`) fails the attempt, and the owner's retry starts a new one. An ended endpoint hands out no grant and holds no unacknowledged input (`take_unacked_input` is INVALID_STATE).

The host's `rdx_input::Controller` is one per session. Its owner revokes the lease at every attempt end (`Controller::revoke_lease`; every validated attempt gives exactly one `StopCapture` action, however it ended), which releases what the viewer held down and starts a new epoch. The controller holds the owner to it: once an attempt has ended, no grant of an epoch that attempt was granted goes out again (`GrantError::EpochEnded`), so input stays off until the lease was revoked. Epochs therefore only rise within a session.

The lane's stall rule (§10.3, `INPUT_LANE_FAIL`) now starts its clock when an item becomes outstanding on an empty lane, not at the last acknowledgement: a lane that only idled has not stalled, and an idle lane no longer fails on its first item. This changes version 1 as well, which shares the lane code.

### 19.7 FEEDBACK repeat and the host's bitrate

A version 2 viewer that is presenting repeats its last FEEDBACK 250 ms after it, when nothing asked for one, with the counts of the last (a host takes it as it takes any FEEDBACK, and its totals move by differences). The reason is the reply budget: every PING is used up by its PONG, so on a still screen one FEEDBACK a second left room for one GRANT a second, and a single lost GRANT ended the viewer's lease. Repeated once per grant interval, the FEEDBACK is room for every GRANT. Version 1 sends none: its grants do not ride UDP.

Because the host evaluates its bitrate on every FEEDBACK, a repeat that brings no new delay sample must not count as another overuse: a decrease for overuse needs a delay sample that no decrease has answered yet, so a streak lowers the target once per sample (§7.7). A loss-driven decrease is unchanged. This is in the shared controller, so it also holds for version 1.

### 19.8 Signals, the end of a session and the interfaces

The DM messages ride the admitted session as `direct` signals: 0x42 and 0x43 from the viewer, 0x85, 0x86 and 0x87 from the host, nothing else, at most 4 queued and 32 a second ([Tailscale signaling and admission](session-signaling.md#signals-of-a-direct-session)). The host's session loop (`rdx-host`, `direct_session.rs`) carries them, sends the grants and ends the session with the true reason; it is described in [the macOS host](macos-host.md#a-session-without-a-webrtc-peer). The host ends a session that has no validated attempt 30 s after it accepted it (`startup_timeout`), and the viewer core fails one in which 30 s pass without an attempt presenting. The viewer core's retry schedule (150, 300, 600, 1200, 2400 ms, then 4 s; offers never closer than 150 ms; the datagram cap drops from 1400 to 1200 after two attempts in a row that no host address answered, and after `path_mtu`) is described with the viewer in [the native viewer](native-viewer.md). The Rust entry points are `HostController::{new_for, set_binding, set_paths, send_grant}`, `ViewerEndpoint::{new_for, offer_standalone, paths, upgraded_at, take_grant, selected_path}`, `decode_paths`, `is_dm_paths`, `GrantError`, `PathsError` and `BindingError`; the index with the files is `docs/superpowers/specs/CONTRACTS.md`.

### 19.9 Constants of version 2

| Name | Value |
| --- | --- |
| DM_VERSION_2; VFLAGS_V2 | 2; 0x80 |
| KIND_DM_PATHS; entry length; header length; most entries | 0x87; 19; 14; 6 |
| PACKET_GRANT; body; packet | 0x25; 24; 52 bytes |
| PACKET_AUDIO; body; packet | 0x30; 21 to 820; 49 to 848 bytes (§20.2) |
| KIND_AUDIO_STATE | 0x89, host → viewer, 8 bytes, on `control` (§20.5) |
| Reserved: further audio packet types; quality message kinds | 0x31-0x37 (0x31 for a microphone; neither end sends or accepts one); 0x44 viewer, 0x88 host (carried by no session) |
| PATHS_SEND_SPACING | 5 s between two lists |
| Offer budget | 100 ms apart; bucket 12, refill 1 per 5 s |
| HELLO_INTERVAL, HELLO attempts per address; HELLOs per attempt | 50 ms, 10; 60 |
| PATH_WINDOW | 100 ms from the first valid CHALLENGE |
| UPGRADE_INTERVAL, UPGRADE_CANDIDATES, UPGRADE_ROUNDS | 15 s; 2; 2 |
| UPGRADE_MIN_AGE, UPGRADE_SPACING | 5 s; 60 s |
| FEEDBACK_REPEAT | 250 ms while presenting |
| GRANT interval | 250 ms |

## 20. Audio over a version 2 session

The design and its decisions are in `docs/superpowers/specs/2026-10-07-direct-audio-design.md` (the spec; its § are named in words here) and the shared declarations in `docs/superpowers/specs/CONTRACTS.md`. This section is the wire and the rules of the lane that a Direct implementer needs. It holds for a version 2 session only, from a macOS host or (since step 5) a Windows host built with the `direct-audio` feature to the RDX app on macOS or Windows, in development and release builds (`scripts/release/build_rc.py` and `scripts/windows/build_release.ps1` build release hosts with `direct-audio`; until 0.2.0-rc.2 they did not, so 0.2.0-rc.1 hosts share no sound). A release macOS host takes the sound from ScreenCaptureKit, never a Core Audio tap. The RDX app links its decoder in every build, release included, since the viewer core depends on `rdx-direct-audio` always, so the app's notices carry libopus's (`THIRD-PARTY-NOTICES.md`) and random and mutated AUDIO bodies go through the decoder in `crates/rdx-direct-audio/tests/fuzz.rs`. A Windows host's capture, and what differs there, is §20.9. The Windows app plays the sound through WASAPI (`docs/native-viewer.md`, "Sound"); it has been compiled and not yet run on a PC. Measured results are in [the latency record](latency.md#step-4-direct-audio-2026-10-11), not here.

### 20.1 Negotiation

The feature name is `audio`, in the list of [session signaling](session-signaling.md): a viewer requests it in `Request.features`, and a host answers it only for a `direct` session, when it can capture system audio and its audio setting (§20.7) is on. A `webrtc` session never settles it: admission drops it from the answer as it drops `quality`. `SESSION_PROTOCOL` stays 4; a host or viewer from before audio ignores or never asks for the name, and the session has no sound. The endpoint of a viewer that did not enable audio (`ViewerEndpoint::enable_audio`, a v2 endpoint only, before its offer) drops type 0x30 before AEAD like any unknown type.

### 20.2 The AUDIO packet, 0x30

Version 2 only (`vflags` 0x80), host → viewer, from ACTIVE on, 49 to 848 bytes (§5.4 check 5), sealed with `key_h2v` and `iv_h2v` and a packet number from the one host → viewer counter (§4.4), allocated when the packet is sealed. AUDIO introduces no key and no counter. The body is exactly 20 + `primary_len` + `redundant_len` bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | seq: 0 for the attempt's first AUDIO, then +1 per frame the host encoded for the attempt (a frame the sink then refused still counts) |
| 4 | 8 | capture_us: host clock, first sample of the primary frame |
| 12 | 1 | codec: 1 = Opus, 48 kHz stereo, 10 ms frames |
| 13 | 1 | flags: bit 0 RESET (the encoder was made anew before the primary frame); bit 1 PAUSE (no packet follows until sound resumes); bits 2-3 point: 0 full, 1 reduced; bits 4-7 zero. Point values 2 and 3 are invalid |
| 14 | 2 | primary_len, 1 to 400 |
| 16 | 2 | redundant_len, 0 to 400 |
| 18 | 2 | reserved, 0 |
| 20 | primary_len | the primary Opus frame |
| 20 + primary_len | redundant_len | the frame of seq − 1, captured 10 000 µs (within 1 µs) before the primary |

A body that breaks the table after a successful open fails the attempt with `internal_error`, as for every type. An Opus frame the decoder rejects is a lost frame, counted, never an attempt failure; ten in one second stop the audio lane for the session while video and input go on. The host sets `redundant_len` to 0 for a RESET frame, at the reduced point, or when the previous frame was not captured 10 000 µs earlier. There is no retransmission and no feedback message: a single lost packet is repaired by its successor.

### 20.3 Sending

- **Capture on a Mac.** Since issue 171 a development host takes the session's sound from a Core Audio process tap and falls back to ScreenCaptureKit's sound when it gets none within 2 s ([the host](macos-host.md#system-sound-from-a-core-audio-tap)); a WebRTC session and a release host keep ScreenCaptureKit's. Either source gives the lane the same 10 ms blocks with `capture_us` on the host clock, and the host's line says which one ran (`dm_audio_source`). Not yet run on hardware.
- The host's lane sends through `AudioSink` (`attempt()` names the validated live attempt, none before validation, while consent-paused and after the stop; `send(attempt, body)` seals under the engine lock and sends on the caller's thread outside it). AUDIO never enters the video send queue, so no frame, key frame or pacing wait stands before it; a burst of at most 16 shards already handed to the kernel is the only thing ahead of it on the wire.
- Its bytes are debited from the average-rate bucket (§6.5) without waiting. At the bucket's cap the debit refuses and the frame is dropped as `OverBudget` (a strict cap: a large key frame on a fast pace can cost a few audio frames). They do not enter the pace or its samples, and the bitrate controller ignores them.
- AUDIO is media, not a reply: it does not count toward the reply budget (§6.4), is bound by the same consent as VIDEO, is sent only to the validated address and never counts as the full-size traffic that proves liveness.
- A refused send is a loss, counted by reason: `Unsupported` ends the lane; `Malformed` (body outside 21 to 820 bytes), `NoAttempt`, `Paused`, `Stale`, `WouldBlock`, `OverBudget` and `SendFailed` drop that frame; the next frame's redundant copy repairs it. A send never waits for room in a buffer (`EAGAIN` and `ENOBUFS` from a full buffer drop the packet). **On a macOS host the send does wait for the socket's send lock**: XNU refuses a `MSG_DONTWAIT` send with `EAGAIN` whenever another thread holds it, and a video send beside it holds it for one datagram. Before that wait, a busy desktop lost 7.6 to 9.4 % of its audio on a wired LAN.

### 20.4 The lane and its points

One lane runs for the whole session, on its own thread, from the loop's start to its finish. It encodes with libopus (statically linked): 48 kHz stereo, 10 ms frames, `RESTRICTED_LOWDELAY`, 128 kbps constant, complexity 9, no in-band FEC, no DTX. A new attempt, or the same attempt after a consent pause, starts the stream over with RESET and a freshly made encoder. Nothing is encoded or sealed before validation, after an attempt ends, or after the access check fails: the loop stops the lane in the same step that stops the controller.

- **Silence.** After 200 ms of blocks that are all zero the lane sends PAUSE on three consecutive packets and then neither encodes nor sends; the first block that is not silent resumes with RESET. seq does not advance while paused.
- **Operating points** (`SoundPoint`, chosen by the quality policy of the quality controls and passed by `HostAction::SetAudioPoint`): full is stereo at 128 kbps with the previous frame carried (368 bytes a packet, about 294 kbps on the wire); reduced is 64 kbps with no redundancy (128 bytes, about 102 kbps), reached by changing the encoder's bitrate between two frames with no reset; paused is the PAUSE rule. QUALITY_STATE bits 5-6 carry the point. What is sent is the lowest of the setting, the policy's point and silence.

### 20.5 AUDIO_STATE, 0x89

RDXI kind 0x89 on the session's `control` signaling kind, host → viewer, valid only in a session that settled `audio`, 8 bytes: `"RDXI"`, 0x01, 0x89, state (0 sending, 1 off by the host's setting, 2 paused for the connection), reserved 0. The host sends it at each change of state, and only then; an off precedes the stop. Any other state value, or the kind without the feature, ends the session as a protocol error. The viewer shows state 1 as "The host has turned sound sharing off." and state 2 as "Sound is paused for a slow connection."

### 20.6 The viewer

- The receive thread hands each body to a callback (`FnMut(arrival_us, body) -> bool`; false says the body breaks the table) and a bounded lock-free queue of 32 frames takes each frame not yet held, the redundant one when seq − 1 is missing. The device's callback renders from it through one C export, `rdx_viewer_audio_render`, which always fills the frames asked for, with no lock and no allocation.
- Buffer target: the 95th percentile of arrival less capture time over 10 s, plus 5 ms, between 15 ms and 120 ms (30 ms at the start); an underrun raises it by 10 ms at once, and it falls only as the window forgets. No continuous resampler: a level 10 ms above target for 1 s removes a 5 ms segment, a level below repeats one, and a stall that released drops the oldest frames down to the target.
- Loss: libopus concealment for at most 50 ms, then silence with a 5 ms fade back in. PAUSE and a host AUDIO_STATE of off or paused let the buffer drain with no underrun.
- Sound is not aligned to video: each plays as early as it can. Mute outputs zeros and skips decoding; volume is a linear gain with a 5 ms ramp. Both are the session's, start unmuted at full volume and are never saved; the host keeps sending while the viewer is muted.

### 20.7 The host's setting

`host-audio.json` in the channel directory (`{"schema_version":1,"audio":true}`), changed by `rdx host audio on|off` (macOS and Windows; Linux has no such setting) and the start flags `--audio` and `--no-audio`. A missing file means on and an unreadable one off. A running host reads it each second: turned off, it stops answering `audio` for new sessions and, within about two seconds, stops encoding and sending in open ones, having sent AUDIO_STATE off; turned on, open sessions that settled `audio` resume with RESET, and a session admitted while it was off gets no sound until it is joined again. On macOS the setting covers `webrtc` sessions too (blocks are discarded before `submit_audio`); a Windows host carries sound over `direct` sessions only, so for a `webrtc` session it has nothing to cover. It admits nobody and is read by no admission decision. The host says it followed the setting with the optional word `host_audio` in `host-access-report.json`; no word means a host that does not follow it.

### 20.8 Constants

| Name | Value |
| --- | --- |
| Feature; PACKET_AUDIO; KIND_AUDIO_STATE | `audio`; 0x30; 0x89 |
| Frame; sample rate; channels | 10 ms (480 samples a channel); 48 000 Hz; 2 |
| AUDIO_BITRATE_BPS; AUDIO_REDUCED_BITRATE_BPS | 128 000; 64 000 |
| AUDIO_REDUNDANCY; AUDIO_CONCEAL_MAX_MS | 1 frame; 50 |
| AUDIO_SILENCE_HOLD_MS; PAUSE packets | 200; 3 |
| AUDIO_TARGET_MIN_MS, _START_MS, _MAX_MS | 15, 30, 120 |
| AUDIO_JITTER_WINDOW_MS; AUDIO_JITTER_MARGIN_MS; AUDIO_QUEUE_MAX_MS | 10 000; 5; 200 |
| Queue; body header; primary and redundant at most | 32 frames; 20 bytes; 400 bytes each |

### 20.9 The Windows host

Windows hosts share sound over a version 2 session (issue #165, the design's §4.10); they share none over a WebRTC peer. Everything after the mailbox is §20.3 to §20.7 unchanged; the capture differs.

- **Capture.** WASAPI process loopback in exclude mode on the host's own process tree (`ActivateAudioInterfaceAsync` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`), shared and event-driven, asked for 48 kHz stereo PCM16. It captures the system's sound without the host's own, as ScreenCaptureKit does, and by its design follows a change of the default device by itself (not tried on hardware). `avrt.dll` and `mmdevapi.dll` are resolved from System32 at run time, not imported, so the host's import table stays inside the packager's allowlist (a missing library fails the capture start, or skips the scheduler boost, and the session goes on). No endpoint-loopback fallback is wired in the host: the primary mode is the only one, and a computer or build that lacks it answers no `audio`.
- **Blocks.** 10 ms of 960 interleaved samples. A block's first-sample time is the packet's QPC position converted to `now_us` units, so it is on the host clock as on macOS, and blocks go into the same `AudioMailbox`. Continuity is decided by the device position (the previous position plus its frames) and the DISCONTINUITY flag; a packet that does not continue the stream, or has `TIMESTAMP_ERROR` or a zero QPC, drops the part block and starts one of its own, so the time's jitter alone cannot stop a block from completing. A silent packet (`AUDCLNT_BUFFERFLAGS_SILENT`) with a trustworthy time is that many frames of zeros under the same rules, and the lane (§20.4) sees zero blocks and sends PAUSE after 200 ms. A block stamped later than the host clock when it is handed on is dropped and counted, so the lane's rule that `capture_us` is after the attempt opened never judges sound by a time it did not have.
- **No packet at all.** Process loopback may give no packet while nothing plays. While none comes after sound, the capture loop reads every 20 ms and the assembler goes on with zeros from where the last packet ended, kept 20 ms behind the host clock so that a late packet is never overtaken, completing the part block, for at most one second; the lane then pauses as it does for silent packets. Silence further back than 100 ms (a capture thread held up, as when the computer slept) is let go with the part block, and the zeros go on from 20 ms behind the clock. A broken stream fills nothing, and the next packet starts afresh at its own time.
- **Start and stop.** Capture opens on a thread of its own, started and stopped on a blocking worker beside the session: never on the media thread, never under a lock. Its start waits up to 5 s for the system; the host's check at start, whether capture opens at all, waits up to 6 s (§21.1); a stop joins the thread and is waited for 2 s, and the host says once if it was not stopped in time.
- **Faults.** A capture fault stops sound, not the session. A read error, a start that fails or panics, a sink panic or a block the feed refuses fails the session's `AudioFeed`; the lane ends by itself as `capture_failed` (`direct_audio::ENDED_BY_CAPTURE`) and takes the session's sound with it, and the host notes the fault once when the session ends. Video, input and the rest go on.
- **Setting and word.** A host built with `direct-audio` that serves `direct` and whose capture opened as it started follows the setting and says `host_audio` in its report; any other host says nothing, and a command says it does not follow the setting. An unreadable setting means no sound.
- **Hardware (one PC, 2026-10-12, probe P6 and a debug host build, with outside sound playing on the PC, which confounded the tone checks).** The format was accepted and packets came every 10.0 ms (p50 10.0, p90 10.3). Capture opened in 3 ms. The host's capture completed 995 blocks in a 10 s run (about 100 a second, as 10 ms blocks give). Not shown on hardware: the exclusion of the host's own tone (inconclusive under outside sound), the lane's silence PAUSE (outside sound never stopped), a default-device change, and a session carrying sound end to end. The probe's raw-stream phases reported a device position that did not move between packets (197 breaks in 198 packets) while the host's capture, in its own phase, completed every block with no break; this is unexplained, and if the position of a process loopback stream does not advance on a machine the host would complete no blocks there.

## 21. Windows hosts on version 2

A Windows host built with `windows-direct-session` serves a `direct` session (§19) from the same loop as a macOS host: a development host whenever its preference allows, a release host as the release switch says (§22.2, on), while it holds its identity (`answers_direct_now`). The design is `docs/superpowers/specs/2026-10-11-windows-direct-host-design.md` (the spec; its § are named in words here); the shared declarations are in `docs/superpowers/specs/CONTRACTS.md`, "Windows hosts on Direct (step 5)". The host needs the feature `windows-direct-session`, which the build script allows on every channel; `scripts/windows/build_dev.ps1` builds it with `direct-audio` for development, and no script builds a release Windows host yet. The Electron viewer is unaffected and keeps WebRTC; the Windows version 1 code (§8.6 and the preview doc) is untouched.

**Evidence.** The units' tests on the build Mac and the PC, and runs of the parts on one PC (an RTX 4090 driving the primary display at 2560x1440 and 120 Hz): the encoder, the capture rate, wake and timer jitter, the cost of scaling, sound capture, the encoder's close order and the input lease. They are listed with their numbers under the headings below. A Windows host then served Direct sessions to viewers end to end on that PC (2026-10-12 and 13, build `755d1173`); the figures and what was not run are in [the record](latency.md#step-5-windows-hosts-on-direct) and §21.14.

### 21.1 Admission and start

Admission is the session crate's and did not move: over Tailscale every host-role connection is judged in `AuthorizedConnection::tailscale(.., Role::Host)` with the grant required, over LAN by the saved pairing, and the feature exchange follows the verdict and cannot change it. The Windows host changes only which transports it offers. In place of `DesktopService::webrtc()` it builds, for each request, `windows_direct::desktop_service`:

- It answers `direct` only when all of these hold: the build has `windows-direct-session`; the channel is development and `RDX_DIRECT_MEDIA` is not `"0"`, or the channel is any other and the release switch `RELEASE_SERVES_DIRECT_SESSIONS` is on (§22.2), which reads no variable; and the host has an encoder: a hardware H.264 one on the adapter that drives the primary display or, where none is found, Microsoft's software H.264 encoder (§8.6) (`direct_media::serves_direct_sessions`, settled as the host starts and asked again at each admission, as `public_host.rs` does; the encoder's answer is the process's own, found once, so the second ask gives the first answer). A host without an encoder never says that it follows the route setting or the sound setting. Anything else answers `webrtc` exactly as before, with no feature honoured.
- It honours `input`, `viewport`, `cursor`, `quality`, `displays` (§21.15), the clipboard feature (`offered_clipboard_feature`), on the development channel `app-window` (§21.16) and, when the build has `direct-audio`, the host's capture opened at start and its sound setting is on, `audio` (§20). With the host's identity open, its key goes out signed in the acceptance of a `direct` session over Tailscale; the key admits nobody. The identity is opened before the host listens on Tailscale, and the host drops it, with one line, when LAN hosting's store turns out to hold another key.
- A Windows host answers its first `direct` session only after it has tried to save its report for the instance it answers with. A host whose save failed says so once in its own output and serves all the same, staying narrow: it keeps media inside Tailscale until a report that says otherwise has been saved, which it goes on trying, and until then states nothing a command could read.
- The report carries `tailscale_media` from a host that serves `direct` (a host that does not says nothing of the setting) and `host_audio` from a host that can share sound, by the rules of `docs/cli.md` ("Keeping media inside Tailscale" and "Sound sharing"): narrow first and report after, report first and widen after.

A host built with `direct-audio` that serves `direct` asks once as it starts whether sound capture opens (§20.9). The ask runs beside the report's first save and may take up to 6 s, after which the host waits at most 1 s for its sound word to be saved; a Windows host start can therefore take up to 6 s longer than before, only on a host that cannot open capture.

### 21.2 The loop and its threads

`direct_session::run` runs on the session's `rdx-windows-media` thread, with the turn order of its header (the per-turn access check stays below the return for a finished disconnect, and the input lease ends at every attempt end). Every method the loop calls on the Windows host's session state answers at once and takes brief locks only. What may wait goes to the session's input pump, a thread of its own: the input worker's replies (up to 500 ms each), revoking a lease, binding input to a new duplication, the cursor's samples and the encoder's output size. The pump sleeps until something rings for it or until its 20 ms tick, which renews grants and samples the cursor. The loop wakes on producers (the encoder's output, the input pump, the clipboard, the sound feed, stop) through `EventWait`, which on Windows has no native readiness; its own thread's sleeps are the endpoint's waiter.

Timers (probe P4, one PC): with the system timer period already 0.5 ms, a 2 ms tokio sleep took p50 3.2 ms and p99 4.0-4.2 ms, the same with and without `timeBeginPeriod(1)`, and a producer wake ran within p99 0.1 ms. So a Direct session adds no `timeBeginPeriod`, and the loop paces by wakes and deadlines rather than by 2 ms sleeps. Capture keeps asking for its 1 ms resolution as it did.

### 21.3 Capture

Desktop Duplication of the primary display (or, in a session that settled `displays`, of the output it selected, §21.15), GPU-resident, as for version 1 (the preview doc), with these differences while the encoder is attached:

- **Rate.** Capture samples the output at its refresh, read from the output's display mode, at most 240 a second (the highest `max_fps`) and at most the quality cap in force (`direct_frame_rate` in `rdx-win-desktop`'s `direct.rs`). A refresh that cannot be read counts as 60. After each new frame the capture thread waits 90 % of a frame at that rate, then polls duplication every millisecond and hands the encoder each new frame. A pointer-only update redraws the pointer at most once a frame at that rate (§21.7). The rate the host reports to the quality controller is the refresh rate without the quality cap, so the controller's frame-rate rungs can climb back above a cap it set. The encoder holds a picture too large for the level at that rate to the level's rate (§8.6). Measured before this rule, when the encoder held encodes to 60: on the PC (120 Hz display) a moving pattern arrived at 59.9 frames a second with a p50 gap of 16.6 ms (p99 20.3 ms), and a still desktop gave none for 10 s. Rates above 60 have not been measured on hardware.
- **Lost duplication.** A mode change, the lock screen and the secure desktop end a duplication (`ACCESS_LOST`). The capture worker recreates it: at once when the input desktop is the default desktop, and every 250 ms while it is not (lock screen, UAC on the secure desktop, Ctrl+Alt+Del), while the loop's idle refresh repeats the last picture. Duplication that cannot be recreated for 30 s while the input desktop is the default one ends the capture, and the session ends with the stage `capture_failed`; the secure desktop alone never ends a session. A recovery that changes the geometry gives the display a new generation: the encoder opens a session of the new size with a key frame and the controller's layout generation rises (§8.4); the input worker is bound anew (§21.7). Input cannot reach the secure desktop (UIPI), so a viewer cannot unlock the PC. This is a stated limit. Not yet run on hardware: the lock screen and a real mode change; the development fault `access_lost` (§8.7) reaches the path.
- **The pointer.** Duplication frames carry no pointer; see §21.8.

### 21.4 Encoder, viewport and quality

The encoder is the one of §8.6 with its step 5 additions. The host starts at 25 Mbps with a QP cap of 36 (§17) and the controller's `SetBitrate` replaces both; rate control is CBR. Key frames come on request: a new attempt, the viewer's loss recovery (§7.6), a new size. The output size is always set explicitly, native included, from the rules a Mac captures by (`capture_size_rules.h`, compiled from the one copy on both systems): the display fitted into the viewer's `VIEWPORT` box (§19 sessions settle `viewport`), composed with the quality scale's long edge when the session settled `quality`, with the 960-pixel floor and the level 6.2 limits. Capture stays at native size and input coordinates are normalised to the captured display, so scaling does not touch them. A new box is applied with a key frame of the new size, and the host reports what is encoded as a Mac does.

A host without a hardware H.264 encoder uses Microsoft's software one (§8.6, "Software fallback"): H.264 alone, its picture held within a 1920-pixel square and 30 frames a second (unmeasured guesses), and a new bitrate waiting for the next key frame. The rest of this section is the hardware encoder's.

The `quality` actuators that are live on a Windows host are the size and the frame rate; the quantiser cap is not live at once (§8.6), so QUALITY_STATE byte 39 (the live actuators) has bit 0 and bit 2 set and bit 1 clear. The scaling cost (probe P5, two runs): scaling and converting from native size added -0.25 and +1.07 ms to submit-to-output p50 against encoding at native size, and 1.5 and 2.3 ms against making the same frames at the smaller size. The unit accepted it as borderline.

Encoder numbers on the PC (probe P1, NVIDIA H.264 transform, 2560x1440, 25 Mbps): a desktop frame took p50 3.4-4.4 ms to encode (maximum under 11 ms in the first runs); the typing, scrolling and page-flip workloads took p50 6.5-8.7 ms from submit to output at native size under CBR in the first runs (largest encode 13.2 ms); key frames in §8.6. One of the first three runs of the first probe waited more than 3 s for a fresh session's first key frame; it did not recur in later runs (130 and 114 ms), and the starved-session replacement (§8.6) exists for it. Under another process's load of four NVENC sessions the probe's fresh encoders stalled or timed out for their first frame on the old and the new close order alike: whether a Windows host under such load serves a session is not known.

### 21.5 Sockets, paths and the route setting

One listener per offered address, all on UDP 49379 (§19.4), built by the portable host runtime. Each is one unconnected socket with `SO_EXCLUSIVEADDRUSE` and no ephemeral fallback: a port in use is `bind_failed`, and the session ends rather than moving to a port the viewer was not told. A Windows host sends with `send_to`; exclusive use forbids the second socket on one address and port that a connected socket needs. The endpoint's waiter watches every listener; at most 6 addresses are offered.

The interface classes come from `GetAdaptersAddresses` and `GetIfEntry2` (`direct_paths/windows.rs`; the rule, over plain values, is `windows_rule.rs`):

- **Wired** is `IfType` 6 that the system calls a hardware interface, with a connector present, no tunnel type (on the adapter or the interface row) and an 802.3 physical medium. **Wi-Fi** is `IfType` 71 with the hardware flag, a connector present and no tunnel type. Everything else is Other (Hyper-V and WSL virtual switches, VPN adapters, Tailscale's own adapter, loopback and any value the rule does not know) and Other is never offered, except as one of the local Tailscale's own addresses. A VPN adapter can call itself hardware on an 802.3 medium; the connector and the tunnel type are how the host's LAN listener and the app judge a physical card, so Direct never offers an address that listener refuses.
- Only an interface that both calls say is up counts, and of it only a unicast address in the preferred state. A call that fails anywhere is no read, and nothing of that read is offered; no name, address or identifier goes to a log.
- On the PC a read-only adapter listing (numbers only) found exactly one adapter that passes the rule, its wired card. The PC has no Wi-Fi adapter, so the Wi-Fi row is checked by the rule's tests only. An address that two adapters hold is offered once.

The route setting is followed by `media_route::MediaRuntime` every second, as on a Mac: with it on, a session admitted over Tailscale is offered Tailscale addresses only. A session admitted over Tailscale that runs over a WebRTC peer is not routed by it, and the host's word is then not `inside` (§19.4 and `docs/cli.md`).

### 21.6 Input and the lease

Input arrives through the one input lane and GRANT (§19.6, §10.4) and is injected by `PublicInputWorker` (`SendInput`). The Direct sink pushes into its own queue of 24, which the pump drains into the worker, so nothing on the loop's thread waits on `enqueue`'s 500 ms; a full queue returns backpressure and never ends the session. A session that settled `input` only for viewing gets no lease and no worker.

- **Revoking.** At every attempt end the loop's `direct_attempt_ended` marks the end, and the pump revokes the lease before it hands the worker anything more (`PublicInputWorker::revoke_lease()`, which takes no epoch): every held key and button is released, a new epoch starts, and the worker keeps running, so the next attempt's lease is granted at once. The dm queue is cleared first. A packet handed to the worker under a lease that has ended is never applied, whenever the worker comes to it: the worker applies a packet with the lease fence held and only while no lease has ended since the one the packet was handed on under, so once the end returns nothing of the ended attempt applies. The end waits only for a packet being applied at that moment. A release that Windows refuses (an elevated window in front) still returns Ok: that key or button stays down on the desktop until a later lease presses and releases it, or until the worker ends and posts its release again; the pump says once that an ended worker may not have confirmed its releases.
- **Refused input.** The worker counts every event `SendInput` refused, and every press, release, key and wheel step it took for a window of a process of a higher integrity level than the host's (a window that runs as administrator, under a host without administrator rights): the window under the pointer for a press, release or wheel step, the foreground window for a key: Windows drops such input without failing `SendInput` (User Interface Privilege Isolation). Pointer moves are not counted, since the pointer moves over such a window all the same. The integrity level is read from that window's process token once per window and process, on the worker's thread; a level that could not be read counts nothing and is read again at the next event. The pump adds each worker's count when it retires it, and the session's total is `dm_input_refused` on the second `dm_` line (§11.4); a session over WebRTC alone writes it as `input_refused=N`, a name the bench passes over. A total above zero is also noted in the host's output ("Windows kept N remote input events from the desktop, likely because the window it was for runs as administrator. rdx host --daemon --elevated hosts with administrator rights."). The viewer is not told: that needs a new message on the wire. `rdx host --daemon --elevated` ([cli.md](cli.md#hosting-with-administrator-rights-windows)) hosts with administrator rights, which lets that input through. Not yet run on hardware.
- **Expiry.** The controller's expiry (1000 ms without accepted activity, §19.6) now releases what was held, ends the epoch and lets the worker go on, in place of stopping the worker for good. This holds for a WebRTC session too.
- **A new picture.** When the display takes a new generation (§21.3), the lease ends too, and the pump binds a worker to the new duplication. That worker starts at the epoch above every epoch a worker of the session granted, since epochs only rise within a session (§19.6): the viewer takes no grant at or below an epoch it gave up, as it gives one up when a display switch begins. Until issue 214 it drew a random epoch, and a draw at or below the one the viewer gave up left input paused until the viewer joined again. Positional input (moves, presses, wheel steps) is held back until a key frame of the new picture, at the new size and captured since the change, was accepted (the pump asks for one when the first frame of the new picture came as a delta), while releases and keys pass. While there is no desktop to bind (the lock screen) input is dropped and the session goes on.
- On the PC the interactive input smoke (`windows-public-input-smoke`) passed with the revocation checks: both a held key and a held button were released by the revocation well inside the lease's expiry, the revoked lease applied nothing, the next lease typed, and a worker stopped with a key held released it at once. Not yet run on hardware: ending an attempt in the middle of typing through a viewer, and a key held across a mode change (the worker bound to the lost duplication may not confirm its releases).

### 21.7 Cursor and pointer drawing

When the session settled `cursor` and the viewer draws the pointer itself (**Mouse: Local**), the host sends the shape and position of the system pointer from `rdx-win-desktop`'s cursor module through `direct_cursor`, as a Mac does. When the viewer asked the host to draw it, or settled no `cursor`, the host draws the pointer into its owned copy of the frame before conversion: from the duplication's pointer position and shape with a D3D11 quad, colour shapes alpha-blended, monochrome and masked-colour shapes with their XOR parts. A pointer-only duplication update (`LastMouseUpdateTime` with no change of the desktop) asks for a re-encode, at most once a frame at capture's rate (§21.3), so the pointer moves on an idle desktop. The painter draws the three shape kinds as the reference images say on a software Direct3D device in session 0. On the interactive desktop 22 of the 23 ignored `rdx-win-desktop` tests passed; the one that did not, the pointer-drawn picture test, was flaky because the console's pointer read invisible while the owner used the PC, and it is not understood beyond that.

### 21.8 Clipboard

The existing Win32 clipboard worker serves `DirectClipboard` through the loop (`docs/clipboard.md`): it opens the clipboard itself, retries the open until the deadline and reports the OS result, and nothing is read back. Not run on hardware.

### 21.9 The latency file and the input log

macOS writes the session's `dm_` lines (§11.4) to `os_log`. A Windows host writes the same four lines, for a session beside a WebRTC peer as for one without, each prefixed with the `now_us` time and under 1000 bytes of numbers (no address, name or clipboard content), to `host-latency.log` in the `logs` folder of the channel directory (`%LOCALAPPDATA%\RDX\development\logs\`), which inherits that directory's per-user access list. Lines are appended when the session has ended and closed (the loop does not write them), by a write that the receipt waits for at most one second. At 4 MiB the file moves once to `.1`. A session whose lines could not all be written, or were not written within that second, says so in one line of the host's output when it ends; that never ends anything. Only development builds keep the file, and a host started with administrator rights (`rdx host --daemon --elevated`) keeps none, nor does one that cannot read whether it has them: the account's own programs can change that folder, and a junction there would make the host's writes an administrator's writes elsewhere. Such a host, and a release host, writes no lines and says nothing of them (until 2026-10-23 it said that they were not written), and still says how many inputs it refused. `scripts/latency_windows.py` reads the bytes the file gained during a run and fills `host_stages` (`docs/latency-windows.md`). ETW was rejected: it needs a provider and a trace session to read.

The input log (issue 215). Every Windows Direct session writes one line to `host-input.log` in the same `logs` folder. A host with administrator rights, or one that cannot read whether it has them, writes instead to the `logs` folder beside its administrator-only copy under `Program Files` (`%ProgramFiles%\RDX\<channel>\elevated-host\<sid>\logs\`): only administrators can add or replace a folder there, and every folder from `Program Files` down is read and refused unless it is administrator-only, so a standard program of the account can put no link or junction in the host's way. (That is the same reason the latency file is off for such a host; unlike that file, the input log is kept on every channel.) The line is `<now_us> input key received=N sent=N refused=N kept=N button … move … wheel … grants=N revocations=N attempt_ended=N identity_changed=N desktop_not_ready=N`. `received` counts the input actions the input worker received from the session, after the Direct input lane and its queue; `sent` counts the events handed to `SendInput` (a release the host posts at a revocation or at the worker's end included, so it can be larger than `received`); `refused` counts those `SendInput` refused; `kept` counts those it took for a window that runs with more rights than the host, which Windows then keeps from it (User Interface Privilege Isolation). A pointer move is never kept, since the pointer moves over such a window all the same. `grants` counts the input grants the host sent; `revocations` counts every lease end the host attributed, split between `attempt_ended` (the Direct attempt it was granted over ended), `identity_changed` (another output was shown, a mode changed, or the duplication was replaced) and `desktop_not_ready` (the lock screen or the secure desktop left nothing to inject into). No key value, scancode, position or name is written. A write that fails, or has not ended within a second, is said once in the host's output and ends nothing.

### 21.10 What ends a session

The reasons of §19.8 and the loop's header, unchanged: access (`access_removed`, `access_unverified`, with the grant asked about again every 10 s), LAN off, `startup_timeout` (30 s without a validated attempt), the peer's end, `bind_failed`, an encoder fault and a capture fault. On Windows: an encoder that fails to open a session after a size change, or stalls (§8.7), ends the attempt as an encoder failure; duplication that cannot be recreated within 30 s on the default desktop ends the session as `capture_failed`; and a session whose Direct media could not start ends as `direct_unavailable`, its viewer reading a closed connection. The secure desktop alone ends nothing. A fault of sound capture ends the sound lane and not the session (§20.9).

### 21.11 Firewall

Direct needs inbound UDP 49379 to the host program on each offered address. The existing program rules (`rdx host allow-firewall` and the automatic rules: TCP and UDP on any port, Private networks and the Tailscale adapter, through the fixed component directory) admit it, so RDX adds no rule for Direct. Run `rdx host allow-firewall` again, in the console, after an install that pins a new component. On a network Windows lists as Public or domain the viewer's hello never arrives and the attempt ends `no_hello`; the host's line names the cause, and nothing opens it. The viewer side needs no inbound rule for a Windows app joining a Mac host (probe P3: not run yet). The PC's connection profiles were Private on the Ethernet and Tailscale adapters, and the RDX rules were present for the fixed component.

### 21.12 Behaviour changes

Declared as changes from before step 5:

- A Windows development host built with `windows-direct-session` answers `direct` to a viewer that asks for it, in place of `Unavailable`; the app no longer falls back to the Electron viewer for such a host.
- With the Direct encoder attached (version 1 beside a WebRTC peer, as well as version 2), a duplication recovery that keeps the geometry, and the lock screen, no longer end the capture, and so no longer end a WebRTC session. Without an encoder, capture still ends on a lost duplication. A recovery that changes the geometry still ends a WebRTC session, whose capture keeps the geometry it started with.
- A Windows host start can take up to 6 s longer when sound capture is checked (§21.1); the check overlaps the report's first save.
- The input worker's expiry no longer stops it (§21.6), for WebRTC sessions too.
- Windows sound is shared over Direct only: a WebRTC session on a Windows host carries none, and `rdx host audio` and the start flags `--audio` and `--no-audio` now apply on Windows (§20.7).
- In `rdx tui` on Windows, `/host up --audio` and `--no-audio` save the sound setting and then start the host; before step 5 such a start ended with the CLI's reason and started nothing. When a host already runs, a start that saved the sound setting now says so without saying that nothing changed, as a start that saved the LAN setting already did.
- `HOSTED_CAPABILITIES`, the line a Windows `rdx host` prints, no longer says "Audio is not shared." It says: "Viewers on your other devices get video, keyboard, mouse, and clipboard. Run rdx host audio to see whether this PC's sound is shared." because only the host's own report says whether it shares sound.
- The encoder probe example is named `windows-direct-encoder-probe` (it shared a file name with another example on Windows).
- A Windows development host built with `windows-direct-session` that finds no hardware H.264 encoder answers `direct` with Microsoft's software H.264 encoder (§8.6) in place of `Unavailable`, offering H.264 alone, its picture held within a 1920-pixel square and 30 frames a second. `RDX_DIRECT_MEDIA_ENCODER=software` makes a development host use it although it has hardware. Version 1 beside a WebRTC peer is unchanged. On every Windows host a transform that refuses a new bitrate mid-stream now takes it at the next key frame's new session (before, only at a session opened for another reason).
- Display switching (§21.15): in a session that settled `displays` the capture follows the output the viewer chose, and a lost or changed selected output falls back to the primary instead of recreating the primary only. A session that did not settle `displays` selects "the primary" as before.
- One application's window (§21.16): a Windows development host answers `app-window` and lists its applications, where before it settled no `app-window` and answered an apps request as a status one, which `rdx stream` read as "That host cannot stream a single app". The words that named a Mac alone now name a Windows PC too. An encoder, capture or input worker of a desktop session is unchanged: the window's own capture and the aimed worker run only in a session that settled `app-window`.

### 21.13 Limits

One application's window has its own limits (§21.16). Display switching only among the outputs of the adapter that drives the encoder (§21.15; an output on another adapter is listed as not selectable), not run on hardware; the software encoder (§8.6) codes H.264 alone, at most 1920 pixels on the long edge and 30 frames a second (both unmeasured), takes a new bitrate only at a key frame, and has served no session end to end; 60 frames a second, not 120; one session at a time (a second viewer gets busy); no secure-desktop picture or input; the quantiser cap applies at the next key frame; the NVENC native API is deferred (§15). Linux hosts are §23's. A Windows app joining a Windows host has not been run (no second Windows machine), so the Windows app's sound has not been heard from one either.

### 21.14 Measurements

Measured on one PC (build `755d1173`, 2560x1440 at 480 Hz, window 1280x800, joined over Tailscale with wired media, the owner possibly using the PC), diagnostic only, in [the record](latency.md#step-5-windows-hosts-on-direct):

- **Latency (Electron viewer, Direct version 1 beside a WebRTC peer, against WebRTC alone, five pairs a mode).** `input_to_dm_glass` p50 is 36.7 to 43.8 ms on a solid screen against 65.9 to 75.2 ms for the WebRTC arm's `input_to_display`, and 98.6 to 118.4 ms on a busy pattern against 237.8 to 280.2 ms (all six modes of key, click and move).
- **Latency (the app, Direct version 2, one run a mode).** p50 24.9 to 29.3 ms on solid, 54.2 to 65.2 ms on busy. No WebRTC arm was run on the app.
- **Host CPU.** About 18 to 19% of one core on solid for either arm (Direct a little lower), and about 49 to 59% under Direct against 124 to 134% for WebRTC on busy.
- **`host_stages`** is filled for every Direct run.
- **Confounds.** 6 of 61 Electron runs failed to join (cause not found); one move/solid Direct run had a p99 of 441 ms and another 2 timeouts of 30; no version 2 against WebRTC on one viewer; Windows pairs are never decided by the rule.
- **Found and fixed on the way.** The first run had a picture stall on a solid screen (an early switch from GDI capture); after the fix 0 of 13 valid Direct solid runs stalled, and none in the final run.
- **Not run.** The by-hand checks (both cursor modes, the clipboard both ways, a viewport resize and each quality actuator, the tone challenge), the Windows app to a Windows host (no second Windows machine), removing the grant and `rdx host lan off`, a mode change during a session, a second viewer and the `RDX_DIRECT_MEDIA=0` fallback, a separate LAN-pairing run, sound latency on a Windows host.

### 21.15 Display switching (Windows)

A Windows development host that answers `direct` answers `displays` too (`windows_direct::desktop_service` adds the name to the features it honours). The design is `docs/superpowers/specs/2026-10-09-display-switch-design.md` (§5, "Windows"), the declarations are in `docs/superpowers/specs/CONTRACTS.md`, "Switching between a host's displays"; the messages are in [session signaling](session-signaling.md). It switches among outputs: the capture, the encoder and the input stay one pipeline, re-pointed.

- **The list.** `rdx_win_desktop::list_outputs` enumerates the outputs attached to the desktop with DXGI and reads each one's rectangle in physical pixels, rotation, refresh, scale (`GetDpiForMonitor`, `shcore`) and monitor info. The main display is the primary monitor. An output is selectable only on the adapter that holds the primary output (the one that drives the encoder, §21.1), unrotated and within the frame bound; any other is listed with entry flag bit 3, "not selectable", and a select of it is answered result 1. The key that names an output (the adapter's LUID and the output's device name) stays in memory and is never sent, saved or logged. The pump reads the list when capture's revision rises and every second.
- **Selection.** Capture holds a selected output in place of finding the primary: `rdx_capture_open` and `rdx_capture_recover` take the output key (NULL for the primary) and answer 5 for one that is not attached or is on another adapter. The input identity and the point mapping follow the selected output: the identity is built from it (session id, monitor, device name and rectangle all have to match), and a normalised point maps over its rectangle and then over the virtual desktop for `SendInput` (`rdx_public_move` takes desktop pixels of the output shown). A session that did not settle `displays` selects the primary and follows it as before.
- **The switch.** The same six steps as on a Mac, with these parts: the capture worker stops handing frames to the encoder; `begin_layout()` raises the picture generation; the pump revokes the lease (§21.6) and only then hands capture the loop's newest request, reading the fence under the mailbox's lock; duplication is recreated by the recovery path that exists (`rdx_capture_recover`, the worker's `recreate`) on the encoder's adapter, which gives the output a new generation, a new encoder session with a key frame and a re-bound input worker; the positional gate of §21.6 ("A new picture") waits for a key frame of the new picture captured since the recovery began; then DISPLAY_STATE goes out and the shared loop holds the grant until the viewer's DISPLAY_READY ([input control](input-control.md#display-switching)). The retained buffer is not dropped as on a Mac: the Windows encoder keeps its newest texture while stopped, and a request counts as shown only at the first frame of the new output that went to the encoder, so the key frame at the feed's opening is of the new output. On a still screen Desktop Duplication can deliver no frame for seconds (on the PC a fresh duplication of each of three idle outputs got none in 3 s, and a re-point after a mode change of the shown output failed its 1.5 s bound for it, 2 of 2 runs), so until a new duplication delivers its first frame capture hands the encoder the picture of its GDI look of the output, stamped no earlier than the recreation. A picture of no display opens the feed on the kept texture of the last output shown.
- **Changes under the session.** The selected output unplugged or turned away from identity rotation: the recovery finds no such output and selects the primary (reason 2). A mode change of the selected output: the same sequence on the same output (reason 3, which includes a change of its refresh rate). Another output added or removed: a new list only. Duplication that cannot be recreated for 30 s on the default desktop still ends the session as `capture_failed` (§21.3).
- **Locked desktop.** `can_capture` is whether the shared desktop was shown at the newest reading. While it is false (the lock screen, the secure desktop) a select is answered result 2 at once and nothing switches; the shared machine begins no switch it could not show, takes a new list only once capture runs, and neither the 1.5 s bound of a switch nor the 30 s wait for a display runs meanwhile. The first list is taken at once. The secure desktop alone ends nothing.
- **Not done:** outputs on another adapter, selecting a rotated output, and anything for the WebRTC arm (a version 1 attempt beside WebRTC still captures the primary display and a changed geometry still ends it, §21.12).
- **Tested:** the list's rules (points, scale, turns, flags, which outputs are selectable, which selection capture keeps) and the request serials over plain values in session 0; the switch over a stand-in capture with the real switch machine and the real input pump (`windows_direct::tests`). The native list, open, recovery, identity and move code and the worker's wait for a fed frame have no test in session 0.
- **Hardware, 2026-10-13 (build `f91f38c5`, one PC, partly run).**
  - **Setup.** The host ran in the console session. It was joined from the app on the build Mac over Tailscale, with wired LAN media, as five sessions: one through `rdx join --viewer native --display 2` and four through the hand form with `--stats --display 2`. The host's lifecycle lines were read from its console every 50 ms, and its `dm_` lines from the latency file. Nobody used the PC during the run. A full release gate may have been running on the build Mac.
  - **Outputs.** The PC has three outputs, all on the adapter that drives the primary display and the encoder:
    - the primary: 2560x1440 at 480 Hz;
    - one 2560x1440 at 165 Hz above it, at the negative origin (0,-1440), at 100%;
    - one 3840x2160 at 60 Hz at 150%.

    The host listed three displays. Position 2 in the wire's order is the output above the primary.
  - **A switch to another output (design probe W2).**
    - Asked for by `--display 2` when the first list arrived, the switch was shown 162 to 164 ms after the session's first picture line, in all four sessions it was timed in (reason 1, `requested`; the console was read every 50 ms).
    - The viewer's first statistics line already read `display=2/3` and `size=2560x1440`.
    - The `rdx join` session sent 91 frames in 50 s with 1 key frame (`dm_display_switches=1`, `dm_picture_gen=2`). Since its media attempt was validated after the switch, no frame of the primary went out.
    - Whether any frame of the old output follows a switch made in the middle of an attempt was not checked from the picture.
  - **The shown output turned off (W3).**
    - The output above the primary was turned off while shown (`SetDisplayConfig` without that path, not saved). The host fell back to the primary with reason 2 (`removed`, `displays=2`) 477 ms after the call returned. The viewer showed `display=1/2` and the session went on.
    - Turned on again, the output came back as a new list (`displays=3`), with no switch.
    - Totals: `dm_display_switches=2`, `dm_display_fallbacks=1`, 538 frames, no failed attempt.
  - **A mode change of the shown output (W3): does not do what this section says.** It was run twice: 2560x1440 to 1920x1080 at 165 Hz while that output was shown.
    - The host began a re-point of the same output (`dm_display_switches=3`, `dm_picture_gen=4`). No picture of it was shown: no `reason=geometry` line, and generation 3 was never shown.
    - 1.5 s after the mode change, the bound of a switch, the host fell back to the primary with reason 4: `capture_failed`, at 1.58 and 1.56 s after the call returned. The viewer received no frame for about 2 s and then showed `display=1/3`.
    - Expected was reason 3 on the same output, at the new size. Not looked into further.
  - **Cost of reading the output list.** The once-a-second read is DXGI enumeration, `QueryDisplayConfig` with source names, then each output's refresh, scale and the input desktop. A C# copy of those calls, outside the host, took p50 0.78 to 0.81 ms (p90 0.86 to 0.92 ms, 200 reads each), idle and during a session. DXGI enumeration is about 0.7 ms of it. Its maximum was 1.9 ms in one run and 11.6 ms in another. This was not measured on the host's own pump thread.
  - **Displays turned off by idle.** With the PC idle for about 11 hours, the power plan had turned the displays off. `DuplicateOutput` succeeded on each output, but `AcquireNextFrame` gave no frame in 3 s, not even the first one. Each session then got no picture: 9 attempts, each closed by the viewer after about 1.5 s, `dm_frames=0`, and the app's setup failed after about 30 s. A host from before display switching (`1e103dfe`) did the same. The host does not wake the displays. One input event woke them, and the sessions above ran after it.
  - **Not run:**
    - the lock screen (the run's permission check refused the lock step);
    - a key or button held across a switch, and input to the output with the negative origin (the build Mac's SSH session cannot inject input into the app);
    - a cloned set;
    - a switch back that the viewer asks for;
    - the menu, the pill and the chords by a person;
    - `display_switch_ms` over 20 switches;
    - the third output (left out by the owner's scope).

  Until these runs, the Windows host's display switching stays "implemented, hardware partly run", with the mode-change result above open.

### 21.16 One application's window (Windows)

A Windows development host that answers `direct` answers `app-window` too, as a macOS host does (the app-stream design), but only on a Windows that captures a window by itself: `windows_direct::desktop_service` adds it on the development channel when `can_capture_windows` finds Windows.Graphics.Capture (Windows 10 version 1903 or later: `GraphicsCaptureSession.IsSupported`, `IGraphicsCaptureItemInterop` and a free-threaded frame pool). A host on an older Windows, or of any other channel, settles none and lists none; it never falls back to cutting the window out of the desktop. The wire (`rdx_input::app_window`) and the loop's machine (`rdx_host::app_window`, turned by the shared loop of §21.2) are the Mac's, unchanged. The rules are `rdx_win_desktop::app_window`, pure and tested on macOS; the window reads are its `win.rs` over `native/app_window.cpp`; the window's capture is its `capture.rs` over `native/window_capture.cpp`; the confined input is `public_input.rs`'s; and the host's lane is `windows_direct/app_window.rs`, which the input pump turns.

- **Who may ask, and what is listed.** The list of applications answers a peer the host let in, as on a Mac: an admission question beside the status check (two answers read at a time, a third closed unanswered), off the admission loop, to that peer only and never logged. It holds one entry for each running application with a window the taskbar would show: visible, not cloaked, not owned by another window (or asking for a taskbar button), not a tool window, titled, and not the shell's desktop or taskbar. Entries are by name, each identifier once. The name is the program's file description, else its file name without `.exe`; a Store app's frame window is listed under the app's own program. An application is named by its program's file name in lower case (`notepad.exe`), which APP_OPEN carries as it carries a bundle identifier, and `rdx stream` takes over the LAN as it takes one. A program whose file name has other characters than ASCII letters, digits, `-` and `.` is not listed and cannot be named. The list reads at most 512 windows and says when there are more. Every entry runs: a Windows host launches nothing, so nothing that does not run is listed (a Mac also lists the applications installed in its application folders), and a session for an application that does not run waits for a window and ends as `no_window`.
- **Which window.** The front-most window of that application the taskbar would show and at least 64 points each way at its DPI, else its front-most minimised one, looked for every 100 ms for 10 s from the APP_OPEN. The window found is restored when minimised and asked to the front; Windows may refuse the foreground.
- **Capture.** Windows.Graphics.Capture of that one window (`IGraphicsCaptureItemInterop::CreateForWindow`), the counterpart of a Mac's ScreenCaptureKit filter of one application's windows: the picture is the window's own visual as DWM holds it, so another application's window in front of it, the desktop around it, the taskbar and another output are never in it, at any moment, whatever its z-order. The frame pool is free threaded on a D3D11 device of the capture's own (the default adapter); each picture's content (its `ContentSize`, at the texture's top-left) is copied on the GPU into a texture of the window's size, which goes to the session's Direct encoder through the texture path Desktop Duplication uses (`rdx_win_encoder_submit_texture`), and the encoder converts and scales it as before. An encoder attached gets the newest picture at once. When the window's size changes, the frame pool is made anew at the new size, the next picture is of it, the pump gives the encoder the size fitted into the viewer's box (a new key frame), and the viewer is told the new size; until the first picture, the window's frame is the encoder's size. While the window is minimised, cloaked or unreadable, nothing goes to the encoder (the viewer keeps its last picture) and input lands nowhere. The capture asks for no border where Windows allows it (`IsBorderRequired = false` after `GraphicsCaptureAccess.RequestAccessAsync(Borderless)`, Windows 11), draws the pointer only while the viewer does not draw it itself, as a Mac's `showsCursor` follows the viewer (`IsCursorCaptureEnabled`, Windows 10 2004 and later; before that the pointer is always in the picture), and takes in windows the target owns (`IncludeSecondaryWindows`, Windows 11 24H2 and later). The window's capture closing (`GraphicsCaptureItem.Closed`) ends the session as a closed window does; a frame pool that cannot be made anew ends it as `capture_failed`. Desktop Duplication runs on beside it, holding its output and recreated when lost, for input alone (its binding, §21.6): no encoder is attached to it. When the window moves so that another output holds most of it, duplication is asked to show that output, once for each output it moves to; the picture is unaffected, and input lands nowhere until the new binding. The pump reads the window at its 20 ms tick and when the capture's size changes or it closes, not for each input packet; it lists the outputs only when the window's monitor is another than the one duplicated. A viewer's display select is refused (result 1).
- **What the viewer is told.** Opening once, then shown with the size of the newest picture in points (pixels × 96 / DPI), its scale in hundredths (DPI × 100 / 96), a title bar height of 0 (unknown, as on a Mac) and the title, read with `GetWindowTextW` (which sends no message to another process's window) and cut to 255 bytes; after that only what changed, at most every 250 ms by the shared machine.
- **A size the viewer asks for.** APP_WINDOW_SIZE's points become pixels at the window's DPI, at most the work area's, and the window keeps its top-left unless that would leave part of it off the work area. The move is posted (`SetWindowPos` with `SWP_ASYNCWINDOWPOS`), so a hung application cannot hold the pump. A maximised, minimised or fixed-size window, or one of more rights than the host, is not resized: the host logs `capture_app_window resize=refused fallback=scale` once, and the picture is scaled into the viewer's box.
- **Input.** The input worker of such a session is started aimed (`PublicInputWorker::start_aimed`). A move, a button press, a button release or a wheel step maps the viewer's 0..65535 onto the window's frame, first pixel to last, and goes only where that pixel lies on the output input is bound to and the top-level window there (`WindowFromPoint`) is the window itself, or, while capture takes in the window's own windows (`IncludeSecondaryWindows` set and read back true, Windows 11 24H2 and later), one of its own: one it owns of its own application's process, or a popup of its thread (menus, tooltips, lists that drop down). Input never reaches what the picture does not show: where Windows does not say it takes them in, a version before 24H2 included, those windows take no pointer events. A window another process shows for it, such as a credential prompt, counts as another application's, as on a Mac. A part of the window that another window covers on the PC is shown, since the capture is of the window alone, but takes no pointer events there: they would reach the window in front. Another window there, a point the system names no window for, a point on another output, or no window shown drops a move, a press or a wheel step; a release dropped so is still sent, where the pointer is (the last point that went), so a drag that ends over another window lets go there in the window rather than dropping into the other application. A key press goes only while the window itself is the foreground window, or one of its own windows is while capture takes those in (the rule above for pointer events): the host asks for the foreground first, and a press Windows did not give it is dropped (a Mac posts the press without waiting). The shell's own shortcuts are never posted: a Windows logo key, Print Screen (the snipping overlay), Esc while Ctrl or Alt is held (Start, Task Manager, the next window) and Tab while Alt is held (the window switcher). The release of a key the session holds always goes. A Mac has no such list: there the viewer keeps its own system's shortcuts. The lease, the epoch and the positional gate are §21.6's, except that a new duplication in such a session ends the lease without waiting for a key frame, since the picture did not change.
- **The end.** A window closed (`window_closed`), its application's process ended (`app_quit`), no window within 10 s (`no_window`), and a capture that could not start or failed, or a window shown for 8 s with no frame of it encoded (`capture_failed`). After that the capture stops, nothing more is encoded or taken, and the session ends within 1 s of the state, by the shared machine. Duplication that ends under the session ends it as `capture_failed` (§21.10) without an ended state. `open_failed` is never sent, since nothing is launched.
- **The icon.** For a viewer whose APP_OPEN is of version 2, once the window first shows, a thread of its own draws the program's icon (`PrivateExtractIconsW`) at 64 pixels square, or 32 when that PNG would be over 48 KiB, in straight alpha; an icon without alpha takes it from its mask, and one with neither is made opaque. It goes in APP_ICON chunks. A host that cannot make it logs `app window: the application's icon was not made` and goes on.
- **Logs.** `capture_app_window requested`, `capture_app_window found ms=<n>`, `capture_app_window capture=unavailable` or `capture=failed`, and the resize line; never a name, a file name or a title.
- **Limits.** Menus, tooltips and dialogs that open as windows of their own are in the picture, and take pointer events, only where Windows takes in windows the target owns (Windows 11 24H2 and later; whether a thread's unowned popups such as context menus are taken in has not been seen, and one that is not shows nowhere yet takes its clicks there); before that they are not shown and take no pointer events, so a menu opened from the window cannot be used from the viewer. A part of the window that another window covers on the PC is shown but takes no pointer events there. What Windows.Graphics.Capture gives for a window's rounded corners and for a backdrop material (Mica, Acrylic) has not been seen on a PC. On Windows 10 before 2004 the pointer is always in the picture, and before Windows 11 the capture border is drawn around the window on the PC. A window on an output that duplication cannot show (another adapter, rotated) takes no input there. Two windows of one program are one entry, and a session shows the front-most. Windows' foreground lock can drop key presses until the window is clicked. A hung window goes on being shown. Its title bar's height is not reported.
- **Tested** on macOS (`rdx_win_desktop::app_window::tests`, 13 tests): the list's naming and order; the choice of window and the 10 s wait; a point's pixel; which pointer events (releases included) and key presses go, the window's own windows only while capture shows them and the shell's shortcuts among them; the size asked for; what the viewer is told and when, a resize included; the picture held while the window is off screen or unreadable; each end; the first-frame wait; and the icon's PNG. On Windows the admission answer and who lists applications (`windows_direct::tests`), compiled with clippy only. **Compiled only, for Windows, with clippy:** the window's capture, the native reads, the aimed input worker, the lane and the apps answer. **Not run on a PC**: no window has been listed, captured, shown, resized, clicked, typed into or ended on Windows hardware.

## 22. Version 2 security and release readiness

§14 is written for version 1: an attempt beside a WebRTC peer, its key exchange relayed by the Electron viewer's renderer. This section is the threat model of version 2 (§19 to §21) as a release would ship it, the native RDX app joining a release host, and where each finding of the release security review (2026-10-23, `origin/main` `39de7211`) stands. Version 1 is development-only and stays so: nothing here makes it a release path.

### 22.1 Threat model

Who is trusted. The two ends of an admitted session: a host that let the viewer in, and a viewer the host let in, by Tailscale identity or by LAN pairing ([Tailscale signaling and admission](session-signaling.md)). Each end runs as its OS user; another process of that user can already end or read either, as §14 accepts. There is no renderer: the RDX app's Rust core holds the keys and seals and opens every packet, and its Swift shell sees decoded pictures, sound and the facade's words, never a key.

Who is not. Anyone else who can send, drop, reorder, replay or watch UDP on the LAN, the Wi-Fi or the tailnet, on path or off it; a peer that was refused or never asked; and, for the viewer's memory safety, the host itself: a host that let the viewer in, or one that took the place of the host the person meant (see "Signed acceptances" below), sends authenticated bytes of its choosing into the viewer's parsers and decoders.

| Property | Mechanism |
| --- | --- |
| Keys bound to the admitted session and to the host's addresses | fresh X25519 per attempt, the all-zero shared secret refused; HKDF over a transcript of the session's 32-byte binding, DM_PATHS as sent, DM_OFFER and DM_ANSWER (§19.2). An end with another connection's binding or another list derives other keys and fails its handshake. The DM messages ride the admitted session's own encrypted signaling (§19.8) |
| Confidentiality and integrity | ChaCha20-Poly1305 on every packet, header as AAD, `vflags` 0x80 so a packet of the other version stops at the header checks (§4.3, §19.1) |
| Replay | per-direction packet numbers; a window of 4096 packets moves only after the AEAD succeeds (§4.5). Once an attempt has validated a source, the host keeps two: one for that source on the attempt's own listener, and one for every other source and listener. A packet from elsewhere must be new to both and is recorded in the second alone, so an authenticated copy sent first from another address, or to another of the host's addresses, is answered at most by revalidation, cannot be replayed from there, and never makes the genuine packet a replay; a copy sent after the genuine packet is a replay. A CHALLENGE_ACK from elsewhere is recorded, in both windows, only once its token proved it the answer to that source's CHALLENGE, so a copy sent first from a third address cannot stop a viewer that moved, and that answer cannot move the attempt again later. A move folds the second window into the first, so what the new source sent before it cannot be replayed to the validated path after it (review L5; `copies_sent_first_from_another_address_never_shadow_the_validated_source`, `a_copy_resent_from_another_address_is_a_replay_there`, `a_copied_challenge_ack_sent_first_from_elsewhere_never_stops_a_move`, `a_packet_from_before_a_move_is_a_replay_after_it`, `an_old_answer_resent_after_moving_back_moves_nothing`; `copies_on_another_listener_never_shadow_the_attempts_own` pins that a packet to another of the host's addresses counts as from elsewhere). Accepted as equivalent to dropping packets: an on-path sender that can send as the validated address and races copies of a moving viewer's packets in first, which are taken as the validated source's and so hold off its move while the racing lasts; and a sender that copies every packet first and so always spends the attempt's revalidation budget (REVALIDATIONS_PER_MINUTE), which is per attempt, not per source. Before validation there is one window, and the first copy of a HELLO or CHALLENGE_ACK to arrive is the one taken: an on-path sender that copies the viewer's handshake and races it from another address can delay validation as it could by dropping packets, which is accepted as outside this model |
| Pre-authentication work | header checks and at most one AEAD open per datagram; nothing allocated, answered or logged for a packet that fails (§5.4); forgeries with the right connection id and a packet number ahead of the window change neither end's state, in version 1 and version 2 (review L7; `packets_that_fail_authentication_change_nothing`, `..._in_a_version_2_attempt`) |
| No reflection or amplification by the host | listeners only on the addresses of the newest list the host sent, all its own (§19.4); nothing sent before an AEAD-valid HELLO; replies (PONG, HOST_ACK, GRANT) bounded by what the validated address sent in the last second (§6.5, §19.6); offers budgeted per session (§19.4) |
| What the viewer sends, and where | only to addresses of the host's newest list that pass the on-link or routed rules (§19.5): at most 10 HELLOs to one address and 60 in an attempt; a routed private address that never answers gets at most 12 datagrams by one card in a session; no public or link-local address off-link. `--inside-tailscale` (viewer) and the host's route setting keep media on the tailnet |
| Untrusted media in the viewer | every frame passed AEAD and reassembly first. The HEVC and H.264 parsers and the ingest run under AddressSanitizer and UBSan with at least 100 000 mutated units each, seeded from VideoToolbox's own (review M3; `native/presenter/test-parse.mjs`, gate step `presenter-parse`). AUDIO bodies go through the body parser, the queue, the buffer and libopus (built with `OPUS_HARDENING`) in `crates/rdx-direct-audio/tests/fuzz.rs`, 100 000 random and mutated bodies; and libopus itself, built from the sources `opusic-sys` bundles with AddressSanitizer, UBSan and its own assertions, decodes at least 100 000 real, mutated and random frames as the app calls it (`crates/rdx-direct-audio/sanitizer/test-opus.mjs`, gate step `opus-sanitizer`) (review M2). Decoding itself is VideoToolbox's or Media Foundation's |
| Words a host sends that the viewer shows | an application window's title reaches the shell without the characters that draw nothing or reorder text, the set a computer's name may never hold (review L6; `a_window_title_is_given_without_what_draws_nothing_or_reorders_it`). The app-window feature is development-only on the host besides, on a Mac and on a Windows PC (§21.16) |
| Input authorization | one lane per attempt; the host's `Controller` grants by epoch and lease token, revokes the lease at every attempt end, and never re-sends a grant of an ended attempt's epoch (§19.6) |
| What a release host never does | answer Direct version 1 beside a WebRTC peer, read a Direct media fault or a development user default: tests the gate's `test-host-release` step runs on macOS, and the Windows host's own tests on Windows (review M1, L1, L2). Its build refuses `direct-audio`, so it links no libopus, and `linux-direct-session`; it lists applications, opens an application's window and serves guest links since 2026-10-28, each behind the account's plan (`docs/app-plans.md`); `rdx-direct-media` refuses `sim` and `impair` (review L3). A release Windows host built with `windows-direct-session` serves version 2 as a macOS one does; with `RDX_DIRECT_MEDIA_FAULT`, `RDX_DIRECT_MEDIA_ENCODER=software` and `RDX_DIRECT_MEDIA=0` set it takes no fault, is not forced onto the software encoder, answers no version 1 and still serves version 2 where it has an encoder (`a_release_host_honours_no_development_variable`, Windows only: not run yet on either channel, as nothing of this has been on the PC; its release run, `remote_check.py --machine windows --channel release`, is in the Windows hardware session's plan) |
| The release switch | `RELEASE_SERVES_DIRECT_SESSIONS` (`crates/rdx-host/src/direct_media.rs`) is the one predicate that lets a release host serve `direct` sessions (version 2). It is `true` since the owner's decisions of 2026-10-23: a release host serves version 2 and never version 1, which has its own predicate, development-only whatever the switch says, and reads no development preference to decide either (`a_release_host_serves_version_2_sessions_alone_and_reads_no_preference`). It turns on macOS release hosts and Windows release hosts built with `windows-direct-session`, which the build script allows on every channel; a Linux host also needs `linux-direct-session`, which its build script refuses outside the development channel. The release-channel lane runs a macOS release host's `direct` sessions in its tests (`a_host_that_serves_direct_sessions_settles_quality_on_one_that_asks`, `..._settles_displays_...`, `a_host_answers_audio_only_when_it_was_built_to_send_sound_and_shares_it`, which answers no `audio` there, and `a_host_that_serves_direct_lists_applications_and_settles_one_applications_window`, which settles `app-window` there too) |
| Signed acceptances | a viewer of any channel but development takes a `direct` session over Tailscale only from a host that signed its acceptance with its key (`AdmissionResponse::desktop`, `crates/rdx-session/src/admission.rs`); an unsigned one, from a host whose key it has not pinned, ends as a protocol error (`FailReason::Protocol` in the RDX app) and pins nothing. Every native viewer admits through it: the RDX app on macOS and Windows, its owner's joins for `rdx join`, the Linux app and the phone, whose pinned join required the key already. A development viewer takes an unsigned one as before, and an unsigned `webrtc` session, status or apps list is taken on every channel (`the_first_signed_answer_pins_the_hosts_key_and_only_that_key_stands_for_it_after`, run on both channels, by `test-lan` and `test-lan-release`, which hosted CI runs too). Against a program that holds the host's node this is trust on first use: it is refused wherever the viewer already pinned the host's key, and on first contact a signed answer is trusted and pinned. Over LAN the TLS connection proves the key, and no LAN acceptance carries one (`a_lan_host_answers_a_direct_request_as_over_tailscale_and_sends_no_key`) |
| Third-party code that ships | `deny.toml` and the gate's `cargo-deny` step (cargo-deny 0.20.2, which CI installs and without which the step fails under CI): licences, RustSec advisories, bans and sources of every graph that ships, over the macOS, Windows and Linux targets: the release host on macOS, Windows and Linux, `rdx-startup`, the RDX app on macOS, Windows and Linux, the Electron viewer's bridge and the CLI. The phone app's graph (`apps/ios/rust`) has its licence step (`phone-graph`) but not yet this one (§22.2). The app carries `THIRD-PARTY-NOTICES.md` (libopus, UniFFI, reed-solomon-simd, AMD FSR) and the MPL-2.0 text beside it (`scripts/app/bundle.py`); the app draws in the system faces and bundles no fonts |

Owner decisions (2026-10-23) and accepted risks:

- **Signed acceptances.** A release viewer requires a signed `direct` acceptance (the row above). Before, a viewer with no pinned key for a host took an unsigned one, so a host on the path that the person did not mean to join could serve a session: show the viewer what it chooses and read what the person types to it. Now such a host must hold a key and sign; a viewer that pinned another key for that node refuses it as before, and one that has not pins the key it signed with. A host of any channel but development serves `direct` only while it holds the identity it signs with (`direct_media::answers_direct_now`, asked by the macOS, Windows and Linux hosts' answers): one whose identity did not open, or that let it go after `IDENTITY_CHANGED`, answers a `direct` request `Unavailable`, as a host that serves none, so the viewer falls back as from such a host and is not refused with a protocol error (`a_host_serves_direct_without_its_identity_only_on_the_development_channel`). This host half is held in the full profile only: `test-host-release` is tagged `media`, since every build of the macOS host's Direct code links the prebuilt media library, so the release gate runs it on the build Mac and hosted CI skips it. Over LAN, where TLS proves the key, it answers so too. A host whose identity did not open as it started opens it again beside its loop, 5 s after the failure and then twice as long after each failed retry, up to 5 minutes (`crates/rdx-host/src/identity_retry.rs`, `retries_wait_longer_after_each_failure_up_to_five_minutes`), and from the retry that opens it serves `direct` and names its key in `host-key.json`; an identity let go of after `IDENTITY_CHANGED` is not opened again. Development hosts and viewers are unchanged.
- **Media route default.** "Keep media inside Tailscale" stays off by default on release. A macOS release host listens on its LAN and Wi-Fi addresses during Tailscale sessions and lists them to the viewer, and a viewer away from home sends sealed probes toward them (above): that is what gives LAN-speed media at home. The CLI reference ([Keeping media inside Tailscale](cli.md#keeping-media-inside-tailscale)) and the changelog say so.
- **Phone joins.** Allowed. A host saves the key it signs with in `host-key.json` only where it serves `direct` (`public_host.rs` and `windows_owned.rs` name the key only when `serves_direct_sessions` held as they started), so a macOS release host now names its key and `rdx host up --qr` and the Host tab draw the code-free code for a phone. Nothing on the release channel refuses that join: the CLI and the TUI draw the code on every channel, the host admits the phone by its access rule alone, and the phone's pinned join requires the signed acceptance a release host sends. A Windows release host built with `windows-direct-session` serves `direct` and names its key too; a Linux release host serves no `direct` session and names no key, so no code is drawn for it.
- **Direct version 1 on release.** No: version 1 stays development-only (M1, `only_a_development_host_answers_direct_media_beside_a_webrtc_peer`).
- **libopus is C.** The app decodes a host's AUDIO with it in every build. Its sanitizer test (above) is mutation-based, not coverage-guided.

### 22.2 Release readiness

Where each finding of the release security review stands. `RELEASE_SERVES_DIRECT_SESSIONS` is on since the owner's decisions of 2026-10-23 (above), so macOS release hosts serve `direct` sessions (version 2). The hardware runs below were not made first. The switch also turns on Windows release hosts built with `windows-direct-session`, which their build script allows on every channel and the gate's `cargo-deny` step checks with that feature: such a host serves version 2 while it holds its identity and has an encoder. No release script builds a Windows host yet (`scripts/release/build_rc.py` builds the macOS candidate, `scripts/windows/build_dev.ps1` development builds only), so the build that ships one must name the feature, and the Windows version 2 hardware runs below are still owed. A release Windows host carries no sound: `direct-audio` stays refused. A Linux host serves `direct` only when built with `linux-direct-session`, which its build script refuses outside the development channel.

| Finding | Fix | Held by | Status |
| --- | --- | --- | --- |
| M1: one switch turned on version 1 with version 2 | `direct_answers` decided `sessions` (version 2, the release switch) and `beside_webrtc` (version 1, development only) apart; since issue 402 version 1 is gone from every host and `direct_answers` decides version 2 alone (`serves_direct_sessions`) | `a_release_host_serves_version_2_sessions_and_reads_no_preference`, `the_release_switch_decides_only_off_the_development_channel` | fixed; switch on (2026-10-23); version 1 removed (issue 402) |
| M2: the release app links libopus and UniFFI against the code's claims; no licence or advisory step | audio kept; claims corrected (`rdx-direct-audio`, `rdx-viewer-core`, §20, the audio design); notices for libopus, UniFFI and reed-solomon-simd in the app's resources; `deny.toml` and the `cargo-deny` gate step, which found six RustSec advisories against rustls 0.23.44 and rustls-webpki 0.103.15 (moved to 0.23.46 and 0.103.16); AUDIO fuzzing, and libopus under the sanitizers | `crates/rdx-direct-audio/tests/fuzz.rs`, `crates/rdx-direct-audio/sanitizer/test-opus.mjs`, `scripts/app/test_bundle.py` (`test_the_app_carries_the_third_party_notices_and_the_license_they_name`), gate steps `cargo-deny` and `opus-sanitizer` | fixed. The notices name three crates; every crate the app links that asks for its notice with a binary (most of its MIT, BSD and Apache-2.0 dependencies) needs one too, which a generated full notice (cargo-about or the like) would give: a follow-up. Also a follow-up: `cargo-deny` on the phone app's graph (`apps/ios/rust`), which needs policy first: MPL-2.0 exceptions for `uniffi_bindgen` and `uniffi_udl`, a decision on RUSTSEC-2026-0374 (`basic-toml` unmaintained, reached at build time through `uniffi_bindgen`), and `publish = false` on `rdx-phone`, `stdio-native` and `uniffi-stub` |
| M3: no HEVC mutation fuzzing | `native/presenter/test/parse-mutation-test.mm`: HEVC and H.264, 100 000+ cases each under ASan and UBSan, beside the presenter library so it outlives the Electron viewer | gate step `presenter-parse` | fixed |
| L1: Windows read `RDX_DIRECT_MEDIA_FAULT` on any channel | read only on the development channel | `only_a_development_host_reads_its_fault_from_the_environment`; `a_release_host_honours_no_development_variable`, which reads the build's own environment, has not run yet (Windows only; CI has no Windows job, and `remote_check.py` built development until `--channel release`) | fixed; the release run is owed |
| L2: three encoder knobs without a release guard | `#if RDX_RELEASE_HOST` returns -1 (unset) | `crates/rdx-host/tests/development_defaults.rs` | fixed |
| L3: nothing refused `sim`/`impair` in a release build | `crates/rdx-direct-media/build.rs` refuses both off the development channel | `crates/rdx-direct-media/tests/simulator_guard.rs` | fixed |
| L4: the frame sink was read whole before its size was checked | `struct_size` read alone first; the struct copied only once it is whole | the existing refusal test of a version-1 sink; no runtime test sees the read itself without Miri | fixed |
| L5: authenticated copies from another address could make genuine packets replays | after validation a second window for every other source and listener; a CHALLENGE_ACK from elsewhere recorded only once its token matched; a move folds the second window into the first | `copies_sent_first_from_another_address_never_shadow_the_validated_source`, `a_copy_resent_from_another_address_is_a_replay_there`, `a_copied_challenge_ack_sent_first_from_elsewhere_never_stops_a_move`, `a_packet_from_before_a_move_is_a_replay_after_it`, `an_old_answer_resent_after_moving_back_moves_nothing` | fixed; copies raced against the handshake before validation are out of scope (§22.1) |
| L6: app-window titles not filtered | hidden and reordering characters taken out before the shell sees the title | `a_window_title_is_given_without_what_draws_nothing_or_reorders_it` | fixed |
| L7: the forgery test mostly hit the connection-id check, version 1 only | forgeries carry the attempt's connection id and a packet number ahead of the window; a version 2 world added | `packets_that_fail_authentication_change_nothing`, `..._in_a_version_2_attempt` | fixed |
| Gate: a release-channel host lane | `test-host-release`: `rdx-host --features public-session --tests` under `RDX_BUILD_CHANNEL=release`; `test-lan-release`: `rdx-session --features experimental-lan` under `RDX_BUILD_CHANNEL=release`, the viewer's signed acceptances among them | `docs/release-gate.md` | added |
| Owner decisions: signed acceptances, media route default, phone joins, version 1 on release (2026-10-23) | release viewers require a signed `direct` acceptance; the media route default stays off and is stated in the CLI reference and the changelog; phone joins allowed, nothing refuses them; version 1 stays development-only | `the_first_signed_answer_pins_the_hosts_key_and_only_that_key_stands_for_it_after` (gate steps `test-lan` and `test-lan-release`); `a_host_serves_direct_without_its_identity_only_on_the_development_channel` (`test-host`, `test-host-release`); M1's tests | decided |
| Hardware runs: on-link LAN, mid-session upgrade, a person typing, Windows version 2 host and viewer, Windows Firewall without the rule, a release-signed app with Local Network permission | — | — | not run |

## 23. Linux hosts on version 2

A Linux host (X11, or Wayland on a wlroots compositor: `docs/linux-capture.md`) serves a `direct` session (§19) from the same loop as a macOS or Windows host (`direct_session::run`), so a native viewer (the Mac app, the Windows app, the Linux app) joins it. The host needs the feature `linux-direct-session`, which is built on every channel (a release host serves as the release switch says, as a Windows one does); its build script still refuses `direct-audio` on Linux. A host built without the feature serves no session: since issue 402 it answers every request `Unavailable`, `webrtc` included. Published development CLIs pin a host built with it (`scripts/package_linux_app.py --component host`, the CLI's `linux-host-catalog`), for x64 and arm64. A Linux host never answers version 1 beside a WebRTC peer.

**Evidence.** The units' tests in an arm64 Ubuntu 24.04 virtual machine without a GPU (no VA-API device; openh264 2.4.1 from `libopenh264-7`), and one run end to end in that machine (2026-10-23): a release-profile development host under Xvfb at 1280x720 joined over LAN by the Linux app (`rdx-app-linux --lan <address> --stats`), paired beforehand through the host's own invitation, both coding on openh264. The app presented the host's picture at 1280x720 for 30 s (`fps_presented` 5 to 10 while the screen changed, then the refresh schedule's 1 a second; decode 0.6 to 2.9 ms); the host's lines named "Cisco's openh264 2.4.1 (libopenh264.so.7)", one validated attempt, a wired path offered and taken, 57 frames with 2 key frames (the start's, and one openh264 sent of its own accord, §23.3), 118 grants sent and no failure. An earlier run on FFmpeg's libx264, before FFmpeg was dropped, gave the same picture. The host's WebRTC media library was a stand-in that refuses every call, which a `direct` session never makes. Not run: input reaching the desktop, a GPU, a physical desktop, x86_64, a Mac or Windows viewer joining a Linux host, and Tailscale.

### 23.1 Admission and start

Admission is the session crate's and did not move. The host changes only which transports it offers: in place of `DesktopService::webrtc()` it builds `linux_direct::desktop_service` for each request. It answers `direct` only when all of these hold: the build has `linux-direct-session`, the channel allows it (on development `RDX_DIRECT_MEDIA` is not `"0"`; on any other channel the release switch is on and the host holds its identity), and the host has an H.264 encoder (§23.3), all settled once as the host starts (`serves_direct_sessions`). It honours `input`, `viewport`, `cursor` (§23.7), `quality`, the clipboard feature and, while it shares sound, `audio` (§23.10); it answers no `displays` and no `app-window`. Anything else answers `webrtc` exactly as before.

The host's identity is now opened as the host starts, before the desktop is checked and before it listens on Tailscale. With it, the key goes out signed in the acceptance of a `direct` session over Tailscale, and `host-key.json` names the key only on a host that serves `direct` (a phone joins only such a host); the key admits nobody. The host drops it, with one line, when LAN hosting's store turns out to hold another key, as before.

### 23.2 The loop and its threads

A `direct` session runs on a thread of its own, `rdx-linux-media`, with a current-thread runtime that the loop alone uses; the loop that serves connections waits for it and tells it when the host stops. The host's one X11 desktop (`rdx-x11`, `docs/linux-capture.md`), which the loop that serves connections owns, gives the pictures and takes the input. The session opens the desktop's link as it starts and closes it as it ends; the host then waits for the link to retire before it admits another session, as after a WebRTC session.

The session's pump, `rdx-linux-direct-pump`, wakes on input and every 4 ms: it takes the desktop's newest picture, scales it (§23.4) and hands it to the encoder, hands waiting input to the desktop (§23.6) and keeps the desktop's newest grant for the loop. Every method the loop calls on the session's state answers at once and takes brief locks only. A picture the same as the one before (byte for byte, at the same size) is not handed on: a still screen is kept fresh by the refresh schedule (§8.3). The pump starts before the session's encoder is installed, so a picture that came before it is handed to it once it is: the desktop gives a still screen once.

### 23.3 Encoder

The encoder (`direct_media/linux.rs`) is chosen once per process: the GPU's H.264 encoder through VA-API (`rdx-vaapi`) wherever one opens, else Cisco's openh264 in software, the system's own copy opened at run time through `rdx-openh264` (`direct_media/linux_openh264.rs`). The host's and the app's media paths ship no codec and link none: RDX only loads an openh264 that the user installed through their OS's packages, and never downloads Cisco's binary or bundles one (issue #247, the owner's decision D4). The `agent-mcp` feature's headless driver (`rdx-agent`) also decodes with this crate on Linux, and with the system's decoder elsewhere; only its tests build openh264 from source. FFmpeg is deliberately not used: distributions build their `libavcodec` with GPL code (libx264), and RDX keeps out of that licence; openh264 is BSD-licensed. `rdx-openh264` opens `libopenh264.so.8`, then `libopenh264.so.7`, and takes a library only when `WelsGetCodecVersionEx` names one of the releases whose own tagged headers were checked for that file name: 2.6.0 in `.so.8`; 2.3.1, 2.4.0, 2.4.1 and 2.5.0 in `.so.7`. A release line is not trusted by its file name: a patch release nobody checked (2.4.2, 2.6.1) is refused until its headers are dumped and it is added. The structures' sizes and offsets are asserted at compile time from that dump (`crates/rdx-openh264/abi/offsets.c`), and the crate does not build for a 32-bit target. A stand-in without the codec is refused: Fedora's `noopenh264` makes no encoder or decoder, and a library whose decoder decodes nothing from a key frame of RDX's own, or whose encoder outputs nothing, is refused as well. A library that was taken is kept for the process; where none was, the next encoder or decoder looks again, so openh264 installed while the app runs is found at its next session (the host settles its encoder once, as it starts). The Linux app decodes with the same crate, and refuses a picture larger than H.264 allows (level 6.2's MaxFS, and neither side over sqrt(8 x MaxFS) macroblocks, as the VA-API decoder's SPS reader takes it); openh264's own SPS reader (2.6.0's source) also refuses one beyond level 5.2 before it decodes. A host without either serves no `direct` session and says once in its output why each was not taken and what to install (the GPU's VA-API driver, or Cisco's openh264 2.3 to 2.6: `libopenh264-7` on Debian and Ubuntu, `openh264` on Fedora and Arch). `RDX_DIRECT_MEDIA_ENCODER=software` makes a development host skip VA-API. As a session's encoder starts, the host log names it ("direct media: this session encodes with Cisco's openh264 2.4.1 (libopenh264.so.7)").

- **Contract.** Each encoder here is synchronous, one picture in and its access unit out, so the Direct encoder contract around it lives in one engine: the newest picture and a pending one, the admission gate asked before every encode start, the frame-rate cap (§8.6's rules: an early picture waits as the pending one and goes at the end of its interval without a key frame; a refresh within the interval is busy; a refresh that starts spends none of it; a forced key frame is never held), forced key frames, the watchdog (ENCODER_STALL, §8.7, timed from each encode's start, so a start behind a coder that never returns fails too, not only the encode it is stuck in) and the development fault `RDX_DIRECT_MEDIA_FAULT`, read on the development channel only. Its tests drive it over a stand-in coder.
- **H.264 alone**, Annex-B with SPS and PPS before every IDR picture, no B-frames, key frames at a session's start, a new size and on request. The host offers H.264 alone (§3.4).
- **openh264**: realtime screen-content mode, bitrate rate control with a maximum of twice the target (macOS's data-rate limit), one temporal and one spatial layer, one slice, no periodic IDR, no skipped frames (with frame skipping off, the rate control of every release RDX takes never skips, by its source: `CheckFrameSkipBasedMaxbr` and the buffer check are gated on frame skipping, and with one temporal layer at the input frame rate every picture is coded; an output of no picture is a failed encode), no long-term references, one thread, the QP cap as its maximum QP (12 the minimum), BT.709 tags. Screen-content mode keeps openh264's scene-change detection on, so openh264 also sends an IDR picture of its own accord when nearly the whole picture changed (80 % of its 8x8 blocks), which a session takes as any key frame. BGRA is converted to I420 (BT.709, limited range) on the CPU (`rdx_vaapi::bgra_to_i420`).
- **A new rate or QP cap** goes to VA-API before its next picture. openh264 takes a new bitrate and frame rate in the running session before its next picture (`SetOption`), and a key frame on request in place (`ForceIntraFrame`); its QP cap is set only as a session opens, so a new cap waits for the next requested key frame, which then opens a session (a key frame openh264 sends of its own accord does not), as on Windows' software encoder (§8.6). VA-API's QP cap is live at once.
- **Ceilings.** A session on a software encoder encodes at most 30 frames a second and at most 1920 pixels on the long edge (`SOFTWARE_MAX_FPS`, `SOFTWARE_MAX_LONG_EDGE`), the Windows software encoder's guesses, not measured here either.
- **What ran.** Only on arm64 Ubuntu 24.04 in a virtual machine: Ubuntu's openh264 2.4.1 (`libopenh264-7`), and 2.6.0 built from its tag into a folder on the library path. Against each, the tests showed one output for each picture, SPS and PPS before each IDR, P pictures for small changes, a key frame on request, an IDR of openh264's own on a change of the whole picture, a bitrate rise and fall and a frame rate taken in the running session (judged by the bytes coded), every slice within the QP cap (read from the stream's PPS and slice headers), a new cap from the next requested key frame, a key frame of the even-cropped size on a new size, and every access unit decoded back to its picture. The layouts of 2.3.1, 2.4.0, 2.4.1, 2.5.0 and 2.6.0 were dumped from their tagged headers on arm64, and those of 2.4.1 and 2.6.0 also as x86_64 (macOS's x86_64 under Rosetta, whose structure layout is the same 64-bit System V one; not on Linux x86_64). Not run: 2.3.1, 2.4.0 and 2.5.0 as libraries, any library on x86_64, Fedora's real `noopenh264` (its source was read; the tests use stand-ins), and VA-API. The release gate's `test-openh264` and `test-openh264-host` steps run these tests on Linux where openh264 is installed, and say SKIP elsewhere (docs/release-gate.md).

### 23.4 Size, viewport and quality

The pump scales each picture before it is encoded: the display fitted into the viewer's `VIEWPORT` box, composed with the quality scale's long edge when the session settled `quality`, by the rules a Mac captures by (`capture_size_rules.h`, compiled into the host from the one copy, `rdx_host::capture_size`), within the software ceiling, an area average that keeps thin text legible. The sizing state is the Windows host's (`Sizing`, `direct_sizing.rs`, which both hosts build). A new size encodes the newest picture again at it, which opens the encoder's session of that size with a key frame. Capture stays at native size, and input coordinates are normalised to the captured output, so scaling does not touch them. The capture rate is the desktop's fixed 30 frames a second, which the host reports to the quality controller.

### 23.5 Paths and the route

One listener per offered address, as on a Mac, by the portable host runtime. The interface classes come from `getifaddrs` and sysfs (`direct_paths/linux.rs`; the rule, over plain values, is `linux_rule.rs`): Wi-Fi is an interface the kernel's wireless stack drives (`wireless` or `phy80211`); wired is any other Ethernet interface (`type` 1) that broadcasts and is no point-to-point link, bridge or TUN/TAP device, which counts a virtual machine's own Ethernet interface as the host's LAN listener does; everything else is Other, offered only as one of the local Tailscale's own addresses. Only an interface that is up and running counts, loopback never, and an address that two interfaces hold counts for neither. A read that fails is no read. No name or address goes to a log.

A Linux host goes by the saved "keep media inside Tailscale" setting as a macOS or Windows host does, through the same runtime (`media_route.rs`): it starts narrow and says so in its first report, reads the setting each second, narrows at the read that says so and widens only once its report was saved without `inside`. Kept inside, a session admitted over Tailscale is offered the host's tailnet addresses alone; one admitted over LAN is offered all of its addresses either way. The interfaces are read each second while a session is offered lists, away from the loop.

### 23.6 Input and the lease

Input arrives through the one input lane and GRANT (§19.6). The Direct sink pushes into the session's own queue of 24 (moves coalesced, as on Windows), which the pump drains into the desktop while the desktop's own queue holds fewer than 16 packets: the desktop fails at 32, which would stop the host. The desktop's controller issues the grants; the pump keeps one for the loop only while an attempt runs and no attempt ended since it was taken.

At every attempt end the session clears its queue and retires the desktop's link, which drops what waits there and the grant it made, waits for a packet it applies at that moment, releases every held key and button and reaps the input worker; a new link opens at once, at an epoch above every one it granted. Once the end returns nothing of the ended attempt applies. Not run end to end: input from a viewer reaching the desktop, and an attempt's end in the middle of typing.

### 23.7 Cursor

`GetImage` captures the screen without the pointer, so the capture worker reads the pointer with each frame through XFixes (`GetCursorImage`: its image, hotspot, position and serial) and the frame carries it (`rdx_x11::CursorSample`, at most 256 pixels a side, premultiplied ARGB made straight BGRA; a server without XFixes, or a read that fails, gives no pointer and never fails the capture). The host answers `cursor`. The session's cursor relay (`HostCursor`, as on macOS and Windows) is told of each new image by its X serial and sends it as a PNG (`linux_cursor.rs`); while the viewer asks for the remote cursor, and in a session that did not settle `cursor`, the pump draws the pointer into the picture at native size before scaling. A picture whose pixels did not change is encoded again when the drawn pointer moved or changed. Checked on Xvfb: XFixes gave the 16x16 default pointer at the screen's centre. Not run: a viewer's local cursor against a Linux host.

### 23.8 Clipboard

The existing X11 clipboard worker serves `DirectClipboard` through the loop (`docs/clipboard.md`). Not run in a `direct` session.

### 23.9 The latency lines

A Linux host writes the session's `dm_` lines (§11.4) and its bottleneck notes to its own output when the session ends, numbers only, in place of macOS's `os_log` and Windows' file.

### 23.10 Sound

A Linux host built with `direct-audio` shares the computer's sound as a Windows host does (§20.9), through the same module (`direct_sound.rs`) and the same sound setting runtime (`audio_setting.rs`). Capture (`crates/rdx-linux-sound`) records the default output's monitor (`@DEFAULT_MONITOR@`) from the sound server through `libpulse.so.0`, which the system installs and the host opens at run time: PulseAudio answers, and so does PipeWire's pulse server, which every current desktop runs. The stream is 48 kHz stereo signed 16-bit in fragments of 10 ms. Capture runs on a thread of its own and turns the client's main loop every 20 ms at most; it gathers the server's bytes into 10 ms blocks stamped on the host clock (`rdx_direct_media::now_us`). The server hands sound over in pieces of its own period (PipeWire's quantum, 512 to 2048 frames), so the blocks a piece completes are placed back from the moment it arrived, the samples left over for the next block included, 10 ms apart; the next block follows the one before on the same timeline while the two agree within 40 ms, none begins less than 10 ms before the clock, and stamps only rise. Only a server that gave nothing for 100 ms, longer than any such period, has stopped (an output that went idle): blocks of zeros then go on from where its sound ended, up to 100 ms behind the clock, for a second at most, completing the part block first. Why: the first build filled zeros as soon as a turn of the loop heard nothing, and on a PipeWire graph whose quantum is 512 frames the turns came between its pieces, so zeros went in between the samples of one stream: a Raspberry Pi 5 host sent 137.6 blocks a second to a Windows viewer for 33 minutes, which its owner heard as badly distorted sound.

The host asks once as it starts whether capture opens (`can_capture`, at most 6 s), beside the report's first save, as a Windows host does: one that cannot capture (no library, no server, no default output) answers no `audio` and says nothing of the setting. A session that settled `audio` starts capture on a blocking worker beside it and stops it after the loop; a start that fails, a capture fault and a block the feed refuses end the session's sound and never the session, and the host says so once at its end. The sound setting is followed as on Windows: `host_audio` in the report, `rdx host audio` and the interface's Sound row. A host built without `direct-audio` captures nothing and answers no `audio`.

Verified: capture against a PulseAudio 16.1 server with a null output, playing and silent (`RDX_SOUND_TEST=1`), and the host's answer of `audio` by its tests. On hardware (2026-10-30): a Raspberry Pi 5 (Raspberry Pi OS, labwc, PipeWire with only a dummy output, quantum 512 and 1024) hosted a Windows viewer over Tailscale for 28 minutes with a video playing: 99.95 blocks a second, none dropped, capture age 25 ms at p50 and 35 ms at p90, and its owner heard clean sound; the viewer counted 21 of 58,839 packets lost and a 35 ms buffer. `examples/record.rs` in `rdx-linux-sound` records the monitor through the same code and prints the stamps' steps. Not yet run on GNOME, KDE or an x64 desktop.

### 23.11 Behaviour changes

- A Linux development host built with `linux-direct-session` answers `direct` to a viewer that asks for it, in place of `Unavailable`, and names its key in `host-key.json`. A host built without it is unchanged.
- The host's identity is opened before the desktop check, where it was opened after it.
- `rdx-x11`'s `DesktopHandle` gained `queued_input()`.
- Software H.264 is Cisco's openh264 alone, through `rdx-openh264`; FFmpeg is no longer loaded, so a host whose only encoder was FFmpeg's libx264 or libopenh264 now serves no `direct` session until openh264 itself is installed. openh264 takes a new bitrate in the running session, where FFmpeg's encoders waited for the next key frame, and sends an IDR picture of its own when nearly the whole picture changes.
- A Linux app or `rdx` process that found no openh264 looks again at its next encoder or decoder, where it remembered the failure for the rest of the process; one that took a library keeps it.

### 23.12 Limits

One session at a time (a second viewer gets busy); the desktop's 30 frames a second; no display switching, application windows or sound; the software encoder's ceilings and its QP cap taking effect at the next key frame; the media threads at the default priority (raising them needs a privilege an ordinary account does not have); X11, and Wayland only on wlroots compositors (no GNOME or KDE Wayland yet; `docs/linux-capture.md`); on Wayland a viewer asking for its local pointer gets its default arrow, since no Wayland client can read the pointer's image. Not run: VA-API, openh264 other than 2.4.1 and 2.6.0 (arm64), input end to end, a physical desktop, x86_64, a Mac or Windows viewer, Tailscale, and any measurement of latency or load.
