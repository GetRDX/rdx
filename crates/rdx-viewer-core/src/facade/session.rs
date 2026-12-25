//! One session with a host: what it is started with, the states it reports and its calls.
//!
//! The calls for the cursor and for the clipboard stand in `cursor.rs` and `clipboard.rs`
//! beside this file, as blocks of the same object.

use super::events::SessionEvents;
use super::quality::{QualityChange, QualityCondition, QualityReason, QualitySettings, SoundPoint};
use super::services::PlatformServices;
use super::{AttemptReason, Button, KeyTransition, PathClass, ShortcutKeys, VideoCodec};
use crate::connect::{Asking, Joining};
use crate::frame_sink::FramePath;
use crate::log::Log;
use crate::run::{self, Config, Loopback, Origin};
use crate::shared::Shared;
use rdx_input::Point;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

/// The host to join.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    /// A device of the owner's tailnet, by its Tailscale name or address.
    Tailscale { device: String },
    /// A host this computer already has a saved pairing with, by its LAN address. The core
    /// pairs with nobody.
    Lan {
        address: String,
        /// The saved pairing that alone joins it, by its handle in hexadecimal: the one whose
        /// authenticated check or listing gave this target (a home row, a saved host, a
        /// pairing just made). A host at the address that does not prove that pairing's key
        /// is refused as [`FailReason::Unauthorized`], and no other pairing is tried there.
        /// None for an address a person typed: each pairing saved here is tried at it, and
        /// the one that proves itself is joined. A session joins its host again only by the
        /// pairing its first join used, whichever this says. A text that is no handle starts
        /// no session ([`StartError::InvalidTarget`]).
        #[cfg_attr(feature = "bindings", uniffi(default = None))]
        pairing: Option<String>,
    },
}

impl Target {
    /// A LAN address a person typed, which names no pairing.
    pub fn lan(address: impl Into<String>) -> Self {
        Self::Lan {
            address: address.into(),
            pairing: None,
        }
    }

    /// The host of the saved pairing `handle` (the session crate's store handle) at the LAN
    /// address `address`, joined by that pairing alone.
    pub fn lan_by_pairing(address: impl Into<String>, handle: &[u8; 16]) -> Self {
        Self::Lan {
            address: address.into(),
            pairing: Some(crate::connect::pairing_text(handle)),
        }
    }
}

/// Which way the host is joined, and never the device's name or its address.
impl fmt::Debug for Target {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Tailscale { .. } => "Target::Tailscale(..)",
            Self::Lan { .. } => "Target::Lan(..)",
        })
    }
}

/// A host over Tailscale that a phone knows by its key, which the host's invitation pinned,
/// for a viewer that has no local Tailscale to ask who the host is
/// ([`ViewerSession::start_pinned`]). Not in the bindings: a desktop asks its own Tailscale
/// ([`Target::Tailscale`]) and never joins this way.
#[derive(Clone, PartialEq, Eq)]
pub struct TailscalePinned {
    /// The host's Tailscale address on the RDX port. Nothing else is dialed.
    pub route: std::net::SocketAddr,
    /// The host's key as its 44-byte SubjectPublicKeyInfo, as the invitation carries it.
    pub host_key: [u8; 44],
}

/// Which way the host is joined, and never its address or its key.
impl fmt::Debug for TailscalePinned {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("TailscalePinned(..)")
    }
}

/// A small picture of the main display of each host that `targets` names over Tailscale, in
/// their order, asked as [`ViewerSession::start_pinned`] joins one: only at its route, from
/// this device's address on one of its up tunnels, and believed only by the pinned key's own
/// signature over the answer and this device's own address. `Ok(Some)` holds the JPEG bytes
/// the host sent (at most [`rdx_session::MAX_THUMBNAIL_BYTES`], beginning as a JPEG file
/// does; nothing else of them was checked), `Ok(None)` says the host sends no picture, and
/// an error is the session crate's own (as [`PinnedJoinEvents::refused`] is told it): a key
/// that is no Ed25519 key or a route that is no Tailscale address on the RDX port is
/// [`JoinError::Unauthorized`] with nothing dialed, and a host that was not asked or did not
/// answer before the call's end is [`JoinError::Timeout`].
///
/// Four hosts are asked at a time, each for 6 s at most, and the call is over within 8 s:
/// what has not answered by then is let go of. It saves nothing, pins nothing and admits
/// nobody: each host lets this device in by its own access rule alone, and answers with no
/// session of its own. For Rust; not in the bindings. Call it away from a thread that must
/// not wait.
pub fn pinned_thumbnails(
    targets: Vec<TailscalePinned>,
    services: Arc<dyn PlatformServices>,
) -> Vec<Result<Option<Vec<u8>>, JoinError>> {
    let count = targets.len();
    let asked = AssertUnwindSafe(|| crate::pinned_thumbnail::asked(targets, services));
    catch_unwind(asked).unwrap_or_else(|_| vec![Err(JoinError::Io); count])
}

/// The session crate's error a pinned join ended with ([`PinnedJoinEvents::refused`]).
pub use rdx_session::Error as JoinError;

