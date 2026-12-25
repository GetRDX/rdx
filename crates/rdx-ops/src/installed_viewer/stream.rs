//! `rdx stream <target> [app]`: one application's window of a host on a Mac or a
//! PC, in the RDX app, on a Mac or a PC (`docs/superpowers/specs/2026-10-17-app-stream-design.md`).
//! The application is chosen before anything is prepared: over Tailscale from the list the host
//! gives, over the local network by its identifier (a Mac's bundle identifier, a PC's program
//! file name), since only a Tailscale host is asked for the list.
//! The join then goes as `rdx join` does, with an open that names the
//! application.

use super::apps::{apps_failure, joined_of, named, open_named, query_apps};
use super::{joined_for, require_app, this_computer, typed_target, JoinFront};
use rdx_control::invalid;
use rdx_session::{AppsAnswer, HostApp};
use rdx_words::stream as words;
use std::io::{self, BufRead, IsTerminal, Read, Write};

/// The longest answer to the question that is read; a longer one names nothing.
pub const MAX_ANSWER: u64 = 1_024;

/// What the person settled on in an interactive application picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The bundle identifier of the selected application.
    Open(String),
    /// What was typed, when no listed application fits it: it may still be a place in the
    /// list or a bundle identifier, which the caller decides.
    Typed(String),
    Cancelled,
}

/// `rdx stream` with caller-supplied interactive picker and join front.
pub fn stream_with_front<F: JoinFront>(
    value: &str,
    app: Option<&str>,
    output: &mut impl Write,
    pick_interactive: impl FnOnce(&[HostApp], bool) -> io::Result<Answer>,
    capture_front: impl FnOnce() -> io::Result<F>,
) -> io::Result<()> {
    let feature = rdx_account::Feature::AppStreaming;
    crate::auth_cmd::gate(feature, crate::auth_cmd::LOGIN)
        .map_err(|sentence| invalid(&sentence))?;
    let typed = typed_target(value)?;
    let own = this_computer::lan_addresses();
    let joined = joined_for(typed, &own, this_computer::tailscale())?;
    let listing = joined.host.as_ref().map(apps_of).transpose()?;
    // The question is asked while the terminal is still the person's: once captured, its
    // input is read without waiting.
    let is_interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let app = chosen(
        listing,
        app,
        &mut io::stdin().lock(),
        output,
        is_interactive,
        pick_interactive,
    )?;
    let mut front = capture_front()?;
    front.check()?;
    writeln!(output, "{}", super::messages::PREPARING)?;
    output.flush()?;
    require_app(crate::component::app_available)?;
    let showing = super::Showing {
        app: Some(&app),
        ..super::Showing::default()
    };
    super::join_once(joined, showing, &mut front, output)
}

/// What the host a typed `value` names lists, for the interface, which has read for itself what
/// the id of a saved host stands for and so passes the address. None where the host cannot be
/// asked (the local network). Blocks while the host is looked up and asked.
pub fn listing_of(value: &str) -> io::Result<Option<AppsAnswer>> {
    joined_of(value)?.host.as_ref().map(apps_of).transpose()
}

/// What the Tailscale host `host` lists.
fn apps_of(host: &rdx_session::PublicTarget) -> io::Result<AppsAnswer> {
    query_apps(host)?.map_err(apps_failure)
}

/// The bundle identifier the stream opens, as `decide` settles it. With none named and a list
/// to pick from, a person at a terminal (`is_interactive`) narrows the list by typing; any
/// other input gets the list printed to `output` and the answer read from `input`.
fn chosen(
    listing: Option<AppsAnswer>,
    typed: Option<&str>,
    input: &mut impl BufRead,
    output: &mut impl Write,
    is_interactive: bool,
    pick_interactive: impl FnOnce(&[HostApp], bool) -> io::Result<Answer>,
) -> io::Result<String> {
    match decide(listing, typed)? {
        Decision::Open(id) => Ok(id),
        Decision::Choose { apps, has_more } if is_interactive => {
            settled(&apps, pick_interactive(&apps, has_more)?)
        }
        Decision::Choose { apps, has_more } => {
            list(&apps, has_more, output)?;
            let answer = answer(input)?;
            named(&apps, &answer, true, words::no_such_app)
        }
    }
}

/// What the host's list and the words typed so far settle.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// The bundle identifier to open.
    Open(String),
    /// Nothing was named: the person picks among `apps`, of which the host has more when
    /// `has_more`.
    Choose { apps: Vec<HostApp>, has_more: bool },
}

