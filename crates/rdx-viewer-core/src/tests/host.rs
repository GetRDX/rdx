//! A host end in process: the session crate's LAN host on a store of its own, which admits
//! over TLS on loopback, and behind every `direct` session it accepts the real
//! `HostController` with the host's input `Controller` at its lane.
//!
//! The loop keeps the calling rules of `HostController` as a host's session loop does: the
//! binding and the list before any offer, every `SendControl` delivered in order, the lease
//! revoked at every `StopCapture`, a grant sent only while an attempt is validated, and on a
//! session that ended for access the session closed so that it can say its word.
//!
//! Where a session settled `cursor` the host runs the real `CursorRelay` of `rdx-input`, fed
//! with the cursors a test names, and where it settled `clipboard` the session crate's own
//! `ClipboardEngine` in the host's role. The host's clipboard itself is a text in memory:
//! the one thing here that stands in for an operating system.
//!
//! Where a session settled `audio` the host's controller is told so and a speaker sends a
//! tone through its `AudioSink`, as the host's audio lane does: a real Opus encoder, one
//! AUDIO every 10 ms of capture time with the frame before it as redundancy, a fresh
//! encoder and RESET for each attempt.
//!
//! Where a session settled `displays` the host keeps a list of displays and switches between
//! them as a host's display machine does: at a select it ends the lease, stops the picture,
//! names the next frame with `begin_layout` and sends the state, then holds every grant until
//! the viewer's DISPLAY_READY of that picture. Its state goes out a while before the new
//! picture's first frame, as a state on TCP can outrun a frame on UDP.
//!
//! Where a session settled `stills` the host runs the session crate's `StillHost` and takes
//! each display of its list as a PNG of the display's pixels ([`still_of`]); a session shows
//! the desktop, so a window is `no_window`. A host can be made to hold its first still until
//! it is cancelled, or to break the still's rules.

use super::{wait_until, Root, CODE, TURN};
use rdx_direct_audio::{encode_body, AudioBody, BodyPoint, Flags, FRAME_SAMPLES};
use rdx_direct_media::host::{
    AudioSink, EncodedFrame, FrameSink, HostAction, HostConfig, HostController, HostInputSink,
};
use rdx_direct_media::{DmVersion, PathClass, PathEntry, KIND_DM_OFFER};
use rdx_input::cursor::{CursorImage, CursorMode, CursorRelay};
use rdx_input::displays::{
    decode_ready, decode_select, encode_state, Entry, PictureReason, Ready, Select, SelectResult,
    State as DisplayState,
};
use rdx_input::mic::{
    decode_request as decode_mic_request, encode_state as encode_mic_state, MicHostState,
    MicRequest, MicRequestState, MicState, MicStateFlags,
};
use rdx_input::viewport::Viewport;
use rdx_input::{Action, Controller, InputSink, SessionEpoch};
use rdx_session::clipboard::{ClipboardEngine, ClipboardMessage, Effect, Role, Status};
use rdx_session::lan::pairings::{pairings_under, LocalPairing, PairingRole};
use rdx_session::lan::{ExperimentalLanHost, ExperimentalStoreChannel, LanIngress, PairingCode};
use rdx_session::still::{
    StillHost, StillId, StillImage, StillMessage, StillReason, StillTarget, Take, TakenImage,
};
use rdx_session::{
    AuthenticatedIntent, DesktopService, Error, Features, HostInstance, HostStatus, SendReceipt,
    Session, Signal, FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CURSOR, FEATURE_DISPLAYS,
    FEATURE_INPUT, FEATURE_MICROPHONE, FEATURE_VIEWPORT,
};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Loopback as the host's wired address, which a harness may list.
pub(super) fn wired() -> PathEntry {
    PathEntry {
        class: PathClass::Wired,
        address: IpAddr::V6(Ipv6Addr::LOCALHOST),
    }
}

/// Loopback as the host's tailnet address. It is also where signaling is connected.
pub(super) fn tailnet() -> PathEntry {
    PathEntry {
        class: PathClass::Tailscale,
        address: IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

/// A grant as a host's `Controller` encodes one.
pub(super) fn a_grant() -> [u8; 24] {
    let epoch = SessionEpoch::new(9).unwrap();
    Controller::new(epoch, Desktop::default())
        .tick(Duration::ZERO)
        .unwrap()
        .unwrap()
        .encode()
}

pub(super) struct HostOptions {
    /// Whether the host can run a session without a WebRTC peer.
    pub serves_direct: bool,
    /// The addresses the host lists, cheapest first.
    pub list: Vec<PathEntry>,
    /// The host tries, once, to send a grant as a `direct` signal, and records how the
    /// session took it.
    pub tries_a_grant: bool,
    /// The features the host honours. A host of this version honours all four; one from
    /// before the cursor and the clipboard rode a `direct` session honours the first two.
    pub features: Vec<&'static str>,
    /// The host's displays, main first, where a session settles `displays`.
    pub displays: Vec<Entry>,
    /// The host acts on the viewer's DISPLAY_SELECT. One that does not only records it.
    pub answers_selects: bool,
    /// What the host's status answer says of its desktop's occupancy, as a host says it:
    /// `vacant`, or `in_use` while another viewer has the desktop.
    pub occupancy: &'static str,
    /// What the status answer says of the host's Screen Recording and Accessibility grants,
    /// as a host says them: `verified`, or `not_granted` where the host lacks it. A host that
    /// lacks either drops a session's request with nothing said, as a macOS host's permission
    /// gate does.
    pub screen_capture: &'static str,
    pub accessibility: &'static str,
    /// The codecs the host has an encoder for.
    pub encoders: rdx_direct_media::CodecSet,
    /// The picture of its main display the host sends when asked for one. A host without one
    /// answers that request as a status request, as a host that sends none does.
    pub thumbnail: Option<Vec<u8>>,
    /// How the host answers a still, in a session that settled `stills`.
    pub stills: Stills,
    /// When set in a session that settled `microphone`, how the host automatically answers
    /// viewer `MIC_REQUEST::Active | PushToTalk` (`Some(HostMicState::Active)` enables
    /// `takes_mic` and replies `Active`, replying `Ready` on `Off`; any other variant replies
    /// with that state and keeps `takes_mic` disabled).
    pub mic_auto_answer: Option<MicHostState>,
    pub drops_udp_hello: bool,
}

/// How the host answers a still.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stills {
    /// It takes what was asked at once.
    Takes,
    /// Its first still is never taken: only a cancel ends it. Later ones are taken at once.
    HoldsTheFirst,
    /// It declares an image of one byte and sends two.
    Breaks,
}

/// The PNG the host takes of `entry`: its pixels' size, padded to several chunks, and as long
/// as no other display's.
pub(super) fn still_of(entry: &Entry) -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |name: &[u8; 4], body: &[u8]| {
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&0u32.to_be_bytes());
    };
    let header = [
        &u32::from(entry.pixel_width).to_be_bytes()[..],
        &u32::from(entry.pixel_height).to_be_bytes(),
        &[8, 6, 0, 0, 0],
    ]
    .concat();
    chunk(b"IHDR", &header);
    let padding = 3 * rdx_session::still::CHUNK_BYTES + 1000 * usize::from(entry.id);
    let body: Vec<u8> = (0..padding).map(|at| (at % 251) as u8 ^ entry.id).collect();
    chunk(b"IDAT", &body);
    chunk(b"IEND", &[]);
    bytes
}

