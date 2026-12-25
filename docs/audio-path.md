# System audio in development sessions

The macOS development host captures system audio with ScreenCaptureKit and sends stereo Opus over WebRTC, which the retired Electron viewer played. A real two-Mac session passed a six-step stereo tone challenge, video, keyboard, pointer, mute, volume, and clean disconnect. Sessions of a host started with `rdx host` run the same sender code (`send_admitted` in `development_session.rs`) and share sound by the host's audio setting (`rdx host audio`).

The same capture also feeds the native app over Direct (version 2) as Opus in its own UDP packet, with no libwebrtc in between; that path is [below](#direct-audio-the-native-app) and in `docs/direct.md` §20. Everything under "Capture and transport", "Viewer controls", "Verify the real path" and "Encoder admission" describes the WebRTC path to the Electron viewer.

## Capture and transport

ScreenCaptureKit captures 48 kHz stereo audio through the selected display's capture stream. It excludes audio from the host process. The adapter accepts packed PCM16 or Float32, either interleaved or planar. It checks buffer sizes and timestamps, converts to interleaved PCM16, and supplies borrowed ten-millisecond blocks. Rust copies each block before the callback returns. Invalid formats stop capture through the existing cleanup path.

Rust's `StereoPcm10ms` contains 960 signed samples and a positive monotonic timestamp. The capture mailbox holds at most four blocks and discards blocks waiting there longer than 40 milliseconds. It keeps the surviving blocks in order, preserving consecutive samples from capture callbacks that deliver twenty milliseconds at once. Submission follows a ten-millisecond deadline. Small scheduling delays retain the existing cadence; a missed period resets the deadline without a burst of catch-up submissions.

The C++ source synchronously supplies borrowed samples to libwebrtc's audio track sinks. The pinned sender copies them into audio frames before returning. ABI version 5 and later require capture timestamps in the macOS host clock. The native adapter converts each sample's presentation time from `SCStream.synchronizationClock` to `CMClockGetHostTimeClock`. Both that clock and pinned libwebrtc use `mach_absolute_time`. The source preserves the timestamp, so a delayed first sample remains old. The direct source disables recording initialization and bypasses microphone audio processing. The dummy audio device remains in place. [Apple stream clock](https://developer.apple.com/documentation/screencapturekit/scstream/synchronizationclock).

The receiver requests `stereo=1` for Opus in its locally generated offer. Electron rejects that altered parameter through `setCodecPreferences`, so the viewer updates only the local audio section before `setLocalDescription`. A probe of the actual Electron runtime verified that stereo survives and other sections retain their values.

## Viewer controls

The viewer plays the received track in a separate audio element. Mute and volume affect that element. A rejected playback request offers a user-triggered retry. Track, playback, and connection state determine the displayed status. Disconnect pauses playback and removes the stream and listeners. The video element stays muted to prevent duplicate playback.

## Verify the real path

From the project's `.codex` directory, add `--audio` to the [two-Mac captured-video command](video-path.md#two-mac-captured-video-verification). Use the matching ABI version 6 host and native library, the built viewer, and the authorized SSH inventory. The earlier integration results below used ABI version 4. ABI 6 installed-session coverage remains pending.

The runner stages a finite, quiet stereo WAV with a randomized sequence of tone pairs. It waits until the actual received track is ready for observation, then starts an owned `afplay` process on the host. A Web Audio analyser reads the received track in memory. No microphone, received PCM recording, or system volume change is used.

Require all six steps in order with separate left and right tones, actual mute and volume actions, advancing playback and video, natural playback-process exit, authenticated host shutdown, and confirmed capture cleanup. Silence, incorrect frequencies, a missing channel, and mono upmix must fail detection. Keep the complete report in ignored evidence.

The audio-only integration passed with 1,450 captured audio blocks, 1,433 submitted blocks, and all six detected steps. Nine blocks were dropped by the capture mailbox. Shutdown discarded remaining buffered work. The probe retained scalar observations only and closed its audio context. All owned remote processes exited and their scratch files were removed.

A combined session also passed video, all nine input actions, audio, and both clipboard directions. Both original clipboards were restored. The host captured 1,912 audio blocks and submitted 1,888, with 16 capture-mailbox drops. It submitted 562 video frames. Every owned child exited zero, input ended neutral, and remote scratch was removed.

An earlier combined run completed audio and clipboard transfers but failed because the synthetic desktop received an unsupported key. The event occurred while the verifier was only observing audio. Its source was not recorded, so it remains unexplained. The target now records a rejected key's type, code, and source process without recording characters. The runner records the actual host process separately and aborts further toolbar actions if the target has exited. The repeat passed with the original strict shutdown requirement.

The verifier proves received stereo content and the audio element's mute, volume, playback state, and advancing time. It does not measure physical speaker output or the post-volume waveform. The detector's 27 synthetic cases and the remote runner's ten mocked process cases supplement the real run; they do not replace it.

## Encoder admission

The pinned `ChannelSend` patch gives each desktop audio sender one replaceable waiting frame and one frame being encoded. A drain task carries no PCM and processes one frame before yielding. Control tasks retain their order. The factory enables this policy through its owned `FieldTrialsView`; other factories retain the upstream path.

The two retained `AudioFrame` objects contain 30,720 bytes of sample arrays. A synchronous incoming frame can temporarily add a third array, for 46,080 bytes, plus object overhead. Codec buffers, encoded packets, and other queues are separate from this bound.

Before encoding, the sender rejects capture age or queue residence over 100 milliseconds. It checks capture age again when encoding returns a packet and when the worker receives that packet. A capture gap advances RTP time and resets ACM before admitting more PCM, preventing an old partial Opus packet from mixing with fresh input. Stop closes admission and discards waiting PCM. A generation check rejects packets posted before a stop if the sender restarts before those tasks run.

Build the probe with the same pinned patch and run it from `.codex`:

```sh
python3 ../scripts/verify_audio_admission.py --probe /absolute/path/to/audio_admission_probe --evidence evidence
```

Keep the build receipt alongside the report. The runner records the executable, source, manifest, and patch hashes, enforces a 30-second process deadline, and retains output after cleanup. The native probe uses real task queues, ACM, and Opus with synthetic PCM. Its baseline disables the policy to demonstrate queue growth. No desktop, microphone, or received audio recording is used.

All ten native cases passed in 7.12 seconds. The parked baseline retained 64 tasks; the enabled sender posted one drain. A 750-millisecond encoder stall retained at most two frames. The checks also verified factory policy propagation, first-sample age, stale packet rejection, partial-packet reset, capture gaps, rounding jitter, invalid timestamps, fast restart, missing encoders, and cleanup. Sustained overload kept maximum observed encoder-entry age at 15 milliseconds and sent verified fresh RTP after the stall ended.

The overload run transmitted only one packet while each ten-millisecond encode call took 25 milliseconds. This proves bounded retention and recovery, not continuous audio under that load. A previous probe failed its cancellation check because macOS retains a cancelled delayed task until its dispatch deadline. The corrected finite case verifies eventual callable destruction after that deadline, no invocation, and the correct task-queue identity during destruction.

The first signed integration exposed a separate capture backlog. A private diagnostic build measured every block arriving at the encoder 109 to 157 milliseconds after capture, while the encoder queue added at most three milliseconds. The original ten-block capture FIFO kept this backlog through normal paced submission. Reducing it to four blocks and a 40-millisecond residence limit brought observed capture age to 59 to 98 milliseconds. All 1,907 submitted blocks reached encoding in the measured repeat. Six packets became stale afterward and were rejected. The repeat passed all six stereo steps, video, input, clipboard transfers and restoration, and shutdown. These are observations from one session, not maximum-age guarantees for all machines or networks.

The final normal signed build also passed the complete two-Mac session after removing the diagnostic library. It submitted 1,923 audio blocks and 573 video frames. All six stereo steps passed with zero detector resets. Both original clipboards were restored, every owned session process exited, and remote scratch was removed. The installed apps retained their existing grants through the compatible updates.

## Remaining limits

An encoder that never returns still prevents the upstream stop barrier from completing. Tests can prove shutdown after releasing a finite stall; they cannot establish cancellation of a hung codec. Pacer residence, receiver buffers, physical playback age, sustained audio continuity under overload, and poor-network recovery remain separate acceptance requirements.

System audio has only been verified on the available arm64 Macs. Windows, Linux, other audio routes, permission revocation, and distribution builds still require verification. No public-release or universal permission-continuity claim follows from this development run.

## Direct audio: the native app

The macOS app plays the host's system sound over Direct version 2 (`docs/direct.md` §20; design in `docs/superpowers/specs/2026-10-07-direct-audio-design.md`). Development and release builds alike (0.2.0-rc.1 hosts were built without it). A Windows host built with `direct-audio` shares its sound over Direct too, captured by WASAPI process loopback instead of ScreenCaptureKit ([direct.md §20.9](direct.md#209-the-windows-host); no session carrying it has run on hardware yet), and shares none over a WebRTC peer. The Windows app plays it too, through WASAPI ([native-viewer.md](native-viewer.md), "Sound"; compiled, not yet run on a PC).

- **Capture** on a Mac goes into the same four-block, 40 ms mailbox as above. Since issue 171 a development host takes a Direct session's sound from a Core Audio process tap (System Audio Recording permission, macOS 14.2 and later, its own process left out) and uses the ScreenCaptureKit adapter above only when it gets no tap; the host says which (`audio_capture source=`, `dm_audio_source`; [the host](macos-host.md#system-sound-from-a-core-audio-tap)). The tap has not run on hardware yet. The Direct lane takes blocks from the mailbox on a thread of its own, encodes each as a 10 ms Opus frame and seals it as an AUDIO packet; no libwebrtc audio sender, pacer or jitter buffer is on the path. The host's own process audio is still excluded.
- **Capture delivery** is the largest part of the latency. A diagnostic host build measured the age of a block at the Rust callback (now less its capture time): p50 about 31 ms, p90 42 to 46 ms, at most 107 ms on a busy desktop, with 93 % of deliveries bringing two blocks at once and 100 blocks a second. That 31 ms was measured another way and is not comparable to the 51 ms below ([the levers](latency.md#audio-latency-levers-issue-171-2026-10-13)). At the Direct lane's encoder, in the step 4 hardware runs, the age was p50 51 ms, p90 62 ms, at most 70 ms. The 20 ms between the two was read then as the mailbox and the thread's wake; issue 171 split it on the host (`dm_audio_callback_age_us`, `dm_audio_mailbox_us`) and found otherwise: the block's age at the callback is itself 51 ms at p50 and the mailbox holds it 0.2 ms. ScreenCaptureKit hands over 960 frames (two blocks) at a time, on a 1024-frame rhythm of about 21.3 ms, and a buffer's newest sample is 26 to 50 ms old when it arrives, in a sawtooth; the host adds less than a millisecond at the median ([the record](latency.md#audio-latency-levers-issue-171-2026-10-13)). Capture to playout over a wired LAN was p50 116.2 ms, 60 ms above the design's initial target ([the record](latency.md#step-4-direct-audio-2026-10-11)).
- **The host's setting.** `rdx host audio on|off` (and `--audio`, `--no-audio`) covers this path and the WebRTC path alike. Off, the capture stream gives no audio callback to a new session, and an open session's blocks are discarded before the encoder or `submit_audio`. A diagnostic run showed the Electron viewer ignores a host that stops submitting audio: its toolbar keeps saying audio is playing, nothing recovers and the session stays, so a WebRTC session gets no sound-off notice. The host therefore submits nothing and no silence.
- **Verifying it.** The core's audio probe (a development build, own request and journal `audio-probe-*`) detects the same six-step tone challenge as `scripts/audio_challenge.mjs` and keeps scalars only; the bench arms it and records capture to playout from the session journal. Neither records, stores or commits any sound. The click-lag comparison with WebRTC, which needs a third device and a microphone in the room, was not run.
