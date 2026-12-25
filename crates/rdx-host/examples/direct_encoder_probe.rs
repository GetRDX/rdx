//! Direct media encoder probe (docs/direct.md §16.5, P2). Drives the VideoToolbox Direct encoder with synthetic
//! IOSurface BGRA screens (the text screen of `native/webrtc/video_quality_probe.mm`) and reports, as JSON lines:
//! submit-to-output time and the encoder's own encode time for typing and full-screen text changes, frame sizes,
//! the IDR size, settled still-screen luma PSNR after the §8.3 refresh schedule (decoded with VTDecompressionSession)
//! and colour patches. `frames` writes a §13.8 frame directory of a text-and-motion workload for the replay tools.
//! VideoToolbox needs no Screen Recording, so this runs over SSH.
//!
//! ```text
//! direct_encoder_probe measure [--sizes 1280x828,...] [--rc ll,default] [--qp 36,44] [--bitrate BPS] [--companion on]
//!     [--cavlc on] [--input bgra|nv12] [--codec h264|hevc]
//! direct_encoder_probe frames --out DIR --size WxH
//! direct_encoder_probe flip [--sizes 1188x768,1920x1240] [--bitrates BPS,...] [--rounds N] [--companion on]
//!     [--cavlc on] [--input bgra|nv12] [--codec h264|hevc]
//! direct_encoder_probe scroll [--sizes 1554x1004,...] [--bitrates 8000000,20000000,60000000] [--fps 60]
//!     [--seconds 6] [--warmup 1] [--codec h264|hevc] [--companion on] [--rounds N] [--dump DIR]
//! ```
//!
//! `--companion on` asks the encoder for the idle companion session a host session without a WebRTC peer keeps
//! (docs/direct.md §8.1); without it the encoder runs alone, as it does beside a peer's own encoder. `--cavlc on`
//! asks it for CAVLC entropy coding instead of CABAC (§8.1). The probe reads no user default. Each line's
//! `companion` and `cavlc` say whether the encoder's newest encoding session had the companion and took CAVLC.
//! `--input nv12` hands the encoder 420v buffers, converted from the same screens through the BT.709 matrix into video
//! range and tagged as capture tags its 420v samples, as a session without a WebRTC peer captures (docs/direct.md
//! §8.2); BGRA otherwise. Each line's `input` names it. `--codec hevc` encodes HEVC Main instead of H.264 High
//! (§8.1), and the decoder decodes it as such; CAVLC asks nothing of an HEVC session, and the flip's slice QPs are
//! read from H.264 only (-1 for HEVC). Each line's `codec` names it.
//!
//! `scroll` encodes the way a guest link's Mac encoder does (`guest_video.rs`: low-latency rate control, a quantiser
//! cap of 44, at most 60 expected frames a second, BGRA input, one picture in flight) a continuously scrolling text
//! band on the code page, the latency responder's `busy` pattern with `--band 580,0,1000,1000`, submitted on a
//! real-time schedule. Per bitrate it reports the bytes produced and the luma PSNR of every measured output after
//! decoding in order (the whole picture, and the band alone). A picture rate control drops is counted without
//! waiting for it. `--dump DIR` also writes, per run, the measured outputs' source luma and decoded luma as Y4M files
//! (`<codec>-<w>x<h>-<fps>fps-<bitrate>-r<round>-ref.y4m` and `-dis.y4m`, rounds counted from 1) for VMAF, and names
//! them in the line's `dump_ref` and `dump_dis`.

