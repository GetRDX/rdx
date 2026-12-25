//! Why VA-API cannot be used here, and what went wrong while it was.

use std::fmt;
use std::path::PathBuf;

/// Why this machine cannot encode or decode H.264 through VA-API. Every case reads as a
/// sentence a person can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// VA-API exists on Linux only.
    NotLinux,
    /// `libva.so.2` or `libva-drm.so.2` could not be opened.
    Library { name: &'static str, detail: String },
    /// The library opened but lacks an entry point every libva 2 has.
    Symbol {
        library: &'static str,
        symbol: &'static str,
    },
    /// No GPU render node (`/dev/dri/renderD*`) exists.
    NoRenderNode,
    /// A render node exists but could not be opened, usually for want of the `render` group.
    RenderNode { path: PathBuf, detail: String },
    /// libva found no driver for the render node, or the driver failed to start.
    Initialize {
        path: PathBuf,
        status: i32,
        detail: String,
    },
    /// The driver has no H.264 encoder for 4:2:0 pictures.
    NoH264Encode { driver: String },
    /// The driver encodes H.264 but not at a constant bit rate, which RDX's rate control needs.
    NoConstantBitrate { driver: String },
    /// The driver has no H.264 decoder for 4:2:0 pictures.
    NoH264Decode { driver: String },
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLinux => write!(f, "VA-API is available on Linux only"),
            Self::Library { name, detail } => write!(
                f,
                "{name} could not be loaded ({detail}); install the VA-API runtime \
                 (libva2 and libva-drm2) and the driver for this GPU"
            ),
            Self::Symbol { library, symbol } => write!(
                f,
                "{library} has no {symbol}; it is older than libva 2 or not libva at all"
            ),
            Self::NoRenderNode => write!(
                f,
                "this computer has no GPU render node (/dev/dri/renderD*), so there is no \
                 hardware video encoder or decoder to use"
            ),
            Self::RenderNode { path, detail } => write!(
                f,
                "{} could not be opened ({detail}); the account may need to be in the \
                 render group",
                path.display()
            ),
            Self::Initialize {
                path,
                status,
                detail,
            } => write!(
                f,
                "VA-API could not start on {} ({detail}, status {status}); the GPU may have no \
                 VA-API driver installed",
                path.display()
            ),
            Self::NoH264Encode { driver } => {
                write!(f, "the VA-API driver ({driver}) cannot encode H.264")
            }
            Self::NoConstantBitrate { driver } => write!(
                f,
                "the VA-API driver ({driver}) encodes H.264 only without constant bit rate \
                 control, which RDX needs"
            ),
            Self::NoH264Decode { driver } => {
                write!(f, "the VA-API driver ({driver}) cannot decode H.264")
            }
        }
    }
}

impl std::error::Error for Unavailable {}

/// A stream the decoder cannot go on with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// A header is broken, or a parameter set or reference picture is missing: nothing decodes
    /// until the next IDR picture, so the caller asks the host for a key frame.
    NeedsKeyFrame(&'static str),
    /// The stream uses something this decoder does not take, such as interlaced pictures or B
    /// slices. RDX hosts never send it; another key frame would not help.
    Unsupported(&'static str),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedsKeyFrame(reason) => write!(f, "the stream needs a key frame: {reason}"),
            Self::Unsupported(reason) => write!(f, "the stream is not supported: {reason}"),
        }
    }
}

impl std::error::Error for StreamError {}

/// What an encoder or decoder call can fail with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable(Unavailable),
    /// The caller passed a value outside what the call takes.
    Invalid(&'static str),
    /// A libva call failed.
    Va {
        call: &'static str,
        status: i32,
        detail: String,
    },
    Stream(StreamError),
    /// The driver gave back something that cannot be used, such as an IDR picture without
    /// parameter sets or an image too small for its surface.
    Driver(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => reason.fmt(f),
            Self::Invalid(what) => write!(f, "invalid argument: {what}"),
            Self::Va {
                call,
                status,
                detail,
            } => write!(f, "{call} failed: {detail} (status {status})"),
            Self::Stream(error) => error.fmt(f),
            Self::Driver(what) => write!(f, "the VA-API driver misbehaved: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Unavailable> for Error {
    fn from(reason: Unavailable) -> Self {
        Self::Unavailable(reason)
    }
}

impl From<StreamError> for Error {
    fn from(error: StreamError) -> Self {
        Self::Stream(error)
    }
}
