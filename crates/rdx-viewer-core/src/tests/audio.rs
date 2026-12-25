//! A session's sound against a host end in process (the Direct audio design, §6, §7 and the
//! rows of §10 that are the core's): what is asked for and settled, the host's tone through
//! the exported render as a device calls it, what nothing plays for and why, mute and volume
//! at the render, the host's AUDIO_STATE, the decoder's refusals and the numbers.
//!
//! The test is the device: it calls `rdx_viewer_audio_render` through the session's audio
//! port every 10 ms of real time, with the output time one call ahead, as an output unit
//! does.

use super::host::{self, Command, Host, HostOptions, Sound};
use super::{pair, wait_for, Root, Shell, Viewer, PATIENCE};
use crate::audio_port::{rdx_viewer_audio_render, rdx_viewer_session_release_audio_port};
use crate::facade::*;
use crate::frame_sink::RdxViewerSession;
use rdx_input::audio::{encode_state, HostAudioState};
use rdx_session::FEATURE_AUDIO;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Frames of one device call: 10 ms.
const CALL_FRAMES: u32 = 480;
const CALL: Duration = Duration::from_millis(10);
/// A call's peak above this is the host's tone: it is sent at half of full scale.
const HEARD: f32 = 0.05;

/// A host of this step that shares its sound.
fn sound_host() -> Host {
    let mut options = HostOptions::default();
    options.features.push(FEATURE_AUDIO);
    Host::start(options)
}

/// Joins `host` from a store paired with it, asking for sound when `asks`.
fn listener(host: &Host, asks: bool) -> Viewer {
    let root = Root::new("viewer");
    pair(&root, host.route);
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    };
    let options = StartOptions {
        audio: asks,
        ..StartOptions::default()
    };
    Viewer::start_with(root, host, shell, options, |_| {})
}

fn peak(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0, |peak, sample| peak.max(sample.abs()))
}

/// The shell's output device: the session's audio port and the pace of its calls.
struct Device {
    port: *mut RdxViewerSession,
    next: Instant,
}

impl Device {
    fn new(session: &Arc<ViewerSession>) -> Self {
        let port = session.clone().audio_port();
        assert_ne!(port, 0);
        Self {
            port: port as usize as *mut RdxViewerSession,
            next: Instant::now(),
        }
    }

    /// One call, made when the device's period comes: its output reaches the device one
    /// period from now.
    fn pull(&mut self) -> Vec<f32> {
        std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        self.next = self.next.max(Instant::now() - CALL) + CALL;
        let mut out = vec![f32::NAN; CALL_FRAMES as usize * 2];
        let output_time_us = crate::clock::now_us() + CALL.as_micros() as i64;
        // SAFETY: a port of this session that is not released, and a buffer of
        // `CALL_FRAMES * 2` floats.
        let filled = unsafe {
            rdx_viewer_audio_render(self.port, out.as_mut_ptr(), CALL_FRAMES, output_time_us)
        };
        assert_eq!(filled, CALL_FRAMES, "every frame asked for is filled");
        out
    }

    /// Calls at the device's pace until one satisfies `is_so`, and gives that one.
    fn until(&mut self, what: &str, mut is_so: impl FnMut(&[f32]) -> bool) -> Vec<f32> {
        let until = Instant::now() + PATIENCE;
        loop {
            let call = self.pull();
            if is_so(&call) {
                return call;
            }
            assert!(Instant::now() < until, "waited too long for {what}");
        }
    }

    /// Calls at the device's pace for `span`.
    fn play(&mut self, span: Duration) -> Vec<Vec<f32>> {
        let until = Instant::now() + span;
        let mut calls = Vec::new();
        while Instant::now() < until {
            calls.push(self.pull());
        }
        calls
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // The device stopped: no call runs or will start.
        let released = rdx_viewer_session_release_audio_port(self.port);
        // A test that failed already says why; a second panic would abort it unsaid.
        if !std::thread::panicking() {
            assert_eq!(released, 0);
        }
    }
}

