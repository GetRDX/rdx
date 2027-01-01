//! A session's own thread: it joins the host, owns the signaling session and one Direct
//! endpoint at a time, and decides what follows each attempt.
//!
//! The rules it keeps toward the pieces it drives are theirs (`ViewerEndpoint`'s calling
//! rules, `Session`'s lanes): the host's DM messages reach the endpoint in the order they
//! arrived, a list before the answer it binds; no offer is made while no offered address
//! may be used; an attempt's grants reach the input scheduler only between the lane's
//! readiness and the attempt's end; a message a full lane did not take is kept, and no
//! receipt is let go of before the write it stands for was seen through.
//!
//! What the platform says of this computer's network (its interfaces, its routes, the
//! local address of a socket) is asked on a blocking task and never on this thread, which
//! ticks the input lane: a reading takes system calls of unknown length. Its answer comes
//! back as a wake, and is used only for the list it was made for. The platform's clipboard
//! is called the same way.
//!
//! What admission settled bounds everything the session carries. The cursor's messages and
//! the clipboard's are read, and the cursor's mode and the clipboard's messages written,
//! only where the settled list holds their feature, and the list is asked at each write. A
//! session the host answered without `input` sends no input, starts no clipboard action
//! and leaves the cursor to the host. A host is held to 64 `control` signals a second:
//! cursor messages beyond that are passed over, and the session goes on.

use crate::clipboard::{Clipboard, Done, Job};
use crate::clock;
use crate::connect::{self, Asking, Joined, Joining, Wants};
use crate::cursor::{Arrivals, Cursor};
use crate::displays::DisplayCell;
use crate::facade::{
    AttemptReason as Reason, ClipboardFailure, ClipboardRead, CursorMode, EndedReason, FailReason,
    HostPlatform, LocalInterface, LogCategory, LogLevel, PathClass, PathInfo, PlatformClipboard,
    PlatformServices, SessionState, StartError, StartExtras, StartOptions, StillError,
    TailscalePath, Unanswered,
};
#[cfg(feature = "development")]
use crate::fault::Kind;
use crate::frame_sink::AttemptFrames;
use crate::onlink;
use crate::retry::{rejoin_retries, JoinRetry, Next, Reconnect, Rejoin, Retry};
use crate::shared::{Admitted, Ask, Shared, Told};
use crate::stats::Sampler;
use crate::told;
use rdx_direct_audio::PlayoutTarget;
use rdx_direct_media::viewer::{
    ViewerEndpoint, ALLOW_LOOPBACK, EVENT_CONTROL, EVENT_GRANT, EVENT_INPUT, EVENT_STATE,
    INPUT_READY, STATE_ACTIVE, STATE_FAILED, STATE_PRESENTING, STATE_STOPPED, WANT_INPUT_LANE,
};
use rdx_direct_media::{
    decode_paths, is_dm_paths, CodecPreference, CodecSet, DmVersion, PathEntry, Via, VideoCodec,
};
use rdx_session::clipboard::keys::{Reach, Release};
use rdx_session::clipboard::ClipboardMessage;
use rdx_session::clipboard::Settled;
use rdx_session::{
    EndReason, Error, PeerIdentity, PeerPlatform, Route as TailscaleRoute, SendReceipt, Session,
    Signal, FEATURE_APP_WINDOW, FEATURE_AUDIO, FEATURE_CLIPBOARD, FEATURE_CLIPBOARD_KEYS,
    FEATURE_CURSOR, FEATURE_DISPLAYS, FEATURE_ECN, FEATURE_HEVC_444, FEATURE_INPUT,
    FEATURE_MICROPHONE, FEATURE_STILLS, FEATURE_V2_LOW_LATENCY, FEATURE_VIEWPORT,
};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

mod app_window_lane;
mod audio_lane;
mod display_lane;
mod mic_lane;
mod quality_lane;
mod still_lane;

use app_window_lane::AppWindowLane;
use audio_lane::AudioLane;
use display_lane::DisplayLane;
use mic_lane::MicLane;
use quality_lane::QualityLane;
use still_lane::StillLane;

/// How long the host's first address list may take from admission, and from each time the
/// wait for it was counted as an attempt's end: the endpoint's own ANSWER_TIMEOUT.
const LIST_WAIT: Duration = Duration::from_secs(3);
/// An attempt the host closed says why on signaling, which can arrive after the close
/// itself. The reason decides what follows, so the attempt's end waits this long for it.
const HOST_REASON_WAIT: Duration = Duration::from_millis(300);
/// The watchdog's and the stats' interval.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
/// A presenting attempt whose delivered and presented frame counts both stand still this
/// long ends with `no_video`: the presenter stopped answering.
const STALL: Duration = Duration::from_secs(3);
/// How often a running attempt's entries are judged again against this computer's
/// interfaces: the interval of the endpoint's upgrade rounds.
const UPGRADE_ROUND: Duration = Duration::from_secs(15);
/// How soon the interfaces are read again while no offered address may be used.
const NO_ADDRESS_RECHECK: Duration = Duration::from_secs(1);
/// How often writes that are under way are looked at.
const RECEIPT_POLL: Duration = Duration::from_millis(10);
/// The longest the thread sleeps with nothing due.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
/// How long an endpoint may take to stop: its receive thread ends within 50 ms unless a
/// presenter holds it in a frame call.
const RETIRE_WAIT: Duration = Duration::from_secs(1);
/// How long a session that this side ends waits for its last words to be written.
const FAREWELL: Duration = Duration::from_millis(250);
/// The host is told who draws the cursor no more often than this. A host ends a session
/// that has eight modes waiting to be applied, and applies one on each turn of its loop.
const MODE_INTERVAL: Duration = Duration::from_millis(250);
/// How often a clipboard action that is under way is looked at: its deadline is the
/// engine's, and nothing wakes the thread for it.
const CLIPBOARD_POLL: Duration = Duration::from_millis(50);
/// How often a session that syncs its clipboard looks at its schedule: the mark of this
/// computer's clipboard and the host's answer whether its own changed come on their own
/// intervals, which this divides.
const CLIPBOARD_SYNC_POLL: Duration = Duration::from_millis(50);

/// What `ViewerSession::start` settled before the session's thread runs.
pub(crate) struct Config {
    pub origin: Origin,
    pub options: StartOptions,
    /// What a Rust caller asked for beyond the options.
    pub extras: StartExtras,
    pub services: Arc<dyn PlatformServices>,
    pub allows_loopback: Loopback,
    /// The playout buffer's target, by the audio delay saved when the session started.
    pub audio_target: PlayoutTarget,
    /// How long the session keeps trying to come back, by the saved or default reconnect limit.
    pub reconnect: Reconnect,
}

/// Where a session's signaling comes from.
pub(crate) enum Origin {
    /// The session's thread joins the host itself, joins again while the network fails, and
    /// joins again after the connection to the host was lost, within the saved reconnect
    /// limit.
    Join { joining: Joining, asking: Asking },
    /// A host already let this session in, for whoever hands it over (`crate::start_admitted`).
    /// Nothing is joined here, and a session that ends is not joined again.
    Admitted(Box<Session>),
}

/// Whether a host's list may name loopback addresses, as
/// `rdx_direct_media::viewer::ALLOW_LOOPBACK` says: a harness's word, which the session core
/// never gives. So only this crate's own tests can make the value that allows it, and in
/// every other build the type has the one value that refuses.
#[derive(Clone, Copy)]
pub(crate) struct Loopback {
    #[cfg(test)]
    is_allowed: bool,
}

impl Loopback {
    pub(crate) const REFUSED: Self = Self {
        #[cfg(test)]
        is_allowed: false,
    };
    // Gated as `mod tests` is in `lib.rs`: the tests that start a session against a host end
    // in process are its only users, and they are built on macOS and Linux only.
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(crate) const HARNESS: Self = Self { is_allowed: true };

    #[cfg(test)]
    fn is_allowed(self) -> bool {
        self.is_allowed
    }

    #[cfg(not(test))]
    fn is_allowed(self) -> bool {
        false
    }
}

/// Starts the session's thread. The runtime is made first, so that a session that cannot
/// run is no session.
pub(crate) fn spawn(shared: Arc<Shared>, config: Config) -> Result<(), StartError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| StartError::Runtime)?;
    let thread = move || {
        // A panic of the core is the session's failure, and never the process's.
        let session = AssertUnwindSafe(|| runtime.block_on(run(shared.clone(), config)));
        if catch_unwind(session).is_err() {
            // What the unwinding did not let go of: the endpoint the facade's input and the
            // presenter's reports still reach. The shell is told nothing from here: a panic
            // of its own would leave the endpoint to be dropped wherever it unwound.
            let held = [shared.input_cut(), shared.frames.stopped_running()];
            stop_aside(held, &shared);
            // What the session's end would have settled, before the failure is said. The
            // shell's code runs under it, and its panic must not keep the failure from it.
            let _ = catch_unwind(AssertUnwindSafe(|| shared.settle_unwound()));
            let reason = FailReason::Internal;
            shared.set_state(SessionState::Failed { reason }, told::failed(reason, false));
        }
        // Nothing takes what a facade call asks from here on: each is told that it came to
        // nothing. A shell that panics over being told must not keep the end from it.
        let _ = catch_unwind(AssertUnwindSafe(|| shared.refuse_asks()));
        shared.report_closed();
        // An endpoint a presenter would not let go of is not waited for.
        runtime.shutdown_timeout(RETIRE_WAIT);
    };
    std::thread::Builder::new()
        .name("rdx-viewer-session".into())
        .spawn(thread)
        .map(drop)
        .map_err(|_| StartError::Runtime)
}

/// Lets go of the last references to an endpoint after a panic, as `retire` does without
/// one: on a thread that may wait for the endpoint's receive thread, and for no longer than
/// `RETIRE_WAIT`, since a presenter can hold that thread in a frame. The session's runtime
/// is not asked for the thread: the panic went through it.
fn stop_aside(held: [Option<Arc<ViewerEndpoint>>; 2], shared: &Shared) {
    let (stopped, is_stopped) = std::sync::mpsc::channel();
    let stopping = std::thread::Builder::new()
        .name("rdx-viewer-retire".into())
        .spawn(move || {
            drop(held);
            let _ = stopped.send(());
        });
    // A thread that could not be made gave its closure back dropped: the endpoint stopped
    // on this thread, with no lock of the core held.
    if stopping.is_ok() && is_stopped.recv_timeout(RETIRE_WAIT).is_err() {
        shared.log.error(
            LogCategory::Media,
            "the presenter holds a frame thread of a session that failed".to_owned(),
        );
    }
}

