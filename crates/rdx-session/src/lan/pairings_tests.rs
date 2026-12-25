use super::*;
use crate::{
    lan::{read_saved_hosts, PairingCode, SavedHostEntry},
    peer_name::{Report, Sharing},
    HostInstance,
};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::{sync::Arc, time::Duration};

struct Root(
    PathBuf,
    /// What is removed when the test ends: the root, or the directory made to hold it.
    #[cfg(unix)]
    PathBuf,
    #[cfg(windows)]
    #[allow(dead_code, reason = "Dropping it removes the protected test store.")]
    store::ProtectedTestRoot,
);
impl Root {
    #[cfg(unix)]
    fn new() -> Self {
        let suffix = u128::from_ne_bytes(crate::lan::random().unwrap());
        let path = store::test_root().join(format!("rdx-lan-pairings-{suffix:x}"));
        private_directory(&path);
        Self(path.clone(), path)
    }
    /// The Windows store requires protected parent folders, which the guard owns and removes.
    #[cfg(windows)]
    fn new() -> Self {
        let guard = store::ProtectedTestRoot::new();
        Self(guard.root(), guard)
    }

    /// A root laid out as the installed store is: a directory called LAN inside one of the
    /// test's own, so that the names a host keeps beside its store land nowhere shared. The
    /// store takes a directory that everybody may write to only as the direct parent of its
    /// root, which the shared scratch directory then is not. This one goes where the store's
    /// own creation test puts its directories: in the scratch directory a run names, else
    /// in the account's home, every parent of which the installed store already relies on.
    #[cfg(unix)]
    fn with_a_place_beside_it() -> Self {
        let suffix = u128::from_ne_bytes(crate::lan::random().unwrap());
        let private = std::env::var_os("RDX_LAN_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| rdx_control::account_home().unwrap());
        let own = private.join(format!("rdx-lan-pairings-{suffix:x}"));
        private_directory(&own);
        private_directory(&own.join("LAN"));
        Self(own.join("LAN"), own)
    }
    /// A Windows test root is always laid out as the installed store is.
    #[cfg(windows)]
    fn with_a_place_beside_it() -> Self {
        Self::new()
    }
}
#[cfg(unix)]
fn private_directory(path: &Path) {
    std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}
#[cfg(unix)]
impl Drop for Root {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.1).unwrap();
    }
}

const CHANNEL: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(15)
}

fn code() -> PairingCode {
    PairingCode::parse(b"ABCD2345").unwrap()
}

struct Paired {
    host_root: Root,
    helper_root: Root,
    host_key: [u8; 44],
    helper_key: [u8; 44],
    route: SocketAddr,
}

/// Pairs a host and a viewer through real local TLS, then closes both owners.
async fn paired() -> Paired {
    let host_root = Root::with_a_place_beside_it();
    let helper_root = Root::new();
    let (host_key, helper_key, route) = pair(&host_root.0, &helper_root.0).await;
    Paired {
        host_root,
        helper_root,
        host_key,
        helper_key,
        route,
    }
}

async fn open_host(root: &Path) -> ExperimentalLanHost {
    crate::lan::tests::retry_busy(|| ExperimentalLanHost::open(root.into(), CHANNEL, deadline()))
        .await
        .unwrap()
}

async fn open_helper(root: &Path) -> ExperimentalLanHelper {
    crate::lan::tests::retry_busy(|| ExperimentalLanHelper::open(root.into(), CHANNEL, deadline()))
        .await
        .unwrap()
}

/// Pairs the viewer whose store is at `helper_root` with the host whose store is at
/// `host_root`, through real local TLS, then closes both owners. Gives back the host's key,
/// the viewer's key and the address the host was paired at. One root for both is a computer
/// whose viewer pairs with its own host: an account's host and viewer share the store.
async fn pair(host_root: &Path, helper_root: &Path) -> ([u8; 44], [u8; 44], SocketAddr) {
    let host = Arc::new(open_host(host_root).await);
    let helper = open_helper(helper_root).await;
    host.open_invitation(code()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let serving = Arc::clone(&host);
    let server = tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = serving.ingress(socket, &instance, deadline()).await;
        }
    });
    helper.pair(route, code(), deadline()).await.unwrap();
    server.abort();
    let _ = server.await;
    (*host.public_key(), *helper.public_key(), route)
}

