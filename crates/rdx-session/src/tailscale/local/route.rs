//! How this computer reaches each peer, read from the peers' entries in a `status` answer
//! (the Tailscale integration design, §4.6).
//!
//! Both backends hand over the same `status` bytes, so both read a path here and cannot
//! disagree. Nothing in this file touches admission: a path informs and never decides.
//!
//! The fields are those of Tailscale's `ipnstate.PeerStatus` (`ipn/ipnstate/ipnstate.go`),
//! which the command prints and the local API serves as the same JSON. The magicsock
//! endpoint fills them (`wgengine/magicsock/endpoint.go`, `populatePeerStatus`): `Relay` is
//! the code of the peer's home relay region and is set for every peer, also one that is idle
//! or offline and reached directly; `CurAddr` is the direct UDP address in use, and
//! `PeerRelay` the address of a peer relay in use (the endpoint sets one of the two, by
//! whether the address has a virtual network id); `Active` is whether a packet was sent to
//! the peer in the last two minutes. So a relay says how a peer is reached only while the
//! peer is in use, as `tailscale status` prints it (`cmd/tailscale/cli/status.go`, `printPS`:
//! `relay` only under `active;`, and only with neither address set).
//!
//! The design's order (`CurAddr`, then `PeerRelay`, then `Relay`) is kept. Two things are
//! added to it: a relay needs `Active`, and an entry that lists both a direct address and a
//! peer relay, which the endpoint never does, is unknown. A status taken from a real
//! Tailscale (field names only) lists `Relay` on every peer and `CurAddr` only on those in
//! use. An entry of a peer that is offline is unknown whatever else it lists.
//!
//! The endpoint strings are looked at for being there and are never kept: what leaves this
//! file holds a route kind, a region code that passed [`RelayRegion::new`], an age and a
//! flag.

use super::{PeerPath, RelayRegion, Route};
use crate::NodeId;
use serde::{Deserialize, Deserializer};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime},
};

/// How this computer reaches each peer that a `status` answer lists, as of now. Empty where
/// the answer cannot be read. A peer that is not in the map is unknown to the status, which
/// is [`unlisted`]. This is the list's read, of every peer.
pub fn peer_paths(status: &[u8]) -> HashMap<NodeId, PeerPath> {
    read(status, SystemTime::now(), |_| true)
}

/// How this computer reaches `node` alone, from the same answer. Every entry is read into
/// the small typed form below and none into a generic value, and only `node`'s is kept; the
/// whole answer is still read through, which is up to [`super::MAX_ANSWER`] bytes of work
/// for the caller to put off its own thread.
pub(super) fn peer_path(status: &[u8], node: &NodeId) -> PeerPath {
    let mut paths = read(status, SystemTime::now(), |listed| listed == node);
    paths.remove(node).unwrap_or_else(unlisted)
}

/// The path of a peer that the status does not list, or lists in a way that cannot be read:
/// nothing is known of it.
pub(super) fn unlisted() -> PeerPath {
    PeerPath {
        route: Route::Unknown,
        last_handshake: None,
        online: false,
    }
}

#[derive(Deserialize)]
struct Status {
    #[serde(default, rename = "Peer")]
    peers: Option<HashMap<String, Entry>>,
}

/// A field as the entry has it: not there (or null), read as the type it should be, or there
/// as something else. An entry with a field of the second kind is not read at all.
#[derive(Debug, Default, PartialEq, Eq)]
enum Field<T> {
    #[default]
    Absent,
    Read(T),
    Unreadable,
}

impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Only the entry's few scalar fields come here: any other key of the entry is skipped
        // by the reader without being built.
        Ok(match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Self::Absent,
            value => serde_json::from_value(value).map_or(Self::Unreadable, Self::Read),
        })
    }
}

/// Whether a text field says anything. The text itself is dropped on reading, so that an
/// endpoint address is never held by an entry.
#[derive(Debug, Default, PartialEq, Eq)]
struct Said(bool);

impl<'de> Deserialize<'de> for Said {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(Self(!text.is_empty()))
    }
}

