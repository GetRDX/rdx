//! AUDIO in a Direct version 2 session over real loopback UDP, through the public API (the Direct audio
//! design, §4 and its test row "Nonce uniqueness across types"): the host's audio thread sends through its
//! `AudioSink` beside the encoder's `FrameSink` and the owner's grants, and the viewer's audio callback is
//! given each body on the receive thread, outside the endpoint's lock.
//!
//! An AUDIO body is opaque to this crate; the bodies here are bytes of the right length.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rdx_direct_media::host::{
    AudioSendError, AudioSink, EncodedFrame, FrameSink, HostAction, HostConfig, HostController,
};
use rdx_direct_media::viewer::{AudioCallback, DmError, ViewerEndpoint, ALLOW_LOOPBACK};
use rdx_direct_media::{is_dm_paths, DmVersion, PathClass, PathEntry, Reason};

const BINDING: [u8; 32] = [0xb1; 32];
const DATAGRAM_CAP: u16 = 1400;
const STATE_FAILED: u32 = 5;
/// An AUDIO body of a full frame with its redundant one (§4.4): a 368-byte packet.
const BODY_LEN: usize = 340;
const PATIENCE: Duration = Duration::from_secs(10);
/// The encoder's key and delta frame lengths: light video, and a busy desktop's (about 80 Mbps at 60 fps,
/// below the average-rate bucket's 200 Mbps, so AUDIO is never over budget beside it).
const LIGHT_VIDEO: (usize, usize) = (60_000, 5_000);
const BUSY_VIDEO: (usize, usize) = (200_000, 160_000);

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn host(audio: bool) -> HostController {
    let mut host = HostController::new_for(
        DmVersion::V2,
        HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        },
    )
    .expect("a version 2 controller");
    host.set_allow_loopback(true);
    host.set_binding(BINDING).expect("binding");
    if audio {
        host.enable_audio();
    }
    let entry = PathEntry {
        class: PathClass::Tailscale,
        address: loopback(),
    };
    host.set_paths(&[entry]).expect("a list");
    host
}

fn endpoint(version: DmVersion) -> (ViewerEndpoint, Receiver<u32>) {
    let (frames, notes) = channel::<u32>();
    let frames = Mutex::new(frames);
    let viewer = ViewerEndpoint::new_for(
        version,
        ALLOW_LOOPBACK,
        Box::new(move |frame| {
            let _ = frames.lock().unwrap().send(frame.frame_id);
        }),
        Box::new(|_, _| {}),
    )
    .expect("an endpoint");
    (viewer, notes)
}

/// A thread that runs `step` every `interval` until the returned flag is set.
fn every(
    interval: Duration,
    mut step: impl FnMut() + Send + 'static,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let is_done = Arc::new(AtomicBool::new(false));
    let done = is_done.clone();
    let thread = std::thread::spawn(move || {
        while !done.load(Ordering::Acquire) {
            std::thread::sleep(interval);
            step();
        }
    });
    (is_done, thread)
}

/// A 60 fps synthetic encoder behind the admission gate (§7.4), as `tests/standalone.rs` has, with frames of
/// `(key, delta)` bytes.
fn encoder(
    sink: FrameSink,
    is_running: Arc<AtomicBool>,
    wants_key: Arc<AtomicBool>,
    (key_len, delta_len): (usize, usize),
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    every(Duration::from_millis(16), move || {
        if !is_running.load(Ordering::Acquire) || !sink.ready() {
            return;
        }
        let key = wants_key.swap(false, Ordering::AcqRel);
        let mut data = vec![0x5au8; if key { key_len } else { delta_len }];
        data[..4].copy_from_slice(&[0, 0, 0, 1]);
        let now = rdx_direct_media::now_us();
        let frame = EncodedFrame {
            codec: rdx_direct_media::VideoCodec::H264,
            data,
            key,
            recovery: false,
            capture_us: now - 3000,
            encoded_us: now,
            width: 1280,
            height: 800,
        };
        if !sink.submit(frame) && key {
            wants_key.store(true, Ordering::Release);
        }
    })
}

