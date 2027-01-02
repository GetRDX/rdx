//! The words only the interface says (the GPUI interface): what a join it
//! started ends with, and the labels of its settings, menus and landmarks. What the other surfaces already say stays where it
//! is (`app_shell::COMPUTERS`, `SETTINGS`, `RETRY`, `CONNECT` and the rest),
//! and the interface takes those from there.
//!
//! A failure sentence says what happened and what to do, and names no command, flag,
//! terminal or exit code: a window never shows what `rdx` prints.

/// A join that ended in a way the interface cannot tell apart from the rest.
pub const JOIN_FAILED: &str =
    "Couldn't connect to this computer. Check that it's on and reachable, then try again.";

/// The operation that makes the connection could not be started.
pub const HELPER_FAILED: &str =
    "RDX couldn't start its connection helper. Try again, or restart RDX.";

/// The operation that makes the connection started and ended before it said how the connection
/// went, before anything was handed to the session window.
pub const HELPER_STOPPED: &str =
    "RDX's connection helper stopped before the connection was made. Try again.";

/// The row was in the list when it was clicked and is not now.
pub const ROW_GONE: &str =
    "This computer is no longer in your list. Wait for the list to update, then try again.";

/// The computer is a LAN host this one has not paired with. The interface has no pairing
/// page yet, so the sentence tells the person what pairing takes.
pub const NEEDS_PAIRING: &str =
    "This computer isn't paired yet. Pair it with the code its host shows, then try again.";

/// A press of Pair on a computer the list has since found paired: its row offers Connect.
pub const ALREADY_PAIRED: &str = "This computer is paired already. Connect to it instead.";

/// Said for a screen reader once the pairing sheet's host took the code and the pairing was
/// saved; the computer is named as its row named it when Pair was pressed.
pub fn paired_with(name: &str) -> String {
    format!("Paired with {name}.")
}

/// This computer's pairing code ran out of time on screen before it was used or put away.
pub const CODE_EXPIRED: &str = "The pairing code expired. Show a new code to pair a device.";

/// More than one saved pairing has the id the row names.
pub const PAIRING_AMBIGUOUS: &str =
    "More than one saved pairing matches this computer. Forget it, then pair it again.";

/// The interface could not tell whether it is the one that runs, so it does not start.
pub const COULD_NOT_START: &str =
    "RDX couldn't start. Open it again, and restart this computer if it still doesn't start.";

// The kinds a Windows join ends in, where the interface is told which.

/// The RDX app that shows the session is not installed where RDX expects it.
pub const JOIN_APP_MISSING: &str =
    "RDX can't find the app that shows the session. Update or reinstall RDX, then try again.";

/// The host refused this device. The key mismatch has its own sentence,
/// [`join::not_the_saved_key_in_app`](crate::join::not_the_saved_key_in_app).
pub const JOIN_NOT_ALLOWED: &str =
    "That computer doesn't allow this device to connect. Ask its owner to allow it, then try again.";

/// Nothing answered at the computer's address.
pub const JOIN_UNREACHABLE: &str = "That computer didn't answer. Check that it's on and connected to the network or Tailscale, then try again.";

/// The computer answered too slowly.
pub const JOIN_TIMED_OUT: &str = "That computer took too long to answer. Try again.";

/// The computer is in use, or this device has as many sessions open as it can.
pub const JOIN_BUSY: &str = "That computer is in use, or this device has as many sessions open as it can. Close a session, then try again.";

/// The session may have reached its window although the join could not confirm it, so
/// connecting again is not the advice.
pub const JOIN_UNCONFIRMED: &str =
    "RDX couldn't confirm whether this session opened. Look for its window before connecting again.";

/// The line where a join was handed to the session window.
pub const OPENED_IN_NEW_WINDOW: &str = "Opened in a new window";

// Settings: the interface's own preferences.

pub const APPEARANCE: &str = "Appearance";
pub const THEME_SYSTEM: &str = "Match System";
pub const THEME_LIGHT: &str = "Light";
pub const THEME_DARK: &str = "Dark";
pub const CODE_FONT: &str = "Code font";
pub const MONO_BUNDLED: &str = "JetBrains Mono";
pub const MONO_SYSTEM: &str = "System monospace";
pub const THEME: &str = "Theme";
pub const TEXT_SIZE: &str = "Text size";

/// One text size option, read and shown as its percent ("125%").
pub fn text_size_percent(percent: u16) -> String {
    format!("{percent}%")
}

/// Under the text size choice where the operating system sets the size, `percent` of the
/// normal size: none of the choice's steps is selected, and it cannot be changed here.
pub fn text_size_from_system(percent: u16) -> String {
    format!(
        "Your system's text size setting sets the size to {percent}%, so it can't be changed here."
    )
}

