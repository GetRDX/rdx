//! Where the keyboard goes once a pairing made from a sheet on screen ended paired. The core's
//! `Paired` names no row, and the row it was made from does not become the saved pairing's:
//! the nearby row (`nearby:…`, a Pair button, no target, the addresses its host announces)
//! goes, and the pairing comes as a row of its own (`lan:<handle>`, joined by that pairing).
//! A pairing made again with a host paired and forgotten before gets its old handle back, so
//! that row's id may well have been listed at the press of Pair, offline or at an address it
//! no longer answered at; and the host may also be one of the owner's Tailscale devices, whose
//! row stays a Tailscale row beside it (the saved row only says "Also on Tailscale as …").
//!
//! So the saved row is found by what the directory's rows give, and by nothing else (binding
//! design D-2: nothing here asks the core or the pairing store). It is a row that offers no
//! Pair and is joined by a saved pairing, and that was not listed as it is now at the press:
//! either its id was not listed at all (a new pairing, at whichever of its host's addresses it
//! answered), or it was listed otherwise and is now listed at an IP address the nearby row
//! announced (a pairing made again under its old id). A saved pairing that only answered
//! again elsewhere is not it, nor one that stands as it did at the press.
//!
//! The keyboard goes to the search field at once as the pairing ends, unless the saved row is
//! already listed; the saved row takes it from there when a pass brings it, only while the
//! search field still holds it.

use rdx_viewer_core::facade::{DeviceRow, Target};
use std::collections::{HashMap, HashSet};

/// How many passes of the list may go by without the paired row before the wait ends, with
/// the keyboard left on the search field.
pub const PASSES: u8 = 3;

/// Where the keyboard goes as the pairing ends paired.
#[derive(Debug, PartialEq, Eq)]
pub enum Place {
    /// The saved row, by its id, listed already.
    Row(String),
    /// The search field, a Tab stop that is always drawn, while the saved row is awaited.
    Search,
}

/// What a pass of the list settles.
#[derive(Debug, PartialEq, Eq)]
pub enum Settle {
    /// The saved row came, by its id.
    Row(String),
    /// Not yet: the next pass may bring it.
    Wait,
    /// It did not come: the search field keeps the keyboard.
    Done,
}

impl Settle {
    /// The row that takes the keyboard now: only a row that came, and only from the search
    /// field the pairing's end gave it to. A person who moved it meanwhile keeps it there.
    pub fn row_taking(self, is_search_focused: bool) -> Option<String> {
        match self {
            Self::Row(row_id) if is_search_focused => Some(row_id),
            Self::Row(_) | Self::Wait | Self::Done => None,
        }
    }
}

/// Whether `row` is a saved pairing's: no Pair, and joined by a pairing.
fn is_saved(row: &DeviceRow) -> bool {
    let is_joined_by_pairing = matches!(
        &row.target,
        Some(Target::Lan {
            pairing: Some(_),
            ..
        })
    );
    is_joined_by_pairing && !row.can_pair
}

/// What finds the saved row, from the press of Pair, and the wait for it from the pairing's
/// end. Its `Debug` leaves the rows and addresses out.
pub struct PairedFocus {
    /// The addresses the nearby row announced.
    nearby: HashSet<String>,
    /// Each row listed at the press, by its id, with its target then.
    at_press: HashMap<String, Option<Target>>,
    passes_left: u8,
}

impl std::fmt::Debug for PairedFocus {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("PairedFocus")
            .field("at_press", &self.at_press.len())
            .field("passes_left", &self.passes_left)
            .finish_non_exhaustive()
    }
}

impl PairedFocus {
    /// At the press of Pair on the row `row_id`, while the directory lists `rows`; none where
    /// that row is not listed with a Pair button.
    pub fn at_press(row_id: &str, rows: &[DeviceRow]) -> Option<Self> {
        let nearby = rows.iter().find(|row| row.id == row_id && row.can_pair)?;
        let at_press = rows.iter().map(|row| (row.id.clone(), row.target.clone()));
        Some(Self {
            nearby: nearby.addresses.iter().cloned().collect(),
            at_press: at_press.collect(),
            passes_left: PASSES,
        })
    }

    /// The saved row among the rows listed now, which counts as no pass. A row's addresses and
    /// the nearby row's are both bare IP addresses, as the core lists them; the target's
    /// address carries a port, and is not compared with them.
    pub fn find<'a>(&self, rows: impl IntoIterator<Item = &'a DeviceRow>) -> Option<String> {
        let is_it = |row: &&DeviceRow| {
            if !is_saved(row) {
                return false;
            }
            let is_at_nearby = || row.addresses.iter().any(|ip| self.nearby.contains(ip));
            match self.at_press.get(&row.id) {
                None => true,
                Some(then) => *then != row.target && is_at_nearby(),
            }
        };
        rows.into_iter().find(is_it).map(|row| row.id.clone())
    }

    /// Where the keyboard goes as the pairing ends paired, with `rows` listed then.
    pub fn landing<'a>(&self, rows: impl IntoIterator<Item = &'a DeviceRow>) -> Place {
        self.find(rows).map_or(Place::Search, Place::Row)
    }

    /// A pass of the list came with `rows`.
    pub fn pass<'a>(&mut self, rows: impl IntoIterator<Item = &'a DeviceRow>) -> Settle {
        if let Some(id) = self.find(rows) {
            return Settle::Row(id);
        }
        self.passes_left = self.passes_left.saturating_sub(1);
        if self.passes_left == 0 {
            Settle::Done
        } else {
            Settle::Wait
        }
    }
}
