pub use rdx_devices::discovery::tailnet::*;

pub fn read() -> Result<Reading, super::Unread> {
    read_with(super::tailscale()?)
}