/// A display of the host's list: `id` at `x` in a row, 1440 points high.
pub(super) fn a_display(id: u8, x: i32, width: u16) -> Entry {
    Entry {
        id,
        is_main: id == 1,
        is_built_in: id == 1,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: width * 2,
        pixel_height: 2880,
        scale_percent: 200,
        x,
        y: 0,
        width,
        height: 1440,
        refresh_hz: 60,
        rotation: 0,
    }
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            serves_direct: true,
            list: vec![wired(), tailnet()],
            tries_a_grant: false,
            features: vec![
                FEATURE_INPUT,
                FEATURE_VIEWPORT,
                FEATURE_CURSOR,
                FEATURE_CLIPBOARD,
            ],
            displays: vec![a_display(1, 0, 1512), a_display(2, 1512, 1280)],
            answers_selects: true,
            occupancy: "vacant",
            screen_capture: "verified",
            accessibility: "verified",
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
            thumbnail: None,
            stills: Stills::Takes,
            mic_auto_answer: None,
            drops_udp_hello: false,
        }
    }
}

pub(super) enum Command {
    /// The host is stopping: it says so, disconnects and closes.
    Stop,
    /// The host stops hosting on the local network: the session's approval is taken back.
    TurnLanHostingOff,
    /// The connection is lost under the session: the host's end of it goes away with nothing
    /// said, as when the network between them drops it, and its port takes the next join.
    LoseConnection,
    /// The host's addresses changed.
    List(Vec<PathEntry>),
    /// The host's cursor is now this one, by the hash a host tells cursors apart by. None is
    /// a cursor the host has no picture of.
    Cursor(u64, Option<CursorImage>),
    /// The host sends these bytes as a `control` signal, whatever they are.
    Control(Vec<u8>),
    /// The host sends this many cursor messages as fast as the session takes them.
    Burst(u32),
    /// The host's relay starts again, as after its capture restarted: it greets anew.
    RestartCursor,
    /// What the host's speaker sends from here on, in a session that settled `audio`.
    Sound(Sound),
    /// The display of this id is unplugged: the host falls back to its main display where it
    /// was the one shown.
    RemoveDisplay(u8),
    /// Sends a `MIC_STATE` control frame and updates `takes_mic` (`Active` => true).
    MicState(MicState),
}

/// What the host's speaker sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sound {
    /// A tone, 440 Hz on the left and 660 Hz on the right: one AUDIO every 10 ms.
    Tone,
    /// One AUDIO with PAUSE, then nothing, as a host does after 200 ms of silence.
    Pause,
    /// Nothing, with no PAUSE before it, as a host whose sound sharing was turned off.
    Off,
    /// Bodies within the table whose Opus frame is 20 ms long, which the decoder refuses.
    Refused,
    /// The audio probe's challenge (`CHALLENGE_STEPS`) over and over, a second of silence
    /// between turns.
    #[cfg(feature = "development")]
    Challenge,
}

/// The six steps of the challenge `Sound::Challenge` plays: the left and right frequency of
/// each, in Hz.
#[cfg(feature = "development")]
pub(super) const CHALLENGE_STEPS: [(u16, u16); 6] = [
    (659, 1747),
    (2539, 997),
    (1451, 2801),
    (1999, 1213),
    (823, 2251),
    (3163, 523),
];

/// A second of silence after each turn of the challenge, in frames.
#[cfg(feature = "development")]
const CHALLENGE_PAD: usize = 48_000;

/// What the host saw of its sessions.
#[derive(Default)]
pub(super) struct HostSeen {
    actions: Mutex<Vec<Action>>,
    viewports: Mutex<Vec<Viewport>>,
    /// The QUALITY_REQUESTs the viewer sent, with when each arrived, in order.
    quality_requests: Mutex<Vec<(Instant, rdx_input::quality::Request)>>,
    offers: Mutex<Vec<Instant>>,
    pub(super) codec_offers: Mutex<Vec<(u16, u8)>>,
    has_ended_cleanly: AtomicBool,
    grant_refusal: Mutex<Option<bool>>,
    connections: Mutex<Vec<Instant>>,
    modes: Mutex<Vec<CursorMode>>,
    controls: AtomicU32,
    sent_controls: AtomicU32,
    clipboard_messages: AtomicU32,
    /// What the host's clipboard holds. A test sets it; a transfer to the host writes it.
    pub clipboard_text: Mutex<Option<String>>,
    clipboard_writes: Mutex<Vec<String>>,
    /// Every DISPLAY_SELECT and DISPLAY_READY the viewer sent, with when each arrived.
    display_selects: Mutex<Vec<(Instant, Select)>>,
    display_readies: Mutex<Vec<(Instant, Ready)>>,
    /// Every DISPLAY_STATE the host sent, with when.
    display_states: Mutex<Vec<(Instant, DisplayState)>>,
    /// Every RDXI packet the input lane forwarded, with when the host's loop took it.
    packets: Mutex<Vec<(Instant, Vec<u8>)>>,
    /// Every APP_OPEN and APP_WINDOW_SIZE the viewer sent, the sizes with when.
    app_opens: Mutex<Vec<String>>,
    app_sizes: Mutex<Vec<(Instant, rdx_input::app_window::Size)>>,
    /// Every still message the viewer sent, by its kind: `request` or `cancel`.
    still_messages: Mutex<Vec<&'static str>>,
    /// Every `MIC_REQUEST` the viewer sent, in order.
    mic_requests: Mutex<Vec<MicRequest>>,
    /// Every `MIC_AUDIO` (0x31) body received on the Direct v2 host receiver, in order.
    mic_packets: Mutex<Vec<Vec<u8>>>,
}

impl HostSeen {
    pub(super) fn mic_requests(&self) -> Vec<MicRequest> {
        self.mic_requests.lock().unwrap().clone()
    }

    pub(super) fn mic_packets(&self) -> Vec<Vec<u8>> {
        self.mic_packets.lock().unwrap().clone()
    }