/// The host's audio thread: one AUDIO every 10 ms while an attempt takes them. Counts what was sent, and
/// keeps each refusal.
fn audio_thread(
    sink: AudioSink,
    sent: Arc<AtomicUsize>,
    refused: Arc<Mutex<Vec<AudioSendError>>>,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let mut seq: u8 = 0;
    every(Duration::from_millis(10), move || {
        let Some(attempt) = sink.attempt() else {
            return;
        };
        seq = seq.wrapping_add(1);
        match sink.send(attempt, &[seq; BODY_LEN]) {
            Ok(()) => {
                sent.fetch_add(1, Ordering::AcqRel);
            }
            Err(refusal) => refused.lock().unwrap().push(refusal),
        }
    })
}

/// A grant as `rdx_input::Grant::encode` makes it.
fn grant(token: u64) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    bytes[..6].copy_from_slice(b"RDXI\x01\x80");
    bytes[6..14].copy_from_slice(&7u64.to_be_bytes());
    bytes[14..22].copy_from_slice(&token.to_be_bytes());
    bytes[22..].copy_from_slice(&1500u16.to_be_bytes());
    bytes
}

/// One session: the host's loop on the calling thread, with its encoder and audio threads, and one viewer
/// endpoint whose DM messages it relays.
struct Session {
    host: HostController,
    viewer: ViewerEndpoint,
    frames: Receiver<u32>,
    is_capturing: Arc<AtomicBool>,
    wants_key: Arc<AtomicBool>,
    threads: Vec<(Arc<AtomicBool>, JoinHandle<()>)>,
    audio_sent: Arc<AtomicUsize>,
    audio_refused: Arc<Mutex<Vec<AudioSendError>>>,
    grants_sent: usize,
}

impl Session {
    /// A session whose viewer settled `audio`: its endpoint is given `on_audio` before its offer.
    fn with_audio(on_audio: AudioCallback) -> Self {
        let (viewer, frames) = endpoint(DmVersion::V2);
        viewer
            .enable_audio(on_audio)
            .expect("audio before the offer");
        Self::start(viewer, frames, LIGHT_VIDEO)
    }

    /// `viewer` offers to a host that settled `audio`, whose encoder makes frames of `video`'s lengths.
    fn start(viewer: ViewerEndpoint, frames: Receiver<u32>, video: (usize, usize)) -> Self {
        let mut host = host(true);
        let (is_capturing, wants_key) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        );
        let audio_sent = Arc::new(AtomicUsize::new(0));
        let audio_refused = Arc::default();
        let threads = vec![
            encoder(
                host.frame_sink(),
                is_capturing.clone(),
                wants_key.clone(),
                video,
            ),
            audio_thread(
                host.audio_sink(),
                audio_sent.clone(),
                Arc::clone(&audio_refused),
            ),
        ];
        let offer = viewer
            .offer_standalone(BINDING, DATAGRAM_CAP)
            .expect("offer");
        host.control(&offer);
        Self {
            host,
            viewer,
            frames,
            is_capturing,
            wants_key,
            threads,
            audio_sent,
            audio_refused,
            grants_sent: 0,
        }
    }

    /// The host's loop and the viewer's core, one turn each; the host sends a grant on every turn it can.
    fn turn(&mut self) {
        while let Some(action) = self.host.poll() {
            match action {
                HostAction::SendControl(bytes) if is_dm_paths(&bytes) => {
                    self.viewer
                        .paths(&bytes, &[Some(loopback())])
                        .expect("the list");
                }
                HostAction::SendControl(bytes) => {
                    let _ = self.viewer.control(&bytes);
                }
                HostAction::StartCapture { .. } => self.is_capturing.store(true, Ordering::Release),
                HostAction::StopCapture => self.is_capturing.store(false, Ordering::Release),
                HostAction::RequestKeyframe => self.wants_key.store(true, Ordering::Release),
                _ => {}
            }
        }
        if self
            .host
            .send_grant(grant(self.grants_sent as u64 + 1))
            .is_ok()
        {
            self.grants_sent += 1;
        }
        while let Some(message) = self.viewer.take_control() {
            self.host.control(&message);
        }
        while let Ok(id) = self.frames.recv_timeout(Duration::from_millis(2)) {
            let now = rdx_direct_media::now_us();
            let _ = self.viewer.decoded(id, now, false);
            let _ = self.viewer.presented(id, now, 0);
        }
    }

    fn pump(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            self.turn();
            if done(self) {
                return true;
            }
        }
        false
    }

    fn audio_sent(&self) -> usize {
        self.audio_sent.load(Ordering::Acquire)
    }

    fn audio_refused(&self) -> Vec<AudioSendError> {
        self.audio_refused.lock().unwrap().clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for (is_done, thread) in std::mem::take(&mut self.threads) {
            is_done.store(true, Ordering::Release);
            let _ = thread.join();
        }
    }
}

