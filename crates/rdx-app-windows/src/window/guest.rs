//! The guest window's rules, without a window: where the host's picture lies in the client
//! area and which of its pixels the pointer is over ([`PictureLayout`]), the primary button
//! as the host is told of it ([`PointerGesture`]), when the presenter's video is the picture
//! the person sees and where it stands ([`VideoWatch`], [`Shown`]), what the card over the
//! picture says ([`Card`]), when the session's sound output opens and stops ([`SoundWatch`]),
//! the guest's mute switch ([`MuteSwitch`]), and what the core's threads leave for the
//! window's thread ([`Waiting`]). The Win32 edge
//! is `win::guest`.
//!
//! The macOS window is the model (`apps/macos/Sources/RDXApp/Guest`): its `GuestPictureLayout`
//! and `GuestPointerGesture` are [`PictureLayout`] and [`PointerGesture`] here, measured in the
//! client area's pixels instead of a view's points.

use std::collections::VecDeque;

use super::layout::{fit, Placement, Size};

/// A pixel of the host's picture, as the core takes the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pixel {
    pub x: u16,
    pub y: u16,
}

/// Where the host's picture lies in the client area: as large as the area holds with its
/// shape kept, centred, and the rest is bars ([`fit`]). The window places the picture by
/// [`Self::placement`] and reads the pointer through [`Self::pixel`], so that what is drawn
/// and what is pointed at are the same place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PictureLayout {
    picture: Size,
    placement: Placement,
}

impl PictureLayout {
    /// The layout of a picture of `picture` pixels in a client area of `client` pixels. None
    /// when either has no area.
    pub fn new(client: Size, picture: Size) -> Option<PictureLayout> {
        Some(PictureLayout {
            picture,
            placement: fit(client, picture)?,
        })
    }

    /// The pixel under the client position `at`. Outside the picture there is none, or with
    /// `is_clamped` the nearest one on its edge.
    pub fn pixel(&self, at: (i32, i32), is_clamped: bool) -> Option<Pixel> {
        let place = self.placement;
        let (left, top) = (f64::from(place.x), f64::from(place.y));
        let (width, height) = (f64::from(place.width), f64::from(place.height));
        if !(width > 0.0 && height > 0.0) {
            return None;
        }
        let (x, y) = (f64::from(at.0), f64::from(at.1));
        let is_inside = x >= left && x < left + width && y >= top && y < top + height;
        if !is_inside && !is_clamped {
            return None;
        }
        let column = ((x - left) / width * f64::from(self.picture.width)).floor();
        let row = ((y - top) / height * f64::from(self.picture.height)).floor();
        Some(Pixel {
            x: edge(column, self.picture.width),
            y: edge(row, self.picture.height),
        })
    }
}

/// `value` held to the pixels 0 to `count` − 1. A layout's picture has at least one.
fn edge(value: f64, count: u32) -> u16 {
    let last = f64::from(count.saturating_sub(1)).min(f64::from(u16::MAX));
    value.clamp(0.0, last) as u16
}

/// What the window gives `GuestSession::pointer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerSend {
    pub pixel: Pixel,
    pub is_down: bool,
}

/// The primary button over the picture, as the host is told of it. A press begins only in the
/// picture, and the window takes the pointer for it. A button held there is followed outside
/// the picture at its edge, and its release is always sent, also when the capture is taken
/// away: the host is never left with a button down.
#[derive(Default)]
pub struct PointerGesture {
    is_held: bool,
    /// The pixel sent last, where a release that has no place of its own goes.
    last: Option<Pixel>,
}

impl PointerGesture {
    /// The pointer moved, over a window that `is_active` says is the one in front. With no
    /// button held, only the window in front moves the host's pointer, as the macOS window
    /// tracks it only while it is key; a held button is followed wherever it goes.
    pub fn moved(
        &mut self,
        at: (i32, i32),
        layout: &PictureLayout,
        is_active: bool,
    ) -> Option<PointerSend> {
        if !self.is_held && !is_active {
            return None;
        }
        self.send(layout.pixel(at, self.is_held), self.is_held)
    }

