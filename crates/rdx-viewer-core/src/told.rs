//! What the person is told of a session's state (the standalone Direct session design,
//! "Failure states and retry" and "Signaling kinds"). A sentence names no device, no
//! address and no key.

use crate::facade::{
    AttemptReason as Reason, EndedReason, FailReason, PathClass, PathInfo, PathWord,
};
use rdx_session::Route as TailscaleRoute;

/// What a host that let this device in and cannot run a session without a WebRTC peer is
/// said to be: `rdx_session::Error::DirectUnavailable`, as a sentence.
pub(crate) const DIRECT_UNAVAILABLE: &str = "That host does not offer Direct sessions.";

/// What clearing a saved host key says of a session that no saved key refused.
pub(crate) const NO_KEY_REFUSED: &str =
    "No key this computer saved refused this host, so no key was cleared.";

/// The UDP port the sentences name. A host whose port is taken answers with another, which
/// the endpoint keeps to itself, so the sentence names the one a firewall rule is made for.
const PORT: u16 = rdx_protocol::PUBLIC_PORT;

/// What is said of an attempt that ended with `reason`. None for an end that is not shown.
/// `keeps_media_inside_tailscale` is the viewer's route setting on a Tailscale-admitted
/// session, which changes what an unanswered attempt means.
pub(crate) fn attempt(reason: Reason, keeps_media_inside_tailscale: bool) -> Option<String> {
    let sentence = match reason {
        Reason::NoHello | Reason::HandshakeTimeout if keeps_media_inside_tailscale => format!(
            "No answer from the host on UDP port {PORT} inside Tailscale. Media is set to stay \
             inside Tailscale: the Tailscale access rules must allow UDP to this host, or the \
             setting must be turned off."
        ),
        Reason::NoHello | Reason::HandshakeTimeout => format!(
            "No answer from the host on UDP port {PORT}. A firewall is probably blocking UDP, \
             or the Tailscale access rules allow only TCP to this host."
        ),
        Reason::LivenessTimeout | Reason::AnswerTimeout | Reason::ClosedByPeer => {
            "The connection to the host stopped.".to_owned()
        }
        Reason::LossStorm | Reason::NoVideo => "The network is losing too many packets.".to_owned(),
        Reason::PathMtu => "The network does not carry packets of this size.".to_owned(),
        Reason::SocketError => "This computer's network connection failed.".to_owned(),
        Reason::DecodeFailure => "This computer could not decode the video.".to_owned(),
        Reason::EncoderFailure => "The host could not encode the video.".to_owned(),
        Reason::InputStalled | Reason::InputLimit => "Input stopped reaching the host.".to_owned(),
        Reason::BindFailed => "The host could not open its UDP port.".to_owned(),
        // The host has a port: it refused the address the viewer offered to send to, which
        // is not among the addresses it signaled or is not on an interface that is up. Two
        // refusals in a row are final.
        Reason::TargetRefused => {
            "The host could not set up the connection for this session. Close the session and \
             connect again."
                .to_owned()
        }
        Reason::Unsupported | Reason::Disabled => {
            "This host does not offer Direct sessions.".to_owned()
        }
        Reason::InvalidOffer | Reason::InvalidAnswer => rdx_words::SESSION_SETUP_ERROR.to_owned(),
        Reason::InternalError => rdx_words::SESSION_INTERNAL_ERROR.to_owned(),
        Reason::RateLimited
        | Reason::SessionEnding
        | Reason::UserStopped
        | Reason::Superseded
        | Reason::RttTooHigh
        | Reason::None => return None,
    };
    Some(sentence)
}

