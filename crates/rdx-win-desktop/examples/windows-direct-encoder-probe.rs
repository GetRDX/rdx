//! Direct media encoder probe (docs/direct.md §16.5, P8). Run it in the interactive desktop
//! session. It captures the primary display through the GPU texture path and encodes with the
//! Media Foundation hardware encoder at native size, then encodes synthetic still, typing and
//! full-screen workloads of the same size at max_qp 36 and 44, decoding every frame through
//! the Media Foundation decoder. It also times forced key frames at native size, with and
//! without a new QP cap. Prints one JSON object per line. `--idle-stopped` and
//! `--idle-running` only hold capture with the encoder attached, for a process-CPU reading.
//! `--output WxH` instead times the video processor's scaling (P5 of the Windows Direct host
//! design): full-screen scrolling frames from the native size scaled to WxH, against the same
//! frames made at WxH and against native size without scaling, and prints the submit-to-output
//! time the scaling adds. `--desktop-only` and `--key-frames-only` still stop earlier.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    probe::run();
}

#[cfg(windows)]
mod probe {
    use rdx_win_desktop::direct_encoder::{
        host_time_us, Admission, Backend, Codec, DirectEncoder, EncoderSettings, RateControl,
        DEFAULT_RATE_CONTROL,
    };
    use rdx_win_desktop::direct_support::{Decoder, Pattern, TestSource};
    use rdx_win_desktop::Capture;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const BITRATE: u32 = 25_000_000;
    const WAIT: Duration = Duration::from_secs(3);
    const FRAMES: u32 = 90;
    /// The largest side the encoder accepts for an output size.
    const MAX_SIZE: u32 = 8192;

    struct Encoded {
        data: Vec<u8>,
        key: bool,
        capture_us: i64,
        encoded_us: i64,
    }

    fn encoder(max_qp: u8, rate_control: RateControl) -> (Arc<DirectEncoder>, Receiver<Encoded>) {
        let (frames_in, frames) = mpsc::channel();
        let frames_in = Mutex::new(frames_in);
        let encoder = DirectEncoder::new(
            EncoderSettings {
                bitrate_bps: BITRATE,
                expected_fps: 60,
                max_qp,
                rate_control,
                codec: Codec::H264,
                backend: Backend::Hardware,
            },
            Box::new(move |output| {
                let _ = frames_in.lock().unwrap().send(Encoded {
                    data: output.data.to_vec(),
                    key: output.key,
                    capture_us: output.capture_us,
                    encoded_us: output.encoded_us,
                });
            }),
            Box::new(|status| eprintln!("encoder failure {status}")),
            Box::new(|| true),
        )
        .expect("hardware encoder");
        // The probe times the encoder, so the frame-rate cap's hold must not count in it.
        encoder.set_max_fps(0).expect("no frame-rate cap");
        (Arc::new(encoder), frames)
    }

    fn percentile(values: &mut [u64], fraction: f64) -> u64 {
        if values.is_empty() {
            return 0;
        }
        values.sort_unstable();
        values[((values.len() - 1) as f64 * fraction).round() as usize]
    }

    fn summary(mut values: Vec<u64>) -> String {
        let p50 = percentile(&mut values, 0.5);
        let p90 = percentile(&mut values, 0.9);
        let max = values.last().copied().unwrap_or(0);
        format!(
            "{{\"n\":{},\"p50\":{p50},\"p90\":{p90},\"max\":{max}}}",
            values.len()
        )
    }

