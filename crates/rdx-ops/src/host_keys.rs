//! `rdx devices forget-key <device>`: clears the key this computer saved for a host it reaches
//! over Tailscale (`docs/session-signaling.md`, "The key a viewer pins for each host").
//!
//! A viewer believes a Tailscale host by the key the host first signed an answer with, saved
//! for the host's Tailscale node. A host whose RDX pairing storage was reset signs with a new
//! key, and this computer then refuses it as another program until the saved key is cleared.
//! Clearing it lets nobody in anywhere: the next signed answer from that node is saved again.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
use std::io::Write;
use std::net::IpAddr;

/// What `rdx devices forget-key` is told without a device, or with more than one.
pub const USAGE: &str = "Name one Tailscale device: rdx devices forget-key <device>, with its Tailscale name or address.";

/// The Tailscale node `typed` names in `status`, the local Tailscale's status with its peers:
/// the one that holds the address, or the device of that name. None where none is.
fn node_in(status: &[u8], typed: &str) -> Result<String, String> {
    let Ok(address) = typed.parse::<IpAddr>() else {
        return match rdx_session::PublicTarget::from_status(status, typed) {
            Ok(target) => target
                .expected_node()
                .map(str::to_owned)
                .ok_or_else(|| USAGE.to_owned()),
            Err(error) => Err(one_sentence(format!("{typed}: {error}"))),
        };
    };
    rdx_session::node_holding(status, address).ok_or_else(|| unknown(typed))
}

/// `line` ending in one period: a reason that already ends its own sentence, as this
/// computer's refusal does, gets no second one.
fn one_sentence(line: String) -> String {
    if line.ends_with(['.', '!', '?']) {
        line
    } else {
        line + "."
    }
}

fn unknown(typed: &str) -> String {
    format!("No Tailscale device has the address {typed}; check rdx --list.")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod local {
    use super::*;
    use rdx_session::pins::{self, Forgot};
    use rdx_words::join;

    /// `rdx devices forget-key <device>`. `device` is what a refusal named: the Tailscale name
    /// or address the join was typed with, or the node a key is saved for.
    pub fn run(device: &str, output: &mut impl Write) -> Result<(), String> {
        if crate::discovery::state_dir_override().is_some() {
            return Err(join::KEYS_ISOLATED.into());
        }
        let node = node_of(device)?;
        let said = match pins::forget(&node) {
            Ok(Forgot::Forgotten) => join::key_forgotten(device),
            Ok(Forgot::NotSaved) => join::no_key_saved(device),
            Ok(Forgot::AllForgotten) => join::KEYS_ALL_FORGOTTEN.to_owned(),
            Err(error) => return Err(join::keys_not_changed(&error.to_string())),
        };
        writeln!(output, "{said}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// The node `device` names: itself where a key is saved for a node of that identifier,
    /// and otherwise the device of that name or address, as the local Tailscale has it.
    fn node_of(device: &str) -> Result<String, String> {
        if pins::is_pinned(device).unwrap_or(false) {
            return Ok(device.to_owned());
        }
        let tailscale = crate::discovery::tailscale().map_err(|none| none.lines().join(" "))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "Could not ask Tailscale.".to_string())?;
        let status = runtime
            .block_on(tailscale.status(rdx_session::Peers::Included))
            .map_err(|_| "Tailscale did not answer; check that it is running.".to_string())?;
        node_in(status.as_bytes(), device)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use local::run;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn run(_device: &str, _output: &mut impl Write) -> Result<(), String> {
    Err("Saved host keys are not kept on this platform.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The `last`th address of Tailscale's IPv4 range, made rather than written, as a
    /// device's address is what the privacy check keeps out of the repository.
    fn v4(last: u8) -> String {
        std::net::Ipv4Addr::new(100, 64, 0, last).to_string()
    }

    fn v6(last: u16) -> String {
        std::net::Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, last).to_string()
    }

    fn status() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSSuffix": "example.ts.net"},
            "Self": {"ID": "self-node", "UserID": 7, "DNSName": "local.example.ts.net.", "TailscaleIPs": [v4(1)]},
            "Peer": {"peer-key": {"ID": "peer-node", "UserID": 7, "DNSName": "studio.example.ts.net.", "TailscaleIPs": [v6(2), v4(2)]}},
        }))
        .unwrap()
    }

    /// A device is named as a join names it: by its Tailscale name, short or whole, or by one
    /// of its addresses. Either gives the node its key is saved for, and anything else is
    /// refused with what to check.
    #[test]
    fn a_device_is_found_by_its_name_or_any_of_its_addresses() {
        let status = status();
        for typed in [
            "studio".into(),
            "studio.example.ts.net".into(),
            v4(2),
            v6(2),
        ] {
            assert_eq!(
                node_in(&status, &typed).as_deref(),
                Ok("peer-node"),
                "{typed}"
            );
        }
        assert!(node_in(&status, &v4(9)).unwrap_err().contains(&v4(9)));
        assert!(node_in(&status, "elsewhere").is_err());
    }

    /// A line says one sentence: the refusal of this computer's own name already ends with its
    /// period, and a reason that does not gets one. Both are checked, as the period rule must
    /// not change the other reasons.
    #[test]
    fn each_refusal_line_ends_with_exactly_one_period() {
        let status = status();
        assert_eq!(
            node_in(&status, "local"),
            Err("local: That is this computer. RDX connects to other computers.".to_owned())
        );
        assert_eq!(
            node_in(&status, "elsewhere"),
            Err(
                "elsewhere: no device has that exact Tailscale DNS name; check rdx --list."
                    .to_owned()
            )
        );
    }
}
