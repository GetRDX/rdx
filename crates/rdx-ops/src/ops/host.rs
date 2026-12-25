//! Why a hosting change the apps asked for did not go through. Starting and stopping the host
//! still runs `rdx host` as its own process (a start leaves an owner behind that must outlive
//! the bridge); what comes back to the apps is a [`HostFault`], never what the command printed.

use rdx_control::app_bridge::{HostAction, HostFault};

/// How `rdx host --detach` and `--daemon` on Linux and Windows begin the refusal of a start
/// from outside the desktop. Each platform's sentence starts with it (their tests check).
pub(crate) const NEEDS_DESKTOP: &str = "Background hosting must start from";

/// How a start begins the line that says the installed host could not be taken or replaced.
pub(crate) const NOT_VERIFIED: &str = "Could not verify the installed host";

/// How `rdx host --daemon` on macOS begins the line that says Login Items waits for approval.
pub(crate) const LOGIN_ITEMS: &str = "Startup needs approval in System Settings";

/// Why the change `action` did not go through, from whether the command succeeded and what it
/// printed; None for a change that went through.
pub fn fault(action: &HostAction, ok: bool, lines: &[String]) -> Option<HostFault> {
    if ok {
        return None;
    }
    let said = |lead: &str| lines.iter().any(|line| line.starts_with(lead));
    Some(match action {
        HostAction::Background { .. } | HostAction::SignInStartup { .. } => {
            if said(NEEDS_DESKTOP) {
                HostFault::NeedsDesktop
            } else if said(NOT_VERIFIED) {
                HostFault::NotSetUp
            } else if said(LOGIN_ITEMS) {
                HostFault::LoginItems
            } else {
                HostFault::StartFailed
            }
        }
        HostAction::Stop => HostFault::StopFailed,
        HostAction::RemoveSignInStartup => HostFault::SignInOffFailed,
        HostAction::Reset | HostAction::PermissionSetup => HostFault::ChangeFailed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::app_bridge::StartFlags;

    fn lines(said: &[&str]) -> Vec<String> {
        said.iter().map(|line| (*line).to_owned()).collect()
    }

    /// A start's refusal is told by the sentence the command began it with; anything else a
    /// failed change printed is told by what the change was. A change that went through has no
    /// fault whatever it printed.
    #[test]
    fn a_failed_change_is_told_by_its_refusal_or_else_by_what_it_was() {
        let background = HostAction::Background {
            flags: StartFlags::default(),
        };
        let sign_in = HostAction::SignInStartup {
            flags: StartFlags::default(),
            elevated: None,
        };
        let cases = [
            (&background, "Background hosting must start from a signed-in desktop session, not SSH. No host state changed.", HostFault::NeedsDesktop),
            (&background, "Background hosting must start from this account's active desktop session (GNOME on X11, or Wayland), not SSH (neither). No host state changed.", HostFault::NeedsDesktop),
            (&sign_in, "Could not verify the installed host: destination_conflict: installed component tree differs from the catalog", HostFault::NotSetUp),
            (&sign_in, "Startup needs approval in System Settings > General > Login Items. Run this command again after approval.", HostFault::LoginItems),
            (&background, "destination_conflict: RDX Host is set to start at sign-in", HostFault::StartFailed),
            (&HostAction::Stop, "Background hosting must start from", HostFault::StopFailed),
            (&HostAction::RemoveSignInStartup, "startup removal is not confirmed", HostFault::SignInOffFailed),
            (&HostAction::Reset, "reset failed", HostFault::ChangeFailed),
            (&HostAction::PermissionSetup, "", HostFault::ChangeFailed),
        ];
        for (action, said, expected) in cases {
            assert_eq!(
                fault(action, false, &lines(&["Starting…", said])),
                Some(expected),
                "{said}"
            );
        }
        assert_eq!(fault(&background, true, &lines(&["Hosting."])), None);
        assert_eq!(
            fault(&sign_in, true, &lines(&[LOGIN_ITEMS])),
            None,
            "a change that went through has no fault"
        );
    }
}
