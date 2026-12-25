//! A guest's pictures: each JPEG checked against its frame as it arrives, then decoded on a
//! thread of its own and given to the shell, the newest one next.
//!
//! Nothing waits in a queue for the shell. One picture waits at most: a newer one that arrives
//! while the shell is still given the last takes its place, and the one it replaced is never
//! decoded. The browser's page draws in the same way.
//!
//! A host numbers its frames and sends the next only while few are unshown, so the painter
//! tells the ledger which it is done with, as the page's pacer does (`frames.js`): a numbered
//! picture is done once it was given, failed to decode or was replaced. A picture older than one
//! drawn already, a video frame the presenter presented among them, is not given, as the page
//! draws no picture over a newer one, and is done too.
//!
//! The painter's thread is also where the shell is told `Showing` when the first picture the
//! session shows is a video frame the presenter presented, so that the shell is told one thing
//! at a time.

use super::ledger::Ledger;
use crate::facade::{GuestEvents, GuestPicture, GuestState, QualityStatus};
use jpeg_decoder::{Decoder, PixelFormat};
use rdx_guest::Jpeg;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

/// The most a picture measures on either side: the page asks the browser to decode none
/// larger. A host fits its pictures to 1920.
const MOST_SIDE: u16 = 4096;

/// A picture that is not what its frame says.
#[derive(Debug)]
pub(super) struct Damaged;

/// Whether `jpeg` is a picture to decode, read from its headers alone: its own size is the one
/// its frame says, at most [`MOST_SIDE`] on a side, in grey or in colour. This is the page's
/// check, and like the page's it refuses the session over a picture that fails it.
pub(super) fn check(jpeg: &Jpeg) -> Result<(), Damaged> {
    let mut decoder = Decoder::new(jpeg.bytes.as_slice());
    decoder.read_info().map_err(|_| Damaged)?;
    let info = decoder.info().ok_or(Damaged)?;
    let is_sized = (info.width, info.height) == (jpeg.width, jpeg.height)
        && jpeg.width <= MOST_SIDE
        && jpeg.height <= MOST_SIDE;
    let is_readable = matches!(info.pixel_format, PixelFormat::L8 | PixelFormat::RGB24);
    if is_sized && is_readable {
        Ok(())
    } else {
        Err(Damaged)
    }
}

/// `jpeg` as BGRA, or None for one that does not decode, which is skipped as the page skips a
/// picture the browser cannot decode.
fn decode(jpeg: &Jpeg) -> Option<GuestPicture> {
    let mut decoder = Decoder::new(jpeg.bytes.as_slice());
    let most = usize::from(MOST_SIDE);
    decoder.set_max_decoding_buffer_size(most * most * 3);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    if (info.width, info.height) != (jpeg.width, jpeg.height) {
        return None;
    }
    let count = usize::from(info.width) * usize::from(info.height);
    let bgra: Vec<u8> = match info.pixel_format {
        PixelFormat::RGB24 if pixels.len() == count * 3 => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [blue, green, red, u8::MAX])
            .collect(),
        PixelFormat::L8 if pixels.len() == count => pixels
            .iter()
            .flat_map(|&grey| [grey, grey, grey, u8::MAX])
            .collect(),
        _ => return None,
    };
    Some(GuestPicture {
        width: info.width,
        height: info.height,
        bgra,
    })
}

#[derive(Default)]
struct Waiting {
    next: Option<Jpeg>,
    quality: Option<QualityStatus>,
    /// The presenter presented a video frame, which the shell is to hear of as `Showing`.
    is_video_shown: bool,
    is_over: bool,
}

/// What the painter's thread does next.
enum Work {
    Paint(Jpeg),
    VideoShown,
    Quality(QualityStatus),
}

