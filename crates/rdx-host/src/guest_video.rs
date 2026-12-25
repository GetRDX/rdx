//! A guest's video on this Mac (the guest link design, "Mac encoder"): the capture's own IOSurface buffers, scaled on
//! the GPU to the size the session asks for and coded in H.264 or HEVC by the host's own VideoToolbox encoder,
//! [`DirectEncoder`], one picture at a time. No picture of the video path is read on the CPU; a JPEG picture is
//! ([`PixelBuffer::rgba`]), and only when a session asks for one.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{
    mpsc::{self, Receiver},
    Arc, Mutex, PoisonError,
};
use std::time::{Duration, Instant};

use crate::direct_encoder::{Codec, DirectEncoder, EncoderSettings, EncoderStats};
use rdx_guest_link::{FrameWake, VideoFrame, VideoPoll};

/// The rate control's first target, until the session sets its own ([`GuestVideo::set_rate`]).
const BITRATE_BPS: u32 = 8_000_000;
/// The most frames a second a guest's capture delivers and the session asks for.
pub const MAX_FPS: u32 = rdx_guest_link::MAX_VIDEO_FPS;
/// The VideoToolbox expected-frame-rate hint stays at 60 (`docs/guest-stream-performance.md`): a
/// 120 hint failed at 3840×2160 in the native experiment, and the hint does not cap submission
/// cadence.
const MAX_EXPECTED_FPS: u32 = 60;
/// The rate control's range of targets: from the Direct encoder's least (`RDX_DE_MIN_BITRATE`) to its most
/// (`RDX_DE_MAX_BITRATE`).
const BITRATES: std::ops::RangeInclusive<u32> = 100_000..=200_000_000;
/// The Direct host's quantiser cap for a constrained target (`MAX_QP_CONSTRAINED`, docs/direct.md §7.7): text stays
/// legible, and still pictures sharpen over the next frames. Direct's text-quality cap (36) binds at 6 Mbps under
/// sustained change: measured on this Mac (2026-10-22, low-latency rate control, 25 fps, a new 1920x1080 page of text
/// every 40 ms), rate control dropped 16 of 40 frames with 36 and none with 44 or with no cap, and a burst of 11
/// changes coded the same sizes and PSNR (31-40 dB) with 44 as with no cap. A session that lowers the target needs it
/// more, not less.
const MAX_QP: u8 = 44;
/// The largest width and height the Direct encoder takes (`RDX_DE_MAX_DIMENSION`); it ignores a larger picture.
const MAX_DIMENSION: u16 = 8192;
/// How long a submitted picture may remain pending before [`GuestVideo::poll`] reports a failure.
/// Past the Direct encoder's own stall watchdog (500 ms, docs/direct.md §8.7), which fails a
/// frame without output and closes its session. The rest is margin for the watchdog's queue on a
/// loaded Mac.
const OUTPUT_WAIT: Duration = Duration::from_millis(750);
/// How often a wait looks for a picture that rate control dropped, which has no output to wake it.
const DROP_POLL: Duration = Duration::from_millis(1);

/// One retain of a captured picture: an IOSurface-backed `420v` (NV12) or BGRA `CVPixelBuffer`,
/// as ScreenCaptureKit delivers them.
pub struct PixelBuffer {
    raw: NonNull<c_void>,
    width: u16,
    height: u16,
    nv12: bool,
}