    /// Every still message the viewer sent, by its kind, in order.
    pub(super) fn still_messages(&self) -> Vec<&'static str> {
        self.still_messages.lock().unwrap().clone()
    }

    pub(super) fn display_selects(&self) -> Vec<(Instant, Select)> {
        self.display_selects.lock().unwrap().clone()
    }

    pub(super) fn display_readies(&self) -> Vec<(Instant, Ready)> {
        self.display_readies.lock().unwrap().clone()
    }

    pub(super) fn display_states(&self) -> Vec<(Instant, DisplayState)> {
        self.display_states.lock().unwrap().clone()
    }

    pub(super) fn packets(&self) -> Vec<(Instant, Vec<u8>)> {
        self.packets.lock().unwrap().clone()
    }

    pub(super) fn app_opens(&self) -> Vec<String> {
        self.app_opens.lock().unwrap().clone()
    }

    pub(super) fn app_sizes(&self) -> Vec<(Instant, rdx_input::app_window::Size)> {
        self.app_sizes.lock().unwrap().clone()
    }

    /// The QUALITY_REQUESTs the viewer sent, with when each arrived, in order.
    pub(super) fn quality_requests(&self) -> Vec<(Instant, rdx_input::quality::Request)> {
        self.quality_requests.lock().unwrap().clone()
    }

    /// When each connection to the host's port arrived, a pairing's included.
    pub(super) fn connections(&self) -> Vec<Instant> {
        self.connections.lock().unwrap().clone()
    }

    /// What the host's `Controller` did to the desktop.
    pub(super) fn actions(&self) -> Vec<Action> {
        self.actions.lock().unwrap().clone()
    }

    /// The sizes the viewer reported, in order.
    pub(super) fn viewports(&self) -> Vec<Viewport> {
        self.viewports.lock().unwrap().clone()
    }

    /// When each DM_OFFER arrived.
    pub(super) fn offers(&self) -> Vec<Instant> {
        self.offers.lock().unwrap().clone()
    }

    /// The viewer's disconnect arrived on an open session.
    pub(super) fn has_ended_cleanly(&self) -> bool {
        self.has_ended_cleanly.load(Ordering::Acquire)
    }

    /// Whether the session refused the host's grant as a `direct` signal. None before the
    /// host tried.
    pub(super) fn grant_refusal(&self) -> Option<bool> {
        *self.grant_refusal.lock().unwrap()
    }

    /// Every cursor mode the viewer sent, in order.
    pub(super) fn modes(&self) -> Vec<CursorMode> {
        self.modes.lock().unwrap().clone()
    }

    /// How many `control` signals the viewer sent, of any kind.
    pub(super) fn controls(&self) -> u32 {
        self.controls.load(Ordering::Acquire)
    }

    /// How many `control` signals the host gave its session to write.
    pub(super) fn sent_controls(&self) -> u32 {
        self.sent_controls.load(Ordering::Acquire)
    }

    /// How many clipboard signals the viewer sent.
    pub(super) fn clipboard_messages(&self) -> u32 {
        self.clipboard_messages.load(Ordering::Acquire)
    }

    /// Every text that was written to the host's clipboard, in order.
    pub(super) fn clipboard_writes(&self) -> Vec<String> {
        self.clipboard_writes.lock().unwrap().clone()
    }
}

/// The host's desktop: every action its `Controller` emitted.
#[derive(Clone, Default)]
struct Desktop(Arc<HostSeen>);

impl InputSink for Desktop {
    type Error = ();

    fn emit(&mut self, action: Action) -> Result<(), ()> {
        self.0.actions.lock().unwrap().push(action);
        Ok(())
    }
}

/// The host's input sink: every RDXI packet the lane forwarded, in lane order.
#[derive(Default)]
struct Lane(Mutex<VecDeque<Vec<u8>>>);

impl HostInputSink for Lane {
    fn forward(&self, rdxi: &[u8], _latest: bool) -> bool {
        self.0.lock().unwrap().push_back(rdxi.to_vec());
        true
    }
}

/// A 60 fps synthetic encoder behind the admission gate, as the Direct crate's own
/// loopback tests have.
struct Encoder {
    is_running: Arc<AtomicBool>,
    wants_key: Arc<AtomicBool>,
    /// The picture is stopped while the host re-points its capture.
    is_held: Arc<AtomicBool>,
    is_done: Arc<AtomicBool>,
    /// The wire id of the codec the host answered with.
    codec: Arc<AtomicU8>,
}

impl Encoder {
    fn start(sink: FrameSink) -> Self {
        let encoder = Self {
            is_running: Arc::new(AtomicBool::new(false)),
            wants_key: Arc::new(AtomicBool::new(true)),
            is_held: Arc::new(AtomicBool::new(false)),
            is_done: Arc::new(AtomicBool::new(false)),
            codec: Arc::new(AtomicU8::new(rdx_direct_media::VideoCodec::H264.id())),
        };
        let (is_running, wants_key, is_held, is_done, codec) = (
            encoder.is_running.clone(),
            encoder.wants_key.clone(),
            encoder.is_held.clone(),
            encoder.is_done.clone(),
            encoder.codec.clone(),
        );
        std::thread::spawn(move || {
            let period = Duration::from_secs(1) / 60;
            let mut next_frame = Instant::now() + period;
            while !is_done.load(Ordering::Acquire) {
                wait_until(next_frame);
                next_frame += period;
                if next_frame <= Instant::now() {
                    next_frame = Instant::now() + period;
                }
                let is_stopped = is_held.load(Ordering::Acquire);
                if !is_running.load(Ordering::Acquire) || is_stopped || !sink.ready() {
                    continue;
                }
                let key = wants_key.swap(false, Ordering::AcqRel);
                let mut data = vec![0x5au8; if key { 60_000 } else { 5_000 }];
                data[..4].copy_from_slice(&[0, 0, 0, 1]);
                let now = rdx_direct_media::now_us();
                let frame = EncodedFrame {
                    data,
                    codec: rdx_direct_media::VideoCodec::from_id(codec.load(Ordering::Acquire))
                        .expect("a codec the host answered with"),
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
            }
        });
        encoder
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.is_done.store(true, Ordering::Release);
    }
}

/// The key of a viewer the host is to forget, until it has.
type Forgetting = Arc<Mutex<Option<[u8; 44]>>>;

/// How the host's port answers, apart from serving: how many of the next connections it
/// closes with nothing said, as a network does that loses a connection before the host's
/// answer.
#[derive(Clone, Default)]
struct Port {
    closes_next: Arc<AtomicU32>,
    /// Every connection is taken and kept open with nothing said, as by an address that
    /// drops what follows the connection, or a host whose admission is all taken. Once this
    /// is false again, the connections it kept are closed.
    holds: Arc<AtomicBool>,
}

/// A running host. Dropping it stops its thread and removes its store.
pub(super) struct Host {
    /// Where the host listens.
    pub route: SocketAddr,
    /// The host's key and its pairing window, as an invitation it draws names them.
    pub key: [u8; 44],
    pub pairing_instance: [u8; 16],
    pub seen: Arc<HostSeen>,
    commands: mpsc::UnboundedSender<Command>,
    forgetting: Forgetting,
    port: Port,
    is_quitting: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Held to the end: the fields above are let go of first. A host started beside another
    /// holds none: the first holds it for both.
    _turn: Option<MutexGuard<'static, ()>>,
}

impl Host {
    /// Starts a host that listens on loopback with a pairing invitation open.
    pub(super) fn start(options: HostOptions) -> Self {
        let turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::started(options, Some(turn))
    }

    /// A second host, of its own key and store, beside `first`, which holds the turn for both:
    /// two hosts and a viewer own three stores, which a process allows.
    pub(super) fn start_beside(_first: &Host, options: HostOptions) -> Self {
        Self::started(options, None)
    }

    fn started(options: HostOptions, turn: Option<MutexGuard<'static, ()>>) -> Self {
        let seen = Arc::new(HostSeen::default());
        let is_quitting = Arc::new(AtomicBool::new(false));
        let (commands, received) = mpsc::unbounded_channel();
        let (listening, route) = std::sync::mpsc::channel();
        let forgetting = Forgetting::default();
        let port = Port::default();
        let thread = {
            let (seen, is_quitting) = (seen.clone(), is_quitting.clone());
            let received = (received, forgetting.clone(), port.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(listen(options, seen, received, is_quitting, listening));
            })
        };
        let (route, key, pairing_instance) = route.recv_timeout(Duration::from_secs(30)).unwrap();
        Self {
            route,
            key,
            pairing_instance,
            seen,
            commands,
            forgetting,
            port,
            is_quitting,
            thread: Some(thread),
            _turn: turn,
        }
    }

