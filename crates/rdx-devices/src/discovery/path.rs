//! What the device list says of how this computer reaches a Tailscale device (the Tailscale
//! integration design, §4.6): the route's kind and, for a relay of Tailscale's, its region
//! code. It informs and never decides: nothing that admits, refuses or orders a device reads
//! it, and a device whose route is not known is listed with nothing.
//!
//! It holds what `rdx_session::PeerPath` holds of the route and no endpoint address: the
//! session crate never lets one out of the status it reads.

use rdx_session::{PeerPath, Route};
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedPath {
    route: ListedRoute,
    /// The relay's region code, for a relay of Tailscale's whose region is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<String>,
    /// Time since the last handshake with the device. Said in the interface's detail pane and
    /// by `rdx doctor`, and not by the list: the JSON list keeps the keys it had.
    #[serde(skip)]
    last_handshake: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListedRoute {
    Direct,
    Relayed,
    PeerRelay,
}

impl ListedPath {
    /// What `path` shows, and None for a route that is not known.
    pub fn of(path: &PeerPath) -> Option<Self> {
        let (route, region) = match &path.route {
            Route::Direct => (ListedRoute::Direct, None),
            Route::Relayed { region } => (
                ListedRoute::Relayed,
                region.as_ref().map(|region| region.as_str().to_owned()),
            ),
            Route::PeerRelay => (ListedRoute::PeerRelay, None),
            Route::Unknown => return None,
        };
        Some(Self {
            route,
            region,
            last_handshake: path.last_handshake,
        })
    }

    pub fn route(&self) -> ListedRoute {
        self.route
    }

    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    pub fn last_handshake(&self) -> Option<Duration> {
        self.last_handshake
    }

    pub fn is_direct(&self) -> bool {
        self.route == ListedRoute::Direct
    }

    pub fn is_peer_relay(&self) -> bool {
        self.route == ListedRoute::PeerRelay
    }

    pub fn is_relayed(&self) -> bool {
        self.route == ListedRoute::Relayed
    }

    /// How long ago the last handshake was, as of the status that was read. None where the
    /// status shows none. Said by the terminal interface.
    pub fn handshake_line(&self) -> Option<String> {
        let age = self.last_handshake?;
        Some(rdx_words::handshake(age.as_secs()))
    }

    /// The sentence every surface says it in, true of the status that was read.
    pub fn line(&self) -> String {
        match self.route {
            ListedRoute::Direct => rdx_words::path_direct(),
            ListedRoute::Relayed => rdx_words::path_relayed(self.region.as_deref()),
            ListedRoute::PeerRelay => rdx_words::path_peer_relay(),
        }
    }
}
