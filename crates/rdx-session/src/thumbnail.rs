//! A small picture of a host's main display, sent before any session to a peer the host let
//! in, as a status is. It is what the phone's list of computers shows of each one.

/// The most bytes one picture has. A host whose picture is larger sends none.
pub const MAX_THUMBNAIL_BYTES: usize = 96 * 1024;

/// The bytes every JPEG file begins with: its start-of-image marker and the first byte of the
/// marker after it.
#[cfg(any(feature = "host", feature = "experimental-lan"))]
const JPEG_START: [u8; 3] = [0xff, 0xd8, 0xff];

/// What a host answered when asked for its picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailAnswer {
    /// The JPEG bytes of its main display, as it sent them.
    Picture(Vec<u8>),
    /// The host sends no picture: it is from before them, or its hosting mode has none.
    Unsupported,
}

/// Whether `jpeg` keeps the picture's rules: some bytes and no more than
/// [`MAX_THUMBNAIL_BYTES`], beginning as a JPEG file does. Nothing more of the file is read
/// here: a viewer decodes it with its platform's own decoder, which is what refuses the rest.
#[cfg(any(feature = "host", feature = "experimental-lan"))]
pub(crate) fn is_carried(jpeg: &[u8]) -> bool {
    jpeg.len() <= MAX_THUMBNAIL_BYTES && jpeg.starts_with(&JPEG_START)
}