    /// The host's port closes the next `connections` connections with nothing said.
    pub(super) fn close_next(&self, connections: u32) {
        self.port.closes_next.store(connections, Ordering::Release);
    }

    /// The host's port takes every connection from here on and says nothing on any.
    pub(super) fn hold_every_connection(&self) {
        self.port.holds.store(true, Ordering::Release);
    }

    /// The host's port closes the connections it held, with nothing said, and serves every
    /// connection from here on.
    pub(super) fn answer_every_connection(&self) {
        self.port.holds.store(false, Ordering::Release);
    }

    pub(super) fn send(&self, command: Command) {
        self.commands.send(command).ok().unwrap();
    }

    /// Has the host forget the viewer with the key `viewer`, between sessions, as a running
    /// host does for `rdx devices forget`. Comes back once the pairing is revoked.
    pub(super) fn forget(&self, viewer: [u8; 44]) {
        *self.forgetting.lock().unwrap() = Some(viewer);
        let is_forgotten = || self.forgetting.lock().unwrap().is_none();
        super::wait_for("the host to forget its viewer", is_forgotten);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.is_quitting.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn status(options: &HostOptions) -> HostStatus {
    HostStatus {
        availability: Default::default(),
        listener: "listening".into(),
        screen_capture: options.screen_capture.into(),
        accessibility: options.accessibility.into(),
        desktop: "preflight_verified".into(),
        occupancy: options.occupancy.into(),
    }
}

/// The host's listener: pairing, status and one desktop session at a time.
async fn listen(
    options: HostOptions,
    seen: Arc<HostSeen>,
    received: (mpsc::UnboundedReceiver<Command>, Forgetting, Port),
    is_quitting: Arc<AtomicBool>,
    listening: std::sync::mpsc::Sender<(SocketAddr, [u8; 44], [u8; 16])>,
) {
    let (mut commands, forgetting, port) = received;
    let root = Root::new("host");
    let patience = || tokio::time::Instant::now() + Duration::from_secs(15);
    let channel = ExperimentalStoreChannel::Development;
    // The test before lets go of its stores on threads of their own, a moment after it ended.
    let host = loop {
        match ExperimentalLanHost::open(root.0.clone(), channel, patience()).await {
            Err(rdx_session::lan::StoreError::Busy) => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            opened => break opened.unwrap(),
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    host.open_invitation(PairingCode::parse(CODE).unwrap())
        .await
        .unwrap();
    let listens_at = listener.local_addr().unwrap();
    listening
        .send((listens_at, *host.public_key(), *host.host_instance()))
        .unwrap();
    let instance: HostInstance = "a".repeat(64).parse().unwrap();
    let features: Vec<String> = options
        .features
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let service = if options.serves_direct {
        DesktopService::with_direct(Features::new(features).unwrap())
    } else {
        DesktopService::unavailable()
    };
    let mut held = Vec::new();
    while !is_quitting.load(Ordering::Acquire) {
        let viewer = *forgetting.lock().unwrap();
        if let Some(viewer) = viewer {
            let paired = pairings_under(&root.0).unwrap();
            let is_the_viewer = |pairing: &&LocalPairing| {
                pairing.role() == PairingRole::Host && pairing.peer_key() == viewer.as_slice()
            };
            let generation = paired.iter().find(is_the_viewer).unwrap().generation();
            host.revoke(&viewer, generation, patience()).await.unwrap();
            *forgetting.lock().unwrap() = None;
        }
        if !port.holds.load(Ordering::Acquire) {
            held.clear();
        }
        let accepted = tokio::time::timeout(Duration::from_millis(20), listener.accept()).await;
        let Ok(Ok((socket, _))) = accepted else {
            continue;
        };
        seen.connections.lock().unwrap().push(Instant::now());
        if port.holds.load(Ordering::Acquire) {
            held.push(socket);
            continue;
        }
        // Only this thread counts down; a test sets the number before its session starts.
        let left = port.closes_next.load(Ordering::Acquire);
        if left > 0 {
            port.closes_next.store(left - 1, Ordering::Release);
            drop(socket);
            continue;
        }
        match host.ingress(socket, &instance, patience()).await {
            Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Status(request))) => {
                let _ = match &options.thumbnail {
                    Some(picture) if request.is_thumbnail() => {
                        request.thumbnail(picture.clone()).await
                    }
                    _ => request.status(status(&options)).await,
                };
            }
            Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request)))
                if options.screen_capture == "not_granted"
                    || options.accessibility == "not_granted" =>
            {
                drop(request);
            }
            Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request))) => {
                if let Ok(session) = request.desktop(&service).await {
                    serve(session, &options, &seen, &mut commands, &is_quitting).await;
                }
            }
            _ => {}
        }
    }
}

/// Writes still under way, and what the `direct` lane has not taken yet.
#[derive(Default)]
struct Writes {
    waiting: VecDeque<Vec<u8>>,
    receipts: Vec<SendReceipt>,
}

