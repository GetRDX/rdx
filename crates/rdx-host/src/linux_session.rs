use crate::linux_desktop::{Desktop, DesktopHandle};
use rdx_session::{
    AuthenticatedIntent, AvailabilityClock, DesktopService, HostStatus, TailnetListener,
};
use std::time::Duration;
use tokio::time::Instant;

#[cfg(feature = "public-session")]
use {
    crate::lan_runtime::{Installed, LanRuntime},
    rdx_control::{
        HostControl, HostEndpoint, HostSnapshot, HostTransport, PairingAvailability,
        PermissionPhase,
    },
    rdx_session::lan::{LanIngress, LanListenerError},
    rdx_session::PUBLIC_PORT,
    rdx_x11::DesktopPhase,
    std::{collections::HashMap, net::IpAddr, path::Path},
};

type Result<T> = std::result::Result<T, &'static str>;
/// How long a host that is stopping waits for work it handed to another thread and that is
/// still going, such as the removal of a forgotten viewer's name, which waits for the disk.
#[cfg(feature = "public-session")]
const BLOCKING_STOP_WAIT: Duration = Duration::from_secs(1);
/// How long a host that stops waits for the pairing code on its way to the command that
/// asked for it.
#[cfg(feature = "public-session")]
const DELIVERY_LIMIT: Duration = Duration::from_secs(8);
/// Consecutive tailnet `Error::Io` failures before dropping and rebinding the listener.
#[cfg(feature = "public-session")]
const TAILNET_IO_REBIND_THRESHOLD: u32 = 8;

/// Exponential backoff between tailnet `admit_next_signed` `Error::Io` failures
/// (`50 ms`, `100 ms`, `200 ms`, ..., capped at `1 s`) so a broken listener socket
/// or `EMFILE`/`ENFILE` never spins the admission loop at 100% CPU.
#[cfg(feature = "public-session")]
fn tailnet_io_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.saturating_sub(1).min(5);
    Duration::from_millis(50u64 << shift).min(Duration::from_secs(1))
}

#[cfg(feature = "public-session")]
struct PublicState {
    control: HostControl,
    snapshot: HostSnapshot,
    availability: AvailabilityClock,
    /// What a device that has not paired is told of the host's availability, which never
    /// counts sessions: kept beside `availability`, which a paired viewer's status reads.
    unpaired: rdx_session::lan::timing::UnpairedAvailability,
    /// Whether this host serves a `direct` session now, as the loop found it at its last turn
    /// (`desktop_service`). The host is available to nobody while it serves none, and it says
    /// it serves none until the loop has found that it does.
    serves_direct: bool,
}

#[cfg(feature = "public-session")]
impl PublicState {
    fn new(control: HostControl) -> Self {
        Self {
            control,
            snapshot: HostSnapshot::default(),
            availability: AvailabilityClock::default(),
            unpaired: Default::default(),
            serves_direct: false,
        }
    }

    /// Notes whether this host serves a `direct` session now, and what that changes of what
    /// it says.
    fn serve(&mut self, serves_direct: bool) {
        if self.serves_direct != serves_direct {
            self.serves_direct = serves_direct;
            self.update(|_| ());
        }
    }

    /// Whether a viewer is told that the host is available: it can admit one, and it serves a
    /// `direct` session, the only session it runs.
    fn reported_available(&self) -> bool {
        self.serves_direct && public_available(&self.snapshot)
    }

    fn update(&mut self, change: impl FnOnce(&mut HostSnapshot)) {
        change(&mut self.snapshot);
        // The session number is said only beside `in_use`, whatever a change left.
        if self.snapshot.occupancy != "in_use" {
            self.snapshot.session = None;
        }
        self.availability.sample(self.reported_available());
        let is_held = self.holds_desktop();
        let status = self.wire_status();
        self.unpaired.note(&status, is_held);
        self.control.update(self.snapshot.clone());
    }

    fn remote_status(&mut self) -> HostStatus {
        HostStatus {
            availability: self.availability.sample(self.reported_available()),
            ..self.wire_status()
        }
    }

    /// The answer to the timing question any device on the network may ask, which says
    /// nothing of a session: what the status says of the desktop while one holds it is the
    /// session's.
    fn unpaired_answer(&mut self) -> rdx_session::lan::timing::TimingAnswer {
        let is_held = self.holds_desktop();
        let status = self.wire_status();
        self.unpaired.answer(&status, is_held)
    }

    /// Whether a session holds the desktop: from its admission until it has been cleaned up.
    fn holds_desktop(&self) -> bool {
        self.snapshot.occupancy != "vacant"
    }

    /// What a viewer is told of the host, but its availability's timing.
    fn wire_status(&self) -> HostStatus {
        wire_status(&self.snapshot, self.serves_direct)
    }
}

/// What a viewer is told of a host whose status is `snapshot`, but its availability's timing. A
/// host that serves no `direct` session, the only session any host runs, is available to
/// nobody, and its desktop word says so (`host_words::served_desktop`).
#[cfg(feature = "public-session")]
fn wire_status(snapshot: &HostSnapshot, serves_direct: bool) -> HostStatus {
    HostStatus {
        availability: Default::default(),
        listener: snapshot.listener.clone(),
        screen_capture: snapshot.screen_capture.clone(),
        accessibility: snapshot.accessibility.clone(),
        desktop: rdx_session::host_words::served_desktop(&snapshot.desktop, serves_direct).into(),
        occupancy: snapshot.occupancy.clone(),
    }
}

#[cfg(feature = "public-session")]
fn public_available(snapshot: &HostSnapshot) -> bool {
    snapshot.listener == "listening"
        && !snapshot.endpoints.is_empty()
        && snapshot.screen_capture == "granted"
        && snapshot.accessibility == "granted"
        && snapshot.event_posting == "granted"
        && snapshot.desktop == "verification_pending"
        && snapshot.occupancy == "vacant"
}

#[cfg(feature = "public-session")]
enum PublicListenFailure {
    Operation(&'static str),
    CleanupUncertain(&'static str),
}

#[cfg(feature = "public-session")]
impl From<&'static str> for PublicListenFailure {
    fn from(value: &'static str) -> Self {
        Self::Operation(value)
    }
}

#[cfg(feature = "public-session")]
impl PublicListenFailure {
    fn message(&self) -> &'static str {
        match self {
            Self::Operation(message) | Self::CleanupUncertain(message) => message,
        }
    }
}

#[cfg(feature = "public-session")]
#[derive(Default)]
struct InvitationRequests(HashMap<String, Instant>);

