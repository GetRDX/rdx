//! rdx-direct-media host API (docs/direct.md §13.1).

mod attempt;
mod bitrate;
pub(crate) mod engine;
mod lane;
mod mic;
mod pacer;
pub(crate) mod quality;
mod runtime;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
pub(crate) use attempt::VideoStep;
pub(crate) use attempt::{AdmitFrame, HostBufPool, PooledBuf};
pub use mic::{MicPacket, MicReceiver, MIC_QUEUE_FRAMES};
pub use quality::{Capture, QualityStats};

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
    /// The codecs the host's encoder has. The host answers with one the viewer offered ([`crate::choose_codec`]),
    /// and an offer that shares none with it is `unsupported`.
    pub encoders: crate::CodecSet,
}

#[derive(Clone, PartialEq, Eq)]
pub enum HostAction {
    /// DM_ANSWER or DM_HOST_STATE bytes for rdx-control, in order; from a version 2 controller also DM_PATHS,
    /// and all of them for the session's `direct` signal.
    SendControl(Vec<u8>),
    /// Run the Direct encoder; its first output must be a key frame from the newest buffer (§8.2). An attempt
    /// validated its source: from here to the next `StopCapture` a version 2 controller sends grants. `codec` is
    /// the one the answer named: the encoder runs in it, and every frame it submits names it.
    StartCapture { codec: crate::VideoCodec },
    /// Stop the Direct encoder. The attempt that validated has ended, whatever ended it: every such attempt
    /// gives exactly one, and an attempt that never validated gives none. A version 2 owner revokes its input
    /// lease here ([`HostController::send_grant`]).
    StopCapture,
    /// Force a key frame on the next encode.
    RequestKeyframe,
    /// Invalidate reference frames captured after `acked_capture_us` when the encoder supports
    /// Reference Picture Invalidation (RPI) with LTR. Encoders without RPI ignore this action.
    InvalidateAfter { acked_capture_us: i64 },
    /// Media bitrate target and QP cap for subsequent encodes (§7.7, §8.1).
    SetBitrate { bps: u32, max_qp: u8 },
    /// Stop WebRTC video submissions and BGRA copies (§2.4).
    PauseWebrtcVideo,
    /// Publish the resume frame (§8.5) and resume WebRTC video.
    ResumeWebrtcVideo,
    /// Quality controls: the capture's long edge in permille of the display's NATIVE long
    /// edge (the unit of the request's `scale_permille`), and the frame-rate cap (0 for none).
    /// The owner fits native into `min(viewport box, native × long_edge_permille / 1000)` per
    /// axis with the fit it gives the viewport box (`rdx_capture_size_for_viewport`), applies
    /// it through its viewport policy, and reports what it captures with
    /// [`HostController::set_capture`]. Only a session that settled `quality` is given one,
    /// and the first comes when either differs from (1000, 0).
    SetQuality {
        long_edge_permille: u16,
        max_fps: u8,
    },
    /// Quality controls: a QUALITY_STATE for the owner to encode
    /// (`rdx_input::quality::encode_state`) and send as `control`.
    QualityState(rdx_input::quality::State),
    /// Quality controls: the policy's sound point, for the session's audio lane. The owner
    /// passes it to the lane of a session that runs one; a session without a lane counts it
    /// and drops it. The policy gives one only while [`HostController::set_audio`] says the
    /// session's sound is on.
    SetAudioPoint(rdx_input::quality::SoundPoint),
}

