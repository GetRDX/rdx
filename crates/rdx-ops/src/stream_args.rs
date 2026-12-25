//! Parses what follows `rdx stream` into one request, and picks the application it names from
//! the host's list. A target is what `rdx join` takes and never starts with a hyphen; the
//! application, when given, is a bundle identifier or a name the host lists, and never starts
//! with a hyphen either.

#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", feature = "agent-mcp")
))]
use rdx_session::HostApp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub target: String,
    /// None lists the host's applications to pick from.
    pub app: Option<String>,
}

/// What `words` ask for, the words after `stream`. None for anything that is no stream.
pub fn parse(words: &[&str]) -> Option<Stream> {
    let is_word = |word: &&str| !word.is_empty() && !word.starts_with('-');
    match words {
        [target] if is_word(target) => Some(Stream {
            target: (*target).to_owned(),
            app: None,
        }),
        [target, app] if is_word(target) && is_word(app) => Some(Stream {
            target: (*target).to_owned(),
            app: Some((*app).to_owned()),
        }),
        _ => None,
    }
}

/// What a typed application is among the host's.
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", feature = "agent-mcp")
))]
#[derive(Debug, PartialEq, Eq)]
pub enum Pick<'a> {
    One(&'a HostApp),
    /// No application of the list is called so.
    NoSuch,
    /// More than one is called so.
    Many(Vec<&'a HostApp>),
}

#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", feature = "agent-mcp")
))]
/// The application of `apps` that `typed` names: its bundle identifier or its name, in any
/// case, matching one entry alone. Where `takes_number` is set, a number is a place in the
/// list as printed, 1 being the first; a typed command line names no place, since the list's
/// order changes as applications start and quit.
pub fn pick<'a>(apps: &'a [HostApp], typed: &str, takes_number: bool) -> Pick<'a> {
    let typed = typed.trim();
    if takes_number && !typed.is_empty() && typed.bytes().all(|byte| byte.is_ascii_digit()) {
        let place = typed
            .parse::<usize>()
            .ok()
            .and_then(|place| place.checked_sub(1));
        return match place.and_then(|index| apps.get(index)) {
            Some(app) => Pick::One(app),
            None => Pick::NoSuch,
        };
    }
    let is_named = |app: &&HostApp| {
        app.id.eq_ignore_ascii_case(typed) || app.name.to_lowercase() == typed.to_lowercase()
    };
    let mut named: Vec<&HostApp> = apps.iter().filter(is_named).collect();
    match named.len() {
        0 => Pick::NoSuch,
        1 => Pick::One(named.remove(0)),
        _ => Pick::Many(named),
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", feature = "agent-mcp")
))]
/// Whether a typed application the list does not hold may still be asked of the host as it
/// is: a bundle identifier, which has a dot. A plain word is a name, and a name the list does
/// not hold names nothing.
pub fn is_bundle_identifier(typed: &str) -> bool {
    typed.contains('.') && rdx_control::client_owner::wire::is_open_app(typed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", feature = "agent-mcp")
    ))]
    fn app(id: &str, name: &str, is_running: bool) -> HostApp {
        HostApp {
            id: id.to_owned(),
            name: name.to_owned(),
            is_running,
        }
    }

    #[test]
    fn a_stream_takes_a_target_and_at_most_one_app() {
        assert_eq!(
            parse(&["studio"]),
            Some(Stream {
                target: "studio".into(),
                app: None
            })
        );
        assert_eq!(
            parse(&["192.0.2.20", "TextEdit"]),
            Some(Stream {
                target: "192.0.2.20".into(),
                app: Some("TextEdit".into())
            })
        );
        for words in [
            vec![],
            vec!["--list"],
            vec!["studio", "--viewer"],
            vec!["studio", "TextEdit", "Notes"],
            vec!["", "TextEdit"],
            vec!["studio", ""],
        ] {
            assert_eq!(parse(&words), None, "{words:?}");
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", feature = "agent-mcp")
    ))]
    /// A bundle identifier or a name in any case picks the one entry it names, a place picks
    /// by number only where one was asked for, and a name two entries share picks neither.
    #[test]
    fn an_app_is_picked_by_identifier_name_or_place_and_only_uniquely() {
        let apps = [
            app("com.apple.TextEdit", "TextEdit", true),
            app("com.apple.Notes", "Notes", false),
            app("com.example.notes", "Notes", false),
            app("com.apple.calculator", "Calculator", false),
        ];
        assert_eq!(pick(&apps, "textedit", false), Pick::One(&apps[0]));
        assert_eq!(
            pick(&apps, "COM.APPLE.CALCULATOR", false),
            Pick::One(&apps[3])
        );
        assert_eq!(pick(&apps, " Calculator ", true), Pick::One(&apps[3]));
        assert_eq!(pick(&apps, "2", true), Pick::One(&apps[1]));
        assert_eq!(pick(&apps, "com.apple.notes", false), Pick::One(&apps[1]));
        assert_eq!(
            pick(&apps, "notes", false),
            Pick::Many(vec![&apps[1], &apps[2]])
        );
        for (typed, takes_number) in [
            ("2", false),
            ("0", true),
            ("5", true),
            ("Text", false),
            ("", true),
        ] {
            assert_eq!(pick(&apps, typed, takes_number), Pick::NoSuch, "{typed:?}");
        }
        assert!(is_bundle_identifier("com.example.Editor"));
        assert!(!is_bundle_identifier("Editor"));
        assert!(!is_bundle_identifier("com.example/../x"));
    }
}