/// What a pinned join tells the Rust that started it ([`ViewerSession::start_pinned`]),
/// beside the states its shell is told: how each join ended, in the session crate's own
/// terms, which tell apart what [`FailReason`] does not (another key from a route refused
/// before anything was sent, a host with no signed key from another protocol error, a host
/// that closed the connection before its hello from one that never answered). Not in the
/// bindings. Called on the session's thread, before the state the end leads to: an
/// implementation hands off and returns.
pub trait PinnedJoinEvents: Send + Sync {
    /// The host admitted this device: its acceptance carried the pinned key with that key's
    /// signature over this request and this device's own address.
    fn admitted(&self);
    /// A join ended with `error` and made no session.
    fn refused(&self, error: JoinError);
}

#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartOptions {
    /// Keep the media of a Tailscale-admitted session on tailnet addresses: the viewer then
    /// probes no other address the host offers. It changes nothing for a session let in
    /// over LAN, and nothing about who is let in.
    pub media_inside_tailscale: bool,
    /// The quality settings to start with, which take the place of the ones saved for this
    /// host and are saved for it unless `forget_quality`; None starts with the saved ones,
    /// or the defaults. Settings outside their ranges are taken as None.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub quality: Option<QualitySettings>,
    /// Save nothing of this session's quality settings for the host (`--no-remember`). A
    /// "Don't show again for this host" is still saved: it is a choice about the notice.
    #[cfg_attr(feature = "bindings", uniffi(default = false))]
    pub forget_quality: bool,
    /// Ask the host for the session's sound (the feature `audio`). The shell that sets it
    /// plays what [`ViewerSession::audio_port`] renders; one that does not is sent none.
    #[cfg_attr(feature = "bindings", uniffi(default = false))]
    pub audio: bool,
    /// The display to start on (`--display`): its place in the host's first list, 1 being the
    /// main display. It is asked for once that list arrives, so the main display shows for a
    /// moment first. Where it cannot be honoured the main display stays and [`ViewerSession::told`]
    /// says why. None, and 1, show the main display.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub display: Option<u8>,
    /// The application whose window alone the session shows (`rdx stream`), by its bundle
    /// identifier: the session asks the host for `app-window` and names the application to
    /// it, and [`ViewerSession::app_window`] says what the host shows. A host that does not
    /// answer with the feature fails the session as
    /// [`FailReason::AppWindowUnavailable`], before anything of its desktop is shown. A name
    /// that is no bundle identifier starts no session ([`StartError::InvalidTarget`]). None
    /// shows the desktop.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub app: Option<String>,
    /// The codec to ask the host for. None is Automatic: the best one both ends have in
    /// hardware, AV1, then HEVC, then H.264. A host that cannot encode the one asked for
    /// uses the best it can, and [`SessionStats::codec`] says which it used.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub codec: Option<VideoCodec>,
    /// Initial clipboard sync mode for this session. When `None`, uses the saved
    /// `clipboard_sync` setting (`Bidirectional` when true, `Off` when false or when the shell
    /// keeps no settings). Shells without a settings root (such as iOS) can pass
    /// `Some(ClipboardSyncMode::ReceiveOnly)` to enable host-to-viewer sync from start.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub clipboard_sync_mode: Option<super::ClipboardSyncMode>,
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Admitted or being admitted; no attempt has presented. Input is not sent. A join that
    /// the network failed is made again in this state ([`ViewerSession::retrying`]).
    Connecting,
    /// An attempt is presenting. Input is sent while a grant is held.
    Presenting,
    /// An attempt ended and another is due, or the connection to the host was lost and the
    /// session joins the host again, within the saved reconnect limit; the last frame stays.
    /// Input is not sent.
    Recovering {
        reason: AttemptReason,
    },
    Failed {
        reason: FailReason,
    },
    Ended {
        reason: EndedReason,
    },
}

/// Why a session failed: it could not be made, or its retries ran out.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailReason {
    /// The last attempt's reason, when it is final or the retries are exhausted.
    Attempt(AttemptReason),
    /// No attempt presented within 30 s of admission, or, once one had, within the saved
    /// reconnect limit of the last picture.
    NoPresentation,
    /// The host knows this device for one of its owner's and does not let it in.
    NotPermitted,
    /// The connection was not authorized, or the host is not the selected one. A Tailscale
    /// host that did not prove the key this computer saved for it is one of the three below.
    Unauthorized,
    /// A Tailscale host whose key this computer saved did not prove to hold that key, or did
    /// not prove to be the device the join named: `told()` says so in the words `rdx join`
    /// uses, with what to do. [`ViewerSession::forget_host_key`] clears that key.
    HostKeyMismatch,
    /// This computer's saved host keys cannot be read, so no Tailscale host is believed until
    /// they are cleared ([`ViewerSession::forget_host_key`] clears them all).
    HostKeysUnreadable,
    /// The folder that holds this computer's saved host keys could have been written by
    /// another user of this computer, or cannot be found, so no Tailscale host is believed
    /// and clearing a key would mend nothing.
    HostKeysUnprotected,
    /// The host answered and does not offer Direct sessions.
    DirectUnavailable,
    /// The host is already in use.
    Busy,
    /// The host did not answer.
    Unreachable,
    /// This computer's Tailscale gave no answer: there is none to ask, or it did not answer
    /// in time.
    TailscaleUnavailable,
    /// This computer's Tailscale answered, and its answer is not that of a Tailscale that is
    /// running and signed in: it is stopped or signed out, or its status could not be read.
    TailscaleNotRunning,
    /// The host and this viewer do not speak the same protocol.
    Protocol,
    /// An error of the core itself, a caught panic included.
    Internal,
    /// The admitted connection gives nothing to bind a Direct attempt's keys to, so none
    /// was started.
    NoBinding,
    /// No device of the tailnet has that name or address.
    UnknownDevice,
    /// The target is the computer the viewer runs on.
    ThisComputer,
    /// This computer has no saved pairing that the host at that LAN address answers to.
    /// The core pairs with nobody.
    NotPaired,
    /// The pairing store at [`PlatformServices::pairing_store_root`] could not be opened.
    PairingStore,
    /// The host at that LAN address proved the key of a saved pairing and said, by ending
    /// its stream on this computer's proof of it, that it holds no such pairing: it forgot
    /// this computer. A host from before it said so reads as [`FailReason::Unreachable`].
    PairingNotAccepted,
    /// RDX finds no Tailscale on this computer where it looks for one.
    TailscaleNotFound,
    /// A Tailscale was found on this computer and is not asked; `told()` adds what is wrong
    /// with it.
    TailscaleRefused,
    /// Tailscale knows the device, and it or this one is tagged, expired or another user's.
    DeviceNotOwned,
    /// Tailscale's information about the device is conflicting or incomplete.
    DeviceUnclear,
    /// The session was started for an application's window and the host did not answer
    /// `app-window`: nothing of its desktop was shown.
    AppWindowUnavailable,
}

