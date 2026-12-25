//! Ticks from Tailscale's notification bus (the Tailscale integration design, §4.5).
//!
//! The daemon serves the bus at `watch-ipn-bus` as a reply that does not end: one JSON
//! object and a line feed for each notification, written as it happens
//! (`ipn/localapi/localapi.go`, `serveWatchIPNBus`; `client/local/local.go`, `WatchIPNBus`,
//! in Tailscale's source). The notification's type, `ipn.Notify` in `ipn/backend.go`, is
//! marked there as no stable API.
//!
//! So nothing a notification says is used. One is read only far enough to tell whether it
//! could bear on what RDX asks its Tailscale, and if it could, it makes a tick: "ask again
//! now". What cannot be read makes none, and ends the subscription's connection. A tick
//! admits nobody and ends no session: whoever takes it puts its own question to the daemon,
//! on a connection of its own, and goes by that answer.
//!
//! The connection comes from the client's connector, as every other does, so the server is
//! verified again for every subscription and every time one is taken up again.

use std::{collections::HashMap, sync::Arc, time::Duration};

use serde::de::IgnoredAny;
use tokio::{
    io::AsyncWriteExt,
    time::{sleep, timeout},
};

use super::{http, Connector};
use crate::tailscale::local::Ticker;

/// What is asked of the bus, as `ipn/backend.go` numbers it: the first message holds the
/// current state (`NotifyInitialState`, 2) and preferences (`NotifyInitialPrefs`, 4), no
/// message holds a private key (`NotifyNoPrivateKeys`, 1 << 4, which a current daemon does
/// unasked and an older one only when asked), and changes to the other devices are sent
/// (`NotifyPeerChanges`, 1 << 12) in their narrow form where they have one
/// (`NotifyPeerPatches`, 1 << 15). The first message makes a tick each time the bus is
/// taken up again: what changed while nothing was read is not known.
///
/// The two bits a current daemon refuses are not asked for (`ValidateNotifyWatchOpt`): the
/// initial network map (1 << 3) and the rate limit (1 << 8).
const MASK: u64 = (1 << 1) | (1 << 2) | (1 << 4) | (1 << 12) | (1 << 15);

/// The most one notification may hold.
const MAX_MESSAGE: usize = 1024 * 1024;

/// The most that is read on one connection before the bus is taken up again on a new one.
const MAX_STREAM: usize = 64 * 1024 * 1024;

/// How long a connection may go without a whole notification before the bus is taken up
/// again on a new one. A quiet tailnet says nothing for long, and a connection that died
/// silently says nothing either.
const IDLE: Duration = Duration::from_secs(300);

/// How long after a connection ended the bus is taken up again: this long after one that
/// brought a notification that could be read, and twice as long each time after one that
/// brought none, up to [`LAST_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);

/// The fields of a notification that cannot bear on anything RDX asks: the daemon's
/// version, the subscription's own name, traffic counters, file transfers, whether an update
/// is offered and the text of health warnings. Any other field makes a tick, and so does a
/// field this build does not know.
const QUIET_FIELDS: &[&str] = &[
    "Version",
    "SessionID",
    "Engine",
    "FilesWaiting",
    "IncomingFiles",
    "OutgoingFiles",
    "ClientVersion",
    "Health",
];

/// Follows the bus for as long as it is polled, ticking for each notification that could
/// bear on an answer. A connection that ends, fails or brings what cannot be read is let
/// go, and another is opened after a wait. Each is opened, and its reply's head read,
/// within the client's `deadline`.
pub(super) async fn follow<C: Connector>(connector: Arc<C>, deadline: Duration, ticker: Ticker) {
    let mut wait = FIRST_RETRY;
    loop {
        let was_read = follow_once(&*connector, deadline, &ticker).await;
        if was_read {
            wait = FIRST_RETRY;
        }
        sleep(wait).await;
        if !was_read {
            wait = wait.saturating_mul(2).min(LAST_RETRY);
        }
    }
}

/// One connection's part of the bus. Whether it brought any notification that was read.
async fn follow_once<C: Connector>(connector: &C, deadline: Duration, ticker: &Ticker) -> bool {
    let opening = async {
        let mut connection = connector.connect().await.ok()?;
        let target = http::watch_bus(MASK);
        let request = http::request(&target, connection.authorization.as_deref());
        connection.stream.write_all(&request).await.ok()?;
        connection.stream.flush().await.ok()?;
        Some(connection)
    };
    let Ok(Some(mut connection)) = timeout(deadline, opening).await else {
        return false;
    };
    let Ok(Ok(mut lines)) = timeout(deadline, http::Lines::open(&mut connection.stream)).await
    else {
        return false;
    };
    let (mut was_read, mut total) = (false, 0);
    while total < MAX_STREAM {
        let Ok(Ok(Some(line))) = timeout(IDLE, lines.next(MAX_MESSAGE)).await else {
            break;
        };
        total += line.len() + 1;
        let Some(is_tick) = bears_on_an_answer(&line) else {
            break;
        };
        was_read = true;
        if is_tick {
            ticker.tick();
        }
    }
    was_read
}

/// Whether a notification carries a field outside [`QUIET_FIELDS`]. None for what is no
/// JSON object, which is no notification. A field that is `null` is not carried: the
/// daemon writes several of them in every notification.
fn bears_on_an_answer(notification: &[u8]) -> Option<bool> {
    let fields: HashMap<String, Option<IgnoredAny>> = serde_json::from_slice(notification).ok()?;
    let is_carried = |(name, value): (&String, &Option<IgnoredAny>)| {
        value.is_some() && !QUIET_FIELDS.contains(&name.as_str())
    };
    Some(fields.iter().any(is_carried))
}
