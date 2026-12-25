//! Direct v2 viewer microphone forwarding against a real in-process host end:
//! feature negotiation (`FEATURE_MICROPHONE`), default-OFF invariant across connect,
//! reconnect, display switch, and interruption, Skydive `⌃Space` race guard (`Active`
//! strictly after host `MIC_STATE::Active`), lock-free C capture ABI -> Opus encode ->
//! UDP `0x31` delivery -> `MicDecoder` decode, 3× `FLAG_PAUSE` flush on mute, host
//! refusal/driver-missing handling, and fail-closed protocol checks.

use super::host::{Command, Host, HostOptions};
use super::{wait_for, Viewer};
use crate::facade::*;
use crate::frame_sink::RdxViewerSession;
use crate::mic_port::{
    rdx_viewer_audio_capture, rdx_viewer_audio_input_level,
    rdx_viewer_session_release_audio_input_port,
};
use rdx_direct_audio::{decode_mic_body, MicDecoder, MIC_FRAME_SAMPLES};
use rdx_input::mic::{
    MicHostState, MicRequestFlags, MicRequestState, MicState, MicStateFlags, KIND_MIC_STATE,
};
use rdx_session::{FEATURE_DISPLAYS, FEATURE_MICROPHONE};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct CaptureDevice {
    port: *mut RdxViewerSession,
    sample_cursor: u64,
}

impl CaptureDevice {
    fn new(session: &Arc<ViewerSession>) -> Self {
        let port = session.clone().mic_port_handle();
        assert_ne!(port, 0);
        Self {
            port: port as usize as *mut RdxViewerSession,
            sample_cursor: 0,
        }
    }

    /// Pushes one 20 ms 440 Hz mono frame through the exported C capture ABI.
    fn push_tone_20ms(&mut self) {
        let mut pcm = [0.0f32; MIC_FRAME_SAMPLES];
        for (i, sample) in pcm.iter_mut().enumerate() {
            let t = (self.sample_cursor + i as u64) as f32 / 48_000.0;
            *sample = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
        }
        self.sample_cursor += MIC_FRAME_SAMPLES as u64;
        let now_us = crate::clock::now_us();
        // SAFETY: `self.port` is a retained mic port handle and `pcm` holds `MIC_FRAME_SAMPLES` f32s.
        let pushed = unsafe {
            rdx_viewer_audio_capture(self.port, pcm.as_ptr(), MIC_FRAME_SAMPLES as u32, now_us)
        };
        assert_eq!(pushed, MIC_FRAME_SAMPLES as u32);
    }

    fn level(&self) -> f32 {
        rdx_viewer_audio_input_level(self.port)
    }
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        let released = rdx_viewer_session_release_audio_input_port(self.port);
        if !std::thread::panicking() {
            assert_eq!(released, 0);
        }
    }
}

struct MicWatcher(std::sync::Mutex<Vec<MicUiState>>);

impl MicWatcher {
    fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(Vec::new())))
    }
}

impl MicEvents for MicWatcher {
    fn on_mic_state(&self, state: MicUiState) {
        self.0.lock().unwrap().push(state);
    }
}

fn mic_host(auto_answer: Option<MicHostState>, with_displays: bool) -> Host {
    let mut options = HostOptions::default();
    options.features.push(FEATURE_MICROPHONE);
    if with_displays {
        options.features.push(FEATURE_DISPLAYS);
    }
    options.mic_auto_answer = auto_answer;
    Host::start(options)
}