impl Writes {
    /// False when the session ended under a write.
    fn go_on(&mut self, session: &mut Session) -> bool {
        let mut is_open = true;
        self.receipts
            .retain_mut(|receipt| match receipt.try_complete() {
                Ok(None) => true,
                Ok(Some(())) => false,
                Err(_) => {
                    is_open = false;
                    false
                }
            });
        while let Some(message) = self.waiting.front() {
            match session.enqueue_direct(message) {
                Ok(Some(receipt)) => {
                    self.receipts.push(receipt);
                    self.waiting.pop_front();
                }
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        is_open
    }

    async fn finish(&mut self, session: &mut Session) {
        let until = Instant::now() + Duration::from_millis(500);
        while self.go_on(session) && !self.receipts.is_empty() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// The host's clipboard on a session that settled the feature: the engine in the host's
/// role, the messages it has for the viewer, and the one that is being written.
struct HostClipboard {
    engine: ClipboardEngine,
    waiting: VecDeque<ClipboardMessage>,
    receipt: Option<SendReceipt>,
    /// The clipboard's mark when this session last read or wrote it, as a host keeps it.
    mark: u64,
}

/// The host's clipboard mark: it moves whenever its text does, as a real one moves with
/// each copy.
fn clipboard_mark(seen: &HostSeen) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    seen.clipboard_text.lock().unwrap().hash(&mut hasher);
    hasher.finish()
}

impl HostClipboard {
    /// Under `clipboard-keys`, answers a `RequestChanged` that waits once the mark moved.
    fn watch(&mut self, seen: &HostSeen, now_ns: u64) {
        if self.engine.watching() {
            let changed = clipboard_mark(seen) != self.mark;
            let effects = self.engine.changed(Some(changed), now_ns);
            self.does(effects, seen, now_ns);
        }
    }

    /// Does what the engine asks: a read gives the host's text, and a write takes it.
    fn does(&mut self, effects: Vec<Effect>, seen: &HostSeen, now_ns: u64) {
        for effect in effects {
            match effect {
                Effect::Send(message) => self.waiting.push_back(message),
                Effect::Read { id, .. } => {
                    self.mark = clipboard_mark(seen);
                    let read = Ok(seen.clipboard_text.lock().unwrap().clone());
                    let effects = self.engine.read_completed(&id, read, now_ns);
                    self.does(effects, seen, now_ns);
                }
                Effect::Write { id, content, .. } => {
                    let rdx_session::clipboard::Content::Text(text) = content else {
                        let effects = self.engine.write_completed(&id, Status::Failed, now_ns);
                        self.does(effects, seen, now_ns);
                        continue;
                    };
                    seen.clipboard_writes.lock().unwrap().push(text.clone());
                    *seen.clipboard_text.lock().unwrap() = Some(text);
                    self.mark = clipboard_mark(seen);
                    let effects = self.engine.write_completed(&id, Status::Success, now_ns);
                    self.does(effects, seen, now_ns);
                }
                Effect::CancelLocal { .. } | Effect::Result { .. } => {}
            }
        }
    }

    /// Gives the session's one-slot lane the next message. False when the session ended.
    fn go_on(&mut self, session: &mut Session) -> bool {
        if let Some(receipt) = &mut self.receipt {
            match receipt.try_complete() {
                Ok(None) => return true,
                Ok(Some(())) => self.receipt = None,
                Err(_) => return false,
            }
        }
        let next = self.waiting.pop_front();
        let Some(message) = next.or_else(|| self.engine.next_transfer_message()) else {
            return true;
        };
        match session.enqueue_clipboard(message.clone()) {
            Ok(Some(receipt)) => self.receipt = Some(receipt),
            Ok(None) => self.waiting.push_front(message),
            Err(_) => return false,
        }
        true
    }
}

/// The host's stills on a session that settled the feature: the session crate's rules in the
/// host's role, what the host sends that breaks them, and the one message being written.
struct HostStills {
    engine: StillHost,
    answer: Stills,
    displays: Vec<Entry>,
    /// Whether the first still was held.
    has_held: bool,
    broken: VecDeque<StillMessage>,
    receipt: Option<SendReceipt>,
}

impl HostStills {
    /// One still message from the viewer. False when it broke the rules.
    fn receive(&mut self, message: StillMessage, seen: &HostSeen) -> bool {
        let kind = match message {
            StillMessage::Request { .. } => "request",
            _ => "cancel",
        };
        seen.still_messages.lock().unwrap().push(kind);
        let Ok(take) = self.engine.receive(message) else {
            return false;
        };
        let Some(Take { id, target }) = take else {
            return true;
        };
        match self.answer {
            Stills::HoldsTheFirst if !self.has_held => self.has_held = true,
            Stills::Breaks => self.break_rules(id, target),
            _ => {
                let taken = self.take(target);
                self.engine.taken(&id, taken);
            }
        }
        true
    }

    /// An image of one byte, declared as the target asks, and two bytes of it.
    fn break_rules(&mut self, id: StillId, target: StillTarget) {
        let display = match target {
            StillTarget::Window {} => None,
            StillTarget::Display { display } => Some(display),
            StillTarget::Displays {} => Some(1),
        };
        let image = StillImage {
            display,
            width: 1,
            height: 1,
            bytes: 1,
        };
        self.broken.push_back(StillMessage::Begin {
            id: id.clone(),
            images: vec![image],
        });
        self.broken.push_back(StillMessage::Chunk {
            id,
            image: 0,
            offset: 0,
            bytes: vec![0; 2],
        });
    }

    /// What the host's capture takes of `target`: the session shows the desktop.
    fn take(&self, target: StillTarget) -> Result<Vec<TakenImage>, StillReason> {
        let image = |entry: &Entry| TakenImage {
            display: Some(entry.id),
            png: still_of(entry),
        };
        match target {
            StillTarget::Window {} => Err(StillReason::NoWindow),
            StillTarget::Display { display } => {
                let entry = self.displays.iter().find(|entry| entry.id == display);
                let entry = entry.ok_or(StillReason::UnknownDisplay)?;
                Ok(vec![image(entry)])
            }
            StillTarget::Displays {} => Ok(self.displays.iter().map(image).collect()),
        }
    }

    /// Gives the session's one-slot lane the next message. False when the session ended.
    fn go_on(&mut self, session: &mut Session) -> bool {
        if let Some(receipt) = &mut self.receipt {
            match receipt.try_complete() {
                Ok(None) => return true,
                Ok(Some(())) => self.receipt = None,
                Err(_) => return false,
            }
        }
        let next = self.broken.pop_front();
        let Some(message) = next.or_else(|| self.engine.next_message()) else {
            return true;
        };
        match session.enqueue_still(message.clone()) {
            Ok(Some(receipt)) => self.receipt = Some(receipt),
            Ok(None) => self.broken.push_front(message),
            Err(_) => return false,
        }
        true
    }
}

/// How long the host's picture stops while it re-points its capture, before its state.
const REPOINT: Duration = Duration::from_millis(30);
/// How long after its state the new picture's first frame is captured.
const STATE_LEAD: Duration = Duration::from_millis(150);

/// Where the host's display machine is.
#[derive(Clone, Copy)]
enum Phase {
    Idle,
    /// The lease ended and the picture stopped: at `at` capture shows `display`.
    Repointing {
        at: Instant,
        display: u8,
        reason: PictureReason,
        serial: Option<u16>,
    },
    /// The state went out: at `until` the new picture starts.
    Holding {
        until: Instant,
    },
}

/// The host's displays in a session that settled `displays`.
struct HostDisplays {
    entries: Vec<Entry>,
    current: u8,
    list_rev: u16,
    picture_gen: u16,
    layout_gen: u16,
    select_serial: u16,
    select_result: SelectResult,
    reason: PictureReason,
    is_input_held: bool,
    /// The picture whose DISPLAY_READY lets grants go out again.
    awaiting_ready: Option<u16>,
    answers: bool,
    phase: Phase,
    /// The newest select, waiting for the switch under way to end.
    waiting: Option<Select>,
}

impl HostDisplays {
    fn new(entries: Vec<Entry>, answers: bool) -> Self {
        let current = entries.first().map_or(0, |entry| entry.id);
        Self {
            entries,
            current,
            list_rev: 1,
            picture_gen: 0,
            layout_gen: 0,
            select_serial: 0,
            select_result: SelectResult::Applied,
            reason: PictureReason::SessionStart,
            is_input_held: false,
            awaiting_ready: None,
            answers,
            phase: Phase::Idle,
            waiting: None,
        }
    }

    fn state(&self) -> DisplayState {
        DisplayState {
            is_input_held: self.is_input_held,
            has_more_displays: false,
            list_rev: self.list_rev,
            picture_gen: self.picture_gen,
            layout_gen: self.layout_gen,
            select_serial: self.select_serial,
            select_result: self.select_result,
            reason: self.reason,
            current_display: self.current,
            displays: self.entries.clone(),
        }
    }

    /// A new picture, whose first frame is the next one submitted.
    fn begin(&mut self, layout_gen: u16, reason: PictureReason, holds_input: bool) {
        self.picture_gen = self.picture_gen.wrapping_add(1).max(1);
        self.layout_gen = layout_gen;
        self.reason = reason;
        self.is_input_held = holds_input;
        self.awaiting_ready = holds_input.then_some(self.picture_gen);
    }

    /// No grant goes out from the lease's end to the DISPLAY_READY of the new picture.
    fn holds_grants(&self) -> bool {
        !matches!(self.phase, Phase::Idle) || self.awaiting_ready.is_some()
    }

    fn send(&self, controls: &mut VecDeque<Vec<u8>>, seen: &HostSeen) {
        let state = self.state();
        controls.push_back(encode_state(&state).unwrap());
        seen.display_states
            .lock()
            .unwrap()
            .push((Instant::now(), state));
    }
}

/// What the host's display machine does on one turn of its loop.
struct Turn<'a> {
    controller: &'a mut HostController,
    desktop: &'a mut Controller<Desktop>,
    encoder: &'a Encoder,
    controls: &'a mut VecDeque<Vec<u8>>,
    seen: &'a HostSeen,
    clock: Instant,
}

impl Turn<'_> {
    /// Ends the lease and stops the picture: capture shows `display` a moment later.
    fn repoint(
        &mut self,
        displays: &mut HostDisplays,
        display: u8,
        reason: PictureReason,
        serial: Option<u16>,
    ) {
        let _ = self.desktop.revoke_lease(self.clock.elapsed());
        self.encoder.is_held.store(true, Ordering::Release);
        displays.phase = Phase::Repointing {
            at: Instant::now() + REPOINT,
            display,
            reason,
            serial,
        };
    }

    fn step(&mut self, displays: &mut HostDisplays) {
        let now = Instant::now();
        match displays.phase {
            Phase::Idle => {
                let Some(select) = displays.waiting.take() else {
                    return;
                };
                let entry = displays
                    .entries
                    .iter()
                    .find(|entry| entry.id == select.display);
                match entry {
                    Some(entry) if entry.is_selectable && entry.id != displays.current => {
                        let reason = PictureReason::Requested;
                        self.repoint(displays, select.display, reason, Some(select.serial));
                    }
                    found => {
                        displays.select_serial = select.serial;
                        displays.select_result = match found {
                            Some(entry) if entry.is_selectable => SelectResult::Applied,
                            _ => SelectResult::NoSuchDisplay,
                        };
                        displays.send(self.controls, self.seen);
                    }
                }
            }
            Phase::Repointing {
                at,
                display,
                reason,
                serial,
            } if now >= at => {
                displays.current = display;
                if let Some(serial) = serial {
                    displays.select_serial = serial;
                    displays.select_result = SelectResult::Applied;
                }
                displays.begin(self.controller.begin_layout(), reason, true);
                displays.send(self.controls, self.seen);
                displays.phase = Phase::Holding {
                    until: now + STATE_LEAD,
                };
            }
            Phase::Holding { until } if now >= until => {
                self.encoder.wants_key.store(true, Ordering::Release);
                self.encoder.is_held.store(false, Ordering::Release);
                displays.phase = Phase::Idle;
            }
            _ => {}
        }
    }

    /// The display of `id` is unplugged.
    fn remove(&mut self, displays: &mut HostDisplays, id: u8) {
        displays.entries.retain(|entry| entry.id != id);
        displays.list_rev = displays.list_rev.wrapping_add(1);
        if displays.current != id {
            displays.send(self.controls, self.seen);
            return;
        }
        let main = displays.entries.first().map_or(0, |entry| entry.id);
        self.repoint(displays, main, PictureReason::DisplayRemoved, None);
    }
}

/// One `direct` session, from its acceptance to its end.
async fn serve(
    mut session: Session,
    options: &HostOptions,
    seen: &Arc<HostSeen>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    is_quitting: &AtomicBool,
) {
    let lane = Arc::new(Lane::default());
    let input: Arc<dyn HostInputSink> = lane.clone();
    let config = HostConfig {
        enabled: true,
        preferred_port: 0,
        ephemeral_fallback: true,
        wake: Arc::new(|| {}),
        admission: Arc::new(|| {}),
        input: Some(input),
        encoders: options.encoders,
    };
    let mut controller = HostController::new_for(DmVersion::V2, config).unwrap();
    controller.set_allow_loopback(true);
    let binding = session
        .direct_binding()
        .expect("a direct session's binding");
    let mut binding_bytes = *binding.as_bytes();
    if options.drops_udp_hello {
        binding_bytes[31] ^= 1;
    }
    controller.set_binding(binding_bytes).unwrap();
    if !options.list.is_empty() {
        controller.set_paths(&options.list).unwrap();
    }
    let encoder = Encoder::start(controller.frame_sink());
    // The speaker runs only where the session settled the feature, as a host's lane does.
    let speaker = session.features().contains(FEATURE_AUDIO).then(|| {
        controller.enable_audio();
        Speaker::start(controller.audio_sink())
    });
    let mut mic_rx = session
        .features()
        .contains(FEATURE_MICROPHONE)
        .then(|| controller.take_mic_receiver())
        .flatten();
    let clock = Instant::now();
    let epoch = SessionEpoch::new(1).unwrap();
    let mut desktop = Controller::new(epoch, Desktop(seen.clone()));
    let mut displays = session
        .features()
        .contains(FEATURE_DISPLAYS)
        .then(|| HostDisplays::new(options.displays.clone(), options.answers_selects));
    let mut is_validated = false;
    let mut writes = Writes::default();
    // The cursor relay runs only where the session settled the feature, as a host's does.
    let mut relay = CursorRelay::new();
    if session.features().contains(FEATURE_CURSOR) {
        relay.start(clock.elapsed());
    }
    let mut controls: VecDeque<Vec<u8>> = VecDeque::new();
    let mut burst = 0u32;
    let mut clipboard = session
        .features()
        .contains(FEATURE_CLIPBOARD)
        .then(|| HostClipboard {
            engine: ClipboardEngine::new(
                Role::Host,
                rdx_session::clipboard::Settled::of(session.features()),
            ),
            waiting: VecDeque::new(),
            receipt: None,
            mark: clipboard_mark(seen),
        });
    if let Some(clipboard) = &mut clipboard {
        // A host says nothing of its clipboard until the viewer said that it takes part.
        assert!(clipboard.engine.set_connected(true).is_empty());
    }
    let mut stills = session
        .features()
        .contains(rdx_session::FEATURE_STILLS)
        .then(|| HostStills {
            engine: StillHost::new(),
            answer: options.stills,
            displays: options.displays.clone(),
            has_held: false,
            broken: VecDeque::new(),
            receipt: None,
        });
    if options.tries_a_grant {
        let refused = session.enqueue_direct(&a_grant()).map(drop);
        let is_refused = refused == Err(Error::InvalidProtocol);
        *seen.grant_refusal.lock().unwrap() = Some(is_refused);
    }
    while !is_quitting.load(Ordering::Acquire) {
        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Stop => {
                    controller.stop();
                    let stopped = session.enqueue_host_stopped();
                    let disconnect = session.enqueue(Signal::Disconnect);
                    writes.receipts.extend(stopped);
                    writes.receipts.extend(disconnect);
                    writes.finish(&mut session).await;
                    let _ = session.close().await;
                    return;
                }
                Command::TurnLanHostingOff => session.lan_approval().unwrap().withdraw(),
                // The session, its media and its picture are dropped here, unclosed.
                Command::LoseConnection => return,
                Command::List(list) => controller.set_paths(&list).unwrap(),
                Command::Cursor(hash, image) => relay.observe(hash, image),
                Command::Control(message) => controls.push_back(message),
                Command::Burst(messages) => burst += messages,
                Command::RestartCursor => relay.start(clock.elapsed()),
                Command::Sound(sound) => {
                    if let Some(speaker) = &speaker {
                        *speaker.sound.lock().unwrap() = sound;
                    }
                }
                Command::RemoveDisplay(id) => {
                    if let Some(displays) = &mut displays {
                        let mut turn = Turn {
                            controller: &mut controller,
                            desktop: &mut desktop,
                            encoder: &encoder,
                            controls: &mut controls,
                            seen,
                            clock,
                        };
                        turn.remove(displays, id);
                    }
                }
                Command::MicState(state) => {
                    controller.set_takes_mic(state.state == MicHostState::Active);
                    controls.push_back(encode_mic_state(state).unwrap().to_vec());
                }
            }
        }
        if let Some(rx) = &mut mic_rx {
            while let Some(pkt) = rx.pop() {
                seen.mic_packets
                    .lock()
                    .unwrap()
                    .push(pkt.as_bytes().to_vec());
            }
        }
        if let Some(displays) = &mut displays {
            let mut turn = Turn {
                controller: &mut controller,
                desktop: &mut desktop,
                encoder: &encoder,
                controls: &mut controls,
                seen,
                clock,
            };
            turn.step(displays);
        }
        // What the relay has for the viewer goes behind what a test queued by hand.
        while let Some(message) = relay.next_message(clock.elapsed()) {
            controls.push_back(message);
        }
        // One of a burst at a time, so that the lane's own pace is the burst's.
        let mut next_of_burst = |controls: &mut VecDeque<Vec<u8>>| {
            if burst > 0 && controls.is_empty() {
                burst -= 1;
                controls.push_back(b"RDXI\x01\x84".to_vec());
            }
        };
        next_of_burst(&mut controls);
        while let Some(message) = controls.front() {
            match session.enqueue_control(message) {
                Ok(Some(receipt)) => {
                    writes.receipts.push(receipt);
                    seen.sent_controls.fetch_add(1, Ordering::AcqRel);
                }
                Ok(None) => break,
                // A message the session does not carry is dropped, and the session goes on.
                Err(_) => {}
            }
            controls.pop_front();
            next_of_burst(&mut controls);
        }
        if let Some(clipboard) = &mut clipboard {
            clipboard.watch(seen, clock.elapsed().as_nanos() as u64);
            if !clipboard.go_on(&mut session) {
                break;
            }
        }
        if let Some(stills) = &mut stills {
            if !stills.go_on(&mut session) {
                break;
            }
        }
        while let Some(action) = controller.poll() {
            match action {
                HostAction::SendControl(message) => writes.waiting.push_back(message),
                HostAction::StartCapture { codec } => {
                    is_validated = true;
                    encoder.codec.store(codec.id(), Ordering::Release);
                    encoder.is_running.store(true, Ordering::Release);
                    // The session's first picture is named with its first capture.
                    if let Some(displays) = displays.as_mut().filter(|d| d.picture_gen == 0) {
                        let layout_gen = controller.begin_layout();
                        displays.begin(layout_gen, PictureReason::SessionStart, false);
                        displays.send(&mut controls, seen);
                    }
                }
                HostAction::StopCapture => {
                    is_validated = false;
                    encoder.is_running.store(false, Ordering::Release);
                    let _ = desktop.revoke_lease(clock.elapsed());
                }
                HostAction::RequestKeyframe => encoder.wants_key.store(true, Ordering::Release),
                _ => {}
            }
        }
        let forwarded: Vec<_> = lane.0.lock().unwrap().drain(..).collect();
        for packet in forwarded {
            let _ = desktop.receive(&packet, clock.elapsed());
            seen.packets.lock().unwrap().push((Instant::now(), packet));
        }
        let holds_grants = displays.as_ref().is_some_and(HostDisplays::holds_grants);
        if is_validated && !holds_grants {
            if let Ok(Some(grant)) = desktop.tick(clock.elapsed()) {
                let _ = controller.send_grant(grant.encode());
            }
        }
        if !writes.go_on(&mut session) {
            break;
        }
        match session.receive(Duration::from_millis(2)).await {
            Ok(None) => {}
            Ok(Some(Signal::Direct { message })) => {
                if message[5] == KIND_DM_OFFER {
                    seen.offers.lock().unwrap().push(Instant::now());
                    if message.len() == 72 {
                        seen.codec_offers
                            .lock()
                            .unwrap()
                            .push((u16::from_be_bytes([message[68], message[69]]), message[70]));
                    }
                }
                controller.control(&message);
            }
            Ok(Some(Signal::Control { message })) => {
                seen.controls.fetch_add(1, Ordering::AcqRel);
                if let Ok(request) = rdx_input::quality::decode_request(&message) {
                    let arrived = (Instant::now(), request);
                    seen.quality_requests.lock().unwrap().push(arrived);
                }
                if let Some(Ok(viewport)) = rdx_input::viewport::decode(&message) {
                    seen.viewports.lock().unwrap().push(viewport);
                }
                if let Some(Ok(mode)) = rdx_input::cursor::decode_mode(&message) {
                    relay.receive_mode(mode);
                    seen.modes.lock().unwrap().push(mode);
                }
                if let Ok(open) = rdx_input::app_window::decode_open(&message) {
                    seen.app_opens.lock().unwrap().push(open.app);
                }
                if let Ok(size) = rdx_input::app_window::decode_size(&message) {
                    let arrived = (Instant::now(), size);
                    seen.app_sizes.lock().unwrap().push(arrived);
                }
                if let Ok(select) = decode_select(&message) {
                    seen.display_selects
                        .lock()
                        .unwrap()
                        .push((Instant::now(), select));
                    if let Some(displays) = displays.as_mut().filter(|d| d.answers) {
                        displays.waiting = Some(select);
                    }
                }
                if let Ok(ready) = decode_ready(&message) {
                    seen.display_readies
                        .lock()
                        .unwrap()
                        .push((Instant::now(), ready));
                    let displays = displays.as_mut();
                    if let Some(displays) =
                        displays.filter(|d| d.awaiting_ready == Some(ready.picture_gen))
                    {
                        displays.awaiting_ready = None;
                    }
                }
                if let Ok(request) = decode_mic_request(&message) {
                    seen.mic_requests.lock().unwrap().push(request);
                    if let Some(auto) = options.mic_auto_answer {
                        let reply = match request.state {
                            MicRequestState::Off => MicHostState::Ready,
                            MicRequestState::Active | MicRequestState::PushToTalk => auto,
                        };
                        controller.set_takes_mic(reply == MicHostState::Active);
                        controls.push_back(
                            encode_mic_state(MicState {
                                state: reply,
                                flags: MicStateFlags {
                                    accepts_10ms: false,
                                },
                            })
                            .unwrap()
                            .to_vec(),
                        );
                    }
                }
            }
            Ok(Some(Signal::Clipboard { message })) => {
                seen.clipboard_messages.fetch_add(1, Ordering::AcqRel);
                // The session let it through, so the feature is settled.
                let Some(clipboard) = &mut clipboard else {
                    break;
                };
                let now_ns = clock.elapsed().as_nanos() as u64;
                let Ok(effects) = clipboard.engine.on_message(message, now_ns) else {
                    break;
                };
                clipboard.does(effects, seen, now_ns);
            }
            Ok(Some(Signal::Still { message })) => {
                // The session let it through, so the feature is settled.
                let Some(stills) = &mut stills else {
                    break;
                };
                if !stills.receive(message, seen) {
                    break;
                }
            }
            Ok(Some(Signal::Disconnect)) => {
                seen.has_ended_cleanly.store(true, Ordering::Release);
                break;
            }
            Ok(Some(_)) | Err(_) => break,
        }
    }
    // Media and input stop first; closing lets a session that ended for access say why.
    controller.stop();
    drop(encoder);
    drop(speaker);
    let _ = session.close().await;
}

