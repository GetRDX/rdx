//! What becomes of a row when something new is known of its machine, by one rule for every
//! front: a fresh list, the answer of a machine that came online, a status read that asked
//! nothing, and a join the host refused.
//!
//! A host records every device it refuses, one that only asked for its status included. So
//! a host that refused is left unasked for `discovery::REFUSAL_PAUSE` by the reads that
//! repeat by themselves, and is listed as not allowed meanwhile. Whoever keeps the
//! [`Refusing`] decides what else asks again: a refresh a person asks for does, and so does
//! a join.
//!
//! `let_in` holds, by Tailscale node, the hosts that let a join of this device in, each
//! with the list that was the latest asked for at that moment. A pass takes seconds, so a
//! refusal read by a pass that began before such a join may be older than the join, and is
//! not held against the host.
use crate::discovery::{tailscale_node, Refusing, Status};
use crate::rows::{DeviceRow, StatusKind};
use std::collections::BTreeMap;
use std::time::Instant;

/// Who is left unasked, and which hosts let a join in since which list.
pub type Asking<'a> = (&'a mut Refusing, &'a BTreeMap<String, u64>);

fn unknown(row: &mut DeviceRow) {
    row.status = StatusKind::Unknown;
    row.status_label = Status::Unknown.label();
}

/// A fresh list, which is list number `this_list`. A host that answered the pass that made
/// it with a refusal is left unasked from now on. Two kinds of row are no such answer. One
/// the pass only listed as not allowed, because the host was left unasked when the pass
/// began, answered nothing and keeps its time. And a refusal in a list that was asked for
/// before a join to that host was let in may be older than the join. Either way, when the
/// host is not left unasked now (its time ran out, a join was let in, or a person asked
/// for a refresh while the pass was under way), nothing is known of it until the next pass
/// asks, and its row says so; taking the row for a refusal would leave the host unasked
/// for another pause.
///
/// The caller clears its `let_in` afterwards: every list asked for from then on is newer
/// than those joins.
pub fn rows_loaded(
    devices: &mut [DeviceRow],
    (refusing, let_in): Asking<'_>,
    this_list: u64,
    now: Instant,
) {
    let is_refusal = |row: &&mut DeviceRow| row.status == StatusKind::NotAllowed;
    for row in devices.iter_mut().filter(is_refusal) {
        let Some(node) = tailscale_node(&row.id) else {
            continue;
        };
        let is_older_than_join = let_in.get(node) == Some(&this_list);
        if row.is_answered && !is_older_than_join {
            refusing.note(node, now);
        } else if !refusing.holds(node, now) {
            unknown(row);
        }
    }
}

/// The row of the machine on `node`, which was just asked because it came online. A host
/// that refused that check is left unasked as one that refused a pass is ([`rows_loaded`]),
/// unless a join it let in since makes the refusal older than that join: nothing is then
/// known of it.
pub fn settle_answer(
    row: &mut DeviceRow,
    node: &str,
    (refusing, let_in): Asking<'_>,
    now: Instant,
) {
    if row.status != StatusKind::NotAllowed {
        return;
    }
    if row.is_answered && !let_in.contains_key(node) {
        refusing.note(node, now);
    } else if !refusing.holds(node, now) {
        unknown(row);
    }
}

/// The status of a machine that was not asked: whether it is online, and how it is
/// reached. What its host last answered stays while it is online; a machine that was
/// offline and is online now is unknown until a read asks it.
pub fn follow(row: &mut DeviceRow, fresh: DeviceRow) {
    row.last_seen = fresh.last_seen;
    row.route_line = fresh.route_line;
    row.handshake_line = fresh.handshake_line;
    row.was_rdx_host = fresh.was_rdx_host;
    if fresh.status == StatusKind::Offline {
        row.status = StatusKind::Offline;
        row.status_label = Status::Offline.label();
        row.is_answered = false;
        row.observation = None;
        row.host = None;
    } else if row.status == StatusKind::Offline {
        unknown(row);
    }
}

/// The row of a host that refused a join of this device just now: it says so at once, and
/// what an earlier status check observed of the host is gone with that.
pub fn refused(row: &mut DeviceRow) {
    row.status = StatusKind::NotAllowed;
    row.status_label = Status::NotAllowed.label();
    row.observation = None;
    row.host = None;
}
