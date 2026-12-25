//! The desktop services shared by the app's shells. The shell supplies its log sink;
//! platform reads run on the core's blocking pool.

use rdx_viewer_core::facade::{LogSink, PlatformServices};
use std::fmt;
use std::sync::Arc;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
mod interfaces;
#[cfg(any(target_os = "linux", test))]
mod linux_net;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod clipboard;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as desktop;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as desktop;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as desktop;

/// The core's services for this computer, logging to `log`.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn platform(log: Arc<dyn LogSink>) -> Result<Arc<dyn PlatformServices>, PlatformError> {
    Ok(Arc::new(Services {
        log,
        clipboard: Arc::new(clipboard::Clipboard::default()),
        path: desktop::PathWatch::new(),
    }))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn platform(_log: Arc<dyn LogSink>) -> Result<Arc<dyn PlatformServices>, PlatformError> {
    Err(PlatformError::Unsupported)
}

/// A platform failure that can cross the generated bindings without OS details.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformError {
    Unsupported,
}

impl fmt::Display for PlatformError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                out.write_str("app platform services are unsupported on this platform")
            }
        }
    }
}

impl std::error::Error for PlatformError {}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
struct Services {
    log: Arc<dyn LogSink>,
    clipboard: Arc<clipboard::Clipboard>,
    /// Answers `network_path` without waiting for the network: on macOS from what
    /// Network.framework last said, on Windows and Linux from the system's local tables,
    /// read on each call (on Linux `/proc/net` and `/sys/class/net`).
    path: desktop::PathWatch,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl PlatformServices for Services {
    fn pairing_store_root(&self) -> String {
        make_pairing_store(self.log.as_ref());
        rdx_control::installed_lan_root()
            .ok()
            .and_then(path_string)
            .unwrap_or_default()
    }

    fn device_name(&self) -> String {
        rdx_session::lan::name_sharing::local().unwrap_or_default()
    }

    fn network_path(&self) -> rdx_viewer_core::facade::NetworkPath {
        self.path.read()
    }

    fn local_interfaces(&self) -> Vec<rdx_viewer_core::facade::LocalInterface> {
        desktop::local_interfaces()
    }

    fn route_interface(&self, destination: std::net::IpAddr) -> Option<u32> {
        desktop::route_interface(destination)
    }

    fn log_sink(&self) -> Arc<dyn LogSink> {
        Arc::clone(&self.log)
    }

    fn observation_directory(&self) -> Option<String> {
        #[cfg(feature = "development")]
        {
            rdx_control::runtime_dir().ok().and_then(path_string)
        }
        #[cfg(not(feature = "development"))]
        {
            None
        }
    }

    fn clipboard(&self) -> Option<Arc<dyn rdx_viewer_core::facade::PlatformClipboard>> {
        Some(self.clipboard.clone())
    }

    /// The channel's settings folder, which `rdx viewer` and `rdx quality` write too. None
    /// means save nothing.
    fn settings_root(&self) -> Option<String> {
        settings_folder(std::env::var_os(STATE_DIR_VARIABLE).as_deref())
    }
}

/// The core opens the installed store only where it already is, and nothing else may have
/// made it on an account that never hosted or saved a setting, so the app makes it once it
/// succeeds in a process. A transient failure is logged and re-attempted on later calls, and
/// the store's open then fails as it would have.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn make_pairing_store(log: &dyn LogSink) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};
    static MADE: AtomicBool = AtomicBool::new(false);
    static MAKING: Mutex<()> = Mutex::new(());
    if MADE.load(Ordering::Acquire) {
        return;
    }
    let error = {
        let _turn = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
        if MADE.load(Ordering::Acquire) {
            return;
        }
        match rdx_session::lan::make_installed_store() {
            Ok(()) => {
                MADE.store(true, Ordering::Release);
                return;
            }
            Err(error) => error,
        }
    };
    log.log(
        rdx_viewer_core::facade::LogLevel::Error,
        rdx_viewer_core::facade::LogCategory::Session,
        format!("the pairing store's folder could not be made: {error}"),
    );
}

/// Names a run that keeps its state apart from the installed RDX's (`rdx` reads it too).
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) const STATE_DIR_VARIABLE: &str = "RDX_STATE_DIR";

/// A run that names its own state directory keeps no settings: the folder would be the
/// installed RDX's, which such a run (a test, a check) must not write. The pairings are
/// another matter: `pairing_store_root` still names the installed store, as it always did.
/// Each channel keeps its own folder, beside its own pairing store.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn settings_folder(state_dir: Option<&std::ffi::OsStr>) -> Option<String> {
    if state_dir.is_some() {
        return None;
    }
    // The LAN store and viewer settings share the account's channel directory.
    let store = rdx_control::installed_lan_root().ok()?;
    path_string(store.parent()?.to_path_buf())
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn path_string(path: std::path::PathBuf) -> Option<String> {
    path.into_os_string().into_string().ok()
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn a_run_with_its_own_state_directory_keeps_no_settings() {
        assert_eq!(settings_folder(Some(OsStr::new("isolated"))), None);
    }

    /// Passed before the isolation rule existed: it holds the other side, that an ordinary
    /// run still saves beside its channel's pairing store, on the release channel too.
    #[test]
    fn an_ordinary_run_keeps_settings_beside_the_pairing_store() {
        let store = rdx_control::installed_lan_root().expect("a pairing store");
        let expected = store
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned());
        assert_eq!(settings_folder(None), expected);
    }

    struct Quiet;

    impl LogSink for Quiet {
        fn log(
            &self,
            _level: rdx_viewer_core::facade::LogLevel,
            _category: rdx_viewer_core::facade::LogCategory,
            _message: String,
        ) {
        }
    }

    /// Before the app made the store's folder, every LAN join failed on an account where
    /// nothing else (a host, `rdx devices share-name`, a saved setting) had made it. The
    /// store is found from the account's own home, which no test can move, so this test
    /// writes the account's installed store: it runs only where asked, in an account that
    /// has none.
    #[test]
    #[ignore = "makes the account's installed pairing store; run it in an account that has none"]
    fn an_account_that_never_paired_opens_the_store_the_app_names() {
        let services = platform(Arc::new(Quiet)).expect("the platform's services");
        let root = std::path::PathBuf::from(services.pairing_store_root());
        let channel = match rdx_control::CHANNEL {
            "release" => rdx_session::lan::ExperimentalStoreChannel::Release,
            _ => rdx_session::lan::ExperimentalStoreChannel::Development,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let opened = runtime.block_on(rdx_session::lan::ExperimentalLanHelper::open(
            root,
            channel,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        ));
        assert_eq!(opened.err(), None);
    }
}
