//! The interface's faces: the system's own sans for every role set in sans, and for the mono
//! roles either the bundled JetBrains Mono or the system's monospace, as the person chose
//! (`rdx_app::prefs::Mono`).
//!
//! GPUI's name for the system's sans, `.SystemUIFont`, resolves on macOS (the system face) and
//! on Windows (the face Windows gives its icon titles), but on Linux its text system takes it as
//! IBM Plex Sans, which a desktop seldom has, and matches family names exactly, with no generic
//! family through fontconfig. So the sans is chosen as the mono is: the first installed face of
//! a list for each OS, else GPUI's own name.

use gpui::App;
use rdx_app::prefs::Mono;
use std::borrow::Cow;

/// The family name inside the bundled JetBrains Mono TTF.
pub const BUNDLED_MONO: &str = "JetBrains Mono";

const BUNDLED_MONO_TTF: &[u8] = include_bytes!("../assets/JetBrainsMono-Regular.ttf");

/// The system's monospace faces, best first: the first one installed is the system's mono.
#[cfg(target_os = "macos")]
const SYSTEM_MONOS: &[&str] = &["SF Mono", "Menlo", "Monaco"];
#[cfg(target_os = "windows")]
const SYSTEM_MONOS: &[&str] = &["Cascadia Mono", "Consolas", "Courier New"];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const SYSTEM_MONOS: &[&str] = &["DejaVu Sans Mono", "Liberation Mono", "Noto Sans Mono"];

/// The families the type roles are set in now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Faces {
    pub sans: &'static str,
    pub mono: &'static str,
}

/// GPUI's name for the system's UI face.
const SYSTEM_UI: &str = ".SystemUIFont";

/// The system's sans faces, best first, where GPUI's own name does not already give it. On
/// Windows, the face the Grid look sets its words in (`crates/rdx-app-windows`); on Linux,
/// GNOME's interface faces old and new, then the common ones.
#[cfg(target_os = "macos")]
const SYSTEM_SANS: &[&str] = &[];
#[cfg(target_os = "windows")]
const SYSTEM_SANS: &[&str] = &["Segoe UI Variable Text", "Segoe UI"];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const SYSTEM_SANS: &[&str] = &[
    "Adwaita Sans",
    "Cantarell",
    "Ubuntu Sans",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
];

/// Whether this OS scans installed fonts to pick its sans UI face.
pub fn needs_sans_scan() -> bool {
    !SYSTEM_SANS.is_empty()
}

/// The family the sans roles are set in: the first of the OS's list that is installed, else
/// GPUI's name for the system's UI face.
pub fn sans_family(installed: &[String]) -> &'static str {
    choose_sans(installed, SYSTEM_SANS)
}

fn choose_sans(installed: &[String], system: &[&'static str]) -> &'static str {
    system
        .iter()
        .copied()
        .find(|family| installed.iter().any(|name| name == family))
        .unwrap_or(SYSTEM_UI)
}

/// Adds the bundled mono to the text system, returning whether it loaded. A failure is said on
/// standard error in one line and the system's mono stands in, as [`mono_family`] chooses once
/// the family is missing.
pub fn load(cx: &mut App) -> bool {
    match cx
        .text_system()
        .add_fonts(vec![Cow::Borrowed(BUNDLED_MONO_TTF)])
    {
        Ok(()) => true,
        Err(error) => {
            eprintln!("The bundled mono face was not loaded: {error:#}");
            false
        }
    }
}

/// The family the mono roles are set in: the chosen face where it is installed (the bundled
/// one is, once [`load`] added it), else the other.
pub fn mono_family(choice: Mono, installed: &[String]) -> &'static str {
    choose(choice, installed, SYSTEM_MONOS)
}

fn choose(choice: Mono, installed: &[String], system: &[&'static str]) -> &'static str {
    let is_installed = |family: &str| installed.iter().any(|name| name == family);
    let system_mono = system.iter().copied().find(|family| is_installed(family));
    match choice {
        Mono::Bundled if is_installed(BUNDLED_MONO) => BUNDLED_MONO,
        Mono::Bundled => system_mono.unwrap_or(BUNDLED_MONO),
        Mono::System => system_mono.unwrap_or(BUNDLED_MONO),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &[&str] = &["Preferred Mono", "Fallback Mono"];
    const SANS: &[&str] = &["Preferred Sans", "Fallback Sans"];

    fn installed(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_bundled_choice_takes_the_bundled_face_once_it_is_loaded() {
        let fonts = installed(&["Preferred Mono", BUNDLED_MONO]);
        assert_eq!(choose(Mono::Bundled, &fonts, SYSTEM), BUNDLED_MONO);
    }

    /// The list's order decides, not the order the text system lists its families in.
    #[test]
    fn the_system_choice_takes_the_first_of_the_os_list_that_is_installed() {
        let fonts = installed(&[BUNDLED_MONO, "Fallback Mono", "Preferred Mono"]);
        assert_eq!(choose(Mono::System, &fonts, SYSTEM), "Preferred Mono");
        let fonts = installed(&[BUNDLED_MONO, "Fallback Mono"]);
        assert_eq!(choose(Mono::System, &fonts, SYSTEM), "Fallback Mono");
    }

    /// The list's order decides, as for the mono; a system with none of the list keeps GPUI's
    /// own name, which the macOS and Windows text systems resolve.
    #[test]
    fn the_sans_is_the_first_of_the_os_list_that_is_installed() {
        let fonts = installed(&["Fallback Sans", "Preferred Sans"]);
        assert_eq!(choose_sans(&fonts, SANS), "Preferred Sans");
        let fonts = installed(&["Other Sans", "Fallback Sans"]);
        assert_eq!(choose_sans(&fonts, SANS), "Fallback Sans");
        assert_eq!(choose_sans(&installed(&["Other Sans"]), SANS), SYSTEM_UI);
        assert_eq!(choose_sans(&fonts, &[]), SYSTEM_UI);
    }

    /// Neither choice leaves the mono roles in a face the system does not have, which would
    /// fall back to whatever the text system picks.
    #[test]
    fn a_choice_that_is_not_installed_takes_the_other_face() {
        let only_bundled = installed(&[BUNDLED_MONO]);
        assert_eq!(choose(Mono::System, &only_bundled, SYSTEM), BUNDLED_MONO);
        let no_bundled = installed(&["Fallback Mono"]);
        assert_eq!(choose(Mono::Bundled, &no_bundled, SYSTEM), "Fallback Mono");
    }
}