/// One peer's entry. Not `Debug`, so that no log of it can carry a relay or an address.
#[derive(Deserialize)]
struct Entry {
    #[serde(default, rename = "ID")]
    id: Field<String>,
    #[serde(default, rename = "Online")]
    is_online: Field<bool>,
    #[serde(default, rename = "Active")]
    is_active: Field<bool>,
    #[serde(default, rename = "CurAddr")]
    direct_address: Field<Said>,
    #[serde(default, rename = "PeerRelay")]
    peer_relay: Field<Said>,
    #[serde(default, rename = "Relay")]
    relay: Field<String>,
    #[serde(default, rename = "LastHandshake")]
    last_handshake: Field<String>,
}

impl Entry {
    /// The node this entry is of, when the entry can be read at all.
    fn node(&self) -> Option<NodeId> {
        let is_unreadable = [
            self.is_online == Field::Unreadable,
            self.is_active == Field::Unreadable,
            self.direct_address == Field::Unreadable,
            self.peer_relay == Field::Unreadable,
            self.relay == Field::Unreadable,
            self.last_handshake == Field::Unreadable,
        ];
        match &self.id {
            Field::Read(id) if !is_unreadable.contains(&true) => NodeId::try_from(id.clone()).ok(),
            _ => None,
        }
    }

    fn online(&self) -> Option<bool> {
        match self.is_online {
            Field::Read(is_online) => Some(is_online),
            _ => None,
        }
    }

    fn says(field: &Field<Said>) -> bool {
        *field == Field::Read(Said(true))
    }
}

/// The paths of the entries `wanted` takes, from a `status` answer. Nothing else of the
/// answer is kept.
fn read(
    status: &[u8],
    now: SystemTime,
    wanted: impl Fn(&NodeId) -> bool,
) -> HashMap<NodeId, PeerPath> {
    let Ok(Status {
        peers: Some(listed),
    }) = serde_json::from_slice(status)
    else {
        return HashMap::new();
    };
    let mut paths = HashMap::new();
    let mut said_twice = HashSet::new();
    for entry in listed.into_values() {
        let Some(node) = entry.node().filter(&wanted) else {
            continue;
        };
        if paths.insert(node.clone(), path_of(&entry, now)).is_some() {
            said_twice.insert(node);
        }
    }
    // Two entries for one node say two things of it, and neither is believed.
    paths.retain(|node, _| !said_twice.contains(node));
    paths
}

fn path_of(entry: &Entry, now: SystemTime) -> PeerPath {
    let age = match &entry.last_handshake {
        Field::Read(stamp) => age_of(stamp, now),
        _ => None,
    };
    PeerPath {
        route: route_of(entry),
        last_handshake: age,
        online: entry.online() == Some(true),
    }
}

fn route_of(entry: &Entry) -> Route {
    if entry.online() == Some(false) {
        return Route::Unknown;
    }
    match (
        Entry::says(&entry.direct_address),
        Entry::says(&entry.peer_relay),
    ) {
        (true, true) => Route::Unknown,
        (true, false) => Route::Direct,
        (false, true) => Route::PeerRelay,
        (false, false) => match (&entry.relay, &entry.is_active) {
            (Field::Read(relay), Field::Read(true)) if !relay.is_empty() => Route::Relayed {
                region: RelayRegion::new(relay),
            },
            _ => Route::Unknown,
        },
    }
}

/// The time from `stamp` to `now`. None for the zero time, which Tailscale lists for a peer
/// that never shook hands, and for a stamp that cannot be read or lies ahead of the clock.
fn age_of(stamp: &str, now: SystemTime) -> Option<Duration> {
    let then = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(unix_seconds(stamp)?))?;
    now.duration_since(then).ok()
}

