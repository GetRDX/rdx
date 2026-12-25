#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;
    use std::fs::{self, File};
    use std::io::{BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rdx_host::direct_encoder::Codec;
    use rdx_host::guest_video::{GuestVideo, PixelBuffer};

    const WHITE: u32 = 0xffffff;
    const INK: u32 = 0x202020;
    const SECONDS: u32 = 2;
    const SAVED_FRAMES: u32 = 8;
    const DEFAULT_BITRATE_BPS: u32 = 40_000_000;

    extern "C" {
        fn rdx_direct_encoder_test_buffer(width: u32, height: u32, rgb: u32) -> *mut c_void;
        fn rdx_direct_encoder_test_fill(
            pixels: *mut c_void,
            x: u32,
            y: u32,
            width: u32,
            height: u32,
            rgb: u32,
        ) -> u32;
        fn rdx_direct_encoder_test_decoder_create(codec: u32, output_format: u32) -> *mut c_void;
        fn rdx_direct_encoder_test_decode(
            decoder: *mut c_void,
            data: *const u8,
            length: usize,
            out: *mut u8,
            capacity: usize,
            width: *mut u32,
            height: *mut u32,
        ) -> u32;
        fn rdx_direct_encoder_test_decoder_destroy(decoder: *mut c_void);
        fn CVPixelBufferRelease(pixels: *mut c_void);
    }

    struct Synthetic(*mut c_void);

    impl Synthetic {
        fn new(width: u32, height: u32) -> Self {
            let raw = unsafe { rdx_direct_encoder_test_buffer(width, height, WHITE) };
            assert!(!raw.is_null(), "synthetic buffer {width}x{height}");
            Self(raw)
        }

        fn change(&self, frame: u32, width: u32, height: u32) {
            let stripe = (height / 8).max(2);
            let y = frame.wrapping_mul(stripe) % height;
            let color = if frame.is_multiple_of(2) { INK } else { WHITE };
            let status = unsafe {
                rdx_direct_encoder_test_fill(self.0, 0, y, width, stripe.min(height - y), color)
            };
            assert_eq!(status, 0, "change synthetic frame");
        }

        fn guest(&self) -> PixelBuffer {
            unsafe { PixelBuffer::retain(self.0) }.expect("IOSurface-backed BGRA buffer")
        }
    }

    impl Drop for Synthetic {
        fn drop(&mut self) {
            unsafe { CVPixelBufferRelease(self.0) };
        }
    }

    struct Decoder(*mut c_void);

    impl Decoder {
        fn new(codec: Codec) -> Self {
            let raw = unsafe {
                rdx_direct_encoder_test_decoder_create(
                    match codec {
                        Codec::H264 => 1,
                        Codec::Hevc => 2,
                        Codec::Hevc444 => 5,
                    },
                    0,
                )
            };
            assert!(!raw.is_null(), "decoder for {codec:?}");
            Self(raw)
        }

        fn dimensions(&self, unit: &[u8], size: (u32, u32)) -> (u32, u32) {
            let mut pixels = vec![0; size.0 as usize * size.1 as usize * 4];
            let (mut width, mut height) = (0, 0);
            let status = unsafe {
                rdx_direct_encoder_test_decode(
                    self.0,
                    unit.as_ptr(),
                    unit.len(),
                    pixels.as_mut_ptr(),
                    pixels.len(),
                    &mut width,
                    &mut height,
                )
            };
            assert_eq!(status, 0, "decode probe output");
            (width, height)
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe { rdx_direct_encoder_test_decoder_destroy(self.0) };
        }
    }

    struct Options {
        output_directory: Option<PathBuf>,
        only_fps: Option<u32>,
        bitrate_bps: u32,
    }

    fn options() -> Options {
        let mut options = Options {
            output_directory: None,
            only_fps: None,
            bitrate_bps: DEFAULT_BITRATE_BPS,
        };
        let mut args = std::env::args_os().skip(1);
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .unwrap_or_else(|| panic!("{flag:?} needs a value"));
            match flag.to_str() {
                Some("--out") => options.output_directory = Some(value.into()),
                Some("--only-fps") => {
                    options.only_fps = Some(
                        value
                            .to_str()
                            .and_then(|value| value.parse().ok())
                            .expect("--only-fps needs an integer"),
                    )
                }
                Some("--bitrate") => {
                    options.bitrate_bps = value
                        .to_str()
                        .and_then(|value| value.parse().ok())
                        .expect("--bitrate needs an integer")
                }
                _ => panic!(
                    "usage: guest_video_probe [--out DIRECTORY] [--only-fps FPS] [--bitrate BPS]"
                ),
            }
        }
        assert!(
            options
                .only_fps
                .is_none_or(|fps| (1..=rdx_host::guest_video::MAX_FPS).contains(&fps)),
            "fps must be between 1 and 240"
        );
        assert!(
            (100_000..=200_000_000).contains(&options.bitrate_bps),
            "bitrate must be between 100000 and 200000000"
        );
        options
    }

    fn codec_name(codec: Codec) -> &'static str {
        match codec {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Hevc444 => "hevc444",
        }
    }

    fn save_unit(
        directory: &Path,
        manifest: &mut BufWriter<File>,
        codec: Codec,
        size: (u32, u32),
        target_fps: u32,
        frame: u32,
        encoded: (bool, &[u8]),
    ) {
        let (key, unit) = encoded;
        let codec = codec_name(codec);
        let file = format!("{codec}-{}x{}-{target_fps}-{frame:03}.bin", size.0, size.1);
        fs::write(directory.join(&file), unit).expect("write encoded access unit");
        writeln!(
            manifest,
            "{codec},{},{},{target_fps},{frame},{key},{file}",
            size.0, size.1
        )
        .expect("write stream manifest");
    }

    pub fn run() {
        let options = options();
        let output_directory = options.output_directory;
        let mut manifest = output_directory.as_ref().map(|directory| {
            fs::create_dir_all(directory).expect("create output directory");
            let mut manifest = BufWriter::new(
                File::create(directory.join("manifest.csv")).expect("create stream manifest"),
            );
            writeln!(manifest, "codec,width,height,target_fps,frame,key,file")
                .expect("write stream manifest header");
            manifest
        });
        println!("codec,width,height,target_fps,bitrate_bps,submitted,encoded,dropped,elapsed_s,achieved_fps,encode_p50_us,encode_p95_us,output_width,output_height");
        let rates = options
            .only_fps
            .map_or_else(|| vec![60, 120, 240], |only| vec![only]);
        for &(width, height) in &[(2560_u32, 1440_u32), (3840, 2160)] {
            let synthetic: Vec<Synthetic> = (0..4)
                .map(|index| {
                    let frame = Synthetic::new(width, height);
                    frame.change(index, width, height);
                    frame
                })
                .collect();
            let frames: Vec<PixelBuffer> = synthetic.iter().map(Synthetic::guest).collect();
            for &target_fps in &rates {
                for &codec in &[Codec::H264, Codec::Hevc] {
                    if !GuestVideo::codecs().contains(&codec) {
                        continue;
                    }
                    let mut video = GuestVideo::new().expect("hardware guest encoder");
                    video.set_rate(options.bitrate_bps, target_fps, 44);
                    let decoder = Decoder::new(codec);
                    let target = target_fps * SECONDS;
                    let pace = Duration::from_secs_f64(1.0 / f64::from(target_fps));
                    let started = Instant::now();
                    let mut encoded = 0_u32;
                    let mut dropped = 0_u32;
                    let mut output = (0, 0);
                    let mut encode_us = Vec::with_capacity(target as usize);
                    for index in 0..target {
                        let encode_started = Instant::now();
                        let result = video.encode(
                            &frames[index as usize % frames.len()],
                            (width as u16, height as u16),
                            codec,
                            index == 0,
                        );
                        encode_us.push(encode_started.elapsed().as_micros() as u64);
                        match result {
                            Ok(Some((key, unit))) => {
                                encoded += 1;
                                if output == (0, 0) {
                                    output = decoder.dimensions(&unit, (width, height));
                                }
                                if index < SAVED_FRAMES {
                                    if let (Some(directory), Some(manifest)) =
                                        (output_directory.as_deref(), manifest.as_mut())
                                    {
                                        save_unit(
                                            directory,
                                            manifest,
                                            codec,
                                            (width, height),
                                            target_fps,
                                            index,
                                            (key, &unit),
                                        );
                                    }
                                }
                            }
                            Ok(None) => dropped += 1,
                            Err(_) => panic!("encode failed at frame {index}"),
                        }
                        let due = started + pace * (index + 1);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    let elapsed = started.elapsed().as_secs_f64();
                    encode_us.sort_unstable();
                    let percentile =
                        |numerator: usize| encode_us[(encode_us.len() - 1) * numerator / 100];
                    println!(
                        "{codec:?},{width},{height},{target_fps},{},{target},{encoded},{dropped},{elapsed:.3},{:.1},{},{},{},{}",
                        options.bitrate_bps,
                        f64::from(encoded) / elapsed,
                        percentile(50),
                        percentile(95),
                        output.0,
                        output.1
                    );
                }
            }
        }
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    mac::run();
    #[cfg(not(target_os = "macos"))]
    panic!("guest_video_probe needs the macOS VideoToolbox encoder");
}