#[cfg(feature = "public-session")]
impl InvitationRequests {
    fn accept(&mut self, nonce: &str, now: Instant) -> bool {
        self.0.retain(|_, expires| *expires > now);
        if self.0.len() >= 64 || self.0.contains_key(nonce) {
            return false;
        }
        self.0
            .insert(nonce.to_owned(), now + Duration::from_secs(135));
        true
    }
}

#[cfg(feature = "public-session")]
pub fn run_public(bootstrap: &Path, nonce: &str) -> Result<()> {
    let control =
        HostControl::start_foreground(bootstrap, nonce).map_err(|_| "host_control_start_failed")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "runtime")?;
    let result = tokio::task::LocalSet::new().block_on(&runtime, serve_public(control));
    // A runtime that is just dropped waits for such work however long it takes.
    runtime.shutdown_timeout(BLOCKING_STOP_WAIT);
    result
}

#[cfg(feature = "public-session")]
pub fn run_managed() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "runtime")?;
    let result = tokio::task::LocalSet::new().block_on(&runtime, async {
        let mut termination =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|_| "signal_handler")?;
        let control =
            HostControl::start_linux_managed().map_err(|_| "host_control_start_failed")?;
        let stop = control.clone();
        let serving = serve_public(control);
        tokio::pin!(serving);
        tokio::select! {
            result = &mut serving => result,
            _ = termination.recv() => {
                stop.request_stop();
                serving.await
            }
        }
    });
    // As in `run_public`: the host is stopping and waits no longer than this for the disk.
    runtime.shutdown_timeout(BLOCKING_STOP_WAIT);
    result
}

#[cfg(feature = "public-session")]
async fn serve_public(control: HostControl) -> Result<()> {
    let mut state = PublicState::new(control);
    state.control.update(state.snapshot.clone());
    // Best-effort startup reconciliation for any orphaned virtual mic default-source state or
    // stale PulseAudio modules left behind by a previously crashed or killed host process.
    let mic_reconcile =
        tokio::task::spawn_blocking(crate::virtual_mic::reconcile_orphaned_on_startup);
    // Whether this host runs sessions without a WebRTC peer is settled once, as it starts
    // (docs/direct.md §23): the build, the channel and an encoder. Such a host goes by the
    // saved "keep media inside Tailscale" setting, as a macOS or Windows one does; any other
    // says nothing of that setting.
    let serves_direct = serves_direct_sessions().await;
    #[cfg(feature = "linux-direct-session")]
    let routes = crate::direct_paths::Routes::new();
    #[cfg(feature = "linux-direct-session")]
    let mut media = serves_direct.then(|| {
        let places = crate::media_route::Installed::new(state.control.instance().clone());
        crate::media_route::MediaRuntime::new(places, std::sync::Arc::clone(&routes))
    });
    // The host says what is true as it starts, without reading the setting first: it has
    // put nothing wider in effect, so it keeps media inside Tailscale.
    #[cfg(feature = "linux-direct-session")]
    let media_word = media.as_ref().map(crate::media_route::MediaRuntime::word);
    #[cfg(not(feature = "linux-direct-session"))]
    let media_word = None;
    let media_setting = media_word.map_or(
        rdx_session::access::MediaSetting::NotFollowed,
        rdx_session::access::MediaSetting::Followed,
    );
    // Whether capture opens is asked beside the report's first save, not after it: a command
    // gives a host two seconds from its first answer to say its word on sound.
    #[cfg(feature = "linux-direct-session")]
    let sound_probe = serves_direct.then(|| tokio::spawn(crate::linux_direct::can_share_sound()));
    // A command on this computer tells this host from an older one, which lets in every
    // device of the owner, by this report. Both ways of starting a host come through here,
    // before any device is answered over Tailscale. The report also says that this host
    // goes by the saved LAN hosting setting while it runs, and that it offers none yet.
    let lan = rdx_session::access::LanSetting::Followed;
    let is_announced =
        rdx_session::access::announce_with(state.control.instance(), lan, media_setting).await;
    if !is_announced {
        eprintln!("{}", rdx_session::access::REPORT_NOT_SAVED);
    }
    #[cfg(feature = "linux-direct-session")]
    if let (Some(media), Some(word)) = (&mut media, media_word) {
        media.announced(word, is_announced);
    }
    // The host's word on sound comes next, before it listens, from a host that can share
    // sound: one that serves `direct` sessions, built with the codec, whose capture opened as
    // it started. It shares none until it has read the setting and said `on`, and the runtime
    // then turns beside the loop. Any other host says nothing of the setting, so a command
    // says that it does not follow it. A probe that did not finish counts as capture that did
    // not open.
    #[cfg(feature = "linux-direct-session")]
    let sound = start_sound(sound_probe, state.control.instance()).await;
    #[cfg(feature = "linux-direct-session")]
    let mic = start_mic(serves_direct, state.control.instance()).await;
    // The identity is opened before the host listens on Tailscale. The host signs its
    // answers over Tailscale with it, which is what a viewer that pinned its key believes it
    // by, as a macOS or Windows host does.
    let identity = open_identity().await;
    // A phone joins only a host that runs sessions without a WebRTC peer, which only a host
    // built with `linux-direct-session` does (docs/direct.md §23). Any other
    // names no key for a phone: the commands on this computer say so in place of a code-free
    // QR code. One not saved draws neither, and lets nothing in.
    let key = identity
        .as_ref()
        .filter(|_| serves_direct)
        .map(rdx_session::lan::HostIdentity::public_key);
    let _ = rdx_session::access::announce_host_key(state.control.instance(), key).await;
    let direct = Direct {
        #[cfg(feature = "linux-direct-session")]
        serves: serves_direct,
        #[cfg(feature = "linux-direct-session")]
        routes,
        #[cfg(feature = "linux-direct-session")]
        media,
        #[cfg(feature = "linux-direct-session")]
        sound: sound
            .as_ref()
            .map(|sound| std::sync::Arc::clone(&sound.sharing)),
        #[cfg(feature = "linux-direct-session")]
        mic: mic.as_ref().map(|mic| std::sync::Arc::clone(&mic.allowing)),
        identity_retry: identity.is_none().then(|| {
            crate::identity_retry::IdentityRetry::after_failure(std::time::Instant::now())
        }),
        identity,
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), mic_reconcile).await;
    let (result, cleanup_confirmed) = public_loop(&mut state, is_announced, direct).await;
    #[cfg(feature = "linux-direct-session")]
    if let Some(sound) = sound {
        sound.turns.abort();
        let _ = sound.turns.await;
    }
    #[cfg(feature = "linux-direct-session")]
    if let Some(mic) = mic {
        mic.turns.abort();
        let _ = mic.turns.await;
    }
    // The devices refused in the last minute wait for a timer that ends with the runtime.
    rdx_session::access::flush(BLOCKING_STOP_WAIT).await;
    state.update(|snapshot| {
        snapshot.listener = if result.is_ok() { "stopped" } else { "failed" }.into();
        snapshot.endpoints.clear();
        snapshot.address = None;
        snapshot.occupancy = if cleanup_confirmed {
            "vacant"
        } else {
            "cleanup_uncertain"
        }
        .into();
        snapshot.permission_phase = PermissionPhase::Stopping;
    });
    let cleanup = state.control.finish(cleanup_confirmed);
    if !cleanup {
        return Err("host_cleanup_uncertain");
    }
    result
}