/// A choice on the Settings page is in use but was not written to the saved preferences; it is
/// beside Retry.
pub const PREFS_NOT_SAVED: &str =
    "Your choice is in use, but it couldn't be saved, so it lasts until RDX quits.";

// Landmarks and fields.

/// The home window's title: the app's name, as the Windows and Linux shells title theirs.
pub const WINDOW_TITLE: &str = "RDX";

// The View menu of the GPUI interface on macOS: its in-app text size, where the system gives none.

pub const VIEW_MENU: &str = "View";
pub const TEXT_BIGGER: &str = "Make Text Bigger";
pub const TEXT_NORMAL: &str = "Make Text Normal Size";
pub const TEXT_SMALLER: &str = "Make Text Smaller";

/// The Help menu of the GPUI interface on macOS, which holds Show Welcome
/// (`app_shell::SHOW_WELCOME`).
pub const HELP_MENU: &str = "Help";

/// The name of the sidebar for a screen reader.
pub const SIDEBAR: &str = "Sidebar";
pub const SEARCH_COMPUTERS: &str = "Search computers";
/// The name, read out, of the place at the foot of the window where what happened is said.
pub const TOASTS: &str = "Notifications";

/// The sidebar's Guest Links entry read out with how many links are live ("Guest Links, 2
/// live"), so a screen reader hears what its figure counts, for one link and for many.
pub fn guest_links_live(count: usize) -> String {
    format!("{}, {count} live", crate::app_shell::GUEST_LINKS)
}

/// The command palette's field. The interface's palette lists computers, pages and actions; it
/// has no sessions to search.
pub const PALETTE_SEARCH: &str = "Search computers, pages and actions";

/// Told as progress on the home window's line while Paste Guest Link hands an accepted link
/// to the RDX app. The app, not the interface, asks the person where the link goes.
pub const GUEST_LINK_OPENING: &str = "Opening the guest link…";

/// The RDX app took the guest link. It says "is opening", not "opened": the app reads the link
/// and may still ask the person where it goes, which can end in a No.
pub const GUEST_LINK_HANDED: &str = "The RDX app is opening the guest link.";

/// The guest link could not be handed to the RDX app, in a way the interface cannot tell apart
/// from the rest.
pub const GUEST_LINK_NOT_HANDED: &str = "RDX couldn't open the guest link. Try again.";

/// The Linux RDX app does not open guest links yet; the browser does.
pub const GUEST_LINK_OPEN_IN_BROWSER: &str =
    "Opening guest links in the Linux RDX app isn't available yet. Open the link in your browser instead.";

/// The GPUI interface's update card: the name a screen reader gives the group.
pub const UPDATE_CARD: &str = "Update";

/// Under the offer of a newer build in the GPUI interface on macOS and Windows: the update
/// includes this window, which closes and opens again on the new build, and open sessions end.
/// The card's button is the app's "Install and Relaunch".
pub const UPDATE_NOTE: &str = "This updates RDX, including this window. The window closes and opens again on the new build. Open sessions end.";

/// On the update card of the GPUI interface while the update runs, and as the card's news: the
/// window closes by itself and opens again once the update is done.
pub const UPDATE_INSTALLING: &str =
    "Updating RDX. This window closes and opens again when it's done.";

/// Under the offer of a newer build in the GPUI interface on Linux, which has no update button:
/// RDX there is always a system package, which only the package manager replaces.
pub const UPDATE_NOTE_PACKAGE: &str =
    "RDX on this computer was installed as a package. Install the new RDX package to update it.";

/// Under Settings' "Check for updates automatically" switch in the GPUI interface on Linux,
/// where RDX is a system package and the card has no update button: the note ends at the checks.
pub const AUTO_UPDATE_CHECK_NOTE_PACKAGE: &str =
    "RDX looks for a newer build of its channel when it opens and every six hours.";

/// In place of the viewer's settings on the Settings page where this copy keeps no settings
/// folder (it runs with its state elsewhere), so nothing there can be changed.
pub const VIEWER_SETTINGS_UNAVAILABLE: &str =
    "The viewer settings can't be changed in this copy of RDX.";

/// What a development build's stand-in host (the interface's `host-standin` fault) answers to
/// anything it does not act out: no real host is asked.
pub const STAND_IN_REFUSED: &str = "The stand-in host of this development build can't do that.";
/// What the stand-in of the guest kinds says as it makes a guest link, which reaches no real
/// computer.
pub const STAND_IN_GUEST_NOTE: &str =
    "The stand-in host of this development build is making a link that opens no real screen.";