#[test]
fn missing_store_lists_nothing_and_creates_nothing() {
    let root = Root::new();
    let absent = root.0.join("LAN");
    assert!(pairings_at(&absent, CHANNEL).unwrap().is_empty());
    assert_eq!(read_saved_hosts(&absent, CHANNEL), Ok(Vec::new()));
    assert!(!absent.exists());
}

#[test]
fn device_ids_are_short_stable_and_distinct() {
    let first = device_id(&[1; 44]);
    assert_eq!(first.len(), ID_LENGTH);
    assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(first, device_id(&[1; 44]));
    assert_ne!(first, device_id(&[2; 44]));
}

#[tokio::test]
async fn lists_both_roles_and_forgets_only_when_the_owner_is_stopped() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;

    let viewers = pairings_at(&p.host_root.0, CHANNEL).unwrap();
    assert_eq!(viewers.len(), 1);
    assert_eq!(viewers[0].role(), PairingRole::Host);
    assert_eq!(viewers[0].status(), PairingStatus::Paired);
    assert_eq!(viewers[0].id(), device_id(&p.helper_key));
    assert_eq!(viewers[0].route(), None);
    let hosts = pairings_at(&p.helper_root.0, CHANNEL).unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].role(), PairingRole::Viewer);
    assert_eq!(hosts[0].status(), PairingStatus::Paired);
    assert_eq!(hosts[0].id(), device_id(&p.host_key));
    assert_eq!(hosts[0].route(), Some(p.route));

    // A running host owns its records: listing still works, revocation reports it is in use.
    let running = open_host(&p.host_root.0).await;
    assert_eq!(pairings_at(&p.host_root.0, CHANNEL).unwrap(), viewers);
    assert_eq!(
        forget_at(
            p.host_root.0.clone(),
            CHANNEL,
            &viewers[0],
            Instant::now() + Duration::from_millis(300),
        )
        .await,
        Err(ForgetError::InUse)
    );
    drop(running);

    assert_eq!(
        forget_at(p.host_root.0.clone(), CHANNEL, &viewers[0], deadline()).await,
        Ok(1)
    );
    let forgotten = pairings_at(&p.host_root.0, CHANNEL).unwrap();
    assert_eq!(forgotten[0].status(), PairingStatus::Forgotten);
    assert_eq!(forgotten[0].id(), viewers[0].id());
    // A stale listing cannot revoke a newer generation.
    assert_eq!(
        forget_at(
            p.host_root.0.clone(),
            CHANNEL,
            &LocalPairing {
                status: PairingStatus::Paired,
                ..viewers[0].clone()
            },
            deadline(),
        )
        .await,
        Err(ForgetError::Changed)
    );

    let restarted = open_host(&p.host_root.0).await;
    assert_eq!(
        restarted.check_current(&p.helper_key, 0, deadline()).await,
        Err(StoreError::Rejected)
    );
    drop(restarted);

    assert_eq!(
        forget_at(p.helper_root.0.clone(), CHANNEL, &hosts[0], deadline()).await,
        Ok(1)
    );
    assert_eq!(
        pairings_at(&p.helper_root.0, CHANNEL).unwrap()[0].status(),
        PairingStatus::Forgotten
    );
}

/// With no host running, the owner's reset of the daily starts is done in the store itself,
/// under its role lock: a host that runs holds that lock and is the one to ask. A computer that
/// never hosted has nothing to forgive, and no store is made for it.
#[tokio::test]
async fn the_daily_starts_are_reset_in_the_store_only_while_no_host_owns_it() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let root = Root::new();
    let never_hosted = root.0.join("never-hosted");
    assert_eq!(
        reset_starts_at(never_hosted.clone(), CHANNEL, deadline()).await,
        Ok(())
    );
    assert!(!never_hosted.exists());

    let running = open_host(&root.0).await;
    for _ in 0..100 {
        running.budget.charge(deadline()).await.unwrap();
    }
    assert_eq!(
        running.budget.charge(deadline()).await,
        Err(StoreError::Exhausted)
    );
    assert_eq!(
        reset_starts_at(
            root.0.clone(),
            CHANNEL,
            Instant::now() + Duration::from_millis(300)
        )
        .await,
        Err(ForgetError::InUse)
    );
    drop(running);

    assert_eq!(
        reset_starts_at(root.0.clone(), CHANNEL, deadline()).await,
        Ok(())
    );
    let restarted = open_host(&root.0).await;
    assert_eq!(restarted.budget.charge(deadline()).await, Ok(()));
}