#[cfg(all(target_os = "macos", feature = "development-session"))]
mod probe {
    use rdx_host::direct_encoder::{
        Admission, Codec, DirectEncoder, EncoderSettings, EncoderStats, LOW_LATENCY_RC_DEFAULT,
    };
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    mod native {
        use std::ffi::c_void;

        extern "C" {
            pub fn rdx_direct_encoder_test_buffer_from_bgra(
                width: u32,
                height: u32,
                bgra: *const u8,
                stride: usize,
            ) -> *mut c_void;
            pub fn rdx_direct_encoder_test_nv12_buffer_from_bgra(
                width: u32,
                height: u32,
                bgra: *const u8,
                stride: usize,
            ) -> *mut c_void;
            pub fn rdx_direct_encoder_test_write_bgra(
                pixels: *mut c_void,
                bgra: *const u8,
                stride: usize,
            ) -> u32;
            pub fn rdx_direct_encoder_test_render_code_page(
                bgra: *mut u8,
                width: u32,
                height: u32,
                stride: usize,
                scale: f64,
                seed: u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_now_us() -> i64;
            pub fn rdx_direct_encoder_test_decoder_create(
                codec: u32,
                output_format: u32,
            ) -> *mut c_void;
            pub fn rdx_direct_encoder_test_decode(
                decoder: *mut c_void,
                data: *const u8,
                length: usize,
                out: *mut u8,
                capacity: usize,
                width: *mut u32,
                height: *mut u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_decoder_destroy(decoder: *mut c_void);
            pub fn CVPixelBufferRelease(pixels: *mut c_void);
            pub fn CFGetRetainCount(object: *const c_void) -> isize;
        }
    }

    const DECODE_BGRA: u32 = 0;
    const DECODE_420V: u32 = 1;
    const BITRATE_START: u32 = 25_000_000;
    const EXPECTED_FPS: u32 = 60;
    const OUTPUT_WAIT: Duration = Duration::from_secs(1);
    const TYPING_KEYS: u32 = 60;
    const TYPING_INTERVAL: Duration = Duration::from_millis(67);
    const FULL_CHANGES: u32 = 12;
    const FULL_CHANGE_INTERVAL: Duration = Duration::from_millis(300);
    /// §8.3: re-encode the newest buffer at +100 ms, then every 200 ms, until 5 s after the last capture.
    const REFRESH_FIRST: Duration = Duration::from_millis(100);
    const REFRESH_EVERY: Duration = Duration::from_millis(200);
    const REFRESH_UNTIL: Duration = Duration::from_secs(5);

    // The screen of video_quality_probe.mm, pixel for pixel.
    const LINE: u32 = 20;
    const CELL: u32 = 9;
    const GRADIENT_HEIGHT: u32 = 200;
    const TYPING_COLUMNS: u32 = 120;
    const LINE_GLYPHS: u32 = 130;
    type Bgr = [u8; 3];
    const PAPER: Bgr = [250, 250, 250];
    const INK: Bgr = [32, 32, 32];
    const BLUE: Bgr = [179, 51, 0];
    const GREEN: Bgr = [23, 125, 6];
    const TERMINAL: Bgr = [30, 30, 30];
    const TERMINAL_INK: Bgr = [212, 212, 212];

    fn hash(mut value: u32) -> u32 {
        value ^= value >> 16;
        value = value.wrapping_mul(0x7feb_352d);
        value ^= value >> 15;
        value = value.wrapping_mul(0x846c_a68b);
        value ^ (value >> 16)
    }

    #[derive(Clone)]
    struct Screen {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    }

    impl Screen {
        fn new(width: u32, height: u32) -> Self {
            let mut screen = Self {
                width,
                height,
                pixels: vec![0; width as usize * height as usize * 4],
            };
            for y in screen.text_bottom()..height {
                for x in 0..width {
                    let t = f64::from(x) / f64::from(width - 1);
                    let bgr = [
                        (90.0 + t * 30.0) as u8,
                        (40.0 + t * 140.0) as u8,
                        (20.0 + t * 220.0) as u8,
                    ];
                    screen.put(x, y, bgr);
                }
            }
            screen.rewrite(0);
            screen
        }

        fn text_bottom(&self) -> u32 {
            self.height - GRADIENT_HEIGHT
        }

        fn pane(&self) -> u32 {
            self.width / 2
        }

        fn pane_columns(&self) -> u32 {
            (self.pane() - 8) / CELL
        }

        fn put(&mut self, x: u32, y: u32, bgr: Bgr) {
            let at = (y as usize * self.width as usize + x as usize) * 4;
            self.pixels[at..at + 4].copy_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }

        fn fill(&mut self, left: u32, top: u32, width: u32, height: u32, bgr: Bgr) {
            for y in top..top + height {
                for x in left..left + width {
                    self.put(x, y, bgr);
                }
            }
        }

        /// Replaces every text line in both panes, like switching to another document.
        fn rewrite(&mut self, seed: u32) {
            let (pane, bottom) = (self.pane(), self.text_bottom());
            self.fill(0, 0, pane, bottom, PAPER);
            self.fill(pane, 0, pane, bottom, TERMINAL);
            for row in 0..bottom / LINE {
                self.draw_line(0, row, row.wrapping_add(seed.wrapping_mul(7919)));
                self.draw_line(
                    pane,
                    row,
                    (row + 1000).wrapping_add(seed.wrapping_mul(7919)),
                );
            }
        }

        fn type_glyph(&mut self, sequence: u32) {
            let columns = TYPING_COLUMNS.min(self.pane_columns());
            let rows = 20.min(self.text_bottom() / LINE / 3);
            let first = 40.min(self.text_bottom() / LINE - rows);
            let (column, row) = (sequence % columns, first + (sequence / columns) % rows);
            let left = self.pane() + 4 + column * CELL;
            self.draw_glyph(left, row * LINE, hash(sequence) | 1, TERMINAL_INK);
        }

        /// Scrolls the document pane by one line.
        fn scroll(&mut self, sequence: u32) {
            let (row_bytes, pane_bytes) = (self.width as usize * 4, self.pane() as usize * 4);
            let bottom = self.text_bottom();
            for y in 0..bottom - LINE {
                let (to, from) = (y as usize * row_bytes, (y + LINE) as usize * row_bytes);
                self.pixels.copy_within(from..from + pane_bytes, to);
            }
            self.fill(0, bottom - LINE, self.pane(), LINE, PAPER);
            self.draw_line(0, bottom / LINE - 1, 5000 + sequence);
        }

        fn draw_glyph(&mut self, left: u32, top: u32, shape: u32, bgr: Bgr) {
            for y in 0..13 {
                for x in 0..7 {
                    let stroke = (shape & 1 != 0 && x == 0)
                        || (shape & 2 != 0 && x == 3)
                        || (shape & 4 != 0 && x == 6)
                        || (shape & 8 != 0 && y == 0)
                        || (shape & 16 != 0 && y == 6)
                        || (shape & 32 != 0 && y == 12)
                        || (shape & 64 != 0 && x * 2 == y);
                    if stroke {
                        self.put(left + x, top + 3 + y, bgr);
                    }
                }
            }
        }

        fn draw_line(&mut self, left: u32, row: u32, seed: u32) {
            let dark = left >= self.pane();
            let length = hash(seed) % LINE_GLYPHS.min(self.pane_columns());
            for column in 0..length {
                let shape = hash(seed.wrapping_mul(131).wrapping_add(column));
                if shape.is_multiple_of(7) {
                    continue;
                }
                let bgr = match () {
                    _ if dark => TERMINAL_INK,
                    _ if shape.is_multiple_of(11) => BLUE,
                    _ if shape.is_multiple_of(13) => GREEN,
                    _ => INK,
                };
                self.draw_glyph(left + 4 + column * CELL, row * LINE, shape >> 3, bgr);
            }
        }

        /// The latency bench's text pattern (scripts/latency/responder.m), drawn at the baseline's viewport scale.
        fn code_page(width: u32, height: u32) -> Self {
            Self::rendered(
                width,
                height,
                f64::from(width) / DISPLAY_POINTS_WIDTH,
                CODE_PAGE_SEED,
            )
        }

        /// The responder's text drawing at `width` x `height` pixels, `scale` pixels to the point, from `seed`.
        fn rendered(width: u32, height: u32, scale: f64, seed: u32) -> Self {
            let mut pixels = vec![0; width as usize * height as usize * 4];
            // SAFETY: `pixels` holds `height` rows of `width * 4` bytes.
            let status = unsafe {
                native::rdx_direct_encoder_test_render_code_page(
                    pixels.as_mut_ptr(),
                    width,
                    height,
                    width as usize * 4,
                    scale,
                    seed,
                )
            };
            assert_eq!(status, 0, "code page");
            Self {
                width,
                height,
                pixels,
            }
        }

        /// The responder's flip: every colour inverted.
        fn inverted(&self) -> Self {
            let mut screen = self.clone();
            for pixel in screen.pixels.as_chunks_mut::<4>().0 {
                for channel in &mut pixel[..3] {
                    *channel = !*channel;
                }
            }
            screen
        }

        /// Six colour columns: black, white, red, green, blue, mid-grey.
        fn patches(width: u32, height: u32) -> Self {
            let mut screen = Self {
                width,
                height,
                pixels: vec![0; width as usize * height as usize * 4],
            };
            for (index, rgb) in PATCHES.iter().enumerate() {
                let left = width * index as u32 / 6;
                let right = width * (index as u32 + 1) / 6;
                screen.fill(left, 0, right - left, height, [rgb[2], rgb[1], rgb[0]]);
            }
            screen
        }

        /// BT.709 limited-range luma of the source codes: the conversion the encoder makes with the sRGB transfer
        /// function, which converts no curve.
        fn reference_luma(&self) -> Vec<u8> {
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| {
                    let (b, g, r) = (f64::from(p[0]), f64::from(p[1]), f64::from(p[2]));
                    (16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0).round() as u8
                })
                .collect()
        }
    }

    const PATCHES: [[u8; 3]; 6] = [
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [128, 128, 128],
    ];

    /// IOSurface buffers reused like ScreenCaptureKit's pool: a buffer the encoder still holds is never written.
    /// They hold 420v when `nv12`, BGRA otherwise.
    struct Pool {
        buffers: Vec<*mut c_void>,
        nv12: bool,
    }

    impl Pool {
        fn new(nv12: bool) -> Self {
            Self {
                buffers: Vec::new(),
                nv12,
            }
        }

        fn capture(&mut self, screen: &Screen) -> *mut c_void {
            let stride = screen.width as usize * 4;
            let unused = |buffer: &*mut c_void| {
                // SAFETY: every pooled buffer is a live CVPixelBuffer this pool retains.
                unsafe { native::CFGetRetainCount(*buffer) == 1 }
            };
            if let Some(buffer) = self.buffers.iter().copied().find(unused) {
                // SAFETY: nobody else holds the buffer, and the screen matches its size.
                let status = unsafe {
                    native::rdx_direct_encoder_test_write_bgra(
                        buffer,
                        screen.pixels.as_ptr(),
                        stride,
                    )
                };
                assert_eq!(status, 0);
                return buffer;
            }
            let make = if self.nv12 {
                native::rdx_direct_encoder_test_nv12_buffer_from_bgra
            } else {
                native::rdx_direct_encoder_test_buffer_from_bgra
            };
            // SAFETY: plain constructor from valid rows.
            let buffer =
                unsafe { make(screen.width, screen.height, screen.pixels.as_ptr(), stride) };
            assert!(!buffer.is_null());
            self.buffers.push(buffer);
            buffer
        }
    }

    impl Drop for Pool {
        fn drop(&mut self) {
            for buffer in self.buffers.drain(..) {
                // SAFETY: the pool owns one retain of each buffer.
                unsafe { native::CVPixelBufferRelease(buffer) };
            }
        }
    }

    fn now_us() -> i64 {
        // SAFETY: reads the host clock.
        unsafe { native::rdx_direct_encoder_test_now_us() }
    }

    struct Frame {
        data: Vec<u8>,
        key: bool,
        /// When the probe submitted the capture or asked for the refresh that produced this frame; a refresh
        /// carries the capture time of the buffer it re-encoded, so replay times come from here.
        requested_us: i64,
        encoded_us: i64,
        width: u32,
        height: u32,
    }

    struct Session {
        encoder: DirectEncoder,
        frames: mpsc::Receiver<Frame>,
        pool: Pool,
        outputs: Vec<Frame>,
        drops: u32,
    }

    impl Session {
        fn new(settings: EncoderSettings, nv12: bool) -> Self {
            let (sender, frames) = mpsc::channel();
            let encoder = DirectEncoder::new(
                settings,
                Box::new(move |output| {
                    let _ = sender.send(Frame {
                        data: output.data.to_vec(),
                        key: output.key,
                        requested_us: output.capture_us,
                        encoded_us: output.encoded_us,
                        width: output.width,
                        height: output.height,
                    });
                }),
                Box::new(|status| eprintln!("direct encoder failure {status}")),
                Box::new(|| true),
            )
            .expect("a hardware encoder for the codec");
            Self {
                encoder,
                frames,
                pool: Pool::new(nv12),
                outputs: Vec::new(),
                drops: 0,
            }
        }

        /// Submits a capture and waits for its output; returns submit-to-output time in µs and the size, or None
        /// when rate control dropped it.
        fn capture(&mut self, screen: &Screen) -> Option<(i64, usize)> {
            let buffer = self.pool.capture(screen);
            let submitted = now_us();
            // SAFETY: the pool keeps the buffer alive during the call.
            unsafe { self.encoder.submit(buffer, submitted) };
            self.await_output(submitted)
        }

        fn refresh(&mut self) -> Option<(i64, usize)> {
            let started = now_us();
            if self.encoder.refresh(false) != Admission::Accepted {
                return None;
            }
            self.await_output(started)
        }

        fn await_output(&mut self, started_us: i64) -> Option<(i64, usize)> {
            let Ok(mut frame) = self.frames.recv_timeout(OUTPUT_WAIT) else {
                self.drops += 1;
                return None;
            };
            frame.requested_us = started_us;
            let result = (frame.encoded_us - started_us, frame.data.len());
            self.outputs.push(frame);
            Some(result)
        }

        /// §8.3's refresh schedule after the last capture.
        fn settle(&mut self) {
            let last_capture = Instant::now();
            let mut next = last_capture + REFRESH_FIRST;
            while next <= last_capture + REFRESH_UNTIL {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                self.refresh();
                next += REFRESH_EVERY;
            }
        }
    }

    #[derive(Default)]
    struct Samples(Vec<i64>);

    impl Samples {
        fn push(&mut self, value: i64) {
            self.0.push(value);
        }

        fn percentile(&self, percent: usize) -> i64 {
            let mut sorted = self.0.clone();
            sorted.sort_unstable();
            if sorted.is_empty() {
                return 0;
            }
            sorted[((sorted.len() * percent).div_ceil(100)).max(1) - 1]
        }

        fn json(&self) -> String {
            format!(
                "{{\"count\":{},\"p50\":{},\"p90\":{},\"max\":{}}}",
                self.0.len(),
                self.percentile(50),
                self.percentile(90),
                self.0.iter().max().copied().unwrap_or(0)
            )
        }
    }

    struct Decoder {
        raw: *mut c_void,
        format: u32,
    }

    /// The native encoder's numbers for its codecs (`RDX_DIRECT_ENCODER_CODEC_*`).
    fn codec_id(codec: Codec) -> u32 {
        match codec {
            Codec::H264 => 1,
            Codec::Hevc => 2,
            Codec::Hevc444 => 5,
        }
    }

    fn codec_name(codec: Codec) -> &'static str {
        match codec {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Hevc444 => "hevc444",
        }
    }