pub(crate) fn failed(reason: FailReason, keeps_media_inside_tailscale: bool) -> Option<String> {
    let sentence = match reason {
        FailReason::Attempt(reason) => return attempt(reason, keeps_media_inside_tailscale),
        FailReason::NoPresentation => "The host did not show its desktop in time.",
        FailReason::NotPermitted => rdx_words::TAILSCALE_NOT_PERMITTED_HINT,
        FailReason::Unauthorized => {
            "The connection was not authorized, or the host is not the selected one."
        }
        FailReason::HostKeyMismatch => {
            "The host did not prove to be the one whose key this computer saved."
        }
        FailReason::HostKeysUnreadable => {
            "This computer's saved host keys cannot be read, so it believes no host over \
             Tailscale."
        }
        FailReason::HostKeysUnprotected => {
            "Another user of this computer could change RDX's folder that holds the saved \
             host keys, so they are not read."
        }
        FailReason::DirectUnavailable => DIRECT_UNAVAILABLE,
        FailReason::Busy => "The host is already in use.",
        FailReason::Unreachable => "The host did not answer.",
        FailReason::TailscaleUnavailable => "This computer's Tailscale could not be asked.",
        FailReason::TailscaleNotRunning => {
            "Tailscale is not running or not signed in on this computer, or its status could \
             not be read. Start Tailscale and sign in."
        }
        FailReason::Protocol => "The host and this viewer do not speak the same protocol.",
        FailReason::Internal => rdx_words::SESSION_INTERNAL_ERROR,
        FailReason::NoBinding => rdx_words::SESSION_SECURITY_BINDING_ERROR,
        FailReason::UnknownDevice => "No device of that name or address was found in Tailscale.",
        FailReason::ThisComputer => rdx_session::THIS_COMPUTER,
        FailReason::NotPaired => "This computer has no saved pairing with a host at that address.",
        FailReason::PairingStore => "This computer's saved pairings could not be opened.",
        FailReason::PairingNotAccepted => {
            "The host did not accept this computer's saved pairing. Forget the pairing on \
             this computer, then pair again with a new code from the host."
        }
        FailReason::TailscaleNotFound => {
            "RDX finds no Tailscale on this computer where it looks for one."
        }
        FailReason::TailscaleRefused => rdx_words::TAILSCALE_REFUSED_HINT,
        FailReason::DeviceNotOwned => {
            "That device and this one must be untagged, unexpired and owned by the same Tailscale user."
        }
        FailReason::DeviceUnclear => {
            "Tailscale's information about that device is conflicting or incomplete."
        }
        FailReason::AppWindowUnavailable => rdx_words::stream::SESSION_UNSUPPORTED,
    };
    Some(sentence.to_owned())
}

/// What is said while a join that failed with `reason` is tried again: the reason's own
/// sentence, and that the session goes on.
pub(crate) fn retrying(reason: FailReason) -> Option<String> {
    failed(reason, false).map(|sentence| format!("{sentence} Trying again."))
}

/// What the pill says of the path media takes (the viewer shell design, "Path"): the word
/// beside the dot and the sentence of its popover. `is_tailscale_session` is how the
/// session was let in, `class` the class of the address media uses, and `tunnel` how the
/// tunnel to the host runs, where that is known. A session that a pairing let in is of the
/// local network whatever its address; media of a Tailscale session that left the tunnel is
/// on the local network; and inside the tunnel the route decides, a relay being the one
/// case the dot is amber for.
pub(crate) fn path(
    is_tailscale_session: bool,
    class: PathClass,
    tunnel: Option<&TailscaleRoute>,
) -> PathInfo {
    let (word, sentence) = match (is_tailscale_session, class, tunnel) {
        (false, _, _) => (
            PathWord::Local,
            "Connected over the local network".to_owned(),
        ),
        (true, PathClass::Wired | PathClass::Wifi | PathClass::Other, _) => {
            (PathWord::Local, "Media over the local network".to_owned())
        }
        (true, PathClass::Tailscale, Some(TailscaleRoute::Direct)) => (
            PathWord::Tailscale,
            format!(
                "{} ({})",
                rdx_words::path_direct(),
                rdx_words::PATH_DIRECT_UDP
            ),
        ),
        (true, PathClass::Tailscale, Some(TailscaleRoute::Relayed { region })) => {
            let region = region.as_ref().map(|region| region.as_str());
            (
                PathWord::Relayed,
                format!(
                    "Relayed via {}: expect higher latency",
                    rdx_words::path_derp_region(region)
                ),
            )
        }
        (true, PathClass::Tailscale, Some(TailscaleRoute::PeerRelay)) => (
            PathWord::Tailscale,
            format!(
                "{} ({} — low-jitter relay)",
                rdx_words::path_peer_relay(),
                rdx_words::PATH_PEER_RELAY_UDP
            ),
        ),
        (true, PathClass::Tailscale, Some(TailscaleRoute::Unknown) | None) => {
            (PathWord::Tailscale, "Media inside Tailscale".to_owned())
        }
    };
    PathInfo { word, sentence }
}

