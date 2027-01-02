//! A fake-clock world (§16.4): the host engine and the viewer engine over two impaired links, a synthetic encoder
//! that honours the admission gate and the host's actions, a decoder stand-in, and an rdx-control relay.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use super::link::{Impairment, Link};
use crate::addr::Interfaces;
use crate::codec::{CodecSet, VideoCodec};
use crate::consts::*;
use crate::host::engine::{ControlOutcome, EngineConfig, HostEngine, Queued};
use crate::host::{
    AdmitFrame, AudioSendError, Capture, EncodedFrame, HostAction, HostInputSink, VideoStep,
};
use crate::net::{SendErrorClass, SendReport};
use crate::viewer::engine::{State, ViewerEngine, EVENT_CONTROL};

/// The interface a simulated viewer's owner names for every address a router stands before.
pub const ROUTED_INTERFACE: u32 = 7;

/// The host's socket address in the simulation (documentation range; the class rules pass it). The viewer sizes
/// datagrams for it at DATAGRAM_DEFAULT (§3.8).
pub(crate) fn host_address() -> SocketAddr {
    SocketAddr::from(([192, 0, 2, 10], PUBLIC_PORT))
}

/// A private IPv4 host address, for which the viewer offers DATAGRAM_LAN (§3.8). Built from octets: the privacy
/// check rejects private dotted literals.
pub(crate) fn lan_host_address() -> SocketAddr {
    SocketAddr::from(([10, 0, 2, 10], PUBLIC_PORT))
}

/// Whether a datagram on the host-to-viewer link carries video shards, first sent or retransmitted (§5.18): a
/// black hole that means "the path loses video" must take both.
pub(crate) fn carries_video(bytes: &[u8]) -> bool {
    matches!(bytes[1], crate::wire::VIDEO | crate::wire::VIDEO_RETX)
}

/// Whether a datagram on the host-to-viewer link is a shard sent again for a NACK (§5.18): what a path keeps losing
/// after a black hole lifts, when a test needs the loss to reach RECOVER rather than be repaired.
pub(crate) fn is_retransmission(bytes: &[u8]) -> bool {
    bytes[1] == crate::wire::VIDEO_RETX
}

pub(crate) fn viewer_address(port: u16) -> SocketAddr {
    SocketAddr::from(([192, 0, 2, 20], port))
}

pub(crate) struct FakeInterfaces(pub Vec<IpAddr>);

impl Interfaces for FakeInterfaces {
    fn is_assigned(&self, address: IpAddr) -> bool {
        self.0.contains(&address)
    }
}

/// An input sink that records forwarded packets and can refuse beyond a limit.
#[derive(Default)]
pub(crate) struct SimSink {
    pub forwarded: Mutex<Vec<(Vec<u8>, bool)>>,
    pub limit: Mutex<Option<usize>>,
}

impl HostInputSink for SimSink {
    fn forward(&self, rdxi: &[u8], latest: bool) -> bool {
        let mut forwarded = self.forwarded.lock().expect("sink");
        if self
            .limit
            .lock()
            .expect("limit")
            .is_some_and(|limit| forwarded.len() >= limit)
        {
            return false;
        }
        forwarded.push((rdxi.to_vec(), latest));
        true
    }
}

/// A synthetic encoder: frames at `fps` when running, only through the open admission gate (§7.4, §8.2).
pub(crate) struct SimEncoder {
    pub running: bool,
    pub silent: bool,
    /// The capture interval: the display's, whatever the frame-rate cap. In a `quality` world capture hands the
    /// encoder its samples between attempts too, as the host's does (`DirectCapture::sample`); they are counted in
    /// `captures` and never encoded.
    pub frame_interval: i64,
    /// The frame-rate cap's interval, 0 for none: inside the encoder, as the host's (`direct_encoder.m`,
    /// `direct_encoder.cpp`), which holds a capture that comes early while nothing encodes as the pending one,
    /// counted in `captures` and in neither `skipped` nor `gate_closed`, until the cap lets it start.
    pub cap_interval: i64,
    pub next_at: i64,
    pub force_key: bool,
    /// When true, `HostAction::InvalidateAfter` makes the next non-key encode emit
    /// `EncodedFrame { key: false, recovery: true }` instead of waiting for a full IDR.
    pub supports_rpi: bool,
    pub force_recovery: bool,
    pub key_bytes: usize,
    pub p_bytes: usize,
    /// The largest change frame the busy workload shapes; unbounded unless a row sets it.
    pub max_change_bytes: usize,
    pub pending: bool,
    pub submitted: u64,
    pub refused: u64,
    pub skipped: u64,
    /// Captures the closed admission gate held, as the encoder's gate_closed.
    pub gate_closed: u64,
    pub bypass_gate: bool,
    pub width: u32,
    pub height: u32,
    /// Captures handed to the encoder: encoded, refused, or left pending.
    pub captures: u64,
    /// Size P-frames from the latest SetBitrate (key frames 4 × that), as a rate-controlled encoder would.
    pub follows_bitrate: bool,
    /// One key frame per request, whether the host takes it or not, as a hardware encoder makes them. Without it a
    /// request holds until a key frame is accepted.
    pub keys_once: bool,
    /// How long encodes take; None encodes each capture at once, stamped 2 ms after it.
    pub latency: Option<EncodeLatency>,
    /// The codec the newest StartCapture runs the encoder in, which its frames are in.
    pub codec: VideoCodec,
    in_flight: Option<InFlight>,
    /// When the pending capture was taken.
    pending_capture: i64,
    /// The next encode opens an encoder session: the first after StartCapture or a size change.
    opens_session: bool,
    /// When the cap lets the next encode start, set by each start: on a grid one cap interval apart and never
    /// sooner than half an interval after the start, as the host's encoders keep it. None until the first start
    /// under the cap.
    cap_next: Option<i64>,
    last_start: i64,
    /// The largest P-frame size of the captures the cap held since the last encode: the newest sample carries every
    /// change since the frame before it, so a change the cap held is encoded at its size. A key frame is encoded at
    /// the key size in force, which a size switch sets.
    held_p_bytes: Option<usize>,
}

/// A hardware encoder's timing, as the host's runs it (`docs/direct.md` §8): one encode at a time, a capture that
/// comes meanwhile pending and the next one replacing it (counted in `skipped`, as the encoder's replaced_pending,
/// only while an encode is in flight: a capture the closed admission gate held waited for the pace).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EncodeLatency {
    /// The first encode of an encoder session, which opens it: about 170 ms on the owner's Mac (§8.1).
    pub first: i64,
    /// Every later encode.
    pub each: i64,
    /// Every later encode also takes this per MB of its frame: a full-screen change encodes more slowly than
    /// anything else on the screen (§8.1's companion probe).
    pub per_megabyte: i64,
}

