//! The host's half of the thumbnail request: a small picture of this host's main display, which
//! a phone's list of computers shows of each one.
//!
//! Admission let the peer in before it asked, exactly as for a status, so nothing here decides
//! who may ask, and answering takes no session. The picture is taken and encoded on a blocking
//! thread, off the loop that serves connections and off every session's thread, one at a time
//! per host. It goes to the peer that asked and nowhere else: it is never logged or kept.

use rdx_session::{HostStatus, PendingRequest, MAX_THUMBNAIL_BYTES};
use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex, PoisonError,
    },
};

/// The longest side the system scales a capture to, in pixels, where it can scale while it
/// captures; a smaller display keeps its own size. An X11 capture is taken whole and shrunk by
/// the encoder's tries instead.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const MAX_EDGE: u32 = 640;

/// The longest side and the JPEG quality of each try, in order, until a picture fits
/// [`MAX_THUMBNAIL_BYTES`]: lower quality first, then fewer pixels. A busy desktop needs the
/// later ones; one that fits none of them sends no picture.
const ATTEMPTS: [(u32, u8); 5] = [(640, 60), (640, 45), (640, 30), (480, 30), (320, 30)];

/// Why no picture was sent: a word for the host's log line, which never carries the picture.
type Result<T> = std::result::Result<T, &'static str>;

/// A captured picture: `height` rows of `width` BGRA pixels, each row `stride` bytes apart.
struct Frame {
    width: u32,
    height: u32,
    stride: usize,
    bgra: Vec<u8>,
}

impl Frame {
    /// A capture that hands over a buffer of another size than it says would make every read
    /// below wrong.
    fn check(&self) -> Result<()> {
        let row = self.width as usize * 4;
        let is_whole = self.width > 0
            && self.height > 0
            && self.stride >= row
            && self.stride.checked_mul(self.height as usize) == Some(self.bgra.len());
        is_whole.then_some(()).ok_or("frame_shape")
    }
}

/// The size that fits `width` by `height` inside `max_edge`, never larger than it was.
fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_edge {
        return (width, height);
    }
    let factor = f64::from(max_edge) / f64::from(longest);
    let scaled = |side: u32| ((f64::from(side) * factor).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// The source pixels each of `out` output pixels covers along a side of `length` pixels: never
/// empty, and together they cover the side once.
fn spans(out: u32, length: u32) -> Vec<Range<usize>> {
    (0..out)
        .map(|index| {
            let start = u64::from(index) * u64::from(length) / u64::from(out);
            let end = (u64::from(index + 1) * u64::from(length) / u64::from(out)).max(start + 1);
            start as usize..end as usize
        })
        .collect()
}

/// `frame` averaged down to `size`, as RGB without alpha: each output pixel is the mean of the
/// source pixels it covers, which keeps thin text legible where picking pixels would drop it.
/// Each source row is read once.
fn shrink(frame: &Frame, size: (u32, u32)) -> Vec<u8> {
    let (out_width, out_height) = size;
    let columns = spans(out_width, frame.width);
    let mut rgb = Vec::with_capacity(out_width as usize * out_height as usize * 3);
    let mut sums = vec![0u64; out_width as usize * 3];
    for rows in spans(out_height, frame.height) {
        sums.fill(0);
        for row in rows.clone() {
            let line = &frame.bgra[row * frame.stride..][..frame.width as usize * 4];
            for (sum, span) in sums.as_chunks_mut::<3>().0.iter_mut().zip(&columns) {
                for &[blue, green, red, _] in line[span.start * 4..span.end * 4].as_chunks::<4>().0
                {
                    sum[0] += u64::from(red);
                    sum[1] += u64::from(green);
                    sum[2] += u64::from(blue);
                }
            }
        }
        for (sum, span) in sums.as_chunks::<3>().0.iter().zip(&columns) {
            let count = (rows.len() * span.len()) as u64;
            rgb.extend(sum.iter().map(|total| (total / count) as u8));
        }
    }
    rgb
}

fn jpeg(rgb: &[u8], (width, height): (u32, u32), quality: u8) -> Result<Vec<u8>> {
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err("frame_shape");
    };
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, quality)
        .encode(rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .map_err(|_| "encode_failed")?;
    Ok(bytes)
}