/// Why a session that was running is over.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedReason {
    /// [`ViewerSession::close`] was called.
    Closed,
    /// The host disconnected.
    HostEnded,
    /// The host said it is stopping.
    HostStopped,
    /// The host said this device's access was removed.
    AccessRemoved,
    /// The host said it could not confirm this device's access. Nothing was taken away.
    AccessUnverified,
    /// The host said it turned LAN hosting off. The pairing with it is kept. Only a session
    /// that joined over LAN ends so.
    LanHostingOff,
    /// The signaling connection closed without a reason. A session that joins its host
    /// itself first joins it again, and ends so once the saved reconnect limit passed.
    SignalingLost,
}

/// How the tunnel to the host runs, whichever address media uses. For display and for a
/// later automatic quality mode; it decides nothing about trust.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscalePath {
    Direct,
    Relayed,
    PeerRelay,
}

/// The session's numbers, sampled by the core. A value that can be unknown is an `Option`.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SessionStats {
    /// The codec of the attempt that runs, which the host chose (docs/direct.md §3.4).
    pub codec: Option<VideoCodec>,
    /// Smoothed round-trip time.
    pub rtt_us: Option<u32>,
    pub rtt_min_us: Option<u32>,
    /// Bits per second received over the sampling interval.
    pub bitrate_received_bps: Option<u64>,
    pub frames_received_per_second: Option<f64>,
    pub frames_presented_per_second: Option<f64>,
    pub receive_to_decode_us: Option<u32>,
    pub receive_to_present_us: Option<u32>,
    pub loss_events: u64,
    pub frames_recovered: u64,
    pub frames_dropped: u64,
    pub encoded_width: Option<u32>,
    pub encoded_height: Option<u32>,
    pub datagram_size: Option<u32>,
    pub selected_path: Option<PathClass>,
    pub tailscale_path: Option<TailscalePath>,
    /// The six below are absent until the host reports its side.
    pub loss_fraction: Option<f64>,
    pub frames_decoded_not_presented: Option<u64>,
    pub host_target_bitrate_bps: Option<u64>,
    pub host_capture_rate: Option<f64>,
    pub host_capture_width: Option<u32>,
    pub host_capture_height: Option<u32>,
    /// The newest QUALITY_STATE's frame-rate cap and quantiser ceiling.
    pub host_fps_cap: Option<u32>,
    pub host_max_qp: Option<u32>,
    /// The median, over the interval, of presented time minus capture time on the viewer
    /// clock, and the bound on that clock's error.
    pub picture_delay_us: Option<u32>,
    pub picture_delay_clock_error_us: Option<u32>,
    /// The newest QUALITY_STATE's condition, and its last change with the reason and its
    /// age at the time of the sample.
    pub quality_condition: Option<QualityCondition>,
    pub quality_last_change: Option<QualityChange>,
    pub quality_last_reason: Option<QualityReason>,
    pub quality_last_change_age_ms: Option<u32>,
    /// AUDIO packets received, lost, repaired by the next packet's redundant frame, and arrived
    /// after their place was played (sequence accounting). All the audio numbers are absent
    /// in a session without sound. Packets are counted, and their bitrate taken, as the
    /// endpoint received them, with or without a started output; the rest are the buffer's,
    /// summed over the session's buffers.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_packets_received: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_packets_lost: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_packets_recovered: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_packets_late: Option<u64>,
    /// The buffer's concealed time, underruns and 5 ms slips.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_concealed_ms: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_underruns: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_slips: Option<u64>,
    /// The buffer's target and current delay.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_target_delay_us: Option<u32>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_current_delay_us: Option<u32>,
    /// Capture to playout: the device's output time against the frame's capture time on the
    /// viewer clock, and the bound on that clock's error.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_capture_to_playout_us: Option<u32>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_capture_to_playout_clock_error_us: Option<u32>,
    /// Capture to playout minus the picture's capture to present: positive while sound
    /// trails the picture. Both are stamped on the host clock, so the offset's error cancels.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_video_offset_us: Option<i32>,
    /// Bits per second of AUDIO received over the sampling interval.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_bitrate_received_bps: Option<u64>,
    /// The operating point of the newest packet.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub audio_point: Option<SoundPoint>,
    /// Viewer-to-host microphone packets sent, dropped, send bitrate, and AEC status.
    /// Absent in sessions that did not settle `microphone`.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub mic_packets_sent: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub mic_packets_dropped: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub mic_bitrate_sent_bps: Option<u64>,
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub mic_aec_active: Option<bool>,
}

