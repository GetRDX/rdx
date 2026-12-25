//! The process's one holder of the pairing store's outbound role, on real stores of the
//! tests' own. Another process is stood in for by an opening of the same store that does
//! not go through the holder: the store tells the two apart no more than it tells two
//! processes apart, and refuses the second either way.

use super::host::{Host, HostOptions};
use super::{pair, Root, Viewer, TURN};
use crate::facade::SessionState;
use crate::store::pairing_store;
use rdx_session::lan::{ExperimentalLanHelper, ExperimentalStoreChannel, StoreError};
use std::path::Path;
use std::sync::{Arc, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

const PATIENCE: Duration = Duration::from_secs(20);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn turn() -> MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn opened_by_another(root: &Path, within: Duration) -> Result<(), StoreError> {
    let channel = ExperimentalStoreChannel::Development;
    let until = Instant::now() + within;
    ExperimentalLanHelper::open(root.to_owned(), channel, until)
        .await
        .map(drop)
}

async fn is_held_from_others(root: &Path) -> bool {
    let opened = opened_by_another(root, Duration::from_millis(300)).await;
    matches!(opened, Err(StoreError::Timeout | StoreError::Busy))
}

/// Opens the store at `root` as another process would, once whoever held it has let go.
/// A holder lets go on a thread of its own, a moment after it said so.
async fn other_holder(root: &Path) -> ExperimentalLanHelper {
    let channel = ExperimentalStoreChannel::Development;
    let until = Instant::now() + PATIENCE;
    loop {
        match ExperimentalLanHelper::open(root.to_owned(), channel, until).await {
            Err(StoreError::Busy) => tokio::time::sleep(Duration::from_millis(20)).await,
            opened => break opened.expect("the store, once it was let go of"),
        }
    }
}

/// A join by a pairing that starts while another user of this process has the store, as
/// the home window has while it checks its pairings, takes its use from the same holder
/// and is let in. An opening of its own would wait for that user and fail the join as a
/// store that is unavailable. The role then stays for the session: the first user's end
/// starts no five seconds.
#[test]
fn a_join_by_a_pairing_is_made_while_another_user_of_this_process_has_the_store() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let store = pairing_store(root.0.clone());
    let checking = runtime()
        .block_on(store.take(PATIENCE))
        .expect("the viewer's store");
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    drop(checking);
    store.let_go_if_idle();
    assert!(store.is_held(), "let go under the session's use");
}

/// Two users that ask at once share one opening, and the role is held while either uses
/// it: no other process opens the store, and a user that closes for good does not let go
/// of it under the other's use. The role outlives the last use (the five seconds are the
/// rule's, tested on its own clock in the directory's tests), and once it is let go of
/// another process opens the store.
#[test]
fn two_users_share_one_opening_and_the_role_stays_while_either_uses_it() {
    let (_turn, root) = (turn(), Root::new("viewer"));
    runtime().block_on(async {
        let store = pairing_store(root.0.clone());
        assert!(store.begin().is_none(), "a use of a role nobody holds");
        let (first, second) = tokio::join!(store.take(PATIENCE), store.take(PATIENCE));
        let first = first.expect("the first user's store");
        let second = second.expect("the second user's store");
        assert!(Arc::ptr_eq(first.helper(), second.helper()));

        drop(first);
        store.let_go_if_idle();
        assert!(store.is_held(), "let go under the second user's use");
        assert!(is_held_from_others(&root.0).await);

        drop(second);
        assert!(store.is_held(), "let go as the last use ended");
        // A use after the last one ended needs no opening.
        let third = store.begin().expect("the role is still held");
        drop(third);
        store.let_go_if_idle();
        assert!(!store.is_held());
        drop(other_holder(&root.0).await);
    });
}

/// A store that another process holds fails every user that asks, each by itself and
/// within its own time, and nothing is kept of the failure: no user is given a store, and
/// the user that asks once the other process let go opens it.
#[test]
fn a_store_another_process_holds_fails_each_user_and_opens_for_the_next_once_free() {
    let (_turn, root) = (turn(), Root::new("viewer"));
    runtime().block_on(async {
        let other = other_holder(&root.0).await;
        let store = pairing_store(root.0.clone());
        let short = Duration::from_millis(300);
        let (first, second) = tokio::join!(store.take(short), store.take(short));
        assert!(first.is_err() && second.is_err());
        assert!(!store.is_held());
        assert!(store.begin().is_none());

        drop(other);
        let until = Instant::now() + PATIENCE;
        let held = loop {
            match store.take(Duration::from_secs(1)).await {
                Ok(held) => break held,
                Err(error) => assert!(Instant::now() < until, "{error:?}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(is_held_from_others(&root.0).await);
        drop(held);
    });
}

/// Nobody has to ask for the role to be let go of: the holder does it by itself once
/// nothing used the store for five seconds, so `rdx tui` in another process can then open
/// the store beside a viewer that only sits there. This is the one test here that waits
/// for the five seconds; that the role is not let go of before them is the rule's test.
#[test]
fn the_holder_lets_go_by_itself_once_nothing_used_the_store_for_five_seconds() {
    let (_turn, root) = (turn(), Root::new("viewer"));
    runtime().block_on(async {
        let store = pairing_store(root.0.clone());
        drop(store.take(PATIENCE).await.expect("the viewer's store"));
        assert!(store.is_held());
        drop(other_holder(&root.0).await);
        assert!(!store.is_held());
    });
}