    /// The button went down. Something to send only in the picture, and then the window takes
    /// the pointer. A second press while one is held is not the host's: it has one button
    /// down already.
    pub fn pressed(&mut self, at: (i32, i32), layout: &PictureLayout) -> Option<PointerSend> {
        if self.is_held {
            return None;
        }
        let sent = self.send(layout.pixel(at, false), true)?;
        self.is_held = true;
        Some(sent)
    }

    /// The button went up. Something to send only for a press that was sent, at the picture's
    /// edge outside it; the window lets the pointer go after sending it.
    pub fn released(
        &mut self,
        at: (i32, i32),
        layout: Option<&PictureLayout>,
    ) -> Option<PointerSend> {
        if !std::mem::take(&mut self.is_held) {
            return None;
        }
        let pixel = layout.and_then(|layout| layout.pixel(at, true));
        self.send(pixel.or(self.last), false)
    }

    /// The capture went elsewhere while the button may be held: it is let go where the
    /// pointer was last.
    pub fn capture_lost(&mut self) -> Option<PointerSend> {
        if !std::mem::take(&mut self.is_held) {
            return None;
        }
        self.send(self.last, false)
    }

    pub fn is_held(&self) -> bool {
        self.is_held
    }

    fn send(&mut self, pixel: Option<Pixel>, is_down: bool) -> Option<PointerSend> {
        let pixel = pixel?;
        self.last = Some(pixel);
        Some(PointerSend { pixel, is_down })
    }
}

/// How long after an attempt's first decode a frame counts as shown when the presenter
/// reported no present of it: the core's own bound for the same question,
/// `DECODED_SHOWN_US` in `rdx-viewer-core`'s `frame_sink.rs` (the display-switch design,
/// section 4, step 3), which is private to it. The presenter's present reports come from
/// frame statistics that can arrive late or not at all.
pub const DECODED_SHOWN_MS: u64 = 50;

/// What the presenter's video is to the window: whether it is the picture the person sees,
/// whether a frame of the current attempt was decoded (from then on its visual stands where
/// the picture is, under the JPEG picture until the video is the picture), and its size in
/// pixels once a frame was decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoView {
    pub is_shown: bool,
    pub is_decoded: bool,
    pub size: Option<Size>,
}

/// Follows the attempts the session gives the presenter, as the frame sink is told of them,
/// and the presenter's decodes and presents. The Windows presenter keeps the frame it showed
/// last on its surface when an attempt ends, and reports a decode before it draws the frame,
/// so the window says itself when the video is the picture: from the attempt's first frame
/// presented, or [`DECODED_SHOWN_MS`] after its first decode, whichever comes first, until
/// that attempt ends, which the session does when a JPEG picture follows it. The size is the
/// decoded frames'. The attempt the session ends with is not ended, so its last frame stays
/// the picture. Times are milliseconds on one clock the caller gives.
#[derive(Default)]
pub struct VideoWatch {
    attempt: Option<u32>,
    /// When the attempt's first frame was decoded.
    first_decode_ms: Option<u64>,
    view: VideoView,
}

impl VideoWatch {
    /// An attempt began: the frames it is given come next. What shows does not change before
    /// one of them is decoded.
    pub fn began(&mut self, attempt: u32) {
        self.attempt = Some(attempt);
        self.first_decode_ms = None;
        self.view.is_decoded = false;
    }

    /// A frame of `width` by `height` pixels was decoded at `now_ms`. True when what the
    /// window shows changed: the attempt's first decode, or another size. A decode outside an
    /// attempt changes nothing.
    pub fn decoded(&mut self, width: u32, height: u32, now_ms: u64) -> bool {
        if self.attempt.is_none() || width == 0 || height == 0 {
            return false;
        }
        self.first_decode_ms.get_or_insert(now_ms);
        let before = self.view;
        self.view.is_decoded = true;
        self.view.size = Some(Size { width, height });
        before != self.view
    }

    /// A frame was presented. True when the video became the picture: the first frame drawn
    /// in an attempt that decoded one. One outside an attempt changes nothing.
    pub fn presented(&mut self) -> bool {
        if self.attempt.is_none() || self.first_decode_ms.is_none() {
            return false;
        }
        !std::mem::replace(&mut self.view.is_shown, true)
    }