/// The encode running: (when its output comes, its capture's time, key, recovery, the size it encodes, its bytes).
type InFlight = (i64, i64, bool, bool, (u32, u32), usize);

impl SimEncoder {
    /// An encode runs or a capture waits for one.
    pub fn is_busy(&self) -> bool {
        self.pending || self.in_flight.is_some()
    }

    /// The interval between encodes the encoder's rate control expects: the capture's, or the cap's when longer.
    pub fn encode_interval(&self) -> i64 {
        self.frame_interval.max(self.cap_interval)
    }

    fn cap_grid(&self) -> i64 {
        self.cap_next.unwrap_or(self.last_start + self.cap_interval)
    }

    /// When the cap lets an encode that is not a key frame start; None when nothing holds it.
    fn cap_due(&self) -> Option<i64> {
        (self.cap_interval > 0 && !self.force_key).then(|| self.cap_grid())
    }

    fn is_cap_holding(&self, now: i64) -> bool {
        self.cap_due().is_some_and(|due| now < due)
    }

    fn started(&mut self, now: i64) {
        if self.cap_interval > 0 {
            let grid = self.cap_grid() + self.cap_interval;
            self.cap_next = Some(grid.max(now + self.cap_interval / 2));
        }
        self.last_start = now;
    }

    /// The P-frame size of a capture the cap holds joins those it held before.
    fn hold(&mut self) {
        let held = self.held_p_bytes.unwrap_or_default();
        self.held_p_bytes = Some(held.max(self.p_bytes));
    }

    /// The size of the next encode: the key size in force for a key frame, otherwise the shaped P-frame size, or
    /// that of a change the cap held when larger.
    fn take_bytes(&mut self, key: bool) -> usize {
        let held = self.held_p_bytes.take().unwrap_or_default();
        if key {
            self.key_bytes
        } else {
            held.max(self.p_bytes)
        }
    }
}

impl Default for SimEncoder {
    fn default() -> Self {
        Self {
            running: false,
            silent: false,
            frame_interval: 16_667,
            next_at: 0,
            force_key: false,
            supports_rpi: false,
            force_recovery: false,
            key_bytes: 40_000,
            p_bytes: 4_000,
            max_change_bytes: usize::MAX,
            pending: false,
            submitted: 0,
            refused: 0,
            skipped: 0,
            gate_closed: 0,
            bypass_gate: false,
            width: 1280,
            height: 800,
            captures: 0,
            follows_bitrate: false,
            keys_once: false,
            latency: None,
            codec: VideoCodec::H264,
            in_flight: None,
            pending_capture: 0,
            opens_session: false,
            cap_interval: 0,
            cap_next: None,
            last_start: 0,
            held_p_bytes: None,
        }
    }
}

/// The addon's decode backlog rule (§9.2): resync when the oldest waiting job waited this long, or when more than
/// DECODE_BACKLOG_MAX_JOBS jobs wait.
pub(crate) const DECODE_BACKLOG_WAIT: i64 = 100 * MS;
pub(crate) const DECODE_BACKLOG_MAX_JOBS: usize = 16;

/// The addon's decoder stand-in (§9.2): decodes jobs one at a time in order (a key frame takes twice
/// `decode_us`), and resyncs under the backlog rule.
pub(crate) struct SimDecoder {
    pub decode_us: i64,
    pub hidden: bool,
    pub fail: bool,
    pub stall: bool,
    /// Jobs not yet handed to the decoder: (enqueued at, frame id, key).
    waiting: VecDeque<(i64, u32, bool)>,
    /// The job in the decoder: (done at, frame id).
    decoding: Option<(i64, u32)>,
    /// After a backlog resync, non-IDR frames are dropped until an IDR.
    awaiting_idr: bool,
    pub backlog_resyncs: u64,
    stalled_since: Option<i64>,
}

impl Default for SimDecoder {
    fn default() -> Self {
        Self {
            decode_us: 1_500,
            hidden: false,
            fail: false,
            stall: false,
            waiting: VecDeque::new(),
            decoding: None,
            awaiting_idr: false,
            backlog_resyncs: 0,
            stalled_since: None,
        }
    }
}

impl SimDecoder {
    /// A delivered frame becomes a decode job; an IDR ends a backlog.
    fn submit(&mut self, now: i64, id: u32, key: bool) {
        if key {
            self.waiting.clear();
            self.awaiting_idr = false;
        } else if self.awaiting_idr {
            return;
        }
        self.waiting.push_back((now, id, key));
    }

    /// The backlog rule; true when it resynced (the caller requests a key frame).
    fn resync_due(&mut self, now: i64) -> bool {
        let oldest_waited = self
            .waiting
            .front()
            .is_some_and(|(at, _, _)| now - at >= DECODE_BACKLOG_WAIT);
        if !oldest_waited && self.waiting.len() <= DECODE_BACKLOG_MAX_JOBS {
            return false;
        }
        self.waiting.retain(|(_, _, key)| *key);
        if self.waiting.is_empty() {
            self.awaiting_idr = true;
        }
        self.backlog_resyncs += 1;
        true
    }

    fn start_next(&mut self, now: i64) {
        if self.decoding.is_some() {
            return;
        }
        if let Some((_, id, key)) = self.waiting.pop_front() {
            let cost = if key {
                2 * self.decode_us
            } else {
                self.decode_us
            };
            self.decoding = Some((now + cost, id));
        }
    }

    fn next_event(&self) -> Option<i64> {
        let done = self.decoding.map(|(at, _)| at);
        let backlog = self
            .waiting
            .front()
            .map(|(at, _, _)| at + DECODE_BACKLOG_WAIT);
        [done, backlog].into_iter().flatten().min()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Host,
    Viewer,
}

pub(crate) type SendErrors = Box<dyn FnMut(i64, Side, usize) -> Option<SendErrorClass>>;

/// A router whose MTU is `mtu` on the viewer's way: each viewer datagram above it is dropped there, and its
/// "fragmentation needed" raises EMSGSIZE on the viewer's connected socket, reported once, to the next send
/// instead of sending, as XNU does. The link (or the path) must drop what is above `mtu`.
#[cfg(unix)]
pub(crate) fn router_mtu(mtu: usize) -> SendErrors {
    let mut is_pending = false;
    Box::new(move |_, side, length| {
        if side != Side::Viewer {
            return None;
        }
        if std::mem::take(&mut is_pending) {
            return Some(crate::net::viewer_send_class(Some(libc::EMSGSIZE)));
        }
        is_pending = length > mtu;
        None
    })
}

/// The host display of a `quality` session, and the owner's fit of it (`rdx_capture_size_for_viewport`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SimDisplay {
    pub native: (u32, u32),
    /// Native fitted into the viewer's box.
    pub fit: (u32, u32),
    pub rate_hz: u32,
    /// The encoder's capture interval without a frame-rate cap.
    pub interval: i64,
}

