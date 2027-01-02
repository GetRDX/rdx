use crate::audio_setting::{self, AudioRuntime, Sharing, SoundSession};
use crate::cursor_session::Sample;
use crate::direct_paths::Routes;
use crate::direct_session::Stop;
use crate::guest_windows::{GuestLinks, ScreenClaim};
use crate::identity_retry::IdentityRetry;
use crate::lan_runtime::{Installed, LanRuntime};
use crate::media_route::{self, MediaRuntime};
use crate::mic_setting::MicSession;
use crate::tailscale_lookup::{LookupReport, CLEAR_WAIT};
use crate::windows_direct;
use crate::windows_notice::ViewingNotice;
use rdx_control::{
    connect_bootstrap, HostEndpoint, HostSnapshot, HostTransport, PairingAvailability,
    WindowsHostControl, WindowsStopCause, PUBLIC_PORT,
};
use rdx_host::windows_capture::WindowsCaptureFrames;
use rdx_input::cursor::CursorImage;
use rdx_session::access::{AccessEnd, HostLookup, LanSetting, LookupSaved, MediaSetting};
use rdx_session::lan::timing::{TimingAnswer, UnpairedAvailability};
use rdx_session::lan::{HostIdentity, LanIngress, LanListenerError};
use rdx_session::{
    AuthenticatedIntent, AvailabilityClock, Error as SessionError, HostStatus, PeerIdentity,
    PendingRequest, Session, TailnetListener, TailnetRefresh, Transport,
};
use rdx_win_desktop::cursor::CursorBitmap;
use rdx_win_desktop::PublicDesktopIdentity;
use rdx_words::viewing::{self, Viewer};
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant as TokioInstant, MissedTickBehavior};

type Result<T> = std::result::Result<T, &'static str>;
type RefreshRequest = Pin<Box<dyn Future<Output = TailnetUpdate> + Send>>;
/// The save of what the host's report says of its Tailscale lookup.
type SaveLookup = Box<dyn Fn(Option<HostLookup>) -> LookupSaved + Send + Sync>;

enum TailnetUpdate {
    Bound(std::result::Result<Box<TailnetListener>, rdx_session::Error>),
    Refreshed(std::result::Result<TailnetRefresh, rdx_session::Error>),
}

const STOP_POLL: Duration = Duration::from_millis(100);
const CLEANUP_LIMIT: Duration = Duration::from_secs(35);
pub(crate) const CAPTURE_START_LIMIT: Duration = Duration::from_secs(5);
pub(crate) const CAPTURE_STOP_LIMIT: Duration = Duration::from_secs(8);
const FIRST_FRAME_LIMIT: Duration = Duration::from_secs(5);
pub(crate) const INPUT_STOP_LIMIT: Duration = Duration::from_secs(8);
const PREFLIGHT_INTERVAL: Duration = Duration::from_secs(15);
const PREFLIGHT_RETRY: Duration = Duration::from_secs(5);
const PREFLIGHT_FRESHNESS: Duration = Duration::from_secs(30);
const PREFLIGHT_RUN_LIMIT: Duration = Duration::from_secs(20);
const REFRESH_INTERVAL: Duration = rdx_host::tailscale_policy::TAILNET_CLI_REFRESH_INTERVAL;
const REFRESH_LIMIT: Duration = rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT;
/// Consecutive tailnet `Error::Io` failures before dropping and rebinding the listener.
const TAILNET_IO_REBIND_THRESHOLD: u32 = 8;

/// Exponential backoff between tailnet `admit_next_signed` `Error::Io` failures
/// (`50 ms`, `100 ms`, `200 ms`, ..., capped at `1 s`) so a broken listener socket
/// or `EMFILE`/`ENFILE` never spins the admission loop at 100% CPU.
fn tailnet_io_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.saturating_sub(1).min(5);
    Duration::from_millis(50u64 << shift).min(Duration::from_secs(1))
}
/// How long an incoming reconnect from the same verified peer waits for its stale session to drain
/// before replying busy.
const SAME_PEER_TAKEOVER_WAIT: Duration = Duration::from_secs(4);
/// How long the host waits for a look for its Tailscale program, which its loop waits for.
/// One that takes longer says nothing new; the look goes on away from the loop and ends with
/// what it asked.
const LOOKUP_LIMIT: Duration = rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT;
/// How long a host that is stopping waits for the save of the devices it refused last. That
/// waits for the disk, and nothing that stops the host should wait long with it.
const ASKED_SAVE_WAIT: Duration = Duration::from_secs(1);
/// How long a host that is stopping waits for a pairing code that is on its way to the
/// command that asked for it.
const DELIVERY_LIMIT: Duration = Duration::from_secs(6);
/// What the host says once in its own output when the setting turned LAN hosting off and
/// the system has not taken the host's announcement back. It names nothing of this computer.
const STILL_ANNOUNCED: &str = "RDX stopped listening on this network, but its LAN announcement \
    was not taken back yet. RDX asks again until it is.";

pub(crate) fn run(bootstrap: &str, proof: &str, port: u16) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "runtime")?;
    let local = tokio::task::LocalSet::new();
    let lease = connect_bootstrap(bootstrap, proof, Instant::now() + Duration::from_secs(5))
        .map_err(|_| "bootstrap")?;
    let control =
        WindowsHostControl::start_foreground(lease, proof, snapshot("starting", "vacant"))
            .map_err(|_| "host_control")?;
    let result = local.block_on(&runtime, async move {
        let instance = control.instance().clone();
        // Whether this host may run sessions without a WebRTC peer is settled once, as it
        // starts (the Windows Direct host design, §4.1): the build, the channel, the
        // preference and an encoder (a hardware H.264 one, or Microsoft's software one where
        // none is found), as a macOS host settles it. Such a host
        // goes by the saved "keep media inside Tailscale" setting; any other host says nothing
        // of that setting, so a host without an encoder never says that it follows it. Every
        // host opens its identity (below). The encoder's answer is the process's own,
        // found once (`DirectEncoder::available`).
        let routes = Routes::new();
        let serves_direct = crate::direct_media::serves_direct_sessions();
        let mut media = serves_direct.then(|| {
            let places = media_route::Installed::new(instance.clone());
            MediaRuntime::new(places, Arc::clone(&routes))
        });
        // The host says what is true as it starts, without reading the setting first: it
        // has put nothing wider in effect, so it keeps media inside Tailscale.
        let media_word = media.as_ref().map(MediaRuntime::word);
        let media_setting = media_word.map_or(MediaSetting::NotFollowed, MediaSetting::Followed);
        // Whether capture opens is asked beside the report's first save, not after it: a
        // command gives a host two seconds from its first answer to say its word on sound.
        let sound_probe = serves_direct.then(|| tokio::spawn(windows_direct::can_share_sound()));
        // A command on this computer tells this host from an older one, which lets in every
        // device of the owner, by this report. It is there before any device is answered
        // over Tailscale, and before any session without a WebRTC peer: the listener is
        // bound further down. The report also says that this host goes by the saved LAN
        // hosting setting while it runs, and that it offers none yet.
        let is_announced =
            rdx_session::access::announce_with(&instance, LanSetting::Followed, media_setting)
                .await;
        if !is_announced {
            eprintln!("{}", rdx_session::access::REPORT_NOT_SAVED);
        }
        if let (Some(media), Some(word)) = (&mut media, media_word) {
            media.announced(word, is_announced);
        }
        // The host's word on sound comes next, before it listens (§4.10), from a host that
        // can share sound: one that serves `direct` sessions, built with the codec, whose
        // capture opened as it started. It shares none until it has read the setting and said
        // `on`, and the runtime then turns beside this loop. Any other host says nothing of
        // the setting, so a command says that it does not follow it. A probe that did not
        // finish counts as capture that did not open.
        let can_share = match sound_probe {
            Some(probe) => probe.await.unwrap_or(false),
            None => false,
        };
        let sound = if can_share {
            let sharing = Sharing::new();
            let mut audio = AudioRuntime::new(
                audio_setting::Installed::new(instance.clone()),
                Arc::clone(&sharing),
            );
            audio.announce(AUDIO_ANNOUNCE_WAIT).await;
            let turns = tokio::spawn(async move {
                loop {
                    audio.poll().await;
                    tokio::time::sleep(AUDIO_TURN).await;
                }
            });
            Some(HostSound { sharing, turns })
        } else {
            None
        };
        // The identity is opened before the host listens on Tailscale. Every host signs its
        // answers over Tailscale with it, which is what a viewer that pinned its key believes
        // it by.
        let identity = windows_direct::open_identity().await;
        // The commands on this computer draw the code-free QR code of the key this host signs
        // with from its word, saved before it listens on Tailscale, as a macOS host saves it.
        // One not saved draws no such code and lets nothing in, so the host hosts all the
        // same, and this host keeps no log to say it in. The code is for the phone, which
        // joins only a host that runs sessions without a WebRTC peer.
        let key = identity
            .as_ref()
            .filter(|_| serves_direct)
            .map(HostIdentity::public_key);
        let _ = rdx_session::access::announce_host_key(&instance, key).await;
        let reported = instance.clone();
        let save_lookup: SaveLookup = Box::new(move |lookup| {
            rdx_session::access::report_tailscale_program(&reported, lookup)
        });
        // LAN hosting starts the way it is turned on later: beside the loop. A device on
        // Tailscale is answered while the pairing store is still being opened. With LAN
        // hosting off, the store is never opened and nothing listens or announces on LAN.
        let lan = LanRuntime::new(Installed::new(instance), is_announced);
        let tailnet = tokio::time::timeout(REFRESH_LIMIT, TailnetListener::bind(port))
            .await
            .ok()
            .and_then(std::result::Result::ok);
        let mut tailnet = tailnet;
        let mut source_said = None;
        if let Some(listener) = &mut tailnet {
            say_tailscale_source(&mut source_said, listener.tailscale_source());
            say_held_addresses(listener);
        }
        // Guest links are answered from here on (builds with `guest-links`).
        let guest = GuestLinks::start(&control);
        HostRuntime {
            control,
            guest,
            notice: ViewingNotice::start(),
            session_viewer: None,
            peer_session: None,
            tailnet_changes: tailnet.as_ref().map(TailnetListener::changes),
            tailnet,
            source_said,
            refusal_said: None,
            lookup: LookupReport::new(save_lookup),
            is_held_back_said: false,
            lan,
            pairing: PairingAvailability::Closed,
            port,
            session: None,
            availability: AvailabilityClock::default(),
            unpaired: UnpairedAvailability::default(),
            unpaired_reading: None,
            readiness: WindowsReadiness::default(),
            direct: DirectHosting {
                serves: serves_direct,
                identity_retry: identity
                    .is_none()
                    .then(|| IdentityRetry::after_failure(std::time::Instant::now())),
                identity,
                media,
                routes,
                sound,
            },
        }
        .run()
        .await
    });
    drop(local);
    // A stalled native capture worker must not hold up the host's failure exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// Says which of the two this host asks its Tailscale through, `tailscale source=api` or