/// The host's audio lane, as far as a viewer can tell: what it sends of a tone.
struct Speaker {
    sound: Arc<Mutex<Sound>>,
    is_done: Arc<AtomicBool>,
}

/// One attempt's stream: its encoder, the next seq and when its first frame was captured.
struct Stream {
    attempt: u64,
    encoder: rdx_direct_audio::Encoder,
    seq: u32,
    started_us: i64,
    started: Instant,
    /// The frame before, for the next packet's redundancy.
    previous: Vec<u8>,
    /// One turn of the challenge as interleaved 16-bit samples, made when first played.
    #[cfg(feature = "development")]
    challenge: Option<Vec<i16>>,
    /// The next packet starts the stream again: the first, and the first after a pause.
    is_reset: bool,
    is_paused: bool,
}

impl Stream {
    fn new(attempt: u64) -> Self {
        Self {
            attempt,
            encoder: rdx_direct_audio::Encoder::new().unwrap(),
            seq: 0,
            started_us: rdx_direct_media::now_us(),
            started: Instant::now(),
            previous: Vec::new(),
            #[cfg(feature = "development")]
            challenge: None,
            is_reset: true,
            is_paused: false,
        }
    }

    /// The 10 ms block of `seq` in the challenge's endless turns.
    #[cfg(feature = "development")]
    fn challenge_block(&mut self, seq: u32) -> [i16; FRAME_SAMPLES] {
        let turn = self.challenge.get_or_insert_with(|| {
            let (left, right) = crate::testchallenge::pcm(&CHALLENGE_STEPS);
            let sample = |value: f32| (value * 32768.0) as i16;
            let silence = std::iter::repeat_n(0, CHALLENGE_PAD);
            let left = left
                .iter()
                .map(|&value| sample(value))
                .chain(silence.clone());
            let right = right.iter().map(|&value| sample(value)).chain(silence);
            left.zip(right)
                .flat_map(|(left, right)| [left, right])
                .collect()
        });
        let mut block = [0; FRAME_SAMPLES];
        let first = seq as usize * FRAME_SAMPLES;
        for (at, sample) in block.iter_mut().enumerate() {
            *sample = turn[(first + at) % turn.len()];
        }
        block
    }

