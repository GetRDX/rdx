use super::*;
use crate::lan_runtime::tests::{create_private, new_store, soon, Removed, DEVELOPMENT, STORES};
use rdx_host::display_switch::{DisplayKey, DisplaySwitch, Displays, PlatformDisplay, Repoint};
use rdx_input::viewport::Viewport;
use rdx_session::lan::{ExperimentalLanHelper, ExperimentalLanHost, LanIngress, PairingCode};
use rdx_session::peer_name::Sharing;
use rdx_session::{
    AuthenticatedIntent, DesktopRequest, Error as SessionError, HostInstance, FEATURE_AUDIO,
    FEATURE_CLIPBOARD,
};
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;

/// Runs one test on a loop of its own, with a pairing store of its own.
fn with_store<T: Future<Output = ()>>(test: impl FnOnce(PathBuf) -> T) {
    let _one_at_a_time = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    let name = format!("rdx-host-wdirect-{}", &rdx_control::nonce().unwrap()[..24]);
    let (store, owned) = new_store(&name);
    let _removed = Removed(owned);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(test(store));
}

fn features_of(names: &[&str]) -> Features {
    Features::new(names.iter().map(|name| (*name).to_owned()).collect()).unwrap()
}

/// What a viewer that paired over LAN and asked for `asked` was answered by a host that does
/// what `service` says, and what the host's admission ended with.
async fn answered(
    store: PathBuf,
    asked: DesktopRequest,
    service: &DesktopService,
) -> (
    std::result::Result<Session, SessionError>,
    std::result::Result<Session, SessionError>,
) {
    let viewer_store = store.with_extension("viewer");
    create_private(&viewer_store);
    let host = ExperimentalLanHost::open(store, DEVELOPMENT, soon())
        .await
        .unwrap();
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let route = socket.local_addr().unwrap();
    let code = PairingCode::generate().unwrap();
    let typed = PairingCode::parse(&code.expose(|code| *code)).unwrap();
    host.open_invitation(code).await.unwrap();
    let viewer = ExperimentalLanHelper::open(viewer_store, DEVELOPMENT, soon())
        .await
        .unwrap();
    let joining = async {
        let paired = viewer.pair(route, typed, soon()).await.unwrap();
        let handle = paired.handle();
        let sharing = Sharing::Unavailable;
        viewer
            .connect_desktop_with(handle, route, None, &sharing, asked, soon())
            .await
    };
    let letting_in = async {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (connection, _) = socket.accept().await.unwrap();
            let ingress = host.ingress(connection, &instance, soon()).await;
            if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request))) =
                ingress
            {
                return request.desktop(service).await;
            }
        }
    };
    let (host_end, viewer_end) = tokio::join!(letting_in, joining);
    (host_end, viewer_end)
}

/// A viewer that asks for every feature there is.
fn asking_everything(transport: Transport) -> DesktopRequest {
    DesktopRequest {
        transport,
        features: features_of(&[
            FEATURE_INPUT,
            FEATURE_VIEWPORT,
            FEATURE_CURSOR,
            FEATURE_CLIPBOARD,
            FEATURE_QUALITY,
            FEATURE_AUDIO,
            FEATURE_DISPLAYS,
            FEATURE_APP_WINDOW,
            FEATURE_ECN,
            FEATURE_V2_LOW_LATENCY,
            FEATURE_HEVC_444,
        ]),
    }
}

/// The Windows Direct host design §9, "Admission answer": a host that serves no session
/// without a WebRTC peer answers a `direct` ask as before, `Unavailable`, at both ends, also
/// while the sound setting is on.
#[test]
fn a_host_that_serves_no_direct_session_tells_a_direct_viewer_so() {
    with_store(|store| async move {
        let service = desktop_service(false, None, true, true);
        let asked = asking_everything(Transport::Direct);
        let (host_end, viewer_end) = answered(store, asked, &service).await;
        assert!(matches!(host_end, Err(SessionError::DirectUnavailable)));
        assert!(matches!(viewer_end, Err(SessionError::DirectUnavailable)));
    });
}