/// A DM message by its kind and length, never its bytes: a DM_PATHS holds the host's addresses, and an address
/// goes to no log. Everything else prints as a derived `Debug` would.
impl std::fmt::Debug for HostAction {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SendControl(message) => {
                let kind = message.get(5).copied().unwrap_or(0);
                write!(
                    out,
                    "SendControl(kind {kind:#04x}, {} bytes)",
                    message.len()
                )
            }
            Self::StartCapture { codec } => out
                .debug_struct("StartCapture")
                .field("codec", codec)
                .finish(),
            Self::StopCapture => out.write_str("StopCapture"),
            Self::RequestKeyframe => out.write_str("RequestKeyframe"),
            Self::InvalidateAfter { acked_capture_us } => out
                .debug_struct("InvalidateAfter")
                .field("acked_capture_us", acked_capture_us)
                .finish(),
            Self::SetBitrate { bps, max_qp } => out
                .debug_struct("SetBitrate")
                .field("bps", bps)
                .field("max_qp", max_qp)
                .finish(),
            Self::PauseWebrtcVideo => out.write_str("PauseWebrtcVideo"),
            Self::ResumeWebrtcVideo => out.write_str("ResumeWebrtcVideo"),
            Self::SetQuality {
                long_edge_permille,
                max_fps,
            } => out
                .debug_struct("SetQuality")
                .field("long_edge_permille", long_edge_permille)
                .field("max_fps", max_fps)
                .finish(),
            // Numbers and enum words only: a state holds no name and no address.
            Self::QualityState(state) => out.debug_tuple("QualityState").field(state).finish(),
            Self::SetAudioPoint(point) => out.debug_tuple("SetAudioPoint").field(point).finish(),
        }
    }
}

/// One access unit from the platform encoder.
pub struct EncodedFrame {
    /// At most 4 MiB. H.264 and HEVC: Annex-B, the parameter sets before every key frame. AV1: one temporal
    /// unit of OBUs, the sequence header first on every key frame.
    pub data: Vec<u8>,
    /// The codec the encoder ran in. A frame of another codec than the attempt's is refused.
    pub codec: crate::VideoCodec,
    pub key: bool,
    /// True when the encoder produced an RPI/LTR recovery frame (keyframe or non-key P-frame
    /// referencing an acknowledged picture after [`HostAction::InvalidateAfter`]). Sets
    /// `FLAG_RECOVERY` on the wire and is accepted while awaiting RPI recovery.
    pub recovery: bool,
    /// Host clock, microseconds.
    pub capture_us: i64,
    pub encoded_us: i64,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct EncodedFrameMeta {
    pub codec: crate::VideoCodec,
    pub key: bool,
    pub recovery: bool,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub width: u32,
    pub height: u32,
}

impl EncodedFrame {
    pub(crate) fn meta(&self) -> EncodedFrameMeta {
        EncodedFrameMeta {
            codec: self.codec,
            key: self.key,
            recovery: self.recovery,
            capture_us: self.capture_us,
            encoded_us: self.encoded_us,
            width: self.width,
            height: self.height,
        }
    }
}

/// Cloneable handle for the encoder's threads.
#[derive(Clone)]
pub struct FrameSink {
    shared: Arc<runtime::Shared>,
}

impl FrameSink {
    /// The admission gate (§7.4): true when an encode may start now. Any thread, lock-free.
    pub fn ready(&self) -> bool {
        self.shared.is_ready()
    }

    /// Never blocks. Accepts the frame and assigns its id, or refuses it without an id (§7.4).
    /// Returns whether it was accepted.
    pub fn submit(&self, frame: EncodedFrame) -> bool {
        self.shared.submit(frame)
    }

    pub fn submit_slice(&self, data: &[u8], meta: EncodedFrameMeta) -> bool {
        self.shared.submit_slice(data, meta)
    }
}

/// Why [`AudioSink::send`] sent nothing. None of them is a fault of the session: the lane
/// drops the frame and counts it, and the next frame is sent as if it had gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSendError {
    /// The controller was not made for version 2, or its session did not settle `audio`
    /// ([`HostController::enable_audio`]).
    Unsupported,
    /// The body's length is outside the AUDIO body's 21 to 820 bytes. A viewer fails its
    /// attempt on such a body.
    Malformed,
    /// No attempt has a validated address, so there is nowhere to send.
    NoAttempt,
    /// The attempt is consent-paused (§6.4).
    Paused,
    /// The attempt named is not the running one: it ended, or another took its place. Only an attempt
    /// known to have ended is reported so: a send that finds its listener closed is `SendFailed`.
    Stale,
    /// The socket would have blocked, so the packet was dropped.
    WouldBlock,
    /// The bytes would pass a bound of the attempt's send budget (§6.5).
    OverBudget,
    /// The socket refused the packet for another reason than a full buffer (§5.16), or the attempt's
    /// listener on its address had closed while the attempt went on, so it was dropped. The video beside it
    /// learns of such a fault from its own sends.
    SendFailed,
}

