//! Where the GPUI interface (`apps/interface`) sits inside the RDX app's own tree, so that
//! every carrier holds it there and a plain launch starts it from there: on macOS the bundle
//! `Contents/Helpers/<name>.app` of `RDX.app`, beside the app's bundled `rdx`; on Windows
//! `rdx-interface.exe` in the app's folder, beside `rdx-app-windows.exe` and `rdx.exe`; on
//! Linux `rdx-interface` in the app's folder, beside `rdx-app-linux` and `rdx`.
//!
//! Only paths: whether anything is there, and whether it is one to start, is the caller's
//! check. Beside them, the one launch argument `rdx` gives the interface it opens after an
//! update ([`UPDATE_FAILED_ARG`]).

use std::path::{Path, PathBuf};

/// The interface's macOS name on the development channel: its bundle is `<name>.app` and its
/// executable `<name>` (`scripts/app/bundle.py`, `INTERFACE_IDENTITIES`).
pub const MAC_DEVELOPMENT_NAME: &str = "RDX Interface Development";
/// The interface's macOS name on the release channel, as above.
pub const MAC_RELEASE_NAME: &str = "RDX Interface";

const WINDOWS_PROGRAM: &str = "rdx-interface.exe";
const LINUX_PROGRAM: &str = "rdx-interface";

/// The interface's place inside the app tree `app` for this build's channel: on macOS, given
/// the `.app` bundle, the nested interface bundle; on Windows and Linux, given the app's
/// folder, the interface program in it. `None` for a channel with no macOS name.
pub fn place_in_app(app: &Path) -> Option<PathBuf> {
    place_in(app, Layout::CURRENT, crate::CHANNEL)
}

/// The interface's executable inside the app tree `app` for this build's channel: on macOS
/// `<name>.app/Contents/MacOS/<name>` inside the nested bundle, elsewhere what
/// [`place_in_app`] gives.
pub fn program_in_app(app: &Path) -> Option<PathBuf> {
    program_in(app, Layout::CURRENT, crate::CHANNEL)
}

/// The interface's place ([`place_in_app`]) in the tree of the app this program runs from,
/// judged by where this program runs from with every link resolved, never by the
/// environment: on macOS only when the program is `<X>.app/Contents/MacOS/<program>`, on
/// Windows and Linux its own folder.
pub fn beside_running_app() -> Option<PathBuf> {
    let program = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()?;
    place_in_app(app_tree_of(&program, Layout::CURRENT)?)
}

/// How an app tree is laid out.
#[derive(Clone, Copy)]
enum Layout {
    MacBundle,
    Windows,
    Linux,
}

impl Layout {
    const CURRENT: Layout = if cfg!(target_os = "macos") {
        Layout::MacBundle
    } else if cfg!(windows) {
        Layout::Windows
    } else {
        Layout::Linux
    };
}

fn mac_name(channel: &str) -> Option<&'static str> {
    match channel {
        "development" => Some(MAC_DEVELOPMENT_NAME),
        "release" => Some(MAC_RELEASE_NAME),
        _ => None,
    }
}

fn mac_bundle_in(app: &Path, name: &str) -> PathBuf {
    app.join("Contents")
        .join("Helpers")
        .join(format!("{name}.app"))
}

fn place_in(app: &Path, layout: Layout, channel: &str) -> Option<PathBuf> {
    match layout {
        Layout::MacBundle => Some(mac_bundle_in(app, mac_name(channel)?)),
        Layout::Windows => Some(app.join(WINDOWS_PROGRAM)),
        Layout::Linux => Some(app.join(LINUX_PROGRAM)),
    }
}

fn program_in(app: &Path, layout: Layout, channel: &str) -> Option<PathBuf> {
    let Layout::MacBundle = layout else {
        return place_in(app, layout, channel);
    };
    let name = mac_name(channel)?;
    Some(
        mac_bundle_in(app, name)
            .join("Contents")
            .join("MacOS")
            .join(name),
    )
}

/// The app tree a program at `program` belongs to: on macOS the `.app` bundle whose
/// `Contents/MacOS` holds it, and none for a program outside a bundle; elsewhere its folder.
fn app_tree_of(program: &Path, layout: Layout) -> Option<&Path> {
    let folder = program.parent()?;
    let Layout::MacBundle = layout else {
        return Some(folder);
    };
    let contents = folder.parent()?;
    let bundle = contents.parent()?;
    let is_bundle = folder.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app";
    is_bundle.then_some(bundle)
}

/// The interface's launch argument that says the update its window asked for did not go
/// through after that window had closed for it: `--update-failed <kind>`, with the kind's
/// [`UpdateFailure::word`]. `rdx update --reopen-app <pid>` passes it on to the interface it
/// opens, which is how the failure reaches the window that opens again on the old build. Only
/// these typed words travel on the command line, never a sentence.
pub const UPDATE_FAILED_ARG: &str = "--update-failed";

/// How an update the app asked for failed, one kind for each of the bridge's failure
/// sentences (`rdx_words::app_bridge`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateFailure {
    /// [`rdx_words::app_bridge::UPDATE_FAILED`].
    Failed,
    /// [`rdx_words::app_bridge::UPDATE_APP_FOLDER_LOCKED`].
    FolderLocked,
    /// [`rdx_words::app_bridge::UPDATE_WINDOW_BUSY`].
    WindowBusy,
}

impl UpdateFailure {
    const ALL: [UpdateFailure; 3] = [Self::Failed, Self::FolderLocked, Self::WindowBusy];

