//! A session over signaling that somebody else joined the host for, as the app's viewer
//! owner does for a terminal. The maker here is the session crate's own LAN helper on a
//! runtime of its own, which goes on running as the owner's does, and the host end is the
//! one every test here runs against.

use super::host::{Host, HostOptions};
use super::{pair, shell, Presenter, Root, Seen, Viewer};
use crate::facade::*;
use crate::frame_sink::{rdx_viewer_session_attach_frame_sink, retain_session};
use rdx_session::lan::{ExperimentalLanHelper, ExperimentalStoreChannel};
use rdx_session::peer_name::Sharing;
use rdx_session::{DesktopRequest, Session};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Whoever joined the host: it holds the pairing store and serves the session's
/// connection until it is dropped.
struct Maker {
    done: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Maker {
    /// Joins the host at `route` by the pairing saved under `root`, asking `request`.
    fn join(root: PathBuf, route: SocketAddr, request: DesktopRequest) -> (Self, Session) {
        let (joined, session) = mpsc::channel();
        let (done, is_done) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let until = Instant::now() + Duration::from_secs(30);
                let channel = ExperimentalStoreChannel::Development;
                let helper = ExperimentalLanHelper::open(root, channel, until)
                    .await
                    .unwrap();
                let saved = helper.saved_pairings(until).await.unwrap();
                let pairing = saved[0].handle();
                let name = Sharing::Unavailable;
                let session = helper
                    .connect_desktop_with(pairing, route, None, &name, request, until)
                    .await
                    .unwrap();
                joined.send(session).unwrap();
                let _ = is_done.await;
            });
        });
        let session = session.recv_timeout(Duration::from_secs(40)).unwrap();
        let maker = Self {
            done: Some(done),
            thread: Some(thread),
        };
        (maker, session)
    }
}

impl Drop for Maker {
    fn drop(&mut self) {
        drop(self.done.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A session a host already admitted shows the host's desktop like one the core joined:
/// it presents, and it ends when it is closed. The core itself asked the host nothing for
/// it: the host's port saw the maker's one connection and no other.
#[test]
fn a_session_somebody_else_joined_presents_and_the_core_joins_nothing_for_it() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    pair(&root, host.route);
    let before = host.seen.connections().len();
    let request = crate::desktop_request(false, false, false);
    assert!(request.features.contains(rdx_session::FEATURE_HEVC_444));
    let (maker, admitted) = Maker::join(root.0.clone(), host.route, request);
    let (shell, seen) = (shell(&root), Arc::new(Seen::default()));
    let session = ViewerSession::adopted(
        admitted,
        StartOptions::default(),
        shell.clone(),
        seen.clone(),
        crate::run::Loopback::HARNESS,
    )
    .unwrap();
    let presenter = Presenter::new();
    let handle = retain_session(&session);
    // SAFETY: a handle that was just retained, and a whole sink.
    let refused = unsafe { rdx_viewer_session_attach_frame_sink(handle, &presenter.sink()) };
    assert_eq!(refused, 0);
    let viewer = Viewer {
        session,
        handle,
        presenter,
        seen,
        shell,
        _root: root,
    };
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer.session.close();
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    viewer.seen.wait_for_state(closed);
    assert_eq!(host.seen.connections().len(), before + 1);
    drop(viewer);
    drop(maker);
}