/// `tailscale source=cli`: once, when it first listens on Tailscale, and again only where a
/// later bind chose the other, since the choice is made anew at every bind and held while
/// the listener stays bound. `said` is what was said last. The line is a word and no path.
fn say_tailscale_source(
    said: &mut Option<rdx_session::TailscaleSource>,
    source: rdx_session::TailscaleSource,
) {
    if *said == Some(source) {
        return;
    }
    eprintln!("{}", source.line());
    *said = Some(source);
}

/// Says once, in the host's own output, each Tailscale address of this computer that another
/// program holds, which the host does not listen on, as the macOS host does.
fn say_held_addresses(listener: &mut TailnetListener) {
    for address in listener.newly_held() {
        eprintln!("{}", rdx_session::held_address_notice(address));
    }
}

/// Looks for the Tailscale program again once this host does not listen on Tailscale, away
/// from this thread, which serves connections. Says why it does not, when the reason is a
/// `tailscale.exe` it will not ask, as the macOS host does: once, and again only when the
/// line changes. `said` is what was said last. The line names the program with the profile
/// folder as `~`.
///
/// Gives what the host's report is to say of it: the word where the lookup gave no program to
/// ask, None where it found one. A lookup that could not be run, or did not end within
/// [`LOOKUP_LIMIT`], gives nothing, and says nothing new.
async fn look_again(said: &mut Option<String>) -> Option<Option<HostLookup>> {
    let looking = tokio::task::spawn_blocking(rdx_session::find_local_tailscale);
    let found = tokio::time::timeout(LOOKUP_LIMIT, looking).await;
    let none = found.ok()?.ok()?.err();
    let refusal = none
        .as_ref()
        .and_then(rdx_session::NoLocalTailscale::refusal);
    if refusal != *said {
        if let Some(line) = &refusal {
            eprintln!("{line}");
        }
        *said = refusal;
    }
    Some(none.as_ref().and_then(HostLookup::of))
}

/// Waits for the local Tailscale's next tick. Without a listener nothing ticks.
async fn changed(changes: &mut Option<rdx_session::Changes>) {
    match changes {
        Some(changes) => changes.changed().await,
        None => std::future::pending().await,
    }
}

struct HostRuntime {
    control: WindowsHostControl,
    /// The guest links asked of this host over its control pipe, and the screen they share.
    guest: GuestLinks,
    /// The notice on this computer's screen while it is viewed through RDX.
    notice: ViewingNotice,
    /// Who the owner's session in `session` comes from, while there is one.
    session_viewer: Option<Viewer>,
    /// The number of the open session in the saved peer record, said beside `in_use`.
    peer_session: Option<u64>,
    tailnet: Option<TailnetListener>,
    /// The local Tailscale's word that something may have changed, for as long as the
    /// listener stays bound: a reason to ask for this computer's addresses now and not at
    /// the next timed pass. It carries nothing, and the timed pass goes on without it.
    tailnet_changes: Option<rdx_session::Changes>,
    /// Which of the two this host last said it asks its Tailscale through.
    source_said: Option<rdx_session::TailscaleSource>,
    /// The line this host last said of a `tailscale.exe` it does not ask.
    refusal_said: Option<String>,
    /// What this host's report says of the Tailscale program its lookup gave it, which a
    /// command on this computer can judge otherwise: it is said while this host does not
    /// listen on Tailscale, and taken back before it listens there.
    lookup: LookupReport<SaveLookup>,
    /// Whether this host said that it does not listen on Tailscale yet because its report
    /// could not be put right, since it last listened there.
    is_held_back_said: bool,
    /// LAN hosting, which goes by the saved setting for as long as the host runs.
    lan: LanRuntime<Installed>,
    /// What the host last found that commands on this computer are told about pairing.
    pairing: PairingAvailability,
    port: u16,
    session: Option<SessionWorker>,
    availability: AvailabilityClock,
    /// What a device that has not paired is told of the host's availability, which never
    /// counts sessions: kept beside `availability`, which a paired viewer's status reads.
    unpaired: UnpairedAvailability,
    /// The status and hold that the host's last turn noted for `unpaired`, which the timing
    /// answer is given from: a loop that stalls for a moment does not change what it says.
    unpaired_reading: Option<(HostStatus, bool)>,
    readiness: WindowsReadiness,
    direct: DirectHosting,
}

/// What a host that runs sessions without a WebRTC peer keeps beside its loop.
struct DirectHosting {
    /// Settled once as the host starts: whether it answers `direct`.
    serves: bool,
    /// The key it signs its answers over Tailscale with, while it holds one. Every host
    /// holds it, whether or not it answers `direct`.
    identity: Option<HostIdentity>,
    /// The retries of an identity that did not open as the host started, until one opens it.
    identity_retry: Option<IdentityRetry>,
    /// The saved route setting as the host follows it; None in a host that serves no
    /// `direct` session.
    media: Option<MediaRuntime<media_route::Installed>>,
    /// The addresses its sessions are offered, by that setting.
    routes: Arc<Routes>,
    /// The saved sound setting as the host follows it; None in a host that shares no sound.
    sound: Option<HostSound>,
}