    /// When the frame of `seq` is captured: the stream's capture runs at the real rate.
    fn due(&self) -> Instant {
        self.started + Duration::from_millis(10) * self.seq
    }

    /// One 10 ms block as the Opus frame the host would send for it.
    fn encode(&mut self, block: &[i16; FRAME_SAMPLES]) -> Vec<u8> {
        let mut frame = [0u8; rdx_direct_audio::body::PRIMARY_MAX_LEN];
        let len = self.encoder.encode(block, &mut frame).unwrap();
        frame[..len].to_vec()
    }

    /// The next AUDIO's body, or None while paused.
    fn next(&mut self, sound: Sound) -> Option<Vec<u8>> {
        let capture_us = self.started_us + i64::from(self.seq) * 10_000;
        let primary = match sound {
            Sound::Off => {
                self.seq += 1;
                self.is_reset = true;
                self.previous.clear();
                return None;
            }
            Sound::Pause if self.is_paused => {
                self.seq += 1;
                self.is_reset = true;
                self.previous.clear();
                return None;
            }
            Sound::Tone => self.encode(&tone(self.seq)),
            Sound::Pause => self.encode(&[0; FRAME_SAMPLES]),
            #[cfg(feature = "development")]
            Sound::Challenge => {
                let block = self.challenge_block(self.seq);
                self.encode(&block)
            }
            // TOC 0xfc: CELT fullband, one 20 ms frame.
            Sound::Refused => vec![0xfc, 0xff, 0xfe, 0x10],
        };
        let flags = Flags {
            reset: std::mem::take(&mut self.is_reset),
            pause: sound == Sound::Pause,
            point: BodyPoint::Full,
        };
        self.is_paused = sound == Sound::Pause;
        let redundant = std::mem::replace(&mut self.previous, primary.clone());
        let body = AudioBody {
            seq: self.seq,
            capture_us,
            flags,
            primary: &primary,
            redundant: if flags.reset { &[] } else { &redundant },
        };
        let mut out = [0u8; rdx_direct_audio::body::BODY_MAX_LEN];
        let len = encode_body(&body, &mut out).unwrap();
        self.seq += 1;
        Some(out[..len].to_vec())
    }
}