/// Why [`ViewerSession::start`] made no session.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartError {
    /// The target names no device or address, or the application
    /// ([`StartOptions::app`]) is no bundle identifier.
    InvalidTarget,
    /// The session's runtime could not be started.
    Runtime,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for StartError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidTarget => "the target names no device or address",
            Self::Runtime => "the session's runtime could not be started",
        })
    }
}

/// What a join that failed as [`FailReason::Unreachable`] found at the host's end
/// ([`ViewerSession::unanswered`]). Rust only: the bindings do not carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswered {
    /// The connection was refused or failed, nothing answered it within its own deadline, or
    /// it was closed before the host answered (`rdx_session::Error::{Io, ConnectionTimeout,
    /// Closed}`).
    Nothing,
    /// The connection was made and the host's answer did not arrive within the join's
    /// deadline (`rdx_session::Error::HandshakeTimeout`).
    Slow,
}

/// What clearing the key a Tailscale host was refused by came to
/// ([`ViewerSession::forget_host_key`]).
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyForgetting {
    /// No key this computer saved stands in the way any more: it was cleared now, none was
    /// saved, or keys that could not be read were all cleared, which `told` says as
    /// `rdx devices forget-key` does, in place of the card's sentence. A join made now saves
    /// the key the host signs with, so the shell offers Try Again
    /// ([`forgetting_card_actions`](super::forgetting_card_actions)) and starts none itself.
    Cleared { told: String },
    /// Nothing was cleared, and `told` says why, in place of the card's sentence.
    NotCleared { told: String },
}

/// The platform a host runs on, as the host itself reported it. It decides which keys the
/// modifier swap trades and which keys Send Keys lists, and nothing about trust.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    Macos,
    Windows,
    Linux,
}

/// One session with a host, from the first connection to its end. Dropping the last
/// reference without [`Self::close`] still stops the session, closes its sockets and
/// zeroizes its keys.
///
/// Every method may be called from any thread and returns at once: none waits for the
/// network, the host or the session's own thread.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct ViewerSession {
    pub(super) shared: Arc<Shared>,
    /// The latency probe's thread and the audio probe's, when armed: dropping the session
    /// waits for them.
    #[cfg(feature = "development")]
    probes: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
}

