//! `rdx host permissions` (macOS): asks this computer's running host to show its own
//! permission setup window.
//!
//! macOS lists a program under Screen Recording and Accessibility only once that program has
//! asked for them, and a host started in the background (`rdx host --detach`, sign-in startup,
//! the RDX app's Start hosting) keeps its window hidden and asks for nothing. Without this,
//! System Settings shows no RDX Host to switch on. The window's own Allow buttons ask macOS as
//! RDX Host; this command opens no permission itself and changes no setting.
use std::io::{self, Write};

use rdx_control::{HostPermissionSetup, PermissionSetupOutcome};
use rdx_words::mac_settings::ControlPane;

/// The window is in front.
fn shown(pane: ControlPane) -> String {
    format!(
        "RDX Host's permission window is open. Choose Allow beside Screen Recording and beside {} there: macOS then asks, and lists RDX Host in System Settings > Privacy & Security. Once you have switched one on, choose Restart RDX and continue in that window, because macOS lets RDX Host use a new grant only after it restarts.",
        pane.name()
    )
}
/// Both permissions already work.
fn already_allowed(pane: ControlPane) -> String {
    format!(
        "RDX Host already has Screen Recording and {}. Nothing to set up.",
        pane.name()
    )
}
/// No host runs.
pub const NOT_HOSTING: &str = "RDX is not hosting this Mac, so there is no RDX Host to ask for permissions. Start hosting, then run rdx host permissions.";
/// The host is from before the request, or did not show its window.
pub const USE_MENU: &str = "RDX Host did not open its permission window. Choose Open permission setup in the RDX menu at the top right of the screen.";
/// The host is stopping or restarting, or another request waits.
pub const BUSY: &str =
    "RDX Host cannot open its permission window now. Try again in a few seconds.";

/// The sentence for what the host said, and whether the command succeeded.
pub fn outcome_line(
    answer: HostPermissionSetup,
    pane: ControlPane,
) -> Result<String, &'static str> {
    match answer {
        HostPermissionSetup::Answered(PermissionSetupOutcome::Shown) => Ok(shown(pane)),
        HostPermissionSetup::Answered(PermissionSetupOutcome::AlreadyAllowed) => {
            Ok(already_allowed(pane))
        }
        HostPermissionSetup::NotRunning => Err(NOT_HOSTING),
        HostPermissionSetup::Answered(PermissionSetupOutcome::Unavailable) => Err(BUSY),
        HostPermissionSetup::Unsupported
        | HostPermissionSetup::Answered(PermissionSetupOutcome::Failed) => Err(USE_MENU),
    }
}

/// Asks the running host and says what it did. `RDX_STATE_DIR` moves no host, so the
/// installed host is asked whatever it says.
pub fn run(output: &mut impl Write) -> Result<(), String> {
    let answer = rdx_control::show_permission_setup_on_running_host();
    match outcome_line(answer, rdx_control::running_control_pane()) {
        Ok(line) => writeln!(output, "{line}").map_err(|_: io::Error| crate::OUTPUT_ERROR.into()),
        Err(line) => Err(line.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Success is said only on the host's own answer; a host from before the request, or one
    /// that did not answer, sends the person to the menu that shows the same window.
    #[test]
    fn only_the_hosts_answer_counts_as_done() {
        use HostPermissionSetup::{Answered, NotRunning, Unsupported};
        use PermissionSetupOutcome::{AlreadyAllowed, Failed, Shown, Unavailable};
        let pane = ControlPane::Accessibility;
        assert_eq!(outcome_line(Answered(Shown), pane), Ok(shown(pane)));
        assert_eq!(
            outcome_line(Answered(AlreadyAllowed), pane),
            Ok(already_allowed(pane))
        );
        assert_eq!(outcome_line(NotRunning, pane), Err(NOT_HOSTING));
        assert_eq!(outcome_line(Answered(Unavailable), pane), Err(BUSY));
        assert_eq!(outcome_line(Unsupported, pane), Err(USE_MENU));
        assert_eq!(outcome_line(Answered(Failed), pane), Err(USE_MENU));
    }

    /// The sentences send the person to the pane their Mac shows, which macOS 27 renamed.
    #[test]
    fn the_sentences_name_the_pane_this_mac_shows() {
        use HostPermissionSetup::Answered;
        use PermissionSetupOutcome::{AlreadyAllowed, Shown};
        let said = |outcome, pane| outcome_line(Answered(outcome), pane).unwrap();
        assert!(said(Shown, ControlPane::DeviceControl)
            .contains("beside Screen Recording and beside Device Control and Data Access there:"));
        assert!(said(Shown, ControlPane::Accessibility)
            .contains("beside Screen Recording and beside Accessibility there:"));
        assert_eq!(
            said(AlreadyAllowed, ControlPane::DeviceControl),
            "RDX Host already has Screen Recording and Device Control and Data Access. Nothing to set up."
        );
    }
}