// SAFETY: a CVPixelBuffer may be retained, released and read from any thread; nothing here writes to it.
unsafe impl Send for PixelBuffer {}
// SAFETY: as above.
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    /// Retains `pixels`. None for a buffer that is not IOSurface-backed `420v` NV12 or BGRA, or
    /// whose sides a picture cannot say (more than 65535 pixels).
    ///
    /// # Safety
    /// `pixels` is a valid `CVPixelBufferRef` for the duration of the call.
    pub unsafe fn retain(pixels: *mut c_void) -> Option<Self> {
        let (mut width, mut height) = (0, 0);
        // SAFETY: the caller guarantees `pixels`; the out pointers are valid for the call.
        let raw =
            NonNull::new(unsafe { ffi::rdx_guest_video_retain(pixels, &mut width, &mut height) })?;
        // SAFETY: `raw` is a retained CVPixelBufferRef.
        let nv12 = unsafe { ffi::rdx_guest_video_is_buffer_nv12(raw.as_ptr()) } != 0;
        // A side too long for a picture reads as 0, and the retain is let go with the buffer.
        let buffer = Self {
            raw,
            width: u16::try_from(width).unwrap_or(0),
            height: u16::try_from(height).unwrap_or(0),
            nv12,
        };
        (buffer.width > 0 && buffer.height > 0).then_some(buffer)
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// The picture as tightly packed RGBA, every alpha 255, or None when its pixels cannot be read.
    pub fn rgba(&self) -> Option<Vec<u8>> {
        let mut rgba = vec![0; usize::from(self.width) * usize::from(self.height) * 4];
        // SAFETY: the buffer is live, and `rgba` holds the length passed.
        let status =
            unsafe { ffi::rdx_guest_video_rgba(self.raw.as_ptr(), rgba.as_mut_ptr(), rgba.len()) };
        (status == 0).then_some(rgba)
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        // SAFETY: this owns one retain.
        unsafe { ffi::CVPixelBufferRelease(self.raw.as_ptr()) };
    }
}

enum Event {
    /// An access unit of the picture numbered `picture`.
    Unit {
        picture: i64,
        codec: Codec,
        key: bool,
        data: Vec<u8>,
    },
    /// The encoder failed or stalled, and stopped running.
    Failed,
}

/// A size the picture cannot be coded at, a codec this Mac cannot encode, an encoder failure, a stall, or no output
/// within [`OUTPUT_WAIT`], after which the next picture starts again with a key frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeError;

/// A guest's encoder: the Direct host's VideoToolbox encoder ([`DirectEncoder`], H.264 High with CABAC or HEVC Main,
/// low-latency rate control, no frame reordering), one picture at a time from one thread. Like a Direct session's, it
/// keeps the idle companion session beside each encoding session ([`EncoderSettings::companion_preference`],
/// docs/direct.md §8.1). Measured on an M3 Max (macOS 27.0.1, 2026-11-14, 8 Mbps, QP cap 44), it took typing p50 at
/// 1554x1004 from 9.4 to 5.3 ms in H.264 and from 10.1 to 5.7 ms in HEVC, made no difference at 2304x1490 and
/// larger, and cost an encoding session's first key frame 9-16 ms there.
pub struct GuestVideo {
    /// Declared first so it is dropped first: it holds buffers of the pool until it is destroyed.
    encoder: DirectEncoder,
    events: Receiver<Event>,
    /// The buffers of the newest asked size, which the capture is scaled into.
    pool: Option<Pool>,
    scaler: Scaler,
    /// The codec the encoder was asked for last.
    codec: Codec,
    /// The number of the newest picture, its capture time to the encoder, so its access unit is known as its own.
    picture: i64,
    /// Whether the encoder is running: false before the first picture and after a failure.
    running: bool,
    /// The last wait ended without the encoder failing, so a frame may still be in flight: stop before the next.
    restart: bool,
    pending: Option<Pending>,
    wake: Arc<Mutex<Option<FrameWake>>>,
}

#[derive(Clone, Copy)]
struct Pending {
    picture: i64,
    codec: Codec,
    dropped: u64,
    deadline: Instant,
}

impl GuestVideo {
    /// The codecs this Mac has a hardware encoder for, H.264 first.
    pub fn codecs() -> Vec<Codec> {
        DirectEncoder::codecs()
    }