/// How long dropping a session of a `development` build waits for its probe's `done`
/// record and its journals' closing records to be written.
#[cfg(feature = "development")]
const OBSERVATION_CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// What a binding carries. An exported block is read whole by the generator, so it holds
/// nothing a generator cannot read: the helpers stand in the block after it, and the calls
/// only a `development` build has in `development.rs`.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Starts joining `target` and returns at once; what follows arrives through `events`,
    /// the first of it possibly before this returns. A Tailscale target is joined by asking
    /// the local Tailscale that `rdx_session::find_local_tailscale` finds.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn start(
        target: Target,
        options: StartOptions,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
    ) -> Result<Arc<ViewerSession>, StartError> {
        Self::started(
            target,
            options,
            services,
            events,
            Asking::Found,
            Loopback::REFUSED,
        )
    }

    /// Ends the session at whatever stage it is in, joining included. Explicit and
    /// idempotent, because a garbage-collected holder releases its reference at no known
    /// time. [`Self::state`] is `Ended { reason: Closed }` from this call on, unless the
    /// session was over already; the event follows from the session's own thread.
    pub fn close(&self) {
        self.guarded((), Shared::close);
    }

    pub fn state(&self) -> SessionState {
        let failed = SessionState::Failed {
            reason: FailReason::Internal,
        };
        self.guarded(failed, Shared::state)
    }

    /// What the person is told of the state [`Self::state`] gives: why an attempt ended
    /// and another is due, why the session failed, why it is over. None for a state there
    /// is nothing to say of. A sentence names no device, address or key, but for those of a
    /// Tailscale host refused by a saved key ([`FailReason::HostKeyMismatch`] and the two
    /// after it), which are `rdx join`'s and name the device and its addresses as the join was
    /// given them, and the command that clears the key.
    ///
    /// The sentence of [`FailReason::TailscaleRefused`] names no local path on this computer,
    /// so no account name or directory layout appears in what is shown.
    pub fn told(&self) -> Option<String> {
        self.guarded(None, Shared::told)
    }

    /// Clears the key this computer saved for the Tailscale host this session failed at
    /// ([`FailReason::HostKeyMismatch`]), or every saved key where they could not be read
    /// ([`FailReason::HostKeysUnreadable`]), as `rdx devices forget-key` does, for the node
    /// the join reached, whichever program saved it. It lets nobody in anywhere: the next
    /// signed answer from that host saves the key it signs with. A session that failed for
    /// anything else clears nothing, and a run that `RDX_STATE_DIR` isolates clears no key.
    /// What it came to is said in place of the card's sentence, and Try Again follows it
    /// ([`forgetting_card_actions`](super::forgetting_card_actions)): joining the host again,
    /// which saves the key that answers, is a step of its own.
    ///
    /// Unlike the other calls this reads and saves a small file, and waits while another
    /// change of it ends, in this process (a join saving a key, up to that join's deadline) or
    /// another (for 10 s at most): a shell calls it off the thread that draws.
    pub fn forget_host_key(&self) -> HostKeyForgetting {
        let failed = HostKeyForgetting::NotCleared {
            told: crate::told::failed(FailReason::Internal, false).unwrap_or_default(),
        };
        self.guarded(failed, |shared| {
            let (state, refused) = shared.refused_by_key();
            crate::connect::forget_refused_key(state, refused.as_ref())
        })
    }

    /// While the session is `Connecting` and its join failed and is being made again: what
    /// the last join failed with, which is [`FailReason::Unreachable`] or
    /// [`FailReason::TailscaleUnavailable`], since only a join the network failed is made
    /// again. None in every other state, before a join failed and once the host answered.
    /// A join follows the failure before it by 150, 300, 600, 1200 and 2400 ms and then by
    /// 4 s, and the session fails with this reason once no join can start within 30 s of
    /// its start.
    pub fn retrying(&self) -> Option<FailReason> {
        self.guarded(None, Shared::retrying)
    }

    /// The numbers as they were last sampled, four times a second. [`SessionEvents::on_stats`]
    /// gives the same once a second.
    pub fn stats(&self) -> SessionStats {
        self.guarded(SessionStats::default(), Shared::stats)
    }

    /// The class of the address media uses now. None while no attempt is validated.
    pub fn selected_path(&self) -> Option<PathClass> {
        self.guarded(None, Shared::selected_path)
    }

    /// None while it is unknown, and when the host is not a tailnet device.
    pub fn tailscale_path(&self) -> Option<TailscalePath> {
        self.guarded(None, Shared::tailscale_path)
    }

    /// The host's long-term key as its 44-byte SPKI, when the host sent one and its
    /// signature verified. Exposed for a later pinning feature; nothing decides by it.
    pub fn host_key(&self) -> Option<Vec<u8>> {
        self.guarded(None, Shared::host_key)
    }

    /// A key by its HID usage. Input is sent only while presenting with a grant held, and
    /// is dropped otherwise, never queued for later. A press of a key that is already down
    /// is sent as a repeat. The key goes the way of [`Self::platform_key`] from its usage
    /// on: the swap applies to it and the release chord is read from it.
    pub fn key(&self, usage: u16, transition: KeyTransition) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.key(usage, transition, false, now, send));
        });
    }

    /// The pointer, in the wire's coordinates: 0 to 65535 across the displayed image.
    /// Moves leave no faster than one per 16 ms, the newest position winning.
    pub fn pointer(&self, x: u16, y: u16) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.pointer(Point { x, y }, now, send));
        });
    }

    pub fn button(&self, button: Button, down: bool, x: u16, y: u16) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.button(button, down, Point { x, y }, now, send));
        });
    }

    /// Wheel steps. They are summed and adaptively coalesced to preserve exact scroll deltas
    /// without saturating high-RTT links.
    pub fn wheel(&self, x: u16, y: u16, dx: i16, dy: i16) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.wheel(Point { x, y }, dx, dy, now, send));
        });
    }

    /// Whether the view holds the keyboard focus. Losing it releases what is held.
    pub fn focus(&self, held: bool) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.focus(held, now, send));
        });
    }

    /// The view's size in device pixels, for the host to capture at; 0 by 0 asks for the
    /// display's native size. It is sent once it stood for 250 ms, at most four times a
    /// second, and only to a host that granted `viewport`. A size outside 1 to 16384 on
    /// either edge is ignored.
    pub fn viewport(&self, width: u16, height: u16) {
        self.guarded((), |shared| {
            shared
                .viewport()
                .request(width, height, crate::clock::now());
            shared.wake.notify_one();
        });
    }

    /// Tells the session that the device's network path changed (such as a Wi-Fi to cellular
    /// handoff), waking path evaluation, metered quality limits, and any pending rejoin timer
    /// immediately instead of waiting for the next polling interval.
    pub fn network_changed(&self) {
        self.guarded((), Shared::note_network_changed);
    }

    /// A key by the platform's own code, so that the layout does not matter: on macOS the
    /// virtual key code of the event (`kVK_*`); on Windows the scan code in the low 16 bits
    /// with bit 16 (`0x10000`) set for an extended key, the `E0` prefix of raw input; on
    /// Linux, and on every other target that is neither Apple's nor Windows, the evdev code
    /// (`KEY_*`): what Wayland's `wl_keyboard.key` and Android's `KeyEvent.getScanCode()`
    /// give, and an X11 or XKB keycode less 8. A code that is no key the wire carries is dropped. A
    /// shell that has the HID usage itself, as iOS does, calls [`Self::key`].
    ///
    /// Report every key while the view has the keyboard, whether or not input is being
    /// sent: the release chord (Control, Alt, Shift and Escape) is read from them, and gives
    /// input up as [`Self::focus`] with false does. Report a key the platform repeats as
    /// `Repeat`; a `Down` of a key that is down is taken for one. `alt_graph` is the
    /// platform's word that the event belongs to AltGr: on Windows, where AltGr arrives as a
    /// left Control and then the right Alt, set it on that right Alt, and a Control ahead of
    /// it does not reach a Mac as Command.
    pub fn platform_key(&self, code: u32, transition: KeyTransition, alt_graph: bool) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| {
                lane.platform_key(code, transition, alt_graph, now, send);
            });
        });
    }

    /// Whether Control and Command trade places, where the session offers it
    /// ([`Self::is_modifier_swap_offered`]). It is off until this is called with true, so
    /// every modifier reaches the host as the key it is, and the choice is the shell's to
    /// keep. A key that is down keeps the usage it went down
    /// as, so the swap may change at any time.
    pub fn set_modifier_swap(&self, is_on: bool) {
        self.guarded((), |shared| {
            shared.input_setting(|lane| lane.set_swap(is_on));
        });
    }

    /// Whether the session offers the swap: exactly one side is a Mac. A viewer that is no
    /// Mac takes a host that reported no platform for one. Until the host answered this is
    /// what holds for a host that reported nothing.
    pub fn is_modifier_swap_offered(&self) -> bool {
        self.guarded(false, |shared| {
            shared.input_setting(|lane| lane.is_swap_offered())
        })
    }

    /// The feature names the host answered at admission, in its order: `input`, `viewport`,
    /// `cursor` and `clipboard`, each only where the host honours it. Empty until the host
    /// answered, so an empty list does not say that the session has no input:
    /// [`SessionEvents::on_input`] says `ViewOnly` once that is known.
    pub fn features(&self) -> Vec<String> {
        self.guarded(Vec::new(), Shared::features)
    }

    /// The host's platform, when the host reported one. None until the host answered.
    pub fn host_platform(&self) -> Option<HostPlatform> {
        self.guarded(None, Shared::host_platform)
    }

    /// Whether the host is the computer this viewer runs on, for the pill's hint of a
    /// session without input (`pill_hint_for`). Only Tailscale can say so, of a session it let
    /// in; false until the host answered and for every session a pairing let in.
    pub fn is_this_device(&self) -> bool {
        self.guarded(false, Shared::is_this_device)
    }

    /// The modifiers of this session's own shortcuts, as the viewer's settings said when it
    /// started: the release chord is Escape with them ([`pill_hint_for`](super::pill_hint_for)
    /// names it), and a shell's own chords (pin, fullscreen, displays) use the same ones.
    pub fn shortcut_keys(&self) -> ShortcutKeys {
        self.guarded(ShortcutKeys::default(), |shared| {
            shared.input_setting(|lane| lane.shortcut_keys())
        })
    }

    /// What Copy Diagnostics copies: the build, what admission settled, the session's
    /// numbers and its states with their times. No name, address or node id, and of the
    /// clipboard only an action's direction, size and result.
    pub fn diagnostics(&self) -> String {
        self.guarded(String::new(), Shared::diagnostics)
    }

    /// The session as the number `rdx_viewer_session_attach_frame_sink` takes for its
    /// session, since a generated object gives out no pointer. The number holds a reference
    /// of its own (`frame_sink::retain_session`) and is given back once.
    ///
    /// Release it with `rdx_viewer_session_release_presenter_port` after detaching the sink.
    pub fn presenter_port(self: Arc<Self>) -> u64 {
        crate::frame_sink::retain_session(&self) as usize as u64
    }
}