/// Seconds since the Unix epoch of an RFC 3339 stamp such as Go writes: `Z` or an offset,
/// with or without fractions of a second. None for anything else, and for a time before 1970.
fn unix_seconds(stamp: &str) -> Option<u64> {
    let (date, rest) = stamp.split_once('T')?;
    let (clock, offset) = split_zone(rest)?;
    let mut date = date.splitn(3, '-');
    let (year, month, day) = (number(&mut date)?, number(&mut date)?, number(&mut date)?);
    let mut clock = clock.split('.').next()?.splitn(3, ':');
    let (hour, minute, second) = (
        number(&mut clock)?,
        number(&mut clock)?,
        number(&mut clock)?,
    );
    let is_time = (1970..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=days_in_month(year, month)).contains(&day)
        && hour < 24
        && minute < 60
        && second < 61;
    if !is_time {
        return None;
    }
    let local = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(local - offset).ok()
}

/// The next field of a stamp as a number.
fn number<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Option<i64> {
    digits(fields.next()?)
}

/// `text` as a number when it is digits and nothing else: no sign, no space.
fn digits(text: &str) -> Option<i64> {
    let is_digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if is_digits {
        text.parse::<u32>().ok().map(i64::from)
    } else {
        None
    }
}

/// The clock of a stamp's time part and the zone's offset from UTC in seconds. A zone is
/// `Z` or a sign and two digits of hours, no more than 23, a colon and two digits of
/// minutes, no more than 59.
fn split_zone(time: &str) -> Option<(&str, i64)> {
    if let Some(clock) = time.strip_suffix('Z') {
        return Some((clock, 0));
    }
    let (clock, zone) = time.split_at(time.rfind(['+', '-'])?);
    let (hours, minutes) = zone[1..].split_once(':')?;
    let is_zone = hours.len() == 2 && minutes.len() == 2;
    let (hours, minutes) = (digits(hours)?, digits(minutes)?);
    if !is_zone || hours > 23 || minutes > 59 {
        return None;
    }
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    Some((clock, sign * (hours * 3600 + minutes * 60)))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if is_leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to the given day of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::UNIX_EPOCH;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    /// The handshake age is the time from the stamp to now, whichever zone the stamp is in
    /// and with or without fractions of a second. Anything else is no age.
    #[test]
    fn a_handshake_age_is_read_from_a_stamp_and_never_guessed() {
        // 2026-10-07T12:00:00Z.
        let now = at(1_791_374_400);
        let ten = Some(Duration::from_secs(10));
        for (stamp, expected) in [
            ("2026-10-07T11:59:50Z", ten),
            ("2026-10-07T11:59:50.123456789Z", ten),
            ("2026-10-07T13:59:50+02:00", ten),
            ("2026-10-07T04:59:50-07:00", ten),
            ("2026-10-07T12:00:00Z", Some(Duration::ZERO)),
            ("0001-01-01T00:00:00Z", None),
            ("2026-10-07T12:00:11Z", None),
            ("2026-10-07 11:59:50Z", None),
            ("2026-10-07T11:59:50", None),
            ("2026-13-07T11:59:50Z", None),
            ("2026-02-31T11:59:50Z", None),
            ("2026-10-07T13:59:50+9223372036854775807:00", None),
            ("2026-10-07T13:59:50+99999999999:00", None),
            ("2026-10-07T13:59:50+-02:00", None),
            ("2026-10-07T13:59:50+02:60", None),
            ("2026-10-07T13:59:50+24:00", None),
            ("2026-10-07T13:59:50+2:00", None),
            ("99999999999-01-01T00:00:00Z", None),
            ("2026-10-07T25:59:50Z", None),
            ("", None),
        ] {
            assert_eq!(age_of(stamp, now), expected, "{stamp:?}");
        }
    }

    #[test]
    fn a_stamp_in_an_entry_is_the_entrys_handshake_age() {
        let status = json!({"Peer": {"k": {"ID": "n1", "Online": true,
            "LastHandshake": "2026-10-07T11:59:50Z"}}});
        let bytes = serde_json::to_vec(&status).unwrap();
        let paths = read(&bytes, at(1_791_374_400), |_| true);
        let node = NodeId::try_from("n1".to_owned()).unwrap();
        assert_eq!(paths[&node].last_handshake, Some(Duration::from_secs(10)));
    }
}
