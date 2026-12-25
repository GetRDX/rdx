//! The names the owner gave Tailscale machines on this computer (`rdx_devices::device_names`),
//! for a shell's Rename: the list shows a given name in place of the machine's own, and the
//! own name stays in the row the directory gives. `rdx list` and `rdx tui` read the same file.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use rdx_devices::device_names;

/// Why a name was not saved, in the core's words.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    NotSaved { sentence: String },
}

/// A binding gives an error to the other language with its text.
impl std::fmt::Display for NameError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSaved { sentence } => out.write_str(sentence),
        }
    }
}

/// The names given, read once and held; a change is saved before it is held.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct GivenNames {
    root: PathBuf,
    held: Mutex<device_names::DeviceNames>,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl GivenNames {
    /// Reads the names under `root`, the folder
    /// [`PlatformServices::settings_root`](super::PlatformServices::settings_root) names. A
    /// file that cannot be read gives none, and nothing is saved over it.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn load(root: String) -> Arc<GivenNames> {
        let root = PathBuf::from(root);
        let held = device_names::read(&root).unwrap_or_default();
        Arc::new(GivenNames {
            root,
            held: Mutex::new(held),
        })
    }

    /// The name given to the Tailscale machine whose row is `row_id`, if any.
    pub fn name_for(&self, row_id: String) -> Option<String> {
        self.held().of(&row_id).map(str::to_owned)
    }

    /// Gives the machine whose row is `row_id` the name `name`, or clears it with None. It
    /// writes a file, so a shell calls it off the thread that draws.
    pub fn set(&self, row_id: String, name: Option<String>) -> Result<(), NameError> {
        let saved =
            device_names::set(&self.root, &row_id, name.as_deref()).map_err(|sentence| {
                NameError::NotSaved {
                    sentence: sentence.to_owned(),
                }
            })?;
        *self.held() = saved;
        Ok(())
    }
}

/// What a shell says of a name that was not saved for a reason the core did not give.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn device_names_not_saved() -> String {
    device_names::NOT_SAVED.to_owned()
}

impl GivenNames {
    fn held(&self) -> std::sync::MutexGuard<'_, device_names::DeviceNames> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_devices::state_file::test_support::TempDir;

    /// A name is held once saved, read back by a later load, and cleared; a refused one
    /// changes nothing and says why.
    #[test]
    fn a_given_name_is_saved_held_and_cleared() {
        let state = TempDir::new();
        let root = state.0.to_string_lossy().into_owned();
        let names = GivenNames::load(root.clone());
        names.set("node-a".into(), Some("Studio".into())).unwrap();
        assert_eq!(names.name_for("node-a".into()).as_deref(), Some("Studio"));
        assert_eq!(
            GivenNames::load(root).name_for("node-a".into()).as_deref(),
            Some("Studio")
        );
        let refused = names.set("node-a".into(), Some(" ".into()));
        assert_eq!(
            refused,
            Err(NameError::NotSaved {
                sentence: device_names::BAD_NAME.into()
            })
        );
        assert_eq!(names.name_for("node-a".into()).as_deref(), Some("Studio"));
        names.set("node-a".into(), None).unwrap();
        assert_eq!(names.name_for("node-a".into()), None);
    }
}
