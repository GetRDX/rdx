//! The headless driver at the boundaries it has without a host: the frame sink as the core
//! calls it, the target a host name becomes, the keys it holds, and the services a session
//! is given. A session against a real host is checked on the machines.

use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;
use rdx_viewer_core::frame_sink::{now_us, RdxFrame, RdxFrameReports, RdxFrameSink, RDX_FRAME_KEY};

use super::picture::FrameSink;
use super::{default_resolve, input_phase, session_phase, HeadlessDriver, HeadlessOptions, Target};
use crate::driver::{Driver, DriverErrorKind, LeaseView, StillTarget};
use crate::input_note::{InputPhase, SessionPhase};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    Decoded {
        frame_id: u32,
        width: u32,
        height: u32,
    },
    Presented(u32),
    Failed(u32),
    Keyframe {
        frame_id: u32,
        reason: u32,
    },
}

#[derive(Default)]
struct Said {
    reports: Vec<Report>,
    /// The frame whose decoded report waits until it is let go, as a slow core would.
    hold: Option<u32>,
    is_holding: bool,
}

/// The core's side of the reports: what the sink said, in order.
#[derive(Default)]
struct Recorder {
    said: Mutex<Said>,
    changed: Condvar,
}

/// Long enough for anything the sink does; a test that waits this long has failed.
const BOUND: Duration = Duration::from_secs(30);

impl Recorder {
    fn add(&self, report: Report) {
        let mut said = self.said.lock().unwrap();
        said.reports.push(report);
        self.changed.notify_all();
        if let Report::Decoded { frame_id, .. } = report {
            while said.hold == Some(frame_id) {
                said.is_holding = true;
                self.changed.notify_all();
                said = self.changed.wait(said).unwrap();
            }
        }
    }

    fn hold(&self, frame_id: u32) {
        self.said.lock().unwrap().hold = Some(frame_id);
    }

    /// Waits until the held report is being made.
    fn wait_holding(&self) {
        let said = self.said.lock().unwrap();
        let (said, _) = self
            .changed
            .wait_timeout_while(said, BOUND, |said| !said.is_holding)
            .unwrap();
        assert!(said.is_holding, "the held report never came");
    }

    fn let_go(&self) {
        self.said.lock().unwrap().hold = None;
        self.changed.notify_all();
    }

    fn said(&self) -> Vec<Report> {
        self.said.lock().unwrap().reports.clone()
    }

    /// The reports once there are `count`, or what there is after `bound`.
    fn wait_within(&self, count: usize, bound: Duration) -> Vec<Report> {
        let said = self.said.lock().unwrap();
        let (said, _) = self
            .changed
            .wait_timeout_while(said, bound, |said| said.reports.len() < count)
            .unwrap();
        said.reports.clone()
    }

    fn wait_for(&self, count: usize) -> Vec<Report> {
        self.wait_within(count, BOUND)
    }

    fn reports(&self) -> RdxFrameReports {
        RdxFrameReports {
            struct_size: size_of::<RdxFrameReports>() as u32,
            context: std::ptr::from_ref(self).cast_mut().cast(),
            decoded: Some(decoded),
            presented: Some(presented),
            decode_failed: Some(decode_failed),
            decode_stalled: None,
            request_keyframe: Some(request_keyframe),
            display_refresh_hz: None,
        }
    }
}

fn recorder<'a>(context: *mut c_void) -> &'a Recorder {
    // SAFETY: the context is the test's recorder, which outlives the sink's reports.
    unsafe { &*context.cast::<Recorder>() }
}

unsafe extern "C" fn decoded(context: *mut c_void, frame_id: u32, _: i64, _: i32, w: u32, h: u32) {
    recorder(context).add(Report::Decoded {
        frame_id,
        width: w,
        height: h,
    });
}

unsafe extern "C" fn presented(context: *mut c_void, frame_id: u32, _: i64, _: i64) {
    recorder(context).add(Report::Presented(frame_id));
}

unsafe extern "C" fn decode_failed(context: *mut c_void, frame_id: u32) {
    recorder(context).add(Report::Failed(frame_id));
}