/// The sound setting in a host that shares sound (§4.10): what its sessions go by, and the
/// task that turns the setting's runtime beside the loop.
struct HostSound {
    sharing: Arc<Sharing>,
    turns: tokio::task::JoinHandle<()>,
}

/// How long a host that starts waits for its first word on sound to be saved before it
/// listens without, as a macOS host does.
const AUDIO_ANNOUNCE_WAIT: Duration = Duration::from_secs(1);

/// How often the sound setting's runtime takes its turn.
const AUDIO_TURN: Duration = Duration::from_millis(20);

enum Event {
    Stop,
    Intent(std::result::Result<AuthenticatedIntent, rdx_session::Error>),
    Lan(std::result::Result<LanIngress, rdx_session::lan::LanListenerError>),
    SessionFinished(std::result::Result<SessionReceipt, oneshot::error::RecvError>),
    /// A refresh is due: by the clock, or because the local Tailscale ticked.
    RefreshTick {
        is_timed: bool,
    },
    Refreshed(TailnetUpdate),
    /// Tailnet listener `Error::Io` backoff elapsed and admission may resume.
    TailnetRetry,
    /// The host's own turn, which was due at this instant.
    Poll(TokioInstant),
}

impl HostRuntime {
    async fn run(mut self) -> Result<()> {
        let result = self.serve().await;
        self.guest.stop().await;
        if let Some(sound) = self.direct.sound.take() {
            sound.turns.abort();
            let _ = sound.turns.await;
        }
        if let Some(listener) = &mut self.tailnet {
            listener.cancel_admissions();
        }
        self.lan.cancel_admissions();
        let preflight_closed = self.readiness.close().await;
        // Each part of the LAN close is confirmed by itself, also one that turning LAN
        // hosting off had started and not finished. The store stays open until the desktop
        // session has ended: one that joined over LAN rests on it.
        let mut lan = self.lan.stop();
        let lan_closed = lan.listener_closed().await;
        let delivery_drained = lan.delivery_drained(DELIVERY_LIMIT).await;
        let cleanup = close_session(&mut self.session).await;
        let invitation_closed = lan.close().await;
        // The devices refused in the last minute wait for a timer that ends with the runtime.
        // They are saved before the stop is confirmed: a host that starts after that saves
        // the same list.
        rdx_session::access::flush(ASKED_SAVE_WAIT).await;
        let stop_cause = self.control.stop_cause();
        let success = result.is_ok()
            && cleanup.is_ok()
            && preflight_closed.is_ok()
            && invitation_closed
            && lan_closed
            && delivery_drained
            && !matches!(
                stop_cause,
                Some(WindowsStopCause::LeaseLost | WindowsStopCause::ControlFailed)
            );
        let occupancy = if cleanup.is_err()
            || preflight_closed.is_err()
            || matches!(result, Err("session_cleanup_uncertain"))
        {
            "cleanup_uncertain"
        } else {
            "vacant"
        };
        let listener = if success { "stopped" } else { "failed" };
        let confirmed = self
            .control
            .finish_with_outcome(success, snapshot(listener, occupancy))
            .map_err(|_| "control_cleanup")?;
        if !success || !confirmed {
            return Err(result
                .err()
                .or(cleanup.err())
                .or(preflight_closed.err())
                .unwrap_or({
                    if !lan_closed {
                        "lan_cleanup_uncertain"
                    } else if !delivery_drained {
                        "invitation_delivery_uncertain"
                    } else if !invitation_closed {
                        "invitation_cleanup_uncertain"
                    } else if matches!(stop_cause, Some(WindowsStopCause::LeaseLost)) {
                        "host_lease_lost"
                    } else if matches!(stop_cause, Some(WindowsStopCause::ControlFailed)) {
                        "host_control_failed"
                    } else {
                        "host_cleanup_unconfirmed"
                    }
                }));
        }
        Ok(())
    }