impl SimDisplay {
    /// The owner's fit of native into `min(fit, native × permille / 1000)` per axis: no upscale, even
    /// dimensions, never below a 960-pixel long edge.
    pub fn fit_for(&self, permille: u16) -> (u32, u32) {
        let (width, height) = self.native;
        let scaled = |native: u32| u64::from(native) * u64::from(permille) / 1000;
        let box_width = scaled(width).min(u64::from(self.fit.0)).max(1);
        let box_height = scaled(height).min(u64::from(self.fit.1)).max(1);
        let scale = (box_width as f64 / f64::from(width))
            .min(box_height as f64 / f64::from(height))
            .min(1.0);
        let floor = (QUALITY_FLOOR_LONG_EDGE as f64 / f64::from(width.max(height))).min(1.0);
        let scale = scale.max(floor);
        let even = |native: u32| ((f64::from(native) * scale / 2.0).round() as u32 * 2).max(2);
        (even(width), even(height))
    }
}

/// One frame the host admitted: (time, frame id, key, k, m, layout generation, width).
pub(crate) type Admitted = (i64, u32, bool, usize, usize, u16, u32);

pub(crate) struct World {
    pub now: i64,
    pub host: HostEngine,
    pub viewer: ViewerEngine,
    pub v2h: Link,
    pub h2v: Link,
    /// The host's socket address, the offer's target.
    pub host_addr: SocketAddr,
    pub viewer_addr: SocketAddr,
    /// Where the viewer's packets appear to come from (differs from viewer_addr to model S′ tests).
    pub viewer_source: SocketAddr,
    pub interfaces: FakeInterfaces,
    pub encoder: SimEncoder,
    pub decoder: SimDecoder,
    pub sink: Arc<SimSink>,
    pub send_errors: Option<SendErrors>,
    pub actions: Vec<(i64, HostAction)>,
    pub events: Vec<(i64, u32, u32)>,
    pub delivered: Vec<(i64, u32, bool)>,
    pub host_sent: Vec<(i64, SocketAddr, u8, usize)>,
    /// How long before its handling each side's datagrams arrived (§11.2): a receive thread dequeuing late.
    pub host_receive_lag: i64,
    pub viewer_receive_lag: i64,
    /// When each accepted frame was submitted; index = frame_id − 1.
    pub accepted: Vec<i64>,
    /// (time, packet type) of every datagram the viewer sent.
    pub viewer_sent: Vec<(i64, u8)>,
    pub viewer_sent_bytes: u64,
    pub control_delay_us: i64,
    pending_control: VecDeque<(i64, bool, Vec<u8>)>,
    deferred: Vec<(i64, Option<IpAddr>, SocketAddr, Vec<u8>)>,
    video_wait: Option<i64>,
    pub relay_viewer_control: bool,
    pub layout_gen: u16,
    pub ice_rtt_us: u32,
    /// How long the host's send call takes per datagram; the send thread seals the next shard only after it (0:
    /// every datagram of a burst leaves at one instant).
    pub host_send_cost_us: i64,
    same_time_steps: u32,
    /// Version 2 engines: datagrams reach the host with the address they were sent to, DM_PATHS reaches the
    /// viewer with `eligible`, and a waiting list goes out when it is due.
    pub standalone: bool,
    /// Version 2: what this viewer may send to, as its owner would say: (host address, local address). An entry
    /// of the list that is not here is skipped.
    pub eligible: Vec<(IpAddr, IpAddr)>,
    /// Version 2: the host addresses of `eligible` that its owner says a router stands before, each by the
    /// interface `routed_interface`, which is ROUTED_INTERFACE until a test names another.
    pub routed: Vec<IpAddr>,
    pub routed_interface: u32,
    /// Version 2: every time the viewer asked for its attempt's own socket: whether to open it again, and the
    /// interface it is to be bound to.
    pub main_sockets: Vec<(bool, Option<u32>)>,
    /// Version 2: every probe socket the viewer asked for: the host address, and the interface it is to be
    /// bound to.
    pub asked_sockets: Vec<(IpAddr, Option<u32>)>,
    /// Version 2: what the path to one host address does, both ways: Some(extra one-way delay), or None when
    /// nothing gets through. An address that is not here has a plain path.
    pub paths: Vec<(IpAddr, Option<i64>)>,
    /// Version 2: host addresses whose probe socket cannot be opened (it would send from another local address).
    pub unopenable: Vec<IpAddr>,
    /// Version 2: the addresses the host has a listener on, as its runtime would: bound when an offer is
    /// accepted and changed when a newer list goes out.
    pub listening: Vec<IpAddr>,
    /// Version 2: the viewer's open probe sockets: (slot, the host address it is connected to, its own address).
    probe_sockets: Vec<(u8, SocketAddr, SocketAddr)>,
    /// Version 2: every datagram the viewer sent: (time, host address, packet type, length).
    pub viewer_sent_to: Vec<(i64, IpAddr, u8, usize)>,
    /// Version 2: every datagram the host sent: (time, the address it left from, destination, packet type).
    pub host_sent_from: Vec<(i64, IpAddr, SocketAddr, u8)>,
    /// The newest DM_PATHS relayed to the viewer.
    pub last_paths: Option<Vec<u8>>,
    /// Datagrams a path delays: (release time, to the host, source, destination, bytes).
    held: Vec<(i64, bool, SocketAddr, SocketAddr, Vec<u8>)>,
    /// A `quality` session's display: the world applies SetQuality as the owner would.
    pub display: Option<SimDisplay>,
    /// Every frame the host admitted.
    pub admitted: Vec<Admitted>,
    /// How long the owner takes to apply a SetQuality's size: 0 applies it at once. The frame-rate cap applies at
    /// once either way.
    pub quality_apply_delay: i64,
    /// A size the owner applies at the time given: (time, long_edge_permille).
    size_due: Option<(i64, u16)>,
    /// Every AUDIO body the viewer opened: (when it was handed over, arrival, body).
    pub heard_audio: Vec<(i64, i64, Vec<u8>)>,
}

