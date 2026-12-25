//! The interface's half of the LAN hosting setting: what the Host tab says of it, the
//! question before it is turned off under a viewer, and where a pairing code is had once
//! it is turned on.
//!
//! `L` and `/host lan on|off` run `rdx host lan on|off` (`crate::host_lan`), which saves the
//! setting. A host of this build follows the setting while it runs and says in its
//! report where LAN hosting stands in it, and the interface reads that word with every read
//! of the host. A host from before that keeps the setting it started with: of it, and with
//! no host, the tab says what the next start reads. A host that could not be read, or whose
//! report cannot, may follow the setting, and is never taken for one that keeps it.
use super::host_code;
use super::host_status::HostMode;
use super::host_status::HostStatus;
use super::palette::Confirm;
use super::state::CodeAfterLan;
use super::state::State;
use crate::host_access::rule::REPORT_WAIT;
use crate::host_lan::Answer;
use rdx_session::access::LanState;
use std::time::Duration;

/// What a read is taken for, of a host that has answered reads for `seen_for`, or of none
/// that answered. A host answers on its control channel a moment before it has saved its
/// report, so one that answered is taken for a host that keeps its setting, or for one of
/// which nothing is known, only once it had the time the command gives it to save one
/// (`host_access::settled` has the same rule for the access line). None until then.
pub fn settled(answer: Answer, has_answered: bool, seen_for: Duration) -> Option<Answer> {
    let is_unproven = matches!(answer, Answer::Keeps | Answer::Unknown);
    let may_be_saving = has_answered && is_unproven;
    (!may_be_saving || seen_for >= REPORT_WAIT).then_some(answer)
}

/// The Host tab's words for LAN hosting, short enough for its narrowest value column.
/// `saved` is the saved setting, None until it has been read and `Some(None)` when it cannot
/// be read, which a host takes for off. `running` is what the running host does about the
/// setting, None while that is not settled. A word of the host's report that does not yet
/// say what is saved is shown as the change still under way: it is also what a host says in
/// which LAN hosting failed, or whose computer has no address on this network to listen on,
/// and the Pairing row says why.
pub fn words(saved: Option<Option<bool>>, running: Option<Answer>) -> &'static str {
    let (Some(saved), Some(running)) = (saved, running) else {
        return "checking…";
    };
    match (saved, running) {
        (Some(true), Answer::NoHost | Answer::Keeps) => "on at the next start",
        (Some(false), Answer::NoHost | Answer::Keeps) => "off at the next start (Tailscale only)",
        (None, Answer::NoHost | Answer::Keeps) => "not readable, so off at the next start",
        (Some(true), Answer::Follows(LanState::On)) => "on",
        (Some(true), Answer::Follows(_)) => "turning on…",
        (Some(false), Answer::Follows(LanState::Off)) => "off (Tailscale only)",
        (Some(false), Answer::Follows(_)) => "turning off…",
        (None, Answer::Follows(LanState::Off)) => "not readable, so off (Tailscale only)",
        (None, Answer::Follows(_)) => "not readable, so turning off…",
        (Some(true), Answer::Unknown) => "on, running host not checked",
        (Some(false), Answer::Unknown) => "off, running host not checked",
        (None, Answer::Unknown) => "not readable, running host not checked",
    }
}

/// Where a pairing code of the running host is had, which the answer of a switch ends with
/// once that host began to listen on this network. A host gives its codes to who keeps it
/// alive. `c` is named where it is not turned away: beside the host this interface started
/// and, on macOS and Linux, a background host. A host in a terminal shows its codes there
/// (on Linux only the first, as it starts), and is said so in few enough words that the
/// notice still fits its three rows in the smallest window; the read cannot tell a
/// terminal's `rdx host` from another interface, so the words fit both. A Windows
/// background host shows no code until it is started again (`background_hint`). None
/// where nothing is known of who keeps the host alive, and for the switch that a start
/// beside a background host runs: its code card opens next (`foreground::code_after_lan`).
pub fn code_hint(state: &State) -> Option<&'static str> {
    const PRESS_C: &str = "Press c on the Host tab to show a pairing code.";
    if state.code_after_lan == CodeAfterLan::Saving {
        return None;
    }
    let HostStatus::Hosting(info) = &state.host else {
        return None;
    };
    match info.mode {
        mode if host_code::refusal(mode).is_none() => Some(PRESS_C),
        HostMode::Terminal => Some(IN_ITS_TERMINAL),
        HostMode::Native => background_hint(),
        _ => None,
    }
}

/// A macOS or Linux terminal that runs a host gives a new code when Enter is pressed in it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const IN_ITS_TERMINAL: &str = "Press Enter in its terminal for a pairing code (c in rdx tui).";
/// A Windows terminal that runs a host keeps a pairing code on screen by itself. The words
/// promise no new one: `/host lan on` beside a host that listened already brings none.
#[cfg(target_os = "windows")]
const IN_ITS_TERMINAL: &str = "Its terminal shows the pairing code (c in rdx tui).";

/// `c` asks a background host, so `code_hint` has named it already.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn background_hint() -> Option<&'static str> {
    None
}

/// A Windows build without a host catalog has no `c` to ask a background host with.
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
fn background_hint() -> Option<&'static str> {
    Some("For a pairing code, stop it (x), then press h.")
}

/// What the question says of a host that follows the setting and reports a viewer.
const CONNECTED: &str = "A viewer is connected. If it joined over this network, its session ends now. Saved pairings are kept.";

/// Whether the question `card` is certain that a session ends, not that it may: the
/// question that names both settings says no more than its two halves do.
pub fn is_definite(card: &Confirm) -> bool {
    card.body == CONNECTED
}

/// What the question says of a host that reports a viewer, by what that host does about the
/// setting. None where no session can end: the host keeps the setting it started with, or
/// already keeps LAN hosting off. A host of which that is not known may follow the setting,
/// so the question is asked, and says only that the session may end.
fn viewer_at_stake(running: Option<Answer>) -> Option<&'static str> {
    const UNCHECKED: &str = "A viewer is connected, and the host could not be checked. If it joined over this network, its session may end now. Saved pairings are kept.";
    match running {
        Some(Answer::Keeps | Answer::Follows(LanState::Off)) => None,
        Some(Answer::Follows(_)) => Some(CONNECTED),
        Some(Answer::Unknown | Answer::NoHost) | None => Some(UNCHECKED),
    }
}

/// The card that asks before LAN hosting is turned off while a viewer is connected or may
/// be: a host that follows the setting ends a session that joined over this network as soon
/// as it has read the setting, about a second after it is saved. None where no session can
/// end: no host runs, or the host reported that it has no viewer (and see
/// `viewer_at_stake`). A host that was not read yet, or did not answer, may follow the
/// setting and have a viewer, so the card asks as if it did.
pub fn confirm_off(state: &State) -> Option<Confirm> {
    const UNREAD: &str = "The host was not read, so a viewer may be connected. If it joined over this network, its session ends now. Saved pairings are kept.";
    let body = match &state.host {
        HostStatus::NotHosting => return None,
        HostStatus::Checking | HostStatus::Unreachable(_) => UNREAD,
        HostStatus::Hosting(info) => {
            if !info.has_viewer() {
                return None;
            }
            viewer_at_stake(state.lan_running)?
        }
    };
    let title = "Turn LAN hosting off?";
    Some(Confirm { title, body })
}
