//! The decoders a session window can use, in the order they are tried, and the picture they
//! all hand the presenter.
//!
//! The GPU first (VA-API, `rdx-vaapi`), then the system's openh264 (`rdx-openh264`, opened at
//! run time), and with neither the window refuses the session and says what to install. FFmpeg
//! is deliberately not used: distributions build their libavcodec with GPL code. A window
//! that started on VA-API goes on in openh264 if VA-API gives up during the session
//! ([`Fallback`]). Both decode H.264, which every attempt offers; neither decodes another codec,
//! so the sink advertises no codec bit (`rdx_frame_sink.h`, `decoders`).

use crate::colour::Colour;

/// Where a decoder decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// VA-API: the GPU's own decoder.
    Vaapi,
    /// The system's openh264, in software.
    OpenH264,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "VA-API",
            Self::OpenH264 => "openh264",
        }
    }
}

/// The order decoders are tried in: hardware before software.
const ORDER: [Backend; 2] = [Backend::Vaapi, Backend::OpenH264];

/// A backend that could not be used, and why, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub backend: Backend,
    pub reason: String,
}

/// Opens the first backend `open` can, in [`ORDER`]: hardware first. A backend is asked only
/// once every one before it refused. Err says why each one refused, in order.
pub fn open_first<D>(
    mut open: impl FnMut(Backend) -> Result<D, String>,
) -> Result<(Backend, D), Vec<Refused>> {
    let mut refused = Vec::new();
    for backend in ORDER {
        match open(backend) {
            Ok(decoder) => return Ok((backend, decoder)),
            Err(reason) => refused.push(Refused { backend, reason }),
        }
    }
    Err(refused)
}

/// Why a frame did not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A reference picture or parameter set is missing: the host is asked for a key frame.
    NeedsKeyFrame,
    /// The decoder failed: the endpoint is told `decode_failed`, and asks for one itself.
    Failed,
    /// The stream uses something this decoder does not take, which another may: VA-API's
    /// parser refuses interlaced pictures and B slices.
    Unsupported,
    /// The decoder's device failed (a libva call, or the driver's answer).
    Device,
}

/// VA-API errors in a row, with no picture between them, after which the window goes on in
/// software. The endpoint ends an attempt at its third `decode_failed` in a row
/// (`DECODE_FAILURES`), so the switch comes at the second, which is not reported as one.
const DEVICE_ERRORS_BEFORE_SOFTWARE: u32 = 2;

/// Opens the software decoder when the hardware gives up.
pub type OpenSoftware = Box<dyn FnOnce() -> Result<Box<dyn VideoDecoder>, String> + Send>;

/// The window's decoder: VA-API until it cannot go on, then the system's openh264 for the rest of
/// the window. A switch resyncs: the frame it happened on is reported as needing a key frame,
/// so the host is asked for one and the software decoder starts from it.
pub struct Fallback {
    current: Box<dyn VideoDecoder>,
    open_software: Option<OpenSoftware>,
    device_errors: u32,
    dmabuf_output: bool,
    active_codec: u16,
    log: Box<dyn Fn(&str) + Send>,
}

impl Fallback {
    /// `hardware` first; `open_software` at most once, when it gives up.
    pub fn new(
        hardware: Box<dyn VideoDecoder>,
        open_software: OpenSoftware,
        log: impl Fn(&str) + Send + 'static,
    ) -> Fallback {
        Fallback {
            current: hardware,
            open_software: Some(open_software),
            device_errors: 0,
            dmabuf_output: false,
            active_codec: 1,
            log: Box::new(log),
        }
    }

    fn give_up(&mut self, why: &str) -> DecodeError {
        if self.active_codec != 1 {
            // OpenH264 decodes H.264 only; do not discard it when HEVC or AV1 fails.
            return DecodeError::Failed;
        }
        let Some(open) = self.open_software.take() else {
            return DecodeError::Failed;
        };
        match open() {
            Ok(mut software) => {
                software.set_dmabuf_output(self.dmabuf_output);
                (self.log)(&format!(
                    "VA-API stopped ({why}); decoding with openh264 from now on"
                ));
                self.current = software;
                self.device_errors = 0;
                DecodeError::NeedsKeyFrame
            }
            Err(reason) => {
                (self.log)(&format!(
                    "VA-API stopped ({why}) and openh264 cannot decode: {reason}"
                ));
                DecodeError::Failed
            }
        }
    }
}

