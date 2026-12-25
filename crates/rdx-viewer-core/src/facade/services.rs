//! What only the platform knows, and where the core's log lines go.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

/// What kind of network an interface is on, as far as the platform says.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceClass {
    Unknown,
    Wired,
    Wifi,
    Cellular,
    Other,
}

/// The network path the platform currently prefers.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkPath {
    pub class: InterfaceClass,
    /// The platform counts traffic on it as costly, as on a cellular plan.
    pub is_expensive: bool,
    /// The person asked the platform to use little data on it.
    pub is_constrained: bool,
}

/// One address of a local interface.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InterfaceAddress {
    pub address: IpAddr,
    pub prefix_len: u8,
}

/// The family and the prefix length, never the address: an address goes to no log.
impl fmt::Debug for InterfaceAddress {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let family = if self.address.is_ipv4() { 4 } else { 6 };
        write!(out, "InterfaceAddress(ipv{family}/{})", self.prefix_len)
    }
}

/// One network interface of this computer. The core matches the host's offered addresses
/// against these to tell a path on the local network from one through a tunnel.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct LocalInterface {
    /// The system's index of the interface (`if_nametoindex`), which
    /// [`PlatformServices::route_interface`] answers with and a socket is bound to an
    /// interface by. 0 where the platform gives none: such an interface carries no routed
    /// entry.
    pub index: u32,
    /// `Wired` or `Wifi` only for an interface the platform itself calls an Ethernet or a
    /// Wi-Fi card; `Unknown` wherever that is not known. The core tries a private address
    /// of the host that lies behind a router only from an interface of those two classes,
    /// so a shell that names none gets the on-link rule alone.
    pub class: InterfaceClass,
    /// A tunnel, a point-to-point interface, or any interface that holds a tailnet address.
    pub is_tunnel: bool,
    pub is_up: bool,
    pub addresses: Vec<InterfaceAddress>,
}

/// How many addresses, never which.
impl fmt::Debug for LocalInterface {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("LocalInterface")
            .field("index", &self.index)
            .field("class", &self.class)
            .field("is_tunnel", &self.is_tunnel)
            .field("is_up", &self.is_up)
            .field("addresses", &self.addresses.len())
            .finish()
    }
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    /// Attempt lifecycle and session state changes: always logged, because a field problem
    /// is debugged from them.
    Notice,
    Info,
    Debug,
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogCategory {
    Session,
    Attempt,
    Path,
    Input,
    Media,
    /// The session's sound: its state changes, and counters only.
    Audio,
}

impl LogCategory {
    pub fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Attempt => "attempt",
            Self::Path => "path",
            Self::Input => "input",
            Self::Media => "media",
            Self::Audio => "audio",
        }
    }
}

/// Where the core's log lines go, such as `os_log` on Apple platforms. The core prints
/// nothing itself. A line never holds an address, a device or host name, a node id, key
/// material or anything of real input; paths appear as classes and ends as reason names.
/// Per-packet and per-frame events are counted, not logged, and a repeated line comes at
/// most once per 10 s with a count. Called on the core's threads: hand off and return.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait LogSink: Send + Sync {
    fn log(&self, level: LogLevel, category: LogCategory, message: String);
}

/// What only the platform knows. The core asks; it never reads these from the process.
///
/// Exported for both sides: `rdx-app` answers it with a Rust object that a shell takes and
/// hands back to Rust. A trait exported for foreign objects only reads every object it gets
/// back as the shell's own, and such a round trip fails on its first call.
#[cfg_attr(feature = "bindings", uniffi::export(rust, foreign))]
pub trait PlatformServices: Send + Sync {
    /// The folder of the LAN pairing store, as a path. The sidecar files are derived from
    /// the same root, and nothing is read or written outside it.
    ///
    /// On iOS it is `Library/Application Support/RDX/<channel>/LAN` in the app's own
    /// container, which the app finds and names: the core derives nothing from the home
    /// folder or the environment. The core makes `RDX/<channel>/LAN` where they are missing,
    /// the app's own with mode 0700, and refuses a root of any other shape (under Documents,
    /// Caches or tmp as well).
    ///
    /// Before it answers, the iOS shell makes the `RDX` folder itself and, on it:
    /// - sets `isExcludedFromBackup`, so no device or cloud backup carries this device's LAN
    ///   identity and its pairings to another device;
    /// - chooses its data protection class on purpose (recommended:
    ///   `completeUntilFirstUserAuthentication`, so a pairing made in the background after
    ///   the first unlock can still be saved), which the folders and files the core makes
    ///   below it take.
    ///
    /// The core sets neither: both are Foundation's (`URLResourceValues`, `FileProtectionType`),
    /// with no public call a Rust crate can make without linking Foundation into it.
    fn pairing_store_root(&self) -> String;
    /// This device's name as a host may show it. It is somebody's machine name: never logged.
    fn device_name(&self) -> String;
    fn network_path(&self) -> NetworkPath;
    /// Read at each attempt and at each upgrade round, never logged. Called on a thread of
    /// the core that may block, never on the session's own.
    fn local_interfaces(&self) -> Vec<LocalInterface>;
    /// The interface the system routes `destination` through right now, by its index as
    /// [`LocalInterface::index`] gives it: the platform's own routing answer (on Apple
    /// platforms a routing socket's `RTM_GET`). None when the platform cannot say: the core
    /// then tries no address of a host through a router, and uses only what is on-link, a
    /// tailnet address or the address it was admitted over. There is no default body (a
    /// callback trait of a binding has none), so a shell that cannot say answers None.
    ///
    /// It is asked because the local address of a connected socket does not show the
    /// interface: a tunnel can carry a family of addresses without holding one of them.
    /// The answer must come quickly and must not wait for the network; it is asked beside
    /// [`Self::local_interfaces`], on the same thread, for each address a host offers that
    /// is private and not on-link. `destination` is an address of the host: never logged.
    fn route_interface(&self, destination: IpAddr) -> Option<u32>;
    /// Where this session logs. Asked once, as the session starts, so `start` keeps its four
    /// arguments and a shell with several sessions may give each its own sink.
    fn log_sink(&self) -> Arc<dyn LogSink>;
    /// The viewer's private runtime directory (mode 0700, the account's own), where a
    /// `development` build looks for the requests that arm the latency probe and the session
    /// journal, and writes their journals. Asked once, as the session starts. None is no
    /// such directory; a build without the `development` feature never asks.
    fn observation_directory(&self) -> Option<String>;
    /// This computer's clipboard, for a session that settled the `clipboard` feature. None
    /// where the shell has none to offer: the session then offers no clipboard action.
    /// Asked once, as the session starts.
    fn clipboard(&self) -> Option<Arc<dyn PlatformClipboard>>;
    /// The folder that holds `viewer-settings.json`, as a path. Nothing is read or written
    /// outside it. None where the shell keeps no settings: a session then starts with what
    /// [`StartOptions`](super::StartOptions) says and saves nothing.
    fn settings_root(&self) -> Option<String>;
}

