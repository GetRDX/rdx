//! Stills: lossless PNG pictures of a host's displays, or of the application window a session
//! shows, which the viewer asks for on a `direct` session that settled `stills`
//! (`docs/superpowers/specs/2026-11-03-native-screenshot-design.md`, "The wire").
//!
//! The messages ride the still signal, on a one-slot lane of its own that the writer takes after
//! every other lane (`Session::enqueue_still`). The viewer asks with `request` and may `cancel`;
//! the host answers each request with exactly one end: `begin`, the chunks of every image in
//! order and `complete`, or `failed` in place of any of them. One still is open at a time.
//!
//! [`StillHost`] and [`StillViewer`] are the two ends' rules, without I/O and without a clock:
//! the host's loop and the viewer core each drive one, so both ends share one reading of the
//! wire. A still shows only what its session could show by itself, and settling `stills` admits
//! nobody: everything here runs on a session that was already let in.
//!
//! Nothing here has `Debug` that shows an image's bytes, and nothing logs them.

use crate::{clipboard::png_size, Error, Role};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// The most images one still holds: one for each display of a host's list.
pub const MAX_IMAGES: usize = 16;
/// The longest side of an image, in pixels.
pub const MAX_SIDE: u32 = 16_384;
/// The most bytes of one image's PNG.
pub const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// The most bytes of all the images of one still together.
pub const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;
/// The most bytes one chunk carries, before its base64.
pub const CHUNK_BYTES: usize = 16 * 1024;
/// The longest frame a still signal may be on the wire, a chunk of [`CHUNK_BYTES`] with the
/// longest offset and sequence included.
pub const MAX_ENCODED_FRAME: usize = 24 * 1024;
/// How many `failed` answers a host keeps unsent, whatever their reason (`busy`, `cancelled`,
/// or the end of a still it took), the open still's end to come counted among them. A viewer
/// asks for one still at a time and waits for its end, so only one that breaks that rule fills
/// them.
const MAX_ANSWERS: usize = 16;

/// The name of one still: 32 lowercase hexadecimal characters, made from 16 random bytes by the
/// viewer that asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StillId(String);

impl StillId {
    pub fn random() -> Result<Self, Error> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).map_err(|_| Error::Io)?;
        Ok(Self(
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StillId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let is_hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        if value.len() == 32 && value.bytes().all(is_hex) {
            Ok(Self(value))
        } else {
            Err("invalid still identifier")
        }
    }
}

impl From<StillId> for String {
    fn from(value: StillId) -> Self {
        value.0
    }
}

/// What a still shows: the application window the session shows, one display of the
/// session's display list by its id (1 to 255), or every display of that list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StillTarget {
    Window {},
    Display { display: u8 },
    Displays {},
}

impl StillTarget {
    fn is_valid(self) -> bool {
        !matches!(self, Self::Display { display: 0 })
    }
}

/// Why a host took no still, in place of any of its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StillReason {
    /// Another still is open.
    Busy,
    /// The display id is not one of the session's list.
    UnknownDisplay,
    /// The session shows no application window now.
    NoWindow,
    /// Nothing is shown that a still could take, as at the login window.
    NotShown,
    /// The host cannot take stills now, as without its Screen Recording grant.
    Unavailable,
    /// The images are over the caps.
    TooLarge,
    /// The capture failed.
    CaptureFailed,
    /// The capture took longer than the host waits.
    TimedOut,
    /// The viewer cancelled the still.
    Cancelled,
}

/// One image of a still as its `begin` declares it: the display it shows (none for an
/// application window), its size in pixels and its PNG's length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StillImage {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub display: Option<u8>,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
}

/// A display that is named is a number: `null` is no way of naming none, which is left out.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    u8::deserialize(deserializer).map(Some)
}

impl StillImage {
    fn is_valid(&self) -> bool {
        self.display != Some(0)
            && (1..=MAX_SIDE).contains(&self.width)
            && (1..=MAX_SIDE).contains(&self.height)
            && (1..=MAX_IMAGE_BYTES).contains(&self.bytes)
    }
}

/// One message of the still signal. No `Debug`: a chunk holds a picture of the host's screen.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StillMessage {
    /// Viewer to host: take a still of `target`.
    Request { id: StillId, target: StillTarget },
    /// Viewer to host: the still `id` is no longer wanted.
    Cancel { id: StillId },
    /// Host to viewer: the images that follow, in their order.
    Begin {
        id: StillId,
        images: Vec<StillImage>,
    },
    /// Host to viewer: bytes of image `image` (its place in `begin`) from `offset`.
    Chunk {
        id: StillId,
        image: u8,
        offset: usize,
        #[serde(with = "chunk_encoding")]
        bytes: Vec<u8>,
    },
    /// Host to viewer: every byte of every image was sent.
    Complete { id: StillId },
    /// Host to viewer: no still, and why.
    Failed { id: StillId, reason: StillReason },
}