impl VideoDecoder for Fallback {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture>, DecodeError> {
        match self.current.decode(access_unit) {
            Ok(picture) => {
                if picture.is_some() {
                    self.device_errors = 0;
                }
                Ok(picture)
            }
            Err(DecodeError::Unsupported) => Err(self.give_up("a stream it does not take")),
            Err(DecodeError::Device) => {
                self.device_errors += 1;
                if self.device_errors < DEVICE_ERRORS_BEFORE_SOFTWARE {
                    return Err(DecodeError::Failed);
                }
                Err(self.give_up("its device failed"))
            }
            Err(error) => Err(error),
        }
    }

    fn reset(&mut self) {
        self.current.reset();
        self.device_errors = 0;
    }

    fn set_dmabuf_output(&mut self, enabled: bool) {
        self.dmabuf_output = enabled;
        self.current.set_dmabuf_output(enabled);
    }

    fn supported_codecs(&self) -> u32 {
        self.current.supported_codecs()
    }

    fn set_codec(&mut self, codec: u16) -> bool {
        if self.current.set_codec(codec) {
            self.active_codec = codec;
            self.device_errors = 0;
            true
        } else {
            false
        }
    }
}

/// A decoder of one session window, run on the window's decode thread.
pub trait VideoDecoder: Send {
    /// Decodes one access unit (H.264/HEVC Annex-B or AV1 OBU temporal unit). None for a unit
    /// that holds no picture.
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture>, DecodeError>;
    /// Forgets the stream, as a new attempt begins.
    fn reset(&mut self);
    /// Enables or disables zero-copy DMA-BUF output when supported by the GL context.
    fn set_dmabuf_output(&mut self, _enabled: bool) {}
    /// Bitmask of supported `RDX_FRAME_CODEC_*` codecs (bit `codec_id - 1`). Default: H.264 only.
    fn supported_codecs(&self) -> u32 {
        1
    }
    /// Selects the active codec (`RDX_FRAME_CODEC_*`); returns false when unsupported.
    fn set_codec(&mut self, codec: u16) -> bool {
        codec == 1
    }
}

/// Bounded recycle pool of NV12 plane buffers shared between the decode thread and the presenter
/// so CPU decode paths reuse allocations instead of allocating 3–12 MB per frame.
#[derive(Default, Debug)]
pub struct Nv12Pool {
    buffers: std::sync::Mutex<Vec<Vec<u8>>>,
}

const MAX_POOLED_NV12_BUFFERS: usize = 3;

impl Nv12Pool {
    /// Borrows a buffer with at least `needed` capacity (cleared, length 0).
    pub fn take(&self, needed: usize) -> Vec<u8> {
        let mut guard = self
            .buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = guard.iter().position(|buf| buf.capacity() >= needed) {
            let mut buf = guard.swap_remove(index);
            buf.clear();
            return buf;
        }
        if let Some(mut buf) = guard.pop() {
            buf.clear();
            buf.reserve(needed);
            return buf;
        }
        Vec::with_capacity(needed)
    }

    /// Returns a buffer to the pool if space remains.
    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        buf.clear();
        let mut guard = self
            .buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() < MAX_POOLED_NV12_BUFFERS {
            guard.push(buf);
        }
    }
}

/// A decoded picture as tightly packed CPU NV12: `height` rows of `width` luma bytes, then
/// `chroma_height` rows of `chroma_width` Cb and Cr pairs.
pub struct Nv12 {
    pub width: u32,
    pub height: u32,
    pub planes: Vec<u8>,
    pub colour: Colour,
    pool: Option<std::sync::Arc<Nv12Pool>>,
}

impl Clone for Nv12 {
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            planes: self.planes.clone(),
            colour: self.colour,
            pool: None,
        }
    }
}

impl std::fmt::Debug for Nv12 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nv12")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("planes_len", &self.planes.len())
            .field("colour", &self.colour)
            .finish()
    }
}

impl PartialEq for Nv12 {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.planes == other.planes
            && self.colour == other.colour
    }
}

impl Eq for Nv12 {}