/// What the `host-standin:guest-fails` stand-in says of every guest link it is asked for.
pub const STAND_IN_GUEST_FAILED: &str =
    "The stand-in host of this development build couldn't create the link.";
/// What the `host-standin:pc-fails` stand-in answers to every change the This PC page makes.
pub const STAND_IN_CHANGE_FAILED: &str =
    "The stand-in host of this development build couldn't make that change.";
/// The stand-in's one line while it hosts.
pub const STAND_IN_HOST_LINE: &str = "The stand-in host of this development build is hosting.";
/// The stand-in's one line of Tailscale, which it says runs.
pub const STAND_IN_TAILSCALE_LINE: &str = "Tailscale runs on this stand-in computer.";
/// What the stand-in says of its connection password, set and not set.
pub const STAND_IN_PASSWORD_SET: &str = "A connection password is set on this stand-in host.";
pub const STAND_IN_PASSWORD_NOT_SET: &str = "No connection password is set on this stand-in host.";
/// What the stand-in says of its firewall while its rules are not in place.
pub const STAND_IN_FIREWALL_MISSING: &str =
    "The stand-in host's firewall rules are not in place yet.";
/// The placeholder computers its saved pairings name: one that joins this computer, one this
/// computer joins and one still waiting.
pub const STAND_IN_PAIRING_PHONE: &str = "Placeholder phone";
pub const STAND_IN_PAIRING_DESKTOP: &str = "Placeholder desktop";
pub const STAND_IN_PAIRING_LAPTOP: &str = "Placeholder laptop";
/// What the stand-in says of the quality it reset for the host this computer joins, and of
/// that host's RDX when checked and when asked to update.
pub const STAND_IN_QUALITY_RESET: &str = "The stand-in remembers no quality for that computer now.";
pub const STAND_IN_REMOTE_CHECKED: &str = "The stand-in says that computer's RDX is up to date.";
pub const STAND_IN_REMOTE_UPDATED: &str = "The stand-in asked that computer to update.";
/// The two placeholder devices of the stand-in's access list: one granted, one refused.
pub const STAND_IN_ACCESS_GRANTED: &str = "Placeholder tablet";
pub const STAND_IN_ACCESS_REFUSED: &str = "Placeholder television";
/// The lines the stand-in gives to copy for granting access: they grant no real device
/// anything.
pub const STAND_IN_ACCESS_SNIPPET: [&str; 3] = [
    "Placeholder access lines from the stand-in host.",
    "They grant no real device anything.",
    "Placeholder tablet",
];
/// What the `host-standin:account-fails` stand-in says when it is asked to sign out.
pub const STAND_IN_SIGN_OUT_FAILED: &str =
    "The stand-in host of this development build couldn't sign out. Try again.";

// A join that shows one app's window alone (`JoinFailure::AppStreamLocked`,
// `AppStreamUnchecked`, `AppStreamUnavailable`): the lines under a computer's row where it is
// refused before anything is opened.

/// The account is signed out or its sign-in has ended, its plan does not include streaming a
/// single app, or this build checks no plan.
pub const JOIN_APP_STREAM_LOCKED: &str =
    "Streaming a single app needs RDX Standard or Unlimited, so sign in or pick a plan on the Account page, then try again.";

/// Whether the plan includes streaming a single app could not be checked: the account service
/// was not reached, or its answer was not one this build accepts.
pub const JOIN_APP_STREAM_UNCHECKED: &str = "RDX couldn't check whether your plan includes \
    streaming a single app. Check your connection and try again.";

/// This computer is no Mac or Windows PC, the only places a single app is streamed to.
pub const JOIN_APP_STREAM_UNAVAILABLE: &str =
    "Streaming a single app works only on a Mac or a Windows PC, so connect to the whole screen from this computer.";

// A computer's More… on the Computers page, and the sheet it opens.

/// The More… at a row's end, named by the computer it is for.
pub fn more_actions_for(name: &str) -> String {
    format!("More actions for {name}")
}

/// The Copy beside one of the sheet's addresses, named by the address it copies.
pub fn copy_address(kind: &str, address: &str) -> String {
    format!("Copy {kind} {address}")
}

