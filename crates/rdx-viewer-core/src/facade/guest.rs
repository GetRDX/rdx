//! A guest link opened in the app, as the browser's page opens one: the link read, the person
//! asked first where it goes anywhere but this build's own relay or this computer, the guest's
//! side of the splice dialled, the handshake, and the host's pictures shown with the pointer
//! sent back while the host lets this guest use it.
//!
//! This is no way into anything here: holding the link is what lets the guest in, at the host,
//! whose `judge` admits it. The core judges nobody.
//!
//! What crosses: where the link goes (its host and port), the session's states, and pictures,
//! decoded here from the host's JPEG into BGRA. The link's secret never crosses back, and no
//! state, error or log line holds it. The string the link comes in is wiped as soon as it is
//! read; a copy the shell kept is the shell's to wipe.
//!
//! A picture is the JPEG path, which every host sends and every shell shows. A shell whose
//! presenter decodes H.264 or HEVC attaches it to [`GuestSession::presenter_port`], and the
//! host's video frames go to it through the C frame interface, as a session's Direct frames do
//! (`include/rdx_frame_sink.h`), beside this path and not through it. A shell that plays sound
//! says so ([`GuestSession::listen`]), and the host's sound goes to its output through the C
//! audio output interface (`include/rdx_audio_output.h`), as a session's sound does.

use crate::facade::{
    AudioOutputState, AudioState, MicEvents, MicInputError, MicMode, MicUiState, QualityError,
    QualitySettings, QualityStatus,
};
use crate::guest;
use rdx_guest::GuestUrl;
use rdx_words::{app, guest as words};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use zeroize::Zeroize;

/// What a link is, read before it is opened: where it goes, and whether the person is asked
/// first and in which words. Nothing in it is secret.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLinkCheck {
    /// Where the link goes: its host, and its port when the link names one.
    pub host: String,
    /// Whether the shell asks `question` before [`GuestSession::open`]: true unless the link
    /// goes over TLS to this build's own relay (`rdx_protocol::guest::built_in_relay`: on the
    /// development channel `relay.getrdx.io` or the staging relay it was compiled with, on the
    /// release channel the relay it was compiled with, if any) or to this computer at a
    /// loopback IP address.
    pub needs_confirmation: bool,
    /// "Connect to <host>?"
    pub question: String,
    /// The question's button that opens the link.
    pub connect_title: String,
    /// The question's button that opens nothing.
    pub cancel_title: String,
}

/// Why no session was begun. Nothing was sent anywhere, and no event follows.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GuestError {
    /// The text is not a guest link: `https://<host>/g/<id>#<secret>` (`http://` only to a
    /// loopback IP address) or `rdx://guest/<host>/g/<id>#<secret>`, with nothing else in it.
    NotAGuestLink,
    /// The session's threads could not be made.
    Unavailable,
    /// An error of the core itself, a caught panic included.
    Internal,
}

/// A binding gives an error to the other language with its text. A person is shown
/// [`guest_error_sentence`] instead.
impl fmt::Display for GuestError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::NotAGuestLink => "not a guest link",
            Self::Unavailable => "the guest session could not be started",
            Self::Internal => "internal error",
        })
    }
}

impl std::error::Error for GuestError {}

/// How a guest session ended.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestEnd {
    /// The host refused the link (unknown, expired, turned off or a wrong secret, which read
    /// alike), or the handshake failed. A session never let in whose hello went unanswered for
    /// the whole wait ends so too: a link that is over leaves its guest waiting with no host to
    /// answer. So does the relay closing the guest as refused by billing (close code 4003),
    /// before or after the host let it in.
    Refused,
    /// Another guest holds the host's screen.
    Busy,
    /// The host's screen can no longer be captured.
    Unavailable,
    /// The splice could not be reached: no connection, a certificate the system does not
    /// trust, or no WebSocket there, or a connection was lost before the host let this guest
    /// in, and its tries ran out.
    Unreachable,
    /// The connection closed after the host let this guest in: the link was turned off or
    /// ended, or the host went away.
    Closed,
    /// The host sent something that does not open or does not read: a damaged frame, or a
    /// picture that is not the size its frame says.
    Damaged,
    /// [`GuestSession::disconnect`] ended it.
    Disconnected,
    /// An error of the core itself.
    Internal,
}