impl Drop for Nv12 {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::take(&mut self.planes);
            pool.recycle(buf);
        }
    }
}

impl Nv12 {
    /// Cb and Cr pairs a row, and rows of them: half the picture's, rounded up.
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    pub fn luma(&self) -> &[u8] {
        &self.planes[..self.width as usize * self.height as usize]
    }

    pub fn chroma(&self) -> &[u8] {
        &self.planes[self.width as usize * self.height as usize..]
    }
}

/// One exported plane of a Linux DMA-BUF picture.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufPlane {
    pub object_index: usize,
    pub drm_format: u32,
    pub offset: u32,
    pub pitch: u32,
    pub modifier: u64,
}

/// A decoded NV12 picture exported as Linux DMA-BUF file descriptors from VA-API.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct DmabufFrame {
    pub session_id: u64,
    pub surface_slot: usize,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub crop_left: u32,
    pub crop_top: u32,
    pub objects: Vec<std::os::fd::OwnedFd>,
    pub luma: DmabufPlane,
    pub chroma: DmabufPlane,
    pub colour: Colour,
    pub lease: std::sync::Arc<rdx_vaapi::DmabufLease>,
}

/// A decoded picture handed to the presenter: either CPU NV12 planes or a zero-copy Linux
/// DMA-BUF surface.
#[derive(Debug)]
pub enum Picture {
    Cpu(Nv12),
    #[cfg(target_os = "linux")]
    Dmabuf(DmabufFrame),
}

impl Picture {
    #[cfg(test)]
    pub fn cpu(width: u32, height: u32, planes: Vec<u8>, colour: Colour) -> Self {
        Self::Cpu(Nv12 {
            width,
            height,
            planes,
            colour,
            pool: None,
        })
    }

    pub fn cpu_pooled(
        width: u32,
        height: u32,
        planes: Vec<u8>,
        colour: Colour,
        pool: std::sync::Arc<Nv12Pool>,
    ) -> Self {
        Self::Cpu(Nv12 {
            width,
            height,
            planes,
            colour,
            pool: Some(pool),
        })
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu(nv12) => nv12.width,
            #[cfg(target_os = "linux")]
            Self::Dmabuf(dmabuf) => dmabuf.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu(nv12) => nv12.height,
            #[cfg(target_os = "linux")]
            Self::Dmabuf(dmabuf) => dmabuf.height,
        }
    }

    #[cfg(test)]
    pub fn colour(&self) -> Colour {
        match self {
            Self::Cpu(nv12) => nv12.colour,
            #[cfg(target_os = "linux")]
            Self::Dmabuf(dmabuf) => dmabuf.colour,
        }
    }
}

/// One plane of a planar picture as a decoder holds it: its rows `stride` bytes apart.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub bytes: &'a [u8],
    pub stride: usize,
}

/// Tight NV12 byte length for `width` x `height` (4:2:0).
pub fn nv12_byte_len(width: u32, height: u32) -> usize {
    checked_nv12_byte_len(width as usize, height as usize).unwrap_or(0)
}

fn checked_nv12_byte_len(width: usize, height: usize) -> Option<usize> {
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let luma = width.checked_mul(height)?;
    let chroma = cw.checked_mul(2)?.checked_mul(ch)?;
    luma.checked_add(chroma)
}

