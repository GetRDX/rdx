//! Whether each saved pairing's host answers now ([`saved_lan_presence`]), against the session
//! crate's own LAN host in process: the authenticated status question, asked as the pairing at
//! the address it was last joined at.

use super::host::{Host, HostOptions};
use super::{pair, paired, shell, wait_for, Root, Viewer, TURN};
use crate::facade::{
    saved_lan_hosts, saved_lan_presence, saved_lan_thumbnails, saved_lan_ungranted, FailReason,
    LanPresence, LanPresenceError, LanUngranted, PlatformServices, SavedLanThumbnail, SessionState,
};
use crate::lan_pairing::host_id;
use crate::pairing::{CHECK_OPENS_WITHIN, CHECK_WITHIN};
use crate::store::pairing_store;
use rdx_session::lan::StoreError;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The store's record of this viewer's pairings, byte for byte: a question that saved or
/// changed a pairing, or the address one is joined at, changes it.
fn pairings(root: &Root) -> Vec<u8> {
    std::fs::read(root.0.join("outbound.json")).unwrap()
}

/// What the one host saved at `services` reads as, under the id the saved list gives it.
fn the_one(services: Arc<dyn PlatformServices>) -> LanPresence {
    let listed = saved_lan_hosts(services.clone()).unwrap();
    assert_eq!(listed.len(), 1);
    let found = saved_lan_presence(services).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].id, listed[0].id,
        "not keyed by the saved list's id"
    );
    found[0].presence
}

/// A paired host that answers its pairing's status question and can take a session reads as
/// available, under the id the saved list gives it, and the question saves nothing: the
/// store's record of the pairings is the same byte for byte. Before there was a call for it,
/// the phone's list said nothing of whether a computer was there.
#[test]
fn a_paired_host_that_answers_reads_as_available_and_nothing_is_saved() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let before = pairings(&root);

    assert_eq!(the_one(shell(&root)), LanPresence::Available);
    assert_eq!(pairings(&root), before, "the question changed the pairings");
}

/// A paired host whose status says another viewer has its desktop reads as in use: it is
/// there, and Connect would not get its desktop now.
#[test]
fn a_paired_host_whose_desktop_another_viewer_has_reads_as_in_use() {
    let host = Host::start(HostOptions {
        occupancy: "in_use",
        ..HostOptions::default()
    });
    let root = Root::new("viewer");
    pair(&root, host.route);

    assert_eq!(the_one(shell(&root)), LanPresence::InUse);
}

/// A host that takes the connection and closes it with nothing said, and one that takes it
/// and never answers, read as not reachable, and the call is over within the time one check
/// takes: a silent host holds it no longer than that. The host lives to the end of the test,
/// so the viewer's store is let go of while the test still has its turn.
#[test]
fn a_host_that_closes_or_holds_the_connection_reads_as_unreachable_within_a_check() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let listed = saved_lan_hosts(shell(&root)).unwrap();
    // The store's opening and its answer are local, and take a moment beside the check.
    let bound = CHECK_WITHIN + Duration::from_secs(2);

    host.close_next(u32::MAX);
    assert_eq!(the_one(shell(&root)), LanPresence::Unreachable);

    host.hold_every_connection();
    let began = Instant::now();
    let silent = saved_lan_presence(shell(&root)).unwrap();
    let took = began.elapsed();
    assert_eq!(silent.len(), 1);
    assert_eq!(silent[0].id, listed[0].id);
    assert_eq!(silent[0].presence, LanPresence::Unreachable);
    assert!(took < bound, "a silent host held the call for {took:?}");
}

/// A pass asked while another pass of the same store is running answers busy at once, so
/// two passes never hold the store's leases together. Once the first is over, a pass asks
/// again.
#[test]
fn a_pass_asked_while_another_runs_is_busy() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    host.hold_every_connection();
    let before = host.seen.connections().len();

    let first = {
        let services: Arc<dyn PlatformServices> = shell(&root);
        std::thread::spawn(move || saved_lan_presence(services))
    };
    wait_for("the first pass to ask its host", || {
        host.seen.connections().len() > before
    });
    assert_eq!(
        saved_lan_presence(shell(&root)),
        Err(LanPresenceError::Busy)
    );
    let first = first.join().unwrap().unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].presence, LanPresence::Unreachable);
    assert!(saved_lan_presence(shell(&root)).is_ok());
}

