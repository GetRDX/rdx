//! The facade: everything a shell, or a generated Swift or Kotlin binding, sees of the core.
//!
//! Rules, which every item here keeps so that a generator can read the module as it is:
//! - Owned data only: no lifetime, no generic parameter and no borrowed slice in a public
//!   item.
//! - Objects live behind `Arc` and take `&self`.
//! - Events go through one callback trait that takes plain enums. Callbacks arrive on the
//!   core's own threads, never on a thread the shell may assume is its UI thread.
//! - Errors are plain enums.
//! - No `async fn` crosses the boundary: work runs on a runtime the session owns, and
//!   [`ViewerSession::close`] cancels at any stage, connecting included.
//! - Every entry point catches unwinding and turns it into `Failed { reason: Internal }`.
//! - No global state: two sessions in one process are independent.
//!
//! What never crosses the facade: a session's media keys, an address of the host or of any
//! peer, and video frames. Frames go from the endpoint's receive thread to the presenter
//! through `include/rdx_frame_sink.h`. A guest link's JPEG pictures are decoded here and cross
//! as pixels ([`GuestPicture`]), and its H.264 frames go to the presenter through the same
//! header ([`GuestSession::presenter_port`]); a guest link's secret never does. What does cross is this device's own interface
//! addresses, which the shell hands in ([`PlatformServices::local_interfaces`]), and the
//! host's public identity key, which is handed out ([`ViewerSession::host_key`]).
//!
//! [`InterfaceAddress`] holds a `std::net::IpAddr`, which a generator has no mapping for: a
//! binding carries it as its 4 or 16 bytes (`crate::bindings`).
//!
//! With the `bindings` feature every item here is annotated for UniFFI in proc-macro mode.
//! Three shapes follow from how a generator reads the module, and hold without the feature
//! too: a callback trait has no default bodies (the two display callbacks of
//! [`SessionEvents`] have them only where `bindings` is off, see `events`), an exported
//! `impl` block holds only what a generator can read (helpers and `development` calls stand
//! in blocks of their own, since a `cfg` on one method of an exported block is not seen), and
//! an error has a `Display`.
//!
//! The module is split along the lines its parts are filled in by, so that no two units edit
//! one file. Every item keeps its path `facade::<Item>`:
//! - `session`: [`ViewerSession`], what it is started with and the states it reports.
//! - `cursor`, `clipboard`: the session's calls for the cursor mode and for clipboard text.
//! - `services`: [`PlatformServices`] and what a shell answers it with.
//! - `events`: [`SessionEvents`] and what the cursor, clipboard, input and path events carry.
//! - `directory`: [`DeviceDirectory`], the home window's list.
//! - `pairing`: [`PairingEntry`], pairing with a nearby host from that list.
//! - `guest`: [`GuestSession`], a guest link opened as the browser's page opens one, and
//!   [`check_guest_link`], which says where a link goes before it is opened.
//! - `lan_pairing`: [`LanPairing`], pairing with a host by the LAN address it prints and its
//!   code, for a viewer with no such list, and that viewer's saved hosts
//!   ([`saved_lan_hosts`]) and whether each answers now ([`saved_lan_presence`]).
//! - `names`: [`GivenNames`], the names the owner gave Tailscale machines on this computer.
//! - `settings`: [`Settings`], the viewer's saved choices.
//! - `toolbar`: [`Toolbar`], the state card's actions and the words a shell shows.
//! - `quality`: [`QualitySettings`] and [`QualityStatus`], the session's calls for quality
//!   and the poor-connection notice.
//! - `audio`: [`AudioState`], the session's calls for sound and what the shell says of its
//!   output device.
//! - `displays`: [`DisplayList`], the host's displays and the call that switches between them.
//! - `app_window`: [`AppWindow`], the one application's window a session may show instead of
//!   the desktop, and the call that asks for another size of it.
//! - `apps`: [`host_apps`], the applications a Tailscale host can open for an app stream.
//! - `still`: [`ViewerSession::still_for`], a still the host takes itself, for Rust only.
//! - `words`: the words of the app's shells that are a choice, such as the statistics rows.
//! - `development`: what only a `development` build has.

mod app_window;
mod apps;
mod audio;
#[cfg(feature = "media")]
mod clipboard;
#[cfg(feature = "media")]
mod cursor;
#[cfg(feature = "development")]
mod development;
mod directory;
mod displays;
mod events;
mod guest;
mod lan_pairing;
#[cfg(not(feature = "media"))]
mod media_types;
mod mic;
mod names;
mod pairing;
mod quality;
mod services;
mod session;
mod settings;
#[cfg(feature = "media")]
mod still;
mod toolbar;
mod words;

pub use app_window::*;
pub use apps::*;
pub use audio::*;
#[cfg(feature = "development")]
pub use development::*;
pub use directory::*;
pub use displays::*;
pub use events::*;
pub use guest::*;
pub use lan_pairing::*;
pub use mic::*;
pub use names::*;
pub use pairing::*;
pub use quality::*;
pub use services::*;
pub use session::*;
pub use settings::*;
#[cfg(feature = "media")]
pub use still::*;
pub use toolbar::*;
pub use words::*;

#[cfg(feature = "development")]
pub use crate::fault::FaultError;
#[cfg(not(feature = "media"))]
pub use media_types::{AttemptReason, PathClass, VideoCodec};
pub use rdx_devices::settings::{AudioDelay, BitrateNetwork, SessionOpening, ShortcutKeys};
#[cfg(feature = "media")]
pub use rdx_direct_media::{PathClass, Reason as AttemptReason, VideoCodec};
pub use rdx_input::cursor::CursorMode;
pub use rdx_input::{Button, KeyTransition};