impl StillMessage {
    pub fn id(&self) -> &StillId {
        match self {
            Self::Request { id, .. }
            | Self::Cancel { id }
            | Self::Begin { id, .. }
            | Self::Chunk { id, .. }
            | Self::Complete { id }
            | Self::Failed { id, .. } => id,
        }
    }

    /// The end that sends this message: the viewer asks and cancels, and the host answers.
    pub fn sender(&self) -> Role {
        match self {
            Self::Request { .. } | Self::Cancel { .. } => Role::Viewer,
            Self::Begin { .. }
            | Self::Chunk { .. }
            | Self::Complete { .. }
            | Self::Failed { .. } => Role::Host,
        }
    }

    /// What a message must be by itself, whatever still it names: a display id of 1 to 255, 1
    /// to [`MAX_IMAGES`] images each within [`MAX_SIDE`] and [`MAX_IMAGE_BYTES`] and all within
    /// [`MAX_TOTAL_BYTES`], and a chunk of 1 to [`CHUNK_BYTES`] that ends within an image's
    /// cap. Which still it names, and the order, are for the end that reads it.
    pub fn validate(&self) -> Result<(), Error> {
        let valid = match self {
            Self::Request { target, .. } => target.is_valid(),
            Self::Begin { images, .. } => {
                let total = images
                    .iter()
                    .try_fold(0_usize, |total, image| total.checked_add(image.bytes));
                (1..=MAX_IMAGES).contains(&images.len())
                    && images.iter().all(StillImage::is_valid)
                    && total.is_some_and(|total| total <= MAX_TOTAL_BYTES)
            }
            Self::Chunk {
                image,
                offset,
                bytes,
                ..
            } => {
                !bytes.is_empty()
                    && bytes.len() <= CHUNK_BYTES
                    && usize::from(*image) < MAX_IMAGES
                    && offset
                        .checked_add(bytes.len())
                        .is_some_and(|end| end <= MAX_IMAGE_BYTES)
            }
            Self::Cancel { .. } | Self::Complete { .. } | Self::Failed { .. } => true,
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidProtocol)
        }
    }
}

/// A chunk's bytes as canonical base64 of at most [`CHUNK_BYTES`]: one chunk has one encoding,
/// as a clipboard chunk has.
mod chunk_encoding {
    use super::CHUNK_BYTES;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(D::Error::custom("still chunk exceeds limit"));
        }
        let bytes = STANDARD
            .decode(&encoded)
            .map_err(|_| D::Error::custom("invalid still chunk encoding"))?;
        if bytes.len() > CHUNK_BYTES || STANDARD.encode(&bytes) != encoded {
            return Err(D::Error::custom("invalid still chunk encoding"));
        }
        Ok(bytes)
    }
}

/// One image the host's platform took: the display it shows (none for an application window)
/// and its PNG. No `Debug`: it holds a picture of the host's screen.
pub struct TakenImage {
    pub display: Option<u8>,
    pub png: Vec<u8>,
}

/// One image of a still, as the viewer received and checked it: the display it shows (none for
/// an application window), its size in pixels from its IHDR, and its PNG bytes exactly as the
/// host sent them. Its `Debug` leaves the bytes out.
#[derive(Clone, PartialEq, Eq)]
pub struct Still {
    pub display: Option<u8>,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

impl std::fmt::Debug for Still {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Still")
            .field("display", &self.display)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.png.len())
            .finish()
    }
}

/// Whether `images` are what a request of `target` is answered with: one image of no display
/// for a window, one of that display for a display, and one for each of several different
/// displays for every display.
fn answers(target: StillTarget, displays: &[Option<u8>]) -> bool {
    match target {
        StillTarget::Window {} => displays == [None],
        StillTarget::Display { display } => displays == [Some(display)],
        StillTarget::Displays {} => {
            let is_repeated =
                |(index, display): (usize, &Option<u8>)| displays[..index].contains(display);
            !displays.is_empty()
                && displays.iter().all(Option::is_some)
                && !displays.iter().enumerate().any(is_repeated)
        }
    }
}

/// The host's still that is being sent: its `begin`, each image's chunks in order, then
/// `complete`.
struct Sending {
    id: StillId,
    images: Vec<Vec<u8>>,
    declared: Option<Vec<StillImage>>,
    image: usize,
    offset: usize,
}

