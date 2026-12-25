//! What System Settings calls things on a Mac, where the name depends on the macOS version.

/// What System Settings > Privacy & Security calls the permission that lets RDX Host control
/// the computer (the TCC service Accessibility). macOS 27 renamed its pane to "Device Control
/// and Data Access"; the service, its identifiers and its settings URL did not change. A
/// sentence that sends a person to the pane must use the name their Mac shows, or they hunt
/// for a pane that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPane {
    /// The name before macOS 27, and the one other systems keep.
    Accessibility,
    /// The name from macOS 27.
    DeviceControl,
    /// The Mac's version is not known: a remote host's, or a local one that could not be read.
    Either,
}

/// The first macOS major version whose pane has the new name.
const RENAMED_IN: u32 = 27;

impl ControlPane {
    /// The pane a Mac of this major version shows; `None` where the version could not be read.
    pub fn for_macos(major: Option<u32>) -> Self {
        match major {
            Some(major) if major >= RENAMED_IN => Self::DeviceControl,
            Some(_) => Self::Accessibility,
            None => Self::Either,
        }
    }

    /// The name as a sentence says it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Accessibility => "Accessibility",
            Self::DeviceControl => "Device Control and Data Access",
            Self::Either => "Accessibility (Device Control and Data Access on macOS 27)",
        }
    }

    /// The name in a narrow label column, where the two names cannot both stand.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Accessibility | Self::Either => "Accessibility",
            Self::DeviceControl => "Device control",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_follows_the_version_that_renamed_it() {
        assert_eq!(ControlPane::for_macos(Some(26)), ControlPane::Accessibility);
        assert_eq!(ControlPane::for_macos(Some(27)), ControlPane::DeviceControl);
        assert_eq!(ControlPane::for_macos(Some(28)), ControlPane::DeviceControl);
        assert_eq!(ControlPane::for_macos(None), ControlPane::Either);
    }

    #[test]
    fn each_pane_has_the_name_system_settings_shows() {
        assert_eq!(ControlPane::Accessibility.name(), "Accessibility");
        assert_eq!(
            ControlPane::DeviceControl.name(),
            "Device Control and Data Access"
        );
        assert_eq!(
            ControlPane::Either.name(),
            "Accessibility (Device Control and Data Access on macOS 27)"
        );
        assert_eq!(ControlPane::Accessibility.label(), "Accessibility");
        assert_eq!(ControlPane::DeviceControl.label(), "Device control");
        assert_eq!(ControlPane::Either.label(), "Accessibility");
    }
}