/// §9, "Admission answer", and §4.10: a host that serves `direct` sessions answers exactly
/// what it honours of the ask, in the ask's order, `displays` included (the display-switch
/// design, section 5). It answers `audio` only while it shares sound, and only when built with
/// the codec, and only such a session carries sound. It answers `app-window` on a Windows that
/// captures a window by itself, on every channel, as a macOS host answers it (the app-stream
/// design).
#[test]
fn a_direct_host_answers_what_it_honours_and_sound_only_while_it_shares_it() {
    for shares in [false, true] {
        with_store(|store| async move {
            // Signing, as a host that opened its identity does: one of any channel but
            // development serves no `direct` session without (`answers_direct_now`).
            let identity = HostIdentity::open(store.clone(), DEVELOPMENT, soon()).await;
            let identity = identity.unwrap();
            let service = desktop_service(true, Some(&identity), shares, false);
            let asked = asking_everything(Transport::Direct);
            let (host_end, viewer_end) = answered(store, asked, &service).await;
            let (mut host_end, mut viewer_end) = (host_end.unwrap(), viewer_end.unwrap());
            let mut honoured = vec![
                FEATURE_INPUT,
                FEATURE_VIEWPORT,
                FEATURE_CURSOR,
                FEATURE_CLIPBOARD,
                FEATURE_QUALITY,
            ];
            let has_sound = shares && cfg!(feature = "direct-audio");
            if has_sound {
                honoured.push(FEATURE_AUDIO);
            }
            honoured.push(FEATURE_DISPLAYS);
            if shows_app_windows() {
                honoured.push(FEATURE_APP_WINDOW);
            }
            honoured.push(FEATURE_ECN);
            honoured.push(FEATURE_V2_LOW_LATENCY);
            if crate::direct_media::encoder_codecs().contains(rdx_direct_media::VideoCodec::Hevc444)
            {
                honoured.push(FEATURE_HEVC_444);
            }
            assert_eq!(viewer_end.transport(), Transport::Direct);
            assert_eq!(viewer_end.features().names(), honoured, "{shares}");
            assert_eq!(host_end.features().names(), honoured, "{shares}");
            assert_eq!(carries_sound(&host_end), has_sound, "{shares}");
            let _ = viewer_end.close().await;
            let _ = host_end.close().await;
        });
    }
}

/// The app-stream design: a host that did not serve `direct` sessions as it started lists no
/// applications, whatever it serves now, as a macOS host does; it answers an apps request as a
/// status one.
#[test]
fn a_host_that_did_not_start_serving_direct_sessions_lists_no_applications() {
    assert!(!lists_apps(false));
}

/// An RDXI packet of `kind` with `body`, under a lease the fakes do not check.
fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = b"RDXI\x01".to_vec();
    bytes.push(kind);
    bytes.extend_from_slice(&1u64.to_be_bytes());
    bytes.extend_from_slice(&1u64.to_be_bytes());
    bytes.extend_from_slice(&1u64.to_be_bytes());
    bytes.extend_from_slice(body);
    bytes
}

fn moved() -> Vec<u8> {
    packet(4, &[0, 10, 0, 10])
}

fn pressed() -> Vec<u8> {
    packet(5, &[0, 1, 0, 10, 0, 10])
}

fn released() -> Vec<u8> {
    packet(5, &[0, 0, 0, 10, 0, 10])
}

fn wheeled() -> Vec<u8> {
    packet(7, &[0, 10, 0, 10, 0, 0, 0, 1])
}

/// The A key, down.
fn typed() -> Vec<u8> {
    packet(6, &[0, 4, 1])
}

fn size(width: u32, height: u32) -> Size {
    Size { width, height }
}

/// When the display changed in these tests, on the host clock.
const CHANGED_US: i64 = 1_000;

/// Unit 3 review: after the display changed, the viewer's positions are of the old picture,
/// so moves, presses and wheel steps wait for a key frame of the new size; releases and keys
/// still pass, so nothing stays held.
#[test]
fn positional_input_waits_for_a_key_frame_of_the_new_size() {
    let mut gate = PositionalGate::open();
    assert!([moved(), pressed(), wheeled()]
        .iter()
        .all(|packet| gate.passes(packet)));
    gate.close(size(1920, 1080), CHANGED_US);
    for packet in [moved(), pressed(), wheeled()] {
        assert!(!gate.passes(&packet));
    }
    assert!(gate.passes(&released()));
    assert!(gate.passes(&typed()));
    // A delta frame, and a key frame of another size, open nothing.
    gate.accepted(false, size(1920, 1080), CHANGED_US);
    gate.accepted(true, size(1280, 720), CHANGED_US);
    assert!(!gate.passes(&moved()));
    // The encoder was given another size since the change: its key frame is the one.
    gate.aim(size(1280, 720));
    gate.accepted(true, size(1920, 1080), CHANGED_US);
    assert!(!gate.passes(&moved()));
    gate.accepted(true, size(1280, 720), CHANGED_US);
    assert!(gate.passes(&moved()));
    // An open gate is not closed by a size the encoder is given.
    gate.aim(size(640, 360));
    assert!(gate.passes(&pressed()));
}

/// Unit 6 review: a key frame the encoder makes of its newest texture can still show the
/// old picture, at the new size. Only one captured since the change opens the gate, and a
/// delta frame of the new picture asks for such a key frame, so a still screen opens it too.
#[test]
fn a_key_frame_of_the_old_picture_opens_nothing() {
    let mut gate = PositionalGate::open();
    gate.close(size(1280, 720), CHANGED_US);
    assert!(!gate.accepted(true, size(1280, 720), CHANGED_US - 1));
    assert!(!gate.passes(&moved()), "a refresh of the old picture");
    assert!(!gate.wants_key());
    assert!(gate.accepted(false, size(1280, 720), CHANGED_US));
    assert!(gate.wants_key(), "the new picture came as a delta frame");
    gate.key_asked();
    assert!(!gate.wants_key());
    assert!(!gate.passes(&moved()));
    assert!(!gate.accepted(true, size(1280, 720), CHANGED_US + 1));
    assert!(gate.passes(&moved()));
}

