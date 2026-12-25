//! Parses `rdx host [up|down] [flags]` into one lifecycle request.
//!
//! `--detach` hosts in the background until sign-out or restart. `--daemon`
//! (alias `--install`) also starts hosting at every sign-in. `--daemon-remove`
//! (alias `--uninstall`) stops hosting and removes that startup registration. On Windows
//! `--daemon --elevated` registers that startup to run with administrator rights, and
//! `--daemon --no-elevated` back without them; a later `--daemon` keeps the choice.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Foreground,
    Detach,
    Daemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Start {
        start: Start,
        /// `Some` when `--lan` or `--no-lan` was given.
        lan: Option<bool>,
        /// `Some` when `--media-inside-tailscale` or `--no-media-inside-tailscale` was
        /// given.
        media_inside_tailscale: Option<bool>,
        /// `Some` when `--audio` or `--no-audio` was given.
        audio: Option<bool>,
        /// `Some` when `--mic` or `--no-mic` was given.
        mic: Option<bool>,
        qr: bool,
        /// `Some` when `--elevated` or `--no-elevated` was given, which only a sign-in start
        /// takes.
        elevated: Option<bool>,
    },
    Down {
        remove_daemon: bool,
    },
    /// `--daemon --unattended`, which is planned but not implemented.
    Unattended,
}

const INVALID: &str = "Invalid arguments. Run rdx --help for supported commands.";

#[derive(Default)]
struct Flags {
    detach: bool,
    daemon: bool,
    remove_daemon: bool,
    unattended: bool,
    qr: bool,
    lan: Option<bool>,
    media_inside_tailscale: Option<bool>,
    audio: Option<bool>,
    mic: Option<bool>,
    elevated: Option<bool>,
}

const MEDIA_ON: &str = "--media-inside-tailscale";
const MEDIA_OFF: &str = "--no-media-inside-tailscale";

const LAN_ONCE: &str = "Use either --lan or --no-lan once.";
const MEDIA_ONCE: &str = "Use either --media-inside-tailscale or --no-media-inside-tailscale once.";
const AUDIO_ONCE: &str = "Use either --audio or --no-audio once.";
const MIC_ONCE: &str = "Use either --mic or --no-mic once.";

/// Takes one flag of a pair that says on or off for a saved setting. The pair is given
/// once: a second flag of it is answered with `once`.
fn choose(choice: &mut Option<bool>, is_on: bool, once: &'static str) -> Result<(), &'static str> {
    if choice.is_some() {
        return Err(once);
    }
    *choice = Some(is_on);
    Ok(())
}

impl Flags {
    fn read(words: &[&str]) -> Result<Self, &'static str> {
        let mut flags = Self::default();
        for word in words {
            let seen = match *word {
                "--detach" => std::mem::replace(&mut flags.detach, true),
                "--daemon" | "--install" => std::mem::replace(&mut flags.daemon, true),
                "--daemon-remove" | "--uninstall" => {
                    std::mem::replace(&mut flags.remove_daemon, true)
                }
                "--unattended" => std::mem::replace(&mut flags.unattended, true),
                "--qr" => std::mem::replace(&mut flags.qr, true),
                "--lan" | "--no-lan" => {
                    choose(&mut flags.lan, *word == "--lan", LAN_ONCE)?;
                    false
                }
                MEDIA_ON | MEDIA_OFF => {
                    let choice = &mut flags.media_inside_tailscale;
                    choose(choice, *word == MEDIA_ON, MEDIA_ONCE)?;
                    false
                }
                "--audio" | "--no-audio" => {
                    choose(&mut flags.audio, *word == "--audio", AUDIO_ONCE)?;
                    false
                }
                "--mic" | "--no-mic" => {
                    choose(&mut flags.mic, *word == "--mic", MIC_ONCE)?;
                    false
                }
                "--elevated" | "--no-elevated" => {
                    let once = rdx_words::host::ELEVATED_ONCE;
                    choose(&mut flags.elevated, *word == "--elevated", once)?;
                    false
                }
                _ => return Err(INVALID),
            };
            if seen {
                return Err(INVALID);
            }
        }
        Ok(flags)
    }

    /// Whether a flag saves a host setting before the start it comes with.
    fn saves_setting(&self) -> bool {
        self.lan.is_some()
            || self.media_inside_tailscale.is_some()
            || self.audio.is_some()
            || self.mic.is_some()
    }

    fn starts(&self) -> bool {
        self.detach
            || self.daemon
            || self.unattended
            || self.qr
            || self.saves_setting()
            || self.elevated.is_some()
    }
}

