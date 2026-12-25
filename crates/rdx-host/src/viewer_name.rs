//! Keeps the name a joining computer reported for itself, for `rdx devices` to show beside
//! that computer's pairing.
use rdx_session::{lan::ExperimentalLanHost, Session};
use std::sync::Arc;

/// Saves what the viewer of a session this host just accepted said about its own name. The
/// name is a label: nothing here decides whether the session goes on, so the session does not
/// wait for the save, and it runs off the loop that admits viewers because it replaces a file.
/// A host that stops gives a save still going a second, where it shuts its runtime down, and
/// then stops without it. The task holds the store's owner, so the save is made by the one
/// process allowed to make it, and one left going keeps the store until the process is gone.
/// Which viewers have something to keep is the store's to say: one that said nothing of its
/// name, and one admitted through Tailscale, change nothing there.
pub(crate) fn keep(owner: Option<&Arc<ExperimentalLanHost>>, session: &Session) {
    let Some(owner) = owner.map(Arc::clone) else {
        return;
    };
    let report = session.reported_viewer_name().clone();
    let peer = session.peer_identity().clone();
    tokio::task::spawn_blocking(move || {
        if owner.record_viewer_name(&peer, &report).is_err() {
            // The name is somebody's machine name: this line is fixed and says nothing of it.
            eprintln!("RDX could not save the name a joining computer reported.");
        }
    });
}