async fn run(shared: Arc<Shared>, config: Config) {
    let Config {
        origin,
        options,
        extras,
        services,
        allows_loopback,
        audio_target,
        reconnect,
    } = config;
    // The shell's clipboard is asked for once, before the host is: a shell without one
    // makes a session that does not ask for the feature.
    let clipboard = services.clipboard();
    let wants = Wants {
        clipboard: clipboard.is_some(),
        // Pictures where the shell's clipboard moves them; asked at once, before the host is.
        clipboard_images: clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.pictures()),
        audio: options.audio,
        app_window: options.app.is_some(),
        stills: extras.stills,
        hevc_444: options.codec == Some(VideoCodec::Hevc444),
    };
    let (joined, rejoins) = match origin {
        Origin::Join {
            mut joining,
            asking,
        } => {
            let joined = join(&shared, &joining, &asking, wants, &services, reconnect).await;
            if let Some(joined) = &joined {
                joining.hold_to(joined);
            }
            let rejoins = Some(Rejoins {
                joining,
                asking,
                wants,
            });
            (joined, rejoins)
        }
        // What was asked of the host is its maker's: the session uses what both ends
        // settled, as it does with a join of its own.
        Origin::Admitted(session) => {
            let joined = Joined {
                session: *session,
                _store: None,
                pairing: None,
            };
            (Some(joined), None)
        }
    };
    let Some(Joined {
        mut session,
        _store: mut _held,
        ..
    }) = joined
    else {
        return;
    };
    if let Some(reason) = unfit(&session, &options) {
        let _ = session.close().await;
        shared.set_state(SessionState::Failed { reason }, told::failed(reason, false));
        return;
    }
    let platform = Platform {
        services,
        clipboard,
        audio_target,
    };
    let mut kept = Kept::new(Retry::new(clock::now(), reconnect));
    loop {
        let made = Running::new(
            shared.clone(),
            session,
            options.clone(),
            &platform,
            allows_loopback,
            kept,
        );
        let Some(mut running) = made else {
            let reason = FailReason::NoBinding;
            shared.set_state(SessionState::Failed { reason }, told::failed(reason, false));
            return;
        };
        let over = running.run().await;
        let is_lost = over
            == SessionState::Ended {
                reason: EndedReason::SignalingLost,
            };
        let Some(rejoins) = rejoins.as_ref().filter(|_| is_lost) else {
            running.end(over, None).await;
            return;
        };
        let lost_at = clock::now();
        let display = running.lose_host(lost_at).await;
        let services = &platform.services;
        let policy = &mut running.policy;
        let again = match rejoin(&shared, rejoins, services, lost_at, policy).await {
            Rejoined::Joined(again) => *again,
            Rejoined::Over(over, told) => {
                running.end(over, told).await;
                return;
            }
        };
        let Joined {
            session: mut next,
            _store: next_held,
            ..
        } = again;
        if let Some(reason) = unfit(&next, &options) {
            let _ = next.close().await;
            running.end(SessionState::Failed { reason }, None).await;
            return;
        }
        kept = running.into_kept(display);
        session = next;
        _held = next_held;
    }
}

/// Why an admitted session cannot run, if it cannot. One for an application's window shows
/// nothing of a host that did not agree to it, not even the desktop for a moment; one whose
/// connection gives no binding can start no Direct attempt.
fn unfit(session: &Session, options: &StartOptions) -> Option<FailReason> {
    if options.app.is_some() && !session.features().contains(FEATURE_APP_WINDOW) {
        return Some(FailReason::AppWindowUnavailable);
    }
    session
        .direct_binding()
        .is_none()
        .then_some(FailReason::NoBinding)
}

/// What a session that joins its host itself needs to join it again.
struct Rejoins {
    joining: Joining,
    asking: Asking,
    wants: Wants,
}

/// How joining the host again after a lost connection came out.
enum Rejoined {
    // Boxed: a join holds the whole session, the other arm two bytes.
    Joined(Box<Joined>),
    /// The session is over as this says: it was closed, ran out of time, or was turned away,
    /// with what the refusal said where it said more than its reason.
    Over(SessionState, Option<String>),
}

/// Joins the host again after the connection to it was lost at `lost_at`, on the spacing of
/// [`Retry::rejoin_at`], until the session's limit (None: until it is closed). One join runs at a
/// time, and each starts from nothing, as a first join does, but for one thing a LAN join
/// keeps: the saved pairing the first join was admitted by, which alone joins the host again
/// (`Joining::hold_to`), so that a host answering at the address since is refused as not the
/// selected one ([`FailReason::Unauthorized`]). What no host answered, and a
/// host still busy with the session it lost, is followed by another join; any other answer
/// ends the session at once, failed for it, as it ends a first join. A session that runs
/// out of time ends as a lost connection ended it before it could come back:
/// `SignalingLost`. Closing the session ends the join that is under way and the wait before
/// the next.
async fn rejoin(
    shared: &Shared,
    rejoins: &Rejoins,
    services: &Arc<dyn PlatformServices>,
    lost_at: Duration,
    policy: &mut Retry,
) -> Rejoined {
    let closed_now = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    let given_up = SessionState::Ended {
        reason: EndedReason::SignalingLost,
    };
    let mut next = policy.rejoin_at(lost_at);
    let mut tries = 0u32;
    loop {
        let Some(at) = next else {
            return Rejoined::Over(given_up, None);
        };
        if matches!(wait_for_rejoin(shared, at).await, RejoinWait::Closed) {
            return Rejoined::Over(closed_now, None);
        }
        tries += 1;
        let (asking, wants) = (rejoins.asking.clone(), rejoins.wants);
        let joining = connect::join(&rejoins.joining, asking, wants, services);
        let joined = tokio::select! {
            biased;
            () = closed(shared) => return Rejoined::Over(closed_now, None),
            () = until_limit(policy.expires_at()) => return Rejoined::Over(given_up, None),
            joined = joining => joined,
        };
        let refusal = match joined {
            Ok(joined) => {
                let line = format!("rejoin {tries} admitted");
                shared.log.notice(LogCategory::Session, line);
                return Rejoined::Joined(Box::new(joined));
            }
            Err(refusal) => refusal,
        };
        let reason = refusal.reason;
        if refusal.is_answer || !rejoin_retries(reason) {
            let line = format!("rejoin {tries} failed {reason:?}, final");
            shared.log.notice(LogCategory::Session, line);
            shared.fail_by_key(refusal.refused_key);
            shared.note_unanswered(refusal.unanswered);
            return Rejoined::Over(SessionState::Failed { reason }, refusal.told);
        }
        let now = clock::now();
        next = policy.rejoin_at(now);
        let line = match next {
            Some(at) => format!(
                "rejoin {tries} failed {reason:?}, next in {} ms",
                at.saturating_sub(now).as_millis()
            ),
            None => format!("rejoin {tries} failed {reason:?}, out of time"),
        };
        shared.log.notice(LogCategory::Session, line);
    }
}

/// Completes at `at` on the core's clock, and never where there is no `at`.
async fn until_limit(at: Option<Duration>) {
    match at {
        Some(at) => until(at).await,
        None => std::future::pending().await,
    }
}

/// Joins the host. None when the session is over instead: it was closed, or the join
/// failed, which is then the session's state.
///
/// A join that the network failed (`retry::is_network`) is made again after the attempts'
/// waits, for 30 s from the session's start (less only under a shorter reconnect limit),
/// while the session stays `Connecting` and says why. Any other failure is final at once: an
/// answer is never asked for twice. One join runs at a time, and each starts from nothing:
/// the local Tailscale is found and asked again, the device looked up again and the pairing
/// store opened again, since what a failed join was told (an address above all) may be what
/// failed it. Closing the session ends the join that is under way and the wait before the
/// next, and none starts after it.
async fn join(
    shared: &Shared,
    joining: &Joining,
    asking: &Asking,
    wants: Wants,
    services: &Arc<dyn PlatformServices>,
    reconnect: Reconnect,
) -> Option<Joined> {
    let mut policy = JoinRetry::new(clock::now(), reconnect);
    // What the join before this one failed with, and what it found at the host's end.
    let mut last: Option<(FailReason, Option<Unanswered>)> = None;
    let mut tries = 0u32;
    loop {
        tries += 1;
        let joined = tokio::select! {
            biased;
            () = closed(shared) => return None,
            () = until(policy.gives_up_at()) => None,
            joined = connect::join(joining, asking.clone(), wants, services) => Some(joined),
        };
        let now = clock::now();
        let (refusal, next) = match joined {
            Some(Ok(joined)) => {
                #[cfg(feature = "development")]
                shared.dev.record(
                    "join",
                    serde_json::json!({"try": tries, "phase": "admitted"}),
                );
                shared.set_retrying(None);
                shared.clear_unanswered();
                return Some(joined);
            }
            Some(Err(refusal)) => {
                let next = refusal.next(&mut policy, now);
                (refusal, next)
            }
            // The limit passed under this join: the session fails for what the one before
            // it failed with, which was the network's, or as unreachable when it is the first,
            // of which nothing is known.
            None => {
                let first = (FailReason::Unreachable, None);
                let (reason, unanswered) = last.unwrap_or(first);
                let refusal = connect::Refusal {
                    unanswered,
                    ..reason.into()
                };
                (refusal, Rejoin::Fail)
            }
        };
        let reason = refusal.reason;
        note_join(shared, tries, reason, now, next);
        let Rejoin::Again { at } = next else {
            let told = refusal.told.or_else(|| told::failed(reason, false));
            shared.fail_by_key(refusal.refused_key);
            shared.note_unanswered(refusal.unanswered);
            shared.set_state(SessionState::Failed { reason }, told);
            return None;
        };
        last = Some((reason, refusal.unanswered));
        shared.note_unanswered(refusal.unanswered);
        shared.set_retrying(Some(reason));
        if matches!(wait_for_rejoin(shared, at).await, RejoinWait::Closed) {
            return None;
        }
    }
}

enum RejoinWait {
    Closed,
    Retry,
}

/// Waits until `at`, waking early on session close or an OS network path change (e.g.
/// Wi-Fi <-> cellular handoff) so retries do not sleep through a multi-second backoff.
async fn wait_for_rejoin(shared: &Shared, at: Duration) -> RejoinWait {
    let sleep = until(at);
    tokio::pin!(sleep);
    loop {
        let notified = shared.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if shared.is_closing() {
            return RejoinWait::Closed;
        }
        if shared.take_network_changed() {
            return RejoinWait::Retry;
        }
        tokio::select! {
            biased;
            () = notified => {}
            () = &mut sleep => return RejoinWait::Retry,
        }
    }
}

/// Completes at `at` on the core's clock.
async fn until(at: Duration) {
    tokio::time::sleep(at.saturating_sub(clock::now())).await;
}

/// A join failed: the log's line and, in a `development` build, the journal's record of it.
/// Neither holds more than the reason's name.
fn note_join(shared: &Shared, tries: u32, reason: FailReason, now: Duration, next: Rejoin) {
    let retry_ms = match next {
        Rejoin::Again { at } => Some(at.saturating_sub(now).as_millis() as u64),
        Rejoin::Fail => None,
    };
    let line = match retry_ms {
        Some(wait) => format!("join {tries} failed {reason:?}, next in {wait} ms"),
        None => format!("join {tries} failed {reason:?}, final"),
    };
    shared.log.notice(LogCategory::Session, line);
    #[cfg(feature = "development")]
    shared.dev.record(
        "join",
        serde_json::json!({
            "try": tries,
            "phase": "failed",
            "reason": format!("{reason:?}"),
            "retry_ms": retry_ms,
        }),
    );
}

/// The next signal, or in a `development` build under the `signal_stall` fault, none: the
/// session then reads nothing the host says.
async fn receive(
    session: &mut Session,
    wait: Duration,
    #[cfg(feature = "development")] is_stalled: bool,
) -> Result<Option<Signal>, Error> {
    #[cfg(feature = "development")]
    if is_stalled {
        tokio::time::sleep(wait).await;
        return Ok(None);
    }
    session.receive(wait).await
}

/// Completes once the session was closed.
async fn closed(shared: &Shared) {
    while !shared.is_closing() {
        shared.wake.notified().await;
    }
}