fn state(viewer: &Viewer) -> AudioState {
    viewer.session.audio_state()
}

fn state_told(viewer: &Viewer, expected: AudioState) -> bool {
    state(viewer) == expected && viewer.seen.audio().last() == Some(&expected)
}

/// A session that asks for sound and whose host shares it: the feature is settled, nothing
/// plays until the shell's output started, then the host's tone does, in both channels, and
/// the session's numbers count it.
#[test]
fn a_session_that_asks_for_sound_plays_the_hosts_tone_and_counts_it() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert!(viewer.session.features().iter().any(|name| name == "audio"));
    wait_for("no output to be said", || {
        state_told(&viewer, AudioState::NoOutput)
    });
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the host's tone", |call| peak(call) > HEARD);
    // The call after the first that is heard: that one may hold only the tone's first
    // samples, in which one channel can rise before the other.
    let call = device.pull();
    let (left, right): (Vec<f32>, Vec<f32>) = call
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(|[left, right]| (left, right))
        .unzip();
    assert!(
        peak(&left) > HEARD && peak(&right) > HEARD,
        "both channels play"
    );
    device.until("the sound to be said to play", |_| {
        state_told(&viewer, AudioState::Playing)
    });
    // A second and a half of sound, so that a report's interval is all of it.
    device.play(Duration::from_millis(1500));
    let stats = viewer.session.stats();
    let packets = stats.audio_packets_received.unwrap();
    assert!(packets >= 100, "{stats:?}");
    // 100 packets a second of 20 + 160 + 160 bytes of body and 28 of header and tag.
    let bitrate = stats.audio_bitrate_received_bps.unwrap();
    assert!((200_000..=400_000).contains(&bitrate), "{stats:?}");
    assert_eq!(stats.audio_point, Some(SoundPoint::Full));
    let target = stats.audio_target_delay_us.unwrap();
    assert!((15_000..=120_000).contains(&target), "{stats:?}");
    assert!(stats.audio_current_delay_us.is_some(), "{stats:?}");
    for count in [
        stats.audio_packets_lost,
        stats.audio_packets_recovered,
        stats.audio_packets_late,
        stats.audio_concealed_ms,
        stats.audio_underruns,
        stats.audio_slips,
    ] {
        assert!(count.is_some(), "{stats:?}");
    }
    device.until("capture to playout", |_| {
        let stats = viewer.session.stats();
        let measured = stats
            .audio_capture_to_playout_us
            .zip(stats.audio_capture_to_playout_clock_error_us);
        measured.is_some_and(|(delay, _)| (1..1_000_000).contains(&delay))
    });
    let audio = viewer.seen.audio();
    assert_eq!(
        audio[..2],
        [AudioState::NoOutput, AudioState::Playing],
        "{audio:?}"
    );
    let lines = viewer.lines().join("\n");
    assert!(lines.contains("audio: audio playing"), "{lines}");
}

/// The viewer's saved settings as the session starts are what it goes by: its buffer holds
/// the Smoothest delay's floor of 40 ms, where Balanced sits at 15 ms on a link without
/// jitter, and its release chord is the saved shortcut keys'.
#[test]
fn a_session_goes_by_the_audio_delay_and_shortcut_keys_saved_when_it_starts() {
    let host = sound_host();
    let root = Root::new("viewer");
    pair(&root, host.route);
    let settings = Root::new("settings");
    let saved = rdx_devices::settings::ViewerSettings {
        audio_delay: AudioDelay::Smoothest,
        shortcut_keys: ShortcutKeys::AltShift,
        ..Default::default()
    };
    rdx_devices::settings::save(&settings.0, &saved).unwrap();
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: Some(settings.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
    };
    let options = StartOptions {
        audio: true,
        ..StartOptions::default()
    };
    let viewer = Viewer::start_with(root, &host, shell, options, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer.session.shortcut_keys(), ShortcutKeys::AltShift);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the sound to play", |_| {
        state(&viewer) == AudioState::Playing
    });
    // More than the second the window takes before the target leaves its start value.
    device.play(Duration::from_millis(1500));
    let stats = viewer.session.stats();
    let target = stats.audio_target_delay_us.unwrap();
    assert!((40_000..=200_000).contains(&target), "{stats:?}");
}