/// What the host's `listing` (None where it cannot be asked: the local network) and the
/// application `typed` settle. A name the list does not hold, or holds twice, opens nothing;
/// a bundle identifier goes to the host as typed, which opens it or says it cannot.
pub fn decide(listing: Option<AppsAnswer>, typed: Option<&str>) -> io::Result<Decision> {
    if let Some(typed) = typed {
        return open_named(listing, typed, words::no_such_app).map(Decision::Open);
    }
    match listing {
        Some(AppsAnswer::Listed { apps, has_more }) => {
            ensure_some(&apps, has_more)?;
            Ok(Decision::Choose { apps, has_more })
        }
        Some(AppsAnswer::Unsupported) => Err(invalid(words::UNSUPPORTED)),
        None => Err(invalid(words::LAN_NEEDS_BUNDLE)),
    }
}

/// The bundle identifier of what the person settled on in the finder.
pub fn settled(apps: &[HostApp], answer: Answer) -> io::Result<String> {
    match answer {
        Answer::Open(id) => Ok(id),
        Answer::Typed(typed) => named(apps, &typed, true, words::no_such_app),
        Answer::Cancelled => Err(invalid(words::NOTHING_PICKED)),
    }
}

fn ensure_some(apps: &[HostApp], has_more: bool) -> io::Result<()> {
    if apps.is_empty() && !has_more {
        return Err(invalid(words::NO_APPS));
    }
    Ok(())
}

/// Prints `apps` numbered from 1, and the question.
fn list(apps: &[HostApp], has_more: bool, output: &mut impl Write) -> io::Result<()> {
    ensure_some(apps, has_more)?;
    writeln!(output, "{}", words::LIST_HEADING)?;
    for (index, app) in apps.iter().enumerate() {
        write!(output, "{:>3}. {}  {}", index + 1, app.name, app.id)?;
        if app.is_running {
            write!(output, " {}", words::RUNNING)?;
        }
        writeln!(output)?;
    }
    if has_more {
        writeln!(output, "{}", words::MORE_APPS)?;
    }
    write!(output, "{}", words::PICK)?;
    output.flush()
}