/// The host's newest address list, as it arrived.
struct List {
    bytes: Vec<u8>,
    entries: Vec<PathEntry>,
    /// Which of the session's lists it is, counted from 1.
    serial: u64,
}

/// This viewer's word on each entry of a list, from one reading of the platform.
struct Words {
    /// The list it was read for.
    serial: u64,
    eligible: Vec<Option<Via>>,
    read_at: Duration,
}

/// What a reading of the platform came back with, from its blocking task.
struct Reading {
    serial: u64,
    /// None when the shell's code panicked under it.
    outcome: Option<(Vec<Option<Via>>, Vec<LocalInterface>)>,
}

/// How an attempt's endpoint ended, from its terminal state.
#[derive(Clone, Copy)]
struct End {
    reason: Reason,
    is_stopped: bool,
    at: Duration,
}

/// One Direct attempt: one endpoint.
struct Attempt {
    id: u32,
    endpoint: Arc<ViewerEndpoint>,
    frames: Arc<AttemptFrames>,
    /// How each entry of the list the endpoint holds is sent to, or that it is skipped.
    eligible: Vec<Option<Via>>,
    /// The list the endpoint holds.
    list_serial: u64,
    eligible_read_at: Duration,
    /// It validated on an address a router stands before.
    is_on_routed: bool,
    presenting_since: Option<Duration>,
    end: Option<End>,
    /// The attempt stopped because a list took its address away, not for a cheaper one.
    was_moved_by_a_list: bool,
    /// The frame counts the watchdog last saw move, and when.
    progress: (u64, u64, Duration),
}

/// What one turn of the loop woke for.
enum Woke {
    Nothing,
    Event((u32, u32, u32)),
    Signal(Result<Option<Signal>, Error>),
    Read(Reading),
    Clipboard(Done),
    Quality(quality_lane::Done),
}

/// What the shell supplies of its platform, as the session's thread holds it.
#[derive(Clone)]
struct Platform {
    services: Arc<dyn PlatformServices>,
    clipboard: Option<Arc<dyn PlatformClipboard>>,
    audio_target: PlayoutTarget,
}

/// The clipboard of a session that settled the feature with input, and whose shell has one.
struct ClipboardLane {
    driver: Clipboard,
    platform: Arc<dyn PlatformClipboard>,
    /// The one clipboard message that is being written. No other is given to the lane
    /// until this one was seen through.
    receipt: Option<SendReceipt>,
}

/// Nanoseconds on the core's clock, as the clipboard's engine takes time.
fn now_ns() -> u64 {
    u64::try_from(clock::now().as_nanos()).unwrap_or(u64::MAX)
}

/// Where a `control` message names its kind: after the magic and the wire version.
const CONTROL_KIND_AT: usize = 5;

/// The session ends because its host broke the protocol.
const BROKEN: SessionState = SessionState::Failed {
    reason: FailReason::Protocol,
};

/// What a session keeps when it joins its host again after the connection was lost: its
/// retry policy, which counts the time to come back from the loss; the numbers it reports;
/// the serials of its attempts and of its sound's buffers, which its presenter and the
/// shell's output tell apart by; the routes that stayed silent; and the display it showed,
/// which it asks the host for again. Everything else was the lost connection's.
struct Kept {
    policy: Retry,
    attempts: u32,
    quiet: onlink::Quiet,
    sampler: Sampler,
    /// None for a session's first admission, whose lane is made for what it settled.
    audio: Option<AudioLane>,
    first_presented_us: Option<i64>,
    harmful_recovery_at_us: Option<i64>,
    /// The place in the host's list of the display shown when the connection was lost.
    display: Option<u8>,
}

impl Kept {
    /// What a session's first admission starts from.
    fn new(policy: Retry) -> Self {
        Self {
            policy,
            attempts: 0,
            quiet: onlink::Quiet::default(),
            sampler: Sampler::default(),
            audio: None,
            first_presented_us: None,
            harmful_recovery_at_us: None,
            display: None,
        }
    }
}

struct Running {
    shared: Arc<Shared>,
    services: Arc<dyn PlatformServices>,
    session: Session,
    route: onlink::Route,
    keeps_media_inside_tailscale: bool,
    allows_loopback: Loopback,
    binding: [u8; 32],
    wants_input: bool,
    /// What the offers ask the host for (`StartOptions::codec`).
    codec_preference: CodecPreference,
    /// The codecs this session no longer offers: an attempt in each of them ended because this
    /// computer could not decode it. H.264 is never among them, since every host encodes it.
    given_up: CodecSet,
    has_viewport: bool,
    has_audio: bool,
    has_ecn: bool,
    has_v2_ll: bool,
    has_hevc_444: bool,
    /// The host's cursor, where the session settled `cursor`.
    cursor: Cursor,
    /// The `control` signals the host sent in the last second.
    host_controls: Arrivals,
    /// The mode the host was last told, and when.
    mode_sent: Option<(CursorMode, Duration)>,
    /// The host greeted since: it does not know the mode.
    owes_mode: bool,
    mode_receipt: Option<SendReceipt>,
    clipboard: Option<ClipboardLane>,
    clipboard_done: mpsc::UnboundedReceiver<Done>,
    clipboard_done_from: mpsc::UnboundedSender<Done>,
    /// What the shell was last told of the path.
    path_told: Option<PathInfo>,
    policy: Retry,
    list: Option<List>,
    lists: u64,
    /// The newest reading of the platform, when it was made for the newest list.
    words: Option<Words>,
    /// The list a reading is under way for. One reading at a time.
    reading: Option<u64>,
    readings: mpsc::UnboundedReceiver<Reading>,
    readings_from: mpsc::UnboundedSender<Reading>,
    /// Routed routes to the host that stayed silent: they are not tried again until this
    /// computer's network cards change.
    quiet: onlink::Quiet,
    /// Since when the host's list is waited for.
    list_awaited_since: Duration,
    attempt: Option<Attempt>,
    attempts: u32,
    /// When the next attempt is due. None while one runs, and while none is to follow.
    next_offer_at: Option<Duration>,
    /// When the session last moved to a cheaper address, on the endpoint's clock.
    upgraded_at_us: Option<i64>,
    events: mpsc::UnboundedReceiver<(u32, u32, u32)>,
    events_from: mpsc::UnboundedSender<(u32, u32, u32)>,
    /// DM messages the `direct` lane has not taken yet, oldest first.
    outbox: VecDeque<Vec<u8>>,
    receipts: Vec<SendReceipt>,
    viewport_receipt: Option<SendReceipt>,
    sampler: Sampler,
    next_sample_at: Duration,
    quality: QualityLane,
    audio: AudioLane,
    mic: MicLane,
    displays: DisplayLane,
    app_window: AppWindowLane,
    stills: StillLane,
}

impl Running {
    /// None for a session that gives no binding: no Direct attempt may start on it. `kept`
    /// is what a session that joined its host again carries over ([`Kept`]).
    fn new(
        shared: Arc<Shared>,
        session: Session,
        options: StartOptions,
        platform: &Platform,
        allows_loopback: Loopback,
        kept: Kept,
    ) -> Option<Self> {
        let binding = *session.direct_binding()?.as_bytes();
        let Platform {
            services,
            clipboard,
            audio_target,
        } = platform.clone();
        let Kept {
            policy,
            attempts,
            quiet,
            sampler,
            audio,
            first_presented_us,
            harmful_recovery_at_us,
            display,
        } = kept;
        let features = session.features();
        let wants_input = features.contains(FEATURE_INPUT);
        let has_audio = features.contains(FEATURE_AUDIO);
        let has_mic = features.contains(FEATURE_MICROPHONE);
        let has_displays = features.contains(FEATURE_DISPLAYS);
        let has_app_window = features.contains(FEATURE_APP_WINDOW);
        let has_stills = features.contains(FEATURE_STILLS);
        // A session without input moves no text either way: it is one for looking.
        let has_clipboard = wants_input && features.contains(FEATURE_CLIPBOARD);
        let clipboard = clipboard.filter(|_| has_clipboard);
        // Whether the session syncs as it stands, the saved setting until the person turned
        // it: the input lane holds a paste only where this session has a clipboard lane to
        // answer it.
        let has_lane = clipboard.is_some();
        let sync_mode = shared.input_setting(|lane| {
            lane.set_has_clipboard(has_lane);
            lane.clipboard_sync_mode()
        });
        let clipboard = clipboard.map(|platform| ClipboardLane {
            driver: Clipboard::new(
                sync_mode,
                Reach {
                    clipboard: true,
                    keys: features.contains(FEATURE_CLIPBOARD_KEYS),
                },
                Settled::of(features),
            ),
            platform,
            receipt: None,
        });
        let host_platform = session
            .reported_peer_platform()
            .map(|platform| match platform {
                PeerPlatform::Macos => HostPlatform::Macos,
                PeerPlatform::Windows => HostPlatform::Windows,
                PeerPlatform::Linux => HostPlatform::Linux,
            });
        let admitted = Admitted {
            features: features.names().to_vec(),
            host_platform,
            is_this_device: session.is_self_tailscale_peer(),
            has_input: wants_input,
        };
        let is_tailscale_session = matches!(session.peer_identity(), PeerIdentity::Tailscale(_));
        let route = onlink::Route {
            is_tailscale_session,
            keeps_media_inside_tailscale: options.media_inside_tailscale,
            signaling_peer: session.peer_ip(),
            tries_routed: true,
        };
        shared.set_host_key(session.host_key().map(|key| key.to_vec()));
        let now = clock::now();
        let (events_from, events) = mpsc::unbounded_channel();
        let (readings_from, readings) = mpsc::unbounded_channel();
        let (clipboard_done_from, clipboard_done) = mpsc::unbounded_channel();
        shared.admitted(admitted);
        let audio = match audio {
            Some(mut lane) => {
                lane.readmitted(&shared, has_audio);
                lane
            }
            None => AudioLane::new(has_audio, audio_target),
        };
        let mut quality = QualityLane::new(options.quality, options.forget_quality);
        quality.first_presented_us = first_presented_us;
        quality.harmful_recovery_at_us = harmful_recovery_at_us;
        // Default-OFF invariant: ensure any stray `wanted = true` set while connecting or
        // recovering is cleared before this connection begins (while preserving a sticky
        // `TurnedOffReconnect` notice if `wanted` was already false).
        shared.mic.force_off(None);
        let mut running = Self {
            keeps_media_inside_tailscale: is_tailscale_session && options.media_inside_tailscale,
            wants_input,
            codec_preference: options
                .codec
                .map_or(CodecPreference::Automatic, CodecPreference::Prefer),
            given_up: CodecSet::empty(),
            has_viewport: session.features().contains(FEATURE_VIEWPORT),
            has_audio,
            has_ecn: session.features().contains(FEATURE_ECN),
            has_v2_ll: session.features().contains(FEATURE_V2_LOW_LATENCY),
            has_hevc_444: session.features().contains(FEATURE_HEVC_444),
            cursor: Cursor::default(),
            host_controls: Arrivals::default(),
            mode_sent: None,
            owes_mode: false,
            mode_receipt: None,
            clipboard,
            clipboard_done,
            clipboard_done_from,
            path_told: None,
            shared,
            services,
            session,
            route,
            allows_loopback,
            binding,
            policy,
            list: None,
            lists: 0,
            words: None,
            reading: None,
            readings,
            readings_from,
            quiet,
            list_awaited_since: now,
            attempt: None,
            attempts,
            next_offer_at: Some(now),
            upgraded_at_us: None,
            events,
            events_from,
            outbox: VecDeque::new(),
            receipts: Vec::new(),
            viewport_receipt: None,
            sampler,
            next_sample_at: now + SAMPLE_INTERVAL,
            quality,
            audio,
            mic: MicLane::new(has_mic),
            displays: DisplayLane::new(has_displays, display.or(options.display)),
            app_window: AppWindowLane::new(has_app_window, options.app),
            stills: StillLane::new(has_stills),
        };
        if let Some(lane) = &mut running.clipboard {
            // The viewer says first that it takes part; a host answers and never starts.
            lane.driver.connected(now_ns());
            let wake = Arc::clone(&running.shared);
            running
                .session
                .wake_on_clipboard_written(Arc::new(move || wake.wake.notify_one()));
        }
        running.start_quality(now);
        running.start_displays();
        // The shell hears where the sound and microphone stand from the start.
        running.audio.due(&running.shared);
        running.mic.tell(&running.shared);
        Some(running)
    }