/// Where a guest session stands. `Reconnecting` retires the previous attempt's media ports;
/// the following `Connecting` exposes new ports on the same session. `Ended` comes once, last.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestState {
    /// Dialling the splice, and the handshake.
    Connecting,
    /// A connection was lost: an admitted one, or a first one before the host answered. Input
    /// is disabled and the old presenter and audio ports must be stopped, detached and
    /// released. The next `Connecting` has fresh ports.
    Reconnecting,
    /// The host let this guest in, and its first picture is awaited. `input` says whether the
    /// host takes this guest's pointer: [`GuestSession::pointer`] sends nothing when it does
    /// not.
    Connected { input: bool },
    /// The first picture was given ([`GuestEvents::on_guest_picture`]), or the presenter
    /// presented the first video frame.
    Showing,
    /// The session is over, and `sentence` is what the shell says of it.
    Ended { end: GuestEnd, sentence: String },
}

/// Where a guest session's media flows right now.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GuestRoute {
    /// Through the relay WebSocket stream.
    #[default]
    Relayed,
    /// Both sides agreed and direct UDP hole punching or datagram setup is under way.
    ConnectingDirect,
    /// Video and audio are flowing directly peer-to-peer over encrypted UDP datagrams.
    Direct,
}

/// Detailed transport path a guest session is actively using for media.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GuestPath {
    #[default]
    RelayedTcp,
    WebTransport,
    DirectP2pLan,
    DirectP2pWan,
}

/// Where bilateral Direct P2P stands for a guest session.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestP2pStatus {
    /// The connected host did not advertise Direct P2P support.
    UnsupportedByHost,
    /// Neither side has enabled Direct P2P.
    Off,
    /// This viewer enabled Direct P2P and waits for the host's first consent status.
    WaitingForHost,
    /// This viewer enabled Direct P2P and the host explicitly reported Direct P2P is off.
    HostOff,
    /// The host allows Direct P2P and waits for this viewer to allow it.
    WaitingForGuest,
    /// Both sides agreed and direct UDP setup is under way.
    Connecting,
    /// Media is flowing directly peer-to-peer over UDP datagrams.
    Direct,
    /// Both sides agreed, but direct UDP could not be established or fell back to Relayed.
    Unavailable,
}

/// Privacy-safe live telemetry snapshot for a guest session.
/// Carries only finite metrics and static allowlisted enum names — never IP addresses, ports,
/// URLs, host IDs, emails, or tokens.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GuestStats {
    pub path: GuestPath,
    pub route: GuestRoute,
    pub rtt_ms: Option<u32>,
    pub min_rtt_ms: Option<u32>,
    pub jitter_ms: Option<u32>,
    pub fps: Option<f64>,
    pub bitrate_mbps: Option<f64>,
    pub decode_ms: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codec: Option<String>,
    pub host_target_kbps: Option<u32>,
    pub host_target_fps: Option<u32>,
    pub host_bottleneck: Option<String>,
    pub host_last_cut_reason: Option<String>,
    pub loss_events: u32,
    pub frames_recovered: u32,
    pub recovers_sent: u32,
    pub shards_received: u32,
    pub shards_expected: u32,
    pub reorder_grace_ms: Option<u32>,
}

/// One picture of the host's screen: `width` by `height` pixels of BGRA, four bytes a pixel,
/// rows from the top with no padding, every alpha 255. The size is the picture's own, which
/// the host fits to 1920 on its long edge; the pointer is given in its pixels.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct GuestPicture {
    pub width: u16,
    pub height: u16,
    pub bgra: Vec<u8>,
}

/// The size, never the pixels.
impl fmt::Debug for GuestPicture {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "GuestPicture({}x{})", self.width, self.height)
    }
}

