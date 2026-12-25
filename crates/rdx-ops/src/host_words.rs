//! Plain words for what a host reports about itself, shared by the Host tab and the Devices
//! detail pane. A host's values are internal names: `verification_pending` is the ordinary idle
//! state, not a fault. Every value a host can send has wording and a tone here, so that only real
//! problems stand out. A value this build does not know is still shown, cleaned and muted, never
//! hidden and never worded as healthy.
use crate::discovery::safe_text;
use rdx_control::PairingAvailability;
use rdx_devices::rows::Tone;

/// What one row shows and how much it should stand out.
pub type Words = (String, Tone);

fn words(known: Option<(&'static str, Tone)>, raw: &str) -> Words {
    match known {
        Some((text, tone)) => (text.to_owned(), tone),
        None => (safe_text(raw).replace('_', " "), Tone::Muted),
    }
}

fn known_listener(raw: &str) -> Option<(&'static str, Tone)> {
    Some(match raw {
        "starting" => ("Starting", Tone::Muted),
        "listening" => ("Listening", Tone::Good),
        "stopping" => ("Stopping", Tone::Warn),
        "stopped" => ("Stopped", Tone::Muted),
        "failed" => ("Failed", Tone::Bad),
        _ => return None,
    })
}

/// `verified` comes from a Windows host, which has no grants: its capture check passed.
fn known_permission(raw: &str) -> Option<(&'static str, Tone)> {
    Some(match raw {
        "unknown" => ("Unknown", Tone::Muted),
        "granted" => ("Granted", Tone::Good),
        "verified" => ("Working", Tone::Good),
        "not_granted" => ("Not granted", Tone::Warn),
        _ => return None,
    })
}

/// A host reports `verification_pending` whenever no frame has been captured: always while no
/// one is connected, and for a moment at the start of a session.
fn known_desktop(raw: &str, is_vacant: bool) -> Option<(&'static str, Tone)> {
    Some(match raw {
        "not_attempted" => ("Not checked yet", Tone::Muted),
        // The host serves no session now (no `direct` session), so nobody can join it.
        "not_served" => ("Serves no session", Tone::Warn),
        "verification_pending" if is_vacant => ("Idle (not captured yet)", Tone::Muted),
        "verification_pending" => ("No capture yet", Tone::Muted),
        "preflight_verified" => ("Capture checked", Tone::Good),
        "capture_observed" => ("Capturing", Tone::Good),
        "capture_observed_input_ready" => ("Capturing, input working", Tone::Good),
        "operation_failed" => ("Capture or input failed", Tone::Bad),
        _ => return None,
    })
}

fn known_occupancy(raw: &str) -> Option<(&'static str, Tone)> {
    Some(match raw {
        "vacant" => ("No one connected", Tone::Muted),
        "admitting" => ("A viewer is connecting", Tone::Muted),
        "in_use" => ("In use", Tone::Good),
        "draining" => ("A session is closing", Tone::Muted),
        "cleanup_uncertain" => ("Cleanup not confirmed", Tone::Bad),
        _ => return None,
    })
}

pub fn listener(raw: &str) -> Words {
    words(known_listener(raw), raw)
}

pub fn permission(raw: &str) -> Words {
    words(known_permission(raw), raw)
}

/// `occupancy` is the host's raw occupancy, which decides how an uncaptured desktop reads.
pub fn desktop(raw: &str, occupancy: &str) -> Words {
    words(known_desktop(raw, occupancy == "vacant"), raw)
}

pub fn occupancy(raw: &str) -> Words {
    words(known_occupancy(raw), raw)
}

/// The Accessibility row of a host read locally. Control needs both Accessibility and event
/// posting, so the row is the worse of the two, as the host itself folds them for other
/// computers (`remote_status` in rdx-host's public_host.rs).
pub fn input_access<'a>(accessibility: &'a str, event_posting: &'a str) -> &'a str {
    let is_posting_worse = event_posting == "not_granted"
        || (accessibility == "granted" && event_posting != "granted");
    if is_posting_worse {
        event_posting
    } else {
        accessibility
    }
}

/// The host card's Guest links row: the links the host says it holds, and whether a guest is
/// in, which stands out.
pub fn guest_links(links: rdx_control::guest::GuestLinks) -> Words {
    let guest = links.guest.map(rdx_control::guest::GuestPresence::may);
    let tone = if guest.is_some() {
        Tone::Warn
    } else {
        Tone::Good
    };
    (rdx_words::guest::row_links(links.live, guest), tone)
}

/// Closed is the ordinary state: no code is being shown, and one can be asked for.
pub fn pairing(availability: PairingAvailability) -> (&'static str, Tone) {
    match availability {
        PairingAvailability::Open => ("A code is active", Tone::Good),
        PairingAvailability::Closed => ("Ready (no code active)", Tone::Muted),
        PairingAvailability::Unavailable => ("Not available yet", Tone::Muted),
        PairingAvailability::UnsupportedStorage => ("Storage unsupported", Tone::Bad),
        PairingAvailability::UnsafeStorage => ("Storage unsafe", Tone::Bad),
        PairingAvailability::CorruptStorage => ("Storage corrupt", Tone::Bad),
        PairingAvailability::StorageFailed => ("Storage failed", Tone::Bad),
        PairingAvailability::WorkerFailed => ("Worker failed", Tone::Bad),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Every value a host can put in each field, from the lists every reader of a host's words
    // takes them from.
    use rdx_session::host_words::{DESKTOP, LISTENER, OCCUPANCY, PERMISSION};

    /// The value column of the Devices detail pane in an 80-column window.
    const DETAIL_COLUMNS: usize = 30;

    const PAIRING: [PairingAvailability; 8] = [
        PairingAvailability::Open,
        PairingAvailability::Closed,
        PairingAvailability::Unavailable,
        PairingAvailability::UnsupportedStorage,
        PairingAvailability::UnsafeStorage,
        PairingAvailability::CorruptStorage,
        PairingAvailability::StorageFailed,
        PairingAvailability::WorkerFailed,
    ];

    fn known() -> Vec<(&'static str, Option<(&'static str, Tone)>)> {
        let mut all = Vec::new();
        all.extend(LISTENER.iter().map(|&raw| (raw, known_listener(raw))));
        all.extend(PERMISSION.iter().map(|&raw| (raw, known_permission(raw))));
        for is_vacant in [true, false] {
            all.extend(
                DESKTOP
                    .iter()
                    .map(|&raw| (raw, known_desktop(raw, is_vacant))),
            );
        }
        all.extend(OCCUPANCY.iter().map(|&raw| (raw, known_occupancy(raw))));
        all.extend(PAIRING.map(|value| ("pairing", Some(pairing(value)))));
        all
    }

    #[test]
    fn every_value_a_host_can_report_has_plain_wording_that_fits_the_detail_pane() {
        for (raw, known) in known() {
            let (text, _) = known.unwrap_or_else(|| panic!("{raw} has no wording"));
            assert!(!text.contains('_') && !text.contains("pending"), "{text}");
            assert!(text.chars().count() <= DETAIL_COLUMNS, "{text}");
        }
    }

    #[test]
    fn idle_states_are_muted_and_only_problems_stand_out() {
        let tone = |words: Words| words.1;
        assert_eq!(tone(desktop("verification_pending", "vacant")), Tone::Muted);
        assert_eq!(tone(desktop("verification_pending", "in_use")), Tone::Muted);
        assert_eq!(tone(desktop("not_attempted", "vacant")), Tone::Muted);
        assert_eq!(tone(occupancy("vacant")), Tone::Muted);
        assert_eq!(tone(permission("unknown")), Tone::Muted);
        assert_eq!(pairing(PairingAvailability::Closed).1, Tone::Muted);
        assert_eq!(tone(permission("not_granted")), Tone::Warn);
        // A host that serves no session cannot be joined until it is updated or fixed.
        assert_eq!(tone(desktop("not_served", "vacant")), Tone::Warn);
        assert_eq!(tone(listener("stopping")), Tone::Warn);
        for bad in [
            desktop("operation_failed", "vacant"),
            occupancy("cleanup_uncertain"),
            listener("failed"),
        ] {
            assert_eq!(bad.1, Tone::Bad, "{}", bad.0);
        }
        // The host reports the same value at the start of a session, which is not idle.
        assert_ne!(
            desktop("verification_pending", "vacant").0,
            desktop("verification_pending", "in_use").0
        );
    }

    #[test]
    fn a_value_this_build_does_not_know_is_shown_cleaned_and_muted() {
        let raw = "brand_new\u{1b}[31m_state\u{202e}";
        let expected = ("brand new[31m state".to_owned(), Tone::Muted);
        assert_eq!(listener(raw), expected);
        assert_eq!(permission(raw), expected);
        assert_eq!(desktop(raw, "vacant"), expected);
        assert_eq!(occupancy(raw), expected);
        // A permission word is not a listener word: nothing is borrowed across fields.
        assert_eq!(listener("granted"), ("granted".to_owned(), Tone::Muted));
    }

    #[test]
    fn the_accessibility_row_is_the_worse_of_accessibility_and_event_posting() {
        let cases = [
            ("granted", "granted", "granted"),
            ("granted", "not_granted", "not_granted"),
            ("not_granted", "granted", "not_granted"),
            ("not_granted", "unknown", "not_granted"),
            ("granted", "unknown", "unknown"),
            ("unknown", "granted", "unknown"),
            ("unknown", "not_granted", "not_granted"),
            ("unknown", "unknown", "unknown"),
            ("granted", "brand_new", "brand_new"),
            ("brand_new", "granted", "brand_new"),
        ];
        for (accessibility, event_posting, shown) in cases {
            assert_eq!(
                input_access(accessibility, event_posting),
                shown,
                "{accessibility} {event_posting}"
            );
        }
    }
}