/// Parses the words after `host`. `None` leaves the words to the other host commands
/// (`allow-firewall`, `status`, `reset`).
pub fn parse(words: &[&str]) -> Option<Result<Host, &'static str>> {
    let is_verb = |word: &&str| matches!(*word, "up" | "down");
    if words
        .first()
        .is_some_and(|first| !first.starts_with('-') && !is_verb(first))
    {
        return None;
    }
    let verbs: Vec<_> = words.iter().copied().filter(is_verb).collect();
    let flags: Vec<_> = words
        .iter()
        .copied()
        .filter(|word| !is_verb(word))
        .collect();
    Some(match verbs.as_slice() {
        [] | [_] => Flags::read(&flags).and_then(|flags| request(verbs.first().copied(), &flags)),
        _ => Err(INVALID),
    })
}

fn request(verb: Option<&str>, flags: &Flags) -> Result<Host, &'static str> {
    let stopping = verb == Some("down") || (verb.is_none() && flags.remove_daemon);
    if stopping {
        if flags.starts() {
            return Err(if flags.elevated.is_some() {
                rdx_words::host::ELEVATED_DAEMON_ONLY
            } else if flags.lan.is_some() {
                "Invalid arguments. --lan and --no-lan apply to rdx host up."
            } else if flags.media_inside_tailscale.is_some() {
                "Invalid arguments. --media-inside-tailscale and --no-media-inside-tailscale apply to rdx host up."
            } else if flags.audio.is_some() {
                "Invalid arguments. --audio and --no-audio apply to rdx host up."
            } else if flags.mic.is_some() {
                "Invalid arguments. --mic and --no-mic apply to rdx host up."
            } else {
                "Invalid arguments. --detach, --daemon, and --qr apply to rdx host up; rdx host down stops hosting."
            });
        }
        return Ok(Host::Down {
            remove_daemon: flags.remove_daemon,
        });
    }
    if flags.remove_daemon {
        return Err("Invalid arguments. --daemon-remove applies to rdx host down.");
    }
    if flags.unattended {
        // Only the exact planned form is recognized; everything else stays an error.
        return if flags.daemon
            && !flags.detach
            && !flags.qr
            && !flags.saves_setting()
            && flags.elevated.is_none()
        {
            Ok(Host::Unattended)
        } else {
            Err(INVALID)
        };
    }
    let start = match (flags.detach, flags.daemon) {
        (_, true) => Start::Daemon,
        (true, false) => Start::Detach,
        (false, false) => Start::Foreground,
    };
    if flags.elevated.is_some() && start != Start::Daemon {
        return Err(rdx_words::host::ELEVATED_DAEMON_ONLY);
    }
    Ok(Host::Start {
        start,
        lan: flags.lan,
        media_inside_tailscale: flags.media_inside_tailscale,
        audio: flags.audio,
        mic: flags.mic,
        qr: flags.qr,
        elevated: flags.elevated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(start: Start) -> Option<Result<Host, &'static str>> {
        Some(Ok(Host::Start {
            start,
            lan: None,
            media_inside_tailscale: None,
            audio: None,
            mic: None,
            qr: false,
            elevated: None,
        }))
    }

    #[test]
    fn bare_host_and_up_start_in_the_foreground() {
        assert_eq!(parse(&[]), start(Start::Foreground));
        assert_eq!(parse(&["up"]), start(Start::Foreground));
    }

    #[test]
    fn detach_and_daemon_are_accepted_with_or_without_up() {
        for words in [&["--detach"][..], &["up", "--detach"]] {
            assert_eq!(parse(words), start(Start::Detach), "{words:?}");
        }
        for words in [
            &["--daemon"][..],
            &["up", "--daemon"],
            &["--install"],
            &["up", "--install"],
            &["--detach", "--daemon"],
            &["up", "--daemon", "--detach"],
        ] {
            assert_eq!(parse(words), start(Start::Daemon), "{words:?}");
        }
    }

    #[test]
    fn daemon_removal_is_a_stop_request() {
        let removal = Some(Ok(Host::Down {
            remove_daemon: true,
        }));
        for words in [
            &["--daemon-remove"][..],
            &["down", "--daemon-remove"],
            &["down", "--uninstall"],
            &["--uninstall"],
        ] {
            assert_eq!(parse(words), removal, "{words:?}");
        }
        assert_eq!(
            parse(&["down"]),
            Some(Ok(Host::Down {
                remove_daemon: false
            }))
        );
    }

    #[test]
    fn start_flags_are_rejected_when_stopping_and_removal_when_starting() {
        for words in [
            &["down", "--detach"][..],
            &["down", "--daemon"],
            &["down", "--install"],
            &["down", "--qr"],
            &["down", "--no-lan"],
            &["--daemon-remove", "--detach"],
            &["up", "--daemon-remove"],
            &["up", "--uninstall"],
        ] {
            assert!(matches!(parse(words), Some(Err(_))), "{words:?}");
        }
    }

    #[test]
    fn repeated_and_unknown_flags_are_rejected() {
        for words in [
            &["--detach", "--detach"][..],
            &["--daemon", "--install"],
            &["up", "--qr", "--qr"],
            &["up", "--json"],
            &["up", "extra"],
            &["down", "--uninstall", "--daemon-remove"],
            &["up", "down"],
            &["up", "--detach", "up"],
        ] {
            assert!(matches!(parse(words), Some(Err(_))), "{words:?}");
        }
    }

    #[test]
    fn lan_flags_apply_to_every_start_mode() {
        let with_lan = |start, lan| {
            Some(Ok(Host::Start {
                start,
                lan: Some(lan),
                media_inside_tailscale: None,
                audio: None,
                mic: None,
                qr: false,
                elevated: None,
            }))
        };
        assert_eq!(
            parse(&["up", "--no-lan"]),
            with_lan(Start::Foreground, false)
        );
        assert_eq!(parse(&["--no-lan"]), with_lan(Start::Foreground, false));
        assert_eq!(parse(&["--lan", "up"]), with_lan(Start::Foreground, true));
        assert_eq!(
            parse(&["up", "--no-lan", "--install"]),
            with_lan(Start::Daemon, false)
        );
        assert_eq!(
            parse(&["--install", "--lan"]),
            with_lan(Start::Daemon, true)
        );
        assert_eq!(
            parse(&["--detach", "--no-lan"]),
            with_lan(Start::Detach, false)
        );
        for invalid in [
            &["up", "--lan", "--no-lan"][..],
            &["--no-lan", "--no-lan"],
            &["down", "--no-lan"],
            &["up", "--install", "--unattended", "--no-lan"],
        ] {
            assert!(matches!(parse(invalid), Some(Err(_))), "{invalid:?}");
        }
    }

    /// The flags that save the media route setting come with every start mode, beside the
    /// LAN flags or without them, and with nothing that stops a host.
    #[test]
    fn media_route_flags_apply_to_every_start_mode_and_to_no_stop() {
        let with = |start, lan, media| {
            Some(Ok(Host::Start {
                start,
                lan,
                media_inside_tailscale: Some(media),
                audio: None,
                mic: None,
                qr: false,
                elevated: None,
            }))
        };
        for (words, expected) in [
            (
                &["up", "--media-inside-tailscale"][..],
                with(Start::Foreground, None, true),
            ),
            (
                &["--no-media-inside-tailscale"],
                with(Start::Foreground, None, false),
            ),
            (
                &["--detach", "--media-inside-tailscale", "--no-lan"],
                with(Start::Detach, Some(false), true),
            ),
            (
                &["--no-media-inside-tailscale", "--daemon", "--lan"],
                with(Start::Daemon, Some(true), false),
            ),
        ] {
            assert_eq!(parse(words), expected, "{words:?}");
        }
        for invalid in [
            &[
                "up",
                "--media-inside-tailscale",
                "--no-media-inside-tailscale",
            ][..],
            &["--media-inside-tailscale", "--media-inside-tailscale"],
            &["down", "--media-inside-tailscale"],
            &["--daemon-remove", "--no-media-inside-tailscale"],
            &[
                "up",
                "--install",
                "--unattended",
                "--media-inside-tailscale",
            ],
        ] {
            assert!(matches!(parse(invalid), Some(Err(_))), "{invalid:?}");
        }
    }

    /// The flags that save the sound setting come with every start mode, beside the other
    /// setting flags or without them, and with nothing that stops a host.
    #[test]
    fn audio_flags_apply_to_every_start_mode_and_to_no_stop() {
        let with = |start, lan, media, audio| {
            Some(Ok(Host::Start {
                start,
                lan,
                media_inside_tailscale: media,
                audio: Some(audio),
                mic: None,
                qr: false,
                elevated: None,
            }))
        };
        for (words, expected) in [
            (
                &["up", "--audio"][..],
                with(Start::Foreground, None, None, true),
            ),
            (&["--no-audio"], with(Start::Foreground, None, None, false)),
            (
                &["--detach", "--no-audio", "--no-lan"],
                with(Start::Detach, Some(false), None, false),
            ),
            (
                &["--audio", "--daemon", "--media-inside-tailscale", "--lan"],
                with(Start::Daemon, Some(true), Some(true), true),
            ),
        ] {
            assert_eq!(parse(words), expected, "{words:?}");
        }
        for invalid in [
            &["up", "--audio", "--no-audio"][..],
            &["--audio", "--audio"],
            &["--no-audio", "--no-audio"],
            &["down", "--audio"],
            &["down", "--no-audio"],
            &["--daemon-remove", "--no-audio"],
            &["up", "--install", "--unattended", "--no-audio"],
        ] {
            assert!(matches!(parse(invalid), Some(Err(_))), "{invalid:?}");
        }
    }

    /// The refusal of a flag that comes with a stop names that flag, and the flag given
    /// twice is told to be given once.
    #[test]
    fn audio_flags_say_what_is_wrong_with_them() {
        assert_eq!(
            parse(&["up", "--audio", "--no-audio"]),
            Some(Err("Use either --audio or --no-audio once."))
        );
        assert_eq!(
            parse(&["down", "--no-audio"]),
            Some(Err(
                "Invalid arguments. --audio and --no-audio apply to rdx host up."
            ))
        );
    }

    /// `--mic` and `--no-mic` apply to every start mode, at most once, and never to a stop.
    #[test]
    fn mic_flags_apply_to_every_start_mode_and_to_no_stop() {
        let with = |start, mic| {
            Some(Ok(Host::Start {
                start,
                lan: None,
                media_inside_tailscale: None,
                audio: None,
                mic: Some(mic),
                qr: false,
                elevated: None,
            }))
        };
        assert_eq!(parse(&["up", "--mic"]), with(Start::Foreground, true));
        assert_eq!(parse(&["--no-mic"]), with(Start::Foreground, false));
        assert_eq!(parse(&["--detach", "--no-mic"]), with(Start::Detach, false));
        assert_eq!(parse(&["--daemon", "--mic"]), with(Start::Daemon, true));
        assert_eq!(
            parse(&["up", "--mic", "--no-mic"]),
            Some(Err("Use either --mic or --no-mic once."))
        );
        assert_eq!(
            parse(&["down", "--no-mic"]),
            Some(Err(
                "Invalid arguments. --mic and --no-mic apply to rdx host up."
            ))
        );
        for invalid in [
            &["--mic", "--mic"][..],
            &["--daemon-remove", "--mic"],
            &["up", "--install", "--unattended", "--no-mic"],
        ] {
            assert!(matches!(parse(invalid), Some(Err(_))), "{invalid:?}");
        }
    }

    /// The choice of administrator rights belongs to sign-in startup alone: it comes with
    /// `--daemon` (and its alias), beside the setting flags, once, and with nothing else.
    #[test]
    fn elevation_flags_apply_only_to_a_sign_in_start() {
        let daemon = |lan, elevated| {
            Some(Ok(Host::Start {
                start: Start::Daemon,
                lan,
                media_inside_tailscale: None,
                audio: None,
                mic: None,
                qr: false,
                elevated: Some(elevated),
            }))
        };
        for (words, expected) in [
            (&["--daemon", "--elevated"][..], daemon(None, true)),
            (&["up", "--elevated", "--install"], daemon(None, true)),
            (&["--no-elevated", "--daemon"], daemon(None, false)),
            (
                &["--detach", "--daemon", "--no-lan", "--elevated"],
                daemon(Some(false), true),
            ),
        ] {
            assert_eq!(parse(words), expected, "{words:?}");
        }
        let daemon_only = Some(Err(rdx_words::host::ELEVATED_DAEMON_ONLY));
        for words in [
            &["--elevated"][..],
            &["up", "--no-elevated"],
            &["--detach", "--elevated"],
            &["down", "--elevated"],
            &["--daemon-remove", "--no-elevated"],
            &["down", "--uninstall", "--elevated"],
        ] {
            assert_eq!(parse(words), daemon_only, "{words:?}");
        }
        let once = Some(Err(rdx_words::host::ELEVATED_ONCE));
        for words in [
            &["--daemon", "--elevated", "--no-elevated"][..],
            &["--daemon", "--elevated", "--elevated"],
        ] {
            assert_eq!(parse(words), once, "{words:?}");
        }
        assert_eq!(
            parse(&["--daemon", "--unattended", "--elevated"]),
            Some(Err(INVALID))
        );
    }

    #[test]
    fn qr_is_opt_in() {
        assert_eq!(
            parse(&["up", "--qr"]),
            Some(Ok(Host::Start {
                start: Start::Foreground,
                lan: None,
                media_inside_tailscale: None,
                audio: None,
                mic: None,
                qr: true,
                elevated: None,
            }))
        );
    }

    #[test]
    fn unattended_is_recognized_only_with_the_daemon_flag() {
        for words in [
            &["up", "--install", "--unattended"][..],
            &["up", "--unattended", "--install"],
            &["--install", "--unattended"],
            &["--daemon", "--unattended"],
        ] {
            assert_eq!(parse(words), Some(Ok(Host::Unattended)), "{words:?}");
        }
        for words in [
            &["up", "--unattended"][..],
            &["--detach", "--unattended"],
            &["--detach", "--daemon", "--unattended"],
        ] {
            assert!(matches!(parse(words), Some(Err(_))), "{words:?}");
        }
    }

    #[test]
    fn other_host_commands_are_left_to_the_caller() {
        for words in [
            &["allow-firewall"][..],
            &["status", "example"],
            &["reset"],
            &["reset", "--force"],
        ] {
            assert_eq!(parse(words), None, "{words:?}");
        }
    }
}
