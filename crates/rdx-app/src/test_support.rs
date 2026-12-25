//! What the owner's and the instance's tests stand in with for a shell: the core's
//! services, the session windows, and private directories.

use crate::app::SessionWindows;
use rdx_viewer_core::facade::{
    InterfaceClass, LocalInterface, LogCategory, LogLevel, LogSink, NetworkPath, PlatformClipboard,
    PlatformServices,
};
use std::net::IpAddr;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a test waits for anything another thread or process does.
pub(crate) const WAIT: Duration = Duration::from_secs(20);

/// A private directory of its own (mode 0700), removed with everything in it.
#[cfg(unix)]
pub(crate) struct Root(pub std::path::PathBuf);

#[cfg(unix)]
impl Root {
    /// Under `RDX_LAN_TEST_ROOT` where a run names one, since the pairing store takes only
    /// some file systems; the owner's socket lives in [`Root::short`].
    pub fn new(label: &str) -> Self {
        let parent =
            std::env::var_os("RDX_LAN_TEST_ROOT").map_or_else(shared_tmp, std::path::PathBuf::from);
        Self::under(&parent, label)
    }

    /// In the shared temporary directory, whose short path fits a socket's address.
    pub fn short(label: &str) -> Self {
        Self::under(&shared_tmp(), label)
    }

    fn under(parent: &std::path::Path, label: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        // The clock is read in microseconds on macOS: two tests that run together can read
        // the same time, so each directory also takes a number of this process's own.
        static MADE: AtomicU64 = AtomicU64::new(0);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("rdx-app-{label}-{}-{made}-{unique}", std::process::id());
        let path = parent.join(name);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }

    pub fn path(&self) -> String {
        self.0.to_str().unwrap().to_owned()
    }
}

#[cfg(unix)]
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
pub(crate) fn shared_tmp() -> std::path::PathBuf {
    let shared = if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    };
    std::path::PathBuf::from(shared)
}

/// What the core asks of the shell, with the pairing store under `root` and the viewer's
/// settings, where it keeps them, under `settings`.
pub(crate) struct Services {
    pub root: String,
    pub settings: Option<String>,
}

struct Quiet;

impl LogSink for Quiet {
    fn log(&self, _level: LogLevel, _category: LogCategory, _message: String) {}
}

impl PlatformServices for Services {
    fn pairing_store_root(&self) -> String {
        self.root.clone()
    }
    fn device_name(&self) -> String {
        "viewer".into()
    }
    fn network_path(&self) -> NetworkPath {
        NetworkPath {
            class: InterfaceClass::Unknown,
            is_expensive: false,
            is_constrained: false,
        }
    }
    fn local_interfaces(&self) -> Vec<LocalInterface> {
        Vec::new()
    }
    fn route_interface(&self, _destination: IpAddr) -> Option<u32> {
        None
    }
    fn log_sink(&self) -> Arc<dyn LogSink> {
        Arc::new(Quiet)
    }
    fn observation_directory(&self) -> Option<String> {
        None
    }
    fn clipboard(&self) -> Option<Arc<dyn PlatformClipboard>> {
        None
    }
    fn settings_root(&self) -> Option<String> {
        self.settings.clone()
    }
}

/// What the owner or the instance asked of the shell's windows, in order.
#[derive(Debug, PartialEq)]
pub(crate) enum Asked {
    Open(u64),
    Close(u64),
    Home,
}

pub(crate) struct Windows(Mutex<std_mpsc::Sender<Asked>>);

impl Windows {
    pub fn new() -> (Arc<Self>, std_mpsc::Receiver<Asked>) {
        let (asked, heard) = std_mpsc::channel();
        (Arc::new(Self(Mutex::new(asked))), heard)
    }

    fn ask(&self, asked: Asked) {
        let _ = self.0.lock().unwrap().send(asked);
    }
}

impl SessionWindows for Windows {
    fn open_session(&self, window: u64) {
        self.ask(Asked::Open(window));
    }
    fn close_session(&self, window: u64) {
        self.ask(Asked::Close(window));
    }
    fn raise_home(&self) {
        self.ask(Asked::Home);
    }
}
