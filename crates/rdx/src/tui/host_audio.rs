//! The interface's half of the setting that decides whether this computer's host shares its
//! sound: what the Host tab says of it, and the question before it is turned off under a
//! viewer.
//!
//! `A` and `/host audio on|off` run `rdx host audio on|off` (`crate::host_audio`), which
//! saves the setting. A host that goes by the setting says in its report whether it shares
//! sound, and the interface reads that word with every read of the host. Only that word
//! says what a running host does: a host whose report has none does not follow the setting,
//! and a host that could not be read is said to be unchecked, never to do either.
//!
//! macOS, Windows and Linux hosts have the setting (Windows and Linux hosts share sound over
//! RDX Direct, the Windows Direct host design §4.10 and docs/direct.md §23.10).
use super::palette::Confirm;
use super::state::State;
use std::time::Duration;

pub use supported::*;

mod supported {
    use super::{Confirm, Duration, State};
    use crate::host_access::rule::REPORT_WAIT;
    use crate::host_audio::Answer;
    use crate::tui::host_status::HostStatus;
    use rdx_session::access::audio::AudioSetting;
    use rdx_session::access::HostAudio;

    /// The saved setting, and what the host of the same read does about it by its own report.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Read {
        pub saved: AudioSetting,
        pub running: Answer,
    }

    #[cfg(test)]
    impl Read {
        /// What a read finds on a computer where the setting was never saved and no host
        /// runs, for the tests of everything else a read of the host carries.
        pub fn off_without_host() -> Self {
            Self {
                saved: AudioSetting::On,
                running: Answer::NoHost,
            }
        }
    }

    /// What the interface knows of the setting from the reads of the host.
    #[derive(Debug, Default)]
    pub struct Sound {
        /// As saved. None until the first read of the host has landed: until then the
        /// setting is neither shown nor changed.
        pub saved: Option<AudioSetting>,
        /// What the host of the last read does about it. None until a read has landed, and
        /// while a host that was only just seen has not yet shown which kind it is.
        pub running: Option<Answer>,
    }

    impl Sound {
        /// A read of the host landed. `seen_for` is since when that host has answered reads
        /// (`settled`).
        pub fn landed(&mut self, read: Read, has_answered: bool, seen_for: Duration) {
            self.saved = Some(read.saved);
            self.running = settled(read.running, has_answered, seen_for);
        }

        /// A host start saves `enabled` before it starts the host, and the tab says so at
        /// once.
        pub fn saving(&mut self, enabled: bool) {
            self.saved = Some(saved_as(enabled));
        }

        /// The command `label` succeeded. If it saved the setting, what was saved is known
        /// now: the read that follows takes a moment, and `A` pressed before it lands must
        /// turn this setting around, not the one before it.
        pub fn remember_saved(&mut self, label: &str) {
            if let Some(enabled) = switch(label) {
                self.saving(enabled);
            }
        }
    }

    fn saved_as(enabled: bool) -> AudioSetting {
        if enabled {
            AudioSetting::On
        } else {
            AudioSetting::Off
        }
    }

    /// What a read is taken for, of a host that has answered reads for `seen_for`, or of
    /// none that answered. A host answers on its control channel a moment before it has
    /// saved its report, and says whether it shares sound only once it has read the
    /// setting. So one that answered is taken for a host that does not follow the setting,
    /// or for one of which nothing is known, only once it had the time the command gives it
    /// (`media_route::settled` has the same rule). None until then.
    pub fn settled(answer: Answer, has_answered: bool, seen_for: Duration) -> Option<Answer> {
        let is_unproven = !matches!(answer, Answer::NoHost | Answer::Follows(_));
        let may_be_saving = has_answered && is_unproven;
        (!may_be_saving || seen_for >= REPORT_WAIT).then_some(answer)
    }

    /// The label of the command that saves `enabled`, which is also how a finished command
    /// is known for the switch.
    pub fn label(enabled: bool) -> &'static str {
        if enabled {
            "host audio on"
        } else {
            "host audio off"
        }
    }

    /// What the command `label` saves, when it is the switch.
    fn switch(label: &str) -> Option<bool> {
        [true, false]
            .into_iter()
            .find(|enabled| self::label(*enabled) == label)
    }

    /// The Host tab's words for the setting, short enough for its narrowest value column.
    /// `saved` is the saved setting, None until it has been read. `running` is what the
    /// running host does about it, None while that is not settled. Of a host that does not
    /// follow the setting, that is older, or that could not be checked, the words say so in
    /// place of what it does, and a word of the host's report that does not say what is
    /// saved is a host that has not confirmed the setting, as the command says of it.
    pub fn words(saved: Option<AudioSetting>, running: Option<Answer>) -> &'static str {
        use AudioSetting::{Off, On, Unreadable};
        use HostAudio::{Off as Silent, On as Sharing};
        let (Some(saved), Some(running)) = (saved, running) else {
            return "checking…";
        };
        match (saved, running) {
            (On, Answer::NoHost) => "shared at the next start",
            (Off, Answer::NoHost) => "not shared at the next start",
            (Unreadable, Answer::NoHost) => "not readable, so off at the next start",
            (On, Answer::Follows(Sharing)) => "shared",
            (Off, Answer::Follows(Silent)) => "not shared",
            (Unreadable, Answer::Follows(Silent)) => "not readable, so not shared",
            (On, Answer::Follows(Silent)) => "saved on, host has not confirmed",
            (Off, Answer::Follows(Sharing)) => "saved off, host has not confirmed",
            (Unreadable, Answer::Follows(Sharing)) => "not readable, host has not confirmed",
            (On, Answer::NotFollowed) => "saved on, host does not follow",
            (Off, Answer::NotFollowed) => "saved off, host does not follow",
            (Unreadable, Answer::NotFollowed) => "not readable, host does not follow",
            (On, Answer::Older) => "saved on, older host does not follow",
            (Off, Answer::Older) => "saved off, older host does not follow",
            (Unreadable, Answer::Older) => "not readable, older host does not follow",
            (On, Answer::Unknown) => "saved on, running host not checked",
            (Off, Answer::Unknown) => "saved off, running host not checked",
            (Unreadable, Answer::Unknown) => "not readable, running host not checked",
        }
    }

    /// What `/host audio` says in the notice, for a window too short to hold the tab's
    /// line: what `rdx host audio` prints, from the same two reads.
    pub fn shown(saved: Option<AudioSetting>, running: Option<Answer>) -> String {
        match (saved, running) {
            (Some(saved), Some(running)) => crate::host_audio::shown_line(saved, running),
            _ => "Sound sharing: checking…".to_owned(),
        }
    }

    /// What the question says of a host that follows the setting and reports a viewer.
    const CONNECTED: &str = "A viewer is connected. If it asked for sound, it stops hearing this computer within about two seconds. Its session goes on.";

    /// Whether the question `card` is certain that sound stops, not that it may: the
    /// question that names both settings says no more than its two halves do.
    pub fn is_definite(card: &Confirm) -> bool {
        card.body == CONNECTED
    }

    /// What the question says of a host that reports a viewer, by what that host does
    /// about the setting. None where no sound can stop: the host does not follow the
    /// setting, or already shares none. A host of which that is not known may follow the
    /// setting, so the question is asked, and says only that the sound may stop.
    fn viewer_at_stake(running: Option<Answer>) -> Option<&'static str> {
        const UNCHECKED: &str = "A viewer is connected, and the host could not be checked. If it asked for sound, that may stop within about two seconds. Its session goes on.";
        match running {
            Some(Answer::NotFollowed | Answer::Older | Answer::Follows(HostAudio::Off)) => None,
            Some(Answer::Follows(HostAudio::On)) => Some(CONNECTED),
            Some(Answer::Unknown | Answer::NoHost) | None => Some(UNCHECKED),
        }
    }

    /// The card that asks before sound sharing is turned off while a viewer is connected or
    /// may be: a host that follows the setting stops sending the sound of its open sessions
    /// as soon as it has read the setting. None where no sound can stop: no host runs, or
    /// the host reported that it has no viewer (and see `viewer_at_stake`). A host that was
    /// not read yet, or did not answer, may follow the setting and have a viewer, so the
    /// card asks as if it did.
    pub fn confirm_off(state: &State) -> Option<Confirm> {
        const UNREAD: &str = "The host was not read, so a viewer may be connected. If it asked for sound, that may stop within about two seconds. Its session goes on.";
        let body = match &state.host {
            HostStatus::NotHosting => return None,
            HostStatus::Checking | HostStatus::Unreachable(_) => UNREAD,
            HostStatus::Hosting(info) => {
                if !info.has_viewer() {
                    return None;
                }
                viewer_at_stake(state.sound.running)?
            }
        };
        Some(Confirm {
            title: "Turn sound sharing off?",
            body,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const ANSWERS: [Answer; 6] = [
            Answer::NoHost,
            Answer::Follows(HostAudio::On),
            Answer::Follows(HostAudio::Off),
            Answer::NotFollowed,
            Answer::Older,
            Answer::Unknown,
        ];

        /// The words name sound as shared or not shared in effect only for a host whose
        /// report agrees with what is saved. Of a host that does not follow the setting,
        /// that is older, or that could not be checked, they say so in place of what it
        /// does, with no host they say what the next start reads, and every one of them
        /// fits the narrowest value column whole.
        #[test]
        fn the_words_say_sound_in_effect_only_for_a_host_that_reports_it() {
            const NARROWEST: usize = 40;
            for saved in [
                AudioSetting::On,
                AudioSetting::Off,
                AudioSetting::Unreadable,
            ] {
                let reported = if saved.shares() {
                    HostAudio::On
                } else {
                    HostAudio::Off
                };
                for running in ANSWERS {
                    let said = words(Some(saved), Some(running));
                    assert!(said.chars().count() <= NARROWEST, "{said}");
                    let in_effect = !said.contains("next start")
                        && !said.contains("host")
                        && !said.contains("checking");
                    let agrees = running == Answer::Follows(reported);
                    assert_eq!(in_effect, agrees, "{saved:?} {running:?}: {said}");
                    // A host whose word is the other one has confirmed nothing, as the
                    // command says of it. The words do not promise that it will.
                    let disagrees = matches!(running, Answer::Follows(_)) && !agrees;
                    let is_unconfirmed = said.ends_with("host has not confirmed");
                    assert_eq!(is_unconfirmed, disagrees, "{saved:?} {running:?}: {said}");
                    // With no host the words are what the next start reads.
                    let is_next = said.ends_with("at the next start");
                    assert_eq!(is_next, running == Answer::NoHost, "{saved:?}: {said}");
                }
            }
            // A saved setting reads as what it says; one that cannot be read is off.
            assert_eq!(
                words(Some(AudioSetting::On), Some(Answer::NoHost)),
                "shared at the next start"
            );
            assert_eq!(
                words(Some(AudioSetting::Unreadable), Some(Answer::NoHost)),
                "not readable, so off at the next start"
            );
            // Before the first read, and while a host has not shown which kind it is.
            assert_eq!(words(None, Some(Answer::NoHost)), "checking…");
            assert_eq!(words(Some(AudioSetting::On), None), "checking…");
        }

        /// A host that only just answered may still be saving its report: it is not yet
        /// called a host that does not follow the setting, or one that could not be
        /// checked. What needs no report is said at once.
        #[test]
        fn a_host_that_only_just_answered_is_not_yet_said_to_ignore_the_setting() {
            let early = REPORT_WAIT - Duration::from_millis(1);
            for answer in [Answer::NotFollowed, Answer::Older, Answer::Unknown] {
                assert_eq!(settled(answer, true, early), None, "{answer:?}");
                assert_eq!(settled(answer, true, REPORT_WAIT), Some(answer));
            }
            for answer in [Answer::NoHost, Answer::Follows(HostAudio::On)] {
                assert_eq!(settled(answer, true, Duration::ZERO), Some(answer));
            }
            // A host that did not answer has no report to wait for.
            assert_eq!(
                settled(Answer::Unknown, false, Duration::ZERO),
                Some(Answer::Unknown)
            );
        }

        /// A command that saved the setting is known for it by its label, so `A` pressed
        /// before the read lands turns around what was just saved, and no other command
        /// changes what the tab believes.
        #[test]
        fn only_the_switch_that_succeeded_changes_what_is_known_to_be_saved() {
            let mut sound = Sound::default();
            sound.remember_saved("host audio off");
            assert_eq!(sound.saved, Some(AudioSetting::Off));
            sound.remember_saved("host audio on");
            assert_eq!(sound.saved, Some(AudioSetting::On));
            sound.remember_saved("host lan off");
            sound.remember_saved("host detach");
            assert_eq!(sound.saved, Some(AudioSetting::On));
        }
    }
}