impl AudioSendError {
    /// What a socket's refusal of a sealed AUDIO is reported as.
    pub(crate) fn of_send(refusal: crate::net::SendErrorClass) -> Self {
        match refusal {
            crate::net::SendErrorClass::Overflow => Self::WouldBlock,
            _ => Self::SendFailed,
        }
    }
}

/// Cloneable handle for the host's audio thread (the Direct audio design, §4.5), as
/// [`FrameSink`] is for the encoder's: it seals and sends on the caller's thread, at once, and
/// never enters the video send queue.
///
/// A controller whose session did not settle `audio` ([`HostController::enable_audio`]) refuses
/// every send with [`AudioSendError::Unsupported`].
#[derive(Clone)]
pub struct AudioSink {
    shared: Arc<runtime::Shared>,
}

// The audio thread holds it.
const _: () = {
    const fn holds<T: Send + Sync>() {}
    holds::<AudioSink>()
};

impl AudioSink {
    /// The running attempt, once its viewer's source is validated; None before, while it is
    /// consent-paused, once it ended and once the controller stopped. A new id is a new
    /// attempt: the lane makes a fresh encoder for it and marks its first packet RESET
    /// (§5.2). Any thread, never blocks.
    pub fn attempt(&self) -> Option<u64> {
        self.shared.audio_attempt()
    }

    /// Seals one AUDIO with `body`, an `rdx-direct-audio` body this crate does not read, and
    /// gives it to the socket of `attempt` for its validated address. The packet number
    /// comes from the one host to viewer counter, taken under the engine lock for the seal
    /// alone; the send is made after the lock is let go. Its bytes are debited from the
    /// average-rate bucket of §6.5 without waiting, and count toward neither the pace, the
    /// bitrate controller, the reply budget nor liveness. `Ok(())` means exactly one AUDIO
    /// was sealed and given to the socket, where it can still be lost. Never waits for the
    /// video queue, the pace or room in a buffer; on a macOS host it waits for the socket's
    /// send lock, which a video send on another thread holds for one datagram.
    pub fn send(&self, attempt: u64, body: &[u8]) -> Result<(), AudioSendError> {
        self.shared.send_audio(attempt, body)
    }

    /// Current pre-FEC shard loss level (`p_level`) of the active attempt, in `[0.0, 1.0]`.
    /// Lock-free; safe to call from the host's audio thread.
    pub fn loss_level(&self) -> f64 {
        self.shared.audio_loss_level()
    }

    /// Whether 20 ms low-data Opus mode was enabled on this session's controller.
    /// Lock-free; safe to call from the host's audio thread.
    pub fn audio_low_data_enabled(&self) -> bool {
        self.shared.audio_low_data_enabled()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub count: u64,
    pub p50_us: u32,
    pub p90_us: u32,
    pub max_us: u32,
}

/// One pace cut by the bottleneck rule (§7.3), recorded for the latency line's notes (§11.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BottleneckCut {
    /// Host clock, microseconds.
    pub at_us: i64,
    /// The third sample's sample_shards, recv and send spreads (§5.11).
    pub shards: u16,
    pub recv_spread_us: u32,
    pub send_spread_us: u32,
    /// The send spread the pacer judged that sample by (§7.3): send_spread_us, or less when the path lost more of the
    /// shards sent in it than random loss explains.
    pub judged_send_spread_us: u32,
    pub pace_before_bps: u64,
    pub pace_after_bps: u64,
    /// The media bitrate target (§7.7) at the cut.
    pub target_bps: u64,
}