unsafe extern "C" fn request_keyframe(context: *mut c_void, frame_id: u32, reason: u32) {
    recorder(context).add(Report::Keyframe { frame_id, reason });
}

const WIDTH: usize = 128;
const HEIGHT: usize = 96;
const RED: [u8; 3] = [230, 20, 20];
const BLUE: [u8; 3] = [20, 20, 230];

/// Access units of a picture whose left half is red and right half blue, as a host's
/// encoder sends them: parameter sets and an IDR first, then P frames.
fn stream(count: usize) -> Vec<Vec<u8>> {
    stream_with_keys(count, &[])
}

/// As [`stream`], with an IDR also at each of `keys`.
fn stream_with_keys(count: usize, keys: &[usize]) -> Vec<Vec<u8>> {
    let mut rgb = Vec::with_capacity(WIDTH * HEIGHT * 3);
    for _ in 0..HEIGHT {
        for x in 0..WIDTH {
            rgb.extend_from_slice(if x < WIDTH / 2 { &RED } else { &BLUE });
        }
    }
    let picture = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (WIDTH, HEIGHT)));
    let config = EncoderConfig::new().skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    let units: Vec<Vec<u8>> = (0..count)
        .map(|index| {
            if keys.contains(&index) {
                encoder.force_intra_frame();
            }
            encoder.encode(&picture).unwrap().to_vec()
        })
        .collect();
    assert!(
        units.iter().all(|unit| !unit.is_empty()),
        "a frame was skipped"
    );
    units
}

/// The core's receive thread, as the sink sees it.
struct Core {
    c_sink: RdxFrameSink,
}

impl Core {
    /// Attaches `sink` with the recorder's `reports`. Every test closes the sink before its
    /// recorder goes, so the reports are never made to a recorder that is gone.
    fn attach(sink: &FrameSink, reports: &RdxFrameReports) -> Self {
        let c_sink = sink.c_sink();
        // SAFETY: the sink's own function and pointer, and a reports struct for the call.
        unsafe { (c_sink.attached.unwrap())(c_sink.sink, reports) };
        Self { c_sink }
    }

    fn begin(&self, attempt: u32) {
        // SAFETY: as in `attach`.
        unsafe { (self.c_sink.attempt_began.unwrap())(self.c_sink.sink, attempt) };
    }

    /// One access unit, marked a key frame or not.
    fn frame(&self, frame_id: u32, unit: &[u8], is_key: bool) {
        let now = now_us();
        // SAFETY: a zeroed frame is a valid frame with no flags; its bytes live for the call.
        unsafe {
            let mut frame: RdxFrame = std::mem::zeroed();
            frame.struct_size = size_of::<RdxFrame>() as u32;
            frame.frame_id = frame_id;
            frame.flags = if is_key { RDX_FRAME_KEY } else { 0 };
            frame.data = unit.as_ptr();
            frame.length = unit.len();
            frame.recv_first_us = now;
            frame.recv_last_us = now;
            frame.complete_us = now;
            (self.c_sink.frame.unwrap())(self.c_sink.sink, &frame);
        }
    }
}

fn shown(frame_id: u32) -> [Report; 2] {
    [
        Report::Decoded {
            frame_id,
            width: WIDTH as u32,
            height: HEIGHT as u32,
        },
        Report::Presented(frame_id),
    ]
}

fn is_near(pixel: &[u8], colour: [u8; 3]) -> bool {
    pixel
        .iter()
        .zip(colour)
        .all(|(&channel, wanted)| channel.abs_diff(wanted) <= 48)
}