/// Pins the API contract on a single-thread runtime, where the session's opening and the pass
/// are polled in turn: a pass is refused the store beside a held session and beside one still
/// opening (the pass waits for the opening, then is refused), and a session is never refused
/// for a pass. It does not reproduce the original two-thread race, and does not guard against
/// it.
#[test]
fn a_pass_is_refused_the_store_while_a_session_holds_it_or_is_opening_it() {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = Root::new("viewer");
    let patience = Duration::from_secs(20);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let store = pairing_store(root.0.clone());
        assert!(!store.is_held());
        let (session, pass) = tokio::join!(
            store.take_for_session(patience),
            // Waits as long as the session's opening takes, so only a refusal fails it.
            store.take_unless_session(patience),
        );
        let session = session.expect("the session's store");
        assert_eq!(
            pass.err(),
            Some(StoreError::Busy),
            "given beside an opening session"
        );
        let held = store.take_unless_session(CHECK_OPENS_WITHIN).await;
        assert_eq!(held.err(), Some(StoreError::Busy), "given beside a session");

        drop(session);
        assert!(!store.has_session());
        let pass = store
            .take_unless_session(CHECK_OPENS_WITHIN)
            .await
            .expect("no session holds the store");
        let session = store
            .take_for_session(patience)
            .await
            .expect("a session under a pass");
        assert!(store.has_session());
        drop((pass, session));
        assert!(!store.has_session());
    });
}

/// While a session joined by a pairing holds the store, no host is asked: the call answers
/// busy rather than wait for the store or share it with the session. Asked, the host would
/// have read as not reachable, since it answers nothing while it serves the session. Once
/// the session is over, the hosts are asked again.
#[test]
fn no_host_is_asked_while_a_session_holds_the_store() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    let services: Arc<dyn PlatformServices> = viewer.shell.clone();

    assert_eq!(
        saved_lan_presence(services.clone()),
        Err(LanPresenceError::Busy)
    );

    viewer.session.close();
    wait_for("the hosts to be asked again", || {
        let found = saved_lan_presence(services.clone());
        found.is_ok_and(|found| found.len() == 1 && found[0].presence == LanPresence::Available)
    });
}

/// A host that lacks Screen Recording drops a session's request with nothing said, as a macOS
/// host does, so the join is made again as one the network failed, which cannot help. Asked as
/// the pairing beside that session, the host names the grant it lacks, and only that one: what
/// a viewer needs to say why, where before it only said that the host did not answer.
#[test]
fn a_host_that_lacks_a_grant_names_it_beside_the_join_it_dropped() {
    let host = Host::start(HostOptions {
        screen_capture: "not_granted",
        ..HostOptions::default()
    });
    let (root, _) = paired(&host);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    wait_for("the join to be made again", || {
        viewer.session.retrying() == Some(FailReason::Unreachable)
    });

    let ungranted = LanUngranted {
        screen_recording: true,
        accessibility: false,
    };
    assert_eq!(
        saved_lan_ungranted(viewer.shell.clone(), host.route),
        Some(ungranted)
    );
}

/// Each paired host that sends a picture of its main display gives it under the id the saved
/// list gives the host, byte for byte, and the pass saves nothing. A host that sends none and
/// a host that says nothing are left out, not reported as failures.
#[test]
fn a_paired_hosts_picture_comes_under_its_id_and_a_host_without_one_is_left_out() {
    let picture = vec![0xff, 0xd8, 0xff, 0xe0, 7, 7, 7];
    let pictured = Host::start(HostOptions {
        thumbnail: Some(picture.clone()),
        ..HostOptions::default()
    });
    let pictureless = Host::start_beside(&pictured, HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, pictured.route);
    pair(&root, pictureless.route);
    let before = pairings(&root);
    let listed: Vec<String> = saved_lan_hosts(shell(&root))
        .unwrap()
        .into_iter()
        .map(|host| host.id)
        .collect();
    let id = host_id(&pictured.key);
    assert!(listed.contains(&id), "not keyed by the saved list's id");

    let expected = SavedLanThumbnail { id, jpeg: picture };
    assert_eq!(saved_lan_thumbnails(shell(&root)), Ok(vec![expected]));
    assert_eq!(pairings(&root), before, "the pass changed the pairings");

    pictured.close_next(u32::MAX);
    assert_eq!(saved_lan_thumbnails(shell(&root)), Ok(vec![]));
}

/// A pass of pictures takes the turn of the store's presence pass: asked while a presence
/// pass runs, it answers busy at once, so the two never hold the store's leases together.
#[test]
fn a_pass_of_pictures_is_busy_beside_a_presence_pass() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    host.hold_every_connection();
    let before = host.seen.connections().len();

    let presence = {
        let services: Arc<dyn PlatformServices> = shell(&root);
        std::thread::spawn(move || saved_lan_presence(services))
    };
    wait_for("the presence pass to ask its host", || {
        host.seen.connections().len() > before
    });
    assert_eq!(
        saved_lan_thumbnails(shell(&root)),
        Err(LanPresenceError::Busy)
    );
    assert!(presence.join().unwrap().is_ok());
}
