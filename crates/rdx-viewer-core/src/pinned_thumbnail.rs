//! A small picture of each host a phone knows over Tailscale by its pinned key
//! (`facade::pinned_thumbnails`), asked as a pinned join asks for a session
//! (`Session::query_thumbnail_pinned`): from this device's addresses on its up tunnels, read
//! as `connect::join` reads them for a pinned join, and believed only by the pinned key.

use crate::connect::tunnel_addresses;
use crate::facade::{PlatformServices, TailscalePinned};
use rdx_session::{Error, Session, ThumbnailAnswer};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};

/// How many hosts are asked at one time.
const AT_ONCE: usize = 4;
/// How long a call takes at most, whatever the hosts do. Each question takes 6 s at most on
/// its own, so a call of up to four hosts asks every one to its end.
const WITHIN: Duration = Duration::from_secs(8);

/// What one host's question came to: its picture, none, or the session crate's error.
type Asked = Result<Option<Vec<u8>>, Error>;

/// Each target's picture, in their order, on a runtime of this call's own.
pub(crate) fn asked(
    targets: Vec<TailscalePinned>,
    services: Arc<dyn PlatformServices>,
) -> Vec<Asked> {
    let count = targets.len();
    let built = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = built else {
        return vec![Err(Error::Io); count];
    };
    runtime.block_on(ask(targets, services))
}

async fn ask(targets: Vec<TailscalePinned>, services: Arc<dyn PlatformServices>) -> Vec<Asked> {
    let until = Instant::now() + WITHIN;
    // Nothing that was not asked by the end has answered.
    let mut found: Vec<Asked> = vec![Err(Error::Timeout); targets.len()];
    let Ok(tunnels) = tunnel_addresses(services).await else {
        return vec![Err(Error::Io); targets.len()];
    };
    let tunnels: Arc<[_]> = tunnels.into();
    let turns = Arc::new(Semaphore::new(AT_ONCE));
    let mut asking = JoinSet::new();
    for (index, target) in targets.into_iter().enumerate() {
        // As a pinned join's target is judged ([`crate::connect::Joining::pinned`]): a key
        // that is no Ed25519 key is asked nothing.
        if !rdx_protocol::qr_invitation::validate_host_key(&target.host_key) {
            found[index] = Err(Error::Unauthorized);
            continue;
        }
        let (turns, tunnels) = (turns.clone(), tunnels.clone());
        asking.spawn(async move {
            let _turn = turns.acquire_owned().await;
            let asked = Session::query_thumbnail_pinned(target.route, target.host_key, &tunnels);
            (index, asked.await)
        });
    }
    let gathered = async {
        while let Some(joined) = asking.join_next().await {
            // A question that failed by itself leaves its host as not answered.
            if let Ok((index, asked)) = joined {
                found[index] = asked.map(|answer| match answer {
                    ThumbnailAnswer::Picture(jpeg) => Some(jpeg),
                    ThumbnailAnswer::Unsupported => None,
                });
            }
        }
    };
    // The questions still out at the end are dropped with `asking`, and their connections
    // with them.
    let _ = timeout_at(until, gathered).await;
    found
}