/// An account's host and viewer share the store, and with it the one identity. A pairing
/// between the two is one this computer has with itself, and it has the store's own key in
/// both roles. A pairing with a computer that has a store of its own never has it, although
/// it was saved at an address of this computer too: every pairing here is made over loopback.
#[tokio::test]
async fn a_pairing_this_computer_has_with_itself_has_the_stores_own_key() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let root = Root::with_a_place_beside_it();
    let (host_key, helper_key, route) = pair(&root.0, &root.0).await;
    assert_eq!(host_key, helper_key);
    let own = pairings_at(&root.0, CHANNEL).unwrap();
    let roles: Vec<PairingRole> = own.iter().map(LocalPairing::role).collect();
    assert_eq!(roles, [PairingRole::Host, PairingRole::Viewer]);
    assert!(own.iter().all(LocalPairing::has_own_key));

    // The viewer's owner names the saved host by the handle the listing gives.
    let helper = open_helper(&root.0).await;
    let saved = helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(own[1].handle(), Some(saved[0].handle().bytes()));
    assert_eq!(own[0].handle(), None);
    drop(helper);

    let other = paired().await;
    assert_eq!(other.route.ip(), route.ip());
    let roots = [&other.host_root.0, &other.helper_root.0];
    let elsewhere = roots.map(|root| pairings_at(root, CHANNEL).unwrap());
    let elsewhere = elsewhere.concat();
    assert_eq!(elsewhere.len(), 2);
    assert!(!elsewhere.iter().any(LocalPairing::has_own_key));
}

/// Answers authenticated status requests the way a running host does, without capture.
fn serve_status(
    host: Arc<ExperimentalLanHost>,
    listener: tokio::net::TcpListener,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let host = host.clone();
            let instance = instance.clone();
            tokio::spawn(async move {
                if let Ok(crate::lan::LanIngress::AuthenticatedIntent(
                    crate::AuthenticatedIntent::Status(request),
                )) = host.ingress(socket, &instance, deadline()).await
                {
                    let status = crate::HostStatus {
                        availability: Default::default(),
                        listener: "listening".into(),
                        screen_capture: "unverified".into(),
                        accessibility: "unverified".into(),
                        desktop: "unverified".into(),
                        occupancy: "idle".into(),
                    };
                    request.status(status).await.unwrap();
                }
            });
        }
    })
}

#[tokio::test]
async fn saved_host_rejoins_without_a_code_after_both_restart_until_forgotten() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let server = serve_status(host.clone(), listener);

    // No invitation is open, so only the saved approval can authenticate this status request.
    let helper = open_helper(&p.helper_root.0).await;
    let saved = helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].state(), crate::lan::SavedPairingState::Approved);
    assert_eq!(saved[0].peer_key(), p.host_key.as_slice());
    let observed = helper
        .query_status(saved[0].handle(), route, deadline())
        .await
        .unwrap();
    assert_eq!(observed.target().peer().as_bytes(), p.host_key.as_slice());
    assert_eq!(observed.status().listener, "listening");
    // The verified route replaces the one saved at pairing time.
    assert_eq!(
        pairings_at(&p.helper_root.0, CHANNEL).unwrap()[0].route(),
        Some(route)
    );
    drop(helper);

    let hosts = pairings_at(&p.helper_root.0, CHANNEL).unwrap();
    assert_eq!(
        forget_at(p.helper_root.0.clone(), CHANNEL, &hosts[0], deadline()).await,
        Ok(1)
    );
    let helper = open_helper(&p.helper_root.0).await;
    assert!(helper.saved_pairings(deadline()).await.unwrap().is_empty());
    assert!(helper
        .query_status(saved[0].handle(), route, deadline())
        .await
        .is_err());
    server.abort();
    let _ = server.await;
    drop((helper, host));
}