impl Sending {
    /// What the platform took for `target`, checked as the viewer will check it, so that a
    /// still the viewer would refuse is never sent: too many images, or bytes over the caps,
    /// are `too_large`; images that do not answer the target, or that are no PNG within the
    /// rules, are `capture_failed`.
    fn of(id: StillId, target: StillTarget, taken: Vec<TakenImage>) -> Result<Self, StillReason> {
        let total = taken
            .iter()
            .try_fold(0_usize, |total, image| total.checked_add(image.png.len()));
        let is_over = taken.len() > MAX_IMAGES
            || taken.iter().any(|image| image.png.len() > MAX_IMAGE_BYTES)
            || total.is_none_or(|total| total > MAX_TOTAL_BYTES);
        if is_over {
            return Err(StillReason::TooLarge);
        }
        let displays: Vec<Option<u8>> = taken.iter().map(|image| image.display).collect();
        if !answers(target, &displays) {
            return Err(StillReason::CaptureFailed);
        }
        let mut declared = Vec::with_capacity(taken.len());
        let mut images = Vec::with_capacity(taken.len());
        for image in taken {
            let (width, height) =
                png_size(&image.png, MAX_IMAGE_BYTES).map_err(|_| StillReason::CaptureFailed)?;
            declared.push(StillImage {
                display: image.display,
                width,
                height,
                bytes: image.png.len(),
            });
            images.push(image.png);
        }
        Ok(Self {
            id,
            images,
            declared: Some(declared),
            image: 0,
            offset: 0,
        })
    }

    /// The next message, and whether it is the last.
    fn next(&mut self) -> (StillMessage, bool) {
        let id = self.id.clone();
        if let Some(images) = self.declared.take() {
            return (StillMessage::Begin { id, images }, false);
        }
        while self.image < self.images.len() {
            let bytes = &self.images[self.image];
            if self.offset < bytes.len() {
                let start = self.offset;
                self.offset = (start + CHUNK_BYTES).min(bytes.len());
                let chunk = StillMessage::Chunk {
                    id,
                    image: self.image as u8,
                    offset: start,
                    bytes: bytes[start..self.offset].to_vec(),
                };
                return (chunk, false);
            }
            self.image += 1;
            self.offset = 0;
        }
        (StillMessage::Complete { id }, true)
    }
}

/// A still the host is to take now: its name and what it shows. The host's loop maps the
/// target to its own displays or window, hands it to the platform and gives the answer to
/// [`StillHost::taken`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    pub id: StillId,
    pub target: StillTarget,
}

enum HostStage {
    Taking(StillTarget),
    Sending(Sending),
}

struct HostOpen {
    id: StillId,
    stage: HostStage,
}

/// The host's end of the still signal: one still at a time, a second request turned away as
/// `busy`, a cancel of the open still answered `cancelled`, and a cancel of any other ignored,
/// since it can cross that still's end.
///
/// The loop gives it what the viewer sent ([`Self::receive`]), what the platform took
/// ([`Self::taken`]) and its own timeouts ([`Self::fail`]), and writes what
/// [`Self::next_message`] gives on the still lane, one message at a time, keeping a message
/// the lane did not take until it does. Answers to requests it turned away go first.
#[derive(Default)]
pub struct StillHost {
    open: Option<HostOpen>,
    answers: VecDeque<StillMessage>,
}