/// Session totals for the latency line (§11.4).
#[derive(Debug, Clone, Default)]
pub struct HostStats {
    /// The codec of the newest accepted offer, None before one.
    pub codec: Option<crate::VideoCodec>,
    pub attempts: u64,
    pub validated: u64,
    pub presenting_ms: u64,
    /// Frames admitted (sent): `capture_to_encoded.count + reencodes`.
    pub frames: u64,
    /// Admitted frames that re-encode a buffer: a refresh, heartbeat, forced or start key frame of a capture taken
    /// before the attempt started its encoder or already encoded in this attempt (§8.3).
    pub reencodes: u64,
    pub key_frames: u64,
    /// Every RequestKeyframe emitted: sum(recover_keys) + unpause_keys + drop_keys + start_keys + oversize_keys.
    pub forced_key_frames: u64,
    /// Key frames requested by honored RECOVERs, indexed by RECOVER reason − 1 (frame_lost, frame_gap,
    /// decode_error, decode_backlog, stream_error; §5.12), counted when requested, a rate-limited one included.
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
    /// NACKs taken from the validated viewer (§5.17), those naming a frame the host no longer held, and the
    /// shards sent again in VIDEO_RETX in answer (their bytes are in `bytes`, not in `parity_bytes`).
    pub nacks: u64,
    pub nack_unheld: u64,
    pub retx_shards: u64,
    pub constrained_ms: u64,
    pub send_errors: u64,
    pub input_items: u64,
    pub input_backpressure: u64,
    pub input_lane_offs: u64,
    /// Attempts that ended in failure; a stop for superseded, session_ending or user_stopped, or a
    /// CLOSE carrying one of them, is not one.
    pub failures: u64,
    /// §3.7 code of the last failure or stop, 0 when none.
    pub last_reason: u8,
    /// The class code (`PathClass::code`) of the address the session's newest validated version 2 attempt
    /// used; 0 for none yet, and for a version 1 attempt, which has one address and no class.
    pub path_class: u8,
    /// Validated version 2 attempts the viewer ended with `superseded`, as it does to move to a cheaper
    /// address. An attempt the host itself replaced or moved is not one.
    pub upgrades: u64,
    /// The bitrate controller's wire-rate target (§7.7), parity and datagram headers included, of which the encoder
    /// is given the media share.
    pub bitrate_bps: u32,
    pub max_qp: u8,
    pub pace_bps: u64,
    /// Capture → encoded of each admitted frame that is the first encode of a capture taken after the attempt started
    /// its encoder; the other admitted frames are `reencodes`.
    pub capture_to_encoded: Summary,
    pub queue: Summary,
    pub send: Summary,
    pub rtt: Summary,
    /// The quality policy's totals; all zero in a session that did not settle `quality`.
    pub quality: QualityStats,
    /// AUDIO sealed and given to the socket, their packet bytes, and the sends refused for an
    /// attempt that could not take them (no validated address, paused, stale, over budget,
    /// would block, send failed). A body of the wrong length and a send in a session that did
    /// not settle `audio` are the caller's error and not counted, so all three are zero in such
    /// a session.
    pub audio_sent: u64,
    pub audio_bytes: u64,
    pub audio_dropped: u64,
    /// Cumulative ECN ECT(1) and CE markings echoed by the viewer in FEEDBACK, and bitrate
    /// reductions driven by ECN CE (Direct v2 RFC 9331). All zero when `ecn` was not settled.
    pub ecn_ect1: u64,
    pub ecn_ce: u64,
    pub ecn_decreases: u64,
    /// Packets rejected before or during AEAD verification on the host receive path.
    pub packets_rejected: u64,
    /// Direct v2 viewer-to-host MIC_AUDIO (0x31) packets received, their packet bytes, and those
    /// dropped because the 32-frame receiver queue was full.
    pub mic_packets_received: u64,
    pub mic_bytes_received: u64,
    pub mic_packets_dropped: u64,
}