impl World {
    pub fn new(seed: u64, v2h: Impairment, h2v: Impairment) -> Self {
        Self::with_host(seed, v2h, h2v, host_address())
    }

    /// A world whose host listens on `host_addr`; its §3.8 class sets the datagram size.
    pub fn with_host(seed: u64, v2h: Impairment, h2v: Impairment, host_addr: SocketAddr) -> Self {
        let sink = Arc::new(SimSink::default());
        let input: Arc<dyn HostInputSink> = sink.clone();
        let mut host = HostEngine::new(
            EngineConfig {
                enabled: true,
                allow_loopback: false,
                encoders: CodecSet::H264_ONLY,
            },
            Some(input),
        );
        host.allow_target(host_addr.ip());
        Self {
            now: 1_000_000,
            host,
            viewer: ViewerEngine::new(true, false),
            v2h: Link::new(v2h, seed ^ 0x1111),
            h2v: Link::new(h2v, seed ^ 0x2222),
            host_addr,
            viewer_addr: viewer_address(50_000),
            viewer_source: viewer_address(50_000),
            interfaces: FakeInterfaces(vec![host_addr.ip()]),
            encoder: SimEncoder::default(),
            decoder: SimDecoder::default(),
            sink,
            send_errors: None,
            actions: Vec::new(),
            events: Vec::new(),
            delivered: Vec::new(),
            host_sent: Vec::new(),
            host_receive_lag: 0,
            viewer_receive_lag: 0,
            accepted: Vec::new(),
            viewer_sent: Vec::new(),
            viewer_sent_bytes: 0,
            control_delay_us: 0,
            pending_control: VecDeque::new(),
            deferred: Vec::new(),
            video_wait: None,
            relay_viewer_control: true,
            layout_gen: 1,
            ice_rtt_us: 0,
            host_send_cost_us: 0,
            same_time_steps: 0,
            standalone: false,
            eligible: Vec::new(),
            routed: Vec::new(),
            routed_interface: ROUTED_INTERFACE,
            main_sockets: Vec::new(),
            asked_sockets: Vec::new(),
            paths: Vec::new(),
            unopenable: Vec::new(),
            listening: Vec::new(),
            probe_sockets: Vec::new(),
            viewer_sent_to: Vec::new(),
            host_sent_from: Vec::new(),
            last_paths: None,
            held: Vec::new(),
            display: None,
            admitted: Vec::new(),
            quality_apply_delay: 0,
            size_due: None,
            heard_audio: Vec::new(),
        }
    }

    /// The session settled `quality` on `display`: the encoder captures the fit, and the host is told.
    pub fn enable_quality(&mut self, display: SimDisplay) {
        self.display = Some(display);
        self.encoder.width = display.fit.0;
        self.encoder.height = display.fit.1;
        self.encoder.frame_interval = display.interval;
        self.encoder.next_at = self.now;
        self.host.enable_quality(self.now);
        self.report_capture();
    }

    fn report_capture(&mut self) {
        let Some(display) = self.display else {
            return;
        };
        let capture = Capture {
            native_width: display.native.0,
            native_height: display.native.1,
            fit_width: display.fit.0,
            fit_height: display.fit.1,
            width: self.encoder.width,
            height: self.encoder.height,
            rate_hz: display.rate_hz,
        };
        self.host.set_capture(self.now, capture);
    }

    /// A new viewer box: the owner fits native into it again.
    pub fn set_fit(&mut self, fit: (u32, u32), permille: u16) {
        let Some(display) = self.display.as_mut() else {
            return;
        };
        display.fit = fit;
        self.apply_size(permille);
    }

    /// The owner applies a size: a new capture size is a new encoder session, whose first frame is a key frame.
    fn apply_size(&mut self, permille: u16) {
        let Some(display) = self.display else {
            return;
        };
        let (width, height) = display.fit_for(permille);
        if (width, height) == (self.encoder.width, self.encoder.height) {
            return;
        }
        self.encoder.width = width;
        self.encoder.height = height;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.encoder.force_key = true;
        self.encoder.opens_session = true;
        self.report_capture();
    }

    /// Every SetQuality: (time, long_edge_permille, max_fps).
    pub fn quality_sizes(&self) -> Vec<(i64, u16, u8)> {
        self.actions
            .iter()
            .filter_map(|(at, action)| match action {
                HostAction::SetQuality {
                    long_edge_permille,
                    max_fps,
                } => Some((*at, *long_edge_permille, *max_fps)),
                _ => None,
            })
            .collect()
    }

    /// Version 2: sends a datagram over the path of its host address, which may delay or lose it before the
    /// link does anything to it.
    fn carry(
        &mut self,
        to_host: bool,
        source: SocketAddr,
        destination: SocketAddr,
        bytes: Vec<u8>,
    ) {
        let host = if to_host { destination } else { source }.ip();
        let effect = self
            .paths
            .iter()
            .find(|(address, _)| *address == host)
            .map(|(_, effect)| *effect);
        match effect {
            Some(None) => {}
            Some(Some(delay)) if delay > 0 => {
                self.held
                    .push((self.now + delay, to_host, source, destination, bytes));
            }
            _ => self.put_on_link(to_host, source, destination, bytes),
        }
    }

    fn put_on_link(
        &mut self,
        to_host: bool,
        source: SocketAddr,
        destination: SocketAddr,
        bytes: Vec<u8>,
    ) {
        let link = if to_host {
            &mut self.v2h
        } else {
            &mut self.h2v
        };
        link.send(self.now, source, destination, bytes);
    }

    /// Version 2: the DM_PATHS the host queued reaches the viewer with its owner's word on every entry.
    pub fn give_viewer_paths(&mut self, message: Vec<u8>) {
        let entries = crate::v2::paths::decode(&message, false).unwrap_or_default();
        let eligible: Vec<Option<crate::Via>> = entries
            .iter()
            .map(|entry| {
                self.eligible
                    .iter()
                    .find(|(address, _)| *address == entry.address)
                    .map(|(_, local)| crate::Via {
                        local: *local,
                        routed_through: self
                            .routed
                            .contains(&entry.address)
                            .then_some(self.routed_interface),
                    })
            })
            .collect();
        let _ = self.viewer.paths_via(self.now, &message, &eligible);
        self.last_paths = Some(message);
    }