    impl Decoder {
        fn new(format: u32, codec: Codec) -> Self {
            // SAFETY: plain constructor.
            let raw =
                unsafe { native::rdx_direct_encoder_test_decoder_create(codec_id(codec), format) };
            assert!(!raw.is_null());
            Self { raw, format }
        }

        /// The decoded picture: BGRA rows, or the 420v luma plane followed by its chroma plane.
        fn decode(&self, frame: &Frame) -> Vec<u8> {
            let pixels = frame.width as usize * frame.height as usize;
            let mut out = vec![
                0;
                if self.format == DECODE_BGRA {
                    pixels * 4
                } else {
                    pixels * 3 / 2
                }
            ];
            let (mut width, mut height) = (0, 0);
            // SAFETY: the pointers are valid for their lengths during the call.
            let status = unsafe {
                native::rdx_direct_encoder_test_decode(
                    self.raw,
                    frame.data.as_ptr(),
                    frame.data.len(),
                    out.as_mut_ptr(),
                    out.len(),
                    &mut width,
                    &mut height,
                )
            };
            assert_eq!(status, 0, "VTDecompressionSession decodes every output");
            out
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            // SAFETY: created in new.
            unsafe { native::rdx_direct_encoder_test_decoder_destroy(self.raw) };
        }
    }

    /// Luma PSNR over rows top..bottom, and the mean signed error (decoded − reference).
    fn luma_psnr(
        decoded: &[u8],
        reference: &[u8],
        width: u32,
        rows: std::ops::Range<u32>,
    ) -> (f64, f64) {
        luma_psnr_in(decoded, reference, width, rows, 0..width)
    }

    /// Luma PSNR over the rectangle of `rows` and `columns`, and the mean signed error (decoded − reference).
    fn luma_psnr_in(
        decoded: &[u8],
        reference: &[u8],
        width: u32,
        rows: std::ops::Range<u32>,
        columns: std::ops::Range<u32>,
    ) -> (f64, f64) {
        let (mut squared, mut signed, mut count) = (0f64, 0f64, 0u64);
        for row in rows {
            let start = row as usize * width as usize;
            let span = start + columns.start as usize..start + columns.end as usize;
            for (actual, expected) in decoded[span.clone()].iter().zip(&reference[span]) {
                let delta = f64::from(*actual) - f64::from(*expected);
                squared += delta * delta;
                signed += delta;
                count += 1;
            }
        }
        let count = count as f64;
        let mse = squared / count;
        let psnr = if mse == 0.0 {
            99.0
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        };
        (psnr, signed / count)
    }

    struct Measurement {
        typing: Samples,
        typing_bytes: Samples,
        full: Samples,
        full_bytes: Samples,
        idr_bytes: usize,
        idr_us: i64,
        first_psnr: f64,
        settled_psnr: f64,
        settled_gradient_psnr: f64,
        settled_mean_error: f64,
        stats: EncoderStats,
        drops: u32,
    }

    fn measure(size: (u32, u32), settings: EncoderSettings, nv12: bool) -> Measurement {
        let mut session = Session::new(settings, nv12);
        let mut screen = Screen::new(size.0, size.1);
        let buffer = session.pool.capture(&screen);
        let started = now_us();
        // SAFETY: the pool keeps the buffer alive during the call.
        unsafe { session.encoder.submit(buffer, started) };
        session.encoder.set_running(true);
        let (idr_us, idr_bytes) = session.await_output(started).expect("the start IDR");
        std::thread::sleep(Duration::from_millis(500));
        let (mut typing, mut typing_bytes) = (Samples::default(), Samples::default());
        for key in 0..TYPING_KEYS {
            std::thread::sleep(TYPING_INTERVAL);
            screen.type_glyph(key);
            if let Some((elapsed, bytes)) = session.capture(&screen) {
                typing.push(elapsed);
                typing_bytes.push(bytes as i64);
            }
        }
        let (mut full, mut full_bytes) = (Samples::default(), Samples::default());
        for change in 1..=FULL_CHANGES {
            std::thread::sleep(FULL_CHANGE_INTERVAL);
            screen.rewrite(change);
            if let Some((elapsed, bytes)) = session.capture(&screen) {
                full.push(elapsed);
                full_bytes.push(bytes as i64);
            }
        }
        let last_change = session.outputs.len() - 1;
        session.settle();
        let stats = session.encoder.stats();
        let quality = still_quality(&session.outputs, last_change, &screen, settings.codec);
        Measurement {
            typing,
            typing_bytes,
            full,
            full_bytes,
            idr_bytes,
            idr_us,
            first_psnr: quality.0,
            settled_psnr: quality.1,
            settled_gradient_psnr: quality.2,
            settled_mean_error: quality.3,
            stats,
            drops: session.drops,
        }
    }

    /// Decodes every output in order; returns text PSNR of the last full change's own frame and of the settled
    /// frame, the settled gradient PSNR and the settled mean luma error.
    fn still_quality(
        outputs: &[Frame],
        last_change: usize,
        screen: &Screen,
        codec: Codec,
    ) -> (f64, f64, f64, f64) {
        let decoder = Decoder::new(DECODE_420V, codec);
        let reference = screen.reference_luma();
        let text = 0..screen.text_bottom();
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for (index, frame) in outputs.iter().enumerate() {
            let picture = decoder.decode(frame);
            if index == last_change {
                first = picture.clone();
            }
            last = picture;
        }
        let first_psnr = luma_psnr(&first, &reference, screen.width, text.clone()).0;
        let (settled, mean_error) = luma_psnr(&last, &reference, screen.width, text);
        let gradient = luma_psnr(
            &last,
            &reference,
            screen.width,
            screen.text_bottom()..screen.height,
        )
        .0;
        (first_psnr, settled, gradient, mean_error)
    }

    /// The largest per-channel difference of each patch's centre in the last of `outputs`, decoded in order.
    fn patch_errors(outputs: &[Frame], size: (u32, u32), codec: Codec) -> Vec<i32> {
        let decoder = Decoder::new(DECODE_BGRA, codec);
        let mut picture = Vec::new();
        for frame in outputs {
            picture = decoder.decode(frame);
        }
        let (width, y) = (size.0 as usize, size.1 as usize / 2);
        PATCHES
            .iter()
            .enumerate()
            .map(|(index, rgb)| {
                let x = (2 * index + 1) * width / 12;
                let at = (y * width + x) * 4;
                let decoded = [picture[at + 2], picture[at + 1], picture[at]];
                (0..3)
                    .map(|c| (i32::from(decoded[c]) - i32::from(rgb[c])).abs())
                    .max()
                    .unwrap_or(0)
            })
            .collect()
    }