/// A session that does not ask for sound is sent none, and one whose host does not answer
/// `audio` has none: both are `Unavailable`, a device's calls are given silence, the numbers
/// of sound are absent and the shell is told nothing of sound.
#[test]
fn a_session_without_the_feature_has_no_sound() {
    for (options, asks) in [(sound_options(), false), (HostOptions::default(), true)] {
        let host = Host::start(options);
        let viewer = listener(&host, asks);
        viewer.seen.wait_for_state(SessionState::Presenting);
        assert!(!viewer.session.features().iter().any(|name| name == "audio"));
        let mut device = Device::new(&viewer.session);
        viewer.session.audio_output(AudioOutputState::Started);
        let calls = device.play(Duration::from_millis(600));
        assert!(calls
            .iter()
            .all(|call| call.iter().all(|&sample| sample == 0.0)));
        assert_eq!(state(&viewer), AudioState::Unavailable);
        let stats = viewer.session.stats();
        assert_eq!(stats.audio_packets_received, None, "{stats:?}");
        assert_eq!(stats.audio_bitrate_received_bps, None, "{stats:?}");
        assert_eq!(viewer.seen.audio(), []);
    }
}

fn sound_options() -> HostOptions {
    let mut options = HostOptions::default();
    options.features.push(FEATURE_AUDIO);
    options
}

/// Without a started output the frames are counted and not played, whatever the device's
/// calls; the output's every word is followed, and a failed output is the lane's failure
/// only until the shell starts one again.
#[test]
fn frames_without_a_started_output_are_counted_and_not_played() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    device.until("packets to be counted", |_| {
        viewer.session.stats().audio_packets_received > Some(20)
    });
    let calls = device.play(Duration::from_millis(300));
    assert!(calls.iter().all(|call| peak(call) == 0.0));
    assert_eq!(state(&viewer), AudioState::NoOutput);

    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    device.until("playing", |_| state_told(&viewer, AudioState::Playing));
    viewer.session.audio_output(AudioOutputState::Stopped);
    device.until("no output", |_| state_told(&viewer, AudioState::NoOutput));
    // What the buffer held when the output stopped drains; then nothing more plays.
    device.until("a silent call", |call| peak(call) == 0.0);
    let calls = (0..30).map(|_| device.pull()).collect::<Vec<_>>();
    assert!(
        calls.iter().all(|call| peak(call) == 0.0),
        "nothing is played once the output stopped"
    );
    viewer.session.audio_output(AudioOutputState::Failed);
    let failed = AudioState::Failed {
        reason: AudioFailure::Output,
    };
    device.until("the output's failure", |_| state_told(&viewer, failed));
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone again", |call| peak(call) > HEARD);
    device.until("playing", |_| state_told(&viewer, AudioState::Playing));
    let audio = viewer.seen.audio();
    let told = [
        AudioState::NoOutput,
        AudioState::Playing,
        AudioState::NoOutput,
        failed,
        AudioState::Playing,
    ];
    assert_eq!(audio, told);
    assert_eq!(viewer.seen.states(), [SessionState::Presenting]);
}