pub const CLEAR: &str = "Clear";
pub const CLEAR_SEARCH: &str = "Clear search";
pub const MANAGE_HOSTING: &str = "Manage";
pub const APPS_SHORT: &str = "Apps";
pub const PASTE_CODE: &str = "Paste";
pub const SAVING: &str = "Saving…";
pub const CONNECTING_PREPARING: &str = "Preparing connection…";
pub const CONNECTING_LAUNCHING: &str = "Opening session window…";
pub const SHOW_ALL_GROUPS: &str = "Show hidden groups";
pub const ENTER_TO_STREAM: &str = "Enter";
pub const PLATFORM_MAC: &str = "Mac";
pub const PLATFORM_WINDOWS: &str = "Windows";
pub const PLATFORM_LINUX: &str = "Linux";
pub const SECTION_UPDATES: &str = "Updates";
pub const RESEND_CODE: &str = "Resend Code";
pub const SENDING_CODE: &str = "Sending code…";
pub const SIGNING_IN: &str = "Signing in…";
pub const OPEN_THIS_COMPUTER: &str = "Open Hosting Settings";
pub const JOIN_GUEST_LINK: &str = "Join a Guest Link";
pub const JOIN_GUEST_LINK_NOTE: &str = "Paste a guest link from someone sharing their screen.";
pub const GUEST_LINK_PASTE_BUTTON: &str = "Paste Link";

pub fn pairing_code_hint(name: &str) -> String {
    format!("Open RDX on {name} and choose Show Pairing Code.")
}

pub fn apps_truncated(shown: usize, total: usize) -> String {
    format!("Showing {shown} of {total} apps. Search to narrow.")
}

pub fn show_groups_hidden(count: usize) -> String {
    format!("Groups ({count} hidden)")
}

pub fn open_apps_for(name: &str) -> String {
    format!("Apps on {name}")
}

pub const JOIN_TAILSCALE_NOT_INSTALLED: &str =
    "Tailscale isn't installed on this computer. Install Tailscale and sign in, then try again.";
pub const JOIN_TAILSCALE_NOT_RUNNING: &str =
    "Tailscale isn't running on this computer. Start Tailscale, then try again.";
pub const JOIN_TAILSCALE_SIGNED_OUT: &str =
    "Tailscale is signed out on this computer. Sign in to Tailscale, then try again.";
pub const JOIN_TAILSCALE_WAITING_APPROVAL: &str = "This computer is waiting for approval in Tailscale. Approve it in your Tailscale admin console, then try again.";
pub const JOIN_TAILSCALE_KEY_EXPIRED: &str =
    "This computer's Tailscale key has expired. Re-authenticate in Tailscale, then try again.";
pub const JOIN_TAILSCALE_TAGGED: &str = "This computer is a tagged Tailscale device, so RDX hosts refuse it unless delegated access is enabled.";
pub const JOIN_TAILSCALE_SHARED: &str =
    "This computer is a shared Tailscale device, so RDX hosts cannot admit it.";
pub const JOIN_TAILSCALE_REFUSED: &str = "RDX found Tailscale on this computer but can't use it safely. Reinstall Tailscale from its official installer, then try again.";
pub const JOIN_TAILSCALE_NOT_PERMITTED: &str = "This device doesn't have the \"getrdx.io/cap/rdx\" grant for that host. Add the grant in your Tailscale Access Controls, then try again.";
pub const JOIN_TAILSCALE_HOST_KEY_MISMATCH: &str = "That computer didn't prove to be the host whose key this computer saved. Clear the saved key if RDX was reset there, then try again.";
pub const JOIN_TAILSCALE_WRONG_TAILNET: &str =
    "That name belongs to another tailnet. Check the computer's Tailscale name, then try again.";
pub const JOIN_TAILSCALE_THIS_COMPUTER: &str =
    "That name points to this computer. Choose another computer to connect to.";
pub const JOIN_TAILSCALE_AMBIGUOUS: &str = "More than one Tailscale device matches that name. Use its full Tailscale name, then try again.";
pub const JOIN_TAILSCALE_RELAYED_TIMEOUT: &str = "The connection timed out over a Tailscale relay. Check that the host is on and that UDP connections can reach it, then try again.";
pub const JOIN_TAILSCALE_PORT_BLOCKED: &str = "That computer didn't answer on RDX's port. Check that RDX Host is running there and that Tailscale policy and firewall rules allow port 49379.";
pub const OPEN_TAILSCALE_ACLS: &str = "Open Tailscale Access Controls";
pub const COPY_JSON_GRANT: &str = "Copy JSON Grant";
pub const TAILSCALE_GRANTS_MISSING: &str = "Tailscale is running, but no devices have the \"getrdx.io/cap/rdx\" grant yet. Add the grant in Tailscale Access Controls so your devices can connect.";

