//! The applications a host can open for an `app-window` session, listed before a session to
//! a peer the host let in, as a status is.

use serde::{Deserialize, Serialize};

/// The most entries one list carries. A host with more says so ([`AppsAnswer::Listed`]).
pub const MAX_APPS: usize = 200;
/// The longest name of an entry, in bytes.
pub const MAX_APP_NAME: usize = 255;

/// One application a host can open: running ones first, then those installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostApp {
    /// Its bundle identifier, which the session's APP_OPEN names.
    pub id: String,
    /// The name the host shows for it.
    pub name: String,
    /// Whether it is running on the host now.
    #[serde(rename = "running")]
    pub is_running: bool,
}

impl HostApp {
    /// Whether this entry keeps the list's rules.
    pub(crate) fn is_carried(&self) -> bool {
        rdx_input::app_window::is_bundle_identifier(&self.id)
            && (1..=MAX_APP_NAME).contains(&self.name.len())
            && !self.name.chars().any(is_unshowable)
    }
}

/// What a host answered when asked for its apps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppsAnswer {
    /// Its apps, in its order. `has_more` when it has more than it sent.
    Listed { apps: Vec<HostApp>, has_more: bool },
    /// The host lists no apps: it is no macOS development host, or it is from before the
    /// list. A session may still name an app it has.
    Unsupported,
}

/// Whether `character` would drive the terminal or the line a name is shown in rather than
/// be shown: a control character, one that breaks the line, or one that reorders the text
/// around it.
fn is_unshowable(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}
