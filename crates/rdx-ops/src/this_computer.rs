//! The computer a command runs on, as something to join.
//!
//! RDX connects to other computers. Joining the one a command runs on would show a desktop
//! inside itself, and whoever sits at that computer is at its screen already. So nothing
//! that lists or picks a computer offers this one, and a target typed for it is refused
//! before anything is connected to.
//!
//! This computer is known by where a join would lead and never by a name, which another
//! computer can have too. Over Tailscale that is its own node, as the local Tailscale names
//! it, and that node's addresses. On a network it is the address of each interface it has
//! there: a computer on Wi-Fi and Ethernet has two, and whatever answers at either of them
//! runs on this computer, whichever channel or build its host is. No other computer
//! answers there.
//!
//! A saved pairing has no address to go by: the one its host was saved at is a hint from
//! the last join, which goes stale. There the key of this computer's own store is the mark
//! of its own host, and where the host answers overrules it (`discovery::saved_lan`).
//!
//! Whoever takes a target from a person reads the interfaces and the local Tailscale, and
//! hands what was read to the rules here.
use rdx_session::{PublicTarget, ResolveError, SelfDevice};
use std::future::Future;
use std::net::IpAddr;

/// What is said of a target that is this computer, in place of connecting to it.
pub use rdx_session::THIS_COMPUTER as REFUSAL;

/// This computer's own addresses on its networks, as the viewer's network list reads them.
/// None where they cannot be read.
pub fn lan_addresses() -> Vec<IpAddr> {
    rdx_session::lan::discovery::own_addresses()
}

/// Refuses a typed address on this network that is among `own`, this computer's addresses
/// there (`lan_addresses`), before anything is asked of it or joined there.
pub fn refuse_lan(address: IpAddr, own: &[IpAddr]) -> Result<(), &'static str> {
    if own.contains(&address) {
        Err(REFUSAL)
    } else {
        Ok(())
    }
}

/// This computer's own Tailscale node, as the local Tailscale names it. None where that
/// gives no answer.
pub async fn tailscale() -> Option<SelfDevice> {
    SelfDevice::discover().await.ok()
}

/// Finds a typed Tailscale name or address as `PublicTarget::resolve` does, and refuses one
/// that is this computer. A name says so where it is looked up, in the status that names
/// this computer too. An address names no node, so `this`, the read of this computer's own
/// Tailscale node (`tailscale`), is awaited for an address and for nothing else. Where
/// Tailscale gives none, the address is taken as it always was: over a Tailscale that does
/// not answer nothing is reached, and the join says that itself.
pub async fn resolve_other(
    value: &str,
    this: impl Future<Output = Option<SelfDevice>>,
) -> Result<PublicTarget, ResolveError> {
    let target = PublicTarget::resolve(value).await?;
    let PublicTarget::Literal(address) = &target else {
        return Ok(target);
    };
    let address = address.socket_addr().ip();
    if this
        .await
        .is_some_and(|this| this.addresses.contains(&address))
    {
        return Err(ResolveError::ThisComputer);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    /// Addresses in the ranges Tailscale assigns, which a typed address has to be in.
    fn v4(last: u8) -> IpAddr {
        [100, 64, 0, last].into()
    }
    fn v6(last: u16) -> IpAddr {
        std::net::Ipv6Addr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, last]).into()
    }
    fn resolved(typed: IpAddr, this: Option<SelfDevice>) -> Result<Vec<IpAddr>, ResolveError> {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let found = runtime
            .unwrap()
            .block_on(resolve_other(&typed.to_string(), ready(this)))?;
        let endpoints = found.endpoints().iter();
        Ok(endpoints
            .map(|address| address.socket_addr().ip())
            .collect())
    }

    #[test]
    fn a_typed_tailscale_address_is_refused_only_when_tailscale_lists_it_as_this_computers() {
        let this = || SelfDevice {
            name: "synthetic-host".into(),
            addresses: vec![v4(1), v6(1)],
        };
        for own in [v4(1), v6(1)] {
            let refused = resolved(own, Some(this()));
            assert_eq!(refused, Err(ResolveError::ThisComputer), "{own}");
        }
        assert_eq!(resolved(v4(2), Some(this())), Ok(vec![v4(2)]));
        // A Tailscale that gave no answer says nothing of whose the address is.
        assert_eq!(resolved(v4(1), None), Ok(vec![v4(1)]));
    }

    #[test]
    fn an_address_on_this_network_is_refused_on_each_of_this_computers_interfaces() {
        let own: Vec<IpAddr> = vec!["192.0.2.21".parse().unwrap(), "192.0.2.22".parse().unwrap()];
        for address in &own {
            assert_eq!(refuse_lan(*address, &own), Err(REFUSAL));
        }
        assert_eq!(refuse_lan("192.0.2.40".parse().unwrap(), &own), Ok(()));
        assert_eq!(refuse_lan(own[0], &[]), Ok(()));
    }
}