/// The spec's row "Mute and volume" at the core's boundary, the render: muted, the next call
/// is exact zeros while packets go on being counted; unmuted, the tone comes back; a volume
/// change ramps over 5 ms (240 frames) from the next call instead of stepping.
#[test]
fn mute_gives_zeros_and_a_volume_change_ramps_at_the_render() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    let playing = |call: &[f32]| peak(&call[call.len() - 96..]) > HEARD;
    device.until("the tone", playing);

    viewer.session.set_muted(true);
    let counted = viewer.session.stats().audio_packets_received;
    let muted = device.play(Duration::from_millis(500));
    assert!(muted
        .iter()
        .all(|call| call.iter().all(|&sample| sample == 0.0)));
    assert!(viewer.session.stats().audio_packets_received > counted);
    assert_eq!(
        state(&viewer),
        AudioState::Playing,
        "muted sound still plays"
    );
    viewer.session.set_muted(false);
    device.until("the tone after unmuting", playing);

    viewer.session.set_volume(0.0);
    let call = device.pull();
    let ramp = 240 * 2;
    assert!(
        peak(&call[..ramp]) > 0.0,
        "the gain ramps down: {:?}",
        &call[..8]
    );
    assert!(
        call[ramp..].iter().all(|&sample| sample == 0.0),
        "and stays at 0"
    );
    let silent = device.play(Duration::from_millis(100));
    assert!(silent.iter().all(|call| peak(call) == 0.0));
    viewer.session.set_volume(1.0);
    device.until("the tone at full volume", playing);
}

/// AUDIO_STATE says why nothing plays: the host's setting is off, or its policy paused sound
/// for the connection. Sending again, the sound comes back.
#[test]
fn the_hosts_audio_state_says_why_nothing_plays() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    let says = |state: HostAudioState| Command::Control(encode_state(state).unwrap().to_vec());

    host.send(Command::Sound(Sound::Pause));
    host.send(says(HostAudioState::Off));
    device.until("the host's setting", |_| {
        state_told(&viewer, AudioState::HostOff)
    });
    host.send(says(HostAudioState::Paused));
    device.until("the host's pause", |_| {
        state_told(&viewer, AudioState::HostPaused)
    });
    // The state is told as it comes, the numbers at the next sample.
    device.until("the pause in the numbers", |_| {
        viewer.session.stats().audio_point == Some(SoundPoint::Paused)
    });
    host.send(says(HostAudioState::Sending));
    device.until("silence", |_| state_told(&viewer, AudioState::Idle));
    host.send(Command::Sound(Sound::Tone));
    device.until("the tone again", |call| peak(call) > HEARD);
    device.until("playing", |_| state_told(&viewer, AudioState::Playing));
    let audio = viewer.seen.audio();
    assert!(
        audio.ends_with(&[
            AudioState::HostOff,
            AudioState::HostPaused,
            AudioState::Idle,
            AudioState::Playing
        ]),
        "{audio:?}"
    );
    assert_eq!(viewer.seen.states(), [SessionState::Presenting]);
}

/// The host turns sound sharing off (§5.6): it says so, then sends nothing, with no PAUSE.
/// The session hands the host's word to the buffer that plays, so the drain is no underrun:
/// one concealed frame fades the sound out, and nothing more is counted.
#[test]
fn a_host_that_turns_its_sound_off_drains_without_an_underrun() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    host.send(Command::Control(
        encode_state(HostAudioState::Off).unwrap().to_vec(),
    ));
    device.until("the host's setting", |_| {
        state(&viewer) == AudioState::HostOff
    });
    device.until("the numbers", |_| {
        viewer.session.stats().audio_concealed_ms.is_some()
    });
    let before = viewer.session.stats();
    let concealed = before.audio_concealed_ms.expect("sampled");
    host.send(Command::Sound(Sound::Off));
    device.until("the drain in the numbers", |_| {
        viewer.session.stats().audio_concealed_ms > Some(concealed)
    });
    let after = viewer.session.stats();
    assert_eq!(after.audio_underruns, before.audio_underruns, "{after:?}");
    assert_eq!(after.audio_concealed_ms, Some(concealed + 10), "{after:?}");
}

