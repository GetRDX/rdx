//! What the RDX app's windows show and decide, in plain Rust that runs without a window. The
//! GPUI interface (`apps/interface`) draws the home window from it (the device list, the
//! pairing sheet, the pages that ask the installed `rdx`, the settings and the updater); the
//! Windows and Linux apps draw the session pill, its popovers and cards from [`model`] and
//! use [`displays`], [`send_keys`], [`settings`], [`shown`] and [`words`] beside it. The Swift
//! app does not use this crate.
//!
//! What decides something with no part of the core: the pill's keys and who has the keyboard
//! ([`keys`]), Send Keys ([`send_keys`]), the toast's clock ([`toast`]), how things come and
//! go ([`motion`]), prompts and what the app tells its single instance ([`shown`]). What is
//! made of the core's state and words: the pill's buttons, popovers and cards ([`model`]),
//! the clipboard menu ([`clipboard`]), the host's displays ([`displays`]), the home list
//! ([`home`]), the pairing sheet ([`pairing`]), the pages that ask `rdx` ([`hub`]), a
//! device's sheet ([`device_sheet`]), the pairing invitation's QR code ([`qr`]), saved
//! choices ([`settings`]), the Settings page ([`settings_sheet`]), the updater
//! ([`updater`]), the computer list's wait ([`list_load`]), the skeleton's pulse
//! ([`skeleton`]) and the words ([`words`]).

pub mod hold;
pub mod keys;
pub mod motion;
pub mod prompt;
pub mod send_keys;
pub mod shown;
pub mod toast;

pub mod addresses;
pub mod clipboard;
pub mod connect;
pub mod device_sheet;
pub mod displays;
pub mod home;
pub mod hub;
pub mod list_load;
pub mod model;
pub mod pairing;
pub mod qr;
pub mod settings;
pub mod settings_sheet;
pub mod skeleton;
pub mod updater;
pub mod words;
