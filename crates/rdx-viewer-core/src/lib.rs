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

#[cfg(all(feature = "development", not(unix)))]
compile_error!("the `development` feature reads and writes unix files: it needs a unix target");

// UniFFI's scaffolding for this crate, in proc-macro mode: no UDL file and no build script
// take part. The crate without the `bindings` feature holds none of it and pulls no `uniffi`.
#[cfg(feature = "bindings")]
uniffi::setup_scaffolding!();

mod app_window;
mod audio;
pub mod audio_port;
#[cfg(feature = "bindings")]
mod bindings;
mod clipboard;
mod clock;
mod connect;
mod cursor;
mod diagnostics;
mod directory;
mod displays;
pub mod facade;
#[cfg(feature = "development")]
mod fault;
pub mod frame_sink;
mod guest;
mod input;
#[cfg(feature = "development")]
mod journal;
mod lan_pairing;
mod lan_presence;
#[cfg(feature = "development")]
mod ledger;
mod log;
mod mic;
pub mod mic_port;
#[cfg(feature = "development")]
mod observe;
mod onlink;
mod pairing;
mod pinned_thumbnail;
#[cfg(feature = "development")]
mod probe;
mod quality;
#[cfg(feature = "development")]
mod request;
mod retry;
mod run;
mod shared;
mod stats;
mod still;
pub mod store;
#[cfg(all(test, feature = "development"))]
mod testchallenge;
#[cfg(all(test, feature = "development"))]
mod testdir;
mod told;
mod viewport;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;

// The Direct crate keeps a port constant of its own, since it must not depend on
// `rdx-protocol`. A session's signaling and its media share the one port.
const _: () = assert!(rdx_protocol::PUBLIC_PORT == rdx_direct_media::PUBLIC_PORT);

use facade::{PlatformServices, SessionEvents, StartError, StartOptions, Target, ViewerSession};
use rdx_session::LocalTailscale;
use std::sync::Arc;

/// [`ViewerSession::start`] with the local Tailscale to ask handed in. The trait is Rust's
/// alone, so this is no part of the facade. A LAN target asks no Tailscale, and `tailscale`
/// is then not used.
///
/// This is no second way to a Tailscale. On a computer where
/// `rdx_session::find_local_tailscale` looks for one, the only backend that may be handed
/// in is the one that lookup gave: a caller never finds a program or an endpoint another
/// way, also not when the lookup gave none or refused one. The other callers are a platform
/// that has no system Tailscale to look up, whose shell hands in what stands for it there,
/// and tests that stand one in.
///
/// The Tailscale is asked who the host is, for this viewer's own check that it joined the
/// device it was told to. It lets nobody in anywhere: a host judges its peers by its own.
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

/// What the core asks of a host for a session: no WebRTC peer, input, the view's size, the
/// host's cursor, the quality controls, HEVC 4:4:4 capability (selected only when the window's
/// `StartOptions::codec` explicitly prefers it and the presenter decodes it), clipboard text
/// where the shell has a clipboard to offer and pictures too where it moves them
/// (`has_pictures`, as [`facade::PlatformClipboard::pictures`] says), and sound where the shell
/// plays it (`has_audio`, as `StartOptions::audio`). Whoever joins a host for a session it
/// hands to [`start_admitted`] asks this, so that the session is the one a join of the core's
/// own would have made.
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

/// A session over signaling that a host already admitted, for the app's viewer owner: it
/// joins a host for a terminal, with the pairing code a person typed there where one is
/// needed, and the window that shows the desktop is the core's like any other.
///
/// This is no way in. `session` exists because a host let this computer in, over one of
/// the two ways there are, and the core judges nobody and asks no host anything to make
/// it. It uses what the two ends settled: a session that is not a `direct` one fails as
/// `NoBinding`, and a feature the host did not answer is not used.
///
/// The session's thread joins nothing. When the signaling ends the session fails, and
/// joining again is its maker's business, with a new session. The pairing store's role
/// that a session joined by a pairing rests on stays its maker's to hold for as long as
/// the session lives. `session` goes on being served by the runtime that made it, which
/// must go on running.
pub fn start_admitted(
    session: rdx_session::Session,
    options: StartOptions,
    services: Arc<dyn PlatformServices>,
    events: Arc<dyn SessionEvents>,
) -> Result<Arc<ViewerSession>, StartError> {
    ViewerSession::adopted(session, options, services, events, run::Loopback::REFUSED)
}
