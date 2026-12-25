//! When the home window's menu commands and keys are available, apart from GPUI. A menu item is
//! enabled only while its action has a listener on the focused element's path (`App::
//! is_action_available`), so the window registers each listener only while its rule here says
//! yes; a command that is not available is a menu item greyed out and a key that does nothing,
//! never one that is silently ignored once chosen.
//!
//! "Covered" is a pairing sheet, the code sheet or the Welcome over the window: nothing else
//! opens over them (`Home::is_covered`).

use crate::pages;
use rdx_app_chrome::hub::Page;

/// Whether this platform has Paste Guest Link. The Linux RDX app opens no guest link yet
/// (`docs/parity.md`, "Guest links", G4), so a link handed to it would open nothing: Linux has
/// neither the menu item nor the button.
pub const CAN_PASTE_LINK: bool = cfg!(not(target_os = "linux"));

/// Whether Paste Guest Link is shown as a button on the Computers page. Shown on macOS and
/// Windows (Linux RDX app does not open guest links yet).
pub const HAS_PASTE_BUTTON: bool = CAN_PASTE_LINK;

/// Whether the update card offers the update itself: `true` on macOS and Windows, and on Linux
/// `true` when the enclosing app directory is writable (tarball installs) and `false` for
/// read-only system packages.
pub fn can_update_app() -> bool {
    rdx_ops::update::can_update_app()
}

/// The pages of the Go menu (macOS), in its order and the order of their ⌘1 to ⌘4. Settings has
/// its own item with ⌘, in the app menu, which follows the same rule (`can_go`): enabled while
/// nothing covers the window.
pub const GO_PAGES: [Page; 4] = [Page::Devices, Page::ThisPc, Page::GuestLinks, Page::Account];

/// The action of the Go menu's item for `page`, or none for a page the menu does not hold.
pub fn go_action(page: Page) -> Option<Box<dyn gpui::Action>> {
    use crate::home::{GoAccount, GoComputers, GoGuestLinks, GoThisComputer};
    match page {
        Page::Devices => Some(Box::new(GoComputers)),
        Page::ThisPc => Some(Box::new(GoThisComputer)),
        Page::GuestLinks => Some(Box::new(GoGuestLinks)),
        Page::Account => Some(Box::new(GoAccount)),
        _ => None,
    }
}

/// The key of the Go item for the page at `place` in [`GO_PAGES`]: Cmd+1..4 on macOS,
/// Ctrl+1..4 on Windows and Linux.
pub fn go_key(place: usize) -> String {
    #[cfg(target_os = "macos")]
    {
        format!("cmd-{}", place + 1)
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("ctrl-{}", place + 1)
    }
}

/// Paste Guest Link: not over a cover, and not while an earlier paste is still handing its link
/// over (a second would hand the same link to the app twice).
pub fn can_paste_link(is_covered: bool, is_pasting: bool) -> bool {
    CAN_PASTE_LINK && !is_covered && !is_pasting
}

/// Check for Updates (the macOS app menu): not over a cover, and not while a check the person
/// asked for or an update is under way (Settings' button says so then and is disabled).
pub fn can_check_for_updates(is_covered: bool, is_busy: bool) -> bool {
    !is_covered && !is_busy
}

/// Find: from any page, not over a cover.
pub fn can_find(is_covered: bool) -> bool {
    !is_covered
}

/// A Go item: only a page the window can show now, and not over a cover.
pub fn can_go(page: Page, is_covered: bool) -> bool {
    pages::is_reachable(page) && !is_covered
}

/// Escape on Windows and Linux leaves the Settings page for Computers, as the Windows app's
/// Escape did. Not under a cover: a sheet's own Escape closes it first.
pub fn leaves_settings(page: Page, is_covered: bool) -> bool {
    page == Page::Settings && !is_covered
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A paste starts only with nothing over the window and no earlier paste under way (and
    /// where the platform has the command at all).
    #[test]
    fn paste_guest_link_is_available_only_uncovered_and_not_in_flight() {
        assert_eq!(can_paste_link(false, false), CAN_PASTE_LINK);
        assert!(!can_paste_link(true, false));
        assert!(!can_paste_link(false, true));
        assert!(!can_paste_link(true, true));
    }

    /// Check for Updates starts only with nothing over the window and nothing the person asked
    /// for under way.
    #[test]
    fn check_for_updates_is_available_only_uncovered_and_not_in_flight() {
        assert!(can_check_for_updates(false, false));
        assert!(!can_check_for_updates(true, false));
        assert!(!can_check_for_updates(false, true));
        assert!(!can_check_for_updates(true, true));
    }

    /// Find works from every page, and only uncovered.
    #[test]
    fn find_is_available_from_every_page_but_not_under_a_cover() {
        assert!(can_find(false));
        assert!(!can_find(true));
    }

    /// The Go menu and its keys are built from `GO_PAGES` (`app.rs`): Computers, This Computer,
    /// Guest Links and Account, in the shell's order, each with its own action, and ⌘1 to ⌘4
    /// by place. Each is enabled only for a page the window can show, so This Computer enables
    /// itself the moment the window can show it, and none is under a cover.
    #[test]
    fn go_items_follow_the_pages_the_window_can_show() {
        use crate::home::{GoAccount, GoComputers, GoGuestLinks, GoThisComputer};
        use gpui::Action;
        let actions = GO_PAGES.map(|page| go_action(page).expect("an action").name());
        assert_eq!(
            actions,
            [
                GoComputers.name(),
                GoThisComputer.name(),
                GoGuestLinks.name(),
                GoAccount.name()
            ]
        );
        assert!(go_action(Page::Settings).is_none());
        #[cfg(target_os = "macos")]
        assert_eq!(
            [0, 1, 2, 3].map(go_key),
            ["cmd-1", "cmd-2", "cmd-3", "cmd-4"]
        );
        for page in GO_PAGES {
            assert_eq!(can_go(page, false), pages::is_reachable(page), "{page:?}");
            assert!(!can_go(page, true), "{page:?} under a cover");
        }
        assert!(can_go(Page::Devices, false));
    }

    /// Escape leaves only the Settings page, and not under a cover.
    #[test]
    fn escape_leaves_the_settings_page_only() {
        assert!(leaves_settings(Page::Settings, false));
        assert!(!leaves_settings(Page::Settings, true));
        for page in [Page::Devices, Page::ThisPc, Page::GuestLinks, Page::Account] {
            assert!(!leaves_settings(page, false), "{page:?}");
        }
    }
}