/// The input lease a session holds, as [`ViewerSession::input_lease`] gives it. Outside the
/// bindings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputLease {
    /// The host's lease: a host that ended a lease and began another names a new epoch.
    pub epoch: u64,
    /// The newest grant of that lease: it rises with each renewal the host sends.
    pub token: u64,
}

/// What the bindings do not carry.
impl ViewerSession {
    /// Escape with the release chord stays a key for the rest of the session, whichever
    /// shortcut keys it has: Escape reaches the host and input is not given up. For a
    /// shell with no local desktop to give the keyboard back to (a phone, which never
    /// calls [`Self::focus`]). It changes nothing else of input.
    pub fn keep_input(&self) {
        self.guarded((), |shared| {
            shared.input_setting(|lane| lane.suppress_release_chord());
        });
    }

    /// The input lease this session holds now: the host's epoch and the token of its newest
    /// grant, None while no lease is held (no input yet, view only, input given up or paused,
    /// or the attempt ended). Within an epoch the token rises with each renewal the host
    /// sends, about four times a second; a new epoch means the host ended the lease and began
    /// another, and dropped what was held under the old one. For a caller that confirms its
    /// input reached a host still taking it, such as an agent: a renewal of the same epoch
    /// after the input was sent says the host went on granting. It sends nothing.
    pub fn input_lease(&self) -> Option<InputLease> {
        self.guarded(None, |shared| shared.input_lease())
    }

    /// A key by the HID usage it is to be on the host, as [`Self::key`] but past the swap
    /// ([`Self::set_modifier_swap`]): Command is the host's Command whatever this viewer
    /// runs on. For input that names the host's keys, such as an agent's, while the person
    /// keeps the swap they chose for their own typing in the same session.
    pub fn unswapped_key(&self, usage: u16, transition: KeyTransition) {
        self.guarded((), |shared| {
            shared.input(|lane, now, send| lane.unswapped_key(usage, transition, now, send));
        });
    }