    /// Version 2: the viewer's probe sockets, as its runtime would open, adopt and close them.
    fn drain_probe_sockets(&mut self) -> bool {
        let mut progressed = false;
        for request in std::mem::take(&mut self.viewer.out.open) {
            progressed = true;
            self.asked_sockets
                .push((request.target.ip(), request.interface));
            let ok = !self.unopenable.contains(&request.target.ip());
            if ok {
                let own = viewer_address(51_000 + u16::from(request.slot));
                self.probe_sockets.push((request.slot, request.target, own));
            }
            self.viewer.probe_opened(self.now, request.slot, ok);
        }
        if let Some(slot) = self.viewer.out.adopt.take() {
            progressed = true;
            let adopted = self.probe_sockets.iter().find(|(other, ..)| *other == slot);
            if let Some((_, target, own)) = adopted.copied() {
                self.host_addr = target;
                self.viewer_addr = own;
                self.viewer_source = own;
            }
            self.probe_sockets.clear();
        }
        for slot in std::mem::take(&mut self.viewer.out.close) {
            progressed = true;
            self.probe_sockets.retain(|(other, ..)| *other != slot);
        }
        for (slot, datagram) in std::mem::take(&mut self.viewer.out.probes) {
            progressed = true;
            let socket = self.probe_sockets.iter().find(|(other, ..)| *other == slot);
            let Some((_, target, own)) = socket.copied() else {
                continue;
            };
            let report = self.inject(Side::Viewer, datagram.len());
            if report != SendReport::ok() {
                self.viewer.on_probe_report(self.now, slot, report);
            }
            if !report.delivered {
                continue;
            }
            self.viewer_sent.push((self.now, datagram[1]));
            self.viewer_sent_to
                .push((self.now, target.ip(), datagram[1], datagram.len()));
            self.viewer_sent_bytes += datagram.len() as u64;
            self.carry(true, own, target, datagram);
        }
        progressed
    }

    /// The QP cap of the latest SetBitrate.
    pub fn max_qp(&self) -> u8 {
        self.actions
            .iter()
            .rev()
            .find_map(|(_, action)| match action {
                HostAction::SetBitrate { max_qp, .. } => Some(*max_qp),
                _ => None,
            })
            .unwrap_or(MAX_QP)
    }

    /// The media bitrate of the latest SetBitrate (what a real encoder receives).
    pub fn encoder_bps(&self) -> u32 {
        self.actions
            .iter()
            .rev()
            .find_map(|(_, action)| match action {
                HostAction::SetBitrate { bps, .. } => Some(*bps),
                _ => None,
            })
            .unwrap_or_else(|| self.host.stats(self.now).bitrate_bps)
    }

    /// Send times of the viewer's PINGs.
    pub fn ping_times(&self) -> Vec<i64> {
        self.viewer_sent
            .iter()
            .filter(|(_, kind)| *kind == crate::wire::PING)
            .map(|(at, _)| *at)
            .collect()
    }

    pub fn clean(seed: u64) -> Self {
        Self::new(seed, Impairment::clean(), Impairment::clean())
    }

    /// Makes an offer and relays it; the answer arrives through the control relay.
    pub fn offer(&mut self) {
        let offer = self
            .viewer
            .offer(self.now, self.host_addr.ip(), self.ice_rtt_us)
            .expect("offer");
        self.relay_to_host(offer.to_vec());
        self.drain();
    }

    /// Version 2: a new endpoint for the session's next attempt, which is what a retry or the move after an
    /// upgrade is. It is given the newest list the host sent.
    pub fn new_standalone_viewer(&mut self) {
        self.viewer = ViewerEngine::standalone(true, false);
        self.probe_sockets.clear();
        if let Some(list) = self.last_paths.clone() {
            self.give_viewer_paths(list);
        }
    }

    /// A version 2 offer, relayed like `offer`.
    pub fn offer_standalone(&mut self, binding: [u8; 32], datagram_cap: u16) {
        let offer = self
            .viewer
            .offer_standalone(self.now, binding, datagram_cap)
            .expect("offer");
        self.relay_to_host(offer.to_vec());
        self.drain();
    }

    pub fn state(&self) -> State {
        self.viewer.state
    }

    pub fn action_count(&self, wanted: &HostAction) -> usize {
        self.actions
            .iter()
            .filter(|(_, action)| action == wanted)
            .count()
    }

    pub fn first_action_at(&self, wanted: &HostAction) -> Option<i64> {
        self.actions
            .iter()
            .find(|(_, action)| action == wanted)
            .map(|(at, _)| *at)
    }

    /// Host state messages sent: (time, state byte, reason byte, input_last_order).
    pub fn host_states(&self) -> Vec<(i64, u8, u8, u32)> {
        self.actions
            .iter()
            .filter_map(|(at, action)| match action {
                HostAction::SendControl(bytes) if bytes[5] == KIND_DM_HOST_STATE => Some((
                    *at,
                    bytes[7],
                    bytes[12],
                    u32::from_be_bytes(bytes[16..20].try_into().ok()?),
                )),
                _ => None,
            })
            .collect()
    }

    fn relay_to_host(&mut self, message: Vec<u8>) {
        self.pending_control
            .push_back((self.now + self.control_delay_us, true, message));
    }

    fn deliver_control(&mut self, to_host: bool, message: Vec<u8>) {
        if to_host {
            match self.host.control(self.now, &message, &self.interfaces) {
                ControlOutcome::Done => {}
                ControlOutcome::Bind(pending) => {
                    self.listening = pending.targets.clone();
                    self.host
                        .complete_offer(self.now, *pending, Some(PUBLIC_PORT));
                    self.video_wait = None;
                }
            }
        } else if self.standalone && crate::control::is_dm_paths(&message) {
            self.give_viewer_paths(message);
        } else {
            let _ = self.viewer.control(self.now, &message);
        }
    }

    /// Everything the engines produced since the last drain.
    pub fn drain(&mut self) {
        for _ in 0..64 {
            let mut progressed = false;
            while let Some(item) = self.host.pop() {
                progressed = true;
                if let Queued::Action(action) = item {
                    self.on_action(action);
                }
            }
            progressed |= self.drain_host_datagrams();
            progressed |= self.drain_viewer();
            if self.encoder.pending
                && self.encoder.in_flight.is_none()
                && !self.encoder.is_cap_holding(self.now)
                && self.host.is_ready()
            {
                self.encode();
                progressed = true;
            }
            self.host.out.admission_opened = false;
            self.host.out.wake_sender = false;
            self.host.out.validated = None;
            if let Some((_, addresses)) = self.host.out.relisted.take() {
                // As the runtime: no listener stays on a withdrawn address, and an added one that is assigned
                // gets one.
                self.listening = addresses
                    .into_iter()
                    .filter(|address| self.interfaces.is_assigned(*address))
                    .collect();
            }
            progressed |= self.pump_video();
            if !progressed {
                break;
            }
        }
    }