pub fn cancel_connecting_to(name: &str) -> String {
    format!("Cancel connecting to {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the system sets the text size, which need not be one of the steps, the sentence
    /// names that size, since no step is shown selected.
    #[test]
    fn the_system_text_size_is_named_in_its_sentence() {
        assert!(text_size_from_system(110).contains("110%"));
        assert!(text_size_from_system(125).contains("125%"));
    }

    /// The switch's note on Linux, where the card has no update button, makes no install claim
    /// and stays the full note's first sentence, so the two wordings of the cadence agree.
    #[test]
    fn the_linux_switch_note_makes_no_install_claim_and_is_the_full_notes_first_sentence() {
        assert!(!AUTO_UPDATE_CHECK_NOTE_PACKAGE
            .to_lowercase()
            .contains("install"));
        assert!(
            crate::app_shell::AUTO_UPDATE_CHECK_NOTE.starts_with(AUTO_UPDATE_CHECK_NOTE_PACKAGE)
        );
    }

    /// A window never shows terminal wording, so no sentence of the interface names the
    /// command-line tool, a command or an exit code.
    #[test]
    fn no_sentence_names_a_command_or_the_terminal() {
        for sentence in [
            JOIN_FAILED,
            HELPER_FAILED,
            HELPER_STOPPED,
            ROW_GONE,
            NEEDS_PAIRING,
            ALREADY_PAIRED,
            &paired_with("studio"),
            CODE_EXPIRED,
            PAIRING_AMBIGUOUS,
            COULD_NOT_START,
            JOIN_APP_MISSING,
            JOIN_NOT_ALLOWED,
            JOIN_UNREACHABLE,
            JOIN_TIMED_OUT,
            JOIN_BUSY,
            JOIN_UNCONFIRMED,
            PALETTE_SEARCH,
            GUEST_LINK_OPENING,
            GUEST_LINK_HANDED,
            GUEST_LINK_NOT_HANDED,
            GUEST_LINK_OPEN_IN_BROWSER,
            VIEWER_SETTINGS_UNAVAILABLE,
            &text_size_from_system(110),
            PREFS_NOT_SAVED,
            STAND_IN_REFUSED,
            STAND_IN_GUEST_FAILED,
            STAND_IN_GUEST_NOTE,
            STAND_IN_CHANGE_FAILED,
            STAND_IN_HOST_LINE,
            STAND_IN_TAILSCALE_LINE,
            STAND_IN_PASSWORD_SET,
            STAND_IN_PASSWORD_NOT_SET,
            STAND_IN_FIREWALL_MISSING,
            STAND_IN_PAIRING_PHONE,
            STAND_IN_PAIRING_DESKTOP,
            STAND_IN_PAIRING_LAPTOP,
            STAND_IN_QUALITY_RESET,
            STAND_IN_REMOTE_CHECKED,
            STAND_IN_REMOTE_UPDATED,
            STAND_IN_ACCESS_GRANTED,
            STAND_IN_ACCESS_REFUSED,
            STAND_IN_ACCESS_SNIPPET[0],
            STAND_IN_ACCESS_SNIPPET[1],
            STAND_IN_ACCESS_SNIPPET[2],
            STAND_IN_SIGN_OUT_FAILED,
            JOIN_APP_STREAM_LOCKED,
            JOIN_APP_STREAM_UNCHECKED,
            JOIN_APP_STREAM_UNAVAILABLE,
            UPDATE_CARD,
            UPDATE_NOTE,
            UPDATE_INSTALLING,
            UPDATE_NOTE_PACKAGE,
            AUTO_UPDATE_CHECK_NOTE_PACKAGE,
            JOIN_TAILSCALE_NOT_INSTALLED,
            JOIN_TAILSCALE_NOT_RUNNING,
            JOIN_TAILSCALE_SIGNED_OUT,
            JOIN_TAILSCALE_WAITING_APPROVAL,
            JOIN_TAILSCALE_KEY_EXPIRED,
            JOIN_TAILSCALE_TAGGED,
            JOIN_TAILSCALE_SHARED,
            JOIN_TAILSCALE_REFUSED,
            JOIN_TAILSCALE_NOT_PERMITTED,
            JOIN_TAILSCALE_HOST_KEY_MISMATCH,
            JOIN_TAILSCALE_WRONG_TAILNET,
            JOIN_TAILSCALE_THIS_COMPUTER,
            JOIN_TAILSCALE_AMBIGUOUS,
            JOIN_TAILSCALE_RELAYED_TIMEOUT,
            JOIN_TAILSCALE_PORT_BLOCKED,
            OPEN_TAILSCALE_ACLS,
            COPY_JSON_GRANT,
            TAILSCALE_GRANTS_MISSING,
        ] {
            for word in ["rdx ", "command", "terminal", "exit", "--"] {
                assert!(!sentence.contains(word), "{word}: {sentence}");
            }
        }
    }
}
