//! The device directory, in process, and the hop from the core's threads to GPUI's.
//!
//! The core calls `DirectoryEvents` on its own threads and asks the shell to hand off and
//! return. Each `on_rows` puts one token in a channel of capacity one (a full channel already
//! says "read again", so further calls coalesce); a task on GPUI's foreground executor waits on
//! the channel and has the home window read the directory on the main thread. Each
//! `on_pairing` puts its state in a channel of its own with no bound, so every state reaches the
//! pairing sheet, in the core's order: a state is not a "read again" and is never coalesced.
//! Neither call calls into the core or waits.

use rdx_viewer_core::facade::{
    DeviceDirectory, DirectoryEvents, LogCategory, LogLevel, LogSink, PairingState,
    PlatformServices,
};
use std::sync::Arc;

struct Bridge {
    wake: async_channel::Sender<()>,
    pairing: async_channel::Sender<PairingState>,
}

impl DirectoryEvents for Bridge {
    fn on_rows(&self) {
        // Full means a wake is already waiting; closed means the window is gone.
        let _ = self.wake.try_send(());
    }

    fn on_pairing(&self, state: PairingState) {
        // Unbounded, so never full; closed means the window is gone, and its sheet with it.
        let _ = self.pairing.try_send(state);
    }
}

/// A directory that started, and what it tells the home window.
pub struct Started {
    pub directory: Arc<DeviceDirectory>,
    /// One token for any number of `on_rows`: read the directory again.
    pub wakes: async_channel::Receiver<()>,
    /// Every `on_pairing`, in order.
    pub pairing: async_channel::Receiver<PairingState>,
    /// The folder of the viewer's saved settings and the names given to machines, where this
    /// copy keeps one (`PlatformServices::settings_root`).
    pub settings_root: Option<String>,
}

/// The core's lines at Notice and above go to standard error. By the core's contract a line
/// holds no name or address.
pub(crate) struct StderrLog;

impl LogSink for StderrLog {
    fn log(&self, level: LogLevel, category: LogCategory, message: String) {
        if level <= LogLevel::Notice {
            eprintln!("[core {level:?} {}] {message}", category.name());
        }
    }
}

/// Starts a directory that only borrows the pairing store's outbound role (the interface's
/// viewer runs in another process), and the channels its wakes and pairing states arrive on.
/// None where it could not start, which is said on standard error in one line.
pub fn start(services: Option<Arc<dyn PlatformServices>>) -> Option<Started> {
    let services = services.or_else(|| {
        rdx_app::platform(Arc::new(StderrLog))
            .inspect_err(|error| eprintln!("The list of computers could not be started: {error}"))
            .ok()
    })?;
    let (wake, wakes) = async_channel::bounded(1);
    let (pairing, pairing_states) = async_channel::unbounded();
    let settings_root = services.settings_root();
    match DeviceDirectory::start_borrowing(services, Arc::new(Bridge { wake, pairing })) {
        Ok(directory) => Some(Started {
            directory,
            wakes,
            pairing: pairing_states,
            settings_root,
        }),
        Err(error) => {
            eprintln!("The list of computers could not be started: {error:?}");
            None
        }
    }
}