    /// The clock reads `now_ms`. True when the video became the picture because the bound
    /// after the attempt's first decode passed.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        match self.due_ms() {
            Some(due) if now_ms >= due => {
                self.view.is_shown = true;
                true
            }
            _ => false,
        }
    }

    /// When the bound after the attempt's first decode passes, while the video is not the
    /// picture yet: the time a [`Self::tick`] is due.
    pub fn due_ms(&self) -> Option<u64> {
        if self.attempt.is_none() || self.view.is_shown {
            return None;
        }
        Some(self.first_decode_ms? + DECODED_SHOWN_MS)
    }

    /// The attempt ended: the video is not the picture any more, whatever is decoded or
    /// presented of it still, and its visual leaves the picture's place. True when what the
    /// window shows changed.
    pub fn ended(&mut self) -> bool {
        self.attempt = None;
        self.first_decode_ms = None;
        let before = self.view;
        self.view.is_shown = false;
        self.view.is_decoded = false;
        before != self.view
    }

    pub fn view(&self) -> VideoView {
        self.view
    }
}

/// What the window shows: the newest JPEG picture's size, and the video as [`VideoWatch`]
/// says.
#[derive(Default)]
pub struct Shown {
    jpeg: Option<Size>,
    video: VideoView,
}

impl Shown {
    pub fn jpeg(&mut self, size: Size) {
        self.jpeg = Some(size);
    }

    pub fn video(&mut self, view: VideoView) {
        self.video = view;
    }

    /// The newest JPEG picture's size, which it is placed for.
    pub fn jpeg_picture(&self) -> Option<Size> {
        self.jpeg
    }

    /// Whether the JPEG picture is the one shown: always but while the video is.
    pub fn is_jpeg_shown(&self) -> bool {
        !self.video.is_shown
    }

    /// The size of the picture the person sees, in whose pixels the pointer is read.
    pub fn pointer_picture(&self) -> Option<Size> {
        if self.video.is_shown {
            self.video.size
        } else {
            self.jpeg
        }
    }

    /// Where the video's visual stands in a client area of `client` pixels: fitted once a
    /// frame of the current attempt was decoded (under the JPEG picture, which stays opaque
    /// until the video is the picture), and otherwise just right of the client area, where
    /// nothing of it shows. The presenter's surface keeps the last frame of an earlier
    /// attempt, which may have another size or shape than the picture, and it must not show
    /// in the bars. The visual stands in the client area before the video counts as shown
    /// so that the presenter's presents of it are reported as any visible visual's are.
    /// None when the client area has none.
    pub fn video_placement(&self, client: Size) -> Option<Placement> {
        if client.width == 0 || client.height == 0 {
            return None;
        }
        match self.video.size {
            Some(size) if self.video.is_decoded => fit(client, size),
            _ => Some(Placement {
                x: client.width as f32,
                y: 0.0,
                scale_x: 1.0,
                scale_y: 1.0,
                width: 0.0,
                height: 0.0,
            }),
        }
    }
}

/// What the card over the picture says: that the session is connecting, from the core's
/// first word until the first picture shows (the macOS window's spinner), then nothing, and
/// at the end how the session ended. A word of connecting that comes late never brings the
/// first part back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Card {
    /// The window is open and the core said nothing yet.
    #[default]
    Opening,
    Connecting,
    Reconnecting,
    /// A picture showed: nothing is said over it.
    Showing,
    /// How the session ended.
    Ended(String),
}

impl Card {
    /// The session is connecting, or connected. True when the card changed.
    pub fn connecting(&mut self) -> bool {
        self.become_from(Card::Connecting, |card| matches!(card, Card::Opening))
    }

    pub fn reconnecting(&mut self) -> bool {
        self.become_from(Card::Reconnecting, |card| {
            !matches!(card, Card::Reconnecting | Card::Ended(_))
        })
    }

    /// The first picture shows. True when the card changed.
    pub fn showing(&mut self) -> bool {
        self.become_from(Card::Showing, |card| {
            matches!(card, Card::Opening | Card::Connecting | Card::Reconnecting)
        })
    }

    /// The session ended, as `sentence` says. True when the card changed: only the first end
    /// is said.
    pub fn ended(&mut self, sentence: String) -> bool {
        self.become_from(Card::Ended(sentence), |card| {
            !matches!(card, Card::Ended(_))
        })
    }

    fn become_from(&mut self, next: Card, is_from: impl FnOnce(&Card) -> bool) -> bool {
        if !is_from(self) {
            return false;
        }
        *self = next;
        true
    }
}