/// What the fake worker was asked, and what it applied, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Asked {
    Revoke,
    /// A packet the worker applied.
    Applied(Vec<u8>),
    Grant,
}

type Meanwhile = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// A worker that applies a packet as `PublicInputWorker` does: only while the lease it was
/// handed on under has not ended.
#[derive(Default)]
struct FakeWorker {
    asked: Mutex<Vec<Asked>>,
    grant: Mutex<Option<Grant>>,
    refuses_revoke: AtomicBool,
    /// Runs as the worker is asked for its grant: what may happen meanwhile.
    meanwhile: Meanwhile,
    /// Runs as the worker takes a packet, before it applies it: what may happen meanwhile.
    before_apply: Meanwhile,
}

impl FakeWorker {
    fn asked(&self) -> Vec<Asked> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }

    /// The next grant it makes is of `epoch`.
    fn will_grant(&self, epoch: u64) {
        *self.grant.lock().unwrap() = Some(grant(epoch));
    }
}

impl LeasedWorker for FakeWorker {
    fn enqueue_under(&self, packet: &[u8], lease: &Lease) -> std::result::Result<(), DesktopError> {
        if let Some(meanwhile) = self.before_apply.lock().unwrap().take() {
            meanwhile();
        }
        if !lease.has_ended() {
            self.asked
                .lock()
                .unwrap()
                .push(Asked::Applied(packet.to_vec()));
        }
        Ok(())
    }

    fn take_grant(&self) -> std::result::Result<Option<Grant>, DesktopError> {
        self.asked.lock().unwrap().push(Asked::Grant);
        if let Some(meanwhile) = self.meanwhile.lock().unwrap().take() {
            meanwhile();
        }
        Ok(self.grant.lock().unwrap().take())
    }

    fn revoke_lease(&self) -> std::result::Result<(), DesktopError> {
        self.asked.lock().unwrap().push(Asked::Revoke);
        if self.refuses_revoke.load(Ordering::Acquire) {
            return Err(DesktopError::WorkerStopped);
        }
        Ok(())
    }
}

/// A sink that takes every action, for a controller that only grants.
struct Granting;

impl rdx_input::InputSink for Granting {
    type Error = ();

    fn emit(&mut self, _action: Action) -> std::result::Result<(), ()> {
        Ok(())
    }
}

/// The first grant of a controller at `epoch`, as an input worker's controller makes it.
fn grant(epoch: u64) -> Grant {
    let epoch = SessionEpoch::new(epoch).unwrap();
    rdx_input::Controller::new(epoch, Granting)
        .tick(Duration::ZERO)
        .unwrap()
        .unwrap()
}

fn input() -> Arc<Input> {
    Arc::new(Input::new(&Arc::new(Bell::default())))
}

/// §4.7 and unit 5 review: input waits for an attempt that validated, and goes to the worker
/// only while one runs; then the grant the worker makes waits for the loop.
#[test]
fn input_goes_to_the_desktop_only_while_an_attempt_runs() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    input.queue.push(&typed(), false);
    worker.will_grant(7);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(
        worker.asked(),
        [],
        "nothing reaches the worker before an attempt"
    );
    input.is_live.store(true, Ordering::Release);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Granted);
    assert_eq!(worker.asked(), [Asked::Applied(typed()), Asked::Grant]);
    assert_eq!(input.take_grant(), Some(grant(7).encode()));
    assert_eq!(input.take_grant(), None, "a grant goes out once");
}

/// Unit 5 review: at every attempt's end what waits is dropped, the grant made under it is
/// never sent, and the lease is revoked before the worker is handed anything more.
#[test]
fn an_attempts_end_revokes_the_lease_before_anything_more_is_applied() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    input.is_live.store(true, Ordering::Release);
    worker.will_grant(1);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Granted);
    worker.asked();
    input.queue.push(&moved(), false);
    input.end_attempt();
    assert_eq!(input.take_grant(), None, "the grant of the ended attempt");
    assert!(input.queue.is_empty(), "what the ended attempt left");
    // The next attempt's input waits behind the revoke.
    input.is_live.store(true, Ordering::Release);
    input.queue.push(&typed(), false);
    worker.will_grant(2);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Granted);
    assert_eq!(
        worker.asked(),
        [Asked::Revoke, Asked::Applied(typed()), Asked::Grant]
    );
    assert_eq!(input.take_grant(), Some(grant(2).encode()));
    // One revoke per end: the next turn revokes nothing.
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(worker.asked(), [Asked::Grant]);
}