impl StillHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// One still signal from the viewer. A [`Take`] when the platform is to take a still now.
    /// A message only a host sends, a request that repeats the open still's name, and more
    /// turned-away requests than the host keeps answers for are protocol errors.
    pub fn receive(&mut self, message: StillMessage) -> Result<Option<Take>, Error> {
        message.validate()?;
        match message {
            StillMessage::Request { id, target } => self.request(id, target),
            StillMessage::Cancel { id } => {
                if self.open.as_ref().is_some_and(|open| open.id == id) {
                    self.end(StillReason::Cancelled);
                }
                Ok(None)
            }
            StillMessage::Begin { .. }
            | StillMessage::Chunk { .. }
            | StillMessage::Complete { .. }
            | StillMessage::Failed { .. } => Err(Error::InvalidProtocol),
        }
    }

    fn request(&mut self, id: StillId, target: StillTarget) -> Result<Option<Take>, Error> {
        // The open still's own end is an answer to come, so it counts: the cancel, the
        // timeout or the failure that ends it always has room, and no more than
        // `MAX_ANSWERS` answers ever wait.
        let held = self.answers.len() + usize::from(self.open.is_some());
        if held >= MAX_ANSWERS {
            return Err(Error::LimitExceeded);
        }
        let Some(open) = &self.open else {
            self.open = Some(HostOpen {
                id: id.clone(),
                stage: HostStage::Taking(target),
            });
            return Ok(Some(Take { id, target }));
        };
        if open.id == id {
            return Err(Error::InvalidProtocol);
        }
        let reason = StillReason::Busy;
        self.answers.push_back(StillMessage::Failed { id, reason });
        Ok(None)
    }

    /// The still that is being taken or sent, if any.
    pub fn open(&self) -> Option<&StillId> {
        self.open.as_ref().map(|open| &open.id)
    }

    /// Whether the platform is taking the open still: the loop's timeout runs while it is.
    pub fn is_taking(&self) -> bool {
        matches!(
            self.open,
            Some(HostOpen {
                stage: HostStage::Taking(_),
                ..
            })
        )
    }

    /// What the platform took for `id`, or why it took none. Nothing for a still that is no
    /// longer being taken (cancelled, timed out, or another one), whose answer is let go of.
    /// Images over the caps end the still as `too_large`, and images that do not answer its
    /// target or are no PNG within the rules as `capture_failed`.
    pub fn taken(&mut self, id: &StillId, taken: Result<Vec<TakenImage>, StillReason>) {
        let target = match &self.open {
            Some(HostOpen {
                id: open,
                stage: HostStage::Taking(target),
            }) if open == id => *target,
            _ => return,
        };
        match taken.and_then(|images| Sending::of(id.clone(), target, images)) {
            Ok(sending) => {
                if let Some(open) = &mut self.open {
                    open.stage = HostStage::Sending(sending);
                }
            }
            Err(reason) => self.end(reason),
        }
    }

    /// Ends the open still `id` with `reason`, in place of the messages it had left: the
    /// loop's timeout (`timed_out`), or a host that cannot go on with it. Nothing for any other.
    pub fn fail(&mut self, id: &StillId, reason: StillReason) {
        if self.open().is_some_and(|open| open == id) {
            self.end(reason);
        }
    }

    /// The open still's answer takes the place `request` kept for it, so it never passes
    /// `MAX_ANSWERS`.
    fn end(&mut self, reason: StillReason) {
        if let Some(open) = self.open.take() {
            let id = open.id;
            self.answers.push_back(StillMessage::Failed { id, reason });
        }
    }

    /// The next message for the still lane, or None while nothing waits.
    pub fn next_message(&mut self) -> Option<StillMessage> {
        if let Some(answer) = self.answers.pop_front() {
            return Some(answer);
        }
        let HostStage::Sending(sending) = &mut self.open.as_mut()?.stage else {
            return None;
        };
        let (message, is_last) = sending.next();
        if is_last {
            self.open = None;
        }
        Some(message)
    }

    /// Whether [`Self::next_message`] has a message now.
    pub fn has_message(&self) -> bool {
        !self.answers.is_empty()
            || matches!(
                self.open,
                Some(HostOpen {
                    stage: HostStage::Sending(_),
                    ..
                })
            )
    }
}

/// What the viewer was told of the still it asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// Every image, checked: whole, a PNG within the rules whose IHDR gives the declared size.
    Stills(Vec<Still>),
    /// The host took none, and says why.
    Failed(StillReason),
}

/// Why the viewer cannot ask for a still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    /// A still is open, or being cancelled.
    Busy,
    /// A display id of 0.
    InvalidTarget,
    /// No random bytes for its name.
    Entropy,
}

struct Receiving {
    declared: Vec<StillImage>,
    images: Vec<Vec<u8>>,
}

impl Receiving {
    /// The image a chunk is due for: the first that is not whole yet.
    fn due(&self) -> Option<usize> {
        let is_short = |(image, bytes): (usize, &Vec<u8>)| bytes.len() < self.declared[image].bytes;
        self.images
            .iter()
            .enumerate()
            .find(|&at| is_short(at))
            .map(|(image, _)| image)
    }

    fn chunk(&mut self, image: u8, offset: usize, bytes: Vec<u8>) -> Result<(), Error> {
        let image = usize::from(image);
        if self.due() != Some(image) {
            return Err(Error::InvalidProtocol);
        }
        let declared = self.declared[image].bytes;
        let held = &mut self.images[image];
        if offset != held.len() || bytes.len() > declared - held.len() {
            return Err(Error::InvalidProtocol);
        }
        if held.is_empty() {
            held.reserve_exact(declared);
        }
        held.extend_from_slice(&bytes);
        Ok(())
    }