/// Where a guest session's sound stands, named here because the core builds only on
/// Windows (as [`super::sound::OutputWord`] names its `AudioOutputState`): the core's
/// `AudioState`, with a failure's reason left out, which the window does not act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundState {
    /// The host did not offer sound, the session has not listened yet, or the session ended.
    Unavailable,
    /// Sound was settled and nothing plays: the host is silent.
    Idle,
    Playing,
    /// The host's audio setting is off.
    HostOff,
    /// The host's quality policy paused sound for the connection.
    HostPaused,
    /// The window has no started output, so frames are counted and discarded.
    NoOutput,
    /// The lane stopped for the session; video and input go on.
    Failed,
}

/// What a word of the session's sound asks of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundStep {
    /// Open the output on the session's audio port, once for the session.
    Start,
    /// Stop the output and give its port back.
    Stop,
    Nothing,
}

/// Follows a guest session's sound, as the macOS guest window's `GuestSound` does: the
/// output opens at the first word that is not `Unavailable` (the session says `NoOutput`
/// once it listens, before any sound plays), and stops at `Unavailable`, which the session
/// says again just before its end. A word between those changes nothing: the output follows
/// its device by itself, and a failure of the sound is the core's to say, never the
/// session's end.
#[derive(Default)]
pub struct SoundWatch {
    has_started: bool,
    is_open: bool,
}

impl SoundWatch {
    /// What the word `state` asks of the window.
    pub fn heard(&mut self, state: SoundState) -> SoundStep {
        if state == SoundState::Unavailable {
            self.is_open = false;
            return SoundStep::Stop;
        }
        if self.has_started {
            return SoundStep::Nothing;
        }
        self.has_started = true;
        self.is_open = true;
        SoundStep::Start
    }

    /// The output was stopped, by the window's own teardown rather than the session's word:
    /// a later word opens nothing again, as a stopped macOS output does not.
    pub fn stopped(&mut self) {
        self.is_open = false;
    }

    pub fn prepare(&mut self) {
        *self = Self::default();
    }

    /// Whether the window's output is the one playing: the output thread's words are the
    /// core's only while it is.
    pub fn is_open(&self) -> bool {
        self.is_open
    }
}

/// The guest's mute switch: what the person chose for this session's sound, and nothing
/// else — the session is told as the choice is made, and the sound's own state stays the
/// core's. The switch flips only while the sound stands ([`SoundWatch::is_open`]), and a
/// sound that stops retains it for the replacement attempt. It is never saved outside
/// this guest window.
#[derive(Debug, Default)]
pub struct MuteSwitch {
    is_muted: bool,
}

impl MuteSwitch {
    /// Whether the guest's sound is muted by the person's choice.
    pub fn is_muted(&self) -> bool {
        self.is_muted
    }

    /// The person chose the mute control: the state the session is told, or `None` where
    /// the sound does not stand and the choice is nothing.
    pub fn toggle(&mut self, sound_stands: bool) -> Option<bool> {
        if !sound_stands {
            return None;
        }
        self.is_muted = !self.is_muted;
        Some(self.is_muted)
    }
}

/// Where a guest session's microphone forwarding stands, portable mirror of `MicUiState`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestMicState {
    #[default]
    Unavailable,
    Off,
    HostOff,
    DriverMissing,
    Starting,
    Active,
    Paused,
    Disallowed,
    DriverError,
    PermissionDenied,
    NoInputDevice,
}

impl GuestMicState {
    /// Whether the guest has requested or is actively sending microphone audio.
    pub fn is_on(self) -> bool {
        matches!(self, Self::Starting | Self::Active)
    }

    /// Whether microphone audio is actively flowing to the host (shows live indicator).
    pub fn is_active(self) -> bool {
        self == Self::Active
    }

    /// Whether the guest user can toggle microphone forwarding right now.
    pub fn can_toggle(self) -> bool {
        !matches!(
            self,
            Self::Unavailable | Self::HostOff | Self::DriverMissing | Self::Disallowed
        )
    }
}

/// What a word of the guest session's microphone asks of the window's local capture thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestMicStep {
    Start,
    Stop,
    Nothing,
}