/// A lease exists only once a grant was kept for the loop: an attempt that never granted
/// counts no revocation, and one that did counts its end once, under the cause it ended with.
#[test]
fn a_revocation_is_counted_once_only_while_a_grant_was_sent() {
    let input = input();
    input.end_lease(LeaseCause::AttemptEnded);
    assert_eq!(input.lease_totals(), LeaseTotals::default());

    input.has_grant.store(true, Ordering::Release);
    input.end_lease(LeaseCause::IdentityChanged);
    let totals = input.lease_totals();
    assert_eq!(totals.revocations, 1);
    assert_eq!(totals.identity_changed, 1);
    assert_eq!(totals.attempt_ended, 0);

    input.has_grant.store(true, Ordering::Release);
    input.end_lease(LeaseCause::DesktopNotReady);
    let totals = input.lease_totals();
    assert_eq!(totals.revocations, 2);
    assert_eq!(totals.desktop_not_ready, 1);
    assert_eq!(
        totals.revocations,
        totals.attempt_ended + totals.identity_changed + totals.desktop_not_ready
    );
}

/// An attempt that ends while the pump asks the worker for a grant leaves that grant unsent:
/// it was made under the lease that ended.
#[test]
fn a_grant_made_as_an_attempt_ends_is_never_sent() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    input.is_live.store(true, Ordering::Release);
    worker.will_grant(3);
    // The attempt ends and the next one validates while the worker answers.
    let ending = Arc::clone(&input);
    *worker.meanwhile.lock().unwrap() = Some(Box::new(move || {
        ending.end_attempt();
        ending.is_live.store(true, Ordering::Release);
    }));
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(input.take_grant(), None);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(worker.asked()[..2], [Asked::Grant, Asked::Revoke]);
}

/// Unit 6 review: an attempt that ends while the pump hands its input on leaves nothing of
/// it to apply. The packet already handed on goes under the lease that ended, and the
/// worker applies none of it.
#[test]
fn input_handed_on_as_its_attempt_ends_is_never_applied() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    input.is_live.store(true, Ordering::Release);
    input.queue.push(&typed(), false);
    input.queue.push(&released(), false);
    let ending = Arc::clone(&input);
    *worker.before_apply.lock().unwrap() = Some(Box::new(move || ending.end_attempt()));
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(
        worker.asked(),
        [Asked::Grant],
        "nothing applied after the end"
    );
    assert!(input.queue.is_empty());
}

/// Unit 3 review: a new display generation closes the gate until a key frame of the new
/// picture, and ends the lease, so nothing pressed on the old picture stays held. The same
/// generation seen again is no change.
#[test]
fn a_new_display_generation_closes_the_gate_and_ends_the_lease() {
    let mut generation = Generation::default();
    assert!(!generation.is_new(0), "the first display the pump sees");
    assert!(!generation.is_new(0));
    assert!(generation.is_new(1));
    let (input, worker) = (input(), FakeWorker::default());
    input.display_changed(Some(size(1280, 720)), CHANGED_US, Some(&worker));
    assert_eq!(worker.asked(), [Asked::Revoke]);
    assert!(!input.gate().passes(&moved()));
    input.gate().accepted(true, size(1280, 720), CHANGED_US - 1);
    assert!(
        !input.gate().passes(&moved()),
        "a key frame of the old picture"
    );
}

/// Unit 3 review: input is bound anew once capture publishes the binding of another
/// duplication, or once the worker failed; while capture publishes none (the lock screen)
/// the worker's own check ends it.
#[test]
fn a_worker_of_another_duplication_or_one_that_failed_is_replaced() {
    assert!(!is_stale(3, false, Some(3)));
    assert!(is_stale(3, false, Some(4)));
    assert!(is_stale(3, true, Some(3)));
    assert!(!is_stale(3, false, None));
    assert!(is_stale(3, true, None));
}

/// A worker that cannot revoke is stopping: it is replaced, and nothing more goes to it.
#[test]
fn a_worker_that_cannot_revoke_is_replaced_before_input_reaches_it() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    worker.refuses_revoke.store(true, Ordering::Release);
    input.end_attempt();
    input.is_live.store(true, Ordering::Release);
    input.queue.push(&typed(), false);
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::WorkerStopped);
    assert_eq!(worker.asked(), [Asked::Revoke]);
    // The lease it held ends with it; the worker that replaces it is not asked to revoke.
    let replacement = FakeWorker::default();
    assert_eq!(input.turn(Some(&replacement), &mut revoked), Turn::Idle);
    assert_eq!(replacement.asked(), [Asked::Applied(typed()), Asked::Grant]);
}