    /// Runs the session until it is over, and says how. Its end is the caller's.
    async fn run(&mut self) -> SessionState {
        loop {
            if self.shared.is_closing() {
                break SessionState::Ended {
                    reason: EndedReason::Closed,
                };
            }
            if let Err(error) = self.write() {
                break self.lost(error);
            }
            match self.due(clock::now()).await {
                Ok(None) => {}
                Ok(Some(over)) => break over,
                Err(error) => break self.lost(error),
            }
            let wait = self.wait(clock::now());
            #[cfg(feature = "development")]
            let is_stalled = self.is_signal_stalled();
            let woke = tokio::select! {
                biased;
                () = self.shared.wake.notified() => Woke::Nothing,
                Some(event) = self.events.recv() => Woke::Event(event),
                Some(reading) = self.readings.recv() => Woke::Read(reading),
                Some(done) = self.clipboard_done.recv() => Woke::Clipboard(done),
                Some(done) = self.quality.done.recv() => Woke::Quality(done),
                signal = receive(
                    &mut self.session,
                    wait,
                    #[cfg(feature = "development")]
                    is_stalled,
                ) => Woke::Signal(signal),
            };
            let over = match woke {
                Woke::Nothing | Woke::Signal(Ok(None)) => None,
                Woke::Event(event) => {
                    self.on_event(event, clock::now());
                    None
                }
                Woke::Read(reading) => self.on_reading(reading, clock::now()),
                Woke::Clipboard(done) => {
                    self.on_clipboard_done(done);
                    None
                }
                Woke::Quality(done) => {
                    self.on_quality_done(done);
                    None
                }
                Woke::Signal(Ok(Some(signal))) => self.on_signal(signal),
                Woke::Signal(Err(error)) => Some(self.lost(error)),
            };
            if let Some(over) = over {
                break over;
            }
        }
    }

    // ---- signaling ----------------------------------------------------------------------

    /// Sees through the writes that are under way and gives the `direct` lane what waits.
    /// An error is the session's: a write that failed took the connection with it.
    fn write(&mut self) -> Result<(), Error> {
        let mut index = 0;
        while index < self.receipts.len() {
            match self.receipts[index].try_complete()? {
                Some(()) => drop(self.receipts.swap_remove(index)),
                None => index += 1,
            }
        }
        if let Some(receipt) = &mut self.viewport_receipt {
            if receipt.try_complete()?.is_some() {
                self.viewport_receipt = None;
            }
        }
        while let Some(message) = self.outbox.front() {
            // A full lane takes nothing: the message stays, and its turn comes again.
            match self.session.enqueue_direct(message) {
                Ok(Some(receipt)) => self.receipts.push(receipt),
                Ok(None) => break,
                Err(error) => self.not_carried(error, "direct")?,
            }
            self.outbox.pop_front();
        }
        Ok(())
    }

    /// A lane refused a message. One it does not carry was this side's to make, nothing of
    /// it was sent and the session is open: the message is let go of, and the attempt that
    /// misses it ends by its own rules. Every other error took the connection with it.
    fn not_carried(&self, error: Error, lane: &str) -> Result<(), Error> {
        if error != Error::InvalidProtocol {
            return Err(error);
        }
        self.shared.log.error(
            LogCategory::Session,
            format!("a message the {lane} lane does not carry was not sent"),
        );
        Ok(())
    }

    /// The connection ended under the session. A host closes right behind its last word,
    /// and a failed receive comes before a signal that still waits, so the word is asked
    /// for here: only without one was the connection lost.
    fn lost(&self, error: Error) -> SessionState {
        if let Some(word) = self.session.ended_by_host() {
            return SessionState::Ended {
                reason: ended_reason(word),
            };
        }
        match error {
            Error::Unauthorized | Error::TargetMismatch => SessionState::Failed {
                reason: FailReason::Unauthorized,
            },
            Error::InvalidProtocol | Error::LimitExceeded => SessionState::Failed {
                reason: FailReason::Protocol,
            },
            _ => SessionState::Ended {
                reason: EndedReason::SignalingLost,
            },
        }
    }

    /// One signal from the host. `Some` when it ends the session.
    fn on_signal(&mut self, signal: Signal) -> Option<SessionState> {
        match signal {
            Signal::Direct { message } => self.on_direct(message),
            // The session reads the word itself, and nothing is sent once it was said.
            Signal::Ended { reason } => Some(SessionState::Ended {
                reason: ended_reason(reason),
            }),
            Signal::Disconnect => Some(SessionState::Ended {
                reason: EndedReason::HostEnded,
            }),
            Signal::Control { message } => self.on_control(&message),
            Signal::Clipboard { message } => self.on_clipboard(message),
            Signal::Still { message } => self.stills.receive(message).err().map(|_| BROKEN),
            // A `direct` session carries nothing else.
            _ => Some(BROKEN),
        }
    }

    // ---- cursor -------------------------------------------------------------------------