    fn on_action(&mut self, action: HostAction) {
        match &action {
            HostAction::SendControl(bytes) => {
                self.pending_control.push_back((
                    self.now + self.control_delay_us,
                    false,
                    bytes.clone(),
                ));
            }
            HostAction::StartCapture { codec } => {
                self.encoder.codec = *codec;
                self.encoder.running = true;
                self.encoder.next_at = self.now;
                self.encoder.opens_session = true;
            }
            HostAction::StopCapture => {
                self.encoder.running = false;
                // What the cap held is of the attempt that ended.
                self.encoder.held_p_bytes = None;
            }
            HostAction::RequestKeyframe => {
                self.encoder.force_key = true;
                self.encoder.force_recovery = false;
            }
            HostAction::InvalidateAfter { .. } if self.encoder.supports_rpi => {
                self.encoder.force_recovery = true;
            }
            HostAction::SetBitrate { bps, .. } if self.encoder.follows_bitrate => {
                let per_frame = *bps as i64 * self.encoder.encode_interval() / 8_000_000;
                self.encoder.p_bytes = per_frame.max(500) as usize;
                self.encoder.key_bytes = 4 * self.encoder.p_bytes;
            }
            HostAction::SetQuality {
                long_edge_permille,
                max_fps,
            } => {
                self.encoder.cap_interval = match *max_fps {
                    0 => 0,
                    fps => SECOND / i64::from(fps),
                };
                self.encoder.cap_next = None;
                if self.quality_apply_delay == 0 {
                    self.apply_size(*long_edge_permille);
                } else {
                    self.size_due =
                        Some((self.now + self.quality_apply_delay, *long_edge_permille));
                }
            }
            _ => {}
        }
        self.actions.push((self.now, action));
    }

    /// `local` is the listener a version 2 attempt's datagram leaves from; a version 1 attempt has the one.
    fn host_send(
        &mut self,
        local: Option<IpAddr>,
        destination: SocketAddr,
        bytes: Vec<u8>,
    ) -> SendReport {
        let report = self.inject(Side::Host, bytes.len());
        if report.delivered {
            self.host_carry(local, destination, bytes);
        }
        report
    }

    /// A datagram the host's socket took, onto the link.
    fn host_carry(&mut self, local: Option<IpAddr>, destination: SocketAddr, bytes: Vec<u8>) {
        self.host_sent
            .push((self.now, destination, bytes[1], bytes.len()));
        let Some(local) = local else {
            self.h2v.send(self.now, self.host_addr, destination, bytes);
            return;
        };
        self.host_sent_from
            .push((self.now, local, destination, bytes[1]));
        let source = SocketAddr::new(local, self.host_addr.port());
        self.carry(false, source, destination, bytes);
    }

    /// The host's audio thread: one AUDIO for the attempt its controller names, sent as the runtime sends it, on
    /// the caller's turn with one try that never waits.
    pub fn send_audio(&mut self, body: &[u8]) -> Result<(), AudioSendError> {
        let serial = self
            .host
            .audio_attempt(self.now)
            .ok_or(AudioSendError::NoAttempt)?;
        let outgoing = self.host.send_audio(self.now, serial, body)?;
        let length = outgoing.bytes.len();
        let refusal = match self.inject_once(Side::Host, length) {
            Ok(()) => {
                self.host_carry(outgoing.local, outgoing.destination, outgoing.bytes);
                return Ok(());
            }
            Err(refusal) => refusal,
        };
        self.host.audio_unsent(length);
        Err(AudioSendError::of_send(refusal))
    }

    /// `inject` for a send that never waits.
    fn inject_once(&mut self, side: Side, length: usize) -> Result<(), SendErrorClass> {
        let Some(errors) = self.send_errors.as_mut() else {
            return Ok(());
        };
        let now = self.now;
        crate::net::send_once(|| errors(now, side, length).map_or(Ok(()), Err))
    }

    fn inject(&mut self, side: Side, length: usize) -> SendReport {
        let Some(errors) = self.send_errors.as_mut() else {
            return SendReport::ok();
        };
        let now = self.now;
        crate::net::send_with_retry(|| errors(now, side, length).map_or(Ok(()), Err), |_| {})
    }

    fn drain_host_datagrams(&mut self) -> bool {
        let datagrams = std::mem::take(&mut self.host.out.datagrams);
        let progressed = !datagrams.is_empty();
        for outgoing in datagrams {
            if outgoing.not_before > self.now {
                self.deferred.push((
                    outgoing.not_before,
                    outgoing.local,
                    outgoing.destination,
                    outgoing.bytes,
                ));
                continue;
            }
            let bytes_len = outgoing.bytes.len();
            let report = self.host_send(outgoing.local, outgoing.destination, outgoing.bytes);
            if let Some(serial) = self.host.live_serial().filter(|s| *s == outgoing.serial) {
                self.host
                    .on_send_report(self.now, serial, report, bytes_len);
            }
        }
        progressed
    }

    fn drain_viewer(&mut self) -> bool {
        let mut progressed = self.drain_probe_sockets();
        if let Some(request) = self.viewer.out.socket.take() {
            progressed = true;
            self.main_sockets.push((request.reopen, request.interface));
            if request.reopen {
                self.viewer_addr = viewer_address(self.viewer_addr.port() + 1);
                self.viewer_source = self.viewer_addr;
            }
            self.viewer.socket_opened(self.now, true);
        }
        for datagram in std::mem::take(&mut self.viewer.out.datagrams) {
            progressed = true;
            let bytes_len = datagram.len();
            let report = self.inject(Side::Viewer, bytes_len);
            self.viewer_sent.push((self.now, datagram[1]));
            if report.delivered {
                self.viewer_sent_bytes += bytes_len as u64;
                if self.standalone {
                    let to = (self.now, self.host_addr.ip(), datagram[1], bytes_len);
                    self.viewer_sent_to.push(to);
                    self.carry(true, self.viewer_source, self.host_addr, datagram);
                } else {
                    self.v2h
                        .send(self.now, self.viewer_source, self.host_addr, datagram);
                }
            }
            self.viewer.on_send_report(self.now, report, bytes_len);
        }
        // A HELLO that opening a probe socket produced goes out in this same round.
        progressed |= self.drain_probe_sockets();
        for delivered in std::mem::take(&mut self.viewer.out.frames) {
            progressed = true;
            let (id, key) = (delivered.frame.id, delivered.frame.key);
            self.delivered.push((self.now, id, key));
            if !self.decoder.stall {
                self.decoder.submit(self.now, id, key);
                self.run_decoder(id);
            } else if self.decoder.stalled_since.is_none() {
                self.decoder.stalled_since = Some(self.now);
            }
        }
        for (arrival, body) in std::mem::take(&mut self.viewer.out.audio) {
            progressed = true;
            self.heard_audio.push((self.now, arrival, body));
        }
        for (kind, detail) in std::mem::take(&mut self.viewer.out.events) {
            progressed = true;
            self.events.push((self.now, kind, detail));
            if kind == EVENT_CONTROL && self.relay_viewer_control {
                while let Some(message) = self.viewer.take_control() {
                    self.relay_to_host(message);
                }
            }
        }
        if std::mem::take(&mut self.viewer.out.close_socket) {
            self.probe_sockets.clear();
        }
        progressed
    }

