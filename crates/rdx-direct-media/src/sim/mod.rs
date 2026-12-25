//! The impairment simulator (§16.4): impaired links, the UDP proxy for real-socket runs, and (in tests) a
//! fake-clock world that drives both endpoints' state machines.

#[cfg(any(test, feature = "sim"))]
pub mod bench;
#[cfg(any(test, feature = "sim"))]
pub mod fuzz;
pub mod link;
#[cfg(any(test, feature = "sim"))]
pub mod proxy;
#[cfg(test)]
mod scenarios;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod transport_tests;
#[cfg(test)]
pub(crate) mod world;

pub use link::{BlackHole, Blackouts, GilbertElliott, Impairment, Link, LinkStats};
#[cfg(any(test, feature = "sim"))]
pub use proxy::UdpProxy;
