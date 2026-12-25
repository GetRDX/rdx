//! What the app bridge is asked to join for a row's target: a typed [`JoinTarget`], never text
//! the bridge would read. A target the bridge would not take is refused here, before anything
//! starts, with the row's failure.

use super::failure::failed;
use rdx_app_chrome::connect::ConnectState;
use rdx_control::app_bridge::{JoinTarget, PairingId, TailscaleDevice};
use rdx_viewer_core::facade::{SavedLanHost, SavedLanHostsError, Target};
use rdx_words::interface as words;

/// The bridge's target for `target`, or the row's failure. `saved` lists the saved LAN hosts
/// (reading the pairing store's files without its outbound role), so it is asked only for a
/// saved pairing's row.
pub fn join_target(
    target: Target,
    saved: impl FnOnce() -> Result<Vec<SavedLanHost>, SavedLanHostsError>,
) -> Result<JoinTarget, ConnectState> {
    // A device or id the bridge would not read: a Retry would meet the same text.
    let unreadable = |_| failed(words::JOIN_FAILED, false);
    match target {
        Target::Tailscale { device } => TailscaleDevice::try_from(device)
            .map(|device| JoinTarget::Tailscale { device })
            .map_err(unreadable),
        Target::Lan { pairing: None, .. } => Err(failed(words::NEEDS_PAIRING, false)),
        Target::Lan {
            pairing: Some(handle),
            ..
        } => PairingId::try_from(saved_id(&handle, saved)?)
            .map(|id| JoinTarget::Pairing { id })
            .map_err(unreadable),
    }
}

/// The id the saved pairing `handle` is listed under. An id is 48 bits of a digest, so two saved hosts can share one: then a join by it
/// would be the bridge's choice, and it is refused.
fn saved_id(
    handle: &str,
    saved: impl FnOnce() -> Result<Vec<SavedLanHost>, SavedLanHostsError>,
) -> Result<String, ConnectState> {
    let hosts = saved().map_err(|_| failed(words::JOIN_FAILED, true))?;
    let is_this_pairing = |host: &&SavedLanHost| matches!(&host.target, Target::Lan { pairing: Some(saved), .. } if saved == handle);
    let mut ours = hosts.iter().filter(is_this_pairing);
    let (Some(host), None) = (ours.next(), ours.next()) else {
        // Forgotten since the row was read, or (never seen) two entries of one pairing.
        return Err(failed(words::NEEDS_PAIRING, false));
    };
    let sharing = hosts
        .iter()
        .filter(|other| other.id.eq_ignore_ascii_case(&host.id))
        .count();
    if sharing > 1 {
        return Err(failed(words::PAIRING_AMBIGUOUS, false));
    }
    Ok(host.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDLE: &str = "00112233445566778899aabbccddeeff";
    const OTHER_HANDLE: &str = "ffeeddccbbaa99887766554433221100";

    fn saved(id: &str, handle: &str) -> SavedLanHost {
        SavedLanHost {
            id: id.to_owned(),
            target: lan(Some(handle)),
        }
    }

    fn lan(pairing: Option<&str>) -> Target {
        Target::Lan {
            address: "192.0.2.20".to_owned(),
            pairing: pairing.map(str::to_owned),
        }
    }

    fn tailscale(device: &str) -> Target {
        Target::Tailscale {
            device: device.to_owned(),
        }
    }

    /// A row that is no saved pairing's must not open the pairing store.
    fn never_asked() -> Result<Vec<SavedLanHost>, SavedLanHostsError> {
        panic!("the saved LAN hosts were asked for a row that is no saved pairing's")
    }

    fn refused(sentence: &str, can_retry: bool) -> Result<JoinTarget, ConnectState> {
        Err(failed(sentence, can_retry))
    }

    #[test]
    fn a_tailscale_row_is_its_device_and_one_the_bridge_would_not_read_is_refused() {
        for name in ["studio-mac", "lab-pc.example.ts.net", "0123456789ab"] {
            let device = TailscaleDevice::try_from(name.to_owned()).unwrap();
            assert_eq!(
                join_target(tailscale(name), never_asked),
                Ok(JoinTarget::Tailscale { device }),
                "{name}"
            );
        }
        for name in ["", "-x", "studio mac", "192.0.2.10", "studio:1"] {
            assert_eq!(
                join_target(tailscale(name), never_asked),
                refused(words::JOIN_FAILED, false),
                "{name:?}"
            );
        }
    }

    #[test]
    fn a_lan_row_is_its_saved_pairings_id_while_that_pairing_alone_has_it() {
        let id = |text: &str| JoinTarget::Pairing {
            id: PairingId::try_from(text.to_owned()).unwrap(),
        };
        assert_eq!(
            join_target(lan(None), never_asked),
            refused(words::NEEDS_PAIRING, false)
        );
        assert_eq!(
            join_target(lan(Some(HANDLE)), || Ok(vec![
                saved("aaaaaaaaaaaa", OTHER_HANDLE),
                saved("0a1b2c3d4e5f", HANDLE),
            ])),
            Ok(id("0a1b2c3d4e5f"))
        );
        // Forgotten since the row was read.
        assert_eq!(
            join_target(lan(Some(HANDLE)), || Ok(vec![saved(
                "aaaaaaaaaaaa",
                OTHER_HANDLE
            )])),
            refused(words::NEEDS_PAIRING, false)
        );
        // Another saved host shares the id, in any case: a join by it would be the bridge's
        // choice.
        assert_eq!(
            join_target(lan(Some(HANDLE)), || Ok(vec![
                saved("0A1B2C3D4E5F", OTHER_HANDLE),
                saved("0a1b2c3d4e5f", HANDLE),
            ])),
            refused(words::PAIRING_AMBIGUOUS, false)
        );
        assert_eq!(
            join_target(lan(Some(HANDLE)), || Err(SavedLanHostsError::PairingStore)),
            refused(words::JOIN_FAILED, true)
        );
        // An id the bridge would not read starts nothing.
        assert_eq!(
            join_target(lan(Some(HANDLE)), || Ok(vec![saved(
                "0A1B2C3D4E5F",
                HANDLE
            )])),
            refused(words::JOIN_FAILED, false)
        );
    }
}