/// A session that ended has no sound: its state reads Unavailable, as before it settled,
/// and the shell is told so, so that it can stop its output.
#[test]
fn a_session_that_ends_has_no_sound() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("playing", |_| state(&viewer) == AudioState::Playing);
    host.send(Command::Stop);
    viewer.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::HostStopped,
    });
    assert_eq!(state(&viewer), AudioState::Unavailable);
    assert_eq!(viewer.seen.audio().last(), Some(&AudioState::Unavailable));
    drop(device);
}

/// An AUDIO_STATE this viewer cannot read ends the session by step 1's rule for control
/// kinds: a state the table does not have, and a reserved byte that is not zero.
#[test]
fn an_audio_state_this_viewer_cannot_read_ends_the_session() {
    for broken in [b"RDXI\x01\x89\x03\x00", b"RDXI\x01\x89\x00\x01"] {
        let host = sound_host();
        let viewer = listener(&host, true);
        viewer.seen.wait_for_state(SessionState::Presenting);
        host.send(Command::Control(broken.to_vec()));
        viewer.seen.wait_for_state(SessionState::Failed {
            reason: FailReason::Protocol,
        });
    }
}

/// Opus frames the decoder refuses are lost frames, not the attempt's failure: ten in a
/// second stop the sound for the session, and the picture goes on.
#[test]
fn frames_the_decoder_refuses_stop_the_sound_and_leave_the_picture() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    host.send(Command::Sound(Sound::Refused));
    let failed = AudioState::Failed {
        reason: AudioFailure::Decoder,
    };
    device.until("the decoder's failure", |_| state(&viewer) == failed);
    host.send(Command::Sound(Sound::Tone));
    let calls = device.play(Duration::from_millis(800));
    assert!(
        calls[calls.len() / 2..]
            .iter()
            .all(|call| peak(call) == 0.0),
        "nothing plays once the lane stopped"
    );
    assert_eq!(state(&viewer), failed, "the lane stays stopped");
    assert_eq!(viewer.seen.states(), [SessionState::Presenting]);
    let presented = viewer.session.stats().frames_presented_per_second;
    assert!(presented.is_some_and(|rate| rate > 0.0), "{presented:?}");
}

/// Each attempt's endpoint takes the session's sound: the host moves the session to another
/// address, and the tone plays on in the attempt after.
#[test]
fn the_sound_goes_on_in_the_next_attempt() {
    let host = sound_host();
    let viewer = listener(&host, true);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    host.send(Command::List(vec![host::tailnet()]));
    device.until("the second attempt", |_| {
        viewer.session.selected_path() == Some(PathClass::Tailscale)
    });
    // What the first attempt left in the device's buffer has played out by now.
    device.play(Duration::from_millis(400));
    device.until("the tone in the second attempt", |call| peak(call) > HEARD);
    device.until("playing", |_| state(&viewer) == AudioState::Playing);
}

