//! A private directory for a test of the `development` feature's files, removed with it.

use crate::request::{wall_ms, Directory};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNT: AtomicU32 = AtomicU32::new(0);

pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub(crate) fn new(label: &str) -> Self {
        // A machine's shared temporary directory may be on a file system a test cannot use:
        // a run can name its scratch directory, as for the session crate's store tests.
        let parent =
            std::env::var_os("RDX_LAN_TEST_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
        let unique = format!(
            "rdx-viewer-core-{label}-{}-{}-{}",
            std::process::id(),
            wall_ms(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = parent.join(unique);
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    pub(crate) fn directory(&self) -> Directory {
        Directory::open(self.0.to_str().unwrap()).unwrap()
    }

    pub(crate) fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A shell that says nothing and joins nothing: the services, log and events of a test that
/// needs a `Shared` or an armed `Dev` and no session.
pub(crate) struct Quiet(pub Option<String>);

impl crate::facade::PlatformServices for Quiet {
    fn pairing_store_root(&self) -> String {
        String::new()
    }
    fn device_name(&self) -> String {
        String::new()
    }
    fn network_path(&self) -> crate::facade::NetworkPath {
        crate::facade::NetworkPath {
            class: crate::facade::InterfaceClass::Unknown,
            is_expensive: false,
            is_constrained: false,
        }
    }
    fn local_interfaces(&self) -> Vec<crate::facade::LocalInterface> {
        Vec::new()
    }
    fn log_sink(&self) -> std::sync::Arc<dyn crate::facade::LogSink> {
        std::sync::Arc::new(Quiet(None))
    }
    fn route_interface(&self, _destination: std::net::IpAddr) -> Option<u32> {
        None
    }
    fn observation_directory(&self) -> Option<String> {
        self.0.clone()
    }
    fn clipboard(&self) -> Option<std::sync::Arc<dyn crate::facade::PlatformClipboard>> {
        None
    }
    fn settings_root(&self) -> Option<String> {
        None
    }
}

impl crate::facade::LogSink for Quiet {
    fn log(
        &self,
        _level: crate::facade::LogLevel,
        _category: crate::facade::LogCategory,
        _message: String,
    ) {
    }
}

impl crate::facade::SessionEvents for Quiet {
    fn on_state(&self, _state: crate::facade::SessionState) {}
    fn on_stats(&self, _stats: crate::facade::SessionStats) {}
    fn on_cursor(&self, _event: crate::facade::CursorEvent) {}
    fn on_clipboard(&self, _event: crate::facade::ClipboardEvent) {}
    fn on_input(&self, _state: crate::facade::InputState) {}
    fn on_path(&self, _path: crate::facade::PathInfo) {}
    fn on_quality(&self, _status: crate::facade::QualityStatus) {}
    fn on_notice(&self, _notice: Option<crate::facade::QualityNotice>) {}
    fn on_audio(&self, _state: crate::facade::AudioState) {}
    fn on_displays(&self, _list: crate::facade::DisplayList) {}
    fn on_display_switched(&self, _switch: crate::facade::DisplaySwitch) {}
    fn on_app_window(&self, _window: crate::facade::AppWindow) {}
    fn on_mic(&self, _state: crate::facade::MicUiState) {}
}