    /// None when this Mac has no hardware H.264 encoder.
    pub fn new() -> Option<Self> {
        if !DirectEncoder::available() {
            return None;
        }
        let scaler = Scaler::new()?;
        let (units, events) = mpsc::channel();
        let failures = units.clone();
        let wake = Arc::new(Mutex::new(None::<FrameWake>));
        let unit_wake = Arc::clone(&wake);
        let failure_wake = Arc::clone(&wake);
        let settings = EncoderSettings {
            bitrate_bps: BITRATE_BPS,
            expected_fps: MAX_EXPECTED_FPS,
            max_qp: MAX_QP,
            low_latency_rc: true,
            companion: EncoderSettings::companion_preference(),
            cavlc: false,
            codec: Codec::H264,
        };
        // A send fails only once the receiver is gone, while `GuestVideo` is being dropped: nobody waits then.
        let encoder = DirectEncoder::new(
            settings,
            Box::new(move |output| {
                let _ = units.send(Event::Unit {
                    picture: output.capture_us,
                    codec: output.codec,
                    key: output.key,
                    data: output.data.to_vec(),
                });
                if let Some(wake) = unit_wake
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    wake.frame();
                }
            }),
            Box::new(move |_status| {
                let _ = failures.send(Event::Failed);
                if let Some(wake) = failure_wake
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    wake.frame();
                }
            }),
            Box::new(|| true),
        )
        .ok()?;
        Some(Self {
            encoder,
            events,
            pool: None,
            scaler,
            codec: Codec::H264,
            picture: 0,
            running: false,
            restart: false,
            pending: None,
            wake,
        })
    }

    /// The rate control's target and frame-rate hint from the next picture on, each held to what the encoder and
    /// the capture take: 100 kbps to 200 Mbps, and a VideoToolbox hint of 1 to [`MAX_EXPECTED_FPS`].
    pub fn set_rate(&mut self, bits_per_second: u32, frames_per_second: u32, max_qp: u8) {
        let bits_per_second = bits_per_second.clamp(*BITRATES.start(), *BITRATES.end());
        let frames_per_second = frames_per_second.clamp(1, MAX_EXPECTED_FPS);
        self.encoder
            .set_rate(bits_per_second, frames_per_second, max_qp.clamp(1, 51));
    }

    /// Submits `frame` scaled to `size` (even sides, no larger than the frame) in `codec`; a key
    /// frame (its parameter sets, then an IDR or IRAP picture) when `key`. Read the result with
    /// [`GuestVideo::poll`]. The first picture, the first after an encoder error, the first of a
    /// new size and the first in a new codec are key frames whatever `key` says.
    pub fn submit_frame(
        &mut self,
        frame: &PixelBuffer,
        size: (u16, u16),
        codec: Codec,
        key: bool,
    ) -> Result<(), EncodeError> {
        self.submit_frame_bounded(frame, (frame.width, frame.height), size, codec, key)
    }

    /// As [`Self::submit_frame`], bounding `size` to `max_size` (the display's native pixel size)
    /// rather than the current capture buffer's dimensions, so transient frames while
    /// ScreenCaptureKit resizes its capture up toward native scale seamlessly instead of failing.
    pub fn submit_frame_bounded(
        &mut self,
        frame: &PixelBuffer,
        max_size: (u16, u16),
        size: (u16, u16),
        codec: Codec,
        key: bool,
    ) -> Result<(), EncodeError> {
        if self.pending.is_some() {
            return Err(EncodeError);
        }
        let (width, height) = size;
        let is_valid_size = width > 0
            && height > 0
            && width % 2 == 0
            && height % 2 == 0
            && width <= max_size.0.min(MAX_DIMENSION)
            && height <= max_size.1.min(MAX_DIMENSION);
        if !is_valid_size {
            return Err(EncodeError);
        }
        let scaled_nv12 = frame.nv12 || !matches!(codec, Codec::Hevc444);
        let scaled = self
            .frame_for_encode(frame, size, scaled_nv12)
            .ok_or(EncodeError)?;
        self.settle();
        if codec != self.codec {
            // The open session closes before the next encode, whose output is a key frame of `codec`.
            self.encoder.set_codec(codec).map_err(|_| EncodeError)?;
            self.codec = codec;
        }
        self.picture += 1;
        let dropped = self.encoder.stats().dropped;
        self.submit(&scaled, key);
        drop(scaled);
        self.pending = Some(Pending {
            picture: self.picture,
            codec: self.codec,
            dropped,
            deadline: Instant::now() + OUTPUT_WAIT,
        });
        Ok(())
    }

    pub fn watch_output(&mut self, wake: FrameWake) {
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    /// What this encoder did since it was made.
    pub fn stats(&self) -> EncoderStats {
        self.encoder.stats()
    }

    pub fn poll(&mut self) -> VideoPoll {
        let Some(pending) = self.pending else {
            return VideoPoll::Failed;
        };
        loop {
            match self.events.try_recv() {
                Ok(Event::Unit {
                    picture,
                    codec,
                    key,
                    data,
                }) if picture == pending.picture => {
                    let codec_matches = codec == pending.codec;
                    self.pending = None;
                    self.encoder.drop_newest();
                    if codec_matches {
                        return VideoPoll::Frame(VideoFrame { key, annex_b: data });
                    }
                    self.restart = true;
                    return VideoPoll::Failed;
                }
                Ok(Event::Unit { .. }) => {}
                Ok(Event::Failed) => {
                    self.running = false;
                    self.pending = None;
                    return VideoPoll::Failed;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.restart = true;
                    return VideoPoll::Failed;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if self.encoder.stats().dropped != pending.dropped {
            self.pending = None;
            self.encoder.drop_newest();
            return VideoPoll::Dropped;
        }
        if Instant::now() >= pending.deadline {
            self.pending = None;
            self.restart = true;
            return VideoPoll::Failed;
        }
        VideoPoll::Pending
    }

    pub fn encode(
        &mut self,
        frame: &PixelBuffer,
        size: (u16, u16),
        codec: Codec,
        key: bool,
    ) -> Result<Option<(bool, Vec<u8>)>, EncodeError> {
        self.submit_frame(frame, size, codec, key)?;
        loop {
            match self.poll() {
                VideoPoll::Pending => std::thread::sleep(DROP_POLL),
                VideoPoll::Dropped => return Ok(None),
                VideoPoll::Frame(frame) => return Ok(Some((frame.key, frame.annex_b))),
                VideoPoll::Failed => return Err(EncodeError),
            }
        }
    }

    fn frame_for_encode(
        &mut self,
        frame: &PixelBuffer,
        size: (u16, u16),
        pool_nv12: bool,
    ) -> Option<Pixels> {
        if (frame.width, frame.height) == size {
            let (mut width, mut height) = (0, 0);
            // SAFETY: frame owns a live IOSurface-backed NV12 or BGRA buffer; out pointers are valid.
            return NonNull::new(unsafe {
                ffi::rdx_guest_video_retain(frame.raw.as_ptr(), &mut width, &mut height)
            })
            .map(Pixels);
        }
        if self
            .pool
            .as_ref()
            .map(|pool| (pool.width, pool.height, pool.nv12))
            != Some((size.0, size.1, pool_nv12))
        {
            self.pool = None;
            self.pool = Pool::new(size.0, size.1, pool_nv12);
        }
        let pool = self.pool.as_ref()?;
        // SAFETY: the session, the pool and the frame's buffer are live for the call.
        NonNull::new(unsafe {
            ffi::rdx_guest_video_scale(
                self.scaler.0.as_ptr(),
                pool.raw.as_ptr(),
                frame.raw.as_ptr(),
            )
        })
        .map(Pixels)
    }

    /// Hands the encoder one buffer of the newest picture.
    fn submit(&mut self, pixels: &Pixels, key: bool) {
        let pixels = pixels.0;
        if !self.running {
            // Running starts with a key frame from the newest buffer: this picture.
            // SAFETY: `pixels` is a valid CVPixelBufferRef for the call; the encoder retains what it keeps.
            unsafe { self.encoder.submit(pixels.as_ptr(), self.picture) };
            self.encoder.set_running(true);
            self.running = true;
            return;
        }
        if key {
            // Nothing is in flight between pictures. With no newest buffer the refresh encodes nothing and is busy,
            // and the key frame it forces applies to the next encode: this picture's.
            self.encoder.drop_newest();
            self.encoder.refresh(true);
        }
        // SAFETY: as above.
        unsafe { self.encoder.submit(pixels.as_ptr(), self.picture) };
    }

    /// Takes in what came after the last wait ended, and stops an encoder that may still have a frame in flight, so
    /// the next picture starts it again with a key frame.
    fn settle(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            if let Event::Failed = event {
                self.running = false;
            }
        }
        if self.restart {
            self.encoder.set_running(false);
            self.running = false;
            self.restart = false;
        }
    }
}

/// One retain of a buffer of the pool.
struct Pixels(NonNull<c_void>);

impl Drop for Pixels {
    fn drop(&mut self) {
        // SAFETY: this owns one retain.
        unsafe { ffi::CVPixelBufferRelease(self.0.as_ptr()) };
    }
}

/// A pixel transfer session that scales BGRA on the GPU.
struct Scaler(NonNull<c_void>);

// SAFETY: a VTPixelTransferSession may be used from any thread; `GuestVideo` uses it from one at a time.
unsafe impl Send for Scaler {}

impl Scaler {
    fn new() -> Option<Self> {
        // SAFETY: plain constructor; NULL is checked.
        NonNull::new(unsafe { ffi::rdx_guest_video_scaler_create() }).map(Self)
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: this owns the session.
        unsafe { ffi::rdx_guest_video_scaler_release(self.0.as_ptr()) };
    }
}

/// A pool of IOSurface-backed NV12 or BGRA buffers of one size.
struct Pool {
    raw: NonNull<c_void>,
    width: u16,
    height: u16,
    nv12: bool,
}

// SAFETY: a CVPixelBufferPool may be used from any thread; `GuestVideo` uses it from one at a time.
unsafe impl Send for Pool {}

impl Pool {
    fn new(width: u16, height: u16, nv12: bool) -> Option<Self> {
        // SAFETY: plain constructor; NULL is checked.
        let raw = NonNull::new(unsafe {
            ffi::rdx_guest_video_pool_create_format(
                u32::from(width),
                u32::from(height),
                u32::from(nv12),
            )
        })?;
        Some(Self {
            raw,
            width,
            height,
            nv12,
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: the pool owns one retain; buffers still in use keep it alive themselves.
        unsafe { ffi::CVPixelBufferPoolRelease(self.raw.as_ptr()) };
    }
}

mod ffi {
    use std::ffi::c_void;

    extern "C" {
        /// native/guest_video.m
        pub fn rdx_guest_video_retain(
            pixels: *mut c_void,
            width: *mut u32,
            height: *mut u32,
        ) -> *mut c_void;
        pub fn rdx_guest_video_is_buffer_nv12(pixels: *mut c_void) -> u32;
        pub fn rdx_guest_video_rgba(pixels: *mut c_void, out: *mut u8, capacity: usize) -> u32;
        pub fn rdx_guest_video_pool_create_format(
            width: u32,
            height: u32,
            is_nv12: u32,
        ) -> *mut c_void;
        pub fn rdx_guest_video_scaler_create() -> *mut c_void;
        pub fn rdx_guest_video_scaler_release(session: *mut c_void);
        pub fn rdx_guest_video_scale(
            session: *mut c_void,
            pool: *mut c_void,
            source: *mut c_void,
        ) -> *mut c_void;
        pub fn CVPixelBufferPoolRelease(pool: *mut c_void);
        pub fn CVPixelBufferRelease(pixels: *mut c_void);
    }
}

// The tests drive the encoder with the Direct encoder's native test buffers and decoder, which a
// release host's native code does not have (`rdx_release_host`).
#[cfg(all(test, not(rdx_release_host)))]
pub(crate) mod test_decoder;

#[cfg(all(test, not(rdx_release_host)))]
mod tests {
    use super::test_decoder::{picture, Decoder, TestBuffer};
    use super::*;

    /// A captured picture of `width` x `height` from `seed`, as the capture hands it on.
    fn frame(width: u16, height: u16, seed: u32) -> PixelBuffer {
        let buffer = TestBuffer::new(width, height, &picture(width, height, seed));
        // SAFETY: the test buffer is live for the call; the retain outlives it.
        unsafe { PixelBuffer::retain(buffer.raw()) }.expect("an IOSurface-backed BGRA buffer")
    }

    fn encoded(result: Result<Option<(bool, Vec<u8>)>, EncodeError>) -> (bool, Vec<u8>) {
        result
            .expect("the encoder works")
            .expect("an access unit for the picture")
    }

    fn guest_video() -> GuestVideo {
        GuestVideo::new().expect("this Mac has a hardware H.264 encoder")
    }

    fn has_hevc() -> bool {
        GuestVideo::codecs().contains(&Codec::Hevc)
    }

    const W: u16 = 640;
    const H: u16 = 360;

    #[test]
    fn starts_with_a_key_frame_then_codes_deltas_and_key_frames_on_request() {
        let mut video = guest_video();
        let decoder = Decoder::h264();
        for (seed, key) in [(0, true), (1, false), (2, true)] {
            let (is_key, unit) =
                encoded(video.encode(&frame(W, H, seed), (W, H), Codec::H264, key));
            assert_eq!(is_key, key, "picture {seed}");
            if key {
                decoder.assert_key_frame(&unit);
            } else {
                decoder.assert_delta(&unit);
            }
            decoder.assert_decodes_as(&unit, W, H);
        }
    }

    /// An HEVC stream starts with VPS, SPS and PPS before an IRAP picture, goes on in deltas, and a key frame asked
    /// for later carries its parameter sets again, so a guest can start from any key frame.
    #[test]
    fn codes_hevc_with_its_parameter_sets_before_every_key_frame() {
        assert!(has_hevc(), "this Mac has a hardware HEVC encoder");
        let mut video = guest_video();
        let decoder = Decoder::hevc();
        for (seed, key) in [(0, true), (1, false), (2, false), (3, true)] {
            let (is_key, unit) =
                encoded(video.encode(&frame(W, H, seed), (W, H), Codec::Hevc, key));
            assert_eq!(is_key, key, "picture {seed}");
            if key {
                decoder.assert_key_frame(&unit);
            } else {
                decoder.assert_delta(&unit);
            }
            decoder.assert_decodes_as(&unit, W, H);
        }
    }

    /// A picture asked for in another codec is a key frame of that codec even when no key frame was asked for, and
    /// the stream goes on in deltas of it; and back.
    #[test]
    fn a_codec_switch_starts_with_a_key_frame_of_the_new_codec() {
        assert!(has_hevc(), "this Mac has a hardware HEVC encoder");
        let mut video = guest_video();
        let mut seed = 0;
        for (codec, decoder) in [
            (Codec::H264, Decoder::h264()),
            (Codec::Hevc, Decoder::hevc()),
            (Codec::H264, Decoder::h264()),
        ] {
            for is_first in [true, false] {
                seed += 1;
                let (is_key, unit) =
                    encoded(video.encode(&frame(W, H, seed), (W, H), codec, false));
                assert_eq!(is_key, is_first, "{codec:?}");
                if is_first {
                    decoder.assert_key_frame(&unit);
                } else {
                    decoder.assert_delta(&unit);
                }
                decoder.assert_decodes_as(&unit, W, H);
            }
        }
    }

    /// The capture is coded at the size the session asks for, smaller than it, with its colours kept; a new size is
    /// a key frame of that size.
    #[test]
    fn codes_the_capture_at_the_size_asked() {
        let mut video = guest_video();
        let decoder = Decoder::h264();
        let captured = frame(W, H, 0);
        for size in [(320, 180), (320, 180), (480, 270)] {
            let (_, unit) = encoded(video.encode(&captured, size, Codec::H264, false));
            decoder.assert_decodes_as(&unit, size.0, size.1);
        }
        let (key, resized) = encoded(video.encode(&captured, (W, H), Codec::H264, false));
        assert!(key);
        decoder.assert_key_frame(&resized);
        decoder.assert_decodes_as(&resized, W, H);
    }

    /// A rate set mid-stream applies from the next picture without a new session: a busy picture costs far less at
    /// the lowest target than at the highest, and the stream goes on in deltas that decode. The targets are asked
    /// for past the encoder's range, which it would ignore, so they arrive only held to it: 200 Mbps at 60 fps for
    /// `u32::MAX`, 100 kbps at 1 fps for 0. Pictures come at the session's pace, so that rate control, which reads
    /// their times, sees the target's budget per picture rather than that of pictures coded back to back.
    #[test]
    fn a_rate_set_mid_stream_applies_to_the_next_pictures_held_to_the_encoders_range() {
        const PACE: Duration = Duration::from_millis(1000 / MAX_FPS as u64);
        let mut video = guest_video();
        let decoder = Decoder::h264();
        let mut seed = 0;
        let mut mean = |video: &mut GuestVideo| {
            let mut sizes = Vec::new();
            for _ in 0..12 {
                seed += 1;
                let started = Instant::now();
                if let Some((key, unit)) = video
                    .encode(&frame(W, H, seed), (W, H), Codec::H264, false)
                    .expect("the encoder works")
                {
                    assert_eq!(key, seed == 1, "picture {seed}");
                    decoder.assert_decodes_as(&unit, W, H);
                    sizes.push(unit.len());
                }
                std::thread::sleep(PACE.saturating_sub(started.elapsed()));
            }
            // The last pictures, once rate control has followed the target.
            let last = &sizes[sizes.len().saturating_sub(6)..];
            assert!(!last.is_empty(), "rate control coded some pictures");
            last.iter().sum::<usize>() / last.len()
        };
        video.set_rate(u32::MAX, u32::MAX, MAX_QP);
        let high = mean(&mut video);
        video.set_rate(0, 0, MAX_QP);
        let low = mean(&mut video);
        assert!(
            low * 2 < high,
            "a picture costs {low} bytes at 100 kbps and {high} at 200 Mbps"
        );
    }

    /// A guest's encoder keeps the idle companion session a Direct session keeps (docs/direct.md §8.1), under which
    /// the low-latency session encodes a picture of the size a guest's window shows in about half the time.
    #[test]
    fn a_guest_encoder_keeps_the_companion_session() {
        let mut video = guest_video();
        encoded(video.encode(&frame(W, H, 0), (W, H), Codec::H264, true));
        assert!(video.stats().companion);
    }

    #[test]
    fn a_still_picture_costs_little_once_it_is_coded() {
        let mut video = guest_video();
        let still = frame(W, H, 3);
        let (_, first) = encoded(video.encode(&still, (W, H), Codec::H264, true));
        let mut last = first.clone();
        for _ in 0..5 {
            let (key, unit) = encoded(video.encode(&still, (W, H), Codec::H264, false));
            assert!(!key);
            last = unit;
        }
        assert!(
            last.len() < 1_000 && last.len() * 20 < first.len(),
            "a still picture's delta is {} bytes after a {}-byte key frame",
            last.len(),
            first.len()
        );
    }

    #[test]
    fn refuses_a_size_it_cannot_code_the_picture_at() {
        let mut video = guest_video();
        let captured = frame(256, 144, 0);
        for size in [(255, 144), (256, 143), (0, 144), (258, 144), (256, 146)] {
            assert_eq!(
                video.encode(&captured, size, Codec::H264, true),
                Err(EncodeError),
                "{size:?}"
            );
        }
        // The encoder still works after refusing them.
        let (key, unit) = encoded(video.encode(&captured, (256, 144), Codec::H264, false));
        assert!(key);
        Decoder::h264().assert_key_frame(&unit);
    }

    /// A JPEG picture is the capture's pixels as RGBA, opaque whatever alpha the capture had.
    #[test]
    fn a_jpeg_picture_is_the_capture_in_rgba() {
        let bgra = picture(4, 2, 0);
        let buffer = TestBuffer::new(4, 2, &bgra);
        // SAFETY: the test buffer is live for the call.
        let frame = unsafe { PixelBuffer::retain(buffer.raw()) }.expect("a buffer");
        drop(buffer);
        let rgba = frame.rgba().expect("readable");
        let wanted: Vec<u8> = bgra
            .chunks(4)
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], 0xff])
            .collect();
        assert_eq!(rgba, wanted);
    }
}