/// One 10 ms block of the tone, at half of full scale.
fn tone(seq: u32) -> [i16; FRAME_SAMPLES] {
    let mut block = [0; FRAME_SAMPLES];
    let first = u64::from(seq) * (FRAME_SAMPLES as u64 / 2);
    for (at, pair) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let t = (first + at as u64) as f64 / 48_000.0;
        let sample = |hz: f64| (16_000.0 * (std::f64::consts::TAU * hz * t).sin()) as i16;
        pair[0] = sample(440.0);
        pair[1] = sample(660.0);
    }
    block
}

impl Speaker {
    fn start(sink: AudioSink) -> Self {
        let speaker = Self {
            sound: Arc::new(Mutex::new(Sound::Tone)),
            is_done: Arc::new(AtomicBool::new(false)),
        };
        let (sound, is_done) = (speaker.sound.clone(), speaker.is_done.clone());
        std::thread::spawn(move || {
            let mut stream: Option<Stream> = None;
            while !is_done.load(Ordering::Acquire) {
                let Some(attempt) = sink.attempt() else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                // A new attempt starts a fresh encoder, counting from 0 with RESET (§5.2).
                if stream
                    .as_ref()
                    .is_none_or(|stream| stream.attempt != attempt)
                {
                    stream = Some(Stream::new(attempt));
                }
                let stream = stream.as_mut().unwrap();
                wait_until(stream.due());
                let sound = *sound.lock().unwrap();
                if let Some(body) = stream.next(sound) {
                    // A frame the sink refuses is lost, as a host's lane counts it.
                    let _ = sink.send(attempt, &body);
                }
            }
        });
        speaker
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.is_done.store(true, Ordering::Release);
    }
}
