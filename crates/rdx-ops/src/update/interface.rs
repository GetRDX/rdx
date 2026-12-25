//! The GPUI interface that travels inside the RDX app's tree (`rdx_control::interface`), as
//! an update meets it: a running one is asked to quit through its own single-instance slot,
//! and a new one must answer `--version` with the build the update installs.
//!
//! The quit is asked by starting the interface's own file with `--ask-quit`: the running
//! interface honours it only when it is asked from its own file (its build is its file) and
//! no join it started is pending in it; otherwise it answers that it keeps running, and goes
//! on. The program ends with success when the interface is quitting or none runs, and with
//! failure otherwise.

use super::install;
use std::path::Path;

/// The flag that asks the running interface to quit.
const ASK_QUIT: &str = "--ask-quit";

/// What asking an interface to quit came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Asked {
    /// It said it is quitting, or that none runs.
    GaveWay,
    /// It did not say so: it keeps running (a join is pending in it, or the running one is
    /// another build's), or the question did not start or got no answer in time. Nothing that
    /// may be a refusal is taken for a yes.
    Kept,
}

/// Asks the interface that runs `program` to quit, by starting `program --ask-quit`, which is
/// bounded in time and waited for (`install::ends_well`).
pub(super) fn ask_to_quit(program: &Path) -> Asked {
    if install::ends_well(program, ASK_QUIT) {
        Asked::GaveWay
    } else {
        Asked::Kept
    }
}

/// The line the interface of the build `published` names (`rdx <version>…`) answers
/// `--version` with: the same line, its program word `rdx-interface`. None for a line that
/// does not begin with `rdx `, which no interface can be held to.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
pub(super) fn version_line(published: &str) -> Option<String> {
    published
        .strip_prefix("rdx ")
        .map(|rest| format!("rdx-interface {rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interface is held to the published build's own line under its own program word, a
    /// development build's revision included; a line that is not rdx's names no interface.
    #[test]
    fn the_interface_answers_with_the_published_line_under_its_own_name() {
        assert_eq!(
            version_line("rdx 0.2.0-rc.6").as_deref(),
            Some("rdx-interface 0.2.0-rc.6")
        );
        assert_eq!(
            version_line("rdx 0.2.0 (development 0123456789ab)").as_deref(),
            Some("rdx-interface 0.2.0 (development 0123456789ab)")
        );
        for line in ["rdx-interface 0.2.0", "rdx0.2.0", "", "RDX 0.2.0"] {
            assert_eq!(version_line(line), None, "{line}");
        }
    }

    /// A program that ends well when asked `--ask-quit` gave way; one that ends in failure (a
    /// pending join keeps the interface), is asked anything else or cannot start did not.
    #[cfg(unix)]
    #[test]
    fn only_a_successful_answer_to_ask_quit_gives_way() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("rdx-ask-quit-{}", rdx_control::nonce().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let program = |name: &str, status: u8| {
            let path = root.join(name);
            std::fs::write(
                &path,
                format!("#!/bin/sh\n[ \"$*\" = '--ask-quit' ] || exit 0\nexit {status}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let quitting = ask_to_quit(&program("quitting", 0));
        let kept = ask_to_quit(&program("kept", 1));
        let missing = ask_to_quit(&root.join("missing"));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(quitting, Asked::GaveWay);
        assert_eq!(kept, Asked::Kept);
        assert_eq!(missing, Asked::Kept);
    }
}