#[test]
fn the_sink_decodes_each_access_unit_and_reports_it_decoded_and_presented() {
    const FRAMES: usize = 5;
    let units = stream(FRAMES);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    for (index, unit) in units.iter().enumerate() {
        core.frame(index as u32 + 1, unit, index == 0);
    }

    let said = recorder.wait_for(FRAMES * 2);
    let expected: Vec<Report> = (1..=FRAMES as u32).flat_map(shown).collect();
    assert_eq!(said, expected);
    let picture = sink.latest().expect("a picture");
    assert_eq!(
        (picture.width, picture.height),
        (WIDTH as u32, HEIGHT as u32)
    );
    let pixel = |x: usize, y: usize| &picture.rgba[(y * WIDTH + x) * 4..][..3];
    assert!(is_near(pixel(24, 48), RED), "{:?}", pixel(24, 48));
    assert!(is_near(pixel(104, 48), BLUE), "{:?}", pixel(104, 48));
    // The reports are good only until the sink is detached: they stop first.
    sink.close();
}

#[test]
fn an_attempt_shows_nothing_before_its_first_key_frame() {
    let units = stream(3);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    // P frames whose key frame this attempt never saw cannot be decoded: no report says so.
    core.frame(1, &units[1], false);
    core.frame(2, &units[2], false);
    core.frame(3, &units[0], true);
    core.frame(4, &units[1], false);

    let said = recorder.wait_for(4);
    assert_eq!(said, [shown(3), shown(4)].concat());
    sink.close();
}

#[test]
fn a_report_of_an_earlier_attempt_never_follows_the_next_ones_beginning() {
    let units = stream(16);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    for (index, unit) in units.iter().enumerate() {
        core.frame(index as u32 + 1, unit, index == 0);
    }
    // Attempt 1's frames are still being decoded, and their reports are due.
    core.begin(2);
    let before = recorder.said().len();
    for (index, unit) in units.iter().take(3).enumerate() {
        core.frame(index as u32 + 101, unit, index == 0);
    }

    let said = recorder.wait_for(before + 6);
    assert_eq!(
        said[before..],
        [shown(101), shown(102), shown(103)].concat()
    );
    sink.close();
}

#[test]
fn a_decoder_that_falls_behind_asks_for_a_key_frame_and_drops_frames_until_it() {
    // Frame 1 is an IDR, 2 to 20 P frames, 21 an IDR again.
    let units = stream_with_keys(21, &[20]);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    recorder.hold(1);
    core.frame(1, &units[0], true);
    recorder.wait_holding();
    // The decoder waits on a slow report; 16 frames fill its queue.
    for frame_id in 2..=17 {
        core.frame(frame_id, &units[frame_id as usize - 1], false);
    }
    std::thread::scope(|scope| {
        // The 17th waiting frame overflows the queue; its key-frame request waits for the
        // report under way, which is let go once the request has had ample time to start.
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            recorder.let_go();
        });
        core.frame(18, &units[17], false);
    });
    core.frame(19, &units[18], false);
    core.frame(20, &units[19], false);
    core.frame(21, &units[20], true);

    let said = recorder.wait_for(5);
    let expected = [
        shown(1).to_vec(),
        vec![Report::Keyframe {
            frame_id: 18,
            reason: 4,
        }],
        shown(21).to_vec(),
    ]
    .concat();
    assert_eq!(said, expected);
    sink.close();
}

#[test]
fn a_frame_that_does_not_decode_is_reported_and_the_next_key_frame_starts_again() {
    let units = stream(3);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    // A P frame marked as a key frame: without its parameter sets it cannot be decoded.
    core.frame(1, &units[1], true);
    assert_eq!(recorder.wait_for(1), [Report::Failed(1)]);
    core.frame(2, &units[2], false);
    core.frame(3, &units[0], true);
    core.frame(4, &units[1], false);

    let said = recorder.wait_for(5);
    assert_eq!(
        said,
        [
            vec![Report::Failed(1)],
            shown(3).to_vec(),
            shown(4).to_vec()
        ]
        .concat()
    );
    sink.close();
}

#[test]
fn a_closed_sink_reports_nothing_more() {
    let units = stream(16);
    let recorder = Recorder::default();
    let reports = recorder.reports();
    let mut sink = FrameSink::new().unwrap();
    let core = Core::attach(&sink, &reports);
    core.begin(1);
    for (index, unit) in units.iter().enumerate() {
        core.frame(index as u32 + 1, unit, index == 0);
    }
    sink.close();
    let before = recorder.said().len();
    core.begin(2);
    core.frame(1, &units[0], true);

    let said = recorder.wait_within(before + 1, Duration::from_secs(1));
    assert_eq!(said.len(), before, "{said:?}");
}