/// Where a guest session reports, written once for the two shapes it takes: with `on_guest_p2p`
/// and its default body for Rust shells, and under `bindings` without default bodies (UniFFI).
macro_rules! guest_events {
    ($(#[$attribute:meta])* { $($extra:tt)* }) => {
        /// Where a guest session reports. Called on the session's own threads, never on one the
        /// shell may assume is its UI thread, one call at a time; an implementation hands off and
        /// returns. No lock of the core is held while one is given, so an implementation may call
        /// the session back from inside it.
        $(#[$attribute])*
        pub trait GuestEvents: Send + Sync {
            fn on_guest_state(&self, state: GuestState);
            /// The newest picture. Pictures are never queued for the shell: one that arrives while
            /// the shell is still given the last is kept in place of any older one waiting, so a
            /// slow shell is given the newest picture next and skips the rest. None is given after
            /// `Ended`.
            fn on_guest_picture(&self, picture: GuestPicture);
            fn on_guest_quality(&self, status: QualityStatus);
            $($extra)*
        }
    };
}

#[cfg(feature = "bindings")]
guest_events!(
    #[uniffi::export(foreign)]
    {}
);
#[cfg(not(feature = "bindings"))]
guest_events!({
    /// Called whenever Direct P2P route, status, or host support changes. The default does nothing.
    fn on_guest_p2p(&self, route: GuestRoute, status: GuestP2pStatus, host_supported: bool) {
        let _ = (route, status, host_supported);
    }
});

/// Gives the shell a Direct P2P state transition, where the trait has the callback.
pub(crate) fn give_guest_p2p(
    events: &dyn GuestEvents,
    route: GuestRoute,
    status: GuestP2pStatus,
    host_supported: bool,
) {
    #[cfg(not(feature = "bindings"))]
    let _ = catch_unwind(AssertUnwindSafe(|| {
        events.on_guest_p2p(route, status, host_supported)
    }));
    #[cfg(feature = "bindings")]
    let _ = (events, route, status, host_supported);
}

/// Where a guest session's sound reports, once the shell asked for it
/// ([`GuestSession::listen`]). Called as [`GuestEvents`] is.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait GuestSoundEvents: Send + Sync {
    fn on_guest_sound(&self, state: AudioState);
}

/// Reads `link` without opening it, for the shell to ask the person first where
/// `needs_confirmation` says so. The string is wiped once read.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn check_guest_link(mut link: String) -> Result<GuestLinkCheck, GuestError> {
    let checked = AssertUnwindSafe(|| {
        let url = GuestUrl::parse(&link);
        link.zeroize();
        let url = url.map_err(|_| GuestError::NotAGuestLink)?;
        let host = url.authority().to_owned();
        Ok(GuestLinkCheck {
            needs_confirmation: url.needs_confirmation(),
            question: words::connect_to(&host),
            connect_title: words::CONNECT.to_owned(),
            cancel_title: app::CANCEL.to_owned(),
            host,
        })
    });
    catch_unwind(checked).unwrap_or(Err(GuestError::Internal))
}

/// What the shell says where no session was begun.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_error_sentence(error: GuestError) -> String {
    match error {
        GuestError::NotAGuestLink => words::NOT_A_GUEST_LINK,
        GuestError::Unavailable | GuestError::Internal => words::LINK_OPENS_NOTHING,
    }
    .to_owned()
}

/// What the shell says while an admitted guest connection is being recovered.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_reconnecting_sentence() -> String {
    words::RECONNECTING.to_owned()
}