    /// The colour patches as the start key frame, after the §8.3 refresh schedule.
    fn colour_patches(size: (u32, u32), settings: EncoderSettings, nv12: bool) -> Vec<i32> {
        let mut session = Session::new(settings, nv12);
        let screen = Screen::patches(size.0, size.1);
        let buffer = session.pool.capture(&screen);
        let started = now_us();
        // SAFETY: the pool keeps the buffer alive during the call.
        unsafe { session.encoder.submit(buffer, started) };
        session.encoder.set_running(true);
        session.await_output(started).expect("the start IDR");
        session.settle();
        patch_errors(&session.outputs, size, settings.codec)
    }

    fn rc_name(low_latency_rc: bool) -> &'static str {
        if low_latency_rc {
            "low_latency"
        } else {
            "default"
        }
    }

    fn input_name(nv12: bool) -> &'static str {
        if nv12 {
            "nv12"
        } else {
            "bgra"
        }
    }

    fn report(
        size: (u32, u32),
        settings: EncoderSettings,
        nv12: bool,
        m: &Measurement,
        patches: &[i32],
    ) {
        println!(
            "{{\"direct_encoder_probe\":\"measure\",\"codec\":\"{}\",\"width\":{},\"height\":{},\"rate_control\":\"{}\",\
             \"bitrate_bps\":{},\"expected_fps\":{},\"max_qp\":{},\"input\":\"{}\",\
             \"typing_submit_to_output_us\":{},\"typing_bytes\":{},\
             \"full_change_submit_to_output_us\":{},\"full_change_bytes\":{},\
             \"idr_bytes\":{},\"idr_submit_to_output_us\":{},\
             \"encode_us\":{{\"p50\":{},\"p90\":{},\"max\":{}}},\"drops\":{},\"sessions\":{},\"companion\":{},\"cavlc\":{},\
             \"text_psnr_db_after_change\":{:.2},\"text_psnr_db_settled\":{:.2},\
             \"gradient_psnr_db_settled\":{:.2},\"settled_mean_luma_error\":{:.3},\
             \"colour_patch_max_error\":{:?}}}",
            codec_name(settings.codec),
            size.0,
            size.1,
            rc_name(settings.low_latency_rc),
            settings.bitrate_bps,
            settings.expected_fps,
            settings.max_qp,
            input_name(nv12),
            m.typing.json(),
            m.typing_bytes.json(),
            m.full.json(),
            m.full_bytes.json(),
            m.idr_bytes,
            m.idr_us,
            m.stats.encode_p50_us,
            m.stats.encode_p90_us,
            m.stats.encode_max_us,
            m.drops,
            m.stats.sessions,
            m.stats.companion,
            m.stats.cavlc,
            m.first_psnr,
            m.settled_psnr,
            m.settled_gradient_psnr,
            m.settled_mean_error,
            patches
        );
    }

    fn parse_size(text: &str) -> (u32, u32) {
        let (width, height) = text.split_once('x').expect("WxH");
        let size = (
            width.parse().expect("width"),
            height.parse().expect("height"),
        );
        assert!(
            size.0 >= 640 && size.1 >= 400 && size.0 % 2 == 0 && size.1 % 2 == 0,
            "size {text}"
        );
        size
    }

    fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|at| args.get(at + 1))
            .map(String::as_str)
    }

    /// `--input bgra|nv12`: whether the encoder is handed 420v buffers. BGRA when absent.
    fn nv12_option(args: &[String]) -> bool {
        match option(args, "--input") {
            None | Some("bgra") => false,
            Some("nv12") => true,
            Some(other) => panic!("--input {other}: bgra or nv12"),
        }
    }

    /// `--codec h264|hevc`: the encoder's codec. H.264 when absent.
    fn codec_option(args: &[String]) -> Codec {
        match option(args, "--codec") {
            None | Some("h264") => Codec::H264,
            Some("hevc") => Codec::Hevc,
            Some(other) => panic!("--codec {other}: h264 or hevc"),
        }
    }

    /// `--companion on|off` and `--cavlc on|off`: whether the encoder is asked for the companion session and for
    /// CAVLC. Off when absent.
    fn switch_option(args: &[String], name: &str) -> bool {
        match option(args, name) {
            None | Some("off") => false,
            Some("on") => true,
            Some(other) => panic!("{name} {other}: on or off"),
        }
    }

    fn run_measure(args: &[String]) {
        let sizes: Vec<(u32, u32)> = option(args, "--sizes")
            .unwrap_or("1280x828,1920x1240,2560x1654,3456x2234")
            .split(',')
            .map(parse_size)
            .collect();
        let modes: Vec<bool> = option(args, "--rc")
            .unwrap_or("ll,default")
            .split(',')
            .map(|mode| mode == "ll")
            .collect();
        let qps: Vec<u8> = option(args, "--qp")
            .unwrap_or("36,44")
            .split(',')
            .map(|qp| qp.parse().expect("max_qp"))
            .collect();
        let bitrate_bps =
            option(args, "--bitrate").map_or(BITRATE_START, |bps| bps.parse().expect("bitrate"));
        let companion = switch_option(args, "--companion");
        let cavlc = switch_option(args, "--cavlc");
        let nv12 = nv12_option(args);
        let codec = codec_option(args);
        for &size in &sizes {
            for &low_latency_rc in &modes {
                for &max_qp in &qps {
                    let settings = EncoderSettings {
                        bitrate_bps,
                        expected_fps: EXPECTED_FPS,
                        max_qp,
                        low_latency_rc,
                        companion,
                        cavlc,
                        codec,
                    };
                    let measurement = measure(size, settings, nv12);
                    let patches = colour_patches(size, settings, nv12);
                    report(size, settings, nv12, &measurement, &patches);
                }
            }
        }
    }

    /// The latency bench's text pattern is laid out on the build Mac's display, 1728 points wide; the baseline's
    /// viewport capture of 1188x768 shows it at 0.6875 pixels per point.
    const DISPLAY_POINTS_WIDTH: f64 = 1728.0;
    /// The responder's RDXTextSeed.
    const CODE_PAGE_SEED: u32 = 0x5244_5831;
    const FLIPS: u32 = 8;
    /// Between flips, like the latency bench's trial gap after a trial resolves; the refresh schedule runs meanwhile.
    const FLIP_SETTLE: Duration = Duration::from_millis(900);
    /// Refresh ticks reported after each flip: +100, +300, +500, +700 and +900 ms.
    const REPORTED_TICKS: usize = 5;
    const PAGE: usize = 0;
    const INVERSE: usize = 1;
    const PATCHES_SCREEN: usize = 2;

    /// The QP of an access unit's first slice (26 + pic_init_qp_minus26 + slice_qp_delta), parsed from the
    /// parameter sets VideoToolbox writes: High profile, frame coding, no scaling matrices or weighted prediction.
    #[derive(Default)]
    struct SliceQp {
        log2_max_frame_num: u32,
        poc_type: u32,
        log2_max_poc_lsb: u32,
        delta_poc_always_zero: bool,
        frame_mbs_only: bool,
        cabac: bool,
        bottom_field_poc: bool,
        weighted_pred: bool,
        pic_init_qp: i32,
    }

    struct Bits {
        bytes: Vec<u8>,
        at: usize,
    }

    impl Bits {
        /// The RBSP of one NAL unit payload, without emulation prevention bytes.
        fn new(payload: &[u8]) -> Self {
            let mut bytes = Vec::with_capacity(payload.len());
            let mut zeros = 0;
            for &byte in payload {
                if zeros >= 2 && byte == 3 {
                    zeros = 0;
                    continue;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                bytes.push(byte);
            }
            Self { bytes, at: 0 }
        }

        fn bit(&mut self) -> u32 {
            let byte = self.bytes.get(self.at / 8).copied().unwrap_or(0);
            self.at += 1;
            u32::from(byte >> (7 - (self.at - 1) % 8) & 1)
        }

        fn bits(&mut self, count: u32) -> u32 {
            (0..count).fold(0, |value, _| value << 1 | self.bit())
        }

        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while self.bit() == 0 && zeros < 32 {
                zeros += 1;
            }
            (1u32 << zeros) - 1 + self.bits(zeros)
        }

        fn se(&mut self) -> i32 {
            let value = self.ue() as i32;
            if value % 2 == 1 {
                (value + 1) / 2
            } else {
                -value / 2
            }
        }
    }

    impl SliceQp {
        fn sps(&mut self, bits: &mut Bits) {
            let profile = bits.bits(8);
            bits.bits(16);
            bits.ue();
            if [100, 110, 122, 244, 44, 83, 86, 118, 128].contains(&profile) {
                if bits.ue() == 3 {
                    bits.bit();
                }
                bits.ue();
                bits.ue();
                bits.bit();
                assert_eq!(bits.bit(), 0, "no scaling matrices");
            }
            self.log2_max_frame_num = bits.ue() + 4;
            self.poc_type = bits.ue();
            if self.poc_type == 0 {
                self.log2_max_poc_lsb = bits.ue() + 4;
            } else if self.poc_type == 1 {
                self.delta_poc_always_zero = bits.bit() == 1;
                bits.se();
                bits.se();
                for _ in 0..bits.ue() {
                    bits.se();
                }
            }
            bits.ue();
            bits.bit();
            bits.ue();
            bits.ue();
            self.frame_mbs_only = bits.bit() == 1;
        }

        fn pps(&mut self, bits: &mut Bits) {
            bits.ue();
            bits.ue();
            self.cabac = bits.bit() == 1;
            self.bottom_field_poc = bits.bit() == 1;
            assert_eq!(bits.ue(), 0, "one slice group");
            bits.ue();
            bits.ue();
            self.weighted_pred = bits.bit() == 1;
            bits.bits(2);
            self.pic_init_qp = 26 + bits.se();
        }

        fn slice(&self, bits: &mut Bits, nal_type: u8, nal_ref_idc: u8) -> i32 {
            assert!(self.frame_mbs_only, "frame coding");
            bits.ue();
            let slice_type = bits.ue() % 5;
            let predicted = slice_type == 0 || slice_type == 3;
            bits.ue();
            bits.bits(self.log2_max_frame_num);
            if nal_type == 5 {
                bits.ue();
            }
            if self.poc_type == 0 {
                bits.bits(self.log2_max_poc_lsb);
                if self.bottom_field_poc {
                    bits.se();
                }
            } else if self.poc_type == 1 && !self.delta_poc_always_zero {
                bits.se();
                if self.bottom_field_poc {
                    bits.se();
                }
            }
            assert!(slice_type != 1, "no B slices");
            if predicted {
                if bits.bit() == 1 {
                    bits.ue();
                }
                if bits.bit() == 1 {
                    while bits.ue() != 3 {
                        bits.ue();
                    }
                }
                assert!(!self.weighted_pred, "no weighted prediction");
            }
            if nal_ref_idc != 0 {
                Self::ref_pic_marking(bits, nal_type == 5);
            }
            if self.cabac && slice_type != 2 && slice_type != 4 {
                bits.ue();
            }
            self.pic_init_qp + bits.se()
        }

        fn ref_pic_marking(bits: &mut Bits, idr: bool) {
            if idr {
                bits.bits(2);
                return;
            }
            if bits.bit() == 1 {
                loop {
                    match bits.ue() {
                        0 => break,
                        3 => {
                            bits.ue();
                            bits.ue();
                        }
                        5 => {}
                        _ => {
                            bits.ue();
                        }
                    }
                }
            }
        }

        /// The first slice's QP of an Annex-B access unit; parameter sets update the parser as they pass.
        fn access_unit(&mut self, data: &[u8]) -> Option<i32> {
            let starts: Vec<usize> = (0..data.len().saturating_sub(3))
                .filter(|&at| data[at..at + 3] == [0, 0, 1])
                .map(|at| at + 3)
                .collect();
            for (index, &start) in starts.iter().enumerate() {
                let end = starts.get(index + 1).map_or(data.len(), |next| next - 3);
                let header = data[start];
                let mut bits = Bits::new(&data[start + 1..end]);
                match header & 0x1f {
                    7 => self.sps(&mut bits),
                    8 => self.pps(&mut bits),
                    nal_type @ (1 | 5) => {
                        return Some(self.slice(&mut bits, nal_type, header >> 5 & 3))
                    }
                    _ => {}
                }
            }
            None
        }
    }

    /// A session that remembers which source picture each output shows, for PSNR after decoding in order.
    struct FlipRun {
        session: Session,
        codec: Codec,
        shown: Vec<usize>,
        screens: [Screen; 3],
    }

    /// One flip: its output, submit-to-output time and size, and the (output, size) of each refresh after it.
    struct Flip {
        index: usize,
        submit_to_output_us: i64,
        bytes: usize,
        refreshes: Vec<(usize, usize)>,
    }

    impl FlipRun {
        fn record(&mut self, screen: usize) {
            let outputs = self.session.outputs.len();
            self.shown.resize(outputs, screen);
        }

        /// A new capture of `screen` after idle, then §8.3's schedule for `settle`.
        fn flip(&mut self, screen: usize, settle: Duration) -> Option<Flip> {
            let picture = self.screens[screen].clone();
            let result = self.session.capture(&picture);
            self.record(screen);
            let (submit_to_output_us, bytes) = result?;
            let index = self.session.outputs.len() - 1;
            let refreshes = self.refreshes(screen, settle);
            Some(Flip {
                index,
                submit_to_output_us,
                bytes,
                refreshes,
            })
        }

        fn refreshes(&mut self, screen: usize, until: Duration) -> Vec<(usize, usize)> {
            let last_capture = Instant::now();
            let mut next = last_capture + REFRESH_FIRST;
            let mut produced = Vec::new();
            while next <= last_capture + until {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                if let Some((_, bytes)) = self.session.refresh() {
                    produced.push((self.session.outputs.len() - 1, bytes));
                }
                next += REFRESH_EVERY;
            }
            self.record(screen);
            produced
        }

        /// The first slice's QP of every output; -1 for each HEVC output, which this parser does not read.
        fn slice_qps(&self) -> Vec<i32> {
            if self.codec == Codec::Hevc {
                return vec![-1; self.session.outputs.len()];
            }
            let mut parser = SliceQp::default();
            self.session
                .outputs
                .iter()
                .map(|frame| parser.access_unit(&frame.data).unwrap_or(-1))
                .collect()
        }

        /// Luma PSNR of every output against the picture it shows, decoding in order.
        fn psnr(&self) -> Vec<f64> {
            let decoder = Decoder::new(DECODE_420V, self.codec);
            let references: Vec<Vec<u8>> =
                self.screens.iter().map(Screen::reference_luma).collect();
            self.session
                .outputs
                .iter()
                .zip(&self.shown)
                .map(|(frame, &screen)| {
                    let picture = decoder.decode(frame);
                    let rows = 0..self.screens[screen].height;
                    luma_psnr(&picture, &references[screen], frame.width, rows).0
                })
                .collect()
        }
    }

    struct FlipMeasurement {
        codec: Codec,
        size: (u32, u32),
        bitrate_bps: u32,
        nv12: bool,
        flips: Vec<Flip>,
        /// The output after the last flip's whole refresh schedule.
        settled: usize,
        patches_change_bytes: usize,
        patches: Vec<i32>,
        psnr: Vec<f64>,
        slice_qp: Vec<i32>,
        key_frames: usize,
        drops: u32,
        stats: EncoderStats,
    }

    /// The latency bench's text trial: the code page and its inverse swapped after idle, with §8.3's refreshes in
    /// between and the whole schedule after the last flip, then the colour patches as a change after idle.
    fn flip_measure(
        size: (u32, u32),
        bitrate_bps: u32,
        companion: bool,
        cavlc: bool,
        nv12: bool,
        codec: Codec,
    ) -> FlipMeasurement {
        let page = Screen::code_page(size.0, size.1);
        let mut run = FlipRun {
            session: Session::new(
                EncoderSettings {
                    bitrate_bps,
                    expected_fps: EXPECTED_FPS,
                    max_qp: 36,
                    low_latency_rc: true,
                    companion,
                    cavlc,
                    codec,
                },
                nv12,
            ),
            codec,
            shown: Vec::new(),
            screens: [
                page.clone(),
                page.inverted(),
                Screen::patches(size.0, size.1),
            ],
        };
        let buffer = run.session.pool.capture(&run.screens[PAGE]);
        let started = now_us();
        // SAFETY: the pool keeps the buffer alive during the call.
        unsafe { run.session.encoder.submit(buffer, started) };
        run.session.encoder.set_running(true);
        run.session.await_output(started).expect("the start IDR");
        run.record(PAGE);
        run.refreshes(PAGE, FLIP_SETTLE);
        let flips: Vec<Flip> = (0..FLIPS)
            .filter_map(|flip| {
                let screen = if flip % 2 == 0 { INVERSE } else { PAGE };
                let settle = if flip + 1 == FLIPS {
                    REFRESH_UNTIL
                } else {
                    FLIP_SETTLE
                };
                run.flip(screen, settle)
            })
            .collect();
        let settled = run.session.outputs.len() - 1;
        let patches_change_bytes = run
            .flip(PATCHES_SCREEN, REFRESH_UNTIL)
            .map_or(0, |flip| flip.bytes);
        FlipMeasurement {
            codec,
            size,
            bitrate_bps,
            nv12,
            settled,
            patches_change_bytes,
            patches: patch_errors(&run.session.outputs, size, codec),
            psnr: run.psnr(),
            slice_qp: run.slice_qps(),
            key_frames: run.session.outputs.iter().filter(|frame| frame.key).count(),
            drops: run.session.drops,
            stats: run.session.encoder.stats(),
            flips,
        }
    }

    fn json_list<T: std::fmt::Display>(values: impl IntoIterator<Item = T>) -> String {
        let items: Vec<String> = values.into_iter().map(|value| value.to_string()).collect();
        format!("[{}]", items.join(","))
    }

    impl FlipMeasurement {
        /// Per refresh tick after a flip, the value of each flip's refresh at that tick.
        fn ticks<T: Copy + std::fmt::Display>(
            &self,
            values: &[T],
            format: fn(T) -> String,
        ) -> String {
            json_list((0..REPORTED_TICKS).map(|tick| {
                json_list(
                    self.flips.iter().filter_map(|flip| {
                        flip.refreshes.get(tick).map(|&(at, _)| format(values[at]))
                    }),
                )
            }))
        }

        fn json(&self) -> String {
            let each = |value: fn(&Flip) -> String| json_list(self.flips.iter().map(value));
            let db = |value: f64| format!("{value:.2}");
            let mut bytes = Samples::default();
            let mut elapsed = Samples::default();
            for flip in &self.flips {
                bytes.push(flip.bytes as i64);
                elapsed.push(flip.submit_to_output_us);
            }
            format!(
                "{{\"direct_encoder_probe\":\"flip\",\"codec\":\"{}\",\"width\":{},\"height\":{},\"rate_control\":\"low_latency\",\
                 \"bitrate_bps\":{},\"max_qp\":36,\"input\":\"{}\",\"change_bytes\":{},\"change_bytes_each\":{},\
                 \"change_submit_to_output_us\":{},\"change_submit_to_output_us_each\":{},\
                 \"change_psnr_db\":{},\"change_slice_qp\":{},\"first_refresh_bytes\":{},\
                 \"refresh_tick_psnr_db\":{},\"refresh_tick_slice_qp\":{},\"settled_psnr_db\":{:.2},\
                 \"patches_change_bytes\":{},\"colour_patch_max_error\":{},\"key_frames\":{},\"drops\":{},\
                 \"encode_us\":{{\"p50\":{},\"p90\":{},\"max\":{}}},\"sessions\":{},\"companion\":{},\"cavlc\":{}}}",
                codec_name(self.codec),
                self.size.0,
                self.size.1,
                self.bitrate_bps,
                input_name(self.nv12),
                bytes.json(),
                each(|flip| flip.bytes.to_string()),
                elapsed.json(),
                each(|flip| flip.submit_to_output_us.to_string()),
                json_list(self.flips.iter().map(|flip| db(self.psnr[flip.index]))),
                json_list(self.flips.iter().map(|flip| self.slice_qp[flip.index])),
                each(|flip| flip.refreshes.first().map_or(0, |&(_, bytes)| bytes).to_string()),
                self.ticks(&self.psnr, db),
                self.ticks(&self.slice_qp, |qp| qp.to_string()),
                self.psnr[self.settled],
                self.patches_change_bytes,
                json_list(&self.patches),
                self.key_frames,
                self.drops,
                self.stats.encode_p50_us,
                self.stats.encode_p90_us,
                self.stats.encode_max_us,
                self.stats.sessions,
                self.stats.companion,
                self.stats.cavlc,
            )
        }
    }

    fn run_flip(args: &[String]) {
        let sizes: Vec<(u32, u32)> = option(args, "--sizes")
            .unwrap_or("1188x768,1920x1240")
            .split(',')
            .map(parse_size)
            .collect();
        let bitrates: Vec<u32> = option(args, "--bitrates")
            .unwrap_or("25000000")
            .split(',')
            .map(|bps| bps.parse().expect("bitrate"))
            .collect();
        let rounds: u32 =
            option(args, "--rounds").map_or(1, |rounds| rounds.parse().expect("rounds"));
        let companion = switch_option(args, "--companion");
        let cavlc = switch_option(args, "--cavlc");
        let nv12 = nv12_option(args);
        let codec = codec_option(args);
        for _ in 0..rounds {
            for &size in &sizes {
                for &bitrate_bps in &bitrates {
                    println!(
                        "{}",
                        flip_measure(size, bitrate_bps, companion, cavlc, nv12, codec).json()
                    );
                }
            }
        }
    }

    /// `GuestVideo`'s `MAX_EXPECTED_FPS` and `MAX_QP` (guest_video.rs), which are private to the host.
    const GUEST_MAX_EXPECTED_FPS: u32 = 60;
    const GUEST_MAX_QP: u8 = 44;
    /// The responder's `--band 580,0,1000,1000`: the band starts at 58 % of the width and fills the rest.
    const BAND_LEFT_PER_MILLE: u32 = 580;
    /// The responder's RDXBandSeed and RDXBandPeriodSeconds: one band height of scroll every period.
    const BAND_SEED: u32 = 0x4241_4e44;
    const BAND_PERIOD_SECONDS: f64 = 4.0;
    /// How often a wait looks for a picture rate control dropped, as `guest_video.rs`'s `DROP_POLL`.
    const DROP_POLL: Duration = Duration::from_millis(1);

    /// The code page behind a text band that scrolls up one band height every [`BAND_PERIOD_SECONDS`].
    struct ScrollSource {
        page: Screen,
        /// The band's text tile, as tall as the picture.
        tile: Screen,
        left: u32,
    }

    impl ScrollSource {
        fn new(size: (u32, u32)) -> Self {
            let left = size.0 * BAND_LEFT_PER_MILLE / 1000;
            Self {
                page: Screen::code_page(size.0, size.1),
                tile: Screen::rendered(
                    size.0 - left,
                    size.1,
                    f64::from(size.0) / DISPLAY_POINTS_WIDTH,
                    BAND_SEED,
                ),
                left,
            }
        }

        /// Frame `n` of a run at `fps`: the band's rows at the scroll offset, interpolated vertically between the
        /// two tile rows the fractional offset lies between, as a scaled capture would land text between pixels.
        /// Rewrites the whole band, so `into` (a copy of the page at first) may hold any earlier frame.
        fn render(&self, n: u32, fps: u32, into: &mut Screen) {
            let height = self.tile.height as usize;
            let offset = (f64::from(n) * height as f64 / (BAND_PERIOD_SECONDS * f64::from(fps)))
                % height as f64;
            let whole = offset.floor() as usize;
            let lower_weight = ((offset - whole as f64) * 256.0).round() as u32;
            let band_bytes = self.tile.width as usize * 4;
            let row_bytes = into.width as usize * 4;
            for y in 0..height {
                let row = |tile_row: usize| {
                    &self.tile.pixels[tile_row % height * band_bytes..][..band_bytes]
                };
                let (upper, lower) = (row(y + whole), row(y + whole + 1));
                let out = &mut into.pixels[y * row_bytes + self.left as usize * 4..][..band_bytes];
                for ((out, upper), lower) in out.iter_mut().zip(upper).zip(lower) {
                    *out = ((u32::from(*upper) * (256 - lower_weight)
                        + u32::from(*lower) * lower_weight
                        + 128)
                        / 256) as u8;
                }
            }
        }
    }

    /// What one scheduled submission did.
    struct Step {
        late: bool,
        /// The output's size, or None when rate control dropped the picture.
        bytes: Option<usize>,
    }

    impl Session {
        /// Submits a capture at `due` (at once when that has passed) and waits for its output or for rate control
        /// to drop it. A drop has no output to wake the wait, so, as `GuestVideo::poll` does, the wait looks at the
        /// encoder's `dropped` count every [`DROP_POLL`] and takes a count that moved since the submit as this
        /// picture's drop. It then releases the newest buffer, as the guest does after every picture.
        fn capture_at(&mut self, screen: &Screen, due: Instant) -> Step {
            let buffer = self.pool.capture(screen);
            let late = Instant::now() > due;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let dropped = self.encoder.stats().dropped;
            let submitted = now_us();
            // SAFETY: the pool keeps the buffer alive during the call.
            unsafe { self.encoder.submit(buffer, submitted) };
            let deadline = Instant::now() + OUTPUT_WAIT;
            loop {
                match self.frames.recv_timeout(DROP_POLL) {
                    Ok(mut frame) => {
                        frame.requested_us = submitted;
                        let bytes = frame.data.len();
                        self.outputs.push(frame);
                        self.encoder.drop_newest();
                        return Step {
                            late,
                            bytes: Some(bytes),
                        };
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if self.encoder.stats().dropped != dropped {
                            self.encoder.drop_newest();
                            self.drops += 1;
                            return Step { late, bytes: None };
                        }
                        assert!(
                            Instant::now() < deadline,
                            "neither an output nor a drop within {OUTPUT_WAIT:?}"
                        );
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the encoder is gone"),
                }
            }
        }
    }

    /// `{"mean":..,"p10":..,"min":..}` of dB values.
    fn db_json(values: &[f64]) -> String {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
        let p10 = sorted[(sorted.len() * 10).div_ceil(100).max(1) - 1];
        format!(
            "{{\"mean\":{mean:.2},\"p10\":{p10:.2},\"min\":{:.2}}}",
            sorted[0]
        )
    }

    struct ScrollMeasurement {
        settings: EncoderSettings,
        size: (u32, u32),
        fps: u32,
        seconds: f64,
        /// The wall time the measured schedule took.
        elapsed: f64,
        submitted: u32,
        drops: u32,
        late: u32,
        key_frames: usize,
        frame_bytes: Samples,
        total_bytes: usize,
        psnr: Vec<f64>,
        band_psnr: Vec<f64>,
        stats: EncoderStats,
        /// The `"dump_ref"` and `"dump_dis"` JSON members of a run that wrote `--dump` files.
        dump: Option<String>,
    }

    /// One scroll run: what to encode, and where `--dump` puts its reference and decoded pictures.
    struct ScrollPlan {
        size: (u32, u32),
        bitrate_bps: u32,
        fps: u32,
        seconds: f64,
        warmup: f64,
        companion: bool,
        codec: Codec,
        dump: Option<DumpPaths>,
    }

    struct DumpPaths {
        reference: PathBuf,
        decoded: PathBuf,
    }

    /// A Y4M file of luma pictures (VMAF reads luma only, so both chroma planes are mid-grey), written frame by
    /// frame.
    struct Y4m {
        out: std::io::BufWriter<std::fs::File>,
        luma: usize,
        chroma: Vec<u8>,
    }

    impl Y4m {
        fn create(path: &Path, size: (u32, u32), fps: u32) -> Self {
            use std::io::Write;
            let mut out = std::io::BufWriter::new(std::fs::File::create(path).expect("dump file"));
            writeln!(
                out,
                "YUV4MPEG2 W{} H{} F{fps}:1 Ip A1:1 C420jpeg",
                size.0, size.1
            )
            .expect("dump header");
            Self {
                out,
                luma: size.0 as usize * size.1 as usize,
                chroma: vec![128; size.0 as usize / 2 * (size.1 as usize / 2) * 2],
            }
        }

        /// Appends one frame from the first plane of `picture`.
        fn frame(&mut self, picture: &[u8]) {
            use std::io::Write;
            self.out.write_all(b"FRAME\n").expect("dump frame");
            self.out
                .write_all(&picture[..self.luma])
                .expect("dump luma");
            self.out.write_all(&self.chroma).expect("dump chroma");
        }

        fn finish(mut self) {
            use std::io::Write;
            self.out.flush().expect("dump flush");
        }
    }

    /// Warm-up frames that are encoded and decoded but not measured, then `seconds` of measured scrolling, each
    /// frame submitted when due; then every output decoded in order and compared with the frame it encoded.
    fn scroll_measure(plan: &ScrollPlan) -> ScrollMeasurement {
        let ScrollPlan {
            size,
            bitrate_bps,
            fps,
            seconds,
            warmup,
            companion,
            codec,
            ..
        } = *plan;
        let settings = EncoderSettings {
            bitrate_bps,
            expected_fps: fps.min(GUEST_MAX_EXPECTED_FPS),
            max_qp: GUEST_MAX_QP,
            low_latency_rc: true,
            companion,
            cavlc: false,
            codec,
        };
        let source = ScrollSource::new(size);
        let mut screen = source.page.clone();
        source.render(0, fps, &mut screen);
        let mut session = Session::new(settings, false);
        let buffer = session.pool.capture(&screen);
        let started = now_us();
        // SAFETY: the pool keeps the buffer alive during the call.
        unsafe { session.encoder.submit(buffer, started) };
        session.encoder.set_running(true);
        session.await_output(started).expect("the start IDR");
        session.encoder.drop_newest();
        // The frame index each output encoded.
        let mut shown = vec![0u32];
        let warmup_frames = (warmup * f64::from(fps)).round() as u32;
        let measured_frames = (seconds * f64::from(fps)).round() as u32;
        let mut measured_from = 0;
        let mut drops_before = 0;
        let (mut late, mut total_bytes) = (0, 0);
        let mut frame_bytes = Samples::default();
        let origin = Instant::now();
        let at = |n: u32| origin + Duration::from_secs_f64(f64::from(n) / f64::from(fps));
        for n in 1..=warmup_frames + measured_frames {
            if n == warmup_frames + 1 {
                measured_from = session.outputs.len();
                drops_before = session.drops;
            }
            source.render(n, fps, &mut screen);
            let step = session.capture_at(&screen, at(n));
            if step.bytes.is_some() {
                shown.push(n);
            }
            if n > warmup_frames {
                late += u32::from(step.late);
                if let Some(bytes) = step.bytes {
                    frame_bytes.push(bytes as i64);
                    total_bytes += bytes;
                }
            }
        }
        let elapsed = (Instant::now() - at(warmup_frames)).as_secs_f64();
        let stats = session.encoder.stats();
        let decoder = Decoder::new(DECODE_420V, codec);
        let (mut psnr, mut band_psnr) = (Vec::new(), Vec::new());
        let mut dump = plan.dump.as_ref().map(|paths| {
            (
                Y4m::create(&paths.reference, size, fps),
                Y4m::create(&paths.decoded, size, fps),
            )
        });
        for (index, frame) in session.outputs.iter().enumerate() {
            let picture = decoder.decode(frame);
            if index < measured_from {
                continue;
            }
            source.render(shown[index], fps, &mut screen);
            let reference = screen.reference_luma();
            let rows = 0..size.1;
            psnr.push(luma_psnr(&picture, &reference, size.0, rows.clone()).0);
            band_psnr.push(luma_psnr_in(&picture, &reference, size.0, rows, source.left..size.0).0);
            if let Some((reference_file, decoded_file)) = &mut dump {
                reference_file.frame(&reference);
                decoded_file.frame(&picture);
            }
        }
        if let Some((reference_file, decoded_file)) = dump {
            reference_file.finish();
            decoded_file.finish();
        }
        ScrollMeasurement {
            dump: plan.dump.as_ref().map(|paths| {
                format!(
                    ",\"dump_ref\":{:?},\"dump_dis\":{:?}",
                    paths.reference.display().to_string(),
                    paths.decoded.display().to_string()
                )
            }),
            settings,
            size,
            fps,
            seconds,
            elapsed,
            submitted: measured_frames,
            drops: session.drops - drops_before,
            late,
            key_frames: session.outputs[measured_from..]
                .iter()
                .filter(|frame| frame.key)
                .count(),
            frame_bytes,
            total_bytes,
            psnr,
            band_psnr,
            stats,
        }
    }

    impl ScrollMeasurement {
        fn json(&self) -> String {
            let outputs = self.psnr.len();
            let achieved_fps = outputs as f64 / self.elapsed;
            let produced_bps = self.total_bytes as f64 * 8.0 / self.elapsed;
            let pixels = f64::from(self.size.0) * f64::from(self.size.1);
            format!(
                "{{\"direct_encoder_probe\":\"scroll\",\"codec\":\"{}\",\"width\":{},\"height\":{},\"fps\":{},\
                 \"bitrate_bps\":{},\"expected_fps\":{},\"max_qp\":{},\"seconds\":{},\"elapsed_s\":{:.3},\
                 \"submitted\":{},\"outputs\":{outputs},\"drops\":{},\"late\":{},\"key_frames\":{},\
                 \"achieved_fps\":{achieved_fps:.2},\"produced_bps\":{produced_bps:.0},\
                 \"bits_per_pixel_frame\":{:.4},\"frame_bytes\":{},\"psnr_db\":{},\"band_psnr_db\":{},\
                 \"encode_us\":{{\"p50\":{},\"p90\":{}}},\"companion\":{}{}}}",
                codec_name(self.settings.codec),
                self.size.0,
                self.size.1,
                self.fps,
                self.settings.bitrate_bps,
                self.settings.expected_fps,
                self.settings.max_qp,
                self.seconds,
                self.elapsed,
                self.submitted,
                self.drops,
                self.late,
                self.key_frames,
                produced_bps / (pixels * achieved_fps),
                self.frame_bytes.json(),
                db_json(&self.psnr),
                db_json(&self.band_psnr),
                self.stats.encode_p50_us,
                self.stats.encode_p90_us,
                self.stats.companion,
                self.dump.as_deref().unwrap_or(""),
            )
        }
    }

    fn run_scroll(args: &[String]) {
        let sizes: Vec<(u32, u32)> = option(args, "--sizes")
            .unwrap_or("1554x1004")
            .split(',')
            .map(parse_size)
            .collect();
        let bitrates: Vec<u32> = option(args, "--bitrates")
            .unwrap_or("8000000,20000000,60000000")
            .split(',')
            .map(|bps| bps.parse().expect("bitrate"))
            .collect();
        let fps: u32 = option(args, "--fps").map_or(60, |fps| fps.parse().expect("fps"));
        let seconds: f64 =
            option(args, "--seconds").map_or(6.0, |seconds| seconds.parse().expect("seconds"));
        let warmup: f64 =
            option(args, "--warmup").map_or(1.0, |warmup| warmup.parse().expect("warmup"));
        let rounds: u32 =
            option(args, "--rounds").map_or(1, |rounds| rounds.parse().expect("rounds"));
        let companion = switch_option(args, "--companion");
        let codec = codec_option(args);
        assert!(
            fps > 0 && seconds > 0.0 && warmup >= 0.0,
            "fps, seconds and warmup"
        );
        let dump = option(args, "--dump").map(PathBuf::from);
        if let Some(dir) = &dump {
            std::fs::create_dir_all(dir).expect("dump directory");
        }
        for round in 1..=rounds {
            for &size in &sizes {
                for &bitrate_bps in &bitrates {
                    let stem = format!(
                        "{}-{}x{}-{fps}fps-{bitrate_bps}-r{round}",
                        codec_name(codec),
                        size.0,
                        size.1
                    );
                    let plan = ScrollPlan {
                        size,
                        bitrate_bps,
                        fps,
                        seconds,
                        warmup,
                        companion,
                        codec,
                        dump: dump.as_ref().map(|dir| DumpPaths {
                            reference: dir.join(format!("{stem}-ref.y4m")),
                            decoded: dir.join(format!("{stem}-dis.y4m")),
                        }),
                    };
                    println!("{}", scroll_measure(&plan).json());
                }
            }
        }
    }

    /// Typing, one full-screen text change and scrolling, with the §8.3 refreshes in between, as the host would
    /// encode them.
    fn text_motion_workload(session: &mut Session, screen: &mut Screen) {
        for key in 0..45 {
            std::thread::sleep(TYPING_INTERVAL);
            screen.type_glyph(key);
            session.capture(screen);
        }
        refresh_briefly(session);
        screen.rewrite(1);
        session.capture(screen);
        refresh_briefly(session);
        let start = Instant::now();
        for step in 0..90u32 {
            let due = start + Duration::from_micros(u64::from(step) * 16_667);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            screen.scroll(step);
            session.capture(screen);
        }
        refresh_briefly(session);
    }

    /// The first second of §8.3's refresh schedule.
    fn refresh_briefly(session: &mut Session) {
        let last_capture = Instant::now();
        let mut next = last_capture + REFRESH_FIRST;
        while next <= last_capture + Duration::from_secs(1) {
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            session.refresh();
            next += REFRESH_EVERY;
        }
    }

    fn run_frames(args: &[String]) {
        let out = PathBuf::from(option(args, "--out").expect("--out DIR"));
        let size = parse_size(option(args, "--size").expect("--size WxH"));
        let settings = EncoderSettings {
            bitrate_bps: BITRATE_START,
            expected_fps: EXPECTED_FPS,
            max_qp: 36,
            low_latency_rc: LOW_LATENCY_RC_DEFAULT,
            companion: false,
            cavlc: false,
            codec: Codec::H264,
        };
        let mut session = Session::new(settings, false);
        let mut screen = Screen::new(size.0, size.1);
        let buffer = session.pool.capture(&screen);
        let started = now_us();
        // SAFETY: the pool keeps the buffer alive during the call.
        unsafe { session.encoder.submit(buffer, started) };
        session.encoder.set_running(true);
        session.await_output(started).expect("the start IDR");
        text_motion_workload(&mut session, &mut screen);
        write_frames(&out, &session.outputs);
        let decoder = Decoder::new(DECODE_420V, Codec::H264);
        for frame in &session.outputs {
            decoder.decode(frame);
        }
        println!(
            "{{\"direct_encoder_probe\":\"frames\",\"out\":{:?},\"width\":{},\"height\":{},\"frames\":{},\
             \"key_frames\":{},\"bytes\":{},\"drops\":{},\"rate_control\":\"{}\",\"max_qp\":36,\"decoded\":true}}",
            out.display().to_string(),
            size.0,
            size.1,
            session.outputs.len(),
            session.outputs.iter().filter(|frame| frame.key).count(),
            session.outputs.iter().map(|frame| frame.data.len()).sum::<usize>(),
            session.drops,
            rc_name(settings.low_latency_rc)
        );
    }

    /// A §13.8 frame directory: manifest.json plus one Annex-B file per access unit.
    fn write_frames(out: &Path, frames: &[Frame]) {
        std::fs::create_dir_all(out).expect("frame directory");
        let first = frames.first().map_or(0, |frame| frame.requested_us);
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].requested_us < pair[1].requested_us),
            "replay times increase strictly"
        );
        let entries: Vec<serde_json::Value> = frames
            .iter()
            .enumerate()
            .map(|(index, frame)| {
                let file = format!("{:06}.h264", index + 1);
                std::fs::write(out.join(&file), &frame.data).expect("frame file");
                serde_json::json!({
                    "file": file,
                    "key": frame.key,
                    "capture_offset_us": frame.requested_us - first,
                    "width": frame.width,
                    "height": frame.height,
                })
            })
            .collect();
        let manifest = serde_json::json!({"schema_version": 1, "codec": "h264", "frames": entries});
        std::fs::write(
            out.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("json"),
        )
        .expect("manifest");
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        assert!(DirectEncoder::available(), "no hardware H.264 encoder");
        match args.first().map(String::as_str) {
            Some("measure") => run_measure(&args[1..]),
            Some("frames") => run_frames(&args[1..]),
            Some("flip") => run_flip(&args[1..]),
            Some("scroll") => run_scroll(&args[1..]),
            _ => {
                eprintln!("usage: direct_encoder_probe measure [--sizes WxH,...] [--rc ll,default] [--qp 36,44] [--bitrate BPS]");
                eprintln!("           [--companion on] [--cavlc on] [--input bgra|nv12] [--codec h264|hevc]");
                eprintln!("       direct_encoder_probe frames --out DIR --size WxH");
                eprintln!("       direct_encoder_probe flip [--sizes WxH,...] [--bitrates BPS,...] [--rounds N] [--companion on]");
                eprintln!("           [--cavlc on] [--input bgra|nv12] [--codec h264|hevc]");
                eprintln!("       direct_encoder_probe scroll [--sizes WxH,...] [--bitrates BPS,...] [--fps 60] [--seconds 6]");
                eprintln!(
                    "           [--warmup 1] [--codec h264|hevc] [--companion on] [--rounds N] [--dump DIR]"
                );
                std::process::exit(2);
            }
        }
    }
}

#[cfg(all(target_os = "macos", feature = "development-session"))]
fn main() {
    probe::main();
}

#[cfg(not(all(target_os = "macos", feature = "development-session")))]
fn main() {}