/// Issue 214: a display switch binds input anew, to the new output's duplication, and the
/// viewer gave its epoch up as the switch began. The worker bound anew must grant above every
/// epoch a worker of the session granted, whatever it draws, or the viewer takes none of its
/// grants and input stays paused until the viewer joins again.
#[test]
fn a_worker_bound_anew_grants_above_every_epoch_granted_before() {
    let (input, mut revoked) = (input(), 0);
    input.is_live.store(true, Ordering::Release);
    let mut viewer = rdx_input::viewer::Scheduler::new();
    let is_controlling = |viewer: &rdx_input::viewer::Scheduler| {
        matches!(viewer.lease(), rdx_input::viewer::LeaseState::Held { .. })
    };
    // The session's first worker draws a high epoch, and the viewer controls under it.
    let first = FakeWorker::default();
    let epoch = input.next_epoch(u64::MAX / 2).unwrap().get();
    first.will_grant(epoch);
    assert_eq!(input.turn(Some(&first), &mut revoked), Turn::Granted);
    let granted = rdx_input::viewer::parse_grant(&input.take_grant().unwrap()).unwrap();
    viewer.granted(granted, Duration::ZERO);
    assert!(is_controlling(&viewer));
    // The switch: the viewer lets go of what it holds, giving its epoch up, and the host ends
    // the lease. The revoked worker grants under its next epoch at once, which the switch holds.
    viewer.focus(false, Duration::from_millis(10));
    input.end_lease(LeaseCause::IdentityChanged);
    first.will_grant(epoch + 1);
    assert_eq!(input.turn(Some(&first), &mut revoked), Turn::Granted);
    // Capture shows the new output, and the worker bound to it draws low.
    let second = FakeWorker::default();
    second.will_grant(input.next_epoch(1).unwrap().get());
    assert_eq!(input.turn(Some(&second), &mut revoked), Turn::Granted);
    // The switch is over: the viewer shows the new output and takes the grant the loop sends.
    viewer.focus(true, Duration::from_millis(20));
    let granted = rdx_input::viewer::parse_grant(&input.take_grant().unwrap()).unwrap();
    viewer.granted(granted, Duration::from_millis(20));
    assert!(
        is_controlling(&viewer),
        "the viewer took no grant of the worker bound anew (epoch {})",
        granted.epoch.get()
    );
}

/// Issue 214: the epoch a worker bound anew starts at is above the highest one granted, not
/// equal to it. An attempt that ends gives the viewer's epoch up, and the revoked worker grants
/// nothing more before it is replaced, so the highest epoch granted is the very one the viewer
/// gave up.
#[test]
fn a_worker_bound_anew_grants_above_the_epoch_the_viewer_gave_up() {
    let (input, mut revoked) = (input(), 0);
    input.is_live.store(true, Ordering::Release);
    let mut viewer = rdx_input::viewer::Scheduler::new();
    let first = FakeWorker::default();
    first.will_grant(input.next_epoch(u64::MAX / 2).unwrap().get());
    assert_eq!(input.turn(Some(&first), &mut revoked), Turn::Granted);
    let granted = rdx_input::viewer::parse_grant(&input.take_grant().unwrap()).unwrap();
    viewer.granted(granted, Duration::ZERO);
    // The attempt ends on both sides; the pump revokes the lease and asks for no grant.
    input.end_attempt();
    viewer.revoked();
    assert_eq!(input.turn(Some(&first), &mut revoked), Turn::Idle);
    assert_eq!(first.asked(), [Asked::Grant, Asked::Revoke]);
    // A worker bound anew, drawing low, grants to the next attempt.
    let second = FakeWorker::default();
    second.will_grant(input.next_epoch(1).unwrap().get());
    input.is_live.store(true, Ordering::Release);
    assert_eq!(input.turn(Some(&second), &mut revoked), Turn::Granted);
    let granted = rdx_input::viewer::parse_grant(&input.take_grant().unwrap()).unwrap();
    viewer.granted(granted, Duration::from_millis(10));
    assert!(
        matches!(viewer.lease(), rdx_input::viewer::LeaseState::Held { .. }),
        "the viewer took no grant of the worker bound anew (epoch {})",
        granted.epoch.get()
    );
}

/// The lock screen and a duplication being recreated have no desktop to bind input to: what
/// arrives meanwhile is dropped, and the session goes on.
#[test]
fn input_without_a_desktop_is_dropped() {
    let (input, mut revoked) = (input(), 0);
    input.is_live.store(true, Ordering::Release);
    input.queue.push(&typed(), false);
    assert_eq!(input.turn(None::<&FakeWorker>, &mut revoked), Turn::Idle);
    assert!(input.queue.is_empty());
}

/// Unit 3 review: positions of the old picture never reach the desktop through the pump.
#[test]
fn the_pump_holds_positions_back_while_the_gate_is_closed() {
    let (input, worker, mut revoked) = (input(), FakeWorker::default(), 0);
    input.is_live.store(true, Ordering::Release);
    input.gate().close(size(1280, 720), CHANGED_US);
    for packet in [moved(), released(), typed()] {
        input.queue.push(&packet, false);
    }
    assert_eq!(input.turn(Some(&worker), &mut revoked), Turn::Idle);
    assert_eq!(
        worker.asked(),
        [
            Asked::Applied(released()),
            Asked::Applied(typed()),
            Asked::Grant
        ]
    );
}

/// Unit 4 review: the encoder is always given an explicit output size, also at native, by the
/// rules a Mac captures by; the viewer's box in force fits the display into it.
#[test]
fn the_encoder_is_given_an_explicit_size_also_at_native() {
    let mut sizing = Sizing::default();
    let native = size(2560, 1440);
    assert_eq!(sizing.target(native), Some(native));
    sizing.in_force = Some(Viewport::Pixels {
        width: 1280,
        height: 1080,
    });
    assert_eq!(sizing.target(native), Some(size(1280, 720)));
    // A display above the session's limit is held within it, never encoded at 0 x 0.
    sizing.in_force = Some(Viewport::Native);
    let held = sizing.target(size(7680, 4320)).unwrap();
    assert!(held.width < 7680 && held.width > 0 && held.height > 0);
}