    /// The real desktop through the texture path: capture presentation to encoded, and the
    /// encode time of re-encodes of the newest texture every 16 ms.
    fn desktop() -> (u32, u32) {
        let mut capture = Capture::start(30).expect("desktop capture");
        let geometry = capture.geometry();
        let (encoder, frames) = encoder(36, DEFAULT_RATE_CONTROL);
        let opened = Instant::now();
        encoder.set_running(true);
        let feed = capture.direct_feed();
        feed.attach_encoder(Some(Arc::clone(&encoder)));
        let first = frames.recv_timeout(WAIT).expect("the first key frame");
        let first_ms = opened.elapsed().as_secs_f64() * 1000.0;
        // Presentation to encoded for new captures, with the encoder otherwise idle.
        let mut capture_to_encoded = Vec::new();
        let mut sizes = Vec::new();
        let captures_until = Instant::now() + Duration::from_secs(3);
        while let Some(left) = captures_until.checked_duration_since(Instant::now()) {
            if let Ok(frame) = frames.recv_timeout(left) {
                sizes.push(frame.data.len() as u64);
                capture_to_encoded.push((frame.encoded_us - frame.capture_us).max(0) as u64);
            }
        }
        // Encode time of the newest texture at native size, re-encoded every 16 ms.
        let refreshes_until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < refreshes_until {
            std::thread::sleep(Duration::from_millis(16));
            encoder.refresh(false);
            while let Ok(frame) = frames.try_recv() {
                sizes.push(frame.data.len() as u64);
            }
        }
        let stats = encoder.stats();
        println!(
            "{{\"probe\":\"desktop\",\"width\":{},\"height\":{},\"first_key_bytes\":{},\"start_to_first_output_ms\":{first_ms:.1},\"encode_us\":{{\"p50\":{},\"p90\":{},\"max\":{}}},\"encoded\":{},\"frame_bytes\":{},\"new_capture_to_encoded_us\":{}}}",
            geometry.width,
            geometry.height,
            first.data.len(),
            stats.encode_p50_us,
            stats.encode_p90_us,
            stats.encode_max_us,
            stats.encoded,
            summary(sizes),
            summary(capture_to_encoded),
        );
        feed.attach_encoder(None);
        encoder.set_running(false);
        capture.stop().expect("capture stop");
        (geometry.width, geometry.height)
    }

    /// Encodes `FRAMES` textures of `size`, scaled to `output` when given, and prints one JSON
    /// line. Returns the submit-to-output times of the frames after the first, in microseconds.
    fn workload(
        name: &str,
        size: (u32, u32),
        output: Option<(u32, u32)>,
        max_qp: u8,
        rate_control: RateControl,
        pattern: impl Fn(u32) -> Pattern,
    ) -> Vec<u64> {
        let (encoder, frames) = encoder(max_qp, rate_control);
        let shown = output.unwrap_or(size);
        if let Some((width, height)) = output {
            encoder
                .set_output_size(width, height)
                .expect("the encoder refused the output size");
        }
        let mut source = TestSource::new(size.0, size.1).expect("texture source");
        let mut decoder = Decoder::new().expect("decoder");
        source.draw(Pattern::Text).unwrap();
        // SAFETY: the source's texture lives as long as the source.
        unsafe { encoder.submit_texture(source.texture(), host_time_us()) };
        encoder.set_running(true);
        let key = frames.recv_timeout(WAIT).expect("key frame");
        let mut decode_failures = u32::from(!matches!(
            decoder.decode(&key.data, 0),
            Some(decoded) if decoded.frames == 1 && (decoded.width, decoded.height) == (shown.0 & !1, shown.1 & !1)
        ));
        let mut sizes = Vec::new();
        let mut round_trip = Vec::new();
        let mut keys = u32::from(!key.key);
        for index in 1..=FRAMES {
            match pattern(index) {
                Pattern::Text => {
                    std::thread::sleep(Duration::from_millis(16));
                    encoder.refresh(false);
                }
                other => {
                    source.draw(other).unwrap();
                    let submitted = host_time_us();
                    // SAFETY: as above.
                    unsafe { encoder.submit_texture(source.texture(), submitted) };
                }
            }
            let frame = frames.recv_timeout(WAIT).expect("encoded frame");
            keys += u32::from(frame.key);
            if frame.capture_us != key.capture_us {
                round_trip.push((frame.encoded_us - frame.capture_us).max(0) as u64);
            }
            sizes.push(frame.data.len() as u64);
            let decoded = decoder.decode(&frame.data, i64::from(index) * 16_667);
            if !matches!(decoded, Some(decoded) if decoded.frames == 1) {
                decode_failures += 1;
            }
        }
        let stats = encoder.stats();
        let rate = match rate_control {
            RateControl::Cbr => "cbr",
            RateControl::LowDelayVbr => "low_delay_vbr",
        };
        println!(
            "{{\"probe\":\"{name}\",\"rate_control\":\"{rate}\",\"max_qp\":{max_qp},\"width\":{},\"height\":{},\"output_width\":{},\"output_height\":{},\"key_bytes\":{},\"frame_bytes\":{},\"submit_to_output_us\":{},\"encode_us\":{{\"p50\":{},\"p90\":{},\"max\":{}}},\"extra_key_frames\":{keys},\"decode_failures\":{decode_failures}}}",
            size.0,
            size.1,
            shown.0,
            shown.1,
            key.data.len(),
            summary(sizes),
            summary(round_trip.clone()),
            stats.encode_p50_us,
            stats.encode_p90_us,
            stats.encode_max_us,
        );
        round_trip
    }

