//! Parses what follows `rdx join` into one request: a target to open the RDX app for, or
//! `--listen`. A target is a Tailscale name or the LAN address `rdx host` shows, and never
//! starts with a hyphen. `--display` comes at most once, before or after the target, and
//! `--listen` takes nothing else. Every join opens the RDX app, so `--viewer` is refused in
//! words of its own.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Join {
    /// `rdx join --listen`, which joins each host it chooses in the RDX app.
    Listen,
    /// `rdx join <target>`, with `--display <n>` the place of the display to start on in the
    /// host's first list, 1 to 16.
    Target { target: String, display: Option<u8> },
}

/// Why `words` are no join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A `--viewer`, which no join takes (`rdx_words::NO_VIEWER_CHOICE`).
    ViewerChoice,
    /// Anything else that is not a join.
    Invalid,
}

/// What `words` ask for, the words after `join`.
pub fn parse(words: &[&str]) -> Result<Join, Refusal> {
    if words.contains(&"--viewer") {
        return Err(Refusal::ViewerChoice);
    }
    let (mut target, mut display, mut listen) = (None, None, None);
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let slot_was_empty = match *word {
            "--display" => {
                let place = words.next().and_then(|word| display_named(word));
                display.replace(place.ok_or(Refusal::Invalid)?).is_none()
            }
            "--listen" => listen.replace(()).is_none(),
            _ => target.replace(*word).is_none(),
        };
        if !slot_was_empty {
            return Err(Refusal::Invalid);
        }
    }
    if listen.is_some() {
        return match (target, display) {
            (None, None) => Ok(Join::Listen),
            _ => Err(Refusal::Invalid),
        };
    }
    let target = target.ok_or(Refusal::Invalid)?;
    if target.is_empty() || target.starts_with('-') {
        return Err(Refusal::Invalid);
    }
    Ok(Join::Target {
        target: target.into(),
        display,
    })
}

/// A place in the host's first list, written in decimal with no sign or leading zero.
fn display_named(word: &str) -> Option<u8> {
    let is_plain = word.bytes().all(|byte| byte.is_ascii_digit()) && !word.starts_with('0');
    let place = word.parse().ok().filter(|_| is_plain)?;
    rdx_control::client_owner::wire::OPEN_DISPLAYS
        .contains(&place)
        .then_some(place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_arguments_never_become_a_target_or_listener() {
        for words in [
            vec![],
            vec!["--listen", "192.0.2.20"],
            vec!["--listen", "--listen"],
            vec!["192.0.2.20", "198.51.100.7"],
            vec!["-192.0.2.20"],
            vec![""],
        ] {
            assert_eq!(parse(&words), Err(Refusal::Invalid), "{words:?}");
        }
        assert_eq!(parse(&["--listen"]), Ok(Join::Listen));
        assert_eq!(
            parse(&["192.0.2.20"]),
            Ok(Join::Target {
                target: "192.0.2.20".into(),
                display: None,
            })
        );
    }

    /// `--display <n>` takes a place from 1 to 16, in decimal as `rdx join --help` shows it,
    /// anywhere among the words and at most once.
    #[test]
    fn a_display_is_a_place_from_1_to_16_named_once_anywhere_among_the_words() {
        let target = |display| {
            Ok(Join::Target {
                target: "192.0.2.20".into(),
                display: Some(display),
            })
        };
        for (words, display) in [
            (vec!["192.0.2.20", "--display", "2"], 2),
            (vec!["--display", "1", "192.0.2.20"], 1),
            (vec!["192.0.2.20", "--display", "16"], 16),
        ] {
            assert_eq!(parse(&words), target(display), "{words:?}");
        }
        for words in [
            vec!["192.0.2.20", "--display"],
            vec!["192.0.2.20", "--display", "0"],
            vec!["192.0.2.20", "--display", "17"],
            vec!["192.0.2.20", "--display", "256"],
            vec!["192.0.2.20", "--display", "-1"],
            vec!["192.0.2.20", "--display", "+2"],
            vec!["192.0.2.20", "--display", "02"],
            vec!["192.0.2.20", "--display", "two"],
            vec!["192.0.2.20", "--display", ""],
            vec!["192.0.2.20", "--display=2"],
            vec!["192.0.2.20", "--display", "2", "--display", "2"],
            vec!["--display", "2"],
            vec!["--listen", "--display", "2"],
            vec!["192.0.2.20", "--display", "2", "198.51.100.7"],
        ] {
            assert_eq!(parse(&words), Err(Refusal::Invalid), "{words:?}");
        }
    }
}