    /// While [`Self::retrying`] is [`FailReason::Unreachable`], and once the session failed
    /// with it: what the joins that failed so found at the host's end, [`Unanswered::Slow`]
    /// once any of them did since the host last admitted the session. None otherwise, also
    /// once the host admitted the session, and where the limit passed under the first join.
    pub fn unanswered(&self) -> Option<Unanswered> {
        self.guarded(None, Shared::unanswered)
    }

    /// Starts joining the host that `target` names over Tailscale, as [`Self::start`] does,
    /// for a viewer with no local Tailscale to ask (a phone). The core dials only the
    /// target's route, from this device's address on one of its up tunnels
    /// ([`PlatformServices::local_interfaces`]), and makes a session only of an acceptance
    /// that carries the pinned key with its signature over this very request and this
    /// device's own address. It saves nothing, and admits nobody: the host lets this device
    /// in by its own access rule alone. A key that is no Ed25519 key is
    /// [`StartError::InvalidTarget`].
    pub fn start_pinned(
        target: TailscalePinned,
        options: StartOptions,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        joins: Arc<dyn PinnedJoinEvents>,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let Some(joining) = Joining::pinned(target, joins) else {
            return Err(StartError::InvalidTarget);
        };
        // A pinned join asks no Tailscale.
        let origin = Origin::Join {
            joining,
            asking: Asking::Found,
        };
        let extras = super::StartExtras::default();
        Self::spawned(
            origin,
            options,
            extras,
            None,
            services,
            events,
            Loopback::REFUSED,
        )
    }

    /// Starts joining `target` with signaling rejoins enabled for `reconnect_for_secs` even
    /// when [`PlatformServices::settings_root`] is `None` (so shells such as iOS can recover
    /// from transient signaling drops without enabling desktop clipboard sync). Rust only.
    pub fn start_with_reconnect(
        target: Target,
        options: StartOptions,
        reconnect_for_secs: u32,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let joining = Joining::of(target).ok_or(StartError::InvalidTarget)?;
        let origin = Origin::Join {
            joining,
            asking: Asking::Found,
        };
        let extras = super::StartExtras::default();
        Self::spawned(
            origin,
            options,
            extras,
            Some(reconnect_for_secs),
            services,
            events,
            Loopback::REFUSED,
        )
    }

    /// Starts joining a pinned Tailscale `target` with signaling rejoins enabled for
    /// `reconnect_for_secs` even when [`PlatformServices::settings_root`] is `None`. Rust only.
    pub fn start_pinned_with_reconnect(
        target: TailscalePinned,
        options: StartOptions,
        reconnect_for_secs: u32,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        joins: Arc<dyn PinnedJoinEvents>,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let Some(joining) = Joining::pinned(target, joins) else {
            return Err(StartError::InvalidTarget);
        };
        let origin = Origin::Join {
            joining,
            asking: Asking::Found,
        };
        let extras = super::StartExtras::default();
        Self::spawned(
            origin,
            options,
            extras,
            Some(reconnect_for_secs),
            services,
            events,
            Loopback::REFUSED,
        )
    }

    /// Starts joining `target`, as [`Self::start`] does, with what a Rust caller asks for
    /// beyond the options the bindings carry ([`StartExtras`](super::StartExtras)): stills for
    /// the headless agent. Not in the bindings.
    pub fn start_with_extras(
        target: Target,
        options: StartOptions,
        extras: super::StartExtras,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let joining = Joining::of(target).ok_or(StartError::InvalidTarget)?;
        let origin = Origin::Join {
            joining,
            asking: Asking::Found,
        };
        Self::spawned(
            origin,
            options,
            extras,
            None,
            services,
            events,
            Loopback::REFUSED,
        )
    }

    /// What every way of starting comes to. Only the crate's own tests have an
    /// `allows_loopback` that allows: see [`Loopback`].
    pub(crate) fn started(
        target: Target,
        options: StartOptions,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        asking: Asking,
        allows_loopback: Loopback,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let extras = super::StartExtras::default();
        let started = (asking, allows_loopback);
        Self::started_with(target, options, extras, services, events, started)
    }

    /// [`Self::started`] with `extras`.
    pub(crate) fn started_with(
        target: Target,
        options: StartOptions,
        extras: super::StartExtras,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        (asking, allows_loopback): (Asking, Loopback),
    ) -> Result<Arc<ViewerSession>, StartError> {
        let Some(joining) = Joining::of(target) else {
            return Err(StartError::InvalidTarget);
        };
        let origin = Origin::Join { joining, asking };
        Self::spawned(
            origin,
            options,
            extras,
            None,
            services,
            events,
            allows_loopback,
        )
    }

    /// A session over signaling a host already admitted (`crate::start_admitted`).
    pub(crate) fn adopted(
        session: rdx_session::Session,
        options: StartOptions,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        allows_loopback: Loopback,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let origin = Origin::Admitted(Box::new(session));
        let extras = super::StartExtras::default();
        Self::spawned(
            origin,
            options,
            extras,
            None,
            services,
            events,
            allows_loopback,
        )
    }