/// Follows a guest session's microphone state: always defaults OFF on connect, reconnect, or
/// reset; starts local WASAPI capture only when the session transitions into `Starting`/`Active`
/// and stops capture whenever the session leaves those states.
#[derive(Clone, Copy, Debug, Default)]
pub struct GuestMicWatch {
    state: GuestMicState,
    is_capturing: bool,
}

impl GuestMicWatch {
    pub fn state(&self) -> GuestMicState {
        self.state
    }

    pub fn is_capturing(&self) -> bool {
        self.is_capturing
    }

    pub fn heard(&mut self, state: GuestMicState) -> GuestMicStep {
        self.state = state;
        let want_capture = state.is_on();
        match (self.is_capturing, want_capture) {
            (false, true) => {
                self.is_capturing = true;
                GuestMicStep::Start
            }
            (true, false) => {
                self.is_capturing = false;
                GuestMicStep::Stop
            }
            _ => GuestMicStep::Nothing,
        }
    }

    /// Computes the next requested enabled state when the guest toggles microphone forwarding.
    pub fn toggle_request(&self) -> Option<bool> {
        self.state.can_toggle().then(|| !self.state.is_on())
    }

    pub fn stopped(&mut self) {
        self.is_capturing = false;
    }

    /// Resets for a fresh or reconnecting attempt; microphone always returns to OFF.
    pub fn prepare(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Update<S, P, A, M = ()> {
    State(S),
    Picture(P),
    Sound(A),
    Mic(M),
}

pub struct Waiting<S, P, A, M = ()> {
    updates: VecDeque<Update<S, P, A, M>>,
    picture: Option<usize>,
    is_posted: bool,
    is_shut: bool,
}

impl<S, P, A, M> Default for Waiting<S, P, A, M> {
    fn default() -> Self {
        Waiting {
            updates: VecDeque::new(),
            picture: None,
            is_posted: false,
            is_shut: false,
        }
    }
}

pub struct Delivery<T> {
    pub is_due: bool,
    pub left: Option<T>,
}

pub struct Taken<S, P, A, M = ()> {
    pub updates: Vec<Update<S, P, A, M>>,
}

impl<S, P, A, M> Waiting<S, P, A, M> {
    pub fn state(&mut self, state: S) -> Delivery<S> {
        if self.is_shut {
            return refused(state);
        }
        // A picture cannot move across a media retirement or attachment boundary.
        self.picture = None;
        self.updates.push_back(Update::State(state));
        Delivery {
            is_due: self.post(),
            left: None,
        }
    }

    pub fn sound(&mut self, state: A) -> Delivery<A> {
        if self.is_shut {
            return refused(state);
        }
        self.updates.push_back(Update::Sound(state));
        Delivery {
            is_due: self.post(),
            left: None,
        }
    }

    pub fn mic(&mut self, update: M) -> Delivery<M> {
        if self.is_shut {
            return refused(update);
        }
        self.updates.push_back(Update::Mic(update));
        Delivery {
            is_due: self.post(),
            left: None,
        }
    }

    pub fn picture(&mut self, picture: P) -> Delivery<P> {
        if self.is_shut {
            return refused(picture);
        }
        let left = match self.picture {
            Some(index) => {
                match std::mem::replace(&mut self.updates[index], Update::Picture(picture)) {
                    Update::Picture(previous) => Some(previous),
                    _ => unreachable!(),
                }
            }
            None => {
                self.picture = Some(self.updates.len());
                self.updates.push_back(Update::Picture(picture));
                None
            }
        };
        Delivery {
            is_due: self.post(),
            left,
        }
    }

    pub fn changed(&mut self) -> bool {
        !self.is_shut && self.post()
    }

    pub fn not_posted(&mut self) {
        self.is_posted = false;
    }

    pub fn take(&mut self) -> Taken<S, P, A, M> {
        self.is_posted = false;
        self.picture = None;
        Taken {
            updates: self.updates.drain(..).collect(),
        }
    }

    pub fn shut(&mut self) -> Taken<S, P, A, M> {
        self.is_shut = true;
        self.take()
    }

    fn post(&mut self) -> bool {
        !std::mem::replace(&mut self.is_posted, true)
    }
}

fn refused<T>(value: T) -> Delivery<T> {
    Delivery {
        is_due: false,
        left: Some(value),
    }
}

#[cfg(test)]
mod tests;
