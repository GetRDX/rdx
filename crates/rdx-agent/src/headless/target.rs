//! What the host `connect` names becomes, as the viewer core joins it.

use std::net::{IpAddr, SocketAddr};

pub use rdx_viewer_core::facade::Target;

/// Turns the host an agent named into the target the core joins. The CLI hands in one that
/// also knows the ids of saved LAN pairings, which this crate cannot read.
pub type Resolve = Box<dyn Fn(&str) -> Result<Target, String> + Send>;

/// A private IPv4 address, with or without a port, is a LAN address; anything else is a
/// Tailscale name or address. Reading a name the wrong way admits nobody: the core joins a
/// LAN address only through a pairing saved for it, and a Tailscale device only by the host's
/// own rule.
pub fn default_resolve(host: &str) -> Result<Target, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("host names no device or address".into());
    }
    let address = host
        .parse::<SocketAddr>()
        .map(|address| address.ip())
        .or_else(|_| host.parse::<IpAddr>());
    match address {
        Ok(IpAddr::V4(address)) if address.is_private() => Ok(Target::lan(host.to_owned())),
        _ => Ok(Target::Tailscale {
            device: host.to_owned(),
        }),
    }
}