    async fn serve(&mut self) -> Result<()> {
        self.publish("vacant")?;
        // A host that could not listen on Tailscale as it started says why at once, and not
        // only after the first bind that the loop tries again.
        if self.tailnet.is_none() {
            self.say_lookup().await;
        }
        let mut refresh_at = TokioInstant::now()
            + match &self.tailnet {
                Some(listener) => rdx_host::tailscale_policy::tailnet_refresh_interval(
                    listener.has_live_changes(),
                ),
                None => REFRESH_INTERVAL,
            };
        let mut lan_refresh_at = TokioInstant::now() + REFRESH_INTERVAL;
        let mut bind_failures = 0u32;
        let mut tailnet_io_errors = 0u32;
        let mut tailnet_backoff_until: Option<TokioInstant> = None;
        let mut refresh: Option<RefreshRequest> = None;
        // Whether the refresh under way is a timed one. One that a tick caused and that
        // gets no answer is no failure of the listener's
        // (`TailnetListener::tick_refresh_failed`), and it leaves the timed pass where it was.
        let mut is_timed_refresh = true;
        // The host's own turn (readiness, availability, what a device that has not paired is
        // told) comes every 100 ms whatever else arrives. Made once, the timer is not set back
        // by an event, so peer traffic (a flood of timing questions, which any device on the
        // network may ask) cannot keep the turn from coming.
        let mut poll = tokio::time::interval(Duration::from_millis(100));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            if self.control.stop_cause().is_some() {
                return Ok(());
            }
            self.follow_lan().await?;
            self.follow_direct().await;
            if let Some(request) = self.control.take_invitation_request() {
                // One code is on its way at a time. A request that meets one is dropped,
                // which ends its wait.
                if !self.lan.is_delivering() {
                    self.lan.invite(request).await;
                }
            }
            self.answer_forget().await;
            self.answer_starts_reset().await;
            self.control
                .set_pairing_limit(self.lan.pairing_limit().await);
            let tailnet_ready = self.tailnet.is_some()
                && tailnet_backoff_until.is_none_or(|until| TokioInstant::now() >= until);
            let tailnet_retry_at = self
                .tailnet
                .as_ref()
                .and(tailnet_backoff_until)
                .filter(|_| !tailnet_ready);
            let event = if let Some(worker) = self.session.as_mut() {
                tokio::select! {
                    _ = wait_for_stop(&self.control) => Event::Stop,
                    intent = async { self.tailnet.as_mut().unwrap().admit_next_signed(self.control.instance(), self.direct.identity.as_ref()).await }, if tailnet_ready => Event::Intent(intent),
                    _ = async { tokio::time::sleep_until(tailnet_retry_at.unwrap()).await }, if tailnet_retry_at.is_some() => Event::TailnetRetry,
                    intent = self.lan.next(self.control.instance()) => Event::Lan(intent),
                    receipt = &mut worker.completed => Event::SessionFinished(receipt),
                    _ = tokio::time::sleep_until(refresh_at), if refresh.is_none() => Event::RefreshTick { is_timed: true },
                    _ = changed(&mut self.tailnet_changes), if refresh.is_none() => Event::RefreshTick { is_timed: false },
                    result = async { refresh.as_mut().expect("guarded refresh request").await }, if refresh.is_some() => Event::Refreshed(result),
                    due = poll.tick() => Event::Poll(due),
                }
            } else {
                tokio::select! {
                    _ = wait_for_stop(&self.control) => Event::Stop,
                    intent = async { self.tailnet.as_mut().unwrap().admit_next_signed(self.control.instance(), self.direct.identity.as_ref()).await }, if tailnet_ready => Event::Intent(intent),
                    _ = async { tokio::time::sleep_until(tailnet_retry_at.unwrap()).await }, if tailnet_retry_at.is_some() => Event::TailnetRetry,
                    intent = self.lan.next(self.control.instance()) => Event::Lan(intent),
                    _ = tokio::time::sleep_until(refresh_at), if refresh.is_none() => Event::RefreshTick { is_timed: true },
                    _ = changed(&mut self.tailnet_changes), if refresh.is_none() => Event::RefreshTick { is_timed: false },
                    result = async { refresh.as_mut().expect("guarded refresh request").await }, if refresh.is_some() => Event::Refreshed(result),
                    due = poll.tick() => Event::Poll(due),
                }
            };
            if matches!(event, Event::Intent(Ok(_))) {
                tailnet_io_errors = 0;
                tailnet_backoff_until = None;
            }
            match event {
                Event::Stop => return Ok(()),
                Event::Poll(due) => {
                    note_late_turn(due);
                    self.lookup.follow().await;
                    let listening = self.listener_ready();
                    let is_guest_in = self.guest.holds_screen();
                    self.readiness
                        .tick(self.session.is_some() || !listening || is_guest_in)
                        .await?;
                    if is_guest_in {
                        self.readiness.yield_to(self.guest.screen_identity());
                    }
                    let ready = listening
                        && self.session.is_none()
                        && self.readiness.available()
                        && self.readiness.input_ready()
                        && self.serves_direct_now();
                    self.availability.sample(ready);
                    self.note_unpaired();
                    let lan_refreshed = if TokioInstant::now() >= lan_refresh_at {
                        self.refresh_lan().await;
                        lan_refresh_at = TokioInstant::now() + REFRESH_INTERVAL;
                        true
                    } else {
                        false
                    };
                    let pairing = self.lan.pairing().await;
                    let has_guest_changed = self.guest.take_change();
                    if lan_refreshed || pairing != self.pairing || has_guest_changed {
                        self.pairing = pairing;
                        self.publish(self.occupancy())?;
                    }
                    self.follow_notice();
                }
                Event::RefreshTick { is_timed } => {
                    is_timed_refresh = is_timed;
                    self.refresh_lan().await;
                    lan_refresh_at = TokioInstant::now() + REFRESH_INTERVAL;
                    self.publish(self.occupancy())?;
                    refresh = Some(if let Some(listener) = &self.tailnet {
                        let request = listener.refresh_request();
                        Box::pin(async move {
                            TailnetUpdate::Refreshed(
                                tokio::time::timeout(REFRESH_LIMIT, request)
                                    .await
                                    .unwrap_or(Err(SessionError::IdentityTimeout)),
                            )
                        })
                    } else {
                        let port = self.port;
                        Box::pin(async move {
                            TailnetUpdate::Bound(
                                tokio::time::timeout(REFRESH_LIMIT, TailnetListener::bind(port))
                                    .await
                                    .unwrap_or(Err(SessionError::IdentityTimeout))
                                    .map(Box::new),
                            )
                        })
                    });
                }
                Event::Refreshed(result) => {
                    refresh = None;
                    // Same policy as the macOS host: one slow identity poll keeps the
                    // listener, and a missing Tailscale is retried with bounded backoff.
                    match result {
                        TailnetUpdate::Bound(Ok(listener)) => {
                            self.listen_on(*listener, &mut bind_failures).await;
                            tailnet_io_errors = 0;
                            tailnet_backoff_until = None;
                        }
                        TailnetUpdate::Refreshed(Ok(addresses)) => {
                            if self.tailnet.as_mut().is_none_or(|listener| {
                                listener.apply_refresh(addresses, self.port).is_err()
                            }) {
                                self.tailnet = None;
                            }
                            if let Some(listener) = &mut self.tailnet {
                                say_held_addresses(listener);
                            }
                        }
                        TailnetUpdate::Refreshed(Err(error)) => {
                            let failed = |listener: &mut TailnetListener| {
                                if is_timed_refresh {
                                    listener.refresh_failed(error)
                                } else {
                                    listener.tick_refresh_failed(error)
                                }
                            };
                            if self
                                .tailnet
                                .as_mut()
                                .is_none_or(|listener| failed(listener).is_err())
                            {
                                self.tailnet = None;
                            }
                        }
                        TailnetUpdate::Bound(Err(_)) => {
                            self.tailnet = None;
                            bind_failures = bind_failures.saturating_add(1);
                            self.say_lookup().await;
                        }
                    }
                    self.tailnet_changes = match (&self.tailnet, self.tailnet_changes.take()) {
                        (Some(_), Some(changes)) => Some(changes),
                        (Some(listener), None) => Some(listener.changes()),
                        (None, _) => None,
                    };
                    if self.tailnet.is_none() {
                        tailnet_io_errors = 0;
                        tailnet_backoff_until = None;
                    }
                    self.refresh_lan().await;
                    lan_refresh_at = TokioInstant::now() + REFRESH_INTERVAL;
                    // A refresh that a tick asked for does not move the timed pass, unless
                    // it left the host without a listener to bind again.
                    if is_timed_refresh || self.tailnet.is_none() {
                        refresh_at = TokioInstant::now()
                            + match &self.tailnet {
                                Some(listener) => {
                                    rdx_host::tailscale_policy::tailnet_refresh_interval(
                                        listener.has_live_changes(),
                                    )
                                }
                                None => TailnetListener::bind_retry_delay(bind_failures),
                            };
                    }
                    self.publish(self.occupancy())?;
                }
                Event::TailnetRetry => {
                    tailnet_backoff_until = None;
                }
                Event::SessionFinished(receipt) => {
                    self.retire_session(receipt).await?;
                }
                Event::Intent(Err(SessionError::Io)) => {
                    tailnet_io_errors = tailnet_io_errors.saturating_add(1);
                    if tailnet_io_errors >= TAILNET_IO_REBIND_THRESHOLD {
                        log_line("tailnet_listener fault=persistent_io_error action=rebind");
                        self.tailnet = None;
                        self.tailnet_changes = None;
                        tailnet_io_errors = 0;
                        tailnet_backoff_until = None;
                        refresh_at = TokioInstant::now();
                        self.publish(self.occupancy())?;
                    } else {
                        tailnet_backoff_until =
                            Some(TokioInstant::now() + tailnet_io_backoff(tailnet_io_errors));
                    }
                }
                // A failed admission ends only that connection; address changes are
                // handled by the periodic refresh, as on the macOS host.
                Event::Intent(Err(_)) => {
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                }
                Event::Lan(Err(error)) => {
                    // Peer input ends only its own connection. After a failure of the
                    // listener or of an admission worker the host listens anew at a refresh
                    // after that listener's close has ended, as it always did. A local
                    // store failure ends LAN hosting.
                    let has_changed = match &error {
                        LanListenerError::WorkerFailed | LanListenerError::ListenerFailed => {
                            self.lan.start_over()
                        }
                        LanListenerError::Ingress(_) => self.lan.fail(&error),
                    };
                    if has_changed {
                        self.pairing = self.lan.pairing().await;
                        self.publish(self.occupancy())?;
                    }
                }
                Event::Lan(Ok(LanIngress::Timing(request))) => {
                    let _ = request
                        .respond(self.control.instance().clone(), self.unpaired_answer())
                        .await;
                }
                Event::Lan(Ok(LanIngress::PairingHandled(_))) => {}
                Event::Intent(Ok(intent))
                | Event::Lan(Ok(LanIngress::AuthenticatedIntent(intent))) => {
                    if self.control.stop_cause().is_some() {
                        return Ok(());
                    }
                    match intent {
                        // One application's window (the app-stream design): the list goes off
                        // this loop, as a macOS host answers it.
                        AuthenticatedIntent::Status(request)
                            if request.is_apps()
                                && windows_direct::lists_apps(self.direct.serves) =>
                        {
                            windows_direct::answer_apps(request);
                        }
                        AuthenticatedIntent::Status(request) if request.is_thumbnail() => {
                            let none = self.remote_status();
                            crate::thumbnail::answer(request, none, log_line);
                        }
                        AuthenticatedIntent::Status(request) if request.maintenance().is_some() => {
                            let instance = self.control.instance().clone();
                            crate::maintenance::answer(request, instance);
                        }
                        AuthenticatedIntent::Status(request) => {
                            let status = self.remote_status();
                            tokio::select! {
                                _ = wait_for_stop(&self.control) => return Ok(()),
                                _ = request.status(status) => {}
                            }
                        }
                        AuthenticatedIntent::Desktop(request) if self.session.is_some() => {
                            let is_same_peer = self
                                .session
                                .as_ref()
                                .is_some_and(|worker| &worker.peer == request.peer_identity());
                            if !is_same_peer {
                                tokio::select! {
                                    _ = wait_for_stop(&self.control) => return Ok(()),
                                    _ = request.busy() => {}
                                }
                            } else {
                                if let Some(worker) = &self.session {
                                    worker.request_end();
                                }
                                let finished = tokio::select! {
                                    _ = wait_for_stop(&self.control) => return Ok(()),
                                    result = tokio::time::timeout(
                                        SAME_PEER_TAKEOVER_WAIT,
                                        &mut self.session.as_mut().expect("active session").completed,
                                    ) => result,
                                };
                                match finished {
                                    Ok(receipt) => {
                                        self.retire_session(receipt).await?;
                                        self.admit_desktop(request).await?;
                                    }
                                    Err(_) => {
                                        tokio::select! {
                                            _ = wait_for_stop(&self.control) => return Ok(()),
                                            _ = request.busy() => {}
                                        }
                                    }
                                }
                            }
                        }
                        AuthenticatedIntent::Desktop(request) => {
                            self.admit_desktop(request).await?;
                        }
                    }
                }
            }
        }
    }

    async fn retire_session(
        &mut self,
        receipt: std::result::Result<SessionReceipt, oneshot::error::RecvError>,
    ) -> Result<()> {
        // What ran late before the session ended is said before its end is.
        say_slow_lan_work();
        let mut worker = self.session.take().expect("completed session worker");
        self.session_viewer = None;
        self.peer_session = None;
        self.follow_notice();
        rdx_session::access::note_left(self.control.instance());
        let exited = worker
            .join_until(TokioInstant::now() + Duration::from_secs(1))
            .await;
        match receipt {
            Ok(SessionReceipt::Clean {
                run,
                access_end,
                submitted_frames,
            }) if exited => {
                if let Some(end) = access_end {
                    eprintln!("{}", access_end_line(end));
                } else if let Err(error) = run {
                    eprintln!("Experimental Windows video session ended: {error}");
                } else {
                    eprintln!(
                        "Experimental Windows video session closed after {submitted_frames} submitted frames"
                    );
                }
                self.guest.owner_left();
                self.publish("vacant")?;
                Ok(())
            }
            Ok(_) | Err(_) => Err("session_cleanup_uncertain"),
        }
    }

    async fn admit_desktop(&mut self, request: PendingRequest) -> Result<()> {
        self.readiness.close().await?;
        // The owner comes before a guest: none is let in from here, and a
        // guest's capture is let go before the owner's session starts one.
        self.guest.owner_admitting().await;
        self.availability.sample(false);
        self.note_unpaired();
        self.publish("admitting")?;
        // As a macOS host does, the encoder is asked for at each admission;
        // on Windows its answer is the process's own, found once, so this
        // is the answer the host started with.
        let serves_direct = self.direct.serves && crate::direct_media::serves_direct_sessions();
        // Opened before the answer, so that the host does not say `off`
        // while a session it answered `audio` has not gone by that.
        let sound = self.direct.sound.as_ref().map(|sound| sound.sharing.open());
        let has_sound = sound.is_some();
        let service = windows_direct::desktop_service(
            serves_direct,
            self.direct.identity.as_ref(),
            has_sound,
            false,
        );
        let session = tokio::select! {
            _ = wait_for_stop(&self.control) => return Ok(()),
            result = request.desktop(&service) => result,
        };
        match session {
            Ok(session) => {
                // Noted before the session is handed on: turning LAN
                // hosting off ends the session that joined over LAN.
                self.lan.admitted(&session);
                let routes = Arc::clone(&self.direct.routes);
                // Kept only for a session that carries sound; any other
                // holds the host's word on sound back from nothing.
                let sound = sound.filter(|_| windows_direct::carries_sound(&session));
                let joined = rdx_session::access::JoinedPeer::of(&session);
                let viewer = match session.peer_identity() {
                    PeerIdentity::Tailscale(_) => Viewer::Tailnet,
                    PeerIdentity::Lan(_) => Viewer::Lan,
                };
                self.session = Some(SessionWorker::spawn(session, routes, sound, None)?);
                self.session_viewer = Some(viewer);
                self.follow_notice();
                self.peer_session =
                    rdx_session::access::note_joined(self.control.instance(), joined);
                self.publish("in_use")?;
            }
            Err(_) => {
                self.guest.owner_left();
                self.publish("vacant")?;
            }
        }
        Ok(())
    }

    /// Shows the notice for whoever views this screen now, by the host's own state: the
    /// owner's session, then a browser's Web Connect session, then a guest's. A Disconnect
    /// chosen on it ends the owner's session as the viewer's own end would; hosting goes on.
    fn follow_notice(&mut self) {
        if self.notice.take_disconnect() {
            if let Some(worker) = &self.session {
                log_line("viewing_notice disconnect");
                worker.request_end();
            }
        }
        let owner = self.session.as_ref().and(self.session_viewer);
        let guest = self
            .guest
            .status()
            .and_then(|links| links.guest)
            .map(|guest| guest.input);
        let mic_active = self
            .session
            .as_ref()
            .is_some_and(|worker| worker.mic_active.load(Ordering::Acquire))
            || self.guest.mic_active();
        self.notice.show(
            viewing::shown(owner, self.guest.web_session(), guest),
            mic_active,
        );
    }

    /// Answers `rdx devices forget` as a macOS host does (`public_host.rs`). A request waits
    /// where it is while the store is being opened: the host does the revoke once it has
    /// the store. Only a host that has none says so, and the command then forgets the
    /// device in the store itself. The revoke also ends a session from that device.
    async fn answer_forget(&self) {
        let is_store_pending = self.lan.is_store_pending();
        let forget = self
            .control
            .take_forget_request_if(|request| crate::lan_forget::is_due(request, is_store_pending));
        match forget {
            // It waited for the store for as long as its command leaves it. Dropped, it is
            // told that nothing was forgotten, and nothing is once the store is open.
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = self.lan.owner().map(|owner| owner.as_ref());
                crate::lan_forget::answer(owner, request).await;
            }
            None => (),
        }
    }

    /// Answers `rdx host lan reset-attempts` by the same rule as `answer_forget`: a request
    /// waits for a store that is being opened, and only a host that has none says so.
    async fn answer_starts_reset(&self) {
        let is_store_pending = self.lan.is_store_pending();
        let reset = self
            .control
            .take_starts_reset_if(|request| crate::lan_starts::is_due(request, is_store_pending));
        match reset {
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = self.lan.owner().map(|owner| owner.as_ref());
                crate::lan_starts::answer(owner, request).await;
            }
            None => (),
        }
    }

    /// Gives LAN hosting its turn, which it takes on every pass of the loop: it reads the
    /// saved setting again each second, and opens or closes LAN hosting by what that says.
    async fn follow_lan(&mut self) -> Result<()> {
        let has_changed = self.lan.poll(self.session.is_some()).await;
        if self.lan.take_left_announced() {
            // A listener that failed or lost its addresses did not take its announcement
            // back. That ends the host, as it did before the host followed the setting.
            return Err("lan_cleanup_uncertain");
        }
        if self.lan.take_close_failed() {
            eprintln!("{STILL_ANNOUNCED}");
        }
        if has_changed {
            // What the host listens on may have changed, and commands read that here.
            self.refresh_lan().await;
            self.publish(self.occupancy())?;
        }
        Ok(())
    }

    /// Gives the route setting its turn, with the addresses the Tailscale listener holds,
    /// and drops the identity once LAN hosting's store holds another key.
    async fn follow_direct(&mut self) {
        if let Some(media) = &mut self.direct.media {
            let bound = self
                .tailnet
                .as_ref()
                .and_then(|listener| listener.bound_addrs().ok());
            let own: Vec<_> = bound.iter().flatten().map(|address| address.ip()).collect();
            media.poll(&own).await;
        }
        if let Some(opened) = self
            .direct
            .identity_retry
            .as_mut()
            .and_then(IdentityRetry::poll)
        {
            self.direct.identity_retry = None;
            let key = self.direct.serves.then(|| opened.public_key());
            rdx_session::access::note_host_key(self.control.instance(), key);
            eprintln!("{}", crate::identity_retry::OPENED);
            self.direct.identity = Some(opened);
        }
        let store_key = self.lan.owner().map(|owner| owner.public_key());
        if self
            .direct
            .identity
            .as_ref()
            .is_some_and(|held| !windows_direct::keeps_identity(held, store_key))
        {
            self.direct.identity = None;
            rdx_session::access::note_host_key(self.control.instance(), None);
            eprintln!("{}", windows_direct::IDENTITY_CHANGED);
        }
    }

    /// Takes the computer's LAN addresses into the listener, where LAN hosting is on. With
    /// LAN hosting off this opens nothing: only the setting turns it on again.
    async fn refresh_lan(&mut self) {
        let excluded: Vec<_> = self
            .tailnet
            .as_ref()
            .and_then(|listener| listener.bound_addrs().ok())
            .unwrap_or_default()
            .iter()
            .map(|address| address.ip())
            .collect();
        self.lan.refresh(&excluded, PUBLIC_PORT).await;
        self.pairing = self.lan.pairing().await;
    }

    fn publish(&self, occupancy: &str) -> Result<()> {
        if self.control.stop_cause().is_some() {
            return Ok(());
        }
        let mut status = snapshot("starting", occupancy);
        status.endpoints = self
            .tailnet
            .as_ref()
            .and_then(|listener| listener.bound_addrs().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|address| HostEndpoint {
                transport: HostTransport::Tailscale,
                address,
            })
            .chain(
                self.lan
                    .bound_addrs()
                    .into_iter()
                    .map(|address| HostEndpoint {
                        transport: HostTransport::Lan,
                        address,
                    }),
            )
            .take(32)
            .collect();
        status.address = status
            .endpoints
            .first()
            .map(|endpoint| endpoint.address.to_string());
        status.listener = if status.endpoints.is_empty() {
            "starting"
        } else {
            "listening"
        }
        .into();
        status.pairing = self.pairing;
        status.guest_links = self.guest.status();
        status.session = self.peer_session.filter(|_| occupancy == "in_use");
        self.control.publish(status).map_err(|_| "host_status")
    }

    fn occupancy(&self) -> &'static str {
        if self.session.is_some() {
            "in_use"
        } else {
            "vacant"
        }
    }

    /// Takes a listener that a bind gave. A report that may still say this host lets nobody in
    /// over Tailscale is put right first: a host whose report could not be put right lets the
    /// listener go and binds again later, so that nothing says it lets nobody in while it
    /// listens.
    async fn listen_on(&mut self, listener: TailnetListener, bind_failures: &mut u32) {
        let Some(mut listener) = self.lookup.admit(listener, CLEAR_WAIT).await else {
            self.tailnet = None;
            *bind_failures = bind_failures.saturating_add(1);
            if !self.is_held_back_said {
                eprintln!("{}", rdx_words::HOST_LOOKUP_NOT_TAKEN_BACK);
                self.is_held_back_said = true;
            }
            return;
        };
        self.is_held_back_said = false;
        say_tailscale_source(&mut self.source_said, listener.tailscale_source());
        say_held_addresses(&mut listener);
        self.tailnet = Some(listener);
        *bind_failures = 0;
        // A refusal that comes back after this is said again.
        self.refusal_said = None;
    }

    /// Says what the lookup gives now, in the host's own output and in its report, once this
    /// host does not listen on Tailscale. The save is not waited for.
    async fn say_lookup(&mut self) {
        if let Some(lookup) = look_again(&mut self.refusal_said).await {
            self.lookup.say(lookup).await;
        }
    }

    fn listener_ready(&self) -> bool {
        self.tailnet.as_ref().is_some_and(|listener| {
            listener
                .bound_addrs()
                .is_ok_and(|addresses| !addresses.is_empty())
        }) || !self.lan.bound_addrs().is_empty()
    }

    fn remote_status(&mut self) -> HostStatus {
        let status = self.wire_status();
        // Listening, with a fresh preflight that also found input ready, and serving a
        // `direct` session: available as every viewer reads the status.
        let available = status.available();
        HostStatus {
            availability: self.availability.sample(available),
            ..status
        }
    }

    /// What a viewer is told of the host, but its availability's timing.
    fn wire_status(&self) -> HostStatus {
        let listening = self.listener_ready();
        let verified = self.readiness.available() && self.session.is_none();
        let (screen_capture, accessibility, desktop) = capabilities(
            verified.then(|| self.readiness.input_ready()),
            self.serves_direct_now(),
        );
        HostStatus {
            availability: Default::default(),
            listener: if listening { "listening" } else { "starting" }.into(),
            screen_capture: screen_capture.into(),
            accessibility: accessibility.into(),
            desktop: desktop.into(),
            occupancy: self.occupancy().into(),
        }
    }

    /// Whether this host serves a `direct` session now, read from the answer it would give a
    /// desktop request (`windows_direct::desktop_service`), as admission asks it: what its
    /// status goes by. Whether it shares sound changes only the features it honours.
    fn serves_direct_now(&self) -> bool {
        let serves = self.direct.serves && crate::direct_media::serves_direct_sessions();
        windows_direct::desktop_service(serves, self.direct.identity.as_ref(), false, false)
            .serves_direct()
    }

    /// Whether what the status says of the desktop is a session's rather than the host's own
    /// measure of it: while a session holds the desktop, and after it until a preflight has
    /// measured the desktop again.
    fn holds_desktop(&self) -> bool {
        self.session.is_some() || self.readiness.awaits_measure
    }

    fn note_unpaired(&mut self) {
        let status = self.wire_status();
        let is_held = self.holds_desktop();
        self.unpaired.note(&status, is_held);
        self.unpaired_reading = Some((status, is_held));
    }

    /// The answer to the timing question any device on the network may ask, which says
    /// nothing of a session: from the host's last noted reading, so that a proof that went
    /// stale only because the loop was busy does not read as a desktop that is not ready.
    /// Before the first reading the host is not available.
    fn unpaired_answer(&mut self) -> TimingAnswer {
        let (status, is_held) = self
            .unpaired_reading
            .clone()
            .unwrap_or_else(|| (self.wire_status(), true));
        self.unpaired.answer(&status, is_held)
    }
}