/// The spec's row "Nothing written": a session with the journal armed and sound playing
/// leaves nothing in the runtime directory but the journal and its request, every record is
/// within the journal's bound, and the records of sound hold numbers and words, nothing of
/// the sound itself.
#[cfg(feature = "development")]
#[test]
fn the_journal_holds_numbers_of_the_sound_and_nothing_of_it() {
    use crate::testdir::Scratch;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;
    const RUN: &str = "0123456789abcdef0123456789abcdef";
    let scratch = Scratch::new("audio-journal");
    // The host takes its turn first: the request expires in 60 s, and a test that waits
    // behind the others for its turn must not wait the request out.
    let host = sound_host();
    let request = scratch.0.join("session-journal-request.json");
    let expires_at_ms = crate::request::wall_ms() + 60_000;
    let text = format!(
        r#"{{"schema_version":1,"run_id":"{RUN}","expires_at_ms":{expires_at_ms},"duration_s":60}}"#
    );
    std::fs::write(&request, text).unwrap();
    std::fs::set_permissions(&request, std::fs::Permissions::from_mode(0o600)).unwrap();
    let root = Root::new("viewer");
    pair(&root, host.route);
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: Some(scratch.path().to_owned()),
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    };
    let options = StartOptions {
        audio: true,
        ..StartOptions::default()
    };
    let viewer = Viewer::start_with(root, &host, shell, options, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut device = Device::new(&viewer.session);
    viewer.session.audio_output(AudioOutputState::Started);
    device.until("the tone", |call| peak(call) > HEARD);
    device.play(Duration::from_millis(2500));
    drop(device);
    drop(viewer);

    let journal = scratch.0.join(format!("session-journal-{RUN}.jsonl"));
    let text = std::fs::read_to_string(&journal).unwrap();
    let mut names: Vec<String> = std::fs::read_dir(&scratch.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.retain(|name| name != "session-journal-request.json");
    assert_eq!(names, [format!("session-journal-{RUN}.jsonl")]);
    let records: Vec<Value> = text
        .lines()
        .inspect(|line| assert!(line.len() <= 512, "{line}"))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let of_sound = |kind: &str| -> Vec<&Value> {
        records
            .iter()
            .filter(|record| record["kind"] == kind)
            .collect()
    };
    let scalars_only = |record: &Value| {
        let fields = record.as_object().unwrap();
        // The envelope's run id is the request's, not the session's.
        let mut fields = fields.iter().filter(|(name, _)| *name != "run_id");
        fields.all(|(_, value)| match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
            Value::String(word) => word.len() <= 16,
            Value::Array(_) | Value::Object(_) => false,
        })
    };
    let states = of_sound("audio");
    assert!(
        states.iter().any(|record| record["state"] == "playing"),
        "{states:?}"
    );
    let numbers = of_sound("audio_stats");
    assert!(
        numbers
            .iter()
            .any(|record| record["packets"].as_u64() > Some(100)),
        "{numbers:?}"
    );
    for record in states.iter().chain(&numbers) {
        assert!(scalars_only(record), "{record}");
    }
}

/// The audio probe's tests: the tone challenge through the whole path, as the bench runs it
/// on two Macs, against a host end in process.
#[cfg(feature = "development")]
mod probe {
    use super::*;
    use crate::testdir::Scratch;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    const RUN: &str = "0123456789abcdef0123456789abcdef";
    const REQUEST: &str = "audio-probe-request.json";