/// A session on the software encoder encodes within a square of its longest edge whatever the
/// viewer's box, native included, keeps a smaller box as it is, and reports what it encodes: the
/// fit is held too, so the quality controls scale down from what is encoded.
#[test]
fn a_session_on_the_software_encoder_is_held_within_its_longest_edge_and_says_so() {
    let mut sizing = Sizing {
        quality: true,
        long_edge_ceiling: Some(1920),
        ..Sizing::default()
    };
    let native = size(2560, 1440);
    assert_eq!(sizing.target(native), Some(size(1920, 1080)));
    assert_eq!(sizing.target(size(1440, 2560)), Some(size(1080, 1920)));
    assert_eq!(
        sizing.target(size(1920, 1200)),
        Some(size(1920, 1200)),
        "a display within the ceiling"
    );
    sizing.in_force = Some(Viewport::Pixels {
        width: 1280,
        height: 1080,
    });
    assert_eq!(sizing.target(native), Some(size(1280, 720)));
    sizing.in_force = Some(Viewport::Pixels {
        width: 3000,
        height: 2000,
    });
    assert_eq!(sizing.target(native), Some(size(1920, 1080)));
    assert!(sizing.note_display(native));
    let report = sizing.report.take().unwrap();
    assert_eq!(
        (report.native_width, report.fit_width, report.width),
        (2560, 1920, 1920)
    );
}

/// §4.5: a session that settled `quality` reports, for a new display, what is encoded at the
/// box in force; one that did not reports nothing.
#[test]
fn a_new_display_reports_what_is_encoded_only_with_quality() {
    let mut plain = Sizing::default();
    assert!(!plain.note_display(size(1920, 1080)));
    assert!(plain.report.is_none());
    let mut sizing = Sizing {
        quality: true,
        ..Sizing::default()
    };
    assert!(sizing.note_display(size(1920, 1080)));
    let report = sizing.report.take().unwrap();
    assert_eq!(
        (report.native_width, report.fit_width, report.width),
        (1920, 1920, 1920)
    );
    assert!(!sizing.note_display(size(1920, 1080)), "the same display");
}

/// §4.5: capture's sampling rate follows the output's refresh, so a session that settled
/// `quality` reports again when it changes, also on a display of the same size; the controller
/// bounds its frame-rate rungs by it.
#[test]
fn a_new_sampling_rate_reports_again_only_with_quality() {
    let mut plain = Sizing::default();
    plain.note_display(size(1920, 1080));
    assert!(!plain.note_rate(144));
    let mut sizing = Sizing {
        quality: true,
        ..Sizing::default()
    };
    assert!(sizing.note_display(size(1920, 1080)));
    sizing.report = None;
    assert!(sizing.note_rate(144));
    assert!(sizing.report.take().is_some());
    assert!(!sizing.note_rate(144), "the same rate");
    assert!(sizing.note_rate(60));
}

/// What the feed asked of the encoder: whether it was to run.
#[derive(Default)]
struct Encoding(Mutex<Vec<bool>>);

impl Encoding {
    fn ran(&self) -> Vec<bool> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl crate::direct_media::Encoder for Encoding {
    fn kick(&self) {}
    fn set_running(&self, running: bool) {
        self.0.lock().unwrap().push(running);
    }
    fn set_codec(&self, codec: rdx_direct_media::VideoCodec) -> bool {
        codec == rdx_direct_media::VideoCodec::H264
    }
    fn refresh(&self, _force_key: bool) -> bool {
        false
    }
    fn set_rate(&self, _bitrate_bps: u32, _expected_fps: u32, _max_qp: u8) {}
    fn set_max_fps(&self, _max_fps: u32) {}
    fn inject_stall(&self) {}
}

/// An unrotated 1920 x 1080 output, the session's display `id` once listed, at `x`.
fn output(id: u8, x: i32, is_main: bool) -> PlatformDisplay {
    PlatformDisplay {
        key: DisplayKey::new(&[id]),
        is_main,
        is_built_in: false,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: 1920,
        pixel_height: 1080,
        scale_percent: 100,
        x,
        y: 0,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        rotation: 0,
    }
}

/// The PC's outputs as the pump reads them, and a capture worker that shows what it is asked
/// once its first frame comes.
struct Desk {
    outputs: Mutex<Vec<PlatformDisplay>>,
    shows: Mutex<DisplayKey>,
    revision: AtomicU64,
    /// Every output capture was asked to show, until the test takes them.
    asked: Mutex<Vec<DisplayKey>>,
    /// The output of the newest request, and how that request stands.
    requested: Mutex<Option<DisplayKey>>,
    newest: Mutex<(u64, Repoint)>,
    /// Runs as capture is asked to show a display, before it looks the display up.
    on_show: Mutex<Option<ShowCheck>>,
}

type ShowCheck = Box<dyn Fn(&DisplayKey) + Send>;

impl Desk {
    fn new(outputs: Vec<PlatformDisplay>) -> Arc<Self> {
        let shows = outputs[0].key.clone();
        Arc::new(Self {
            outputs: Mutex::new(outputs),
            shows: Mutex::new(shows),
            revision: AtomicU64::new(0),
            asked: Mutex::default(),
            requested: Mutex::default(),
            on_show: Mutex::default(),
            newest: Mutex::new((0, Repoint::Pending)),
        })
    }

