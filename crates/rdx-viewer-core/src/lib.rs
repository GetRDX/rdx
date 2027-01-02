//! The RDX viewer as a library with no platform in it: joining a host over Tailscale or a
//! saved LAN pairing, the Direct endpoint, path probing, the session's states and retries,
//! viewer-side input and the viewport policy (the standalone Direct session design, "Viewer:
//! core, facade, shell").
//!
//! It has no window, no video decoder and no presenter, and it assumes no process: it never
//! reads arguments or the environment, prints, holds a file descriptor it was not given, or
//! exits. A shell supplies what the platform knows through [`facade::PlatformServices`] and
//! shows frames through the C interface in `include/rdx_frame_sink.h`. The pictures it does
//! decode are still images: a cursor's PNG shapes, and the JPEG pictures of a guest link it
//! opens (`facade::GuestSession`, the browser guest page's session over `rdx-guest`).
//!
//! It depends on `rdx-session`, `rdx-direct-media`, `rdx-guest`, `rdx-input`, `rdx-protocol`,
//! `rdx-devices` and `rdx-words`, and never on `rdx-control`, `rdx-media` or `rdx-host`: it
//! enables neither `host` nor `installed-paths` of `rdx-session`, and neither does a crate
//! it depends on.
//!
//! [`facade`] is the only module a binding generator reads (the `bindings` feature, for the
//! macOS app's Swift). What cannot cross a binding stands beside it: the local Tailscale to ask is passed by
//! [`start_with_tailscale`], [`frame_sink`] gives the handle by which a presenter is
//! attached in C, and [`store`] is the process's one holder of the pairing store's outbound
//! role, which the app's owner shares with the sessions and the home window's list.
//!
//! A session is one thread of its own (`run`), which joins the host and then owns the
//! signaling session and one Direct endpoint at a time. The facade's calls return at once:
//! input goes straight onto the endpoint's lane from the calling thread, and everything
//! else is a word left for the session's thread.

#![cfg_attr(not(feature = "media"), allow(dead_code))]

#[cfg(all(feature = "development", not(unix)))]
compile_error!("the `development` feature reads and writes unix files: it needs a unix target");

// UniFFI's scaffolding for this crate, in proc-macro mode: no UDL file and no build script
// take part. The crate without the `bindings` feature holds none of it and pulls no `uniffi`.
#[cfg(feature = "bindings")]
uniffi::setup_scaffolding!();

#[cfg(feature = "media")]
mod app_window;
#[cfg(feature = "media")]
mod audio;
#[cfg(feature = "media")]
pub mod audio_port;
#[cfg(feature = "bindings")]
mod bindings;
#[cfg(feature = "media")]
mod clipboard;
mod clock;
mod connect;
#[cfg(feature = "media")]
mod cursor;
#[cfg(feature = "media")]
mod diagnostics;
mod directory;
mod displays;
pub mod facade;
#[cfg(feature = "development")]
mod fault;
#[cfg(feature = "media")]
pub mod frame_sink;
#[cfg(feature = "media")]
mod guest;
#[cfg(feature = "media")]
mod input;
#[cfg(feature = "development")]
mod journal;
mod lan_pairing;
mod lan_presence;
#[cfg(feature = "development")]
mod ledger;
mod log;
#[cfg(feature = "media")]
mod mic;
#[cfg(feature = "media")]
pub mod mic_port;
#[cfg(feature = "development")]
mod observe;
#[cfg(feature = "media")]
mod onlink;
mod pairing;
mod pinned_thumbnail;
#[cfg(feature = "development")]
mod probe;
#[cfg(feature = "media")]
mod quality;
#[cfg(feature = "development")]
mod request;
mod retry;
#[cfg(feature = "media")]
mod run;
#[cfg(feature = "media")]
mod shared;
#[cfg(feature = "media")]
mod stats;
#[cfg(feature = "media")]
mod still;
pub mod store;
#[cfg(all(test, feature = "development"))]
mod testchallenge;
#[cfg(all(test, feature = "development"))]
mod testdir;
mod told;
#[cfg(feature = "media")]
mod viewport;

#[cfg(all(test, feature = "media", any(target_os = "macos", target_os = "linux")))]
mod tests;

#[cfg(feature = "media")]
const _: () = assert!(rdx_protocol::PUBLIC_PORT == rdx_direct_media::PUBLIC_PORT);

#[cfg(feature = "media")]
use facade::{PlatformServices, SessionEvents, StartError, StartOptions, Target, ViewerSession};
#[cfg(feature = "media")]
use rdx_session::LocalTailscale;
#[cfg(feature = "media")]
use std::sync::Arc;

#[cfg(feature = "media")]
pub fn start_with_tailscale(
    target: Target,
    options: StartOptions,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn SessionEvents>,
    tailscale: Arc<dyn LocalTailscale>,
) -> Result<Arc<ViewerSession>, StartError> {
    let asking = connect::Asking::Given(tailscale);
    ViewerSession::started(
        target,
        options,
        services,
        events,
        asking,
        run::Loopback::REFUSED,
    )
}

#[cfg(feature = "media")]
pub fn desktop_request(
    has_clipboard: bool,
    has_pictures: bool,
    has_audio: bool,
) -> rdx_session::DesktopRequest {
    connect::request(connect::Wants {
        clipboard: has_clipboard,
        clipboard_images: has_pictures,
        audio: has_audio,
        app_window: false,
        stills: false,
        hevc_444: true,
    })
}

#[cfg(feature = "media")]
pub fn start_admitted(
    session: rdx_session::Session,
    options: StartOptions,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn SessionEvents>,
) -> Result<Arc<ViewerSession>, StartError> {
    ViewerSession::adopted(session, options, services, events, run::Loopback::REFUSED)
}