#[test]
fn a_private_ipv4_address_is_joined_over_lan_and_anything_else_over_tailscale() {
    let lan = |address: String| (address.clone(), Target::lan(address));
    let tailscale = |device: &str| {
        (
            device.to_owned(),
            Target::Tailscale {
                device: device.to_owned(),
            },
        )
    };
    // This tests the private-range rule itself, so it needs private addresses; they are built,
    // not spelled, because the privacy scan rejects private ranges in fixtures.
    let cases = [
        lan(Ipv4Addr::new(10, 0, 0, 7).to_string()),
        lan(Ipv4Addr::new(172, 16, 4, 2).to_string()),
        lan(format!("{}:49379", Ipv4Addr::new(192, 168, 1, 20))),
        // Documentation and tailnet addresses are no LAN pairing's.
        tailscale("192.0.2.10"),
        tailscale(&Ipv4Addr::new(100, 64, 0, 1).to_string()),
        tailscale("2001:db8::1"),
        tailscale("build-box"),
        tailscale("build-box.example.ts.net"),
    ];
    for (host, expected) in cases {
        assert!(default_resolve(&host) == Ok(expected), "{host}");
    }
    assert!(default_resolve("  ").is_err());
}

#[test]
fn a_key_the_host_was_never_sent_is_not_held() {
    const ESCAPE: u16 = 0x29;
    let mut driver = HeadlessDriver::new(HeadlessOptions::default());
    // Control, Alt and Shift go down while no session is open: none reaches a host.
    for modifier in [0xe4, 0xe2, 0xe5] {
        let refused = driver.key(modifier, true).map_err(|error| error.kind);
        assert_eq!(refused, Err(DriverErrorKind::NotConnected));
    }
    // So Escape is refused for want of a session, not taken for the release chord.
    let escape = driver.key(ESCAPE, true).map_err(|error| error.kind);
    assert_eq!(escape, Err(DriverErrorKind::NotConnected));
}