/// The picture of `frame` as a JPEG of at most [`MAX_THUMBNAIL_BYTES`], by the first of
/// [`ATTEMPTS`] that fits.
fn encode(frame: &Frame) -> Result<Vec<u8>> {
    frame.check()?;
    let mut shrunk: Option<((u32, u32), Vec<u8>)> = None;
    for (edge, quality) in ATTEMPTS {
        let size = fit(frame.width, frame.height, edge);
        if shrunk.as_ref().is_none_or(|(made, _)| *made != size) {
            shrunk = Some((size, shrink(frame, size)));
        }
        let (_, rgb) = shrunk.as_ref().expect("made above");
        let bytes = jpeg(rgb, size, quality)?;
        if bytes.len() <= MAX_THUMBNAIL_BYTES {
            return Ok(bytes);
        }
    }
    Err("too_large")
}

/// Whether this host is taking a picture now. One at a time: a request meanwhile is told there
/// is none, as a host without pictures tells it.
static CAPTURING: AtomicBool = AtomicBool::new(false);

/// The one picture being taken, for as long as this value lives.
struct Capturing;

impl Capturing {
    fn take() -> Option<Self> {
        let was_taken = CAPTURING.swap(true, Ordering::AcqRel);
        (!was_taken).then_some(Self)
    }
}

impl Drop for Capturing {
    fn drop(&mut self) {
        CAPTURING.store(false, Ordering::Release);
    }
}

/// The outcome of the last picture taken, `answered` or why there was none, as the host last
/// logged it. A phone asks about once a minute, so only the first outcome and each change are
/// logged, never a repeat.
static LAST_OUTCOME: Mutex<Option<&'static str>> = Mutex::new(None);

/// Writes `line` to `log` when `outcome` differs from the one `said` holds, and keeps it there.
fn say(said: &Mutex<Option<&'static str>>, outcome: &'static str, line: String, log: fn(&str)) {
    // A holder that panicked left a word, and a word is all there is to keep.
    let mut said = said.lock().unwrap_or_else(PoisonError::into_inner);
    if *said != Some(outcome) {
        log(&line);
        *said = Some(outcome);
    }
}

/// How many thumbnail responses may run off the admission loop at once. One more is closed
/// unanswered so a slow admitted peer cannot accumulate unbounded detached tasks.
const MAX_THUMBNAIL_ANSWERS: usize = 2;
static THUMBNAIL_ANSWERS: AtomicUsize = AtomicUsize::new(0);

/// One in-flight thumbnail response task, of [`MAX_THUMBNAIL_ANSWERS`].
struct Answering;