/// Drop stops the attempt, joins threads, zeroizes keys.
///
/// Calling rules for a version 2 controller (a session without a WebRTC peer). Its owner, the host's session
/// loop, must keep all of them:
///
/// - Call [`Self::set_binding`] and then [`Self::set_paths`] before the first offer is handed to
///   [`Self::control`]. Without a binding every offer is answered `unsupported`, without a sent list
///   `bind_failed`.
/// - Deliver every [`HostAction::SendControl`] to the viewer, in the order [`Self::poll`] gives them, or end
///   the session. The controller records a list as sent the moment it queues it and binds the next attempt's
///   keys to it; a list or an answer that is dropped or overtaken leaves the two ends with different keys.
/// - Drive [`Self::poll`] by [`Self::next_deadline`] as well as by the wake. A changed list waits up to 5 s
///   and goes out only inside `poll`; a loop that polls on wakes alone never sends it.
/// - After a list that withdraws addresses, expect offers to be answered `bind_failed` for up to 5 s when
///   nothing the viewer knows is left to listen on: the withdrawal counts at once, and what the new list adds
///   only when it has gone out.
/// - When a newer list goes out during an attempt, an added address whose port something else holds gets no
///   listener. The attempt then listens on fewer addresses than it lists, which costs an upgrade and nothing
///   else. (At an offer the listeners never hold a port that is taken on one of their addresses.)
/// - [`Self::set_allow_loopback`] is for harnesses. The session loop never calls it: it would let a list name
///   loopback addresses.
/// - Never log a [`HostAction`]'s bytes or a list. `HostAction`'s `Debug` form prints a message's kind and
///   length only, and that is all a log may hold: DM_PATHS carries the host's addresses.
/// - Input has one lane and its grants ride UDP. Hand every grant the session's `rdx_input::Controller`
///   yields to [`Self::send_grant`], and nothing older: a grant made before a `StopCapture` is not sent after
///   it. An `Err` from it is no fault and ends nothing.
/// - Revoke the lease at every [`HostAction::StopCapture`] (`rdx_input::Controller::revoke_lease`), which
///   releases what the viewer held down and starts a new epoch. That action is how an attempt's end is
///   reported, for every reason an attempt ends. The controller holds the owner to it: once an attempt has
///   ended, no grant of an epoch it was granted goes out again (`GrantError::EpochEnded`), so input stays
///   off until the lease was revoked. Epochs therefore only rise within a session, which the viewer's
///   scheduler relies on too: keep one `Controller` for the session, and never start another at an epoch
///   that is not above the last.
/// - A lane failure ends the attempt (`input_stalled`, `input_limit`): there is no DM_HOST_STATE
///   `input_lane_off` or `input_lane_on` in version 2, and nothing of an ended attempt's input is replayed.
pub struct HostController {
    runtime: runtime::Runtime,
}

impl HostController {
    pub fn new(config: HostConfig) -> Self {
        Self {
            runtime: runtime::Runtime::new(config, Box::new(crate::addr::SystemInterfaces)),
        }
    }

    /// [`Self::new`] for one Direct version, which the controller then speaks for as long as
    /// it lives: version 1 beside a WebRTC peer (that very call), version 2 in a session
    /// without one. It answers an offer of the other version `unsupported`, so no viewer and
    /// nobody between can move a session from one to the other.
    ///
    /// A version 2 controller starts no attempt before [`Self::set_binding`] gave it the
    /// binding of its session.
    pub fn new_for(
        version: crate::DmVersion,
        config: HostConfig,
    ) -> Result<Self, crate::UnsupportedVersion> {
        let interfaces = Box::new(crate::addr::SystemInterfaces);
        Ok(Self {
            runtime: runtime::Runtime::new_for(version, config, interfaces),
        })
    }

    /// Version 2: what the admitted session gives for this connection
    /// (`rdx_session::Session::direct_binding`), 32 bytes this crate does not look into. The
    /// keys of every attempt are bound to them, so a viewer that holds another connection's
    /// binding completes no handshake. Once per controller: a session is one admitted
    /// connection. Until it is called every offer is answered `unsupported`, which is what a
    /// session whose binding cannot be computed gets.
    pub fn set_binding(&mut self, binding: [u8; 32]) -> Result<(), crate::v2::BindingError> {
        self.runtime.set_binding(binding)
    }