/// Keeps, until an approval lapses, that the loop's own turn came long after it was due: the
/// loop's thread, which also renews the approval of a session that joined over LAN, was held
/// up for that long.
fn note_late_turn(due: TokioInstant) {
    let late = TokioInstant::now().saturating_duration_since(due);
    if late >= rdx_session::lan::slow::SLOW {
        rdx_session::lan::slow::note(format!(
            "Host loop: its turn came {} ms after it was due",
            late.as_millis()
        ));
    }
}

/// Says in the host's own output, where an approval of a LAN session lapsed, why it did and
/// what ran late before: a turn of the loop that came late, a slow store command, a slow
/// answer of the system. Nothing is said where no approval lapsed.
fn say_slow_lan_work() {
    for line in rdx_session::lan::slow::take_on_lapse() {
        eprintln!("{line}");
    }
}

/// Writes one line of the host's own output.
fn log_line(line: &str) {
    eprintln!("{line}");
}

/// What the host says in its own output of a session that was ended for its peer's
/// access. An end that is the host's own failure is said as one: nobody took the device's
/// access away then, and the line must not read as if the access rule had ended the session.
fn access_end_line(end: AccessEnd) -> String {
    let reason = end.word();
    if end.is_fault() {
        format!("Experimental Windows video session ended by a fault of this host: {reason}")
    } else {
        format!("Experimental Windows video session ended for access: {reason}")
    }
}