impl Answering {
    fn take() -> Option<Self> {
        let mut count = THUMBNAIL_ANSWERS.load(Ordering::Acquire);
        loop {
            if count >= MAX_THUMBNAIL_ANSWERS {
                return None;
            }
            match THUMBNAIL_ANSWERS.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => count = actual,
            }
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        THUMBNAIL_ANSWERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answers the thumbnail request `request`, which admission let in, off the loop that serves
/// connections: with the picture, or with `none`, this host's status, which tells the peer
/// there is no picture. `log` takes the line the host writes of it, which names its size or
/// why there is none, when that outcome differs from the last one logged.
pub(crate) fn answer(request: PendingRequest, none: HostStatus, log: fn(&str)) {
    let Some(answering) = Answering::take() else {
        return;
    };
    let Some(capturing) = Capturing::take() else {
        tokio::spawn(async move {
            let _answering = answering;
            let _ = request.status(none).await;
        });
        return;
    };
    tokio::spawn(async move {
        let _answering = answering;
        // The mark goes with the work, so it is given back when the capture ends even if this
        // task is dropped first.
        let taken = tokio::task::spawn_blocking(move || {
            let _capturing = capturing;
            capture().and_then(|frame| encode(&frame))
        })
        .await;
        let taken = taken.unwrap_or_else(|stopped| {
            Err(if stopped.is_cancelled() {
                "capture_cancelled"
            } else {
                "capture_panicked"
            })
        });
        match taken {
            Ok(jpeg) => {
                let line = format!("thumbnail answered bytes={}", jpeg.len());
                say(&LAST_OUTCOME, "answered", line, log);
                let _ = request.thumbnail(jpeg).await;
            }
            Err(reason) => {
                let line = format!("thumbnail unavailable reason={reason}");
                say(&LAST_OUTCOME, reason, line, log);
                let _ = request.status(none).await;
            }
        }
    });
}

/// One picture of the main display, scaled by ScreenCaptureKit to about [`MAX_EDGE`].
#[cfg(target_os = "macos")]
fn capture() -> Result<Frame> {
    unsafe extern "C" {
        fn rdx_thumbnail_capture(
            max_edge: u32,
            pixels: *mut u8,
            capacity: usize,
            width: *mut u32,
            height: *mut u32,
        ) -> i32;
    }
    let mut bgra = vec![0u8; MAX_EDGE as usize * MAX_EDGE as usize * 4];
    let (mut width, mut height) = (0u32, 0u32);
    // SAFETY: `bgra` holds `capacity` bytes, which the call writes at most, and the sizes are
    // written through valid pointers; it keeps none of them.
    let outcome = unsafe {
        rdx_thumbnail_capture(
            MAX_EDGE,
            bgra.as_mut_ptr(),
            bgra.len(),
            &mut width,
            &mut height,
        )
    };
    match outcome {
        0 => {
            bgra.truncate(width as usize * height as usize * 4);
            Ok(Frame {
                width,
                height,
                stride: width as usize * 4,
                bgra,
            })
        }
        1 => Err("not_capturable"),
        3 => Err("timed_out"),
        _ => Err("capture_failed"),
    }
}

/// One picture of the primary monitor through GDI, scaled to about [`MAX_EDGE`].
#[cfg(target_os = "windows")]
fn capture() -> Result<Frame> {
    use rdx_win_desktop::SnapshotError;
    match rdx_win_desktop::snapshot_primary(MAX_EDGE) {
        Ok(snapshot) => Ok(Frame {
            width: snapshot.width,
            height: snapshot.height,
            stride: snapshot.width as usize * 4,
            bgra: snapshot.pixels,
        }),
        Err(SnapshotError::NotShown) => Err("not_capturable"),
        Err(SnapshotError::Failed) => Err("capture_failed"),
    }
}

/// One frame of the session's desktop (X11 or Wayland) from a capture of its own, which is
/// closed before this returns.
#[cfg(target_os = "linux")]
fn capture() -> Result<Frame> {
    /// How long the capture has to give its first frame.
    const FRAME_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
    let (width, height, stride, bgra) = crate::linux_desktop::snapshot(FRAME_WAIT)?;
    Ok(Frame {
        width,
        height,
        stride,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Frame {
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&pixel(x, y));
            }
        }
        Frame {
            width,
            height,
            stride: width as usize * 4,
            bgra,
        }
    }

    /// The width and height a JPEG's start-of-frame segment declares.
    fn declared_size(jpeg: &[u8]) -> (u32, u32) {
        let mut at = 2;
        while at + 9 < jpeg.len() {
            assert_eq!(jpeg[at], 0xff, "a marker at {at}");
            let marker = jpeg[at + 1];
            let length = usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
            if matches!(marker, 0xc0..=0xc2) {
                let height = u16::from_be_bytes([jpeg[at + 5], jpeg[at + 6]]);
                let width = u16::from_be_bytes([jpeg[at + 7], jpeg[at + 8]]);
                return (u32::from(width), u32::from(height));
            }
            at += 2 + length;
        }
        panic!("no start-of-frame segment");
    }

    #[test]
    fn a_picture_is_fitted_into_the_longest_edge_and_never_enlarged() {
        for (source, expected) in [
            ((2560, 1600), (640, 400)),
            ((1080, 1920), (360, 640)),
            ((640, 480), (640, 480)),
            ((200, 100), (200, 100)),
            ((5000, 3), (640, 1)),
        ] {
            let jpeg = encode(&frame(source.0, source.1, |_, _| [40, 90, 200, 255])).unwrap();
            assert!(jpeg.starts_with(&[0xff, 0xd8, 0xff]));
            assert_eq!(declared_size(&jpeg), expected, "from {source:?}");
        }
    }

    #[test]
    fn a_noisy_desktop_still_fits_under_the_cap() {
        // Noise is a JPEG's worst case: the first tries are too large, and a later one fits.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut noise = vec![0u8; 640 * 480 * 4];
        for byte in &mut noise {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        let noisy = Frame {
            width: 640,
            height: 480,
            stride: 640 * 4,
            bgra: noise,
        };
        let first_try = jpeg(&shrink(&noisy, (640, 480)), (640, 480), ATTEMPTS[0].1).unwrap();
        assert!(
            first_try.len() > MAX_THUMBNAIL_BYTES,
            "the frame is not a worst case"
        );
        let jpeg = encode(&noisy).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8, 0xff]));
        assert!(jpeg.len() <= MAX_THUMBNAIL_BYTES, "{} bytes", jpeg.len());
    }

    #[test]
    fn shrinking_averages_and_turns_bgra_into_rgb() {
        // Blue and red side by side, in BGRA, become one pixel of their mean, in RGB.
        let source = frame(2, 1, |x, _| {
            if x == 0 {
                [200, 0, 0, 255]
            } else {
                [0, 0, 100, 0]
            }
        });
        assert_eq!(shrink(&source, (1, 1)), [50, 0, 100]);
    }

    use std::cell::RefCell;

    thread_local! {
        static LOGGED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn logged(line: &str) {
        LOGGED.with(|lines| lines.borrow_mut().push(line.to_owned()));
    }

    /// A phone asks every minute: the host logs the first outcome and each change of it, and
    /// never the same outcome twice in a row, whatever the size of each picture.
    #[test]
    fn only_a_changed_outcome_is_logged() {
        let said = Mutex::new(None);
        for (outcome, line) in [
            ("answered", "answered 1"),
            ("answered", "answered 2"),
            ("timed_out", "timed out 1"),
            ("timed_out", "timed out 2"),
            ("not_capturable", "not capturable"),
            ("answered", "answered 3"),
        ] {
            say(&said, outcome, line.to_owned(), logged);
        }
        let lines = LOGGED.with(|lines| lines.take());
        assert_eq!(
            lines,
            ["answered 1", "timed out 1", "not capturable", "answered 3"]
        );
    }

    #[test]
    fn a_buffer_that_disagrees_with_its_size_is_refused() {
        let whole = frame(4, 2, |_, _| [0, 0, 0, 255]);
        let short = Frame {
            bgra: whole.bgra[..whole.bgra.len() - 4].to_vec(),
            ..frame(4, 2, |_, _| [0; 4])
        };
        let long = Frame {
            bgra: [whole.bgra.as_slice(), &[0; 4]].concat(),
            ..frame(4, 2, |_, _| [0; 4])
        };
        let narrow_stride = Frame {
            stride: 12,
            bgra: vec![0; 24],
            ..frame(4, 2, |_, _| [0; 4])
        };
        let empty = Frame {
            width: 0,
            height: 0,
            stride: 0,
            bgra: Vec::new(),
        };
        for refused in [short, long, narrow_stride, empty] {
            assert_eq!(encode(&refused), Err("frame_shape"));
        }
        assert!(encode(&whole).is_ok());
    }
}