/// How a clipboard call of the platform failed. It carries no text and no reason beyond the
/// kind: clipboard contents reach no log, and neither does anything read from them.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardFailure {
    /// The clipboard holds no text.
    NoText,
    /// The platform refused access to the clipboard.
    Denied,
    /// Access must be asked for first ([`PlatformClipboard::request_access`]).
    AccessNeeded,
    /// The text is longer than the 256 KiB a transfer carries, or the picture larger than
    /// its 16 MiB.
    TooLarge,
    /// The deadline passed before the platform answered.
    TimedOut,
    Failed,
}

/// What a clipboard read gave. Its `Debug` says which, never the text: the text is the
/// person's.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardRead {
    Text {
        text: String,
    },
    /// A picture, as PNG, from [`PlatformClipboard::read_any`] only.
    Picture {
        png: Vec<u8>,
    },
    Failed {
        reason: ClipboardFailure,
    },
}

impl fmt::Debug for ClipboardRead {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { .. } => out.write_str("ClipboardRead::Text(..)"),
            Self::Picture { .. } => out.write_str("ClipboardRead::Picture(..)"),
            Self::Failed { reason } => write!(out, "ClipboardRead::Failed({reason:?})"),
        }
    }
}

/// This computer's clipboard, as the session's clipboard engine uses it (`docs/clipboard.md`):
/// one operation at a time, and success only after the platform's own call succeeded. An implementation never reads back what it wrote to make a success
/// of it. Each call is made on a thread of the core that may block, never on the session's
/// own, and must return within `deadline_ms` of the call, with `TimedOut` when it could not.
///
/// Exported for both sides, as [`PlatformServices`] is: `rdx-app`'s services hand a shell a
/// Rust clipboard.
#[cfg_attr(feature = "bindings", uniffi::export(rust, foreign))]
pub trait PlatformClipboard: Send + Sync {
    fn read_text(&self, deadline_ms: u32) -> ClipboardRead;
    /// The text, as [`Self::read_text`] reads it, or a picture as PNG where the clipboard
    /// holds no text. Asked only of a clipboard that says it moves [`Self::pictures`]; one
    /// that does not answers as `read_text` does.
    fn read_any(&self, deadline_ms: u32) -> ClipboardRead;
    /// None when the platform's write succeeded.
    fn write_text(&self, text: String, deadline_ms: u32) -> Option<ClipboardFailure>;
    /// Puts a picture, as PNG, on the clipboard. None when the platform's write succeeded;
    /// a clipboard that does not move [`Self::pictures`] answers `Failed`.
    fn write_picture(&self, png: Vec<u8>, deadline_ms: u32) -> Option<ClipboardFailure>;
    /// Whether this clipboard reads and writes pictures: a session asks the host for
    /// `clipboard-images` only where it does. Answered at once, from what the platform can.
    fn pictures(&self) -> bool;
    /// Asks the platform for clipboard access where it has such a step (macOS). None when
    /// access is there afterwards, also where no step exists.
    fn request_access(&self, deadline_ms: u32) -> Option<ClipboardFailure>;
    /// A number that changes whenever anything is copied to this computer's clipboard,
    /// read without reading the contents and without waiting for another program: the
    /// pasteboard's change count on macOS, the clipboard's sequence number on Windows.
    /// None where the platform has none; a session that syncs then sends this computer's
    /// text only as its view gains the focus and on a paste.
    fn change_mark(&self) -> Option<u64>;
}