/// The answer to the question: one line, of which an empty one picks nothing.
fn answer(input: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    input.take(MAX_ANSWER).read_line(&mut line)?;
    let line = line.trim();
    if line.is_empty() {
        return Err(invalid(words::NOTHING_PICKED));
    }
    Ok(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str, is_running: bool) -> HostApp {
        HostApp {
            id: id.to_owned(),
            name: name.to_owned(),
            is_running,
        }
    }

    fn listed(has_more: bool) -> Option<AppsAnswer> {
        Some(AppsAnswer::Listed {
            apps: vec![
                app("com.apple.TextEdit", "TextEdit", true),
                app("com.apple.calculator", "Calculator", false),
            ],
            has_more,
        })
    }

    /// A host whose key this computer saved closed the connection before it listed anything,
    /// which a host that stops or a cut connection does too: no key is said to have changed,
    /// and a host that does not let this device in is told so in the words every command uses.
    #[test]
    fn an_apps_request_closed_before_any_answer_names_no_key_change() {
        assert_eq!(
            apps_failure(rdx_session::Error::Closed).to_string(),
            "That computer did not answer as the host whose key this computer saved (or the connection was cut). Try again in a moment."
        );
        assert_eq!(
            apps_failure(rdx_session::Error::NotPermitted).to_string(),
            crate::refusal::NOT_ALLOWED
        );
    }

    /// Where the host listed apps and none was named, the person is left to pick among them,
    /// and a host with none to pick refuses; a name settles to the one app it names.
    #[test]
    fn a_list_with_no_app_named_is_left_to_the_person_unless_it_is_empty() {
        let apps = vec![
            app("com.apple.TextEdit", "TextEdit", true),
            app("com.apple.calculator", "Calculator", false),
        ];
        assert_eq!(
            decide(listed(true), None).unwrap(),
            Decision::Choose {
                apps,
                has_more: true
            }
        );
        let empty = |has_more| {
            Some(AppsAnswer::Listed {
                apps: Vec::new(),
                has_more,
            })
        };
        assert_eq!(
            decide(empty(false), None).unwrap_err().to_string(),
            words::NO_APPS
        );
        // A list cut short may still hold what the person looks for.
        assert!(matches!(
            decide(empty(true), None),
            Ok(Decision::Choose { .. })
        ));
        assert_eq!(
            decide(listed(false), Some("CALCULATOR")).unwrap(),
            Decision::Open("com.apple.calculator".into())
        );
        let ambiguous = Some(AppsAnswer::Listed {
            apps: vec![
                app("a.Notes", "Notes", false),
                app("b.notes", "Notes", false),
            ],
            has_more: false,
        });
        assert_eq!(
            decide(ambiguous, Some("notes")).unwrap_err().to_string(),
            words::ambiguous("notes", &["a.Notes", "b.notes"])
        );
    }

    /// With no application named, the host's list is printed numbered, and the number typed
    /// opens that entry; an empty answer opens nothing.
    #[test]
    fn a_stream_without_an_app_lists_the_hosts_and_opens_the_one_picked() {
        let mut output = Vec::new();
        let picked = chosen(
            listed(true),
            None,
            &mut &b"2\n"[..],
            &mut output,
            false,
            |_, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(picked, "com.apple.calculator");
        let printed = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines[0], words::LIST_HEADING);
        assert_eq!(lines[1], "  1. TextEdit  com.apple.TextEdit (running)");
        assert_eq!(lines[2], "  2. Calculator  com.apple.calculator");
        assert_eq!(lines[3], words::MORE_APPS);
        assert_eq!(lines[4], words::PICK);
        let nothing = chosen(
            listed(false),
            None,
            &mut &b"\n"[..],
            &mut Vec::new(),
            false,
            |_, _| unreachable!(),
        );
        assert_eq!(nothing.unwrap_err().to_string(), words::NOTHING_PICKED);
    }

    /// A name goes only where the host listed it once; anything else goes only as a bundle
    /// identifier, which is all a host that lists nothing can be asked for.
    #[test]
    fn an_app_the_host_did_not_list_goes_only_as_a_bundle_identifier() {
        let refused = |listing, typed: &str| {
            chosen(
                listing,
                Some(typed),
                &mut io::empty(),
                &mut Vec::new(),
                false,
                |_, _| unreachable!(),
            )
            .unwrap_err()
            .to_string()
        };
        let opened = |listing, typed: &str| {
            chosen(
                listing,
                Some(typed),
                &mut io::empty(),
                &mut Vec::new(),
                false,
                |_, _| unreachable!(),
            )
            .unwrap()
        };
        assert_eq!(opened(listed(false), "textedit"), "com.apple.TextEdit");
        assert_eq!(
            opened(listed(false), "com.example.Editor"),
            "com.example.Editor"
        );
        assert_eq!(refused(listed(false), "Pages"), words::no_such_app("Pages"));
        assert_eq!(opened(None, "com.apple.TextEdit"), "com.apple.TextEdit");
        // A Windows host's application is named by its program's file name (docs/direct.md
        // §21.16), which goes over the LAN as a bundle identifier does.
        assert_eq!(opened(None, "notepad.exe"), "notepad.exe");
        assert_eq!(refused(None, "TextEdit"), words::LAN_NEEDS_BUNDLE);
        assert_eq!(
            refused(Some(AppsAnswer::Unsupported), "TextEdit"),
            words::UNSUPPORTED
        );
        let none = chosen(
            None,
            None,
            &mut io::empty(),
            &mut Vec::new(),
            false,
            |_, _| unreachable!(),
        );
        assert_eq!(none.unwrap_err().to_string(), words::LAN_NEEDS_BUNDLE);
    }

    /// What the finder hands back opens the application selected, places a typed number in
    /// the list as printed, takes a typed bundle identifier as it is, and refuses the rest.
    #[test]
    fn what_the_finder_settles_on_opens_an_app_or_is_refused() {
        let apps = vec![
            app("com.apple.TextEdit", "TextEdit", true),
            app("com.apple.calculator", "Calculator", false),
        ];
        let settle = |answer| settled(&apps, answer).map_err(|error| error.to_string());
        assert_eq!(settle(Answer::Open("com.x.Y".into())), Ok("com.x.Y".into()));
        assert_eq!(
            settle(Answer::Typed("2".into())),
            Ok("com.apple.calculator".into())
        );
        assert_eq!(
            settle(Answer::Typed("3".into())),
            Err(words::no_such_app("3"))
        );
        assert_eq!(
            settle(Answer::Typed("com.example.Editor".into())),
            Ok("com.example.Editor".into())
        );
        assert_eq!(
            settle(Answer::Typed("Pages".into())),
            Err(words::no_such_app("Pages"))
        );
        assert_eq!(settle(Answer::Cancelled), Err(words::NOTHING_PICKED.into()));
    }
}
