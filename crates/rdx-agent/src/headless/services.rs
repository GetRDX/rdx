//! The platform services of an agent's session: what the app's shells answer for this
//! computer, with three exceptions. The clipboard is the session's own, in memory, so the
//! host's text never reaches this computer's clipboard and an agent never sends what the
//! person copied. No settings folder and no observation folder: the session saves nothing.

use std::io::Write;
use std::net::IpAddr;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use rdx_viewer_core::facade::{
    ClipboardFailure, ClipboardRead, LocalInterface, LogCategory, LogLevel, LogSink, NetworkPath,
    PlatformClipboard, PlatformServices,
};

/// What a clipboard transfer carries at most.
const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
/// Log lines waiting for standard error; past this they are dropped.
const LOG_QUEUE: usize = 256;

pub(crate) struct AgentServices {
    platform: Arc<dyn PlatformServices>,
    clipboard: Arc<MemoryClipboard>,
    /// The pairing store to join by in place of the installed one, as the CLI keeps it for a
    /// run with its own state directory.
    store_root: Option<String>,
}

impl AgentServices {
    /// This computer's services, or why this platform has none.
    pub(crate) fn new(
        clipboard: Arc<MemoryClipboard>,
        store_root: Option<String>,
    ) -> Result<Self, String> {
        let platform = rdx_app::platform(stderr_log()).map_err(|error| error.to_string())?;
        Ok(Self {
            platform,
            clipboard,
            store_root,
        })
    }
}

impl PlatformServices for AgentServices {
    fn pairing_store_root(&self) -> String {
        match &self.store_root {
            Some(root) => root.clone(),
            None => self.platform.pairing_store_root(),
        }
    }

    fn device_name(&self) -> String {
        self.platform.device_name()
    }

    fn network_path(&self) -> NetworkPath {
        self.platform.network_path()
    }

    fn local_interfaces(&self) -> Vec<LocalInterface> {
        self.platform.local_interfaces()
    }

    fn route_interface(&self, destination: IpAddr) -> Option<u32> {
        self.platform.route_interface(destination)
    }

    fn log_sink(&self) -> Arc<dyn LogSink> {
        self.platform.log_sink()
    }

    fn observation_directory(&self) -> Option<String> {
        None
    }

    fn clipboard(&self) -> Option<Arc<dyn PlatformClipboard>> {
        Some(self.clipboard.clone())
    }

    fn settings_root(&self) -> Option<String> {
        None
    }
}

/// The session's clipboard: the text the agent sends, or the text the host sent last.
#[derive(Default)]
pub(crate) struct MemoryClipboard {
    text: Mutex<Option<String>>,
}

impl MemoryClipboard {
    fn locked(&self) -> MutexGuard<'_, Option<String>> {
        self.text.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn put(&self, text: String) {
        *self.locked() = Some(text);
    }

    pub(crate) fn take(&self) -> Option<String> {
        self.locked().take()
    }

    pub(crate) fn clear(&self) {
        *self.locked() = None;
    }
}

impl PlatformClipboard for MemoryClipboard {
    fn read_text(&self, _deadline_ms: u32) -> ClipboardRead {
        match self.locked().clone() {
            Some(text) => ClipboardRead::Text { text },
            None => ClipboardRead::Failed {
                reason: ClipboardFailure::NoText,
            },
        }
    }

    fn write_text(&self, text: String, _deadline_ms: u32) -> Option<ClipboardFailure> {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Some(ClipboardFailure::TooLarge);
        }
        self.put(text);
        None
    }

    fn request_access(&self, _deadline_ms: u32) -> Option<ClipboardFailure> {
        None
    }

    /// Text alone: the agent's clipboard holds text.
    fn read_any(&self, deadline_ms: u32) -> ClipboardRead {
        self.read_text(deadline_ms)
    }

    fn write_picture(&self, _png: Vec<u8>, _deadline_ms: u32) -> Option<ClipboardFailure> {
        Some(ClipboardFailure::Failed)
    }

    fn pictures(&self) -> bool {
        false
    }

    /// The agent's clipboard moves only when it asks: its session keeps no settings, so it
    /// never syncs.
    fn change_mark(&self) -> Option<u64> {
        None
    }
}

/// The core's lines that are always logged, on standard error: standard output carries the
/// MCP messages. A line names no device, address or input (`LogSink`). One writer serves
/// every session of the process.
fn stderr_log() -> Arc<dyn LogSink> {
    static LOG: OnceLock<Arc<QueuedLog>> = OnceLock::new();
    LOG.get_or_init(|| Arc::new(QueuedLog::new(std::io::stderr())))
        .clone()
}

/// Hands each line to a thread of its own that writes it to `out`. The core logs on its
/// session thread, and an agent's client need not read standard error: a write that waits
/// for it must never hold the session, so a line that finds the queue full is dropped.
pub(super) struct QueuedLog {
    /// None when the writer could not be started: then nothing is logged.
    lines: Option<SyncSender<String>>,
}

impl QueuedLog {
    pub(super) fn new(mut out: impl Write + Send + 'static) -> Self {
        let (lines, queued) = mpsc::sync_channel::<String>(LOG_QUEUE);
        let writer = std::thread::Builder::new()
            .name("rdx-agent-log".into())
            .spawn(move || {
                for line in queued {
                    // A line that cannot be written has nowhere else to go.
                    let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
                }
            });
        Self {
            lines: writer.ok().map(|_| lines),
        }
    }
}

impl LogSink for QueuedLog {
    fn log(&self, level: LogLevel, category: LogCategory, message: String) {
        if level > LogLevel::Notice {
            return;
        }
        if let Some(lines) = &self.lines {
            let _ = lines.try_send(format!("rdx mcp: {} {message}\n", category.name()));
        }
    }
}