    fn spawned(
        origin: Origin,
        options: StartOptions,
        extras: super::StartExtras,
        reconnect_override: Option<u32>,
        services: Arc<dyn PlatformServices>,
        events: Arc<dyn SessionEvents>,
        allows_loopback: Loopback,
    ) -> Result<Arc<ViewerSession>, StartError> {
        let is_named = options
            .app
            .as_deref()
            .map(rdx_input::app_window::is_bundle_identifier);
        if is_named == Some(false) {
            return Err(StartError::InvalidTarget);
        }
        // Settings outside the wire's ranges are no flags: the session starts as without.
        let options = StartOptions {
            quality: options.quality.filter(super::quality::is_in_range),
            ..options
        };
        let started = catch_unwind(AssertUnwindSafe(|| {
            let log = Log::new(services.log_sink());
            #[cfg(feature = "development")]
            let dev = crate::observe::Dev::arm(services.as_ref(), &options);
            let shared = Arc::new(Shared::new(
                events,
                log,
                #[cfg(feature = "development")]
                dev,
            ));
            shared.quality_options(options.quality, options.forget_quality);
            shared.with_app_window(|cell| cell.app.clone_from(&options.app));
            // The saved choices this session goes by from its start, before any key or sound
            // reaches it: a change made elsewhere applies to the next session.
            let saved = saved_settings(services.as_ref());
            // A shell that keeps no settings has no toggle to turn sync on with unless it passes
            // an explicit initial mode in `StartOptions::clipboard_sync_mode`.
            let clipboard_sync_mode = options.clipboard_sync_mode.unwrap_or_else(|| {
                if saved.as_ref().is_some_and(|saved| saved.clipboard_sync) {
                    super::ClipboardSyncMode::Bidirectional
                } else {
                    super::ClipboardSyncMode::Off
                }
            });
            let saved = saved.unwrap_or_default();
            // Every joined session (including shells without a settings folder, such as iOS)
            // rejoins after a lost connection using an explicit override or the saved/default
            // reconnect limit.
            let reconnect = crate::retry::Reconnect::from_secs(
                reconnect_override.unwrap_or(saved.reconnect_for_secs),
            );
            shared.input_setting(|lane| {
                lane.set_shortcut_keys(saved.shortcut_keys);
                lane.set_clipboard_sync_mode(clipboard_sync_mode);
            });
            shared
                .mic
                .set_noise_suppression(saved.mic_noise_suppression);
            let config = Config {
                origin,
                options,
                extras,
                services,
                allows_loopback,
                audio_target: crate::audio::playout_target(saved.audio_delay),
                reconnect,
            };
            run::spawn(shared.clone(), config)?;
            #[cfg(feature = "development")]
            let latency = shared
                .dev
                .take_probe()
                .and_then(|armed| crate::probe::spawn(shared.clone(), armed));
            #[cfg(feature = "development")]
            let audio = shared
                .dev
                .take_audio_probe()
                .and_then(|armed| crate::probe::audio::spawn(shared.clone(), armed));
            Ok(Arc::new(ViewerSession {
                shared,
                #[cfg(feature = "development")]
                probes: std::sync::Mutex::new(latency.into_iter().chain(audio).collect()),
            }))
        }));
        started.unwrap_or(Err(StartError::Runtime))
    }

    /// Runs a call of the facade. A panic of the core never reaches the shell: the session
    /// then fails as `Internal`, and the call gives `otherwise`.
    pub(super) fn guarded<T>(&self, otherwise: T, call: impl FnOnce(&Shared) -> T) -> T {
        catch_unwind(AssertUnwindSafe(|| call(&self.shared))).unwrap_or_else(|_| {
            let _ = catch_unwind(AssertUnwindSafe(|| self.shared.failed_internally()));
            otherwise
        })
    }

    /// Where the C frame interface attaches a presenter.
    pub(crate) fn frame_path(&self) -> &Arc<FramePath> {
        &self.shared.frames
    }

    /// What the C audio output interface renders from.
    pub(crate) fn sound(&self) -> &crate::audio::Sound {
        &self.shared.sound
    }

    /// What the C audio input interface pushes into.
    pub(crate) fn mic(&self) -> &crate::mic::Mic {
        &self.shared.mic
    }
}

/// The viewer's settings in the shell's settings folder; None for a shell that keeps none
/// (`PlatformServices::settings_root`).
fn saved_settings(
    services: &dyn PlatformServices,
) -> Option<rdx_devices::settings::ViewerSettings> {
    let root = services.settings_root()?;
    Some(rdx_devices::settings::load(std::path::Path::new(&root)))
}

/// In a `development` build, dropping the last reference also waits, for at most three
/// seconds, until the probe wrote its `done` record and the journals their closing records:
/// a shell that exits right after it let go of the session loses none of them. A release
/// build waits for nothing.
impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.close();
        #[cfg(feature = "development")]
        self.finish_observation();
    }
}

#[cfg(feature = "development")]
impl ViewerSession {
    fn finish_observation(&self) {
        let until = std::time::Instant::now() + OBSERVATION_CLOSE_WAIT;
        let probes = std::mem::take(&mut *crate::journal::locked(&self.probes));
        // A panic here is no reason to keep the process from leaving.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            for probe in probes {
                // A probe ends on seeing the session closed; it holds a journal of its own.
                while !probe.is_finished() && std::time::Instant::now() < until {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                if probe.is_finished() {
                    let _ = probe.join();
                }
            }
            self.shared.finish_observation(until);
        }));
    }
}