    fn asked(&self) -> Vec<DisplayKey> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }

    /// The duplication of the output asked for delivered its first frame and its binding.
    fn first_frame(&self) {
        let requested = self.requested.lock().unwrap().clone().unwrap();
        *self.shows.lock().unwrap() = requested;
        self.newest.lock().unwrap().1 = Repoint::Shown;
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    /// Output `id` was unplugged: duplication of it is lost, which capture reports.
    fn unplug(&self, id: u8) {
        let key = DisplayKey::new(&[id]);
        self.outputs
            .lock()
            .unwrap()
            .retain(|output| output.key != key);
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
}

impl displays::OutputCapture for Arc<Desk> {
    fn read(&self) -> Option<Displays> {
        Some(Displays {
            displays: self.outputs.lock().unwrap().clone(),
            capturing: Some(self.shows.lock().unwrap().clone()),
        })
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn can_capture(&self) -> bool {
        true
    }

    fn show(&self, display: &DisplayKey) -> Option<u64> {
        if let Some(check) = &*self.on_show.lock().unwrap() {
            check(display);
        }
        let outputs = self.outputs.lock().unwrap();
        outputs.iter().find(|output| output.key == *display)?;
        self.asked.lock().unwrap().push(display.clone());
        *self.requested.lock().unwrap() = Some(display.clone());
        let mut newest = self.newest.lock().unwrap();
        *newest = (newest.0 + 1, Repoint::Pending);
        Some(newest.0)
    }

    fn shown(&self, serial: u64) -> Repoint {
        match *self.newest.lock().unwrap() {
            (newest, repoint) if newest == serial => repoint,
            _ => Repoint::Failed,
        }
    }
}

/// A session that settled `displays` and `input`, with the real switch machine on its loop,
/// the real input of the pump over a worker that holds a key, and an encoder the feed runs.
struct Switching {
    desk: Arc<Desk>,
    displays: WindowsDisplays<Arc<Desk>>,
    watch: OutputWatch,
    machine: DisplaySwitch,
    input: Arc<Input>,
    worker: FakeWorker,
    revoked: u64,
    encoding: Arc<Encoding>,
    now: Duration,
    serial: u16,
}

impl Switching {
    /// The session shows the first of `outputs`, the primary; its attempt runs.
    fn new(outputs: Vec<PlatformDisplay>) -> Self {
        let desk = Desk::new(outputs);
        let direct = Arc::new(DirectCapture::default());
        let encoding = Arc::new(Encoding::default());
        direct.install(encoding.clone());
        direct.set_running(true);
        let input = input();
        input.is_live.store(true, Ordering::Release);
        let displays = WindowsDisplays::new(
            Arc::clone(&desk),
            direct,
            Some(Arc::clone(&input)),
            Arc::new(Bell::default()),
        );
        let mut session = Self {
            desk,
            displays,
            watch: OutputWatch::default(),
            machine: DisplaySwitch::new(),
            input,
            worker: FakeWorker::default(),
            revoked: 0,
            encoding,
            now: Duration::ZERO,
            serial: 0,
        };
        session.pump();
        session.serve();
        session.encoding.ran();
        session.worker.asked();
        session
    }

    /// The pump's turn: the request handed on is looked at, input (whose lease is revoked
    /// first), then the outputs.
    fn pump(&mut self) {
        let looked = self.watch.look(&self.displays);
        self.input.turn(Some(&self.worker), &mut self.revoked);
        self.watch
            .turn(&self.displays, looked, self.revoked, Instant::now());
    }

    /// The loop's turn on its switch machine.
    fn serve(&mut self) {
        let layout = &mut || 1;
        self.machine.turn(self.now, &self.displays, layout).unwrap();
    }

    /// The viewer picks display `id`, once the switch spacing allows another.
    fn select(&mut self, id: u8) {
        self.now += rdx_input::displays::SWITCH_INTERVAL;
        self.serial += 1;
        self.machine.select(rdx_input::displays::Select {
            display: id,
            serial: self.serial,
        });
        self.serve();
    }
}

/// The display-switch design, section 5, "Windows", steps 1 to 4: the feed closes, and capture
/// is pointed at the new output only once the lease the switch ended was revoked, so every
/// key and button is released on the output shown before its duplication ends. The first
/// frame of the new output opens the feed with the input still held.
#[test]
fn a_switch_releases_on_the_output_shown_before_capture_moves_and_shows_the_next() {
    let mut session = Switching::new(vec![output(1, 0, true), output(2, -1920, false)]);
    session.select(2);
    assert_eq!(session.encoding.ran(), [false], "the feed closed");
    assert!(session.machine.is_input_held());
    // A pump that has not revoked the ended lease hands capture nothing.
    session
        .watch
        .turn(&session.displays, None, session.revoked, Instant::now());
    assert_eq!(session.desk.asked(), []);
    session.pump();
    assert_eq!(session.worker.asked()[0], Asked::Revoke);
    assert_eq!(session.desk.asked(), [DisplayKey::new(&[2])]);
    session.serve();
    assert!(session.machine.is_switching(), "no frame of the output yet");
    assert!(session.encoding.ran().is_empty());
    session.desk.first_frame();
    session.pump();
    session.serve();
    assert!(!session.machine.is_switching());
    assert_eq!(
        session.encoding.ran(),
        [true],
        "the feed opened on the new output"
    );
    assert!(session.machine.is_input_held(), "until DISPLAY_READY");
}

/// Section 5, "A display that changes under the session": the shown output unplugged is
/// noticed through capture's own change, and the session falls back to the primary.
#[test]
fn an_unplugged_output_falls_back_to_the_primary() {
    let mut session = Switching::new(vec![output(1, 0, true), output(2, -1920, false)]);
    session.select(2);
    session.pump();
    session.desk.first_frame();
    session.pump();
    session.serve();
    session.desk.asked();
    session.desk.unplug(2);
    session.pump();
    session.serve();
    assert!(session.machine.is_switching());
    session.pump();
    assert_eq!(session.desk.asked(), [DisplayKey::new(&[1])]);
}

/// A switch the machine gave up on (its 1.5 s bound) may still show late: that must not be
/// taken as the first frame of the switch that replaced it, nor may a request for an output
/// the newest reading does not list reach capture.
#[test]
fn a_late_frame_of_an_abandoned_switch_never_shows_the_next_one() {
    let mut session = Switching::new(vec![
        output(1, 0, true),
        output(2, -1920, false),
        output(3, 1920, false),
    ]);
    session.select(2);
    session.pump();
    assert_eq!(session.desk.asked(), [DisplayKey::new(&[2])]);
    session.now += rdx_host::display_switch::SAMPLE_WAIT;
    session.serve();
    assert!(
        session.machine.is_switching(),
        "back to the display it left"
    );
    session.desk.first_frame();
    session.pump();
    session.serve();
    assert!(
        session.machine.is_switching(),
        "the late frame of output 2 is not output 1's"
    );
    assert_eq!(session.desk.asked(), [DisplayKey::new(&[1])]);
    assert_eq!(session.displays.repoint_state(), Repoint::Pending);
}

/// A request for an output that is gone by the time the pump hands it on fails at once, and
/// the machine returns to the display it left instead of waiting out its bound.
#[test]
fn a_request_for_an_output_the_reading_no_longer_holds_fails_at_once() {
    let mut session = Switching::new(vec![output(1, 0, true), output(2, -1920, false)]);
    session.select(2);
    session.desk.outputs.lock().unwrap().pop();
    session.pump();
    assert_eq!(session.desk.asked(), []);
    assert_eq!(session.displays.repoint_state(), Repoint::Failed);
}

/// Section 5, "Windows", step 3, against a loop that ends the lease and asks for another
/// display at any moment of the pump's turn: capture is never handed a request whose lease
/// the pump has not revoked yet. Every request names a display of its own, and the lease
/// count its switch ended is noted before the request is made.
#[test]
fn capture_is_never_handed_a_request_before_the_lease_its_switch_ended_is_revoked() {
    const REQUESTS: u32 = 200_000;
    let session = Switching::new(vec![output(1, 0, true)]);
    let (desk, displays, input, worker) = (
        &session.desk,
        &session.displays,
        &session.input,
        &session.worker,
    );
    let mut watch = OutputWatch::default();
    let mut revoked = session.revoked;
    let required = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let pump_revoked = Arc::new(AtomicU64::new(revoked));
    let is_done = AtomicBool::new(false);
    *desk.on_show.lock().unwrap() = Some(Box::new({
        let (required, pump_revoked) = (Arc::clone(&required), Arc::clone(&pump_revoked));
        move |display: &DisplayKey| {
            let ended = required.lock().unwrap()[display];
            let revoked = pump_revoked.load(Ordering::Acquire);
            assert!(
                revoked >= ended,
                "capture was handed a request with lease {ended} unrevoked ({revoked})"
            );
        }
    }));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for request in 0..REQUESTS {
                input.end_lease(LeaseCause::IdentityChanged);
                let display = DisplayKey::new(&request.to_le_bytes());
                required
                    .lock()
                    .unwrap()
                    .insert(display.clone(), input.fence.ends());
                displays.repoint(&display);
            }
            is_done.store(true, Ordering::Release);
        });
        while !is_done.load(Ordering::Acquire) {
            input.turn(Some(worker), &mut revoked);
            pump_revoked.store(revoked, Ordering::Release);
            watch.turn(displays, None, revoked, Instant::now());
            worker.asked();
        }
    });
}