    /// The addresses this session's media may use, cheapest first: one to six of the
    /// host's own addresses, each with the class of its interface. Call it before anything
    /// else of a session, and again whenever the set changes.
    ///
    /// The controller sends the list itself, as DM_PATHS through
    /// [`HostAction::SendControl`]: the first one at once, so it is the session's first
    /// `direct` message, and a changed one no sooner than 5 s after the last. Setting the
    /// list that was sent last sends nothing.
    ///
    /// An attempt's keys are bound to the list as SENT, not as set: to the bytes the viewer
    /// holds when the answer reaches it. An accepted offer binds one listener per address
    /// of the newest sent list that is still assigned, all on one port, and the controller
    /// never binds or answers on any other address.
    ///
    /// The two ways a list changes take effect at different times. An address the new
    /// list withdraws is withdrawn by this very call, however long the list then waits to
    /// go out: a running attempt's listener on it closes, an attempt whose own address it
    /// is stops with `superseded`, and no later offer binds it. An address the new list
    /// adds gets its listener when the list has gone out. A version 2 controller that has
    /// sent no list answers every offer `bind_failed`.
    ///
    /// A list outside the rules is refused and changes nothing ([`crate::PathsError`]);
    /// `Unsupported` on a controller that was not made for version 2.
    pub fn set_paths(&mut self, paths: &[crate::PathEntry]) -> Result<(), crate::PathsError> {
        self.runtime.set_paths(paths)
    }

    /// Harnesses only (dm_replay, benches): accept loopback targets, which §3.8 otherwise rejects.
    pub fn set_allow_loopback(&mut self, allow: bool) {
        self.runtime.set_allow_loopback(allow);
    }

    /// Simulator only: DM_ANSWER names `port` instead of the bound port, so a `sim::UdpProxy` listening there can
    /// impair the path; the host still binds per §3.9. None restores the bound port.
    #[cfg(feature = "sim")]
    pub fn set_advertised_port(&mut self, port: Option<u16>) {
        self.runtime.set_advertised_port(port);
    }

    /// Simulator only: the port the latest accepted attempt bound, for a proxy's upstream.
    #[cfg(feature = "sim")]
    pub fn bound_port(&self) -> Option<u16> {
        self.runtime.bound_port()
    }

    /// One of the session's own ICE host candidate addresses (§3.9). Call it for every local host candidate the
    /// session signals, including after ICE restarts.
    pub fn allow_target(&mut self, address: IpAddr) {
        self.runtime.allow_target(address);
    }

    /// A message for which `is_dm_control` is true, exactly as received on rdx-control. Never ends the session:
    /// malformed messages are handled as §3.2 says.
    pub fn control(&mut self, message: &[u8]) {
        self.runtime.control(message);
    }

    /// Sends one GRANT with this body, the 24 bytes of `rdx_input::Grant::encode`, to the
    /// validated address of the running version 2 attempt, from that attempt's own listener.
    /// `Ok(())` means exactly one GRANT was sealed and given to the socket, where it can
    /// still be lost like any datagram. None is kept or resent: the next grant, 250 ms later,
    /// replaces one that was lost or not sent.
    ///
    /// Every `Err` means nothing was sent, and none of them is a fault of the session:
    /// - `Unsupported`: the controller was not made for version 2.
    /// - `Malformed`: the bytes are not a grant. A viewer fails its attempt on such a body.
    /// - `EpochEnded`: an attempt that has ended was granted this epoch or a later one. The
    ///   lease ended with that attempt: revoke it and grant under the new epoch.
    /// - `NoAttempt`: no attempt has a validated address, so there is nowhere to send.
    /// - `Paused`: the attempt is consent-paused (§6.4).
    /// - `OverBudget`: GRANT bytes count toward the reply budget of §6.4 with PONG and
    ///   HOST_ACK, and this one would pass what the validated address sent in the last second.
    ///
    /// Call it from the thread that calls [`Self::poll`].
    pub fn send_grant(&mut self, grant: [u8; 24]) -> Result<(), crate::GrantError> {
        self.runtime.send_grant(grant)
    }