    /// The `--output WxH` argument, if given.
    fn output_size() -> Option<(u32, u32)> {
        let arguments: Vec<String> = std::env::args().collect();
        let text = arguments.get(arguments.iter().position(|a| a == "--output")? + 1);
        let size = text
            .and_then(|text| text.split_once('x'))
            .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
            .filter(|&(width, height): &(u32, u32)| {
                (2..=MAX_SIZE).contains(&width) && (2..=MAX_SIZE).contains(&height)
            });
        Some(size.expect("--output takes WxH, each side 2 to 8192, for example 1920x1080"))
    }

    /// What the video processor's scaling adds to submit-to-output (P5). The same scrolling
    /// frames are encoded three ways, in order to keep the GPU's clocks and the encoder's work
    /// comparable: made at `output` (no scaling), scaled from native to `output`, and at native
    /// size, the first two twice each and alternating. `added_vs_same_size_us` is the cost of
    /// the scale alone, since both encode a picture of `output` size; `added_vs_native_us`
    /// compares with an unscaled encode at native size, whose picture is larger.
    fn scale_cost(native: (u32, u32), output: (u32, u32)) {
        assert_ne!(
            output, native,
            "--output equals the native size, so nothing is scaled; give a different size"
        );
        // Cross-multiplied, so no rounding. A different shape changes the pixels the encoder
        // sees as well as the scale, so the reading is not the cost of scaling alone.
        let aspect_differs =
            u64::from(native.0) * u64::from(output.1) != u64::from(native.1) * u64::from(output.0);
        if aspect_differs {
            eprintln!("warning: --output has a different aspect ratio from the native size");
        }
        let scroll = |index: u32| Pattern::Scroll(index * 3);
        let run =
            |name, size, output| workload(name, size, output, 36, DEFAULT_RATE_CONTROL, scroll);
        let mut same_size = run("scale_same_size", output, None);
        let mut scaled = run("scale_scaled", native, Some(output));
        same_size.extend(run("scale_same_size", output, None));
        scaled.extend(run("scale_scaled", native, Some(output)));
        let mut unscaled = run("scale_native", native, None);
        let (same_size, scaled, unscaled) = (
            percentile(&mut same_size, 0.5),
            percentile(&mut scaled, 0.5),
            percentile(&mut unscaled, 0.5),
        );
        println!(
            "{{\"probe\":\"scale_cost\",\"native\":\"{}x{}\",\"output\":\"{}x{}\",\"aspect_differs\":{aspect_differs},\"native_p50_us\":{unscaled},\"same_size_p50_us\":{same_size},\"scaled_p50_us\":{scaled},\"added_vs_same_size_us\":{},\"added_vs_native_us\":{}}}",
            native.0,
            native.1,
            output.0,
            output.1,
            scaled as i64 - same_size as i64,
            scaled as i64 - unscaled as i64,
        );
    }

