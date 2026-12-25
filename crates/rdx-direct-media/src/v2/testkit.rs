//! What the version 2 simulator tests share: a host's addresses of each class and a world whose engines speak
//! version 2. Addresses are built from octets; the privacy check rejects private dotted literals, and the class
//! rules of a list want exactly such addresses.

use std::net::IpAddr;
use std::sync::Arc;

use crate::host::engine::{EngineConfig, HostEngine, Queued};
use crate::host::{HostAction, HostInputSink};
use crate::sim::world::{viewer_address, FakeInterfaces, World};
use crate::v2::{PathClass, PathEntry, KIND_DM_PATHS};
use crate::viewer::engine::ViewerEngine;

pub(super) const BINDING: [u8; 32] = [0xb1; 32];

pub(super) const ENABLED: EngineConfig = EngineConfig {
    enabled: true,
    allow_loopback: false,
    encoders: crate::CodecSet::H264_ONLY,
};

/// The host's wired address.
pub(super) fn wired() -> IpAddr {
    IpAddr::from([10, 0, 2, 10])
}

/// A second wired address of the host.
pub(super) fn wired_two() -> IpAddr {
    IpAddr::from([10, 0, 4, 10])
}

/// The host's Wi-Fi address.
pub(super) fn wifi() -> IpAddr {
    IpAddr::from([10, 0, 3, 10])
}

/// A second Wi-Fi address of the host.
pub(super) fn wifi_two() -> IpAddr {
    IpAddr::from([10, 0, 5, 10])
}

/// The host's tailnet address.
pub(super) fn tailnet() -> IpAddr {
    IpAddr::from([100, 64, 0, 10])
}

/// The host's tailnet IPv6 address.
pub(super) fn tailnet_six() -> IpAddr {
    IpAddr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x10])
}

/// Every path blocked: nothing the viewer sends arrives, on any of `entries`.
pub(super) fn all_blocked(entries: &[PathEntry]) -> Vec<(IpAddr, Option<i64>)> {
    entries.iter().map(|entry| (entry.address, None)).collect()
}

/// The local address the simulated viewer sends from.
pub(super) fn viewer_local() -> IpAddr {
    viewer_address(0).ip()
}

/// The viewer's local address of `address`'s family.
pub(super) fn viewer_local_for(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => viewer_local(),
        IpAddr::V6(_) => IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x20]),
    }
}

pub(super) fn entry(class: PathClass, address: IpAddr) -> PathEntry {
    PathEntry { class, address }
}

/// The host's three addresses, cheapest first.
pub(super) fn three() -> Vec<PathEntry> {
    vec![
        entry(PathClass::Wired, wired()),
        entry(PathClass::Wifi, wifi()),
        entry(PathClass::Tailscale, tailnet()),
    ]
}

/// A version 2 host engine with its binding and no list yet.
pub(super) fn host(input: Option<Arc<dyn HostInputSink>>) -> HostEngine {
    let mut host = HostEngine::standalone(ENABLED, input);
    host.set_binding(BINDING).expect("binding");
    host
}

/// Every DM message the host queued, in order.
pub(super) fn control_messages(host: &mut HostEngine) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| host.pop())
        .filter_map(|item| match item {
            Queued::Action(HostAction::SendControl(bytes)) => Some(bytes),
            _ => None,
        })
        .collect()
}

/// The DM_PATHS among `messages`, in order.
pub(super) fn lists(messages: &[Vec<u8>]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .filter(|message| message[5] == KIND_DM_PATHS)
        .cloned()
        .collect()
}

/// The simulator's world with version 2 engines. The host holds its binding, is assigned every address of
/// `entries` and has sent them as its list, which has reached the viewer; the viewer may send to every entry.
/// No offer has been made.
pub(super) fn world(entries: &[PathEntry]) -> World {
    let mut world = World::clean(7);
    world.standalone = true;
    let input: Arc<dyn HostInputSink> = world.sink.clone();
    world.host = host(Some(input));
    world.viewer = ViewerEngine::standalone(true, false);
    world.interfaces = FakeInterfaces(entries.iter().map(|entry| entry.address).collect());
    world.eligible = entries
        .iter()
        .map(|entry| (entry.address, viewer_local_for(entry.address)))
        .collect();
    world
        .host
        .set_paths(world.now, entries)
        .expect("a list within the rules");
    world.run_for(0);
    assert!(world.last_paths.is_some(), "the list reached the viewer");
    world
}

/// Datagrams the viewer sent to `address`, of `packet_type`.
pub(super) fn sent_to(world: &World, address: IpAddr, packet_type: u8) -> Vec<(i64, usize)> {
    world
        .viewer_sent_to
        .iter()
        .filter(|(_, to, kind, _)| *to == address && *kind == packet_type)
        .map(|(at, _, _, length)| (*at, *length))
        .collect()
}