    fn complete(self) -> Result<Vec<Still>, Error> {
        if self.due().is_some() {
            return Err(Error::InvalidProtocol);
        }
        let check = |(declared, png): (StillImage, Vec<u8>)| {
            let size = png_size(&png, MAX_IMAGE_BYTES)?;
            if size != (declared.width, declared.height) {
                return Err(Error::InvalidProtocol);
            }
            Ok(Still {
                display: declared.display,
                width: declared.width,
                height: declared.height,
                png,
            })
        };
        self.declared
            .into_iter()
            .zip(self.images)
            .map(check)
            .collect()
    }
}

enum ViewerStage {
    Asked,
    Receiving(Receiving),
    /// The viewer cancelled: what the host sent before it read the cancel is let go of, until
    /// its end of the still.
    Cancelling,
}

struct ViewerOpen {
    id: StillId,
    target: StillTarget,
    stage: ViewerStage,
}

/// The viewer's end of the still signal: one still at a time, whose host messages must name
/// it, come in order and add up to what `begin` declared; at `complete` each image must be a
/// PNG within the rules whose IHDR gives the declared size. Anything else the host sends is a
/// protocol error, a message for a still the viewer did not ask for included.
#[derive(Default)]
pub struct StillViewer {
    open: Option<ViewerOpen>,
}

impl StillViewer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a still is open: asked for, or being cancelled, and not yet ended by the host.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Asks for a still of `target`: the request to send.
    pub fn request(&mut self, target: StillTarget) -> Result<StillMessage, RequestError> {
        if self.open.is_some() {
            return Err(RequestError::Busy);
        }
        if !target.is_valid() {
            return Err(RequestError::InvalidTarget);
        }
        let id = StillId::random().map_err(|_| RequestError::Entropy)?;
        self.open = Some(ViewerOpen {
            id: id.clone(),
            target,
            stage: ViewerStage::Asked,
        });
        Ok(StillMessage::Request { id, target })
    }

    /// Cancels the open still: the cancel to send, or None where none is open or it is being
    /// cancelled already. It stays open until the host's end of it arrives.
    pub fn cancel(&mut self) -> Option<StillMessage> {
        let open = self.open.as_mut()?;
        if matches!(open.stage, ViewerStage::Cancelling) {
            return None;
        }
        open.stage = ViewerStage::Cancelling;
        Some(StillMessage::Cancel {
            id: open.id.clone(),
        })
    }

    /// Lets go of the open still with nothing sent: for a request that never reached the
    /// session, of which the host knows nothing.
    pub fn withdraw(&mut self) {
        self.open = None;
    }

    /// One still signal from the host. `Some` when the still ended: its images, or the host's
    /// reason. None for a message on the way, and for the end of a still that was cancelled.
    /// After an error the still is let go of: the error ends the session.
    pub fn receive(&mut self, message: StillMessage) -> Result<Option<Received>, Error> {
        let Some(open) = self.open.take() else {
            return Err(Error::InvalidProtocol);
        };
        let (open, received) = Self::next(open, message)?;
        self.open = open;
        Ok(received)
    }

    /// The open still after `message`: None once it ended.
    fn next(
        mut open: ViewerOpen,
        message: StillMessage,
    ) -> Result<(Option<ViewerOpen>, Option<Received>), Error> {
        message.validate()?;
        if message.sender() != Role::Host || message.id() != &open.id {
            return Err(Error::InvalidProtocol);
        }
        let stage = match (open.stage, message) {
            (
                ViewerStage::Cancelling,
                StillMessage::Complete { .. } | StillMessage::Failed { .. },
            ) => return Ok((None, None)),
            (ViewerStage::Cancelling, _) => ViewerStage::Cancelling,
            (_, StillMessage::Failed { reason, .. }) => {
                return Ok((None, Some(Received::Failed(reason))))
            }
            (ViewerStage::Asked, StillMessage::Begin { images, .. }) => {
                let displays: Vec<Option<u8>> = images.iter().map(|image| image.display).collect();
                if !answers(open.target, &displays) {
                    return Err(Error::InvalidProtocol);
                }
                ViewerStage::Receiving(Receiving {
                    images: vec![Vec::new(); images.len()],
                    declared: images,
                })
            }
            (
                ViewerStage::Receiving(mut receiving),
                StillMessage::Chunk {
                    image,
                    offset,
                    bytes,
                    ..
                },
            ) => {
                receiving.chunk(image, offset, bytes)?;
                ViewerStage::Receiving(receiving)
            }
            (ViewerStage::Receiving(receiving), StillMessage::Complete { .. }) => {
                return Ok((None, Some(Received::Stills(receiving.complete()?))))
            }
            _ => return Err(Error::InvalidProtocol),
        };
        open.stage = stage;
        Ok((Some(open), None))
    }
}

#[cfg(test)]
mod tests;