/// A paired viewer asks its host for a picture of its main display as the pairing, at an
/// address other than the one it paired at, and reads back the very bytes. Unlike a status
/// answer, the picture saves nothing: the pairing is still joined at the address it had.
#[tokio::test]
async fn a_thumbnail_is_asked_as_the_pairing_and_moves_no_address() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    assert_ne!(route, p.route);
    let picture = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];
    let sent = picture.clone();
    let serving = Arc::clone(&host);
    let server = tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let Ok(crate::lan::LanIngress::AuthenticatedIntent(crate::AuthenticatedIntent::Status(
            request,
        ))) = serving.ingress(socket, &instance, deadline()).await
        else {
            panic!("expected a thumbnail request where a status request is")
        };
        request.thumbnail(sent).await.unwrap();
    });

    let helper = open_helper(&p.helper_root.0).await;
    let saved = helper.saved_pairings(deadline()).await.unwrap();
    let answer = helper.query_thumbnail(saved[0].handle(), route, deadline());
    assert_eq!(answer.await, Ok(crate::ThumbnailAnswer::Picture(picture)));
    server.await.unwrap();
    assert_eq!(
        pairings_at(&p.helper_root.0, CHANNEL).unwrap()[0].route(),
        Some(p.route)
    );
    drop((helper, host));
}

/// A saved viewer's join and status check that nothing answers, not even the TCP connection,
/// end as a connection that was never made; one whose connection the host's port took and
/// that the host never answered ends as a handshake that did not finish. Both end at the
/// request's own deadline, whichever of the two it is.
#[tokio::test]
async fn a_request_nothing_answers_is_unconnected_and_one_taken_and_unanswered_is_unfinished() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();
    let soon = || Instant::now() + Duration::from_millis(1500);
    // A listener that never accepts: the system takes the connection into its queue.
    let taking = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = taking.local_addr().unwrap();
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut cases = vec![(taken, crate::Error::HandshakeTimeout)];
    // macOS gives its loopback interface 127.0.0.1 alone and drops what is sent to another
    // address of 127/8 without a word, as a host's firewall drops a SYN. Linux and Windows
    // take all of 127/8 as this computer's and refuse it, and a full listen queue answers with
    // a reset on macOS, so this is the one silent address a test can count on.
    #[cfg(target_os = "macos")]
    cases.push((
        "127.0.0.2:49379".parse().unwrap(),
        crate::Error::ConnectionTimeout,
    ));
    for (route, expected) in cases {
        let joined = helper
            .connect_desktop(handle, route, None, &Sharing::Unavailable, soon())
            .await;
        assert_eq!(joined.err(), Some(expected), "join at {expected:?}");
        let status = helper.query_status(handle, route, soon()).await;
        assert_eq!(status.err(), Some(expected), "status at {expected:?}");
    }
    drop((helper, taking));
}

/// Answers authenticated maintenance requests the way a running host does: with its build,
/// and with a refusal of the update.
fn serve_maintenance(
    host: Arc<ExperimentalLanHost>,
    listener: tokio::net::TcpListener,
) -> tokio::task::JoinHandle<()> {
    use crate::{MaintenanceAsk, UpdateAnswer, UpdateRefusal};
    tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let host = host.clone();
            let instance = instance.clone();
            tokio::spawn(async move {
                if let Ok(crate::lan::LanIngress::AuthenticatedIntent(
                    crate::AuthenticatedIntent::Status(request),
                )) = host.ingress(socket, &instance, deadline()).await
                {
                    let report = crate::maintenance::tests::report();
                    let refusal = UpdateAnswer::Refused(UpdateRefusal::Running);
                    match request.maintenance() {
                        Some(MaintenanceAsk::Build) => request.build(report).await.unwrap(),
                        Some(MaintenanceAsk::Update) => request.update(refusal).await.unwrap(),
                        None => panic!("a status request came in place of maintenance"),
                    }
                }
            });
        }
    })
}

