# Development session measurements

The Electron viewer, now retired, wrote a private, bounded journal when the verification runner armed session observation. Everything before [the native viewer's probe and session journal](#the-native-viewers-probe-and-session-journal) describes that retired viewer; it is kept because the viewer core's journal follows the same request rules and envelope. Normal connections do not enable this journal or add a confirmation prompt.

Each schema-3 sample contains independent transport, inbound-video, and presentation results. Transport evidence retains its existing meaning. Video and presentation measurements do not establish authenticated transport, capture permissions, or input delivery.

## Video measurements

The observer selects one primary inbound video stream. Repair streams do not count as primary streams. Multiple possible primary streams produce an unavailable result. The exported identity includes a peer generation, stats ID, SSRC, and codec epoch. The codec epoch changes when the browser's private codec reference changes, including changes within the same codec family. Raw codec references and parameters stay inside the observer.

Decoded dimensions describe the receiver's last decoded frame. Optional byte, packet, frame, QP, freeze, and decode-time fields are null when the browser does not provide them. A malformed supplied value produces an unavailable video result. Missing candidate addresses do not suppress otherwise valid video measurements.

The presentation result records the existing video-frame callback's dimensions and frame count, its monotonic callback time, sample time, current element size in CSS pixels, and device pixel ratio. It belongs to the current peer and video source. Element size includes the area available to the video; `object-fit: contain` can leave unused space. These measurements describe display scaling. They do not establish host capture dimensions or end-to-end frame age.

## Compare samples

Calculate deltas only within the same owner, attempt, window, peer generation, stats ID, SSRC, and codec epoch. Start a new comparison after an unavailable sample, a nonadvancing timestamp, or a regression in an unsigned cumulative counter. Split resolution comparisons when decoded dimensions change.

Received video RTP bitrate is eight times the byte-count delta divided by elapsed seconds. It excludes transport overhead and other session traffic. Decoded frame rate uses the decoded-frame delta over the same interval. QP means require both QP and positive decoded-frame deltas and remain specific to that codec.

Packet loss is signed. A decrease alone does not reset unrelated unsigned counters and must not become a conventional negative loss percentage. Chromium's freeze counters describe its defined rendering intervals; they are not a direct measurement of input latency. These interpretations follow the [WebRTC statistics specification](https://www.w3.org/TR/webrtc-stats/).

## Ownership and bounds

Observation remains limited to an explicitly armed development public launch. The request expires within 90 seconds. One sampling loop permits one pending stats request, a one-second request timeout, and a one-second sampling interval. Each projection examines at most 4096 stats rows.

Preload and the main process validate the sample independently. Main binds accepted observations to the current document, window, and owner attempt. The writer retains the existing private-directory, file-owner, mode, inode, link-count, and append-only checks. Each full journal record is limited to 4096 UTF-8 bytes, with at most 1024 records and a 512 KiB file limit. Capacity reserves space for the closing record.

The request format remains schema 1. New owner journals use schema 3. Historical schema-1 and schema-2 readers retain their exact formats. The installed verification reader requires schema 3 by default, so an older viewer cannot silently satisfy a new measurement run. Socket correlation and listener-recovery checks use the sample's transport result only.

## The native viewer's probe and session journal

Everything above is the retired Electron viewer's. The viewer core of the native viewer ([the native viewer](native-viewer.md)) has its own observation in `crates/rdx-viewer-core/src/{request,journal,probe,observe,ledger,fault}.rs`, with the same request rules and the same envelope, behind the core's `development` feature. That feature needs `RDX_BUILD_CHANNEL=development` (the core's build script refuses it on any other channel), so a release build holds none of it, and it needs a unix target. Its journals hold no name, address, key, path or real input.

**Where.** The viewer's private runtime directory, which the shell hands in through `PlatformServices::observation_directory` as the session starts. The core reads no environment and builds no path. The directory must be a real directory of the account running the viewer with mode 0700; if there is none, or the shell names none, nothing is armed and the session only keeps its frame ledger in memory. The native viewer's shell names its runtime directory (`rdx_control::runtime_dir`: `rdx-development` in the account's own temporary folder on macOS, as [the local endpoints](client-owner.md#where-the-local-endpoints-are) say; the directory `scripts/latency_bench.py` writes its requests into), in a build with its `development` feature only. Nothing but a request file arms anything: a development viewer started with no valid request in that directory writes no journal, and says nothing of it. [The native viewer](native-viewer.md#observation-in-development-builds) has the steps for arming one by hand.

**Requests.** A request is read under the rules of the Electron journal: a regular file of the same owner with mode 0600, one link and at most 1024 bytes, opened without following a link and read through the descriptor that passed those checks. A request that fails any of them, is malformed, or is not armed in time is no request, and nothing is told of why. Both have `schema_version` 1 and exactly the keys below.

| File | Keys | Armed |
| --- | --- | --- |
| `session-journal-request.json` | `run_id` (32 lowercase hex), `expires_at_ms`, `duration_s` (1 to 1800) | `expires_at_ms` between 1 ms and 90 s after the read |
| `latency-probe-request.json` | the request `scripts/latency_bench.py` writes: `run_id`, `expires_at_ms`, `trials` (1 to 500), `input` (`key`, `click` or `move`), `region` (`x`, `y`, `size`, thousandths of the frame, size 4 to 250), `click` (`x`, `y`), `gap_min_ms` and `gap_max_ms` (50 to 5000), `timeout_ms` (250 to 10000), and optionally `settle_ms` (0 to 60000), `require_direct` (a boolean, accepted and without effect: the native viewer has no other path) and `window` (`width` 480 to 3840, `height` 320 to 2160, applied by the shell through `ViewerSession::probe_window`) | `expires_at_ms` between 1 ms and 1800 s after the read, which is also how long the run may last |

**Journals.** `session-journal-<run_id>.jsonl` and `latency-probe-<run_id>.jsonl`, created mode 0600 with `O_EXCL` in the same directory, never over a file or link that is there. Both are append-only files of numbered JSON lines with the envelope `schema_version` 1, `run_id`, `sequence`, `observed_at_ms` (milliseconds since the journal started) and `kind`. A thread of the journal's own writes them from a bounded queue (1024 records for the session journal, 256 for the probe's): a producer never waits, a record that finds the queue full is dropped and counted, and the closing record's `dropped` says how many, without leaving a gap in the sequence. Before each record the writer checks that its descriptor still names the file it created, at the size it wrote, mode 0600 and one link; a changed file ends the journal. The session journal holds records of at most 512 bytes and at most 64 MiB, the probe journal 8192 bytes, 4 MiB and 1100 records, and each keeps 1 KiB for its closing record. A journal ends at its run's time (`expired`), at a limit (`capacity`), or when the session is over (`session_over`); a probe journal also closes with `done` when its run completed and with `viewer_finished` when the run was cancelled.

**Session journal records.**

| `kind` | Fields |
| --- | --- |
| `journal_started` | `build` (`version`, `channel`, `protocol`: the session protocol), `options` (`media_inside_tailscale`) |
| `state` | `state` (`connecting`, `presenting`, `recovering`, `failed`, `ended`) and `reason` (null or the reason's name). `connecting` is written again with the reason a join is made again for, and with null once the host answered |
| `join` | one per join of the host: `try` (counted from 1) and `phase`: `failed` (`reason`, `retry_ms`: the wait before the next join, null when none follows) or `admitted` |
| `attempt` | `attempt`, `phase`: `offered` (`datagram_cap`), `validated` (`path_class`, `routed`: whether a router stands between the viewer and the address, `datagram_size`), `ended` (`reason`, `routed_retreat`: whether this end made the session stop trying routed addresses, `path_class`, `datagram_size`) or `retry` (`reason`, `retry_ms`, null when no offer follows) |
| `frame` | one per final frame (presented, failed, or skipped), at most 240 a second: `attempt`, `frame_id`, `key`, `bytes`, `width`, `height`, `complete_us` (on the core's clock), the stages `recv_first`, `recv_last`, `decoded`, `glass` and, when the host's times are known, `capture`, `encoded`, `sent_first`, `sent_last` in microseconds from `complete_us` (negative before it, null where the stage did not happen), `presented_ms` (the moment on the viewer's clock), `clock_error_us` and `outcome` |
| `stats` | once a second: `rtt_us`, `rtt_min_us`, `bitrate_bps`, `fps_received`, `fps_presented`, `to_decode_us`, `to_present_us`, `loss_events`, `recovered`, `frames_dropped`, `width`, `height`, `datagram`, `path`, `tailscale` (the names of `SessionStats`, shortened to keep a record within 512 bytes) |
| `journal_closed` | `reason`, `dropped` |

**Probe journal records.** `journal_started` (`config`: `trials`, `input`, `gap_min_ms`, `gap_max_ms`, `timeout_ms`, `settle_ms`; `window`), `armed` (`video_width`, `video_height`, `initial` shade, `surface_width`, `surface_height`, `device_pixel_ratio` 1, `native_presenter` `direct_media`), one `trial` per press (`index`, `input`, `outcome`: `ok`, `timeout` or `not_sent`, `expected` shade, `gap_ms`, `frames`, `direct_media` with the answering frame's stages in milliseconds after t0, `matched` `luma` or `none`, `dm_frames_presented`, `dm_frames_slow_present`), `done` (`reason`: `completed`, `cancelled`, `no_responder`, `inactive` or `direct_media_never_presented`; `trials`) and `journal_closed`. The Electron probe's fields that have no meaning here are null (`first`, `settled`, `stats`, `native`), `visible` and `focused` are true, and the present-path stamps `render_ms`, `drawable_ms` and `gpu_done_ms` are null because the presenter reports none through the frame interface. t0 is the moment the first input packet of the trial was handed to the endpoint, on the viewer's clock (`rdx_viewer_now_us`); the host's times are on it by the PING and PONG offset, each with its clock error bound. Only the luma of the probe rectangle is the presenter's (`rdx_frame_sink.sample`).

**Faults.** `ViewerSession::inject_fault("<kind>[:after_ms[:param]]")` arms one fault for the run, never saved: `drop_all`, `drop_ratio` (percent), `size_ceiling` (bytes) and `probe_fail` (a path class code: 1 wired, 2 Wi-Fi, 3 Tailscale, 4 other) with the endpoint, `grant_drop` and `signal_stall` with the core. `after_ms` (up to an hour) counts from an attempt's PRESENTING for the first three and from the call for the others. The presenter's `decode_error` is the presenter's own. An unknown kind, a bad time or a bad parameter is a `FaultError`. A shell's `--fault` argument is how a fault reaches it, which is why none can stay set.

## Verification status

Run the focused checks from the project's `.codex` directory:

```sh
node ../viewer/session-observation.test.mjs
node ../viewer/owner-observation.test.mjs
node ../viewer/transport-observation.test.mjs
node ../viewer/installed-viewer.test.mjs
node ../scripts/test_public_listener_verifier.mjs
python3 -B ../scripts/test_session_observation.py
python3 -B ../scripts/test_selected_socket_observation.py
python3 -B ../scripts/test_remote_public_listener_runner.py
```

These parser, timing, ownership, and consumer tests verify the diagnostic boundaries. The unchanged Electron renderer regression also passed all eight scenarios with sandboxing enabled.

A signed macOS direct-join run verified the observer from viewer revision `e39922d`, using the unchanged native bridge from `933887c`. The candidate passed the installed viewer's full designated requirement before an atomic update that retained the previous app. The public CLI connected through same-owner Tailscale identity without an RDX approval prompt.

The private journal contained 55 samples. After one initial unavailable sample, 54 samples reported H.264 frames at 1112 × 720. The video element measured 1280 × 768 CSS pixels in its window and 1920 × 1080 in fullscreen, at device pixel ratio 1. The frame dimensions stayed unchanged. The viewer therefore enlarged decoded frames in both modes. This establishes receiver dimensions and display scaling for that run.

The reader corroborated the journal writer through its live file descriptor. Toolbar Disconnect closed the attempt intentionally. The CLI and owned host exited with code 0. Local viewer and remote host absence were checked independently, the observation request was removed, and the journal survived cleanup.

The desktop was mostly idle. This run does not establish sustained frame rate, host capture dimensions, text-quality acceptance, or poor-network performance. Those require a repeatable workload and a measured before-and-after comparison. Signed managed-listener and recovery verification with schema 3 remain pending.