/// "Nonce uniqueness across types": video from the encoder's thread, grants from the owner's and audio from
/// the audio thread all take their packet numbers from the one host to viewer counter, so the viewer rejects
/// none of them as a replay. Every AUDIO the host counts as sent reaches the callback once, with the body it
/// was sent with.
#[test]
fn video_grants_and_audio_from_three_threads_never_share_a_packet_number() {
    let heard: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let into = heard.clone();
    let mut session = Session::with_audio(Box::new(move |_, body| {
        into.lock().unwrap().push(body.to_vec());
        true
    }));
    let enough = session.pump(PATIENCE, |session| {
        let stats = session.viewer.stats();
        session.audio_sent() >= 150 && stats.frames_complete >= 60 && session.grants_sent >= 3
    });
    assert!(
        enough,
        "audio {}, frames {}, grants {}",
        session.audio_sent(),
        session.viewer.stats().frames_complete,
        session.grants_sent
    );
    let (is_done, thread) = session.threads.remove(1);
    is_done.store(true, Ordering::Release);
    thread.join().expect("the audio thread");
    let sent = session.audio_sent();
    let host_sent = session.host.stats().audio_sent;
    assert_eq!(
        host_sent as usize, sent,
        "the sink's word and the host's count"
    );
    let arrived = session.pump(PATIENCE, |session| {
        session.viewer.stats().audio_packets_received as usize == sent
    });
    let stats = session.viewer.stats();
    assert!(arrived, "{} of {sent}", stats.audio_packets_received);
    assert_eq!(stats.packets_rejected, 0, "no packet number was used twice");
    assert_eq!(
        stats.audio_bytes_received,
        sent as u64 * (BODY_LEN as u64 + 28)
    );
    let heard = heard.lock().unwrap();
    assert_eq!(heard.len(), sent);
    assert!(heard.iter().all(|body| body.len() == BODY_LEN));
    assert_eq!(
        session.host.stats().audio_bytes,
        sent as u64 * (BODY_LEN as u64 + 28)
    );
}

/// §4.5: AUDIO goes out beside the video it never queues behind, and video that keeps the attempt's socket
/// busy must not make the socket refuse it as if its buffer were full. A macOS host's audio send that was not
/// let wait at all was refused whenever the encoder's thread was in a send on the same socket, which lost 8 % of
/// a busy desktop's sound on a LAN. Of AUDIO sent beside busy video at most 1 in 100 may be refused so; the
/// video must really have been busy meanwhile.
#[test]
fn audio_beside_busy_video_is_not_refused_as_if_the_socket_were_full() {
    const TRIES: usize = 400;
    let (viewer, frames) = endpoint(DmVersion::V2);
    viewer
        .enable_audio(Box::new(|_, _| true))
        .expect("audio before the offer");
    let mut session = Session::start(viewer, frames, BUSY_VIDEO);
    let tried = |session: &Session| session.audio_sent() + session.audio_refused().len();
    let started = session.pump(PATIENCE, |session| {
        session.viewer.stats().frames_complete >= 10 && tried(session) >= 1
    });
    assert!(started, "frames {}", session.viewer.stats().frames_complete);
    let frames_before = session.viewer.stats().frames_complete;
    let enough = session.pump(3 * PATIENCE, |session| tried(session) >= TRIES);
    let frames = session.viewer.stats().frames_complete - frames_before;
    let (tried, refused) = (tried(&session), session.audio_refused());
    assert!(enough, "{tried} of {TRIES} AUDIO tried");
    assert!(
        frames >= 50,
        "the video was busy beside the sound: {frames} frames"
    );
    let mut by_reason = std::collections::BTreeMap::<String, usize>::new();
    for refusal in &refused {
        *by_reason.entry(format!("{refusal:?}")).or_default() += 1;
    }
    let would_block = by_reason.get("WouldBlock").copied().unwrap_or(0);
    assert!(
        would_block * 100 <= tried,
        "{would_block} of {tried} AUDIO refused as would block beside {frames} frames; refusals {by_reason:?}"
    );
}