/// Ends the desktop session of a host that stops, and waits for it.
async fn close_session(session: &mut Option<SessionWorker>) -> Result<()> {
    let Some(mut worker) = session.take() else {
        return Ok(());
    };
    worker.request_stop();
    let deadline = TokioInstant::now() + CLEANUP_LIMIT;
    let receipt = tokio::time::timeout_at(deadline, &mut worker.completed).await;
    if matches!(receipt, Ok(Ok(SessionReceipt::Clean { .. }))) && worker.join_until(deadline).await
    {
        Ok(())
    } else {
        Err("session_cleanup_uncertain")
    }
}

/// Remote capability fields for a fresh capture preflight (`Some(input_ready)`) or
/// none. Windows needs no input grant, so input is "verified" only when the
/// preflight also confirmed this process may inject into the input desktop.
fn capabilities(
    input_ready: Option<bool>,
    serves_direct: bool,
) -> (&'static str, &'static str, &'static str) {
    let (screen_capture, accessibility, desktop) = match input_ready {
        Some(true) => ("verified", "verified", "preflight_verified"),
        Some(false) => ("verified", "unknown", "preflight_verified"),
        None => ("unknown", "unknown", "not_attempted"),
    };
    // A host that serves no `direct` session, the only session any host runs, is available
    // to nobody, and its desktop word says so.
    let desktop = rdx_session::host_words::served_desktop(desktop, serves_direct);
    (screen_capture, accessibility, desktop)
}