/// A saved viewer asks its host, with no code and over the maintenance ALPN, which build it
/// runs and that it update, proving its pairing as for a status. A host from before the
/// exchange, which has no such ALPN, is read as one that does not answer it. Once the host
/// forgets the viewer it answers it nothing, and the viewer is told so.
#[tokio::test]
async fn a_saved_viewer_asks_its_host_for_maintenance_until_the_host_forgets_it() {
    use crate::{BuildAnswer, Error, UpdateAnswer, UpdateRefusal};
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let server = serve_maintenance(host.clone(), listener);
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();

    let report = crate::maintenance::tests::report();
    let build = helper.query_build(handle, route, deadline()).await;
    assert_eq!(build, Ok(BuildAnswer::Reported(Box::new(report))));
    let update = helper.request_update(handle, route, deadline()).await;
    assert_eq!(update, Ok(UpdateAnswer::Refused(UpdateRefusal::Running)));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let older_route = listener.local_addr().unwrap();
    let keyed = Arc::clone(&host);
    let older = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let channel = crate::lan::tls::Channel::session_host(socket, &keyed.identity).await;
        channel.err()
    });
    let build = helper.query_build(handle, older_route, deadline()).await;
    assert_eq!(build, Ok(BuildAnswer::Unsupported));
    assert_eq!(
        older.await.unwrap(),
        Some(crate::lan::ExchangeError::Transport)
    );

    let viewers = pairings_at(&p.host_root.0, CHANNEL).unwrap();
    let forgetting = host.revoke(&p.helper_key, viewers[0].generation(), deadline());
    forgetting.await.unwrap();
    let build = helper.query_build(handle, route, deadline()).await;
    assert_eq!(build, Err(Error::PairingNotAccepted));
    let update = helper.request_update(handle, route, deadline()).await;
    assert_eq!(update, Err(Error::PairingNotAccepted));
    server.abort();
    let _ = server.await;
    drop((helper, host));
}

/// Accepts the next authenticated desktop request the way a running host does, without
/// capture, keeps what the viewer said of its name as a host does, and gives that back. Its
/// sessions are `direct` ones with no features, the only kind a host runs.
async fn accept_desktop(
    host: Arc<ExperimentalLanHost>,
    listener: tokio::net::TcpListener,
) -> Report {
    let instance: HostInstance = "a".repeat(64).parse().unwrap();
    loop {
        let (socket, _) = listener.accept().await.unwrap();
        if let Ok(crate::lan::LanIngress::AuthenticatedIntent(
            crate::AuthenticatedIntent::Desktop(request),
        )) = host.ingress(socket, &instance, deadline()).await
        {
            let service = crate::DesktopService::with_direct(crate::Features::default());
            let session = request.desktop(&service).await.unwrap();
            let report = session.reported_viewer_name().clone();
            host.record_viewer_name(session.peer_identity(), &report)
                .unwrap();
            return report;
        }
    }
}

#[tokio::test]
async fn a_saved_viewer_joins_and_its_host_learns_its_name_by_the_viewers_choice() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();
    let name = "Synthetic viewer";
    let kept = BTreeMap::from([(device_id(&p.helper_key), name.to_owned())]);
    let none = BTreeMap::new();
    let cases = [
        (Sharing::Unavailable, Report::NotNegotiated, &none),
        (
            Sharing::Share(name.into()),
            Report::Named(name.into()),
            &kept,
        ),
        // What is not a name is never sent, and nobody chose to withhold it: nothing is said
        // either way, so the host keeps the name it has.
        (
            Sharing::Share("not\na name".into()),
            Report::NotNegotiated,
            &kept,
        ),
        (Sharing::Unavailable, Report::NotNegotiated, &kept),
        (Sharing::Withhold, Report::Withheld, &none),
    ];
    for (sharing, expected, expected_kept) in cases {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let accepting = tokio::spawn(accept_desktop(host.clone(), listener));
        let session = helper
            .connect_desktop_with(handle, route, None, &sharing, direct(), deadline())
            .await
            .unwrap();
        assert_eq!(accepting.await.unwrap(), expected, "{sharing:?}");
        // What the host keeps is what `rdx devices` reads beside the viewer's pairing.
        assert_eq!(
            &viewer_names_under(&p.host_root.0),
            expected_kept,
            "{sharing:?}"
        );
        // Whatever is said of the name, the host's platform still arrives.
        assert_eq!(
            session.reported_peer_platform(),
            crate::PeerPlatform::BUILD,
            "{sharing:?}"
        );
    }
    drop((helper, host));
}

/// What a saved viewer asks a host for in these tests: a `direct` session with no features.
fn direct() -> crate::DesktopRequest {
    crate::DesktopRequest {
        transport: crate::Transport::Direct,
        features: crate::Features::default(),
    }
}