/// Direct v2 mic contract: `FEATURE_MICROPHONE` is negotiated, defaults OFF on connect,
/// stays non-active (`is_mic_active() == false`, `is_mic_ready_for_voice_command == false`)
/// until the host explicitly confirms `MIC_STATE::Active`, delivers real 48 kHz mono PCM
/// through the C capture ABI -> Opus -> UDP `0x31` -> host `MicDecoder`, flushes 3×
/// `FLAG_PAUSE` and sends `MIC_REQUEST::Off` on mute, and counts transmitted packets in stats.
///
/// Regressions caught:
/// - Viewer starting with mic ON or auto-enabling before user action.
/// - Skydive `⌃Space` firing before host confirms `MIC_STATE::Active`.
/// - Broken C capture ABI / Opus encoding / UDP `0x31` framing or missing 3× `FLAG_PAUSE` flush.
#[test]
fn microphone_defaults_off_activates_only_after_host_confirms_delivers_pcm_and_flushes_pause() {
    let host = mic_host(None, false);
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert!(
        viewer
            .session
            .features()
            .iter()
            .any(|name| name == FEATURE_MICROPHONE),
        "FEATURE_MICROPHONE must be requested and settled"
    );

    // Strictly OFF on connect.
    wait_for("mic settled as Off", || {
        viewer.session.mic_state() == MicUiState::Off
    });
    assert!(!viewer.session.is_mic_active());
    assert!(!is_mic_ready_for_voice_command(viewer.session.mic_state()));

    let watcher = MicWatcher::new();
    viewer.session.watch_mic(watcher.clone());

    // Request activation: stays in Starting until host explicitly sends MIC_STATE::Active.
    viewer.session.set_mic_aec_active(true);
    viewer.session.set_mic_enabled(true);
    wait_for("MIC_REQUEST::Active received by host", || {
        host.seen.mic_requests().iter().any(|req| {
            req.state == MicRequestState::Active
                && req.flags
                    == MicRequestFlags {
                        viewer_aec_active: true,
                        prefer_10ms: false,
                    }
        })
    });
    assert_eq!(viewer.session.mic_state(), MicUiState::Starting);
    assert!(
        !viewer.session.is_mic_active(),
        "Skydive race guard: must not report active before host confirms MIC_STATE::Active"
    );
    assert!(!is_mic_ready_for_voice_command(viewer.session.mic_state()));

    // Host confirms Active: now the viewer enters Active and streams captured PCM over 0x31.
    host.send(Command::MicState(MicState {
        state: MicHostState::Active,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    }));
    wait_for("viewer reports MicUiState::Active", || {
        viewer.session.is_mic_active()
    });
    assert!(is_mic_ready_for_voice_command(viewer.session.mic_state()));

    let mut device = CaptureDevice::new(&viewer.session);
    for _ in 0..8 {
        device.push_tone_20ms();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(device.level() > 0.05, "capture meter must track live input");
    assert!(viewer.session.mic_level() > 0.05);

    wait_for(
        "host receives >= 4 Opus MIC_AUDIO packets over 0x31",
        || host.seen.mic_packets().len() >= 4,
    );

    // Decode received UDP 0x31 packets with the real host MicDecoder and verify non-silent audio.
    let mut decoder = MicDecoder::new().expect("mic decoder");
    let mut decoded_peak = 0.0f32;
    let mut out = [0.0f32; MIC_FRAME_SAMPLES];
    for body in host.seen.mic_packets() {
        let (parsed, _codec) = decode_mic_body(&body, false).expect("valid MIC_AUDIO body");
        if !parsed.flags.pause && !parsed.primary.is_empty() {
            decoder
                .decode_20ms(Some(parsed.primary), &mut out)
                .expect("valid Opus mono frame");
            for &sample in &out {
                decoded_peak = decoded_peak.max(sample.abs());
            }
        }
    }
    assert!(
        decoded_peak > 0.1,
        "decoded host PCM should contain the viewer's 440 Hz tone, got peak {decoded_peak}"
    );

    // Mute: worker emits 3x FLAG_PAUSE frames and viewer sends MIC_REQUEST::Off.
    viewer.session.set_mic_enabled(false);
    wait_for("MIC_REQUEST::Off and 3x FLAG_PAUSE received", || {
        let saw_off = host
            .seen
            .mic_requests()
            .iter()
            .any(|req| req.state == MicRequestState::Off);
        let pause_count = host
            .seen
            .mic_packets()
            .iter()
            .filter_map(|body| decode_mic_body(body, false).ok())
            .filter(|(pkt, _codec)| pkt.flags.pause)
            .count();
        saw_off && pause_count >= 3
    });
    wait_for("viewer returns to MicUiState::Off", || {
        viewer.session.mic_state() == MicUiState::Off
    });
    assert!(!viewer.session.is_mic_active());

    // Stats report transmitted mic packets once the sample loop ticks.
    wait_for("SessionStats reports mic_packets_sent", || {
        viewer
            .session
            .stats()
            .mic_packets_sent
            .is_some_and(|n| n >= 4)
    });
    let stats = viewer.session.stats();
    assert_eq!(stats.mic_aec_active, Some(true));

    // Verify both `watch_mic` and `SessionEvents::on_mic` observed the Active transition.
    wait_for("watcher received Active and Off transitions", || {
        let seen = watcher.0.lock().unwrap();
        seen.contains(&MicUiState::Active) && seen.last() == Some(&MicUiState::Off)
    });
    #[cfg(not(feature = "bindings"))]
    assert!(viewer.seen.mic().contains(&MicUiState::Active));
}

/// Default-OFF reset contract: once mic is Active, any reconnect (`LoseConnection`),
/// display switch (`select_display`), OS audio interruption (`mic_interrupted`), or host
/// refusal/error/pause (`DriverMissing`, `HostOff`, `Paused`) MUST immediately disarm the
/// viewer mic and surface the corresponding `MicUiState` without silently resuming.
///
/// Regressions caught:
/// - Hot-mic silently resuming after a reconnect, display switch, or interruption.
/// - Host `DriverMissing` or `HostOff` failing to clear viewer `wanted`.
#[test]
fn microphone_resets_off_on_reconnect_display_switch_interruption_and_host_refusal() {
    let host = mic_host(Some(MicHostState::Active), true);
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);

    // Wait for display list so we can trigger a real display switch.
    wait_for("display list received", || {
        viewer.session.displays().current.is_some()
    });

    // 1. Selecting the already-current display is a no-op (does not switch or disarm mic),
    //    while switching to another display turns an active mic OFF cleanly.
    viewer.session.set_mic_enabled(true);
    wait_for("mic active before display switch", || {
        viewer.session.is_mic_active()
    });
    let current = viewer
        .session
        .displays()
        .current
        .expect("current display settled");
    viewer.session.select_display(current).unwrap();
    assert!(
        !viewer.session.displays().switching,
        "selecting the already-current display must not start a switch"
    );
    assert!(
        viewer.session.is_mic_active(),
        "selecting the already-current display must keep active mic intact"
    );
    let request_count = |state| {
        host.seen
            .mic_requests()
            .into_iter()
            .filter(|req| req.state == state)
            .count()
    };
    let target = if current == 2 { 1 } else { 2 };
    let off_before = request_count(MicRequestState::Off);
    viewer.session.select_display(target).unwrap();
    wait_for("display switch turns mic off", || {
        viewer.session.mic_state() == MicUiState::Off
            && request_count(MicRequestState::Off) > off_before
    });
    assert!(!viewer.session.is_mic_active());
    wait_for("display switch settled", || {
        let list = viewer.session.displays();
        list.current == Some(target) && !list.switching
    });

    // 2. OS interruption turns an active mic OFF with TurnedOffInterrupted.
    let active_before = request_count(MicRequestState::Active);
    viewer.session.set_mic_enabled(true);
    wait_for("mic re-enabled before interruption", || {
        viewer.session.is_mic_active() && request_count(MicRequestState::Active) > active_before
    });
    let off_before = request_count(MicRequestState::Off);
    viewer.session.mic_interrupted();
    wait_for("interruption turns mic off", || {
        viewer.session.mic_state() == MicUiState::TurnedOffInterrupted
            && request_count(MicRequestState::Off) > off_before
    });
    assert!(!viewer.session.is_mic_active());

    // 3. Host Paused and DriverMissing disarm the viewer and surface exact states.
    let active_before = request_count(MicRequestState::Active);
    viewer.session.set_mic_enabled(true);
    wait_for("mic re-enabled before host Paused", || {
        viewer.session.is_mic_active() && request_count(MicRequestState::Active) > active_before
    });
    host.send(Command::MicState(MicState {
        state: MicHostState::Paused,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    }));
    wait_for("host Paused surfaces MicUiState::Paused", || {
        viewer.session.mic_state() == MicUiState::Paused
    });
    host.send(Command::MicState(MicState {
        state: MicHostState::DriverMissing,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    }));
    wait_for(
        "host DriverMissing surfaces MicUiState::DriverMissing",
        || viewer.session.mic_state() == MicUiState::DriverMissing,
    );

    // 4. Reconnect turns an active mic OFF and NEVER auto-re-requests after reconnecting.
    let active_before = request_count(MicRequestState::Active);
    viewer.session.set_mic_enabled(true);
    wait_for("mic re-enabled before reconnect", || {
        viewer.session.is_mic_active() && request_count(MicRequestState::Active) > active_before
    });
    let requests_before = host.seen.mic_requests().len();
    let connections_before = host.seen.connections().len();
    let presenting_before = viewer
        .seen
        .states()
        .iter()
        .filter(|s| matches!(s, SessionState::Presenting))
        .count();
    host.send(Command::LoseConnection);
    wait_for("viewer reconnects to host", || {
        host.seen.connections().len() > connections_before
            && viewer
                .seen
                .states()
                .iter()
                .filter(|s| matches!(s, SessionState::Presenting))
                .count()
                > presenting_before
    });
    wait_for("reconnect leaves mic TurnedOffReconnect", || {
        viewer.session.mic_state() == MicUiState::TurnedOffReconnect
    });
    assert!(!viewer.session.is_mic_active());
    // Allow a brief settle window to verify no auto MIC_REQUEST::Active was sent on reconnect.
    let settle_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_until {
        let new_actives = host
            .seen
            .mic_requests()
            .into_iter()
            .skip(requests_before)
            .filter(|req| req.state != MicRequestState::Off)
            .count();
        assert_eq!(
            new_actives, 0,
            "viewer must never auto-enable mic on reconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Fail-closed protocol contract:
/// 1. When `FEATURE_MICROPHONE` was NOT settled, the viewer reports `MicUiState::Unavailable`
///    and never sends `MIC_REQUEST` even if `set_mic_enabled(true)` is called.
/// 2. When `FEATURE_MICROPHONE` WAS settled, receiving a malformed `0x8d` `MIC_STATE` (unknown
///    state byte or nonzero reserved flag bit) MUST end the session with `FailReason::Protocol`.
///
/// Regressions caught:
/// - Viewer sending `MIC_REQUEST` in an unsettled session.
/// - Viewer silently ignoring malformed `MIC_STATE` frames on the control lane.
#[test]
fn unsettled_stays_unavailable_and_malformed_mic_state_ends_session_with_protocol_error() {
    // Case A: host does NOT settle FEATURE_MICROPHONE.
    let host_unsettled = Host::start(HostOptions::default());
    let viewer_a = Viewer::join(&host_unsettled);
    viewer_a.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer_a.session.mic_state(), MicUiState::Unavailable);
    viewer_a.session.set_mic_enabled(true);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(viewer_a.session.mic_state(), MicUiState::Unavailable);
    assert!(
        host_unsettled.seen.mic_requests().is_empty(),
        "must never send MIC_REQUEST when FEATURE_MICROPHONE is unsettled"
    );
    drop(viewer_a);
    drop(host_unsettled);

    // Case B: host settles FEATURE_MICROPHONE, then sends malformed 0x8d payloads (unknown state
    // 0xfe, and nonzero reserved flag bit 0x80).
    for malformed in [
        vec![b'R', b'D', b'X', b'I', 0x01, KIND_MIC_STATE, 0xfe, 0x00],
        vec![b'R', b'D', b'X', b'I', 0x01, KIND_MIC_STATE, 0x00, 0x80],
    ] {
        let host_settled = mic_host(None, false);
        let viewer_b = Viewer::join(&host_settled);
        viewer_b.seen.wait_for_state(SessionState::Presenting);
        host_settled.send(Command::Control(malformed));
        viewer_b.seen.wait_for_state(SessionState::Failed {
            reason: FailReason::Protocol,
        });
    }
}

/// Retryable host states (`Paused`, `DriverError`) must emit real `Starting` transitions when the
/// user retries activation and emit `Paused`/`DriverError` again if the host re-refuses, so shells
/// waiting on `on_mic_state` never wedge in `.starting` with live capture.
///
/// Regressions caught:
/// - `ui_state_of` staying in `Paused`/`DriverError` while `desired.wanted == true`, suppressing
///   both the `-> Starting` and `Starting -> Paused/DriverError` `MicEvents` notifications.
#[test]
fn retrying_paused_or_driver_error_emits_starting_and_re_refusal_transitions() {
    let host = mic_host(None, false);
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("mic settled as Off", || {
        viewer.session.mic_state() == MicUiState::Off
    });

    let watcher = MicWatcher::new();
    viewer.session.watch_mic(watcher.clone());

    for (host_state, expected_ui) in [
        (MicHostState::Paused, MicUiState::Paused),
        (MicHostState::DriverError, MicUiState::DriverError),
    ] {
        host.send(Command::MicState(MicState {
            state: host_state,
            flags: MicStateFlags {
                accepts_10ms: false,
            },
        }));
        wait_for("host state surfaced", || {
            viewer.session.mic_state() == expected_ui
        });
        watcher.0.lock().unwrap().clear();

        let before_reqs = host.seen.mic_requests().len();
        viewer.session.set_mic_enabled(true);
        wait_for("retry emits Starting transition", || {
            watcher.0.lock().unwrap().contains(&MicUiState::Starting)
                && viewer.session.mic_state() == MicUiState::Starting
        });
        wait_for("retry sends MIC_REQUEST::Active", || {
            host.seen
                .mic_requests()
                .into_iter()
                .skip(before_reqs)
                .any(|req| req.state == MicRequestState::Active)
        });

        // Host re-refuses with the same state: must emit a fresh transition back so shells disarm.
        host.send(Command::MicState(MicState {
            state: host_state,
            flags: MicStateFlags {
                accepts_10ms: false,
            },
        }));
        wait_for("re-refusal transitions Starting -> host state", || {
            let seen = watcher.0.lock().unwrap();
            seen.as_slice() == [MicUiState::Starting, expected_ui]
                && viewer.session.mic_state() == expected_ui
        });
    }
}

/// Default-OFF invariant across reconnect: even if a racing caller invokes `set_mic_enabled(true)`
/// while the session is `Recovering`, the rejoined connection must NOT auto-send
/// `MIC_REQUEST::Active`.
///
/// Regressions caught:
/// - `set_mic_enabled(true)` during `Recovering` leaving `wanted = true` across `Running::new`.
#[test]
fn set_mic_enabled_during_recovering_never_auto_enables_on_rejoin() {
    let host = mic_host(Some(MicHostState::Active), false);
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("mic settled as Off", || {
        viewer.session.mic_state() == MicUiState::Off
    });

    let connections_before = host.seen.connections().len();
    let requests_before = host.seen.mic_requests().len();
    let presenting_before = viewer
        .seen
        .states()
        .iter()
        .filter(|s| matches!(s, SessionState::Presenting))
        .count();
    host.send(Command::LoseConnection);
    wait_for("session enters signaling-lost Recovering", || {
        viewer.seen.states().iter().any(|s| {
            matches!(
                s,
                SessionState::Recovering {
                    reason: rdx_direct_media::Reason::LivenessTimeout
                }
            )
        })
    });
    // Defense-in-depth: while Recovering (not Presenting), no capture port may be retained
    // and set_mic_enabled(true) must not leave wanted=true across rejoin.
    assert_eq!(
        viewer.session.clone().mic_port_handle(),
        0,
        "mic_port_handle must fail closed while session is Recovering"
    );
    viewer.session.set_mic_enabled(true);

    wait_for("viewer rejoins host", || {
        host.seen.connections().len() > connections_before
            && viewer
                .seen
                .states()
                .iter()
                .filter(|s| matches!(s, SessionState::Presenting))
                .count()
                > presenting_before
    });
    let port = viewer.session.clone().mic_port_handle();
    assert_ne!(
        port, 0,
        "mic_port_handle must succeed once back in Presenting"
    );
    assert_eq!(
        rdx_viewer_session_release_audio_input_port(port as usize as *mut RdxViewerSession),
        0
    );
    let settle_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_until {
        let new_actives = host
            .seen
            .mic_requests()
            .into_iter()
            .skip(requests_before)
            .filter(|req| req.state != MicRequestState::Off)
            .count();
        assert_eq!(
            new_actives, 0,
            "rejoin must never auto-enable mic from a recovering-state request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!viewer.session.is_mic_active());
}