    /// Request to key frame at native size for a forced key frame on the running transform
    /// and for one that carries a new QP cap, which opens a new transform session (§7.6
    /// rule 3's recovery key frame after a lost key frame). Each round first encodes a new page
    /// and waits for it, so the request finds nothing in flight: a key frame forced while a
    /// frame is in flight applies to the next encode, not to that frame, which is why
    /// submitting the page and then forcing the key frame at once sometimes timed a delta frame.
    fn key_frame_costs(size: (u32, u32)) {
        const ROUNDS: u32 = 20;
        let (encoder, frames) = encoder(36, DEFAULT_RATE_CONTROL);
        let mut source = TestSource::new(size.0, size.1).expect("texture source");
        source.draw(Pattern::Text).unwrap();
        // SAFETY: the source's texture lives as long as the source.
        unsafe { encoder.submit_texture(source.texture(), host_time_us()) };
        encoder.set_running(true);
        frames.recv_timeout(WAIT).expect("key frame");
        let mut forced = Vec::new();
        let mut new_cap = Vec::new();
        for round in 0..ROUNDS * 2 {
            source.draw(Pattern::Page(round)).unwrap();
            // SAFETY: as above.
            unsafe { encoder.submit_texture(source.texture(), host_time_us()) };
            frames.recv_timeout(WAIT).expect("the page's frame");
            std::thread::sleep(Duration::from_millis(50));
            let reopen = round % 2 == 1;
            if reopen {
                let max_qp = if new_cap.len() % 2 == 0 { 44 } else { 36 };
                encoder.set_rate(BITRATE, 60, max_qp);
            }
            let asked = Instant::now();
            assert_eq!(
                encoder.refresh(true),
                Admission::Accepted,
                "nothing in flight or pending, so the key frame starts now"
            );
            let frame = frames.recv_timeout(WAIT).expect("key frame");
            assert!(frame.key, "a forced key frame");
            let micros = asked.elapsed().as_micros() as u64;
            if reopen {
                new_cap.push(micros);
            } else {
                forced.push(micros);
            }
        }
        println!(
            "{{\"probe\":\"key_frame_costs\",\"width\":{},\"height\":{},\"forced_key_us\":{},\"new_qp_cap_key_us\":{},\"sessions\":{}}}",
            size.0,
            size.1,
            summary(forced),
            summary(new_cap),
            encoder.stats().sessions,
        );
    }

    /// Holds capture with the encoder attached for `IDLE`, stopped or running, and nothing
    /// else, so an outside process-CPU reading shows what capture costs in that state.
    fn idle(running: bool) {
        const IDLE: Duration = Duration::from_secs(5);
        let mut capture = Capture::start(30).expect("desktop capture");
        let (encoder, frames) = encoder(36, DEFAULT_RATE_CONTROL);
        let feed = capture.direct_feed();
        feed.set_pixels_wanted(false);
        feed.attach_encoder(Some(Arc::clone(&encoder)));
        if running {
            encoder.set_running(true);
            frames.recv_timeout(WAIT).expect("the first key frame");
        }
        std::thread::sleep(IDLE);
        println!(
            "{{\"probe\":\"idle\",\"running\":{running},\"seconds\":{},\"encoded\":{}}}",
            IDLE.as_secs(),
            encoder.stats().encoded
        );
        feed.attach_encoder(None);
        encoder.set_running(false);
        capture.stop().expect("capture stop");
    }

    pub fn run() {
        rdx_win_desktop::enable_per_monitor_dpi().expect("DPI awareness");
        assert!(DirectEncoder::available(), "no hardware H.264 encoder");
        for (flag, running) in [("--idle-stopped", false), ("--idle-running", true)] {
            if std::env::args().any(|argument| argument == flag) {
                idle(running);
                return;
            }
        }
        let size = desktop();
        if std::env::args().any(|argument| argument == "--desktop-only") {
            return;
        }
        if let Some(output) = output_size() {
            scale_cost(size, output);
            return;
        }
        key_frame_costs(size);
        if std::env::args().any(|argument| argument == "--key-frames-only") {
            return;
        }
        for rate_control in [RateControl::Cbr, RateControl::LowDelayVbr] {
            for max_qp in [36, 44] {
                workload("still", size, None, max_qp, rate_control, |_| Pattern::Text);
                workload("typing", size, None, max_qp, rate_control, Pattern::Typing);
                workload("scroll", size, None, max_qp, rate_control, |index| {
                    Pattern::Scroll(index * 3)
                });
                workload("page_flip", size, None, max_qp, rate_control, Pattern::Page);
            }
        }
    }
}
