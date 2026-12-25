//! One backend's subscription to its Tailscale's changes, shared among everyone who reads
//! them.

use super::{Changes, Source};
use std::{
    future::Future,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::watch;

/// One backend's subscription to its Tailscale's changes, shared by everyone who asked that
/// backend for them: a host's listener and the watch over each of its sessions read one
/// connection and not one each.
///
/// The subscription is a task on the runtime of whoever asked first. It lasts while anyone
/// holds a [`Changes`] of it, and the next to ask after that starts another.
#[derive(Default)]
pub(in crate::tailscale) struct Ticks {
    shared: Arc<Mutex<Weak<watch::Sender<u64>>>>,
}

/// Where a subscription's task says that something may have changed.
pub(in crate::tailscale) struct Ticker(Arc<watch::Sender<u64>>);

impl Ticker {
    pub(in crate::tailscale) fn tick(&self) {
        self.0.send_modify(|count| *count = count.wrapping_add(1));
    }
}

impl Ticks {
    /// The ticks of this backend's subscription, which `follow` runs where none is running.
    /// `follow` ticks for as long as it can and may return when it cannot any more. Called
    /// where no runtime could run it, this gives a source that never ticks.
    pub(in crate::tailscale) fn subscribe<F>(&self, follow: impl FnOnce(Ticker) -> F) -> Changes
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Changes::none();
        };
        let mut shared = self.shared.lock().unwrap_or_else(|held| held.into_inner());
        if let Some(sender) = shared.upgrade() {
            return Changes::from(Source::Shared(sender.subscribe()));
        }
        let sender = Arc::new(watch::Sender::new(0));
        *shared = Arc::downgrade(&sender);
        let changes = Changes::from(Source::Shared(sender.subscribe()));
        let following = follow(Ticker(Arc::clone(&sender)));
        runtime.spawn(followed(Arc::clone(&self.shared), sender, following));
        changes
    }
}

/// Runs a subscription until nobody reads it any more.
async fn followed(
    shared: Arc<Mutex<Weak<watch::Sender<u64>>>>,
    sender: Arc<watch::Sender<u64>>,
    following: impl Future<Output = ()>,
) {
    tokio::pin!(following);
    let mut has_returned = false;
    loop {
        tokio::select! {
            _ = sender.closed() => {
                // Decided under the lock a new reader subscribes under, so that none is
                // left reading a subscription that has just ended.
                let mut shared = shared.lock().unwrap_or_else(|held| held.into_inner());
                if sender.receiver_count() == 0 {
                    *shared = Weak::new();
                    return;
                }
            }
            // A subscription that gave up stays as it is, silent, for those who read it:
            // only the next to ask after them starts another.
            _ = &mut following, if !has_returned => has_returned = true,
        }
    }
}