    /// The next action in order; call until None after every wake and every due deadline.
    pub fn poll(&mut self) -> Option<HostAction> {
        self.runtime.poll()
    }

    /// When `poll` must run again without a wake.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.runtime.next_deadline()
    }

    pub fn frame_sink(&self) -> FrameSink {
        FrameSink {
            shared: self.runtime.shared(),
        }
    }

    /// The session settled `audio`: from here [`AudioSink::send`] may seal AUDIO for a
    /// validated attempt. Never call it for any other session: until it is called every send
    /// is refused. A version 1 controller refuses every send all the same.
    pub fn enable_audio(&mut self) {
        self.runtime.enable_audio();
    }

    /// The session settled `ecn` (Direct v2 RFC 9331 L4S): after validation, the host marks
    /// outgoing video packets with ECT(1) and reads ECN counters from FEEDBACK. A version 1
    /// controller ignores this call.
    pub fn enable_ecn(&mut self) {
        self.runtime.enable_ecn();
    }

    /// Direct v2: negotiated compact PING/PONG (~64 B with strict `PONG_len <= PING_len`
    /// anti-amplification and periodic full-MTU PMTUD probes). Ignored on version 1.
    pub fn enable_compact_ping(&mut self) {
        self.runtime.enable_compact_ping();
    }

    /// Direct v2: negotiated adaptive low/zero FEC on 0%-loss NACK paths. Ignored on version 1.
    pub fn enable_adaptive_fec(&mut self) {
        self.runtime.enable_adaptive_fec();
    }

    /// Direct v2: negotiated unpadded single/last data shard on VIDEO / VIDEO_RETX. Ignored on version 1.
    pub fn enable_unpadded_shards(&mut self) {
        self.runtime.enable_unpadded_shards();
    }

    /// Direct v2: negotiated 20 ms low-data Opus mode for metered/low-rate links. Ignored on version 1.
    pub fn enable_audio_low_data(&mut self) {
        self.runtime.enable_audio_low_data();
    }

    /// Whether negotiated 20 ms low-data Opus mode is enabled on this controller.
    pub fn audio_low_data_enabled(&self) -> bool {
        self.runtime.audio_low_data_enabled()
    }

    /// Direct v2: enables or disables accepting viewer-to-host `MIC_AUDIO` (0x31) datagrams.
    /// Defaults to `false` (0x31 is dropped pre-AEAD until the host activates microphone forwarding).
    /// Ignored on version 1.
    pub fn set_takes_mic(&mut self, takes: bool) {
        self.runtime.set_takes_mic(takes);
    }

    /// Whether this controller is currently accepting viewer-to-host `MIC_AUDIO` (0x31) datagrams.
    pub fn takes_mic(&self) -> bool {
        self.runtime.takes_mic()
    }

    /// Takes the consumer end of the bounded lock-free 32-frame `MIC_AUDIO` receiver queue.
    /// Returns `None` if already taken.
    pub fn take_mic_receiver(&mut self) -> Option<MicReceiver> {
        self.runtime.take_mic_receiver()
    }

    /// Sets an optional wake callback invoked outside all locks whenever a `MIC_AUDIO` frame is
    /// queued for [`MicReceiver`].
    pub fn set_mic_wake(&mut self, wake: Option<Wake>) {
        self.runtime.set_mic_wake(wake);
    }

    /// The handle the host's audio thread sends through.
    pub fn audio_sink(&self) -> AudioSink {
        AudioSink {
            shared: self.runtime.shared(),
        }
    }

    /// The session settled `quality`. From here the quality policy runs: the transport takes a
    /// `quality` session's bounds (the lower bitrate and pace floors, the priority's ceilings,
    /// quantiser caps and parity floor), and [`HostAction::SetQuality`],
    /// [`HostAction::QualityState`] and [`HostAction::SetAudioPoint`] follow from `poll`.
    /// Never call it for any other session: until it is called the controller behaves exactly
    /// as step 1 specifies, whatever else of this group is called.
    pub fn enable_quality(&mut self) {
        self.runtime.enable_quality();
    }

    /// The newest QUALITY_REQUEST of a session that settled `quality`, decoded by the owner
    /// (`rdx_input::quality::decode_request`). Its settings are clamped to the host's bounds
    /// and its receive report can only lower what the policy chooses; a report older than 3 s
    /// counts as absent.
    pub fn set_quality(&mut self, request: rdx_input::quality::Request) {
        self.runtime.set_quality(request);
    }

    /// The capture as the owner applied it: the display's native size, native fitted into the
    /// viewport box without the quality scale, what is captured, and the sampling rate. Call
    /// it when the capture starts and whenever it changes, before the first frame of a new
    /// size is submitted; the first QUALITY_STATE follows it. A size change arms the
    /// constrained quantiser cap for the new size's key frame.
    pub fn set_capture(&mut self, capture: Capture) {
        self.runtime.set_capture(capture);
    }

    /// Whether the session settled `audio` and the host shares sound. Until it is true the
    /// policy's sound point stays full and no [`HostAction::SetAudioPoint`] is given.
    pub fn set_audio(&mut self, shared: bool) {
        self.runtime.set_audio(shared);
    }

    /// The Direct encoder's counts since it was made: the captures submitted to it, and
    /// those that replaced a pending capture before it was encoded (the policy's
    /// `host_busy`). Both are cumulative; counts below the previous ones are a new
    /// encoder's. Call it whenever they move, at least every 100 ms while capturing.
    pub fn encoder_load(&mut self, submitted: u64, replaced_pending: u64) {
        self.runtime.encoder_load(submitted, replaced_pending);
    }

    /// A new layout generation (§5.10) for a picture that changes without the encoded size
    /// changing, such as capture pointed at another display: returns the `layout_gen` the next
    /// frame given to [`FrameSink::submit`] carries, whatever its size. That frame's size does
    /// not count as a change again, so a new size right after this call keeps the returned
    /// value; a later size change raises it as usual. Calling it again before a frame took the
    /// value gives the next one.
    ///
    /// In a session that settled `quality`, the key frame of a new value is sent with the switch
    /// ratio of parity (`QUALITY_SWITCH_KEY_FEC`) as a size change's is, whether or not its size
    /// changed. Only a key frame of a new size releases the quantiser cap armed for a size change,
    /// so a same-size new picture leaves that cap to the new size's key frame.
    ///
    /// Call it once nothing of the old picture can be submitted any more (no encode in flight):
    /// a frame submitted after it carries the value, whatever it shows. A frame `submit` refuses
    /// because no attempt runs takes nothing; one it refuses later (§7.4) took the value, and
    /// the frames after it carry it too unless their size changes again. A frame at or after the
    /// value (16-bit, wrapping) shows the new picture. The generation is the controller's, so it
    /// holds across attempts. Never sends anything and changes no byte on the wire.
    pub fn begin_layout(&mut self) -> u16 {
        self.runtime.begin_layout()
    }

    /// The platform encoder failed or stalled; the attempt stops with encoder_failure. One that
    /// failed before it handed the attempt a frame of the attempt's codec, such as one that
    /// refused the codec at StartCapture or whose session of it did not open, leaves that codec
    /// out of every later answer of the session unless it is H.264 (docs/direct.md §3.3).
    pub fn encoder_failed(&mut self) {
        self.runtime.encoder_failed();
    }

    /// The session is ending: stop without DM_HOST_STATE; actions still follow from `poll`.
    pub fn stop(&mut self) {
        self.runtime.stop();
    }

    pub fn is_presenting(&self) -> bool {
        self.runtime.is_presenting()
    }

    pub fn stats(&self) -> HostStats {
        self.runtime.stats()
    }
}

#[cfg(test)]
mod tests;