    /// The request `scripts/latency_bench.py --audio-challenge` writes for the challenge the
    /// test host plays.
    fn arm(scratch: &Scratch) {
        let steps: Vec<String> = host::CHALLENGE_STEPS
            .iter()
            .map(|(left, right)| format!(r#"{{"left_hz":{left},"right_hz":{right}}}"#))
            .collect();
        let request = format!(
            r#"{{"schema_version":1,"run_id":"{RUN}","expires_at_ms":{},"steps":[{}]}}"#,
            crate::request::wall_ms() + 120_000,
            steps.join(",")
        );
        let path = scratch.0.join(REQUEST);
        std::fs::write(&path, request).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// A viewer that asks for sound and runs the probe armed in `scratch`.
    fn observed(host: &Host, scratch: &Scratch) -> Viewer {
        let root = Root::new("viewer");
        pair(&root, host.route);
        let shell = Shell {
            root: root.0.to_str().unwrap().to_owned(),
            lines: Arc::default(),
            has_interface: AtomicBool::new(true),
            observation: Some(scratch.path().to_owned()),
            clipboard: None,
            settings: None,
            is_metered: AtomicBool::new(false),
        };
        let options = StartOptions {
            audio: true,
            ..StartOptions::default()
        };
        Viewer::start_with(root, host, shell, options, |_| {})
    }

    /// The probe journal's records as written so far.
    fn journal(scratch: &Scratch) -> Vec<Value> {
        let path = scratch.0.join(format!("audio-probe-{RUN}.jsonl"));
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn is_closed(scratch: &Scratch) -> bool {
        journal(scratch)
            .last()
            .is_some_and(|record| record["kind"] == "journal_closed")
    }

    fn kinds(records: &[Value]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record["kind"].as_str().unwrap())
            .collect()
    }

    /// The spec's hardware check, at the core's boundary: the host plays the challenge, the
    /// sound crosses its Opus encoder, the link and the buffer, the device's render calls
    /// copy what they made into the probe's ring, and the probe's own thread hears the six
    /// steps in order and writes numbers, nothing of the sound.
    #[test]
    fn an_armed_probe_hears_the_hosts_challenge_in_what_the_device_renders() {
        let scratch = Scratch::new("audio-probe");
        let host = sound_host();
        arm(&scratch);
        let viewer = observed(&host, &scratch);
        viewer.seen.wait_for_state(SessionState::Presenting);
        host.send(Command::Sound(Sound::Challenge));
        let mut device = Device::new(&viewer.session);
        viewer.session.audio_output(AudioOutputState::Started);
        device.until("the probe's journal to close", |_| is_closed(&scratch));

        let records = journal(&scratch);
        assert_eq!(
            kinds(&records),
            ["journal_started", "armed", "done", "journal_closed"],
            "{records:?}"
        );
        assert!(["idle", "playing"].contains(&records[1]["audio_state"].as_str().unwrap()));
        let done = &records[2];
        assert_eq!(done["state"], "detected", "{done}");
        assert_eq!(
            (done["matched_steps"].as_u64(), done["resets"].as_u64()),
            (Some(6), Some(0))
        );
        assert_eq!(done["overruns"], 0);
        assert!(done["min_purity_milli"].as_u64() >= Some(700), "{done}");
        assert!(
            done["min_channel_ratio_milli"].as_u64() > Some(4_000),
            "{done}"
        );
        assert_eq!(records[3]["reason"], "done");
        // Numbers and words only: no record holds a list or an object after the first, and
        // the run directory holds the request and the journal.
        for record in &records[1..] {
            let fields = record.as_object().unwrap();
            assert!(
                fields
                    .values()
                    .all(|value| !value.is_array() && !value.is_object()),
                "{record}"
            );
        }
        let mut names: Vec<String> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [format!("audio-probe-{RUN}.jsonl"), REQUEST.to_owned()]
        );
    }

    /// A host that shares no sound leaves the probe nothing to listen to, and the bench is
    /// told so rather than waiting out its time.
    #[test]
    fn a_probe_on_a_session_without_sound_ends_as_unavailable() {
        let scratch = Scratch::new("audio-probe-none");
        let host = Host::start(HostOptions::default());
        arm(&scratch);
        let viewer = observed(&host, &scratch);
        wait_for("the probe's journal to close", || is_closed(&scratch));
        let records = journal(&scratch);
        assert_eq!(
            kinds(&records),
            ["journal_started", "done", "journal_closed"],
            "{records:?}"
        );
        assert_eq!(records[1]["state"], "unavailable");
        assert_eq!(records[1]["matched_steps"], 0);
        drop(viewer);
    }

    /// A session that ends while the probe waits for its output says so, and the journal is
    /// closed by the time the shell has let go of the session.
    #[test]
    fn a_session_that_ends_under_the_probe_leaves_a_done_record_and_a_closed_journal() {
        let scratch = Scratch::new("audio-probe-end");
        let host = sound_host();
        arm(&scratch);
        let viewer = observed(&host, &scratch);
        viewer.seen.wait_for_state(SessionState::Presenting);
        wait_for("the probe's journal", || !journal(&scratch).is_empty());
        drop(viewer);
        let records = journal(&scratch);
        assert_eq!(
            kinds(&records),
            ["journal_started", "done", "journal_closed"],
            "{records:?}"
        );
        assert_eq!(records[1]["state"], "session_ended");
        assert_eq!(records[2]["reason"], "viewer_finished");
    }
}