    /// The kind's word after [`UPDATE_FAILED_ARG`].
    pub fn word(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::FolderLocked => "folder-locked",
            Self::WindowBusy => "window-busy",
        }
    }

    /// The kind `word` names; None for any other word.
    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.word() == word)
    }

    /// The bridge's sentence for this failure.
    pub fn sentence(self) -> &'static str {
        use rdx_words::app_bridge as words;
        match self {
            Self::Failed => words::UPDATE_FAILED,
            Self::FolderLocked => words::UPDATE_APP_FOLDER_LOCKED,
            Self::WindowBusy => words::UPDATE_WINDOW_BUSY,
        }
    }

    /// The kind of `sentence`, one of the bridge's three failure sentences; None for any other.
    pub fn of_sentence(sentence: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.sentence() == sentence)
    }
}

#[cfg(test)]
mod tests {
    use super::{app_tree_of, place_in, program_in, Layout, UpdateFailure};

    /// Each failure kind has one word on the command line and one of the bridge's sentences,
    /// and both lead back to it; a word or sentence of no kind is refused, so nothing but these
    /// three ever reaches the window.
    #[test]
    fn an_update_failure_is_one_word_and_one_bridge_sentence() {
        use rdx_words::app_bridge as words;
        for (kind, word, sentence) in [
            (UpdateFailure::Failed, "failed", words::UPDATE_FAILED),
            (
                UpdateFailure::FolderLocked,
                "folder-locked",
                words::UPDATE_APP_FOLDER_LOCKED,
            ),
            (
                UpdateFailure::WindowBusy,
                "window-busy",
                words::UPDATE_WINDOW_BUSY,
            ),
        ] {
            assert_eq!(kind.word(), word);
            assert_eq!(UpdateFailure::from_word(word), Some(kind));
            assert_eq!(kind.sentence(), sentence);
            assert_eq!(UpdateFailure::of_sentence(sentence), Some(kind));
        }
        for refused in [
            "",
            "Failed",
            "failed ",
            "folder_locked",
            "window",
            "updated",
            words::UPDATED,
            words::UPDATE_CHECK_FAILED,
        ] {
            assert_eq!(UpdateFailure::from_word(refused), None, "{refused:?}");
            assert_eq!(UpdateFailure::of_sentence(refused), None, "{refused:?}");
        }
    }
    use std::path::Path;

    #[test]
    fn a_mac_app_holds_the_interface_bundle_of_its_channel_in_helpers() {
        let app = Path::new("/Applications/RDX.app");
        for (channel, bundle, program) in [
            (
                "development",
                "/Applications/RDX.app/Contents/Helpers/RDX Interface Development.app",
                "/Applications/RDX.app/Contents/Helpers/RDX Interface Development.app/Contents/MacOS/RDX Interface Development",
            ),
            (
                "release",
                "/Applications/RDX.app/Contents/Helpers/RDX Interface.app",
                "/Applications/RDX.app/Contents/Helpers/RDX Interface.app/Contents/MacOS/RDX Interface",
            ),
        ] {
            assert_eq!(
                place_in(app, Layout::MacBundle, channel).as_deref(),
                Some(Path::new(bundle)),
                "{channel}"
            );
            assert_eq!(
                program_in(app, Layout::MacBundle, channel).as_deref(),
                Some(Path::new(program)),
                "{channel}"
            );
        }
    }

    #[test]
    fn a_mac_channel_without_a_name_has_no_interface() {
        let app = Path::new("/Applications/RDX.app");
        assert_eq!(place_in(app, Layout::MacBundle, "nightly"), None);
        assert_eq!(program_in(app, Layout::MacBundle, "nightly"), None);
    }

    #[test]
    fn windows_and_linux_apps_hold_the_interface_beside_their_programs() {
        for channel in ["development", "release"] {
            for (layout, folder, program) in [
                (
                    Layout::Windows,
                    "/Programs/RDX",
                    "/Programs/RDX/rdx-interface.exe",
                ),
                (Layout::Linux, "/usr/lib/rdx", "/usr/lib/rdx/rdx-interface"),
            ] {
                let folder = Path::new(folder);
                assert_eq!(
                    place_in(folder, layout, channel).as_deref(),
                    Some(Path::new(program))
                );
                assert_eq!(
                    program_in(folder, layout, channel).as_deref(),
                    Some(Path::new(program))
                );
            }
        }
    }

    #[test]
    fn a_mac_program_has_an_app_tree_only_inside_a_bundle() {
        assert_eq!(
            app_tree_of(
                Path::new("/Applications/RDX.app/Contents/MacOS/RDX"),
                Layout::MacBundle
            ),
            Some(Path::new("/Applications/RDX.app"))
        );
        for program in [
            "/Applications/RDX/Contents/MacOS/RDX",
            "/Applications/RDX.app/Contents/Other/RDX",
            "/Applications/RDX.app/Stuff/MacOS/RDX",
            "/usr/local/bin/rdx-app",
            "/RDX",
        ] {
            assert_eq!(
                app_tree_of(Path::new(program), Layout::MacBundle),
                None,
                "{program}"
            );
        }
    }

    #[test]
    fn windows_and_linux_programs_have_their_own_folder_as_app_tree() {
        assert_eq!(
            app_tree_of(
                Path::new("/Programs/RDX/rdx-app-windows.exe"),
                Layout::Windows
            ),
            Some(Path::new("/Programs/RDX"))
        );
        assert_eq!(
            app_tree_of(Path::new("/usr/lib/rdx/rdx-app-linux"), Layout::Linux),
            Some(Path::new("/usr/lib/rdx"))
        );
    }
}