/// Writes planar 4:2:0 (`y`, `cb`, `cr`) into tightly packed NV12 in `out`, reusing its
/// allocation. Returns `false` (leaving `out` cleared) if any plane is shorter than needed
/// or if either dimension is zero.
pub fn interleave_into(
    y: Plane<'_>,
    cb: Plane<'_>,
    cr: Plane<'_>,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> bool {
    let (width, height) = (width as usize, height as usize);
    if width == 0 || height == 0 {
        out.clear();
        return false;
    }
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let holds = |plane: &Plane<'_>, row: usize, rows: usize| {
        plane.stride >= row
            && rows
                .checked_sub(1)
                .and_then(|last| last.checked_mul(plane.stride))
                .and_then(|start| start.checked_add(row))
                .is_some_and(|needed| plane.bytes.len() >= needed)
    };
    if !holds(&y, width, height)
        || !holds(&cb, chroma_width, chroma_height)
        || !holds(&cr, chroma_width, chroma_height)
    {
        out.clear();
        return false;
    }
    let Some(luma_len) = width.checked_mul(height) else {
        out.clear();
        return false;
    };
    let Some(chroma_row_bytes) = chroma_width.checked_mul(2) else {
        out.clear();
        return false;
    };
    let Some(total) = chroma_row_bytes
        .checked_mul(chroma_height)
        .and_then(|chroma_len| luma_len.checked_add(chroma_len))
    else {
        out.clear();
        return false;
    };
    out.clear();
    out.resize(total, 0);

    let (y_dst, uv_dst) = out.split_at_mut(luma_len);
    if y.stride == width {
        y_dst.copy_from_slice(&y.bytes[..luma_len]);
    } else {
        for (dst_row, src_row) in y_dst.chunks_exact_mut(width).zip(y.bytes.chunks(y.stride)) {
            dst_row.copy_from_slice(&src_row[..width]);
        }
    }

    let cb_rows = cb.bytes.chunks(cb.stride);
    let cr_rows = cr.bytes.chunks(cr.stride);
    for (dst_row, (cb_row, cr_row)) in uv_dst
        .chunks_exact_mut(chroma_row_bytes)
        .zip(cb_rows.zip(cr_rows))
    {
        let cb_src = &cb_row[..chroma_width];
        let cr_src = &cr_row[..chroma_width];
        let (cb_chunks, cb_rem) = cb_src.as_chunks::<8>();
        let (cr_chunks, cr_rem) = cr_src.as_chunks::<8>();
        let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<16>();
        for ((dst16, cb8), cr8) in dst_chunks.iter_mut().zip(cb_chunks).zip(cr_chunks) {
            dst16[0] = cb8[0];
            dst16[1] = cr8[0];
            dst16[2] = cb8[1];
            dst16[3] = cr8[1];
            dst16[4] = cb8[2];
            dst16[5] = cr8[2];
            dst16[6] = cb8[3];
            dst16[7] = cr8[3];
            dst16[8] = cb8[4];
            dst16[9] = cr8[4];
            dst16[10] = cb8[5];
            dst16[11] = cr8[5];
            dst16[12] = cb8[6];
            dst16[13] = cr8[6];
            dst16[14] = cb8[7];
            dst16[15] = cr8[7];
        }
        for ((dst2, &b), &r) in dst_rem
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(cb_rem)
            .zip(cr_rem)
        {
            dst2[0] = b;
            dst2[1] = r;
        }
    }
    true
}