/// The helper's own entry point hands the request on: a saved viewer that asks a host for a
/// `direct` session is told that the host offers none. That is no refusal of the pairing,
/// which joins a host that runs one as before.
#[tokio::test]
async fn a_saved_viewer_that_asks_for_a_direct_session_learns_that_its_host_offers_none() {
    use crate::{DesktopService, Error, Transport};
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();
    let sharing = Sharing::Unavailable;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let hosting = Arc::clone(&host);
    let answering = tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let asked = hosting.ingress(socket, &instance, deadline()).await;
        let Ok(crate::lan::LanIngress::AuthenticatedIntent(crate::AuthenticatedIntent::Desktop(
            request,
        ))) = asked
        else {
            panic!("the saved viewer was not let in");
        };
        request.desktop(&DesktopService::unavailable()).await.err()
    });
    let joining = helper.connect_desktop_with(handle, route, None, &sharing, direct(), deadline());
    assert!(matches!(joining.await, Err(Error::DirectUnavailable)));
    assert_eq!(answering.await.unwrap(), Some(Error::DirectUnavailable));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let accepting = tokio::spawn(accept_desktop(host.clone(), listener));
    let joining = helper.connect_desktop_with(handle, route, None, &sharing, direct(), deadline());
    let session = joining.await.expect("the pairing no longer joins");
    assert_eq!(session.transport(), Transport::Direct);
    accepting.await.unwrap();
    drop((session, helper, host));
}

/// How a stand-in that holds the host's own key ends a connection once it has read the
/// viewer's proof, and what the viewer makes of it.
#[derive(Debug, Clone, Copy)]
enum Ending {
    /// It resets the connection.
    Reset,
    /// It begins its own proof and closes inside it.
    InsideItsProof,
    /// It closes the socket and says nothing over TLS. Anybody on the path can end a
    /// connection so, at any moment.
    WithoutSayingSo,
    /// It ends its TLS stream. Only the holder of the session's keys can.
    Cleanly,
}

/// A host that forgot a viewer proves its key, reads the viewer's proof of the pairing and
/// ends its TLS stream with nothing sent. The viewer is told that the host did not accept
/// the pairing, which a person can act on, and not that the connection failed. Only that
/// authenticated end, exactly where the host's proof is due, says so. A host that is gone,
/// a reset, an end inside the host's proof and a connection that somebody merely cut are
/// failed connections: nobody on the path can have a person forget a good pairing. A host
/// that refuses for another reason, here one whose time for the admission has run out,
/// does not end its stream that way either.
#[tokio::test]
async fn only_a_hosts_own_end_of_its_stream_says_that_it_did_not_accept_the_pairing() {
    use crate::Error;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();
    let (viewer, sharing) = (&helper, &Sharing::Unavailable);
    let join = |route: SocketAddr| async move {
        let joining = viewer.connect_desktop(handle, route, None, sharing, deadline());
        joining.await.err()
    };
    let instance: HostInstance = "a".repeat(64).parse().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    drop(listener);
    assert_eq!(join(route).await, Some(Error::Io), "nothing listens");

    for (ending, expected) in [
        (Ending::Reset, Error::Io),
        (Ending::InsideItsProof, Error::Io),
        (Ending::WithoutSayingSo, Error::Io),
        (Ending::Cleanly, Error::PairingNotAccepted),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let keyed = Arc::clone(&host);
        let closing = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let channel = crate::lan::tls::Channel::session_host(socket, &keyed.identity).await;
            let mut stream = channel.unwrap().stream;
            let size = stream.read_u32().await.unwrap();
            let mut proof = vec![0; size as usize];
            stream.read_exact(&mut proof).await.unwrap();
            match ending {
                // A socket that does not linger is reset when it is closed.
                Ending::Reset => socket2::SockRef::from(stream.get_ref().0)
                    .set_linger(Some(Duration::ZERO))
                    .unwrap(),
                Ending::InsideItsProof => {
                    stream.write_all(&[0, 0]).await.unwrap();
                    stream.flush().await.unwrap();
                }
                Ending::WithoutSayingSo => {}
                Ending::Cleanly => stream.shutdown().await.unwrap(),
            }
        });
        assert_eq!(join(route).await, Some(expected), "{ending:?}");
        closing.await.unwrap();
    }

    // The real host, still paired with the viewer and out of time for the admission.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let (late, admitted_as) = (Arc::clone(&host), instance.clone());
    let refusing = tokio::spawn(async move {
        let (socket, source) = listener.accept().await.unwrap();
        let channel = crate::lan::tls::Channel::session_host(socket, &late.identity).await;
        let (channel, now) = (channel.unwrap(), Instant::now());
        let progress = crate::lan::Progress::default();
        let claim = crate::lan::SlotClaim::new(&late.budget, source.ip(), &progress);
        let admitting = late.admit_channel(channel, &admitted_as, &claim, deadline(), now);
        admitting.await.err()
    });
    assert_eq!(join(route).await, Some(Error::Io), "a host out of time");
    assert_eq!(refusing.await.unwrap(), Some(Error::Timeout));

    let viewers = pairings_at(&p.host_root.0, CHANNEL).unwrap();
    let forgetting = host.revoke(&p.helper_key, viewers[0].generation(), deadline());
    forgetting.await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let hosting = Arc::clone(&host);
    let refusing = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let admitted = hosting.ingress(socket, &instance, deadline()).await;
            assert!(admitted.is_err(), "the forgotten viewer was let in");
        }
    });
    assert_eq!(join(route).await, Some(Error::PairingNotAccepted));
    let status = helper.query_status(handle, route, deadline()).await;
    assert_eq!(status.err(), Some(Error::PairingNotAccepted));
    // The viewer's own pairing is as it was: forgetting it is the person's to do.
    let kept = helper.saved_pairings(deadline()).await.unwrap();
    assert_eq!(kept[0].state(), crate::lan::SavedPairingState::Approved);
    refusing.abort();
    let _ = refusing.await;
    drop((helper, host));
}