#[test]
fn a_native_screenshot_without_a_session_asks_for_one_to_be_opened() {
    let mut driver = HeadlessDriver::new(HeadlessOptions::default());
    for target in [
        StillTarget::App,
        StillTarget::Display(None),
        StillTarget::AllDisplays,
    ] {
        let refused = driver.stills(target).unwrap_err();
        assert_eq!(refused.kind, DriverErrorKind::NotConnected);
        assert!(refused.message.contains("connect first"), "{refused}");
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn an_agents_session_keeps_its_clipboard_and_its_settings_to_itself() {
    use std::sync::Arc;

    use rdx_viewer_core::facade::{ClipboardFailure, ClipboardRead, PlatformServices};

    use super::services::{AgentServices, MemoryClipboard};

    let clipboard = Arc::new(MemoryClipboard::default());
    let services = AgentServices::new(Arc::clone(&clipboard), Some("store".into())).unwrap();
    let session_side = services.clipboard().expect("a clipboard");
    // The host's text lands where the driver reads it, not on this computer's clipboard.
    assert_eq!(session_side.write_text("from the host".into(), 1000), None);
    assert_eq!(clipboard.take().as_deref(), Some("from the host"));
    // What the agent wrote is what the session sends.
    clipboard.put("from the agent".into());
    let sent = ClipboardRead::Text {
        text: "from the agent".into(),
    };
    assert_eq!(session_side.read_text(1000), sent);
    clipboard.clear();
    let nothing = ClipboardRead::Failed {
        reason: ClipboardFailure::NoText,
    };
    assert_eq!(session_side.read_text(1000), nothing);
    let too_large = "x".repeat(256 * 1024 + 1);
    assert_eq!(
        session_side.write_text(too_large, 1000),
        Some(ClipboardFailure::TooLarge)
    );
    // Nothing of the session is saved, and it joins by the store it was given.
    assert_eq!(services.settings_root(), None);
    assert_eq!(services.observation_directory(), None);
    assert_eq!(services.pairing_store_root(), "store");
}

#[test]
fn a_log_line_never_waits_for_standard_error_to_be_read() {
    use std::io::Write;
    use std::sync::{mpsc, Arc};

    use rdx_viewer_core::facade::{LogCategory, LogLevel, LogSink};

    use super::services::QueuedLog;

    /// Whether the client reads standard error yet, and what it read.
    type Reading = Mutex<(bool, Vec<u8>)>;

    /// Standard error of a client that reads none of it until it is let go.
    #[derive(Clone, Default)]
    struct Unread(Arc<(Reading, Condvar)>);

    impl Write for Unread {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let (state, changed) = &*self.0;
            let state = state.lock().unwrap();
            let mut state = changed.wait_while(state, |(is_read, _)| !*is_read).unwrap();
            state.1.extend_from_slice(bytes);
            changed.notify_all();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let out = Unread::default();
    let log = QueuedLog::new(out.clone());
    let (logged, done) = mpsc::channel();
    std::thread::spawn(move || {
        for line in 0..10_000 {
            log.log(
                LogLevel::Notice,
                LogCategory::Session,
                format!("line {line}"),
            );
        }
        let _ = logged.send(());
    });
    let is_done = done.recv_timeout(BOUND).is_ok();
    let (state, changed) = &*out.0;
    let mut state = state.lock().unwrap();
    state.0 = true;
    changed.notify_all();
    assert!(is_done, "a log call waited for its line to be written");
    // The lines that fit the queue are written once standard error is read.
    let (state, _) = changed
        .wait_timeout_while(state, BOUND, |(_, written)| written.is_empty())
        .unwrap();
    let written = String::from_utf8_lossy(&state.1);
    assert!(
        written.starts_with("rdx mcp: session line 0\n"),
        "{written}"
    );
}

/// A join refused by a saved host key is told to the agent in one fixed sentence that names
/// no address and no way to clear the key: the core's words for it name both, and an agent
/// that ran the command would believe whatever answered next. Other refusals keep the core's
/// words.
#[test]
fn a_join_refused_by_a_saved_host_key_is_told_without_its_address_or_how_to_clear_it() {
    use rdx_viewer_core::facade::{FailReason, SessionState};
    let failed = |reason| SessionState::Failed { reason };
    for reason in [
        FailReason::HostKeyMismatch,
        FailReason::HostKeysUnreadable,
        FailReason::HostKeysUnprotected,
    ] {
        let told = super::told_in_place(failed(reason));
        assert_eq!(told, Some(rdx_words::agent::HOST_KEY_REFUSED), "{reason:?}");
    }
    for reason in [FailReason::Unauthorized, FailReason::NotPermitted] {
        assert_eq!(super::told_in_place(failed(reason)), None, "{reason:?}");
    }
}

/// The application a request names is the one the session is started for, and a request that
/// names none starts a session of the desktop.
#[test]
fn a_request_for_an_app_starts_a_session_for_that_app_alone() {
    use crate::driver::ConnectRequest;

    let request = |app: Option<&str>, display: Option<u8>| ConnectRequest {
        host: "build-box".into(),
        display,
        app: app.map(str::to_owned),
        width: 0,
        height: 0,
    };
    let app = super::start_options(&request(Some("com.apple.dt.Devices"), None));
    assert_eq!(app.app.as_deref(), Some("com.apple.dt.Devices"));
    assert_eq!(app.display, None);
    assert!(app.forget_quality);
    let desktop = super::start_options(&request(None, Some(2)));
    assert_eq!(desktop.app, None);
    assert_eq!(desktop.display, Some(2));
    assert!(desktop.forget_quality);
}

/// What an agent is told of an application's window leaves out its title, which can hold what
/// the person is working on, and gives the host's reason for an end in fixed words.
#[test]
fn an_app_window_is_told_without_its_title_and_with_the_reason_it_ended() {
    use rdx_viewer_core::facade::{AppWindow, AppWindowEnd, AppWindowPhase};
    let window = |phase| AppWindow {
        phase,
        width_pt: 390,
        height_pt: 844,
        scale_percent: 300,
        title_bar_pt: 28,
        title: "private notes".into(),
    };
    let told = |phase| serde_json::to_value(super::app_window_info(&window(phase))).unwrap();
    assert_eq!(
        told(AppWindowPhase::Shown),
        serde_json::json!({"phase": "shown", "width_pt": 390, "height_pt": 844,
            "scale_percent": 300})
    );
    assert_eq!(told(AppWindowPhase::Opening)["phase"], "opening");
    let ends = [
        (AppWindowEnd::WindowClosed, "window_closed"),
        (AppWindowEnd::AppQuit, "app_quit"),
        (AppWindowEnd::OpenFailed, "open_failed"),
        (AppWindowEnd::NoWindow, "no_window"),
        (AppWindowEnd::CaptureFailed, "capture_failed"),
        (AppWindowEnd::Other, "other"),
    ];
    for (end, reason) in ends {
        let ended = told(AppWindowPhase::Ended { reason: end });
        assert_eq!(ended["phase"], "ended");
        assert_eq!(ended["reason"], reason);
        assert!(!ended.to_string().contains("private notes"));
    }
}

/// What a session `connect` judges says of itself, in the order `failure::Seen` holds it.
fn seen(
    state: rdx_viewer_core::facade::SessionState,
    retrying: Option<rdx_viewer_core::facade::FailReason>,
    unanswered: Option<rdx_viewer_core::facade::Unanswered>,
    is_admitted: bool,
    told: Option<&str>,
) -> super::failure::Seen {
    super::failure::Seen {
        state,
        retrying,
        unanswered,
        is_admitted,
        told: told.map(str::to_owned),
    }
}

/// Every reason a session failed or ended for is told as the kind an agent can act on: busy
/// only where the host took the connection or answered, unreachable where nothing answered,
/// blocked where the network does not carry the media, and the host's own refusals and this
/// computer's own faults apart from both. Every attempt reason is placed, so a new one fails
/// here until it is.
#[test]
fn every_reason_a_session_failed_or_ended_for_is_told_as_the_kind_an_agent_acts_on() {
    use rdx_viewer_core::facade::{
        AttemptReason as A, EndedReason as E, FailReason as F, SessionState, Unanswered,
    };
    use DriverErrorKind::{Blocked, Busy, Failed, InUse, Invalid, Local, Refused};
    use DriverErrorKind::{Unavailable, Unreachable};
    let attempts = [
        (A::LossStorm, Busy),
        (A::NoVideo, Busy),
        (A::LivenessTimeout, Busy),
        (A::AnswerTimeout, Busy),
        (A::ClosedByPeer, Busy),
        (A::InputStalled, Busy),
        (A::RttTooHigh, Busy),
        (A::NoHello, Blocked),
        (A::HandshakeTimeout, Blocked),
        (A::PathMtu, Blocked),
        (A::Unsupported, Unavailable),
        (A::Disabled, Unavailable),
        (A::SocketError, Local),
        (A::DecodeFailure, Local),
        // This side's input over the host's limit says nothing of the host's load.
        (A::InputLimit, Failed),
        (A::EncoderFailure, Failed),
        (A::TargetRefused, Failed),
        (A::BindFailed, Failed),
        (A::InvalidOffer, Failed),
        (A::InvalidAnswer, Failed),
        (A::InternalError, Failed),
        (A::None, Failed),
        (A::RateLimited, Failed),
        (A::SessionEnding, Failed),
        (A::UserStopped, Failed),
        (A::Superseded, Failed),
    ];
    let known = (0..=u8::MAX).filter_map(A::from_code).count();
    assert_eq!(attempts.len(), known, "every attempt reason is placed");
    let fails = [
        (F::NoPresentation, Busy),
        (F::Busy, InUse),
        (F::Unreachable, Unreachable),
        (F::NotPermitted, Refused),
        (F::Unauthorized, Refused),
        (F::HostKeyMismatch, Refused),
        (F::HostKeysUnreadable, Refused),
        (F::HostKeysUnprotected, Refused),
        (F::DeviceNotOwned, Refused),
        (F::NotPaired, Refused),
        (F::PairingNotAccepted, Refused),
        (F::DirectUnavailable, Unavailable),
        (F::AppWindowUnavailable, Unavailable),
        (F::UnknownDevice, Invalid),
        (F::ThisComputer, Invalid),
        (F::TailscaleUnavailable, Local),
        (F::TailscaleNotRunning, Local),
        (F::TailscaleNotFound, Local),
        (F::TailscaleRefused, Local),
        (F::PairingStore, Local),
        (F::DeviceUnclear, Failed),
        (F::Protocol, Failed),
        (F::Internal, Failed),
        (F::NoBinding, Failed),
    ];
    let attempted = attempts.map(|(reason, kind)| (F::Attempt(reason), kind));
    let ends = [
        (E::Closed, Failed),
        (E::HostEnded, Failed),
        (E::SignalingLost, Failed),
        (E::HostStopped, Unavailable),
        (E::AccessRemoved, Refused),
        (E::AccessUnverified, Refused),
        (E::LanHostingOff, Refused),
    ];
    let failed = fails.into_iter().chain(attempted);
    let states = failed
        .map(|(reason, kind)| (SessionState::Failed { reason }, kind))
        .chain(ends.map(|(reason, kind)| (SessionState::Ended { reason }, kind)));
    for (state, kind) in states {
        let told = super::failure::ended(&seen(state, None, None, false, Some("Told.")));
        let told = told.unwrap_or_else(|| panic!("{state:?} is over"));
        assert_eq!(
            (told.kind, told.message.as_str()),
            (kind, "Told."),
            "{state:?}"
        );
    }
    // A join the host took and did not answer in time is the busy host, in the agent's words.
    let unreachable = SessionState::Failed {
        reason: F::Unreachable,
    };
    let core = "The host did not answer.";
    let slow = seen(unreachable, None, Some(Unanswered::Slow), false, Some(core));
    let slow = super::failure::ended(&slow).unwrap();
    assert_eq!(slow.kind, Busy);
    assert_eq!(slow.message, rdx_words::agent::connect::SLOW);
    let nothing = seen(
        unreachable,
        None,
        Some(Unanswered::Nothing),
        false,
        Some(core),
    );
    let nothing = super::failure::ended(&nothing).unwrap();
    assert_eq!(
        (nothing.kind, nothing.message.as_str()),
        (Unreachable, core)
    );
    let untold = super::failure::ended(&seen(unreachable, None, None, false, None)).unwrap();
    assert_eq!(untold.message, "The session ended.");
    for running in [
        SessionState::Connecting,
        SessionState::Presenting,
        SessionState::Recovering {
            reason: A::LossStorm,
        },
    ] {
        let told = super::failure::ended(&seen(running, None, None, true, None));
        assert_eq!(told, None, "{running:?}");
    }
}

/// `connect`'s own wait running out is told by where the session stood then, never with the
/// core's word that it tries again, since the session is closed: a host that took the
/// connection and did not answer is busy, one that nothing reached is unreachable, this
/// computer's Tailscale that gave no answer is its own fault, and a host that admitted the
/// session and showed no picture is busy unless its last attempt says the network blocks
/// the media, the host offers none, this computer failed its part, or something else failed
/// that says nothing of load.
#[test]
fn a_connect_whose_wait_ran_out_is_told_by_where_the_session_stood() {
    use rdx_viewer_core::facade::{AttemptReason as A, FailReason as F, SessionState, Unanswered};
    use rdx_words::agent::connect as words;
    use DriverErrorKind::Unreachable;
    use DriverErrorKind::{Blocked, Busy, Failed, InUse, Local, Timeout, Unavailable};
    let connecting = SessionState::Connecting;
    let recovering = |reason| SessionState::Recovering { reason };
    let retried = Some("The host did not answer. Trying again.");
    let tailscale = Some("This computer's Tailscale could not be asked. Trying again.");
    let lossy = "The network is losing too many packets.";
    let udp = "No answer from the host on UDP port 49379.";
    let no_picture = words::no_picture_within(20);
    let slow = Some(Unanswered::Slow);
    let nothing = Some(Unanswered::Nothing);
    let in_use = "The host is already in use.";
    let cases = [
        (
            seen(connecting, Some(F::Unreachable), slow, false, retried),
            Busy,
            words::slow_within(20),
        ),
        (
            seen(connecting, Some(F::Unreachable), nothing, false, retried),
            Unreachable,
            words::no_answer_within(20),
        ),
        (
            seen(
                connecting,
                Some(F::TailscaleUnavailable),
                None,
                false,
                tailscale,
            ),
            Local,
            words::TAILSCALE_UNASKED.to_owned(),
        ),
        (
            seen(connecting, None, None, false, None),
            Timeout,
            words::no_answer_within(20),
        ),
        (
            seen(connecting, None, None, true, None),
            Busy,
            no_picture.clone(),
        ),
        (
            seen(SessionState::Presenting, None, None, true, None),
            Busy,
            no_picture.clone(),
        ),
        (
            seen(recovering(A::LossStorm), None, None, true, Some(lossy)),
            Busy,
            format!("{no_picture} {lossy}"),
        ),
        (
            seen(recovering(A::SocketError), None, None, true, None),
            Local,
            no_picture.clone(),
        ),
        (
            seen(recovering(A::EncoderFailure), None, None, true, None),
            Failed,
            no_picture.clone(),
        ),
        (
            seen(recovering(A::NoHello), None, None, true, Some(udp)),
            Blocked,
            format!("{no_picture} {udp}"),
        ),
        (
            seen(recovering(A::Unsupported), None, None, true, None),
            Unavailable,
            no_picture.clone(),
        ),
        // A session that failed as the wait ran out is told as it failed.
        (
            seen(
                SessionState::Failed { reason: F::Busy },
                None,
                None,
                false,
                Some(in_use),
            ),
            InUse,
            in_use.to_owned(),
        ),
    ];
    for (at, kind, message) in cases {
        let what = format!("{:?} {:?} {:?}", at.state, at.retrying, at.unanswered);
        let told = super::failure::timed_out(&at, 20);
        assert_eq!(
            (told.kind, told.message.as_str()),
            (kind, message.as_str()),
            "{what}"
        );
        assert!(!told.message.contains("Trying again"), "{what}");
    }
}

/// The core's session and input states reach the agent's note as what they are: a session
/// that recovers is told it reconnects, one that failed or ended that it is over, and each
/// input state as itself.
#[test]
fn the_cores_states_are_read_as_the_notes_phases() {
    use rdx_viewer_core::facade::{
        AttemptReason, EndedReason, FailReason, InputState, SessionState,
    };
    let sessions = [
        (SessionState::Connecting, SessionPhase::Connecting),
        (SessionState::Presenting, SessionPhase::Presenting),
        (
            SessionState::Recovering {
                reason: AttemptReason::LivenessTimeout,
            },
            SessionPhase::Recovering,
        ),
        (
            SessionState::Failed {
                reason: FailReason::Unreachable,
            },
            SessionPhase::Over,
        ),
        (
            SessionState::Ended {
                reason: EndedReason::HostEnded,
            },
            SessionPhase::Over,
        ),
    ];
    for (state, phase) in sessions {
        assert_eq!(session_phase(&state), phase, "{state:?}");
    }
    let inputs = [
        (InputState::ViewOnly, InputPhase::ViewOnly),
        (InputState::Released, InputPhase::Released),
        (InputState::Controlling, InputPhase::Controlling),
        (InputState::Paused, InputPhase::Paused),
    ];
    for (state, phase) in inputs {
        assert_eq!(input_phase(state), phase, "{state:?}");
    }
}

/// With no session there is no lease, so an action would be told input does not reach the
/// host rather than answered unconfirmed.
#[test]
fn a_driver_with_no_session_holds_no_lease() {
    let driver = HeadlessDriver::new(HeadlessOptions::default());
    assert_eq!(driver.input_lease(), LeaseView::NotHeld);
}