    /// One `control` signal from the host. The session let it through, so it is of a kind
    /// a host sends under a feature both ends settled: the cursor's, a QUALITY_STATE, an
    /// AUDIO_STATE, a DISPLAY_STATE, an APP_WINDOW_STATE or an APP_ICON.
    ///
    /// A cursor message beyond the bound a host is held to is passed over and the session
    /// goes on: this thread stamps a signal when it reads it, so what it takes for a flood
    /// may be what waited while it was busy, and a cursor is not worth a session. `Some`
    /// only for a signal beyond the bound that is no cursor message of a session that
    /// settled the cursor, no QUALITY_STATE, no AUDIO_STATE, no DISPLAY_STATE, no
    /// APP_WINDOW_STATE and no APP_ICON: nothing says how to pass that over.
    fn on_control(&mut self, message: &[u8]) -> Option<SessionState> {
        let now = clock::now();
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::audio::KIND_AUDIO_STATE) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_audio_state(message, now, is_within_bound);
        }
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::mic::KIND_MIC_STATE) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_mic_state(message, now, is_within_bound);
        }
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::quality::KIND_QUALITY_STATE) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_quality_state(message, now, is_within_bound);
        }
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::displays::KIND_DISPLAY_STATE) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_display_state(message, now, is_within_bound);
        }
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::app_window::KIND_APP_WINDOW_STATE) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_app_window_state(message, now, is_within_bound);
        }
        if message.get(CONTROL_KIND_AT) == Some(&rdx_input::app_window::KIND_APP_ICON) {
            let is_within_bound = self.host_controls.admit(now);
            return self.on_app_icon(message, now, is_within_bound);
        }
        let is_settled = self.session.features().contains(FEATURE_CURSOR);
        let heard = if self.host_controls.admit(now) {
            if !is_settled {
                return None;
            }
            self.cursor.receive(message)?
        } else {
            let passed = is_settled.then(|| self.cursor.pass_over(message));
            let Some(heard) = passed.flatten() else {
                let line = "the host sent more control signals than the session reads";
                self.shared.log.error(LogCategory::Session, line.to_owned());
                return Some(BROKEN);
            };
            // The log counts how often the line was held back.
            let line = "cursor messages arrived faster than they are read and were passed over";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
            heard
        };
        // A host that greets has just started its relay and draws its own cursor.
        self.owes_mode |= heard.is_greeting;
        if heard.is_unreadable {
            let line = "a cursor shape the host sent could not be shown";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
        }
        // A session without input shows the cursor the host draws into the video.
        if self.wants_input {
            for event in heard.events {
                self.shared.tell(Told::Cursor(event));
            }
        }
        None
    }

    /// The mode the host is to be told, when there is one to tell: the session settled
    /// `cursor`, the host greeted, and the shell's choice is not what the host was told
    /// last. A session without input leaves the cursor to the host.
    fn mode_owed(&self) -> Option<CursorMode> {
        let is_settled = self.session.features().contains(FEATURE_CURSOR);
        if !is_settled || !self.cursor.is_host_aware() || self.mode_receipt.is_some() {
            return None;
        }
        let wanted = match self.wants_input {
            true => self.shared.cursor_mode(),
            false => CursorMode::Remote,
        };
        let is_told = self.mode_sent.is_some_and(|(sent, _)| sent == wanted);
        (self.owes_mode || !is_told).then_some(wanted)
    }

    /// When a mode that is owed may be sent.
    fn mode_due_at(&self) -> Option<Duration> {
        let since = self.mode_sent.map(|(_, at)| at + MODE_INTERVAL);
        self.mode_owed().map(|_| since.unwrap_or(Duration::ZERO))
    }

    /// Tells the host who draws the cursor: only what changed, one message at a time, and
    /// no more often than [`MODE_INTERVAL`].
    fn send_cursor_mode(&mut self, now: Duration) -> Result<(), Error> {
        if let Some(receipt) = &mut self.mode_receipt {
            if receipt.try_complete()?.is_some() {
                self.mode_receipt = None;
            }
        }
        if self.mode_due_at().is_none_or(|at| now < at) {
            return Ok(());
        }
        let Some(wanted) = self.mode_owed() else {
            return Ok(());
        };
        let message = rdx_input::cursor::encode_mode(wanted);
        match self.session.enqueue_control(&message) {
            Ok(Some(receipt)) => self.mode_receipt = Some(receipt),
            // A full lane: the mode stays owed.
            Ok(None) => return Ok(()),
            // A mode the lane does not carry is not tried again.
            Err(error) => self.not_carried(error, "control")?,
        }
        self.mode_sent = Some((wanted, now));
        self.owes_mode = false;
        Ok(())
    }

    // ---- clipboard ----------------------------------------------------------------------

    /// One clipboard message from the host. The session let it through only where both
    /// ends settled `clipboard`; on a session that takes no part in it (one without input)
    /// a host has nothing to answer, and a message of its own making breaks the protocol.
    fn on_clipboard(&mut self, message: ClipboardMessage) -> Option<SessionState> {
        let Some(lane) = &mut self.clipboard else {
            return Some(BROKEN);
        };
        if lane.driver.receive(message, now_ns()).is_err() {
            return Some(BROKEN);
        }
        self.after_clipboard();
        None
    }

    /// A call of the platform's clipboard came back.
    fn on_clipboard_done(&mut self, done: Done) {
        if let Some(lane) = &mut self.clipboard {
            lane.driver.done(done, now_ns());
        }
        self.after_clipboard();
    }

    /// What the facade's calls left for this thread, each taken by its lane in the order it
    /// was asked: the stills' here, the rest by the clipboard. A state when it ends the
    /// session: a host that did not end a still that was given up on.
    fn asks_due(&mut self, now: Duration) -> Option<SessionState> {
        let asked = self.shared.asked();
        let mut for_clipboard = Vec::with_capacity(asked.len());
        for ask in asked {
            match ask {
                Ask::Still(target, call) => self.stills.ask(target, call, now),
                Ask::StillCancel(operation) => self.stills.cancel(operation, now),
                ask => for_clipboard.push(ask),
            }
        }
        let is_broken = self.stills.due(now).is_err();
        self.clipboard_due(for_clipboard);
        is_broken.then_some(BROKEN)
    }

    /// What the facade's calls left for the clipboard, and the deadline of the action under
    /// way. Nothing the shell asks for ends the session: what cannot be done is told so.
    fn clipboard_due(&mut self, asked: Vec<Ask>) {
        let Some(lane) = &mut self.clipboard else {
            // No clipboard on this session: each ask is told that it came to nothing.
            asked.into_iter().for_each(|ask| self.shared.refuse(ask));
            return;
        };
        let now = now_ns();
        lane.driver.tick(now);
        for ask in asked {
            match ask {
                Ask::Clipboard(direction, own) => lane.driver.start(direction, own, now),
                // An application's window moves its text with its focus only while the
                // session's sync mode permits automatic moves in that direction.
                Ask::ClipboardAutomatic(direction) if lane.driver.allows_automatic(direction) => {
                    lane.driver.start_automatic(direction, now);
                }
                Ask::ClipboardAutomatic(_) => {}
                Ask::ClipboardCancel => lane.driver.cancel(now),
                Ask::ClipboardCancelFor(operation) => lane.driver.cancel_for(operation, now),
                Ask::ClipboardAccess => lane.driver.request_access(),
                Ask::Keys(note) => lane.driver.keys(note, now),
                Ask::ClipboardSync(mode) => lane.driver.set_sync_mode(mode, now),
                // `asks_due` gives these to the still lane first. A call let go of here would
                // still hear that the session ended.
                Ask::Still(..) | Ask::StillCancel(_) => {}
            }
        }
        lane.driver.due(now);
        self.after_clipboard();
    }

    /// Tells the shell what the clipboard came to, and starts the calls of the platform it
    /// asks for, each on a blocking task: a clipboard call may wait for another program.
    fn after_clipboard(&mut self) {
        let Some(lane) = &mut self.clipboard else {
            return;
        };
        for event in lane.driver.take_events() {
            self.shared.tell(Told::Clipboard(event));
        }
        for note in lane.driver.take_notes() {
            self.shared.note_automatic_clipboard(note);
        }
        for job in lane.driver.take_jobs() {
            let (platform, done) = (lane.platform.clone(), self.clipboard_done_from.clone());
            tokio::task::spawn_blocking(move || {
                let _ = done.send(call_platform(platform.as_ref(), job));
            });
        }
        self.sync_paste();
    }

    /// Applies a choice and the paste releases on the input lane, which holds the paste
    /// keys: each release names the hold it is for, so one for a paste the lane already
    /// dropped sends nothing.
    fn sync_paste(&mut self) {
        let Some(lane) = &mut self.clipboard else {
            return;
        };
        let sync = lane.driver.take_lane_sync();
        let releases = lane.driver.take_releases();
        if sync.is_none() && releases.is_empty() {
            return;
        }
        self.shared.input(|lane, now, send| {
            if let Some(sync_mode) = sync {
                lane.set_clipboard_sync_mode(sync_mode);
            }
            for (hold, release) in releases {
                let forward = release == Release::Forward;
                lane.release_held_paste(hold, forward, now, send);
            }
        });
    }

    /// Gives the clipboard lane the next message, once the one before it was written.
    fn send_clipboard(&mut self) -> Result<(), Error> {
        let Some(lane) = &mut self.clipboard else {
            return Ok(());
        };
        if let Some(receipt) = &mut lane.receipt {
            if receipt.try_complete()?.is_some() {
                lane.receipt = None;
            }
        }
        let is_settled = self.session.features().contains(FEATURE_CLIPBOARD);
        if lane.receipt.is_some() || !is_settled {
            return Ok(());
        }
        let Some(message) = lane.driver.next_message() else {
            return Ok(());
        };
        let refused = match self.session.enqueue_clipboard(message) {
            Ok(Some(receipt)) => {
                lane.receipt = Some(receipt);
                None
            }
            // The lane is this thread's alone and was empty: it takes the message next time.
            Ok(None) => return Ok(()),
            Err(error) => Some(error),
        };
        lane.driver.sent();
        match refused {
            Some(error) => self.not_carried(error, "clipboard"),
            None => Ok(()),
        }
    }

    // ---- path ---------------------------------------------------------------------------

    /// Tells the shell what the pill says of the path, when media has one and what is said
    /// of it changed.
    fn tell_path(&mut self, class: Option<PathClass>) {
        let Some(class) = class else {
            return;
        };
        let tunnel = self.session.tailscale_path().map(|path| path.route);
        let path = told::path(self.route.is_tailscale_session, class, tunnel.as_ref());
        if self.path_told.as_ref() != Some(&path) {
            self.path_told = Some(path.clone());
            self.shared.tell(Told::Path(path));
        }
    }

    /// One DM message from the host, in the order it arrived: a list to the endpoint's
    /// `paths`, everything else to its `control`.
    fn on_direct(&mut self, message: Vec<u8>) -> Option<SessionState> {
        if !is_dm_paths(&message) {
            if let Some(attempt) = &self.attempt {
                // A message the endpoint refuses is one it fails its own attempt over.
                let _ = attempt.endpoint.control(&message);
            }
            return None;
        }
        let Ok(entries) = decode_paths(&message, self.allows_loopback.is_allowed()) else {
            // A list outside the rules is no list: nothing is sent to what it names. An
            // attempt that runs fails over it itself, and tells the host.
            self.list = None;
            self.words = None;
            return match self.running() {
                Some(attempt) => {
                    let _ = attempt.endpoint.paths(&message, &[]);
                    None
                }
                None => Some(SessionState::Failed {
                    reason: FailReason::Attempt(Reason::InvalidAnswer),
                }),
            };
        };
        self.lists += 1;
        let list = List {
            bytes: message,
            entries,
            serial: self.lists,
        };
        self.hand_on(&list);
        self.list = Some(list);
        self.words = None;
        self.read_platform();
        None
    }

    /// Gives the running attempt a list that just arrived, before anything that arrived
    /// after it: the host's answer binds the attempt's keys to its newest list. The platform
    /// has not been asked about this list yet, so each entry keeps the word its address had
    /// in the list before, and an address that is new has none until the reading is back.
    fn hand_on(&mut self, list: &List) {
        let earlier = self.list.as_ref().map(|list| &list.entries[..]);
        let earlier: Vec<IpAddr> = earlier
            .unwrap_or_default()
            .iter()
            .map(|entry| entry.address)
            .collect();
        let Some(attempt) = self.running() else {
            return;
        };
        let words = attempt.eligible.iter().copied();
        let known: Vec<(IpAddr, Option<Via>)> = earlier.into_iter().zip(words).collect();
        let word = |entry: &PathEntry| {
            let had = known.iter().find(|(address, _)| *address == entry.address);
            had.and_then(|(_, via)| *via)
        };
        let eligible: Vec<Option<Via>> = list.entries.iter().map(word).collect();
        Self::give(attempt, list, eligible);
    }

    /// Gives `attempt`'s endpoint `list` with this viewer's word on each entry.
    fn give(attempt: &mut Attempt, list: &List, eligible: Vec<Option<Via>>) {
        // An endpoint that had stopped by itself takes no list, and says so.
        let was_taken = attempt.endpoint.paths_via(&list.bytes, &eligible).is_ok();
        attempt.eligible = eligible;
        attempt.list_serial = list.serial;
        // An attempt whose address the list no longer offers stops inside that call.
        if was_taken && attempt.endpoint.state() == STATE_STOPPED {
            attempt.was_moved_by_a_list = true;
        }
    }

    /// The attempt that runs: one whose endpoint has not ended.
    fn running(&mut self) -> Option<&mut Attempt> {
        self.attempt
            .as_mut()
            .filter(|attempt| attempt.end.is_none())
    }

    /// Asks the platform about the newest list's entries, on a blocking task: this
    /// computer's interfaces, the route to each entry and the local address the system
    /// would send to it from. One reading at a time; its answer is a wake of this thread.
    /// Nothing of it is kept beyond the words and the interfaces, and nothing is logged.
    fn read_platform(&mut self) {
        let Some(list) = self.list.as_ref().filter(|_| self.reading.is_none()) else {
            return;
        };
        let serial = list.serial;
        let entries = list.entries.clone();
        let services = self.services.clone();
        let route = onlink::Route {
            tries_routed: self.policy.tries_routed(),
            ..self.route
        };
        let quiet = self.quiet.routes().to_vec();
        let readings = self.readings_from.clone();
        self.reading = Some(serial);
        tokio::task::spawn_blocking(move || {
            // The shell's code runs here. Its panic is the session's failure, as on any
            // of the core's threads, and must not leave the session waiting for an answer.
            let read = AssertUnwindSafe(|| {
                let interfaces = services.local_interfaces();
                let system = onlink::System {
                    interfaces: &interfaces,
                    sending_from: &onlink::sending_address,
                    route_interface: &|destination| services.route_interface(destination),
                };
                let eligible = onlink::eligible(&entries, &system, route, &quiet);
                (eligible, interfaces)
            });
            let outcome = catch_unwind(read).ok();
            let _ = readings.send(Reading { serial, outcome });
        });
    }

    /// A reading came back. `Some` when it ends the session.
    fn on_reading(&mut self, reading: Reading, now: Duration) -> Option<SessionState> {
        self.reading = None;
        let Some((eligible, interfaces)) = reading.outcome else {
            return Some(SessionState::Failed {
                reason: FailReason::Internal,
            });
        };
        // Another network card, or a card in another network: what was silent before is
        // asked again, by a reading of its own.
        if self.quiet.observe(&interfaces) {
            self.read_platform();
            return None;
        }
        let Some(list) = self
            .list
            .as_ref()
            .filter(|list| list.serial == reading.serial)
        else {
            // For a list that is no longer the newest. The newest one's is asked for.
            self.read_platform();
            return None;
        };
        let mut eligible = eligible;
        // The reading was asked for a while ago: an attempt may have ended on a routed
        // address since, or a route gone quiet.
        let tries_routed = self.policy.tries_routed();
        onlink::withdraw(
            &list.entries,
            &mut eligible,
            tries_routed,
            self.quiet.routes(),
        );
        #[cfg(feature = "development")]
        self.fail_probes(&list.entries, &mut eligible);
        let attempt = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.end.is_none());
        if let Some(attempt) = attempt {
            attempt.eligible_read_at = now;
            // The endpoint is told only when this viewer's word on an entry changed.
            if attempt.list_serial != list.serial || attempt.eligible != eligible {
                Self::give(attempt, list, eligible.clone());
            }
        }
        self.words = Some(Words {
            serial: reading.serial,
            eligible,
            read_at: now,
        });
        None
    }

    /// The words of a reading made for the newest list and no earlier than `since`.
    fn words_since(&self, since: Duration) -> Option<&Words> {
        let serial = self.list.as_ref()?.serial;
        self.words
            .as_ref()
            .filter(|words| words.serial == serial && words.read_at >= since)
    }

    /// The `probe_fail` fault: no address of the failed class is probed.
    #[cfg(feature = "development")]
    fn fail_probes(&self, entries: &[PathEntry], eligible: &mut [Option<Via>]) {
        let now = std::time::Instant::now();
        let Some(fault) = self.shared.dev.faults.active(Kind::ProbeFail, now) else {
            return;
        };
        for (entry, local) in entries.iter().zip(eligible) {
            if u32::from(entry.class.code()) == fault.param {
                *local = None;
            }
        }
    }

    // ---- attempts -----------------------------------------------------------------------

    /// One event of an endpoint, from its receive thread. Events of an endpoint that is no
    /// longer the attempt's are nobody's.
    fn on_event(&mut self, (id, kind, detail): (u32, u32, u32), now: Duration) {
        let Some(attempt) = self.attempt.as_mut().filter(|attempt| attempt.id == id) else {
            return;
        };
        match kind {
            EVENT_CONTROL => self.take_control(),
            EVENT_STATE => {
                let reason = u8::try_from(detail >> 8).ok().and_then(Reason::from_code);
                match detail & 0xff {
                    STATE_ACTIVE => {
                        attempt.is_on_routed = attempt.endpoint.selected_is_routed();
                        let path = attempt.endpoint.selected_path();
                        self.shared.set_selected_path(path);
                        let class = path.map_or("none", |path| path.name());
                        // Through a router of the site, where the entry was tried as one.
                        let is_routed = attempt.is_on_routed;
                        let reach = if is_routed { ", routed" } else { "" };
                        let codec = attempt
                            .endpoint
                            .codec()
                            .map_or("none", |codec| codec.name());
                        self.shared.log.notice(
                            LogCategory::Path,
                            format!(
                                "attempt {id} validated, path class {class}{reach}, codec {codec}"
                            ),
                        );
                        #[cfg(feature = "development")]
                        self.shared.dev.record(
                            "attempt",
                            serde_json::json!({
                                "attempt": id,
                                "phase": "validated",
                                "path_class": path.map(|path| path.name()),
                                "routed": is_routed,
                                "datagram_size": attempt.endpoint.datagram_size(),
                                "codec": codec,
                            }),
                        );
                        self.mic.attempt_active(id, &attempt.endpoint);
                        self.tell_path(path);
                    }
                    STATE_PRESENTING => {
                        attempt.presenting_since = Some(now);
                        attempt.progress.2 = now;
                        let first = &mut self.quality.first_presented_us;
                        first.get_or_insert_with(clock::now_us);
                        self.policy.presenting();
                        self.shared.set_state(SessionState::Presenting, None);
                    }
                    state @ (STATE_FAILED | STATE_STOPPED) => {
                        // The watchdog's own stop is known already.
                        attempt.end.get_or_insert(End {
                            reason: reason.unwrap_or(Reason::InternalError),
                            is_stopped: state == STATE_STOPPED,
                            at: now,
                        });
                        // The lease and mic end with the attempt, before anything of the next.
                        self.shared.input_ended();
                        self.mic.attempt_ended(&self.shared, id);
                        self.take_control();
                    }
                    _ => {}
                }
            }
            EVENT_INPUT if detail == INPUT_READY && attempt.end.is_none() => {
                self.shared.input_ready(attempt.endpoint.clone());
                self.give_grant();
            }
            EVENT_GRANT => self.give_grant(),
            _ => {}
        }
    }

    /// The endpoint's DM messages, for the `direct` lane.
    fn take_control(&mut self) {
        if let Some(attempt) = &self.attempt {
            while let Some(message) = attempt.endpoint.take_control() {
                self.outbox.push_back(message);
            }
        }
    }

    /// Gives the input scheduler the grant that waits, while the attempt's lane is ready.
    fn give_grant(&mut self) {
        let Some(attempt) = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.end.is_none())
        else {
            return;
        };
        if !self.shared.is_input_ready() {
            return;
        }
        let Some(body) = attempt.endpoint.take_grant() else {
            return;
        };
        // The `grant_drop` fault: the grant is taken and never given to the lane.
        #[cfg(feature = "development")]
        if self
            .shared
            .dev
            .faults
            .active(Kind::GrantDrop, std::time::Instant::now())
            .is_some()
        {
            return;
        }
        // The endpoint fails its attempt on a body that is no grant.
        if let Ok(grant) = rdx_input::viewer::parse_grant(&body) {
            self.shared
                .input(|lane, now, send| lane.granted(grant, now, send));
        }
    }

    /// Makes the next attempt: a new endpoint, given the newest list before its offer, with
    /// the words of a reading made since the offer was due, less what the session stopped
    /// trying since they were read.
    fn start_attempt(&mut self, now: Duration, mut eligible: Vec<Option<Via>>) {
        let Some(list) = &self.list else {
            return;
        };
        let tries_routed = self.policy.tries_routed();
        onlink::withdraw(
            &list.entries,
            &mut eligible,
            tries_routed,
            self.quiet.routes(),
        );
        if eligible.iter().all(Option::is_none) {
            // Offering would spend one of the host's offers on an attempt that sends
            // nothing. The interfaces are read again soon.
            self.next_offer_at = Some(now + NO_ADDRESS_RECHECK);
            self.shared.log.repeating(
                LogLevel::Notice,
                LogCategory::Path,
                "no offered address can be used from this network",
                now,
            );
            return;
        }
        self.attempts += 1;
        let id = self.attempts;
        let frames = Arc::new(AttemptFrames::new(id, self.shared.frames.clone()));
        let on_frame = {
            let frames = frames.clone();
            Box::new(move |frame: &rdx_direct_media::viewer::DmFrame<'_>| frames.frame(frame))
        };
        let on_event = {
            let (frames, events) = (frames.clone(), self.events_from.clone());
            Box::new(move |kind: u32, detail: u32| {
                if kind == EVENT_STATE {
                    match detail & 0xff {
                        STATE_PRESENTING => frames.presenting(),
                        STATE_FAILED | STATE_STOPPED => frames.ended(detail >> 8),
                        _ => {}
                    }
                }
                let _ = events.send((id, kind, detail));
            })
        };
        let wants_input = if self.wants_input { WANT_INPUT_LANE } else { 0 };
        let loopback = if self.allows_loopback.is_allowed() {
            ALLOW_LOOPBACK
        } else {
            0
        };
        let flags = wants_input | loopback;
        let made = ViewerEndpoint::new_for(DmVersion::V2, flags, on_frame, on_event);
        // The session's sound, before anything else is asked of the endpoint.
        self.shared
            .sound
            .set_allow_20ms(self.has_v2_ll && self.has_audio);
        let made = made.inspect(|endpoint| self.audio.listen_on(&self.shared, endpoint, id));
        let offer = made.ok().map(Arc::new).and_then(|endpoint| {
            #[cfg(feature = "development")]
            self.shared.dev.faults.set_on(&endpoint);
            endpoint.paths_via(&list.bytes, &eligible).ok()?;
            if let Some(at_us) = self.upgraded_at_us {
                endpoint.upgraded_at(at_us).ok()?;
            }
            // The codecs of the presenter attached now but those given up, and the one the
            // user asked for. Only advertise HEVC 4:4:4 when the session settled `hevc-444`
            // (so legacy hosts never see codec id 5 or bit 4).
            let mut decoders = offered_codecs(self.shared.frames.decoders(), self.given_up);
            if !self.has_hevc_444 {
                decoders = decoders.without(VideoCodec::Hevc444);
            }
            let preference = match self.codec_preference {
                CodecPreference::Prefer(VideoCodec::Hevc444) if !self.has_hevc_444 => {
                    if decoders.contains(VideoCodec::Hevc) {
                        CodecPreference::Prefer(VideoCodec::Hevc)
                    } else {
                        CodecPreference::Automatic
                    }
                }
                other => other,
            };
            endpoint.set_codecs(decoders, preference).ok()?;
            if self.has_ecn {
                endpoint.enable_ecn();
            }
            if self.has_v2_ll {
                endpoint.enable_compact_ping();
                endpoint.enable_unpadded_shards();
                endpoint.enable_adaptive_fec();
                if self.has_audio {
                    endpoint.enable_audio_low_data();
                }
            }
            let cap = self.policy.datagram_cap();
            let offer = endpoint.offer_standalone(self.binding, cap).ok()?;
            Some((endpoint, offer))
        });
        self.next_offer_at = None;
        let Some((endpoint, offer)) = offer else {
            // No endpoint, or one that took no list: this computer's own failure, which is
            // never final by itself.
            let _ = self.after_end(now, Reason::SocketError, None);
            return;
        };
        self.shared.frames.running(id, endpoint.clone());
        self.policy.offered(now);
        self.outbox.push_back(offer);
        self.shared.log.notice(
            LogCategory::Attempt,
            format!(
                "attempt {id} offered, datagram cap {}",
                self.policy.datagram_cap()
            ),
        );
        #[cfg(feature = "development")]
        self.shared.dev.record(
            "attempt",
            serde_json::json!({
                "attempt": id,
                "phase": "offered",
                "datagram_cap": self.policy.datagram_cap(),
            }),
        );
        self.attempt = Some(Attempt {
            id,
            endpoint,
            frames,
            eligible,
            list_serial: list.serial,
            eligible_read_at: now,
            is_on_routed: false,
            presenting_since: None,
            end: None,
            was_moved_by_a_list: false,
            progress: (0, self.shared.frames.presented(), now),
        });
    }

    /// Lets go of an attempt: nothing of it is used again, and its endpoint stops on a
    /// thread that may wait for it, since a presenter can hold its receive thread.
    async fn retire(&mut self, attempt: Attempt, reason: Reason, is_retreat: bool) {
        self.note_silent(attempt.id, attempt.endpoint.silent_routed());
        #[cfg(not(feature = "development"))]
        let _ = is_retreat;
        #[cfg(feature = "development")]
        self.shared.dev.record(
            "attempt",
            serde_json::json!({
                "attempt": attempt.id,
                "phase": "ended",
                "reason": reason.name(),
                "routed_retreat": is_retreat,
                "path_class": attempt.endpoint.selected_path().map(|path| path.name()),
                "datagram_size": attempt.endpoint.datagram_size(),
            }),
        );
        self.shared.input_ended();
        attempt.frames.let_go();
        self.shared.frames.stopped_running();
        self.shared.set_selected_path(None);
        let ended = attempt.endpoint.stats();
        self.sampler.attempt_ended(&ended);
        self.audio.attempt_ended(&self.shared, attempt.id, &ended);
        self.mic.attempt_ended(&self.shared, attempt.id);
        let Attempt {
            id,
            endpoint,
            frames,
            ..
        } = attempt;
        let stopped = tokio::task::spawn_blocking(move || drop(endpoint));
        if tokio::time::timeout(RETIRE_WAIT, stopped).await.is_ok() {
            frames.ended(u32::from(reason.code()));
        } else {
            self.shared.log.error(
                LogCategory::Media,
                format!("attempt {id}: the presenter holds its frame thread"),
            );
        }
    }

    /// The attempt's endpoint ended: what follows. `Some` when it ends the session.
    async fn finish_attempt(&mut self, now: Duration) -> Option<SessionState> {
        let attempt = self.attempt.take()?;
        let end = attempt.end?;
        self.take_control_of(&attempt);
        let host_reason = host_reason(&attempt.endpoint);
        let presented_for = attempt
            .presenting_since
            .map(|since| end.at.saturating_sub(since));
        let own_move = end.is_stopped && end.reason == Reason::Superseded;
        let host_move =
            end.reason == Reason::ClosedByPeer && host_reason == Some(Reason::Superseded);
        if own_move && !attempt.was_moved_by_a_list {
            self.upgraded_at_us = Some(clock::now_us());
        }
        // The host's own reason, where the host closed the attempt.
        let reason = match (end.reason, host_reason) {
            (Reason::ClosedByPeer, Some(host)) => host,
            (reason, _) => reason,
        };
        let id = attempt.id;
        let codec = attempt.endpoint.codec();
        // An attempt on a routed address that never presented, or presented and lost its
        // picture or its host: the tailnet address worked before routed addresses were
        // tried, and is not given up for a path that does not hold.
        let is_moved = own_move || host_move;
        let is_retreat =
            attempt.is_on_routed && !is_moved && self.policy.ended_on_routed(reason, presented_for);
        if is_retreat {
            self.shared.log.notice(
                LogCategory::Path,
                format!(
                    "attempt {id} on a routed address gave no picture or lost it: none is tried again"
                ),
            );
        }
        self.retire(attempt, reason, is_retreat).await;
        if own_move || host_move {
            // Moved, not lost: offer again at once and count no failure.
            let at = self.policy.moved(now, presented_for);
            self.next_offer_at = Some(at);
            self.shared.log.notice(
                LogCategory::Attempt,
                format!("attempt {id} moved to another address"),
            );
            #[cfg(feature = "development")]
            self.record_retry(now, Reason::Superseded, Next::Offer { at });
            let reason = Reason::Superseded;
            self.shared
                .set_state(SessionState::Recovering { reason }, None);
            return None;
        }
        if reason == Reason::DecodeFailure {
            self.give_up(id, codec);
        }
        self.after_end(now, reason, presented_for)
    }

    /// The attempt `id` in `codec` ended because this computer could not decode it: the
    /// attempts after it offer the host the other codecs, so that it chooses the next best one.
    /// H.264 is kept, as the codec every host encodes and the last one there is to fall back to.
    fn give_up(&mut self, id: u32, codec: Option<VideoCodec>) {
        let Some(codec) = codec.filter(|codec| *codec != VideoCodec::H264) else {
            return;
        };
        if self.given_up.contains(codec) {
            return;
        }
        self.given_up = self.given_up.with(codec);
        self.shared.log.notice(
            LogCategory::Attempt,
            format!(
                "attempt {id}: {} could not be decoded, so later attempts do not offer it",
                codec.name()
            ),
        );
    }

    /// An attempt ended with `reason`: the next offer, the wait for the host's end, or the
    /// session's failure.
    fn after_end(
        &mut self,
        now: Duration,
        reason: Reason,
        presented_for: Option<Duration>,
    ) -> Option<SessionState> {
        let next = self.policy.ended(now, reason, presented_for);
        // The recoveries the poor-connection notice counts as harm.
        if matches!(
            reason,
            Reason::LossStorm | Reason::NoVideo | Reason::LivenessTimeout
        ) {
            self.quality.harmful_recovery_at_us = Some(clock::now_us());
        }
        let line = match next {
            Next::Offer { at } => format!(
                "attempt ended {}, next in {} ms",
                reason.name(),
                at.saturating_sub(now).as_millis()
            ),
            Next::Wait => format!("attempt ended {}, none follows", reason.name()),
            Next::Fail(_) => format!("attempt ended {}, final", reason.name()),
        };
        if matches!(reason, Reason::HandshakeTimeout | Reason::NoHello) {
            self.shared
                .log
                .notice(LogCategory::Path, "UDP HELLO unanswered".into());
        }
        self.shared.log.notice(LogCategory::Attempt, line);
        #[cfg(feature = "development")]
        self.record_retry(now, reason, next);
        match next {
            Next::Fail(reason) => return Some(SessionState::Failed { reason }),
            Next::Offer { at } => self.next_offer_at = Some(at),
            Next::Wait => self.next_offer_at = None,
        }
        let told = told::attempt(reason, self.keeps_media_inside_tailscale);
        self.shared
            .set_state(SessionState::Recovering { reason }, told);
        None
    }

    /// The session journal's note of what follows an attempt: the delay before the next.
    #[cfg(feature = "development")]
    fn record_retry(&self, now: Duration, reason: Reason, next: Next) {
        let retry_ms = match next {
            Next::Offer { at } => Some(at.saturating_sub(now).as_millis() as u64),
            Next::Wait | Next::Fail(_) => None,
        };
        self.shared.dev.record(
            "attempt",
            serde_json::json!({
                "attempt": self.attempts,
                "phase": "retry",
                "reason": reason.name(),
                "retry_ms": retry_ms,
            }),
        );
    }

    /// Whether the `signal_stall` fault is in effect.
    #[cfg(feature = "development")]
    fn is_signal_stalled(&self) -> bool {
        let now = std::time::Instant::now();
        self.shared
            .dev
            .faults
            .active(Kind::SignalStall, now)
            .is_some()
    }

    fn take_control_of(&mut self, attempt: &Attempt) {
        while let Some(message) = attempt.endpoint.take_control() {
            self.outbox.push_back(message);
        }
    }

    // ---- timers -------------------------------------------------------------------------

    /// Everything that is due at `now`. `Ok(Some)` when it ends the session, `Err` when
    /// the connection ended under a write.
    async fn due(&mut self, now: Duration) -> Result<Option<SessionState>, Error> {
        let has_ended = self
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.end)
            .is_some_and(|end| {
                let host_said = self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| host_reason(&attempt.endpoint).is_some());
                let waits_for_host = end.reason == Reason::ClosedByPeer && !host_said;
                !waits_for_host || now >= end.at + HOST_REASON_WAIT
            });
        if has_ended {
            if let Some(over) = self.finish_attempt(now).await {
                return Ok(Some(over));
            }
        }
        if self.policy.expires_at().is_some_and(|at| now >= at) {
            return Ok(Some(SessionState::Failed {
                reason: self.policy.expired(),
            }));
        }
        let offer_due = self.next_offer_at.filter(|at| now >= *at);
        if let Some(due_at) = offer_due.filter(|_| self.attempt.is_none()) {
            if self.list.is_some() {
                // The network is read for each attempt, after its offer came due.
                match self.words_since(due_at).map(|words| words.eligible.clone()) {
                    Some(eligible) => self.start_attempt(now, eligible),
                    None => self.read_platform(),
                }
            } else if now >= self.list_awaited_since + LIST_WAIT {
                // The host owes its list as the session's first message.
                self.list_awaited_since = now;
                self.shared.log.repeating(
                    LogLevel::Notice,
                    LogCategory::Path,
                    "host offered no path list",
                    now,
                );
                if let Some(over) = self.after_end(now, Reason::AnswerTimeout, None) {
                    return Ok(Some(over));
                }
            }
        }
        if now >= self.next_sample_at {
            self.next_sample_at = now + SAMPLE_INTERVAL;
            self.sample(now);
        }
        let network_changed = self.shared.take_network_changed();
        if network_changed {
            self.quality.refresh_network_now(now);
        }
        let judged_long_ago = self
            .running()
            .is_some_and(|attempt| now >= attempt.eligible_read_at + UPGRADE_ROUND);
        // The upgrade round's reading: interfaces come and go, and an OS path transition
        // triggers an immediate re-evaluation instead of waiting for UPGRADE_ROUND.
        if judged_long_ago || network_changed {
            self.read_platform();
        }
        // A switch that began or ended holds or frees the input before it ticks.
        self.displays_due(now)?;
        self.app_window_due(now)?;
        self.shared.input(|lane, now, send| lane.tick(now, send));
        self.audio.due(&self.shared);
        self.mic_due()?;
        self.send_viewport(now)?;
        self.send_cursor_mode(now)?;
        self.quality_due(now)?;
        if let Some(state) = self.asks_due(now) {
            return Ok(Some(state));
        }
        self.send_clipboard()?;
        self.stills.send(&mut self.session)?;
        self.write()?;
        Ok(None)
    }

    /// The routed routes an attempt's endpoint found silent (`silent_routed`) are left
    /// alone from here on, in this attempt's later lists and in the session's later
    /// attempts, until this computer's network cards change. The log hears of an address
    /// once in a session.
    fn note_silent(&mut self, attempt: u32, silent: Vec<(IpAddr, u32)>) {
        for (address, interface) in silent {
            if self.quiet.note(attempt, address, interface) {
                self.shared.log.notice(
                    LogCategory::Path,
                    "a routed address that stayed silent is left alone".to_owned(),
                );
            }
        }
    }

    /// The watchdog and the session's numbers, every 250 ms.
    fn sample(&mut self, now: Duration) {
        let presented = self.shared.frames.presented();
        let tailscale_path = self
            .session
            .tailscale_path()
            .and_then(|path| match path.route {
                TailscaleRoute::Direct => Some(TailscalePath::Direct),
                TailscaleRoute::Relayed { .. } => Some(TailscalePath::Relayed),
                TailscaleRoute::PeerRelay => Some(TailscalePath::PeerRelay),
                TailscaleRoute::Unknown => None,
            });
        self.shared.set_tailscale_path(tailscale_path);
        // `presented` was read before the picture: a frame presented in between is then
        // counted as decoded and not yet presented, never the other way round.
        let picture = self.shared.frames.picture();
        self.sampler
            .take_delays(|out| self.shared.frames.drain_delays(out));
        let Some(attempt) = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.end.is_none())
        else {
            let mut sample = self.sampler.idle(picture, tailscale_path);
            self.quality_sampled(&mut sample.stats);
            let reported = sample.is_reported;
            (self.audio).sampled(&self.shared, &mut sample.stats, None, now, reported);
            self.mic
                .sampled(&self.shared, &mut sample.stats, now, reported);
            self.shared.set_stats(sample.stats, sample.is_reported);
            return;
        };
        let endpoint = attempt.endpoint.stats();
        let path = attempt.endpoint.selected_path();
        let (id, silent) = (attempt.id, attempt.endpoint.silent_routed());
        self.shared.set_selected_path(path);
        let (delivered, shown, moved_at) = attempt.progress;
        if endpoint.frames_complete != delivered || presented != shown {
            attempt.progress = (endpoint.frames_complete, presented, now);
        } else if attempt.presenting_since.is_some() && now >= moved_at + STALL {
            // The host hears why. The end is taken here and not from the endpoint's event:
            // the thread that would deliver it is the one a presenter holds.
            attempt.endpoint.stop(Reason::NoVideo);
            attempt.end = Some(End {
                reason: Reason::NoVideo,
                is_stopped: false,
                at: now,
            });
            self.shared.input_ended();
            self.mic.attempt_ended(&self.shared, id);
        }
        let mut sample = self.sampler.running(
            now,
            &endpoint,
            presented,
            picture,
            (path, attempt.endpoint.datagram_size()),
            tailscale_path,
        );
        sample.stats.codec = attempt.endpoint.codec();
        self.quality_sampled(&mut sample.stats);
        let reported = sample.is_reported;
        (self.audio).sampled(
            &self.shared,
            &mut sample.stats,
            Some(&endpoint),
            now,
            reported,
        );
        self.mic
            .sampled(&self.shared, &mut sample.stats, now, reported);
        self.shared.set_stats(sample.stats, sample.is_reported);
        self.note_silent(id, silent);
        self.tell_path(path);
    }

    /// The view's size, when one is due, the host granted `viewport`, and the size before
    /// it was written.
    fn send_viewport(&mut self, now: Duration) -> Result<(), Error> {
        if !self.has_viewport || self.viewport_receipt.is_some() {
            return Ok(());
        }
        let Some(viewport) = self.shared.viewport().due(now) else {
            return Ok(());
        };
        let message = rdx_input::viewport::encode(viewport);
        match self.session.enqueue_control(&message) {
            Ok(Some(receipt)) => self.viewport_receipt = Some(receipt),
            // A full lane: the size stays due.
            Ok(None) => return Ok(()),
            // A size the lane does not carry is not tried again.
            Err(error) => self.not_carried(error, "control")?,
        }
        self.shared.viewport().sent(viewport, now);
        Ok(())
    }

    /// How long the thread may sleep: until the earliest thing that is due without a wake.
    fn wait(&self, now: Duration) -> Duration {
        let end = self.attempt.as_ref().and_then(|attempt| attempt.end);
        let offer = self.next_offer_at.filter(|_| self.attempt.is_none());
        let list = offer
            .filter(|_| self.list.is_none())
            .map(|at| at.max(self.list_awaited_since + LIST_WAIT));
        let viewport = self
            .shared
            .viewport()
            .due_at()
            .filter(|_| self.has_viewport && self.viewport_receipt.is_none());
        let clipboard = self.clipboard.as_ref();
        let is_writing = !self.receipts.is_empty()
            || !self.outbox.is_empty()
            || self.viewport_receipt.is_some()
            || self.mode_receipt.is_some()
            || self.quality.is_writing()
            || self.mic.is_writing()
            || self.displays.is_writing()
            || self.app_window.is_writing()
            || self.stills.is_writing();
        let is_moving_text = clipboard.is_some_and(|lane| lane.driver.is_busy());
        let is_syncing = clipboard.is_some_and(|lane| lane.driver.is_syncing());
        let deadlines = [
            // A mode that could not be sent yet is tried again soon.
            self.mode_due_at().map(|at| at.max(now + RECEIPT_POLL)),
            is_moving_text.then_some(now + CLIPBOARD_POLL),
            is_syncing.then_some(now + CLIPBOARD_SYNC_POLL),
            // An ended attempt is looked at again soon: its host's reason may still come.
            end.map(|_| now + RECEIPT_POLL),
            self.policy.expires_at(),
            // An offer that waits for a reading of the platform is woken by its answer.
            offer.filter(|_| self.list.is_some() && self.reading.is_none()),
            list,
            Some(self.next_sample_at),
            self.shared.input_deadline(),
            viewport,
            self.quality_due_at(now),
            self.displays_due_at(now),
            self.app_window_due_at(now),
            self.stills.deadline(),
            is_writing.then_some(now + RECEIPT_POLL),
        ];
        let earliest = deadlines.into_iter().flatten().min();
        let wait = earliest.map_or(LONGEST_WAIT, |at| at.saturating_sub(now));
        // Never a spin: what is due and cannot be done yet is polled, not hammered.
        wait.clamp(Duration::from_millis(1), LONGEST_WAIT)
    }

    // ---- a lost connection --------------------------------------------------------------

    /// The connection to the host was lost at `now` and the session joins the host again:
    /// the attempt stops, an action of the clipboard ends, the connection is closed, and the
    /// window keeps its last frame while the shell is told that the session is recovering.
    /// What the lost connection said of the host's displays is let go of, and the place in
    /// its list of the display shown is returned, which the next connection is asked for.
    async fn lose_host(&mut self, now: Duration) -> Option<u8> {
        if let Some(attempt) = self.attempt.take() {
            let reason = Reason::SessionEnding;
            attempt.endpoint.stop(reason);
            self.retire(attempt, reason, false).await;
        }
        self.mic.lose_host(&self.shared);
        if let Some(lane) = &mut self.clipboard {
            lane.driver.disconnected(now_ns());
        }
        self.after_clipboard();
        self.stills.end(StillError::SessionEnded);
        let _ = self.session.close().await;
        // The host that comes next was told no size and starts its own `layout_gen` sequence.
        self.shared.viewport().unsent();
        self.shared.frames.reset_shown();
        self.policy.lost(now);
        let told = rdx_words::app::RECONNECTING_AFTER_LOSS.to_owned();
        let reason = Reason::LivenessTimeout;
        (self.shared).set_state(SessionState::Recovering { reason }, Some(told));
        self.shared.with_displays(|cell| {
            let list = cell.list();
            let place = list.current.and_then(|current| {
                let index = list.displays.iter().position(|shown| shown.id == current)?;
                u8::try_from(index + 1).ok()
            });
            *cell = DisplayCell::default();
            place
        })
    }

    /// What the session keeps when it joins its host again ([`Kept`]), with `display` from
    /// [`Self::lose_host`]. The rest, all of it the lost connection's, is let go of.
    fn into_kept(self, display: Option<u8>) -> Kept {
        Kept {
            policy: self.policy,
            attempts: self.attempts,
            quiet: self.quiet,
            sampler: self.sampler,
            audio: Some(self.audio),
            first_presented_us: self.quality.first_presented_us,
            harmful_recovery_at_us: self.quality.harmful_recovery_at_us,
            display,
        }
    }

    // ---- the end ------------------------------------------------------------------------

    /// Ends the session as `over`: the attempt stops, this side says its last words where
    /// it is the one that ends, the connection closes, and the shell is told.
    /// `refused` is what a refusal said beyond its reason, said in place of the reason's
    /// own sentence.
    async fn end(mut self, over: SessionState, refused: Option<String>) {
        let ends_itself = matches!(
            over,
            SessionState::Failed { .. }
                | SessionState::Ended {
                    reason: EndedReason::Closed
                }
        );
        if let Some(attempt) = self.attempt.take() {
            let reason = match over {
                SessionState::Ended {
                    reason: EndedReason::Closed,
                } => Reason::UserStopped,
                _ => Reason::SessionEnding,
            };
            attempt.endpoint.stop(reason);
            self.take_control_of(&attempt);
            self.retire(attempt, reason, false).await;
        }
        self.audio.finish(&self.shared);
        self.mic.finish(&self.shared);
        // A clipboard action the session ends under is settled before the end is said. Its
        // lane is kept to the end: a receipt that is let go of cancels its write.
        if let Some(lane) = &mut self.clipboard {
            lane.driver.disconnected(now_ns());
        }
        self.after_clipboard();
        self.stills.end(StillError::SessionEnded);
        if ends_itself {
            self.say_farewell().await;
        }
        self.finish_quality().await;
        let word = match over {
            SessionState::Ended { reason } => host_word(reason),
            _ => None,
        };
        let peer = self.session.peer_identity().clone();
        let _ = self.session.close().await;
        let told = match over {
            SessionState::Failed { reason } => {
                refused.or_else(|| told::failed(reason, self.keeps_media_inside_tailscale))
            }
            // The host's end of the application's window says why the session is over.
            SessionState::Ended { reason } => self
                .app_window
                .ended
                .map(str::to_owned)
                .or_else(|| told::ended(reason, word.map(|word| word.told(&peer)))),
            _ => None,
        };
        self.shared.set_state(over, told);
        // The numbers of a session that is over are its totals: no path, no rates.
        self.shared.set_selected_path(None);
    }

    /// What the attempt still had to say, then the disconnect, each given a moment to be
    /// written. A host that is told nothing ends the session on its own.
    async fn say_farewell(&mut self) {
        let until = clock::now() + FAREWELL;
        while !(self.outbox.is_empty() && self.receipts.is_empty()) && clock::now() < until {
            if self.write().is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let Ok(mut receipt) = self.session.enqueue(Signal::Disconnect) else {
            return;
        };
        while clock::now() < until + FAREWELL {
            if !matches!(receipt.try_complete(), Ok(None)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Not written in time. The receipt is kept until the session was closed: letting
        // go of it before would cancel the write, and what waits behind it.
        self.receipts.push(receipt);
    }
}

/// Makes one call of the shell's clipboard. The shell's code runs here, and its panic is an
/// answer like any other, so that the action it was called for ends: a read or a request for
/// access then failed, and of a write nothing is known.
fn call_platform(platform: &dyn PlatformClipboard, job: Job) -> Done {
    let failed = ClipboardFailure::Failed;
    match job {
        Job::Read {
            id,
            pictures,
            deadline_ms,
            own,
        } => {
            // An action asked with a clipboard of its own calls that one, never this computer's.
            let clipboard = own.as_deref().unwrap_or(platform);
            let read = catch_unwind(AssertUnwindSafe(|| {
                if pictures {
                    clipboard.read_any(deadline_ms)
                } else {
                    clipboard.read_text(deadline_ms)
                }
            }));
            let read = read.unwrap_or(ClipboardRead::Failed { reason: failed });
            Done::Read { id, read }
        }
        Job::Write {
            id,
            text,
            deadline_ms,
            own,
        } => {
            let clipboard = own.as_deref().unwrap_or(platform);
            let wrote = catch_unwind(AssertUnwindSafe(|| clipboard.write_text(text, deadline_ms)));
            let failure = wrote.unwrap_or(Some(ClipboardFailure::TimedOut));
            Done::Write { id, failure }
        }
        Job::WritePicture {
            id,
            png,
            deadline_ms,
            own,
        } => {
            let clipboard = own.as_deref().unwrap_or(platform);
            let wrote = catch_unwind(AssertUnwindSafe(|| {
                clipboard.write_picture(png, deadline_ms)
            }));
            let failure = wrote.unwrap_or(Some(ClipboardFailure::TimedOut));
            Done::Write { id, failure }
        }
        Job::Access { deadline_ms } => {
            let asked = catch_unwind(AssertUnwindSafe(|| platform.request_access(deadline_ms)));
            let failure = asked.unwrap_or(Some(failed));
            Done::Access { failure }
        }
        Job::Mark => {
            let mark = catch_unwind(AssertUnwindSafe(|| platform.change_mark()));
            Done::Mark(mark.unwrap_or(None))
        }
    }
}

/// The reason the host gave for closing an attempt, once its word arrived.
fn host_reason(endpoint: &ViewerEndpoint) -> Option<Reason> {
    u8::try_from(endpoint.stats().host_reason)
        .ok()
        .and_then(Reason::from_code)
        .filter(|reason| *reason != Reason::None)
}

fn ended_reason(word: EndReason) -> EndedReason {
    match word {
        EndReason::AccessRemoved => EndedReason::AccessRemoved,
        EndReason::AccessUnverified => EndedReason::AccessUnverified,
        EndReason::LanHostingOff => EndedReason::LanHostingOff,
        EndReason::HostStopped => EndedReason::HostStopped,
    }
}

/// The host's word behind an end, for its sentence.
fn host_word(reason: EndedReason) -> Option<EndReason> {
    match reason {
        EndedReason::AccessRemoved => Some(EndReason::AccessRemoved),
        EndedReason::AccessUnverified => Some(EndReason::AccessUnverified),
        EndedReason::LanHostingOff => Some(EndReason::LanHostingOff),
        EndedReason::HostStopped => Some(EndReason::HostStopped),
        EndedReason::Closed | EndedReason::HostEnded | EndedReason::SignalingLost => None,
    }
}

/// The codecs an offer names: those the presenter decodes, but the ones the session gave up.
fn offered_codecs(decoders: CodecSet, given_up: CodecSet) -> CodecSet {
    VideoCodec::ALL
        .into_iter()
        .filter(|codec| given_up.contains(*codec))
        .fold(decoders, CodecSet::without)
}