/// What is said of a session that is over. `word` is the sentence of the host's own word,
/// when the host said one (`rdx_session::EndReason::told`).
pub(crate) fn ended(reason: EndedReason, word: Option<&'static str>) -> Option<String> {
    let sentence = match reason {
        EndedReason::Closed => return None,
        EndedReason::HostEnded => "The host ended the session.",
        EndedReason::SignalingLost => "The connection to the host was lost.",
        EndedReason::HostStopped
        | EndedReason::AccessRemoved
        | EndedReason::AccessUnverified
        | EndedReason::LanHostingOff => word?,
    };
    Some(sentence.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::RelayRegion;

    /// The pill's word and sentence for every way media can run, as the shell design's
    /// "Path" has them. The word decides the dot's colour, so a relayed tunnel said as
    /// `Tailscale`, or media that left the tunnel said as inside it, would tell the person
    /// the wrong thing about why a session is slow.
    #[test]
    fn the_path_is_said_by_how_the_session_was_let_in_and_where_its_media_runs() {
        let region = RelayRegion::new("fra");
        let relayed = TailscaleRoute::Relayed { region };
        let unnamed = TailscaleRoute::Relayed { region: None };
        let (unknown, direct) = (TailscaleRoute::Unknown, TailscaleRoute::Direct);
        let peer = TailscaleRoute::PeerRelay;
        let (local, inside, amber) = (PathWord::Local, PathWord::Tailscale, PathWord::Relayed);
        let (lan, tunnel) = (PathClass::Wifi, PathClass::Tailscale);
        let over_lan = "Connected over the local network";
        let left = "Media over the local network";
        let rows = [
            (false, PathClass::Wired, None, local, over_lan),
            (false, tunnel, None, local, over_lan),
            (true, lan, Some(&relayed), local, left),
            (true, PathClass::Other, None, local, left),
            (true, tunnel, None, inside, "Media inside Tailscale"),
            (
                true,
                tunnel,
                Some(&unknown),
                inside,
                "Media inside Tailscale",
            ),
            (
                true,
                tunnel,
                Some(&direct),
                inside,
                "Connected directly over Tailscale (Direct UDP)",
            ),
            (
                true,
                tunnel,
                Some(&relayed),
                amber,
                "Relayed via DERP TCP (fra): expect higher latency",
            ),
            (
                true,
                tunnel,
                Some(&unnamed),
                amber,
                "Relayed via DERP TCP: expect higher latency",
            ),
            (
                true,
                tunnel,
                Some(&peer),
                inside,
                "Relayed through another of your devices (Peer Relay UDP — low-jitter relay)",
            ),
        ];
        for (is_tailscale_session, class, route, word, sentence) in rows {
            let said = path(is_tailscale_session, class, route);
            assert_eq!((said.word, said.sentence.as_str()), (word, sentence));
        }
    }

    #[test]
    fn tailscale_refused_and_not_permitted_include_actionable_hints() {
        let not_permitted = failed(FailReason::NotPermitted, false).unwrap();
        assert_eq!(not_permitted, rdx_words::TAILSCALE_NOT_PERMITTED_HINT);
        assert!(not_permitted.contains("getrdx.io/cap/rdx"));
        assert!(not_permitted.contains("rdx host access"));

        let refused = failed(FailReason::TailscaleRefused, false).unwrap();
        assert_eq!(refused, rdx_words::TAILSCALE_REFUSED_HINT);
        assert!(refused.contains("rdx doctor"));
    }

    #[test]
    fn internal_and_setup_failures_use_plain_sentences_without_internal_codes() {
        let cases = [
            attempt(Reason::InvalidOffer, false),
            attempt(Reason::InvalidAnswer, false),
            attempt(Reason::InternalError, false),
            failed(FailReason::Internal, false),
            failed(FailReason::NoBinding, false),
        ];
        for sentence in cases {
            let text = sentence.expect("failure reason must produce a sentence");
            assert!(!text.contains("RDX error:"), "{text}");
            assert!(!text.contains("invalid_offer"), "{text}");
            assert!(!text.contains("invalid_answer"), "{text}");
            assert!(!text.contains("internal_error"), "{text}");
            assert!(!text.contains("bind the session's keys"), "{text}");
        }
    }
}