/// One guest session, on threads of its own: one for the connection, which also hands video
/// frames to the shell's presenter, and one that decodes the pictures and gives them to the
/// shell.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct GuestSession {
    running: guest::Running,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl GuestSession {
    /// The requested settings and the output last acknowledged by the guest host.
    pub fn quality(&self) -> QualityStatus {
        self.running.quality()
    }

    /// Requests guest quality without saving it for another session. The viewer's scaling filter
    /// (`Auto`, `Bilinear`, or `Sharp`) applies locally to the attached presenter from the next
    /// frame even if the host does not support quality controls.
    pub fn set_quality(&self, settings: QualitySettings) -> Result<(), QualityError> {
        catch_unwind(AssertUnwindSafe(|| self.running.set_quality(settings)))
            .unwrap_or(Err(QualityError::Unavailable))
    }

    /// Opens `link`, asking the host for its pointer as the browser's page does. Returns at
    /// once: the session reports through `events`, `Connecting` first. A text that is not a
    /// guest link is refused here, before anything is sent. The string is wiped once read.
    ///
    /// It does not ask the person: the shell asks first where [`check_guest_link`] says so.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn open(
        link: String,
        events: Arc<dyn GuestEvents>,
    ) -> Result<Arc<GuestSession>, GuestError> {
        Self::open_inner(link, None, events)
    }

    /// Opens `link` with an initial DPR-capped viewer viewport (`width` x `height` in logical
    /// points, `dpr_permille` in thousandths such as 2000 for 2x or 1500 for 1.5x, and
    /// `display_rate` in Hz or 0 for unknown). An invalid viewport is ignored rather than
    /// refusing the link.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn open_with_viewport(
        link: String,
        width: u16,
        height: u16,
        dpr_permille: u16,
        display_rate: u8,
        events: Arc<dyn GuestEvents>,
    ) -> Result<Arc<GuestSession>, GuestError> {
        let viewport = rdx_guest::GuestViewport::new(width, height, dpr_permille, display_rate);
        Self::open_inner(link, viewport, events)
    }

    /// Updates the DPR-capped viewport for both the active attempt (sending a debounced
    /// `QualityRequest` with updated `fitScale` and display rate in Automatic mode) and future
    /// reconnect attempts. Invalid values are ignored.
    pub fn set_viewport(&self, width: u16, height: u16, dpr_permille: u16, display_rate: u8) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if let Some(vp) =
                rdx_guest::GuestViewport::new(width, height, dpr_permille, display_rate)
            {
                self.running.set_viewport(vp);
            }
        }));
    }

    /// The pointer at `x`, `y` in the picture's own pixels, with its button `down` or not.
    /// Moves are sent at most once every 16 ms, the newest place each time; a press or a
    /// release is never dropped and never passes another. Nothing is sent before the host let
    /// this guest in, or when the host does not take its pointer.
    pub fn pointer(&self, x: u16, y: u16, down: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.pointer(x, y, down)));
    }

    /// A handle by which the shell attaches its presenter in C, as
    /// [`crate::facade::ViewerSession::presenter_port`] gives one: the same
    /// `rdx_viewer_session_attach_frame_sink`, `rdx_viewer_session_detach_frame_sink` and
    /// `rdx_viewer_session_release_presenter_port` take it, in the same order. The number holds
    /// a reference of its own and is given back once, after the detach.
    ///
    /// A host's offer of a video codec is chosen only while a presenter is attached whose
    /// `decoders` holds that codec's bit: HEVC where both sides have it, else H.264. A shell
    /// that attaches none, or attaches it after the offer came, keeps the session on JPEG. A
    /// presenter that fails three times in HEVC is given H.264 next where both sides have it,
    /// and three times in H.264, JPEG. Each video frame goes to that presenter, in place of
    /// [`GuestEvents::on_guest_picture`], one attempt of the sink's for each run from a key
    /// frame. An attempt ends when a JPEG picture comes after it, so that the presenter's layer
    /// does not cover that picture, and is never told presenting; the attempt the session ends
    /// with is not ended, so its last frame stays until the shell closes the presenter.
    pub fn presenter_port(&self) -> u64 {
        catch_unwind(AssertUnwindSafe(|| self.running.presenter_port())).unwrap_or(0)
    }

    /// The shell plays the host's sound, and is told where it stands through `events`, which
    /// says `NoOutput` once the session listens. Without this call the session never listens,
    /// and its host sends no sound. With it, the session tells the host it listens as soon as
    /// the host offered sound (or at once, when the offer came already), once a session; a
    /// host that offers none leaves the sound `Unavailable`. The first call counts.
    ///
    /// The sound plays as an owner's session's does: the shell opens its output on
    /// [`Self::audio_port`] and says what it does with [`Self::audio_output`]. A failure stops
    /// the sound alone, never the session. The sound is said `Unavailable` again just before
    /// the session's `Ended`.
    pub fn listen(&self, events: Arc<dyn GuestSoundEvents>) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.listen(events)));
    }

    /// Mute outputs zeros, as an owner's session's does; packets are still counted and the
    /// host keeps sending. A session starts unmuted. Local to this session, never saved.
    pub fn set_muted(&self, muted: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_muted(muted)));
    }

    /// What the shell's output device is doing, as
    /// [`crate::facade::ViewerSession::audio_output`] takes it.
    pub fn audio_output(&self, state: AudioOutputState) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.audio_output(state)));
    }

    /// The session's sound as the number `rdx_viewer_audio_render` takes, as
    /// [`crate::facade::ViewerSession::audio_port`] gives one: it holds the sound until it is
    /// given back once with `rdx_viewer_session_release_audio_port`, after the shell stopped
    /// and disposed of its output unit. 0 when none can be made.
    pub fn audio_port(&self) -> u64 {
        catch_unwind(AssertUnwindSafe(|| self.running.audio_port())).unwrap_or(0)
    }

    /// Registers a watcher notified whenever this guest session's [`MicUiState`] changes.
    pub fn watch_mic(&self, events: Arc<dyn MicEvents>) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.watch_mic(events)));
    }

    /// Requests microphone forwarding on (`true`) or off (`false`) for this guest session.
    /// Always defaults OFF on connect, reconnect, suspend, or interruption.
    pub fn set_mic_enabled(&self, enabled: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_mic_enabled(enabled)));
    }

    /// Selects Toggle or Hold-to-Talk microphone activation mode for this guest session.
    pub fn set_mic_mode(&self, mode: MicMode) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_mic_mode(mode)));
    }

    /// Reports whether the shell's capture device is running hardware/OS echo cancellation.
    pub fn set_mic_aec_active(&self, active: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_mic_aec_active(active)));
    }

    /// Enables or disables in-core software AEC (`PlaybackRefTap` + `AecProcessor`) for
    /// Windows/Linux guest viewers without OS/hardware echo cancellation.
    pub fn set_mic_software_aec(&self, enabled: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            self.running.set_mic_software_aec(enabled)
        }));
    }

    /// Enables or disables client-side microphone noise suppression (85 Hz wind high-pass +
    /// RNNoise with anti-voice-eating floor) for this guest session. Takes effect live mid-call.
    pub fn set_mic_noise_suppression(&self, enabled: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            self.running.set_mic_noise_suppression(enabled)
        }));
    }

    /// Whether client-side microphone noise suppression is enabled for this guest session.
    pub fn is_mic_noise_suppression_enabled(&self) -> bool {
        catch_unwind(AssertUnwindSafe(|| {
            self.running.is_mic_noise_suppression_enabled()
        }))
        .unwrap_or(false)
    }

    /// Reports an OS audio interruption, turning the guest microphone OFF immediately.
    pub fn mic_interrupted(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.mic_interrupted()));
    }

    /// Reports a local viewer capture error (permission denied or no input device).
    pub fn set_mic_input_error(&self, error: MicInputError) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_mic_input_error(error)));
    }

    /// Current microphone UI state for this guest session.
    pub fn mic_state(&self) -> MicUiState {
        catch_unwind(AssertUnwindSafe(|| self.running.mic_state()))
            .unwrap_or(MicUiState::Unavailable)
    }

    /// Current microphone activation mode for this guest session.
    pub fn mic_mode(&self) -> MicMode {
        catch_unwind(AssertUnwindSafe(|| self.running.mic_mode())).unwrap_or(MicMode::Toggle)
    }

    /// Skydive 1-tap `⌃Space` race guard: `true` ONLY once the host has confirmed
    /// `MicState::Active`.
    pub fn is_mic_active(&self) -> bool {
        self.mic_state() == MicUiState::Active
    }

    /// Lock-free atomic input meter level in `[0.0, 1.0]`.
    pub fn mic_level(&self) -> f32 {
        catch_unwind(AssertUnwindSafe(|| self.running.mic_level())).unwrap_or(0.0)
    }

    /// Retains the C audio input port handle (`include/rdx_audio_input.h`) for the current guest
    /// attempt. Release once with `rdx_viewer_session_release_audio_input_port` after stopping
    /// the capture unit. Returns `0` while reconnecting, suspended, or ended.
    pub fn mic_port_handle(&self) -> u64 {
        catch_unwind(AssertUnwindSafe(|| self.running.mic_port_handle())).unwrap_or(0)
    }

    /// Enables or revokes this viewer's consent to upgrade this guest session to Direct UDP P2P.
    ///
    /// Off by default. Direct UDP is only attempted when both this viewer and the host allow it
    /// (and the host supports Direct P2P). Turning this off immediately closes any direct UDP
    /// socket and reverts seamlessly to the relayed stream without disconnecting.
    pub fn set_direct_p2p(&self, allow: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_direct_p2p(allow)));
    }

    /// Which route the session's media is currently taking.
    pub fn route(&self) -> GuestRoute {
        catch_unwind(AssertUnwindSafe(|| self.running.route())).unwrap_or(GuestRoute::Relayed)
    }

    /// Detailed status of bilateral Direct P2P negotiation for this guest session.
    pub fn p2p_status(&self) -> GuestP2pStatus {
        catch_unwind(AssertUnwindSafe(|| self.running.p2p_status())).unwrap_or(GuestP2pStatus::Off)
    }

    /// Whether the connected host advertised support for Direct UDP P2P.
    pub fn host_supports_direct_p2p(&self) -> bool {
        catch_unwind(AssertUnwindSafe(|| self.running.host_supports_direct_p2p())).unwrap_or(false)
    }

    /// Live privacy-safe telemetry snapshot (path, RTT/jitter, FPS, bitrate, decode time,
    /// resolution, codec, host target/bottleneck/cut-reason, and datagram loss/FEC counters).
    pub fn stats(&self) -> GuestStats {
        catch_unwind(AssertUnwindSafe(|| self.running.stats())).unwrap_or_default()
    }

    /// Privacy-safe allowlist-only diagnostics snapshot (120 s 1 Hz CSV and event timeline)
    /// with zero IP addresses, ports, emails, host IDs, or tokens.
    pub fn diagnostics(&self) -> String {
        catch_unwind(AssertUnwindSafe(|| self.running.diagnostics())).unwrap_or_default()
    }

    /// Notifies the guest session that the device's network path changed (such as a Wi-Fi <->
    /// cellular handoff): wakes any retry backoff immediately and triggers a fresh Direct P2P
    /// candidate gather/punch when bilateral consent is active.
    pub fn network_changed(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.network_changed()));
    }

    /// Tells the guest session whether the current network is metered/cellular so audio playout
    /// expands its jitter buffer (`PlayoutTarget::cellular`) and avoids burst-drop loops.
    pub fn set_metered(&self, metered: bool) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.set_metered(metered)));
    }

    /// Suspends the active attempt and pauses automatic reconnection without ending the
    /// session (e.g. when a mobile app moves to the background). Active media ports are
    /// retired and `GuestState::Reconnecting` is emitted. No dial happens until [`Self::resume`].
    pub fn suspend(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.suspend()));
    }

    /// Resumes a suspended guest session, starting a fresh connection attempt with a reset
    /// recovery window. Idempotent when the session is not suspended or has already ended.
    pub fn resume(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.resume()));
    }

    /// Ends the session, letting go of a button the guest holds down first, and tells it as
    /// `Disconnected`. Returns at once. Idempotent; a session that ended already is not told
    /// anything more.
    pub fn disconnect(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.running.disconnect()));
    }
}

/// A session that nothing holds any more is ended.
impl Drop for GuestSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl GuestSession {
    fn open_inner(
        mut link: String,
        viewport: Option<rdx_guest::GuestViewport>,
        events: Arc<dyn GuestEvents>,
    ) -> Result<Arc<GuestSession>, GuestError> {
        let opened = AssertUnwindSafe(|| {
            let url = GuestUrl::parse(&link);
            link.zeroize();
            let url = url.map_err(|_| GuestError::NotAGuestLink)?;
            let running = guest::spawn(url, viewport, events)?;
            Ok(Arc::new(GuestSession { running }))
        });
        catch_unwind(opened).unwrap_or(Err(GuestError::Internal))
    }
}
