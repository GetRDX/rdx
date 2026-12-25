//! The settings an app saves that are not the viewer's own record: whether this computer
//! tells the LAN hosts it joins what it is called. The choice belongs to the installed
//! channel, beside its pairing store, and `rdx devices share-name` saves the same file with
//! the same writer. The interface reads it through the core's
//! [`Settings::name_sharing`](rdx_viewer_core::facade::Settings::name_sharing).

use rdx_viewer_core::facade::SettingsError;

/// Saves whether this computer tells the LAN hosts it joins what it is called, from its next
/// join. Nothing is saved, and the answer is [`SettingsError::NotSaved`], where the app keeps
/// no settings ([`PlatformServices::settings_root`] gives None: a run with its own
/// `RDX_STATE_DIR`, or a channel but development) and where the file could not be written.
/// It writes a file, so a shell calls it off the thread that draws.
///
/// [`PlatformServices::settings_root`]: rdx_viewer_core::facade::PlatformServices::settings_root
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub fn save_name_sharing(share: bool) -> Result<(), SettingsError> {
    let state_dir = std::env::var_os(crate::services::STATE_DIR_VARIABLE);
    save_name_sharing_in(state_dir.as_deref(), share)
}

/// The choice is kept on macOS, Windows and Linux only.
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn save_name_sharing(_share: bool) -> Result<(), SettingsError> {
    Err(SettingsError::NotSaved)
}

/// As [`save_name_sharing`], by the run's `RDX_STATE_DIR`. The writer saves into the
/// installed channel's directory, which is the settings root wherever the app has one.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn save_name_sharing_in(
    state_dir: Option<&std::ffi::OsStr>,
    share: bool,
) -> Result<(), SettingsError> {
    crate::services::settings_folder(state_dir).ok_or(SettingsError::NotSaved)?;
    rdx_session::lan::name_sharing::set_installed(share).map_err(|_| SettingsError::NotSaved)
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// A run that names its own state directory keeps no settings, so it must not change
    /// the installed channel's choice either: nothing is saved, and the installed file is
    /// as it was.
    #[test]
    fn a_run_with_its_own_state_directory_does_not_save_name_sharing() {
        let installed = rdx_control::installed_lan_root().ok().and_then(|lan| {
            lan.parent()
                .map(|channel| channel.join("lan-name-sharing.json"))
        });
        let before = installed.as_ref().map(std::fs::read);
        let before = before.map(|read| read.ok());
        // Only off: were the guard to regress, an on pass would turn the developer's real
        // name sharing on.
        assert_eq!(
            save_name_sharing_in(Some(OsStr::new("isolated")), false),
            Err(SettingsError::NotSaved)
        );
        let after = installed.as_ref().map(std::fs::read).map(|read| read.ok());
        assert_eq!(after, before);
    }
}