struct Slot {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

impl Slot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What to do next, once there is something, or None once it is over.
    fn next(&self) -> Option<Work> {
        let mut waiting = self.lock();
        loop {
            if waiting.is_over {
                return None;
            }
            if let Some(status) = waiting.quality.take() {
                return Some(Work::Quality(status));
            }
            if std::mem::take(&mut waiting.is_video_shown) {
                return Some(Work::VideoShown);
            }
            if let Some(jpeg) = waiting.next.take() {
                return Some(Work::Paint(jpeg));
            }
            waiting = self
                .changed
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The thread that decodes pictures and gives them to the shell.
pub(super) struct Painter {
    slot: Arc<Slot>,
    ledger: Arc<Ledger>,
    thread: Option<JoinHandle<()>>,
}

/// Where the presenter's first presented frame is told to the painter's thread.
#[derive(Clone)]
pub(super) struct Showing(Arc<Slot>);

impl Showing {
    /// The presenter presented a video frame. Any thread; it never waits for the shell.
    pub(super) fn video_shown(&self) {
        self.0.lock().is_video_shown = true;
        self.0.changed.notify_one();
    }
}

impl Painter {
    /// The painter, which tells `ledger` what it is done with.
    pub(super) fn start(events: Arc<dyn GuestEvents>, ledger: Arc<Ledger>) -> io::Result<Self> {
        let slot = Arc::new(Slot {
            waiting: Mutex::default(),
            changed: Condvar::new(),
        });
        let painting = Arc::clone(&slot);
        let told = Arc::clone(&ledger);
        let thread = std::thread::Builder::new()
            .name("rdx-viewer-guest-picture".into())
            .spawn(move || paint(&painting, &told, events.as_ref()))?;
        Ok(Self {
            slot,
            ledger,
            thread: Some(thread),
        })
    }

    pub(super) fn showing(&self) -> Showing {
        Showing(Arc::clone(&self.slot))
    }

    pub(super) fn quality(&self, status: QualityStatus) {
        self.slot.lock().quality = Some(status);
        self.slot.changed.notify_one();
    }

    /// Hands `jpeg` over, in place of any picture still waiting, which is then done with.
    pub(super) fn offer(&self, jpeg: Jpeg) {
        let replaced = self.slot.lock().next.replace(jpeg);
        self.slot.changed.notify_one();
        if let Some(frame) = replaced.and_then(|replaced| replaced.frame) {
            self.ledger.done([frame]);
        }
    }

    /// Stops the thread and waits for it, so that once this returns no picture is being given
    /// and none will be.
    pub(super) fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        {
            let mut waiting = self.slot.lock();
            waiting.is_over = true;
            waiting.next = None;
        }
        self.slot.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Gives each picture as it is decoded, and `Showing` after the first picture or the first
/// video frame presented, and tells the ledger each numbered picture is done after its decode,
/// whether it was given or not.
fn paint(slot: &Slot, ledger: &Ledger, events: &dyn GuestEvents) {
    let mut has_shown = false;
    let mut tell_showing = || {
        if !std::mem::replace(&mut has_shown, true) {
            let showing = AssertUnwindSafe(|| events.on_guest_state(GuestState::Showing));
            let _ = catch_unwind(showing);
        }
    };
    while let Some(work) = slot.next() {
        let jpeg = match work {
            Work::Quality(status) => {
                let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_quality(status)));
                continue;
            }
            Work::VideoShown => {
                tell_showing();
                continue;
            }
            Work::Paint(jpeg) => jpeg,
        };
        let is_newest = || jpeg.frame.is_none_or(|frame| ledger.is_newer(frame));
        let decoded = is_newest()
            .then(|| catch_unwind(AssertUnwindSafe(|| decode(&jpeg))))
            .and_then(Result::ok)
            .flatten();
        if let Some(picture) = decoded.filter(|_| is_newest()) {
            if let Some(frame) = jpeg.frame {
                ledger.drew(frame);
            }
            // A shell that panics loses this picture, never the session.
            let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_picture(picture)));
            tell_showing();
        }
        if let Some(frame) = jpeg.frame {
            ledger.done([frame]);
        }
    }
}
