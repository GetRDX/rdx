//! The interface's half of the setting that keeps the media of Tailscale sessions inside
//! Tailscale: what the Host tab says of it.
//!
//! `M` and `/host media inside-tailscale on|off` run `rdx host media inside-tailscale
//! on|off` (`crate::host_media`), which saves the setting. A host that goes by the setting
//! says in its report which route it gives, and the interface reads that word with every
//! read of the host. Only that word says a route of a running host: a host whose report
//! has none does not follow the setting, and a host that could not be read is said to be
//! unchecked, never to do either.
//!
//! The setting routes media and changes nobody's access, so nothing is asked before it is
//! switched: no session ends by it. LAN hosting is another setting, with its own line.
use crate::host_access::rule::REPORT_WAIT;
use crate::host_media::Answer;
use rdx_session::access::media::MediaRoute;
use rdx_session::access::MediaState;
use std::time::Duration;

/// The saved setting, and what the host of the same read does about it by its own report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub saved: MediaRoute,
    pub running: Answer,
}

#[cfg(test)]
impl Read {
    /// What a read finds on a computer where the setting was never saved and no host runs,
    /// for the tests of everything else a read of the host carries.
    pub fn off_without_host() -> Self {
        Self {
            saved: MediaRoute::Any,
            running: Answer::NoHost,
        }
    }
}

/// What a read is taken for, of a host that has answered reads for `seen_for`, or of none
/// that answered. A host answers on its control channel a moment before it has saved its
/// report, and says which route it gives only once it has read the setting. So one that
/// answered is taken for a host that does not follow the setting, or for one of which
/// nothing is known, only once it had the time the command gives it (`lan_hosting::settled`
/// has the same rule). None until then.
pub fn settled(answer: Answer, has_answered: bool, seen_for: Duration) -> Option<Answer> {
    let is_unproven = !matches!(answer, Answer::NoHost | Answer::Follows(_));
    let may_be_saving = has_answered && is_unproven;
    (!may_be_saving || seen_for >= REPORT_WAIT).then_some(answer)
}

/// What `M` saves: on over a setting that is off, and off over one that is on. A setting
/// that cannot be read is saved as on, which is what a host takes it for: saving it again
/// is what repairs it, and the repair must not be what lets media out.
pub fn toggled(saved: MediaRoute) -> bool {
    saved != MediaRoute::InsideTailscale
}

/// The setting that saving `enabled` leaves, which a host start that came with the flag
/// shows on the Host tab at once.
pub fn saved_as(enabled: bool) -> MediaRoute {
    if enabled {
        MediaRoute::InsideTailscale
    } else {
        MediaRoute::Any
    }
}