    /// Applies the backlog rule and starts the next decode; `latest` names the frame a resync reports.
    fn run_decoder(&mut self, latest: u32) {
        if self.decoder.resync_due(self.now) {
            let now = self.now;
            let _ = self.viewer.request_keyframe(
                now,
                latest,
                crate::wire::RecoverReason::DecodeBacklog as u32,
            );
        }
        self.decoder.start_next(self.now);
    }

    /// Encodes the pending capture at the size shaped now, or for a P-frame at that of a change the cap held when
    /// larger; its output keeps the size it was encoded at.
    fn encode(&mut self) {
        self.encoder.pending = false;
        let key = self.encoder.force_key;
        let recovery = !key && self.encoder.force_recovery;
        let opens = std::mem::take(&mut self.encoder.opens_session);
        self.encoder.started(self.now);
        let bytes = self.encoder.take_bytes(key);
        let size = (self.encoder.width, self.encoder.height);
        if let Some(latency) = self.encoder.latency {
            let took = if opens {
                latency.first
            } else {
                latency.each + latency.per_megabyte * bytes as i64 / 1_000_000
            };
            self.encoder.in_flight = Some((
                self.now + took,
                self.encoder.pending_capture,
                key,
                recovery,
                size,
                bytes,
            ));
            return;
        }
        self.output(self.now - 2_000, key, recovery, size, bytes);
    }

    /// An encode's output at the size it was encoded at, handed to the host as the runtime does.
    fn output(
        &mut self,
        capture_us: i64,
        key: bool,
        recovery: bool,
        (width, height): (u32, u32),
        size: usize,
    ) {
        let mut data = vec![0x41u8; size];
        data[..4].copy_from_slice(&[0, 0, 0, 1]);
        let frame = EncodedFrame {
            data,
            codec: self.encoder.codec,
            key,
            recovery,
            capture_us,
            encoded_us: self.now,
            width,
            height,
        };
        if self.encoder.keys_once {
            self.encoder.force_key = false;
        }
        if self.submit(&frame) {
            self.accepted.push(self.now);
            self.encoder.submitted += 1;
            if key {
                self.encoder.force_key = false;
            }
            if recovery {
                self.encoder.force_recovery = false;
            }
        } else {
            self.encoder.refused += 1;
        }
    }

    /// The runtime's submit: admit, FEC and attach, with the admitted frame recorded.
    fn submit(&mut self, frame: &EncodedFrame) -> bool {
        let Some((serial, shard_size)) = self.host.shard_size() else {
            return false;
        };
        let admit = AdmitFrame::build(frame, shard_size, self.layout_gen);
        let k = admit.k;
        let Some((id, m, blob)) = self.host.admit(self.now, serial, admit) else {
            return false;
        };
        let parity = crate::fec::encode_parity(&blob, k, m, shard_size);
        self.host.attach_parity(serial, id, parity);
        self.admitted
            .push((self.now, id, frame.key, k, m, self.layout_gen, frame.width));
        true
    }

    fn encoder_tick(&mut self) {
        self.encoder.next_at += self.encoder.frame_interval;
        if !self.encoder.silent {
            self.encoder.captures += 1;
        }
        // Between attempts the encoder keeps what capture hands it and encodes none of it, and the host hands over
        // no counts (`report_load`).
        if !self.encoder.running {
            return;
        }
        // The host hands the encoder's counts over on a timer while capture runs, captures or not.
        if self.display.is_some() {
            let (captures, skipped) = (self.encoder.captures, self.encoder.skipped);
            self.host.encoder_load(self.now, captures, skipped);
        }
        if self.encoder.silent {
            return;
        }
        let is_idle = self.encoder.in_flight.is_none();
        let is_cap_holding = self.encoder.is_cap_holding(self.now);
        if is_cap_holding {
            self.encoder.hold();
        }
        if is_idle && !is_cap_holding && (self.host.is_ready() || self.encoder.bypass_gate) {
            self.encoder.pending_capture = self.now;
            self.encode();
        } else {
            // With nothing in flight the capture waits for the cap or the closed gate: the drain encodes it once
            // the cap's interval ended and the gate is open.
            if is_idle {
                if !is_cap_holding {
                    self.encoder.gate_closed += 1;
                }
            } else if self.encoder.pending {
                self.encoder.skipped += 1;
            }
            self.encoder.pending = true;
            self.encoder.pending_capture = self.now;
        }
    }

    /// The encode in flight, once its output is due.
    fn finish_encode(&mut self) {
        let Some((_, capture_us, key, recovery, size, bytes)) =
            self.encoder.in_flight.filter(|(at, ..)| *at <= self.now)
        else {
            return;
        };
        self.encoder.in_flight = None;
        self.output(capture_us, key, recovery, size, bytes);
    }

    /// The host send thread: shards while the pacer allows.
    fn pump_video(&mut self) -> bool {
        let Some(serial) = self.host.live_serial() else {
            self.video_wait = None;
            return false;
        };
        if self.video_wait.is_some_and(|at| at > self.now) {
            return false;
        }
        let mut progressed = false;
        for _ in 0..4096 {
            match self.host.next_video(self.now, serial) {
                VideoStep::Packet(outgoing) => {
                    progressed = true;
                    let bytes_len = outgoing.bytes.len();
                    let report =
                        self.host_send(outgoing.local, outgoing.destination, outgoing.bytes);
                    self.host
                        .on_send_report(self.now, serial, report, bytes_len);
                    if self.host_send_cost_us > 0 {
                        self.video_wait = Some(self.now + self.host_send_cost_us);
                        return progressed;
                    }
                }
                VideoStep::Wait(at) => {
                    self.video_wait = Some(at);
                    return progressed;
                }
                VideoStep::Idle => {
                    self.video_wait = None;
                    return progressed;
                }
            }
        }
        progressed
    }