/// The store refuses an approval for more reasons than a missing pairing. A viewer that is
/// paired, and whose receipt is not the one its host approved, is refused the approval and
/// let in nowhere, and the host does not end its stream as it does for a viewer it holds no
/// pairing for: that viewer would be told to forget a pairing its host still has.
#[tokio::test]
async fn a_paired_viewer_refused_an_approval_is_not_told_that_its_pairing_is_gone() {
    use crate::lan::session::{prove_fixture, ALPNS};
    use crate::lan::tls::Channel;
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let host = Arc::new(open_host(&p.host_root.0).await);
    let helper = open_helper(&p.helper_root.0).await;
    let handle = helper.saved_pairings(deadline()).await.unwrap()[0].handle();
    let saved = helper.record(handle, deadline()).await.unwrap();
    let OutboundState::Approved(mut receipt) = saved.state else {
        panic!("the pairing is not approved");
    };
    receipt.id[0] ^= 1;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = listener.local_addr().unwrap();
    let hosting = Arc::clone(&host);
    let refusing = tokio::spawn(async move {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let admitted = hosting.ingress(socket, &instance, deadline()).await;
        matches!(
            admitted,
            Err(crate::lan::LanIngressError::Session(
                crate::Error::Unauthorized
            ))
        )
    });
    let socket = tokio::net::TcpStream::connect(route).await.unwrap();
    let channel = Channel::session_client_offering(socket, &helper.identity, p.host_key, ALPNS);
    let mut channel = channel.await.unwrap();
    assert_eq!(
        prove_fixture(&mut channel, receipt).await,
        Err(crate::Error::Io)
    );
    assert!(refusing.await.unwrap(), "the receipt was not refused");
    drop((channel, helper, host));
}

#[tokio::test]
async fn a_host_keeps_a_name_only_beside_a_pairing_and_until_the_pairing_is_forgotten() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    use crate::{lan::DeviceIdentity, Ed25519Spki, PeerIdentity};
    let lan = |key: &[u8; 44]| PeerIdentity::Lan(Ed25519Spki::parse(key).unwrap());
    let named = Report::Named("Synthetic viewer".into());
    let host = open_host(&p.host_root.0).await;
    // A computer that never paired and one admitted through Tailscale have no pairing here.
    let stranger = DeviceIdentity::generate_ephemeral().unwrap();
    let tailnet = PeerIdentity::Tailscale("synthetic-node".to_owned().try_into().unwrap());
    for unpaired in [lan(stranger.public_key()), tailnet] {
        host.record_viewer_name(&unpaired, &named).unwrap();
        assert!(viewer_names_under(&p.host_root.0).is_empty());
    }
    // A save ended midway by another process left its temporary file beside the store. The
    // file's own tests do not run on Windows, where the directory is a protected one.
    let left = p
        .host_root
        .0
        .with_file_name(".lan-viewer-names.json.4294967296");
    std::fs::write(&left, b"a name").unwrap();
    host.record_viewer_name(&lan(&p.helper_key), &named)
        .unwrap();
    assert_eq!(
        viewer_names_under(&p.host_root.0),
        BTreeMap::from([(device_id(&p.helper_key), "Synthetic viewer".to_owned())])
    );
    assert!(!left.exists());
    drop(host);

    // Forgetting with no host running, as `rdx devices forget` does, takes the name too.
    let viewers = pairings_at(&p.host_root.0, CHANNEL).unwrap();
    assert_eq!(
        forget_at(p.host_root.0.clone(), CHANNEL, &viewers[0], deadline()).await,
        Ok(1)
    );
    assert!(viewer_names_under(&p.host_root.0).is_empty());
    // A name saved late, for a viewer forgotten since it was accepted, is not kept either.
    let host = open_host(&p.host_root.0).await;
    host.record_viewer_name(&lan(&p.helper_key), &named)
        .unwrap();
    assert!(viewer_names_under(&p.host_root.0).is_empty());
    drop(host);
}

