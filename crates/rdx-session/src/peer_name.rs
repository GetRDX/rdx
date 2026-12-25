//! What a computer may be called: the one rule for a name a person types and for a name another
//! computer reports about itself.
//!
//! A name is a label for a person to read. Nothing is authorized by one, and a name another
//! computer reports is untrusted: it is taken as it stands or not at all, never repaired, so
//! what is shown is exactly what that computer sent.

/// Longest name, counted in characters.
pub const MAX_CHARS: usize = 40;

/// Characters that draw nothing or reorder what is drawn: a name made of them would look empty
/// or like another name. These are the control characters, the invisible and direction marks,
/// the fillers and the blank Braille pattern, which draw an empty cell and are not white space,
/// and the tag characters.
pub fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{061c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Characters that only change how the one before them is drawn, and draw nothing alone: the
/// variation selectors and the combining grapheme joiner. A name may hold them, as an emoji
/// does, but must not consist of them: it would look empty.
fn is_selector(c: char) -> bool {
    matches!(
        c,
        '\u{034f}' | '\u{180b}'..='\u{180f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'
    )
}

/// `raw` when it is a name exactly as it stands: no white space around it, 1 to
/// [`MAX_CHARS`] characters of which at least one is drawn, none hidden, and no leading `--`,
/// which is how the command line spells an option.
pub fn accept(raw: &str) -> Option<&str> {
    let is_drawn = |c: char| !c.is_whitespace() && !is_selector(c);
    let is_name = raw.trim() == raw
        && raw.chars().count() <= MAX_CHARS
        && raw.chars().any(is_drawn)
        && !raw.chars().any(is_hidden)
        && !raw.starts_with("--");
    is_name.then_some(raw)
}

/// What of this computer's own name can be reported to another computer: its first line
/// without hidden characters, cut to the length a name holds. None when nothing of it is a
/// name. The receiver repairs nothing, so the cutting happens here, before it is sent.
pub fn shape(raw: &str) -> Option<String> {
    let first_line = raw.split(['\r', '\n']).next().unwrap_or_default();
    let visible: String = first_line.chars().filter(|c| !is_hidden(*c)).collect();
    let kept: String = visible.trim().chars().take(MAX_CHARS).collect();
    accept(kept.trim_end()).map(str::to_owned)
}

/// What a computer that joins a host does about its own name.
#[derive(Clone, PartialEq, Eq)]
pub enum Sharing {
    /// Report this name. One that fails [`accept`] is not sent, and counts as
    /// [`Sharing::Unavailable`]: nobody chose to withhold it.
    Share(String),
    /// Report no name, and have the host drop the one it kept.
    Withhold,
    /// No name could be read: say nothing either way, so the host keeps what it has.
    Unavailable,
}

/// What a host learned about the name of the computer that joined it.
#[derive(Clone, PartialEq, Eq)]
pub enum Report {
    /// The computer cannot report a name, or chose to say nothing either way.
    NotNegotiated,
    /// The computer can report a name and sent none that is one.
    Withheld,
    /// The name the computer reported, which passed [`accept`].
    Named(String),
}

/// A name is somebody's machine name: it stays out of whatever prints a value for diagnosis.
impl std::fmt::Debug for Sharing {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Share(_) => "Share(..)",
            Self::Withhold => "Withhold",
            Self::Unavailable => "Unavailable",
        })
    }
}

/// See [`Sharing`]'s `Debug`.
impl std::fmt::Debug for Report {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::NotNegotiated => "NotNegotiated",
            Self::Withheld => "Withheld",
            Self::Named(_) => "Named(..)",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_taken_as_it_stands_or_not_at_all() {
        let longest = "é".repeat(MAX_CHARS);
        // A variation selector belongs to the character before it, as in an emoji.
        let sunny = "Den \u{2600}\u{fe0f}";
        for name in ["studio-mac", "Büro Mac – 日本", "-", sunny, &longest] {
            assert_eq!(accept(name), Some(name), "{name:?}");
        }
        let too_long = "é".repeat(MAX_CHARS + 1);
        let refused = [
            "",
            " ",
            // Trimming would be a repair: the sender is the one that trims.
            " studio-mac",
            "studio-mac ",
            "studio-mac\n",
            &too_long,
            "--clear",
            "two\nlines",
            "esc\u{1b}[31m",
            "rtl\u{202e}txt",
            "zero\u{200b}width",
            "soft\u{ad}hyphen",
            "filled\u{3164}in",
            "tag\u{e0041}",
            // Nothing of these would be seen.
            "\u{2800}",
            "\u{fe0f}",
            "\u{fe0f} \u{e0100}\u{034f}",
        ];
        for name in refused {
            assert_eq!(accept(name), None, "{name:?}");
        }
    }

    #[test]
    fn a_reported_name_is_cut_to_a_name_before_it_is_sent() {
        let long = "é".repeat(MAX_CHARS + 20);
        // The cut falls just after a space, which must not be sent as the name's last character.
        let spaced = format!("{} mac", "é".repeat(MAX_CHARS - 1));
        let cases = [
            ("  studio-mac  ", Some("studio-mac".to_owned())),
            ("studio\u{200b}-mac\u{202e}", Some("studio-mac".to_owned())),
            ("\u{feff} studio-mac", Some("studio-mac".to_owned())),
            ("studio-mac\nsecond", Some("studio-mac".to_owned())),
            (long.as_str(), Some("é".repeat(MAX_CHARS))),
            (spaced.as_str(), Some("é".repeat(MAX_CHARS - 1))),
            ("--clear", None),
            ("\u{200b}--clear", None),
            ("\nsecond", None),
            ("\u{3164}\u{ffa0}", None),
            ("\u{fe0f}", None),
            ("", None),
        ];
        for (own, expected) in cases {
            let shaped = shape(own);
            assert_eq!(shaped, expected, "{own:?}");
            // Whatever is sent must be a name the receiver takes as it stands.
            if let Some(name) = &shaped {
                assert_eq!(accept(name), Some(name.as_str()));
            }
        }
    }

    #[test]
    fn a_name_is_never_printed_for_diagnosis() {
        let name = "Synthetic viewer";
        let printed = format!(
            "{:?} {:?}",
            Sharing::Share(name.into()),
            Report::Named(name.into())
        );
        assert!(!printed.contains("Synthetic"), "{printed}");
    }
}