fn snapshot(listener: &str, occupancy: &str) -> HostSnapshot {
    // Windows has no capture or input permission to grant; readiness is reported
    // to viewers from the desktop preflight instead of a local grant state.
    HostSnapshot {
        listener: listener.into(),
        occupancy: occupancy.into(),
        screen_capture: "unknown".into(),
        accessibility: "unknown".into(),
        event_posting: "unknown".into(),
        desktop: "not_attempted".into(),
        ..HostSnapshot::default()
    }
}

async fn wait_for_stop(control: &WindowsHostControl) {
    loop {
        if control.wait_for_stop(Duration::ZERO) {
            return;
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

struct DesktopProof {
    identity: PublicDesktopIdentity,
    input_ready: bool,
    confirmed_at: Instant,
    checked_at: Instant,
}

struct PreflightWorker {
    cancel: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<PreflightReceipt>,
    deadline: Instant,
    expired: bool,
    /// Stopped for a guest's capture, whose measure stands in for its receipt.
    yielded: bool,
}

struct PreflightReceipt {
    identity: Option<PublicDesktopIdentity>,
    input_ready: bool,
    cleaned: bool,
}

struct WindowsReadiness {
    proof: Option<DesktopProof>,
    worker: Option<PreflightWorker>,
    retry_at: Instant,
    /// Set as a session is admitted, which closes the preflight, and cleared once a preflight
    /// run outside a session has ended: the desktop is not measured in between.
    awaits_measure: bool,
}

impl Default for WindowsReadiness {
    fn default() -> Self {
        Self {
            proof: None,
            worker: None,
            retry_at: Instant::now(),
            awaits_measure: false,
        }
    }
}

impl WindowsReadiness {
    fn input_ready(&self) -> bool {
        self.proof.as_ref().is_some_and(|proof| proof.input_ready)
    }

    fn available(&self) -> bool {
        self.proof.as_ref().is_some_and(|proof| {
            proof.confirmed_at.elapsed() <= PREFLIGHT_FRESHNESS
                && proof.checked_at.elapsed() <= Duration::from_millis(500)
        })
    }

    async fn tick(&mut self, occupied: bool) -> Result<()> {
        if let Some(worker) = &mut self.worker {
            if Instant::now() >= worker.deadline {
                worker.expired = true;
                worker.cancel.store(true, Ordering::Release);
                self.proof = None;
            }
            if worker.task.is_finished() {
                let worker = self.worker.take().expect("finished preflight worker");
                let receipt = worker
                    .task
                    .await
                    .map_err(|_| "preflight_cleanup_uncertain")?;
                if !receipt.cleaned {
                    return Err("preflight_cleanup_uncertain");
                }
                // A preflight stopped for a guest's capture measured nothing; the guest's
                // capture did, and keeps the proof and the next preflight's time.
                if !worker.yielded {
                    let now = Instant::now();
                    self.proof = if worker.expired || occupied {
                        None
                    } else {
                        receipt
                            .identity
                            .filter(PublicDesktopIdentity::is_current)
                            .map(|identity| DesktopProof {
                                identity,
                                input_ready: receipt.input_ready,
                                confirmed_at: now,
                                checked_at: now,
                            })
                    };
                    self.awaits_measure &= occupied;
                    self.retry_at = now
                        + if self.proof.is_some() {
                            PREFLIGHT_INTERVAL
                        } else {
                            PREFLIGHT_RETRY
                        };
                }
            }
        }
        if let Some(proof) = &mut self.proof {
            let now = Instant::now();
            if now.duration_since(proof.confirmed_at) > PREFLIGHT_FRESHNESS
                || !proof.identity.is_current()
            {
                self.proof = None;
                self.retry_at = now;
            } else {
                proof.checked_at = now;
            }
        }
        if !occupied && self.worker.is_none() && Instant::now() >= self.retry_at {
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            self.worker = Some(PreflightWorker {
                cancel,
                task: tokio::task::spawn_blocking(move || run_preflight(worker_cancel)),
                deadline: Instant::now() + PREFLIGHT_RUN_LIMIT,
                expired: false,
                yielded: false,
            });
        }
        Ok(())
    }

    /// A guest's capture holds the screen, which a preflight beside it could not capture: one
    /// that runs is stopped, and the guest's capture measures the desktop in its place, as a
    /// preflight's first frame does. The next preflight is due a full interval after the last
    /// measure, so one that follows the guest's end finds the desktop proven.
    fn yield_to(&mut self, guest: Option<PublicDesktopIdentity>) {
        if let Some(worker) = &mut self.worker {
            worker.yielded = true;
            worker.cancel.store(true, Ordering::Release);
        }
        let Some(identity) = guest.filter(PublicDesktopIdentity::is_current) else {
            return;
        };
        let now = Instant::now();
        self.proof = Some(DesktopProof {
            input_ready: identity.input_ready(),
            identity,
            confirmed_at: now,
            checked_at: now,
        });
        self.retry_at = now + PREFLIGHT_INTERVAL;
    }

    async fn close(&mut self) -> Result<()> {
        self.proof = None;
        self.awaits_measure = true;
        let Some(mut worker) = self.worker.take() else {
            self.retry_at = Instant::now();
            return Ok(());
        };
        worker.cancel.store(true, Ordering::Release);
        match tokio::time::timeout(CAPTURE_STOP_LIMIT, &mut worker.task).await {
            Ok(Ok(receipt)) if receipt.cleaned => {
                self.retry_at = Instant::now();
                Ok(())
            }
            Ok(_) => Err("preflight_cleanup_uncertain"),
            Err(_) => {
                self.worker = Some(worker);
                Err("preflight_cleanup_uncertain")
            }
        }
    }
}

fn run_preflight(cancel: Arc<AtomicBool>) -> PreflightReceipt {
    // A guest's capture holds the screen: the host's loop takes its measure instead.
    let Some(_claim) = ScreenClaim::try_take() else {
        return PreflightReceipt {
            identity: None,
            input_ready: false,
            cleaned: true,
        };
    };
    let mut frames = match WindowsCaptureFrames::start(5) {
        Ok(frames) => frames,
        Err(error) => {
            return PreflightReceipt {
                identity: None,
                input_ready: false,
                cleaned: error != rdx_win_desktop::DesktopError::CleanupUncertain,
            }
        }
    };
    let deadline = Instant::now() + FIRST_FRAME_LIMIT;
    let identity = loop {
        if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
            break None;
        }
        match frames.next(Duration::from_millis(100)) {
            Ok(Some(_)) => {
                break frames
                    .take_first_binding()
                    .and_then(|binding| binding.public_desktop_identity().ok());
            }
            Ok(None) => (),
            Err(_) => break None,
        }
    };
    let cleaned = frames.stop().is_ok();
    let identity = if cleaned { identity } else { None };
    PreflightReceipt {
        input_ready: identity
            .as_ref()
            .is_some_and(PublicDesktopIdentity::input_ready),
        identity,
        cleaned,
    }
}

struct SessionWorker {
    peer: PeerIdentity,
    stop: watch::Sender<Stop>,
    mic_active: Arc<AtomicBool>,
    completed: oneshot::Receiver<SessionReceipt>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SessionWorker {
    /// Serves `session` on a media thread of its own. `routes` are the host's, and `sound` /
    /// `mic` the host's audio settings for a session that carries them.
    fn spawn(
        session: Session,
        routes: Arc<Routes>,
        sound: Option<SoundSession>,
        mic: Option<MicSession>,
    ) -> Result<Self> {
        fn assert_send<T: Send>() {}
        assert_send::<Session>();
        let peer = session.peer_identity().clone();
        let (stop, receiver) = watch::channel(Stop::Running);
        let mic_active = Arc::new(AtomicBool::new(false));
        let worker_mic_active = Arc::clone(&mic_active);
        let (finished, completed) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("rdx-windows-media".into())
            .spawn(move || {
                let receipt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let receipt = runtime.block_on(async move {
                            // Admission settles nothing but a `direct` session on a host
                            // (issue 402), and any other is refused here.
                            if session.transport() != Transport::Direct {
                                if let Some(mic) = mic {
                                    mic.went_by(mic.now().turn);
                                }
                                let mut session = session;
                                if session.close().await.is_err() {
                                    return SessionReceipt::CleanupUncertain;
                                }
                                return SessionReceipt::Clean {
                                    run: Err("session_not_direct"),
                                    access_end: None,
                                    submitted_frames: 0,
                                };
                            }
                            serve_direct(session, &routes, receiver, sound, mic, worker_mic_active)
                                .await
                        });
                        runtime.shutdown_timeout(Duration::from_secs(1));
                        receipt
                    }
                    Err(_) => SessionReceipt::CleanupUncertain,
                };
                let _ = finished.send(receipt);
            })
            .map_err(|_| "session_cleanup_uncertain")?;
        Ok(Self {
            peer,
            stop,
            mic_active,
            completed,
            thread: Some(thread),
        })
    }

    /// The host stops, and this session with it.
    fn request_stop(&self) {
        self.stop.send_replace(Stop::Host);
    }

    /// The person at the host ended this session alone; hosting goes on.
    fn request_end(&self) {
        self.stop.send_if_modified(|stop| {
            let is_running = *stop == Stop::Running;
            if is_running {
                *stop = Stop::Session;
            }
            is_running
        });
    }

    async fn join_until(&mut self, deadline: TokioInstant) -> bool {
        let Some(thread) = self.thread.as_ref() else {
            return false;
        };
        while !thread.is_finished() {
            if TokioInstant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if TokioInstant::now() >= deadline {
            return false;
        }
        self.thread
            .take()
            .is_some_and(|thread| thread.join().is_ok())
    }
}

/// Serves a session without a WebRTC peer (`windows_direct`), for the receipt.
async fn serve_direct(
    session: Session,
    routes: &Arc<Routes>,
    stop: watch::Receiver<Stop>,
    sound: Option<SoundSession>,
    mic: Option<MicSession>,
    mic_active: Arc<AtomicBool>,
) -> SessionReceipt {
    let served = windows_direct::serve(session, routes, stop, sound, mic, mic_active).await;
    if !served.is_clean {
        return SessionReceipt::CleanupUncertain;
    }
    SessionReceipt::Clean {
        run: served.run,
        access_end: served.access_end,
        submitted_frames: served.frames,
    }
}

enum SessionReceipt {
    Clean {
        run: Result<()>,
        /// Why the session was ended for its peer's access, when that is what stopped the run.
        access_end: Option<AccessEnd>,
        submitted_frames: u64,
    },
    CleanupUncertain,
}

/// What the viewer needs of a rendered pointer image, computed once per cursor change.
pub(crate) struct PointerShape {
    hash: u64,
    image: Option<CursorImage>,
}

impl PointerShape {
    pub(crate) fn new(bitmap: CursorBitmap) -> Self {
        Self {
            hash: bitmap.fingerprint(),
            image: bitmap.image(),
        }
    }

    /// What a cursor-aware viewer should show; `None` when it already shows this image.
    fn sample(&self, known: Option<u64>) -> Sample {
        (known != Some(self.hash)).then(|| (self.hash, self.image.clone()))
    }
}

/// A hidden pointer keeps the viewer's last shape, as on macOS; a pointer Windows could not
/// render shows the viewer's default arrow.
pub(crate) fn viewer_sample(
    known: Option<u64>,
    visible: bool,
    shape: Option<&PointerShape>,
) -> Sample {
    if !visible {
        return None;
    }
    match shape {
        Some(shape) => shape.sample(known),
        None => Some((0, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner removing the capability and the host's watch not being run end a session
    /// alike. Only the first is access that was taken away, and the line a person reads in
    /// the host's terminal has to tell the two apart.
    #[test]
    fn a_fault_of_the_host_is_not_said_as_access_that_was_taken_away() {
        for (end, expected) in [
            (AccessEnd::NotGranted, "ended for access: not_granted"),
            (
                AccessEnd::LeaseWithdrawn,
                "ended for access: lease_withdrawn",
            ),
            // The host took its LAN hosting down, or closed the store as it stopped: the
            // pairing is kept, and neither is a fault of the host.
            (
                AccessEnd::LanHostingOff,
                "ended for access: lan_hosting_off",
            ),
            (
                AccessEnd::LanStoreClosed,
                "ended for access: lan_store_closed",
            ),
            (
                AccessEnd::LeaseLapsed,
                "ended by a fault of this host: lease_lapsed",
            ),
            (
                AccessEnd::WatchStalled,
                "ended by a fault of this host: watch_stalled",
            ),
        ] {
            let said = access_end_line(end);
            assert_eq!(
                said,
                format!("Experimental Windows video session {expected}")
            );
        }
    }

    #[test]
    fn input_is_reported_verified_only_after_its_own_check() {
        assert_eq!(
            capabilities(Some(true), true),
            ("verified", "verified", "preflight_verified")
        );
        assert_eq!(
            capabilities(Some(false), true),
            ("verified", "unknown", "preflight_verified")
        );
        assert_eq!(
            capabilities(None, true),
            ("unknown", "unknown", "not_attempted")
        );
    }

    /// A host runs only `direct` sessions (issue 402), so one that serves none now (one
    /// without an encoder, one built without `windows-direct-session`, one off the development
    /// channel whose identity has not opened) is available to no viewer, whatever its
    /// preflight found: its status says that it serves none, not that its desktop was not
    /// checked, beside what its preflight did find, and so does the answer to the timing
    /// question any device on the network may ask.
    #[test]
    fn a_host_is_available_only_while_it_serves_a_direct_session() {
        let status = |serves_direct| {
            let (screen_capture, accessibility, desktop) = capabilities(Some(true), serves_direct);
            HostStatus {
                availability: Default::default(),
                listener: "listening".into(),
                screen_capture: screen_capture.into(),
                accessibility: accessibility.into(),
                desktop: desktop.into(),
                occupancy: "vacant".into(),
            }
        };
        let serving = status(true);
        assert!(serving.available());
        let serving_none = status(false);
        assert!(!serving_none.available());
        assert_eq!(
            (
                serving_none.screen_capture.as_str(),
                serving_none.accessibility.as_str(),
                serving_none.desktop.as_str()
            ),
            ("verified", "verified", "not_served")
        );
        assert_eq!(capabilities(None, false).2, "not_served");
        let mut unpaired = UnpairedAvailability::default();
        assert!(unpaired.answer(&serving, false).available);
        assert!(!unpaired.answer(&serving_none, false).available);
    }

    fn arrow() -> PointerShape {
        PointerShape::new(CursorBitmap {
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            dpi: 96,
            bgra: [0, 0, 0, 255].repeat(4),
        })
    }

    #[test]
    fn viewers_get_each_pointer_image_once_and_keep_it_while_hidden() {
        let shape = arrow();
        let (hash, image) = viewer_sample(None, true, Some(&shape)).expect("first image");
        assert!(image.is_some_and(|image| image.is_valid()));
        assert!(viewer_sample(Some(hash), true, Some(&shape)).is_none());
        assert!(viewer_sample(None, false, Some(&shape)).is_none());
        assert_eq!(viewer_sample(Some(hash), true, None), Some((0, None)));
    }

    #[test]
    fn local_snapshot_never_claims_a_missing_windows_grant() {
        let status = snapshot("starting", "vacant");
        assert_eq!(status.accessibility, "unknown");
        assert_eq!(status.event_posting, "unknown");
    }
}