/// The Host tab's words for the setting, short enough for its narrowest value column.
/// `saved` is the saved setting, None until it has been read. `running` is what the running
/// host does about it, None while that is not settled. A word of the host's report that
/// does not say what is saved is a host that has not confirmed the setting, as the command
/// says of it: the host may be about to apply it, or may be failing to, and the words
/// promise neither.
pub fn words(saved: Option<MediaRoute>, running: Option<Answer>) -> &'static str {
    use MediaRoute::{Any, InsideTailscale, Unreadable};
    use MediaState::Inside;
    let (Some(saved), Some(running)) = (saved, running) else {
        return "checking…";
    };
    match (saved, running) {
        (InsideTailscale, Answer::NoHost) => "saved: kept inside Tailscale",
        (Any, Answer::NoHost) => "saved: may use LAN addresses",
        (Unreadable, Answer::NoHost) => "not readable, so kept inside Tailscale",
        (InsideTailscale, Answer::Follows(Inside)) => "kept inside Tailscale",
        (Any, Answer::Follows(MediaState::Any)) => "may use LAN addresses",
        (Unreadable, Answer::Follows(Inside)) => "not readable, so kept inside Tailscale",
        (InsideTailscale, Answer::Follows(_)) => "kept inside, host has not confirmed",
        (Any, Answer::Follows(_)) => "may use LAN, host has not confirmed",
        (Unreadable, Answer::Follows(_)) => "not readable, host has not confirmed",
        (InsideTailscale, Answer::NotFollowed) => "kept inside, host does not follow",
        (Any, Answer::NotFollowed) => "may use LAN, host does not follow",
        (Unreadable, Answer::NotFollowed) => "not readable, host does not follow",
        (InsideTailscale, Answer::Older) => "kept inside, older host does not follow",
        (Any, Answer::Older) => "may use LAN, older host does not follow",
        (Unreadable, Answer::Older) => "not readable, older host does not follow",
        (InsideTailscale, Answer::Unknown) => "kept inside, running host not checked",
        (Any, Answer::Unknown) => "may use LAN, running host not checked",
        (Unreadable, Answer::Unknown) => "not readable, running host not checked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MediaRoute::{Any, InsideTailscale, Unreadable};

    /// The words name a route as the running host's own only for a word of its report
    /// that agrees with what is saved. Of a host that does not follow the setting, that is
    /// older, or that could not be checked, they say so in place of a route in effect, and
    /// every one of them fits the narrowest value column whole.
    #[test]
    fn the_words_say_a_route_in_effect_only_for_a_host_that_reports_it() {
        const NARROWEST: usize = 40;
        let in_effect = ["kept inside Tailscale", "may use LAN addresses"];
        let answers = [
            Answer::NoHost,
            Answer::Follows(MediaState::Inside),
            Answer::Follows(MediaState::Any),
            Answer::NotFollowed,
            Answer::Older,
            Answer::Unknown,
        ];
        for saved in [InsideTailscale, Any, Unreadable] {
            for running in answers {
                let said = words(Some(saved), Some(running));
                assert!(said.chars().count() <= NARROWEST, "{said}");
                let agrees = running == Answer::Follows(saved.reported());
                let says_in_effect = in_effect.contains(&said)
                    || (saved == Unreadable && said.ends_with("so kept inside Tailscale"));
                let is_expected = agrees || (saved == Unreadable && running == Answer::NoHost);
                assert_eq!(says_in_effect, is_expected, "{saved:?} {running:?}: {said}");
                // A host whose word is the other one has confirmed nothing, as the command
                // says of it. The words do not promise that it will.
                let disagrees = matches!(running, Answer::Follows(_)) && !agrees;
                let is_unconfirmed = said.ends_with("host has not confirmed");
                assert_eq!(is_unconfirmed, disagrees, "{saved:?} {running:?}: {said}");
            }
        }
        // Before the first read, and while a host has not shown which kind it is.
        assert_eq!(words(None, Some(Answer::NoHost)), "checking…");
        assert_eq!(words(Some(Any), None), "checking…");
    }

    /// A host that only just answered may still be saving its report or reading the
    /// setting: it is not yet called a host that does not follow it.
    #[test]
    fn a_host_that_only_just_answered_is_not_yet_said_to_ignore_the_setting() {
        let early = REPORT_WAIT - Duration::from_millis(1);
        for answer in [Answer::NotFollowed, Answer::Older, Answer::Unknown] {
            assert_eq!(settled(answer, true, early), None, "{answer:?}");
            assert_eq!(settled(answer, true, REPORT_WAIT), Some(answer));
        }
        for answer in [Answer::NoHost, Answer::Follows(MediaState::Any)] {
            assert_eq!(settled(answer, true, Duration::ZERO), Some(answer));
        }
        assert_eq!(
            settled(Answer::Unknown, false, Duration::ZERO),
            Some(Answer::Unknown)
        );
    }

    /// The key turns the saved setting around, and never saves off over a setting that
    /// cannot be read: a host takes that for on.
    #[test]
    fn the_key_never_turns_an_unreadable_setting_off() {
        assert!(toggled(Any));
        assert!(toggled(Unreadable));
        assert!(!toggled(InsideTailscale));
    }
}