/// A body the callback refuses fails the attempt with `internal_error`, as a malformed body of every type does
/// (§4.1), and the callback is given nothing after it.
#[test]
fn a_body_the_callback_refuses_fails_the_attempt_with_internal_error() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let mut session = Session::with_audio(Box::new(move |_, _| {
        counted.fetch_add(1, Ordering::AcqRel) + 1 < 5
    }));
    let failed = session.pump(PATIENCE, |session| session.viewer.state() == STATE_FAILED);
    let stats = session.viewer.stats();
    assert!(
        failed,
        "state {} after {} calls",
        stats.state,
        calls.load(Ordering::Acquire)
    );
    assert_eq!(stats.reason, u32::from(Reason::InternalError.code()));
    session.pump(Duration::from_millis(300), |_| false);
    assert_eq!(
        calls.load(Ordering::Acquire),
        5,
        "nothing after the refused body"
    );
    let ended = session.pump(PATIENCE, |session| {
        session.host.audio_sink().attempt().is_none()
    });
    assert!(ended, "the host's attempt ended too");
}

/// The callback runs outside the endpoint's lock: while it waits, another thread reads the endpoint's stats,
/// which takes that lock. Were the callback under it, the read would wait for the callback, which gives up
/// after `PATIENCE` and says so.
#[test]
fn the_audio_callback_runs_outside_the_endpoints_lock() {
    let (entered, is_entered) = channel::<()>();
    let (release, released) = channel::<()>();
    let was_released = Arc::new(AtomicBool::new(false));
    let saw = was_released.clone();
    let (entered, released) = (Mutex::new(Some(entered)), Mutex::new(released));
    let mut session = Session::with_audio(Box::new(move |_, _| {
        let Some(entered) = entered.lock().unwrap().take() else {
            return true;
        };
        let _ = entered.send(());
        if released.lock().unwrap().recv_timeout(PATIENCE).is_ok() {
            saw.store(true, Ordering::Release);
        }
        true
    }));
    let reached = session.pump(PATIENCE, |_| is_entered.try_recv().is_ok());
    assert!(reached, "an AUDIO reached the callback");
    let stats = session.viewer.stats();
    release.send(()).expect("the callback waits");
    assert!(stats.audio_packets_received >= 1);
    let returned = session.pump(PATIENCE, |_| was_released.load(Ordering::Acquire));
    assert!(
        returned,
        "the callback was released by the read, not by its own timeout"
    );
}

/// `enable_audio` is for a version 2 endpoint, once, before its offer; otherwise it is INVALID_STATE and the
/// callback is never called. A session whose viewer did not enable audio hears none, also from a host that
/// sends it: the endpoint drops each AUDIO before the open and counts it as rejected.
#[test]
fn audio_is_enabled_once_before_the_offer_on_a_version_2_endpoint_only() {
    let never = || -> AudioCallback { Box::new(|_, _| panic!("no AUDIO is handed over")) };
    let (version_1, _) = endpoint(DmVersion::V1);
    assert_eq!(version_1.enable_audio(never()), Err(DmError::InvalidState));
    let (twice, _) = endpoint(DmVersion::V2);
    twice
        .enable_audio(Box::new(|_, _| true))
        .expect("the first time");
    assert_eq!(twice.enable_audio(never()), Err(DmError::InvalidState));

    let (viewer, frames) = endpoint(DmVersion::V2);
    let mut session = Session::start(viewer, frames, LIGHT_VIDEO);
    assert_eq!(
        session.viewer.enable_audio(never()),
        Err(DmError::InvalidState),
        "after the offer"
    );
    let rejected = session.pump(PATIENCE, |session| {
        session.audio_sent() >= 20 && session.viewer.stats().packets_rejected >= 20
    });
    let stats = session.viewer.stats();
    assert!(
        rejected,
        "sent {}, rejected {}",
        session.audio_sent(),
        stats.packets_rejected
    );
    assert_eq!(
        (stats.audio_packets_received, stats.audio_bytes_received),
        (0, 0)
    );
}