#[cfg(feature = "public-session")]
async fn public_loop(
    state: &mut PublicState,
    is_announced: bool,
    direct: Direct,
) -> (Result<()>, bool) {
    let desktop = match Desktop::start() {
        Ok(desktop) => desktop,
        Err(code) => return (Err(code), true),
    };
    let handle = desktop.handle();
    let result = public_listen(state, &handle, is_announced, direct).await;
    handle.stop();
    let session_clean = !matches!(&result, Err(PublicListenFailure::CleanupUncertain(_)));
    let result = result.map_err(|error| error.message());
    let finished = desktop.finish();
    // The desktop says only that capture failed; the capture's reason is the person's to act on.
    if let Ok(Some(failure)) = finished.as_ref().map(|finished| &finished.capture_failure) {
        eprintln!("{failure}");
    }
    match finished {
        Ok(finished) if finished.cleanup_confirmed => {
            let result = if !finished.is_clean {
                Err("desktop_failed")
            } else {
                result
            };
            (result, session_clean)
        }
        _ => (Err("desktop_cleanup"), false),
    }
}

#[cfg(feature = "public-session")]
async fn public_listen(
    state: &mut PublicState,
    handle: &DesktopHandle,
    is_announced: bool,
    direct: Direct,
) -> std::result::Result<(), PublicListenFailure> {
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    handle.channel_changed(true);
    let mut generation = None;
    let mut frame_seen = false;
    let mut grant_seen = false;
    loop {
        if state.control.stopping() {
            handle.channel_changed(false);
            return Ok(());
        }
        if handle.has_failed() || Instant::now() >= startup_deadline {
            handle.channel_changed(false);
            state.update(|snapshot| snapshot.desktop = "operation_failed".into());
            return Err("desktop_preflight_failed".into());
        }
        if let DesktopPhase::Ready(current) = handle.phase() {
            if generation != Some(current) {
                generation = Some(current);
                frame_seen = false;
                grant_seen = false;
            }
            frame_seen |= handle.has_frame().map_err(|_| "desktop_preflight_failed")?;
            grant_seen |= handle.take_grant().is_some();
            if frame_seen && grant_seen {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.channel_changed(false);
    while !matches!(handle.phase(), DesktopPhase::Waiting) {
        if handle.has_failed() || Instant::now() >= startup_deadline {
            state.update(|snapshot| snapshot.desktop = "operation_failed".into());
            return Err("desktop_preflight_cleanup_failed".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state.update(|snapshot| {
        snapshot.screen_capture = "granted".into();
        snapshot.accessibility = "granted".into();
        snapshot.event_posting = "granted".into();
        snapshot.permission_phase = PermissionPhase::Ready;
        snapshot.desktop = "verification_pending".into();
    });

    public_serve(state, handle, is_announced, direct).await
}

/// How long a host that starts waits for its identity before it listens without one.
#[cfg(feature = "public-session")]
const IDENTITY_WAIT: Duration = Duration::from_secs(5);

/// What a host says once, in its own output, when it starts without its identity.
#[cfg(feature = "public-session")]
const NO_IDENTITY: &str = "RDX could not open this host's identity key, so it sends none: a \
    viewer that knows a host by its key cannot verify this host over Tailscale. It tries again \
    in the background.";

/// What a host says once, in its own output, when the pairing store turns out to hold
/// another key than the one the host started with.
#[cfg(feature = "public-session")]
const IDENTITY_CHANGED: &str = "RDX host fault: the pairing store holds another identity key \
    than this host started with. This host sends no key from here on.";

/// Whether this host serves sessions without a WebRTC peer, asked once as it starts: only a
/// host built with `linux-direct-session` whose channel allows it (a development host's
/// preference, any other host's release switch) and that has an H.264 encoder (docs/direct.md
/// §23.1, §23.3). The encoder probe opens VA-API and loads
/// openh264, which blocks, so it runs off the loop; a probe that panicked serves none.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
async fn serves_direct_sessions() -> bool {
    tokio::task::spawn_blocking(crate::direct_media::serves_direct_sessions)
        .await
        .unwrap_or(false)
}

/// A host built without `linux-direct-session` serves no session without a WebRTC peer.
#[cfg(all(feature = "public-session", not(feature = "linux-direct-session")))]
async fn serves_direct_sessions() -> bool {
    false
}

/// What the host answers a desktop request with (docs/direct.md §23.1): `shares` is whether
/// it shares sound as the request is answered.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
fn desktop_service(direct: &Direct, shares: bool, allows_mic: bool) -> DesktopService {
    crate::linux_direct::desktop_service(
        direct.serves,
        direct.identity.as_ref(),
        shares,
        allows_mic,
    )
}

/// The sound setting in a host that shares sound: what its sessions go by, and the task that
/// turns the setting's runtime beside the loop.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
struct HostSound {
    sharing: std::sync::Arc<crate::audio_setting::Sharing>,
    turns: tokio::task::JoinHandle<()>,
}

/// The saved reverse-microphone setting (`host-mic.json`) and its polling task.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
struct HostMicSetting {
    allowing: std::sync::Arc<crate::mic_setting::Allowing>,
    turns: tokio::task::JoinHandle<()>,
}

/// How long a host that starts waits for its first word on sound to be saved before it
/// listens without, as a macOS or Windows host does.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
const AUDIO_ANNOUNCE_WAIT: Duration = Duration::from_secs(1);

/// How often the sound setting's runtime takes its turn.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
const AUDIO_TURN: Duration = Duration::from_millis(20);

/// Starts following the sound setting in a host whose capture opened as it started (`probe`),
/// as a Windows host does; None in any other.
#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
async fn start_sound(
    probe: Option<tokio::task::JoinHandle<bool>>,
    instance: &rdx_control::HostInstance,
) -> Option<HostSound> {
    let can_share = match probe {
        Some(probe) => probe.await.unwrap_or(false),
        None => false,
    };
    if !can_share {
        return None;
    }
    let sharing = crate::audio_setting::Sharing::new();
    let mut audio = crate::audio_setting::AudioRuntime::new(
        crate::audio_setting::Installed::new(instance.clone()),
        std::sync::Arc::clone(&sharing),
    );
    audio.announce(AUDIO_ANNOUNCE_WAIT).await;
    let turns = tokio::spawn(async move {
        loop {
            audio.poll().await;
            tokio::time::sleep(AUDIO_TURN).await;
        }
    });
    Some(HostSound { sharing, turns })
}

#[cfg(all(feature = "public-session", feature = "linux-direct-session"))]
async fn start_mic(
    serves_direct: bool,
    instance: &rdx_control::HostInstance,
) -> Option<HostMicSetting> {
    if !serves_direct {
        return None;
    }
    let allowing = crate::mic_setting::Allowing::new();
    let mut mic = crate::mic_setting::MicRuntime::new(
        crate::mic_setting::Installed::new(instance.clone()),
        std::sync::Arc::clone(&allowing),
    );
    mic.announce(AUDIO_ANNOUNCE_WAIT).await;
    let turns = tokio::spawn(async move {
        loop {
            mic.poll().await;
            tokio::time::sleep(AUDIO_TURN).await;
        }
    });
    Some(HostMicSetting { allowing, turns })
}

/// A host built without `linux-direct-session` runs no session: it answers every desktop
/// request `Unavailable` (issue 402).
#[cfg(all(feature = "public-session", not(feature = "linux-direct-session")))]
fn desktop_service(_direct: &Direct, _shares: bool, _allows_mic: bool) -> DesktopService {
    DesktopService::unavailable()
}

/// Whether the host serves sessions without a WebRTC peer, and the identity it signs with.
#[cfg(feature = "public-session")]
struct Direct {
    /// A host built without `linux-direct-session` serves none.
    #[cfg(feature = "linux-direct-session")]
    serves: bool,
    /// The addresses a session without a WebRTC peer is offered (docs/direct.md §23.5).
    #[cfg(feature = "linux-direct-session")]
    routes: std::sync::Arc<crate::direct_paths::Routes>,
    /// The saved "keep media inside Tailscale" setting in this host, which only a host that
    /// serves such sessions goes by: it fills `routes`.
    #[cfg(feature = "linux-direct-session")]
    media: Option<crate::media_route::MediaRuntime<crate::media_route::Installed>>,
    /// Whether the host shares sound now, in a host that can share it.
    #[cfg(feature = "linux-direct-session")]
    sound: Option<std::sync::Arc<crate::audio_setting::Sharing>>,
    /// Whether the host allows reverse viewer microphone forwarding (`host-mic.json`).
    #[cfg(feature = "linux-direct-session")]
    mic: Option<std::sync::Arc<crate::mic_setting::Allowing>>,
    identity: Option<rdx_session::lan::HostIdentity>,
    /// The retries of an identity that did not open as the host started, until one opens it.
    identity_retry: Option<crate::identity_retry::IdentityRetry>,
}

/// The host's identity, read through the pairing store's own narrow open, which takes no
/// role of the store, and made there when this computer never hosted over LAN, as a macOS
/// host reads it. A host that cannot open it says so once and goes on without a key. The
/// line names nothing of this computer.
#[cfg(feature = "public-session")]
async fn open_identity() -> Option<rdx_session::lan::HostIdentity> {
    let until = Instant::now() + IDENTITY_WAIT;
    match rdx_session::lan::HostIdentity::open_installed(until).await {
        Ok(identity) => Some(identity),
        Err(_) => {
            eprintln!("{NO_IDENTITY}");
            None
        }
    }
}

/// What arrives next: a device on Tailscale, or something over LAN.
#[cfg(feature = "public-session")]
enum Ingress {
    Intent(AuthenticatedIntent),
    Lan(std::result::Result<LanIngress, LanListenerError>),
}

/// What the notice on this screen says while `viewer` views it (`rdx_words::viewing`).
#[cfg(feature = "public-session")]
fn notice_text(viewer: rdx_words::viewing::Viewer, mic_active: bool) -> rdx_x11::NoticeText {
    use rdx_words::viewing;
    rdx_x11::NoticeText {
        title: viewing::title(mic_active).into(),
        detail: viewing::detail_with_mic(viewer, mic_active).into(),
        pill: viewing::pill(mic_active).into(),
        minimize: viewing::MINIMIZE.into(),
        disconnect: viewer.can_disconnect().then(|| viewing::DISCONNECT.into()),
    }
}

/// Serves connections once the desktop was verified, until the host stops or fails.
#[cfg(feature = "public-session")]
async fn public_serve(
    state: &mut PublicState,
    handle: &DesktopHandle,
    is_announced: bool,
    mut direct: Direct,
) -> std::result::Result<(), PublicListenFailure> {
    // LAN hosting starts the way it is turned on later: beside this loop. A device on
    // Tailscale is answered while the pairing store is still being opened. With LAN hosting
    // off, the store is never opened and nothing listens or announces on LAN.
    let instance = state.control.instance().clone();
    let mut lan = LanRuntime::new(Installed::new(instance.clone()), is_announced);
    let mut tailnet: Option<TailnetListener> = None;
    let mut tailnet_changes: Option<rdx_session::Changes> = None;
    let mut has_tick = false;
    let mut is_timed_refresh = true;
    // The line this host last said of a `tailscale` it does not ask, said again only when it
    // changes, as the macOS host keeps it.
    let mut refusal_said: Option<String> = None;
    let mut refresh_at = Instant::now();
    let mut inventory_at = Instant::now();
    enum TailnetUpdate {
        Bound(Box<TailnetListener>),
        BindFailed(Option<Option<String>>),
        Refreshed(std::result::Result<rdx_session::TailnetRefresh, rdx_session::Error>),
    }
    let mut refresh: Option<tokio::task::JoinHandle<TailnetUpdate>> = None;
    let mut tailnet_bind_failures = 0u32;
    let mut tailnet_io_errors = 0u32;
    let mut tailnet_backoff_until: Option<Instant> = None;
    let mut invitation_requests = InvitationRequests::default();
    let mut session: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut session_peer: Option<rdx_session::PeerIdentity> = None;
    // The notice on this screen while it is viewed, and who the open session comes from.
    let mut notice = std::env::var("DISPLAY")
        .ok()
        .filter(|display| !display.is_empty())
        .map(rdx_x11::ViewingNotice::start);
    let mut session_viewer: Option<rdx_words::viewing::Viewer> = None;
    // Disconnect, chosen on the notice, for the open session: it ends as a host's stop would
    // end it, and hosting goes on.
    let ending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session_mic_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut exit = Ok(());
    loop {
        if state.control.stopping() {
            break;
        }
        if handle.has_failed() {
            state.control.request_stop();
            exit = Err(PublicListenFailure::Operation("desktop_failed"));
            break;
        }
        if lan.poll(session.is_some()).await {
            eprintln!("lan_hosting state={}", lan.state_word());
            // What the host listens on may have changed, and commands read that here.
            inventory_at = Instant::now();
        }
        if lan.take_left_announced() {
            // The host stopped listening on LAN and may still be announced there. The line
            // names nothing of this computer.
            eprintln!("lan_hosting announcement=not_withdrawn");
        }
        let retry = direct.identity_retry.as_mut();
        if let Some(opened) = retry.and_then(crate::identity_retry::IdentityRetry::poll) {
            direct.identity_retry = None;
            #[cfg(feature = "linux-direct-session")]
            let key = direct.serves.then(|| opened.public_key());
            #[cfg(not(feature = "linux-direct-session"))]
            let key = None;
            rdx_session::access::note_host_key(&instance, key);
            eprintln!("{}", crate::identity_retry::OPENED);
            direct.identity = Some(opened);
        }
        let store_key = lan.owner().map(|owner| owner.public_key());
        if direct
            .identity
            .as_ref()
            .is_some_and(|held| store_key.is_some_and(|store| store != held.public_key()))
        {
            direct.identity = None;
            rdx_session::access::note_host_key(&instance, None);
            eprintln!("{IDENTITY_CHANGED}");
        }
        // What the host says of itself goes by the answer it gives a desktop request now.
        state.serve(desktop_service(&direct, false, false).serves_direct());
        // The route setting's turn, with the addresses the Tailscale listener holds.
        #[cfg(feature = "linux-direct-session")]
        if let Some(media) = &mut direct.media {
            let bound = tailnet
                .as_ref()
                .and_then(|listener| listener.bound_addrs().ok());
            let own: Vec<_> = bound.iter().flatten().map(|address| address.ip()).collect();
            media.poll(&own).await;
        }
        if session
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            let ended = session.take().unwrap().await;
            session_viewer = None;
            session_peer = None;
            ending.store(false, std::sync::atomic::Ordering::Release);
            session_mic_active.store(false, std::sync::atomic::Ordering::Release);
            rdx_session::access::note_left(state.control.instance());
            if let Err(failure) = retire_session(state, handle, ended).await {
                exit = Err(failure);
                break;
            }
        }
        if let Some(notice) = notice.as_mut() {
            if notice.take_disconnect() && session.is_some() {
                eprintln!("viewing_notice disconnect");
                ending.store(true, std::sync::atomic::Ordering::Release);
            }
            let mic_live =
                session.is_some() && session_mic_active.load(std::sync::atomic::Ordering::Acquire);
            notice.show(
                session
                    .as_ref()
                    .and(session_viewer)
                    .map(|viewer| notice_text(viewer, mic_live)),
            );
        }
        if refresh
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            match refresh.take().unwrap().await {
                Ok(TailnetUpdate::Bound(mut listener)) => {
                    for address in listener.newly_held() {
                        eprintln!("{}", rdx_session::held_address_notice(address));
                    }
                    tailnet_changes = Some(listener.changes());
                    refresh_at = Instant::now()
                        + rdx_host::tailscale_policy::tailnet_refresh_interval(
                            listener.has_live_changes(),
                        );
                    tailnet = Some(*listener);
                    tailnet_bind_failures = 0;
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    // A refusal that comes back after the host listened and lost it is said
                    // again, as on macOS.
                    refusal_said = None;
                }
                Ok(TailnetUpdate::Refreshed(Ok(addresses))) => {
                    if tailnet.as_mut().is_none_or(|listener| {
                        listener.apply_refresh(addresses, PUBLIC_PORT).is_err()
                    }) {
                        tailnet = None;
                    }
                    if let Some(listener) = &mut tailnet {
                        for address in listener.newly_held() {
                            eprintln!("{}", rdx_session::held_address_notice(address));
                        }
                    }
                }
                // A lone failed identity poll must not tear down a working listener.
                Ok(TailnetUpdate::Refreshed(Err(error))) => {
                    let failed = |listener: &mut TailnetListener| {
                        if is_timed_refresh {
                            listener.refresh_failed(error)
                        } else {
                            listener.tick_refresh_failed(error)
                        }
                    };
                    if tailnet
                        .as_mut()
                        .is_none_or(|listener| failed(listener).is_err())
                    {
                        tailnet = None;
                    }
                }
                Ok(TailnetUpdate::BindFailed(lookup)) => {
                    tailnet = None;
                    tailnet_bind_failures = tailnet_bind_failures.saturating_add(1);
                    if let Some(refusal) = lookup {
                        if let Some(line) = new_refusal_line(&mut refusal_said, refusal) {
                            eprintln!("{line}");
                        }
                    }
                }
                Err(_) => tailnet = None,
            }
            if tailnet.is_none() {
                tailnet_changes = None;
                has_tick = false;
                tailnet_io_errors = 0;
                tailnet_backoff_until = None;
            }
            inventory_at = Instant::now();
        }
        let is_due = Instant::now() >= refresh_at;
        if (is_due || has_tick) && refresh.is_none() {
            is_timed_refresh = is_due;
            has_tick = false;
            refresh = Some(match &tailnet {
                Some(listener) => {
                    let request = listener.refresh_request();
                    tokio::spawn(async move {
                        TailnetUpdate::Refreshed(
                            tokio::time::timeout(
                                rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT,
                                request,
                            )
                            .await
                            .unwrap_or(Err(rdx_session::Error::HandshakeTimeout)),
                        )
                    })
                }
                None => tokio::spawn(async {
                    match tokio::time::timeout(
                        rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT,
                        TailnetListener::bind(PUBLIC_PORT),
                    )
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    {
                        Some(listener) => TailnetUpdate::Bound(Box::new(listener)),
                        None => {
                            let lookup = tokio::time::timeout(
                                rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT,
                                tokio::task::spawn_blocking(rdx_session::find_local_tailscale),
                            )
                            .await
                            .ok()
                            .and_then(std::result::Result::ok)
                            .map(|found| found.err().and_then(|none| none.refusal()));
                            TailnetUpdate::BindFailed(lookup)
                        }
                    }
                }),
            });
            // Polling continues while Tailscale is absent or still starting, with backoff.
            // A refresh that a tick asked for does not move the timed pass.
            if is_timed_refresh {
                refresh_at = Instant::now()
                    + match &tailnet {
                        Some(listener) => rdx_host::tailscale_policy::tailnet_refresh_interval(
                            listener.has_live_changes(),
                        ),
                        None => TailnetListener::bind_retry_delay(tailnet_bind_failures),
                    };
            }
        }
        if Instant::now() >= inventory_at {
            refresh_lan_inventory(state, tailnet.as_ref(), &mut lan).await;
            inventory_at = Instant::now() + Duration::from_secs(3);
        }
        if let Some(request) = state.control.take_invitation_request() {
            // One code is on its way at a time. A request that meets one is dropped, which
            // ends its wait.
            if !lan.is_delivering() && invitation_requests.accept(&request.nonce, Instant::now()) {
                lan.invite(request).await;
            }
        }
        // A request to forget a device waits where it is while the store is being opened:
        // the host does the revoke once it has the store. Only a host that has none says so.
        let is_store_pending = lan.is_store_pending();
        let forget = state
            .control
            .take_forget_request_if(|request| crate::lan_forget::is_due(request, is_store_pending));
        match forget {
            // It waited for the store for as long as its command leaves it. Dropped, it is
            // told that nothing was forgotten, and nothing is once the store is open.
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = lan.owner().map(|owner| owner.as_ref());
                crate::lan_forget::answer(owner, request).await;
            }
            None => (),
        }
        // A reset of the daily pairing starts waits for the store in the same way.
        let reset = state
            .control
            .take_starts_reset_if(|request| crate::lan_starts::is_due(request, is_store_pending));
        match reset {
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = lan.owner().map(|owner| owner.as_ref());
                crate::lan_starts::answer(owner, request).await;
            }
            None => (),
        }
        state.control.set_pairing_limit(lan.pairing_limit().await);
        let pairing = lan.pairing().await;
        if state.snapshot.pairing != pairing {
            state.update(|snapshot| snapshot.pairing = pairing);
        }

        let tailnet_ready =
            tailnet.is_some() && tailnet_backoff_until.is_none_or(|until| Instant::now() >= until);
        let ingress = tokio::select! {
            result = async { tailnet.as_mut().unwrap().admit_next_signed(&instance, direct.identity.as_ref()).await }, if tailnet_ready => match result {
                Ok(intent) => {
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    Some(Ingress::Intent(intent))
                }
                Err(rdx_session::Error::Io) => {
                    tailnet_io_errors = tailnet_io_errors.saturating_add(1);
                    if tailnet_io_errors >= TAILNET_IO_REBIND_THRESHOLD {
                        eprintln!("tailnet_listener fault=persistent_io_error action=rebind");
                        tailnet = None;
                        tailnet_changes = None;
                        has_tick = false;
                        tailnet_io_errors = 0;
                        tailnet_backoff_until = None;
                        refresh_at = Instant::now();
                        inventory_at = Instant::now();
                    } else {
                        tailnet_backoff_until =
                            Some(Instant::now() + tailnet_io_backoff(tailnet_io_errors));
                    }
                    None
                }
                Err(_) => {
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    None
                }
            },
            result = lan.next(&instance) => Some(Ingress::Lan(result)),
            _ = async { tailnet_changes.as_mut().unwrap().changed().await }, if tailnet_changes.is_some() => {
                has_tick = true;
                None
            },
            _ = tokio::signal::ctrl_c() => { state.control.request_stop(); None },
            _ = tokio::time::sleep(Duration::from_millis(20)) => None,
        };
        let intent = match ingress {
            Some(Ingress::Intent(intent))
            | Some(Ingress::Lan(Ok(LanIngress::AuthenticatedIntent(intent)))) => intent,
            Some(Ingress::Lan(Ok(LanIngress::Timing(request)))) => {
                let answer = state.unpaired_answer();
                tokio::select! {
                    _ = request.respond(instance.clone(), answer) => {}
                    () = wait_for_stop(&state.control) => {}
                    _ = tokio::signal::ctrl_c() => { state.control.request_stop(); }
                }
                continue;
            }
            Some(Ingress::Lan(Err(error))) => {
                // Peer input only ends its own connection. After a failure of the listener
                // or of an admission worker the host listens anew at a refresh after that
                // listener's close has ended, as it always did. A local store failure ends
                // LAN hosting until the setting is turned off and on again.
                let has_changed = match &error {
                    LanListenerError::WorkerFailed | LanListenerError::ListenerFailed => {
                        lan.start_over()
                    }
                    LanListenerError::Ingress(_) => lan.fail(&error),
                };
                if has_changed {
                    eprintln!("lan_hosting state={}", lan.state_word());
                    inventory_at = Instant::now();
                }
                continue;
            }
            Some(Ingress::Lan(Ok(LanIngress::PairingHandled(_)))) | None => continue,
        };
        match intent {
            AuthenticatedIntent::Status(request) if request.is_thumbnail() => {
                crate::thumbnail::answer(request, state.remote_status(), log_line);
            }
            AuthenticatedIntent::Status(request) if request.maintenance().is_some() => {
                crate::maintenance::answer(request, instance.clone());
            }
            AuthenticatedIntent::Status(request) => {
                let status = state.remote_status();
                tokio::select! {
                    _ = request.status(status) => {}
                    () = wait_for_stop(&state.control) => {}
                    _ = tokio::signal::ctrl_c() => { state.control.request_stop(); }
                }
            }
            AuthenticatedIntent::Desktop(request) => {
                if session.is_some() {
                    if session_peer.as_ref() != Some(request.peer_identity()) {
                        tokio::select! {
                            _ = request.busy() => {}
                            () = wait_for_stop(&state.control) => {}
                            _ = tokio::signal::ctrl_c() => { state.control.request_stop(); }
                        }
                        continue;
                    }
                    // The same verified peer is reconnecting while its previous session is still
                    // open: end the stale session and wait briefly for clean retirement before
                    // admitting the new connection.
                    ending.store(true, std::sync::atomic::Ordering::Release);
                    let active = session.as_mut().expect("active session");
                    let finished = tokio::select! {
                        result = tokio::time::timeout(Duration::from_secs(4), active) => Some(result),
                        () = wait_for_stop(&state.control) => None,
                        _ = tokio::signal::ctrl_c() => { state.control.request_stop(); None },
                    };
                    match finished {
                        None => break,
                        Some(Ok(ended)) => {
                            session = None;
                            session_viewer = None;
                            session_peer = None;
                            ending.store(false, std::sync::atomic::Ordering::Release);
                            rdx_session::access::note_left(state.control.instance());
                            if let Err(failure) = retire_session(state, handle, ended).await {
                                exit = Err(failure);
                                break;
                            }
                        }
                        Some(Err(_)) => {
                            tokio::select! {
                                _ = request.busy() => {}
                                () = wait_for_stop(&state.control) => {}
                                _ = tokio::signal::ctrl_c() => { state.control.request_stop(); }
                            }
                            continue;
                        }
                    }
                }
                if !public_available(&state.snapshot) {
                    tokio::select! {
                        _ = request.busy() => {}
                        () = wait_for_stop(&state.control) => {}
                        _ = tokio::signal::ctrl_c() => { state.control.request_stop(); }
                    }
                    continue;
                }
                state.update(|snapshot| snapshot.occupancy = "admitting".into());
                // Opened before the answer, so that the host does not say `off` while a
                // session it answered `audio` has not gone by that.
                #[cfg(feature = "linux-direct-session")]
                let sound = direct.sound.as_ref().map(|sharing| sharing.open());
                #[cfg(feature = "linux-direct-session")]
                let has_sound = sound.is_some();
                #[cfg(not(feature = "linux-direct-session"))]
                let has_sound = false;
                #[cfg(feature = "linux-direct-session")]
                let mic = direct.mic.as_ref().map(|allowing| allowing.open());
                #[cfg(feature = "linux-direct-session")]
                let has_mic = mic.is_some();
                #[cfg(not(feature = "linux-direct-session"))]
                let has_mic = false;
                let service = desktop_service(&direct, has_sound, has_mic);
                let admission = tokio::select! {
                    result = request.desktop(&service) => Some(result),
                    () = wait_for_stop(&state.control) => None,
                    _ = tokio::signal::ctrl_c() => { state.control.request_stop(); None },
                };
                let Some(Ok(admitted)) = admission else {
                    state.update(|snapshot| snapshot.occupancy = "vacant".into());
                    continue;
                };
                // Noted before the session is handed on: turning LAN hosting off ends the
                // session that joined over LAN.
                lan.admitted(&admitted);
                session_peer = Some(admitted.peer_identity().clone());
                session_viewer = Some(match admitted.peer_identity() {
                    rdx_session::PeerIdentity::Tailscale(_) => rdx_words::viewing::Viewer::Tailnet,
                    rdx_session::PeerIdentity::Lan(_) => rdx_words::viewing::Viewer::Lan,
                });
                let peer_session = rdx_session::access::note_joined(
                    state.control.instance(),
                    rdx_session::access::JoinedPeer::of(&admitted),
                );
                state.update(|snapshot| {
                    snapshot.occupancy = "in_use".into();
                    snapshot.session = peer_session;
                });
                #[cfg(feature = "linux-direct-session")]
                if admitted.transport() == rdx_session::Transport::Direct {
                    let frame_handle = handle.clone();
                    let control = state.control.clone();
                    let routes = std::sync::Arc::clone(&direct.routes);
                    // Kept only for a session that carries sound; any other holds the host's
                    // word on sound back from nothing.
                    let sound = sound.filter(|_| crate::linux_direct::carries_sound(&admitted));
                    let mic = mic.and_then(|mic| {
                        if crate::linux_direct::carries_mic(&admitted) {
                            Some(mic)
                        } else {
                            mic.went_by(mic.now().turn);
                            None
                        }
                    });
                    let ending = std::sync::Arc::clone(&ending);
                    let mic_active = std::sync::Arc::clone(&session_mic_active);
                    session = Some(tokio::task::spawn_local(async move {
                        crate::linux_direct::serve_on_thread(
                            admitted,
                            frame_handle,
                            routes,
                            sound,
                            mic,
                            mic_active,
                            || {
                                use crate::direct_session::Stop;
                                if control.stopping() {
                                    Stop::Host
                                } else if ending.load(std::sync::atomic::Ordering::Acquire) {
                                    Stop::Session
                                } else {
                                    Stop::Running
                                }
                            },
                        )
                        .await
                    }));
                    continue;
                }
                // Admission settles nothing but a `direct` session on a host (issue 402), which
                // only a build with `linux-direct-session` serves: any other is closed here.
                session = Some(tokio::task::spawn_local(async move {
                    let mut admitted = admitted;
                    admitted.close().await.map_err(|_| "session_cleanup")?;
                    Err("session_not_direct")
                }));
            }
        }
    }

    if let Some(task) = refresh {
        task.abort();
        let _ = task.await;
    }
    drop(tailnet);
    state.update(|snapshot| {
        snapshot.listener = "stopping".into();
        snapshot.endpoints.clear();
        snapshot.address = None;
        snapshot.pairing = PairingAvailability::Closed;
    });
    // Each part of the LAN close is confirmed by itself, also one that turning LAN hosting
    // off had started and not finished. The store stays open until the desktop session has
    // ended: one that joined over LAN rests on it.
    let mut lan = lan.stop();
    let lan_closed = lan.listener_closed().await;
    let delivery_drained = lan.delivery_drained(DELIVERY_LIMIT).await;
    let session_end = drain_session(state, session).await;
    let invitation_closed = lan.close().await;
    let lan_end = if !lan_closed {
        Err("lan_cleanup_uncertain")
    } else if !delivery_drained {
        Err("invitation_delivery_cleanup_uncertain")
    } else if !invitation_closed {
        Err("invitation_cleanup_uncertain")
    } else {
        Ok(())
    };
    let lan_end = lan_end.map_err(PublicListenFailure::CleanupUncertain);
    // An uncertain cleanup is what the host reports over a failure that left none.
    session_end.and(lan_end).and(exit)
}

/// Writes one line of the host's own output.
#[cfg(feature = "public-session")]
fn log_line(line: &str) {
    eprintln!("{line}");
}

/// Ends once a stop of the host was asked for.
#[cfg(feature = "public-session")]
async fn wait_for_stop(control: &HostControl) {
    while !control.stopping() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The line to say of `refusal`: the refusal itself where it is not the one `said` holds, and
/// none where it is, or where nothing is refused. `said` becomes `refusal`, so a refusal that
/// comes back after a bind that found none is said again.
#[cfg(feature = "public-session")]
fn new_refusal_line(said: &mut Option<String>, refusal: Option<String>) -> Option<String> {
    if *said == refusal {
        return None;
    }
    let line = refusal.clone();
    *said = refusal;
    line
}

/// Refreshes the LAN listener against the addresses Tailscale currently holds and updates
/// the published host snapshot.
#[cfg(feature = "public-session")]
async fn refresh_lan_inventory(
    state: &mut PublicState,
    tailnet: Option<&TailnetListener>,
    lan: &mut LanRuntime<Installed>,
) {
    let tailnet_addresses = tailnet
        .and_then(|bound| bound.bound_addrs().ok())
        .unwrap_or_default();
    let excluded: Vec<IpAddr> = tailnet_addresses
        .iter()
        .map(|address| address.ip())
        .collect();
    lan.refresh(&excluded, PUBLIC_PORT).await;
    let lan_addresses = lan.bound_addrs();
    state.update(|snapshot| {
        snapshot.endpoints = tailnet_addresses
            .iter()
            .map(|address| HostEndpoint {
                transport: HostTransport::Tailscale,
                address: *address,
            })
            .chain(lan_addresses.iter().map(|address| HostEndpoint {
                transport: HostTransport::Lan,
                address: *address,
            }))
            .take(32)
            .collect();
        snapshot.address = snapshot
            .endpoints
            .first()
            .map(|endpoint| endpoint.address.to_string());
        snapshot.listener = if snapshot.endpoints.is_empty() {
            "starting"
        } else {
            "listening"
        }
        .into();
    });
}

/// Takes a desktop session that has ended, and waits for the desktop to be free again.
#[cfg(feature = "public-session")]
async fn retire_session(
    state: &mut PublicState,
    handle: &DesktopHandle,
    ended: std::result::Result<Result<()>, tokio::task::JoinError>,
) -> std::result::Result<(), PublicListenFailure> {
    if matches!(
        ended,
        Ok(Err("sender_cleanup" | "session_cleanup")) | Err(_)
    ) {
        state.update(|snapshot| snapshot.occupancy = "cleanup_uncertain".into());
        state.control.request_stop();
        return Err(PublicListenFailure::CleanupUncertain(
            "session_cleanup_uncertain",
        ));
    }
    let retirement_deadline = Instant::now() + Duration::from_secs(4);
    while !matches!(handle.phase(), DesktopPhase::Waiting) {
        if handle.has_failed() || Instant::now() >= retirement_deadline {
            state.control.request_stop();
            return Err(PublicListenFailure::CleanupUncertain(
                "desktop_session_cleanup_failed",
            ));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state.update(|snapshot| snapshot.occupancy = "vacant".into());
    Ok(())
}

/// Waits a while for the desktop session of a host that stops to end.
#[cfg(feature = "public-session")]
async fn drain_session(
    state: &mut PublicState,
    session: Option<tokio::task::JoinHandle<Result<()>>>,
) -> std::result::Result<(), PublicListenFailure> {
    let Some(mut session) = session else {
        return Ok(());
    };
    state.update(|snapshot| snapshot.occupancy = "draining".into());
    match tokio::time::timeout(Duration::from_secs(8), &mut session).await {
        Ok(Ok(Err("sender_cleanup" | "session_cleanup"))) | Ok(Err(_)) => Err(
            PublicListenFailure::CleanupUncertain("session_cleanup_uncertain"),
        ),
        Ok(_) => Ok(()),
        Err(_) => {
            session.abort();
            let _ = session.await;
            Err(PublicListenFailure::CleanupUncertain(
                "session_cleanup_timeout",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that listens on LAN, with its grants and its desktop ready and nobody in.
    #[cfg(feature = "public-session")]
    fn ready() -> HostSnapshot {
        HostSnapshot {
            endpoints: vec![HostEndpoint {
                transport: HostTransport::Lan,
                address: "192.0.2.1:49379".parse().unwrap(),
            }],
            address: Some("192.0.2.1:49379".into()),
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            desktop: "verification_pending".into(),
            occupancy: "vacant".into(),
            ..HostSnapshot::default()
        }
    }

    #[cfg(feature = "public-session")]
    #[test]
    fn public_status_requires_verified_desktop_vacancy_and_bound_listener() {
        let mut snapshot = ready();
        assert!(public_available(&snapshot));
        snapshot.endpoints.clear();
        assert!(!public_available(&snapshot));
        snapshot.endpoints.push(HostEndpoint {
            transport: HostTransport::Lan,
            address: "192.0.2.1:49379".parse().unwrap(),
        });
        for occupancy in ["admitting", "in_use", "draining", "cleanup_uncertain"] {
            snapshot.occupancy = occupancy.into();
            assert!(!public_available(&snapshot));
        }
        snapshot.occupancy = "vacant".into();
        snapshot.desktop = "operation_failed".into();
        assert!(!public_available(&snapshot));
        snapshot.desktop = "verification_pending".into();
        snapshot.listener = "starting".into();
        assert!(!public_available(&snapshot));
    }

    /// A host runs only `direct` sessions (issue 402), so one that serves none now (every host
    /// built without `linux-direct-session`, which every release build is, and one off the
    /// development channel whose identity has not opened) is available to no viewer: its status
    /// says that it serves none, not that its desktop was not checked, and a desktop that
    /// failed still says so. The answer to the timing question any device on the network may
    /// ask goes by it too.
    #[cfg(feature = "public-session")]
    #[test]
    fn a_host_is_available_only_while_it_serves_a_direct_session() {
        let serving = wire_status(&ready(), true);
        assert!(serving.available());
        let serving_none = wire_status(&ready(), false);
        assert!(!serving_none.available());
        assert_eq!(serving_none.desktop, "not_served");
        let mut failed = ready();
        failed.desktop = "operation_failed".into();
        assert_eq!(wire_status(&failed, false).desktop, "operation_failed");
        let mut unpaired = rdx_session::lan::timing::UnpairedAvailability::default();
        assert!(unpaired.answer(&serving, false).available);
        assert!(!unpaired.answer(&serving_none, false).available);
    }

    /// A refusal is said once, and again only when it changes. A lookup that still finds the
    /// same refusal says nothing, one that finds none clears the record without a line, and
    /// the same refusal after a bind that found none is said again.
    #[cfg(feature = "public-session")]
    #[test]
    fn a_refusal_line_is_said_once_and_again_only_when_it_changes() {
        let mut said = None;
        let line = || Some("RDX does not use /usr/bin/tailscale: it is refused.".to_owned());
        assert_eq!(new_refusal_line(&mut said, line()), line());
        assert_eq!(new_refusal_line(&mut said, line()), None);
        assert_eq!(new_refusal_line(&mut said, None), None);
        assert_eq!(said, None);
        assert_eq!(new_refusal_line(&mut said, line()), line());
        let other = Some("RDX does not use /snap/bin/tailscale: it is refused.".to_owned());
        assert_eq!(new_refusal_line(&mut said, other.clone()), other);
    }

    #[cfg(feature = "public-session")]
    #[test]
    fn invitation_nonce_replay_is_bounded() {
        let now = Instant::now();
        let mut requests = InvitationRequests::default();
        for index in 0..64 {
            let nonce = format!("{index:064x}");
            assert!(requests.accept(&nonce, now));
            assert!(!requests.accept(&nonce, now));
        }
        assert!(!requests.accept(&"e".repeat(64), now));
        assert!(requests.accept(&"e".repeat(64), now + Duration::from_secs(135)));
    }
}
