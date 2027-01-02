//! What the generated bindings need beside the facade's own annotations: the types of other
//! crates that the facade names. Only a build with the `bindings` feature holds this module.

use rdx_devices::settings::{AudioDelay, BitrateNetwork, SessionOpening, ShortcutKeys};
use rdx_direct_media::{PathClass, Reason, VideoCodec};
use rdx_input::cursor::CursorMode;
use rdx_input::{Button, KeyTransition};
use rdx_words::app::{KeyboardKind, ModifierKey};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// An address crosses as its 4 or 16 bytes: nothing is parsed, and no text of it exists.
uniffi::custom_type!(IpAddr, Vec<u8>, {
    remote,
    lower: |address| match address {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    },
    try_lift: |bytes| {
        if let Ok(v4) = <[u8; 4]>::try_from(bytes.as_slice()) {
            Ok(IpAddr::V4(Ipv4Addr::from(v4)))
        } else if let Ok(v6) = <[u8; 16]>::try_from(bytes.as_slice()) {
            Ok(IpAddr::V6(Ipv6Addr::from(v6)))
        } else {
            Err(uniffi::deps::anyhow::anyhow!("an address is 4 or 16 bytes"))
        }
    },
});

// The enums of `rdx-direct-media`, `rdx-input` and `rdx-devices` that the facade names. Each is written
// out again here: UniFFI reads a type's shape from its tokens, so a type of another crate
// is either annotated in that crate (which then depends on `uniffi`) or mirrored where it
// is used. The generated lowering match is exhaustive. Omitting a variant fails with
// E0004 at the remote(Enum) annotation, rather than accepting a newer variant silently.
#[uniffi::remote(Enum)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    Hevc444,
}

#[uniffi::remote(Enum)]
pub enum PathClass {
    Wired,
    Wifi,
    Tailscale,
    Other,
}

#[uniffi::remote(Enum)]
#[uniffi(name = "AttemptReason")]
pub enum Reason {
    None,
    HandshakeTimeout,
    LivenessTimeout,
    LossStorm,
    DecodeFailure,
    EncoderFailure,
    NoVideo,
    ClosedByPeer,
    InternalError,
    RateLimited,
    Disabled,
    SessionEnding,
    RttTooHigh,
    Unsupported,
    BindFailed,
    InvalidAnswer,
    UserStopped,
    Superseded,
    AnswerTimeout,
    InvalidOffer,
    SocketError,
    PathMtu,
    NoHello,
    TargetRefused,
    InputStalled,
    InputLimit,
}

#[uniffi::remote(Enum)]
pub enum Button {
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
}

#[uniffi::remote(Enum)]
pub enum KeyTransition {
    Up,
    Down,
    Repeat,
}

#[uniffi::remote(Enum)]
pub enum CursorMode {
    Local,
    Remote,
}

#[uniffi::remote(Enum)]
pub enum ShortcutKeys {
    Standard,
    ControlAlt,
    ControlShift,
    AltShift,
}

#[uniffi::remote(Enum)]
pub enum SessionOpening {
    Window,
    Fullscreen,
}

#[uniffi::remote(Enum)]
pub enum AudioDelay {
    Lowest,
    Balanced,
    Smoothest,
}

#[uniffi::remote(Enum)]
pub enum BitrateNetwork {
    Local,
    Remote,
    Cellular,
}

#[uniffi::remote(Enum)]
pub enum KeyboardKind {
    Apple,
    Windows,
}

#[uniffi::remote(Enum)]
pub enum ModifierKey {
    Control,
    Shift,
    Alt,
    Meta,
}