    fn next_event(&self) -> Option<i64> {
        let decoder_next = self.decoder.next_event();
        let stall_next = self.decoder.stalled_since.map(|since| since + 500 * MS);
        [
            self.host.next_timer(),
            self.viewer.next_timer(),
            self.video_wait,
            self.v2h.next_delivery(),
            self.h2v.next_delivery(),
            (self.encoder.running || self.display.is_some()).then_some(self.encoder.next_at),
            self.encoder
                .pending
                .then(|| self.encoder.cap_due())
                .flatten()
                .filter(|due| *due > self.now),
            self.encoder.in_flight.map(|(at, ..)| at),
            decoder_next,
            stall_next,
            self.pending_control.front().map(|(at, _, _)| *at),
            self.deferred.iter().map(|(at, ..)| *at).min(),
            self.held.iter().map(|(at, ..)| *at).min(),
            self.host.paths_due().filter(|_| self.standalone),
            self.size_due.map(|(at, _)| at),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Guards against a timer that stays due without progress: that would spin a real protocol thread too.
    fn advance_to(&mut self, next: i64) {
        if next <= self.now {
            self.same_time_steps += 1;
            assert!(
                self.same_time_steps < 10_000,
                "no progress at {}: host timer {:?}, viewer timer {:?}, video {:?}, links {:?}/{:?}, encoder {}",
                self.now,
                self.host.next_timer(),
                self.viewer.next_timer(),
                self.video_wait,
                self.v2h.next_delivery(),
                self.h2v.next_delivery(),
                self.encoder.next_at
            );
        } else {
            self.same_time_steps = 0;
            self.now = next;
        }
    }

    /// Runs every event up to and including `until`.
    pub fn run_until(&mut self, until: i64) {
        loop {
            self.drain();
            let Some(next) = self.next_event() else { break };
            if next > until {
                break;
            }
            self.advance_to(next);
            self.step();
        }
        self.now = self.now.max(until);
        self.drain();
    }

    pub fn run_for(&mut self, duration: i64) {
        self.run_until(self.now + duration);
    }

    /// Runs until `done` holds or `limit` passes; returns whether it held.
    pub fn run_while(&mut self, limit: i64, mut done: impl FnMut(&Self) -> bool) -> bool {
        let deadline = self.now + limit;
        loop {
            self.drain();
            if done(self) {
                return true;
            }
            let Some(next) = self.next_event() else {
                return false;
            };
            if next > deadline {
                self.now = deadline;
                return done(self);
            }
            self.advance_to(next);
            self.step();
        }
    }

    fn step(&mut self) {
        let now = self.now;
        let (released, held): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|(at, ..)| *at <= now);
        self.held = held;
        for (_, to_host, source, destination, bytes) in released {
            self.put_on_link(to_host, source, destination, bytes);
        }
        for (source, destination, mut bytes) in self.v2h.deliver(now) {
            let Some(serial) = self.host.live_serial() else {
                continue;
            };
            let arrival = now - self.host_receive_lag;
            if !self.standalone {
                self.host
                    .on_datagram(now, arrival, serial, source, &mut bytes);
            } else if self.listening.contains(&destination.ip()) {
                // A datagram reaches the host only where it has a listener, and with that listener's address.
                self.host.on_datagram_on(
                    now,
                    arrival,
                    serial,
                    destination.ip(),
                    source,
                    &mut bytes,
                    &self.interfaces,
                );
            }
        }
        for (source, destination, mut bytes) in self.h2v.deliver(now) {
            let arrival = now - self.viewer_receive_lag;
            // A version 2 viewer's sockets are connected: each takes only what its own host address sent.
            let probe = self
                .probe_sockets
                .iter()
                .find(|(_, target, own)| *own == destination && *target == source)
                .map(|(slot, ..)| *slot);
            if let Some(slot) = probe {
                self.viewer
                    .on_probe_datagram(now, arrival, slot, &mut bytes);
            } else if destination == self.viewer_addr
                && (!self.standalone || source == self.host_addr)
            {
                self.viewer.on_datagram(now, arrival, &mut bytes);
            }
        }
        if self.standalone && self.host.paths_due().is_some_and(|at| at <= now) {
            // As the controller's owner does at every poll.
            self.host.send_paths(now);
        }
        while self
            .pending_control
            .front()
            .is_some_and(|(at, _, _)| *at <= now)
        {
            let (_, to_host, message) = self.pending_control.pop_front().expect("front");
            self.deliver_control(to_host, message);
            self.drain();
        }
        let due: Vec<(i64, Option<IpAddr>, SocketAddr, Vec<u8>)> = self
            .deferred
            .iter()
            .filter(|(at, ..)| *at <= now)
            .cloned()
            .collect();
        self.deferred.retain(|(at, ..)| *at > now);
        for (_, local, destination, bytes) in due {
            self.host_send(local, destination, bytes);
        }
        if self.host.next_timer().is_some_and(|at| at <= now) {
            self.host.on_timer(now);
        }
        if self.viewer.next_timer().is_some_and(|at| at <= now) {
            self.viewer.on_timer(now);
        }
        self.drain();
        while let Some((_, id)) = self.decoder.decoding.filter(|(at, _)| *at <= now) {
            self.decoder.decoding = None;
            if self.decoder.fail {
                let _ = self.viewer.decode_failed(now, id);
            } else {
                let _ = self.viewer.decoded(now, id, self.decoder.hidden);
                if !self.decoder.hidden {
                    let _ = self.viewer.presented(now);
                }
            }
            self.run_decoder(id);
            self.drain();
        }
        let newest = self.delivered.last().map_or(0, |(_, id, _)| *id);
        self.run_decoder(newest);
        if self
            .decoder
            .stalled_since
            .is_some_and(|since| now - since >= 500 * MS)
        {
            self.decoder.stalled_since = None;
            let _ = self.viewer.decode_stalled(now);
        }
        if let Some((_, permille)) = self.size_due.filter(|(at, _)| *at <= now) {
            self.size_due = None;
            self.apply_size(permille);
        }
        self.finish_encode();
        if (self.encoder.running || self.display.is_some()) && self.encoder.next_at <= now {
            self.encoder_tick();
        }
        self.drain();
    }

    /// Runs the handshake to PRESENTING on a clean control path.
    pub fn present(&mut self) {
        self.offer();
        let presented = self.run_while(3 * SECOND, |world| {
            world.state() == State::Presenting && world.host.is_presenting()
        });
        assert!(
            presented,
            "state {:?} reason {:?}",
            self.state(),
            self.viewer.reason
        );
    }
}