/// A viewer lists the hosts it saved without the outbound role, so a list beside a running
/// viewer of another process still has them: here a viewer holds the role while the read
/// runs. Each field is what the role's own owner lists for the pairing. The host role's
/// store has no saved host, and a pairing this computer has with itself is marked by the
/// store's own key. The pattern names every field of the entry, so that a field added to it
/// (a key would be one) is looked at here.
#[tokio::test]
async fn the_saved_hosts_are_read_without_the_role_and_carry_no_key() {
    let _serial = crate::lan::tests::PASSWORD_TESTS.lock().await;
    let p = paired().await;
    let running = open_helper(&p.helper_root.0).await;
    let saved = running.saved_pairings(deadline()).await.unwrap();
    let read = read_saved_hosts(&p.helper_root.0, CHANNEL).unwrap();
    let [SavedHostEntry {
        handle,
        route,
        is_approved,
        has_own_key,
        key_digest,
    }] = read.as_slice()
    else {
        panic!("{} saved hosts read", read.len());
    };
    assert_eq!(handle, saved[0].handle().bytes());
    assert_eq!(*route, p.route);
    assert!(is_approved);
    assert!(!has_own_key);
    assert_eq!(*key_digest, crate::lan::discovery::key_digest(&p.host_key));
    drop(running);
    assert_eq!(read_saved_hosts(&p.host_root.0, CHANNEL), Ok(Vec::new()));

    let root = Root::new();
    pair(&root.0, &root.0).await;
    let own = read_saved_hosts(&root.0, CHANNEL).unwrap();
    assert!(own.len() == 1 && own[0].has_own_key);
}

/// A read of the saved hosts holds the store's folder to the rule every opening holds it to:
/// a folder another account may write to is refused, by the read as by the store.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_others_may_write_to_is_refused_by_the_read_as_by_the_store() {
    use std::os::unix::fs::PermissionsExt;
    let root = Root::new();
    let shared = std::fs::Permissions::from_mode(0o770);
    std::fs::set_permissions(&root.0, shared).unwrap();
    let opened = crate::lan::tests::retry_busy(|| {
        ExperimentalLanHelper::open(root.0.clone(), CHANNEL, deadline())
    })
    .await;
    assert_eq!(opened.err(), Some(StoreError::UnsafePath));
    assert_eq!(
        read_saved_hosts(&root.0, CHANNEL),
        Err(StoreError::UnsafePath)
    );
}

/// An opening that borrows the outbound role does not wait for whoever holds it: while a
/// viewer holds it, the opening is busy at once although it was given as long as any
/// opening, and once that viewer let go of the role it opens.
#[tokio::test]
async fn an_opening_that_borrows_the_role_does_not_wait_for_its_holder() {
    let root = Root::new();
    let holder = open_helper(&root.0).await;
    let borrowed = ExperimentalLanHelper::open_unless_held(root.0.clone(), CHANNEL, deadline());
    assert_eq!(borrowed.await.err(), Some(StoreError::Busy));
    drop(holder);
    // The holder lets go on a thread of its own, a moment after it was dropped.
    let until = deadline();
    loop {
        let borrowed = ExperimentalLanHelper::open_unless_held(root.0.clone(), CHANNEL, until);
        match borrowed.await {
            Ok(_) => break,
            Err(StoreError::Busy) if Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("the role was not let go of: {error:?}"),
        }
    }
}
