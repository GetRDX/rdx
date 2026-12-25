//! The words of streaming one application's window (the app-stream design): what `rdx stream`
//! and the interface say while they choose the application, and what the viewer says when
//! the window's session cannot start or ends. A sentence names no application and no title;
//! where one has a name in it, the caller puts the name in.

/// The host answered that it shows no single application: it is no host on a Mac or a
/// Windows PC, or a host from before the feature. Hosts of every channel stream one.
pub const UNSUPPORTED: &str = "That host cannot stream a single app. Only a current RDX host on a Mac or a Windows PC can; update RDX on it.";

/// The viewer was asked for one application's window and the host's answer leaves the
/// feature out: nothing of its desktop is shown.
pub const SESSION_UNSUPPORTED: &str =
    "The host did not agree to stream a single app, so nothing of its desktop is shown.";

/// `rdx stream` lists a host's applications only over Tailscale; over the local network the
/// application is named by its identifier: its bundle identifier on a Mac, its program's file
/// name on a Windows PC.
pub const LAN_NEEDS_BUNDLE: &str = "Over the local network, name the app by its identifier: its bundle identifier on a Mac (rdx stream 192.0.2.20 com.apple.TextEdit), its program's file name on a Windows PC (rdx stream 192.0.2.20 notepad.exe).";

/// `rdx stream` runs on a Mac or a PC only.
pub const MACOS_OR_WINDOWS_ONLY: &str = "rdx stream is available on a Mac or a Windows PC only.";

/// The host lists no application it can open.
pub const NO_APPS: &str = "The host lists no app it can open.";

/// The heading of the list `rdx stream` prints.
/// The host could not be asked for its apps, and nothing more precise is known.
pub const APPS_NOT_ASKED: &str = "RDX couldn't ask that computer for its apps just now. Try again.";

pub const LIST_HEADING: &str = "Apps on the host (running ones first):";

/// Beside an entry of the list whose application runs on the host now.
pub const RUNNING: &str = "(running)";

/// Under the list, when the host had more than it sent.
pub const MORE_APPS: &str =
    "The host has more apps than it lists. Name one by its identifier to open it.";

/// The question under the list.
pub const PICK: &str = "Pick an app by number or name: ";

/// Under the heading of the list `rdx stream` lets the person narrow while typing, when
/// nothing listed fits what was typed.
pub const NO_MATCH: &str = "No listed app fits that.";

/// Under that list: what the keys do.
pub const FIND_HINT: &str = "Type to filter, Up and Down to move, Enter to open, Esc to cancel.";

/// Before what is typed to narrow that list.
pub const FIND_PROMPT: &str = "Find an app: ";

/// Nothing was picked.
pub const NOTHING_PICKED: &str = "No app was picked.";

/// What was typed matches no application the host listed.
pub fn no_such_app(typed: &str) -> String {
    format!(
        "The host lists no app called {typed}. Run rdx stream with the host alone to see the list."
    )
}

/// What was typed matches more than one application the host listed, `ids` being their
/// identifiers.
pub fn ambiguous(typed: &str, ids: &[&str]) -> String {
    format!(
        "{typed} matches more than one app: {}. Use its identifier.",
        ids.join(", ")
    )
}

/// The window's session ended because the window was closed on the host.
pub const WINDOW_CLOSED: &str = "The app's window was closed on the host.";
/// It ended because the application quit.
pub const APP_QUIT: &str = "The app quit on the host.";
/// The host could not open the application.
pub const OPEN_FAILED: &str = "The host could not open the app.";
/// The application showed no window in time.
pub const NO_WINDOW: &str = "The app showed no window on the host in time.";
/// The host could not capture the window.
pub const CAPTURE_FAILED: &str = "The host could not show the app's window.";
/// An end this version does not know.
pub const WINDOW_ENDED: &str = "The app's window session ended on the host.";