/// A planar 4:2:0 picture (`width` by `height` luma, Cb and Cr each half of that, rounded up)
/// as tightly packed NV12. None where a plane is shorter than its rows need.
#[cfg(test)]
pub fn interleave(
    y: Plane<'_>,
    cb: Plane<'_>,
    cr: Plane<'_>,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let mut nv12 = Vec::with_capacity(nv12_byte_len(width, height));
    interleave_into(y, cb, cr, width, height, &mut nv12).then_some(nv12)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A decoder that answers each unit by its first byte: `p` a picture, `n` none, `u`
    /// unsupported, `d` a device error, `f` a failed frame. It writes what it was given, and
    /// its resets, under its name.
    struct Scripted {
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl VideoDecoder for Scripted {
        fn decode(&mut self, unit: &[u8]) -> Result<Option<Picture>, DecodeError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} {}", self.name, unit[0] as char));
            match unit[0] {
                b'p' => Ok(Some(Picture::cpu(
                    2,
                    2,
                    vec![0; 6],
                    Colour::from_stream(1, false),
                ))),
                b'n' => Ok(None),
                b'u' => Err(DecodeError::Unsupported),
                b'd' => Err(DecodeError::Device),
                _ => Err(DecodeError::Failed),
            }
        }

        fn reset(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} reset", self.name));
        }
    }

    fn fallback(can_open: bool) -> (Fallback, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::default());
        let hardware = Box::new(Scripted {
            name: "va",
            log: Arc::clone(&log),
        });
        let opening = Arc::clone(&log);
        let open: OpenSoftware = Box::new(move || {
            opening.lock().unwrap().push("open openh264".to_owned());
            if !can_open {
                return Err("no libopenh264".to_owned());
            }
            Ok(Box::new(Scripted {
                name: "ff",
                log: opening,
            }) as Box<dyn VideoDecoder>)
        });
        let said = Arc::clone(&log);
        let decoder = Fallback::new(hardware, open, move |line| {
            said.lock().unwrap().push(format!("log: {}", &line[..12]));
        });
        (decoder, log)
    }

    fn outcome(decoder: &mut Fallback, unit: &[u8]) -> &'static str {
        match decoder.decode(unit) {
            Ok(Some(_)) => "picture",
            Ok(None) => "none",
            Err(DecodeError::NeedsKeyFrame) => "key frame",
            Err(DecodeError::Failed) => "failed",
            Err(DecodeError::Unsupported) => "unsupported",
            Err(DecodeError::Device) => "device",
        }
    }

    /// A stream VA-API does not take moves the window to openh264 at once; device errors do at
    /// the second in a row, the first being a failed frame. Either way the switch asks for a key
    /// frame rather than counting as a failure, and openh264 decodes from then on.
    #[test]
    fn the_window_goes_on_in_software_when_vaapi_gives_up() {
        let (mut decoder, log) = fallback(true);
        assert_eq!(outcome(&mut decoder, b"p"), "picture");
        assert_eq!(outcome(&mut decoder, b"u"), "key frame");
        assert_eq!(outcome(&mut decoder, b"p"), "picture");
        assert_eq!(
            outcome(&mut decoder, b"u"),
            "failed",
            "openh264's own errors pass"
        );
        decoder.reset();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "va p",
                "va u",
                "open openh264",
                "log: VA-API stopp",
                "ff p",
                "ff u",
                "ff reset"
            ]
        );

        let (mut decoder, log) = fallback(true);
        assert_eq!(outcome(&mut decoder, b"d"), "failed");
        assert_eq!(outcome(&mut decoder, b"p"), "picture", "a picture between");
        assert_eq!(outcome(&mut decoder, b"d"), "failed");
        assert_eq!(
            outcome(&mut decoder, b"n"),
            "none",
            "no picture: still in a row"
        );
        assert_eq!(outcome(&mut decoder, b"d"), "key frame");
        assert_eq!(outcome(&mut decoder, b"p"), "picture");
        assert_eq!(log.lock().unwrap().last().unwrap(), "ff p");
    }

    /// With no openh264 to go to, VA-API keeps the window, its errors are failed frames, and
    /// openh264 is not looked for again.
    #[test]
    fn without_software_vaapi_keeps_the_window() {
        let (mut decoder, log) = fallback(false);
        assert_eq!(outcome(&mut decoder, b"u"), "failed");
        assert_eq!(outcome(&mut decoder, b"u"), "failed");
        assert_eq!(outcome(&mut decoder, b"p"), "picture");
        let opened = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| *line == "open openh264")
            .count();
        assert_eq!(opened, 1);
    }

    /// The GPU is asked first; the system's openh264 only once it refused; with neither, both
    /// reasons are kept in that order.
    #[test]
    fn hardware_is_tried_before_software() {
        let mut asked = Vec::new();
        let opened = open_first(|backend| {
            asked.push(backend);
            Ok(backend)
        });
        assert_eq!(opened, Ok((Backend::Vaapi, Backend::Vaapi)));
        assert_eq!(
            asked,
            [Backend::Vaapi],
            "openh264 is not opened beside the GPU"
        );

        asked.clear();
        let opened = open_first(|backend| {
            asked.push(backend);
            match backend {
                Backend::Vaapi => Err("no render node".to_owned()),
                Backend::OpenH264 => Ok(()),
            }
        });
        assert_eq!(opened, Ok((Backend::OpenH264, ())));
        assert_eq!(asked, [Backend::Vaapi, Backend::OpenH264]);

        let refused = open_first::<()>(|backend| Err(format!("no {}", backend.name())));
        assert_eq!(
            refused,
            Err(vec![
                Refused {
                    backend: Backend::Vaapi,
                    reason: "no VA-API".to_owned(),
                },
                Refused {
                    backend: Backend::OpenH264,
                    reason: "no openh264".to_owned(),
                },
            ])
        );
    }

    /// openh264's planes come with padded rows; the presenter takes tight NV12 with Cb before Cr,
    /// whose swap would turn red to blue.
    #[test]
    fn a_planar_picture_becomes_tight_nv12_with_cb_first() {
        // 3 by 3: chroma is 2 by 2, rounded up. Rows are padded to 8 bytes.
        let y: Vec<u8> = (0..24).collect();
        let cb = [10, 11, 0, 0, 0, 0, 0, 0, 12, 13];
        let cr = [20, 21, 0, 0, 0, 0, 0, 0, 22, 23];
        let plane = |bytes| Plane { bytes, stride: 8 };
        let nv12 = interleave(plane(&y), plane(&cb), plane(&cr), 3, 3).unwrap();
        assert_eq!(
            nv12,
            [0, 1, 2, 8, 9, 10, 16, 17, 18, 10, 20, 11, 21, 12, 22, 13, 23]
        );
        let picture = Nv12 {
            width: 3,
            height: 3,
            planes: nv12,
            colour: Colour::from_stream(1, false),
            pool: None,
        };
        assert_eq!(picture.chroma_size(), (2, 2));
        assert_eq!(picture.luma().len(), 9);
        assert_eq!(picture.chroma(), [10, 20, 11, 21, 12, 22, 13, 23]);

        // A plane one byte short of its last row is refused, never read past.
        assert_eq!(
            interleave(plane(&y[..18]), plane(&cb), plane(&cr), 3, 3),
            None
        );
        assert_eq!(
            interleave(plane(&y), plane(&cb[..9]), plane(&cr), 3, 3),
            None
        );
        let narrow = Plane {
            bytes: &y,
            stride: 2,
        };
        assert_eq!(interleave(narrow, plane(&cb), plane(&cr), 3, 3), None);
    }

    /// Pooled NV12 buffers recycle on drop so repeated frames reuse the same backing allocation,
    /// and the chunked 8-pair interleave matches scalar pairing across both full chunks and tail.
    #[test]
    fn nv12_pool_reuses_buffers_and_chunked_interleave_handles_wide_rows() {
        let pool = Arc::new(Nv12Pool::default());
        let (w, h) = (36u32, 4u32); // chroma_width = 18 -> 2x8 chunks + 2 tail pairs
        let y_data: Vec<u8> = (0..(w * h) as usize).map(|i| (i % 251) as u8).collect();
        let cb_data: Vec<u8> = (0..(18 * 2)).map(|i| (i * 3) as u8).collect();
        let cr_data: Vec<u8> = (0..(18 * 2)).map(|i| (i * 5 + 1) as u8).collect();

        let mut buf = pool.take(nv12_byte_len(w, h));
        assert!(interleave_into(
            Plane {
                bytes: &y_data,
                stride: w as usize
            },
            Plane {
                bytes: &cb_data,
                stride: 18
            },
            Plane {
                bytes: &cr_data,
                stride: 18
            },
            w,
            h,
            &mut buf,
        ));
        let ptr_before = buf.as_ptr();
        let picture =
            Picture::cpu_pooled(w, h, buf, Colour::from_stream(1, false), Arc::clone(&pool));
        match &picture {
            Picture::Cpu(nv12) => {
                assert_eq!(nv12.luma(), y_data.as_slice());
                for row in 0..2 {
                    for col in 0..18 {
                        let idx = row * 36 + col * 2;
                        assert_eq!(nv12.chroma()[idx], cb_data[row * 18 + col]);
                        assert_eq!(nv12.chroma()[idx + 1], cr_data[row * 18 + col]);
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Picture::Dmabuf(_) => panic!("expected CPU pooled picture"),
        }
        drop(picture);
        let reused = pool.take(nv12_byte_len(w, h));
        assert_eq!(
            reused.as_ptr(),
            ptr_before,
            "dropped Nv12 returns buffer to pool"
        );
    }

    #[test]
    fn interleave_into_rejects_zero_dimensions_without_panicking() {
        let mut out = vec![1, 2, 3];
        let empty = Plane {
            bytes: &[],
            stride: 0,
        };
        assert!(!interleave_into(empty, empty, empty, 0, 4, &mut out));
        assert!(out.is_empty());
        assert!(!interleave_into(empty, empty, empty, 4, 0, &mut out));
        assert!(out.is_empty());
    }
}
