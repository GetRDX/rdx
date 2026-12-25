//! H.264 in software on Linux through the system's openh264, Cisco's BSD-licensed codec.
//!
//! The host's and the app's media paths ship no codec and link none: RDX loads only the openh264
//! the user installed through their OS, and never downloads or bundles Cisco's binary.
//! `libopenh264.so.8` or `libopenh264.so.7` is opened at run time with dlopen, and taken only
//! when the version it reports (`WelsGetCodecVersionEx`) is a release whose structures were
//! checked against its own headers ([`abi::KNOWN`]); any other is refused. So is a library that
//! makes no encoder or decoder, as Fedora's `noopenh264` stand-in does, and one whose decoder
//! decodes no picture from a key frame. A library that was taken is kept for the process; where
//! none was, the next encoder or decoder looks again. FFmpeg is not used on Linux at all:
//! distributions build their libavcodec with GPL code, and RDX avoids that question.
//!
//! - [`Encoder`] (Linux): I420 pictures in, Annex-B access units out, realtime screen-content
//!   settings, one temporal layer, no B-frames, SPS and PPS before every IDR picture, and bit
//!   rate, frame rate and IDR requests applied to the running session.
//! - [`Decoder`] (Linux): Annex-B access units in, I420 pictures out, at once (no reordering).
//!
//! What builds and is tested on every OS: the release table, the version check, and the
//! declarations whose layout `abi/offsets.c` checked. Only the library's calls are Linux code.

// The layouts were checked on 64-bit targets alone (`abi/layout_*.rs`); a 32-bit openh264 lays
// its structures out otherwise.
#[cfg(not(target_pointer_width = "64"))]
compile_error!("rdx-openh264 declares openh264's structures as 64-bit Linux lays them out only");

// The Linux encoder and decoder are the callers of most of this; elsewhere only its tests are.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod abi;
#[cfg(target_os = "linux")]
mod decoder;
#[cfg(target_os = "linux")]
mod encoder;
#[cfg(target_os = "linux")]
mod library;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod ltr;

#[cfg(target_os = "linux")]
pub use decoder::{DecodeError, Decoder, Picture, Plane};
#[cfg(target_os = "linux")]
pub use encoder::{EncodedFrame, Encoder, EncoderSettings};
#[cfg(target_os = "linux")]
pub use library::describe;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 240;

    fn settings() -> EncoderSettings {
        EncoderSettings {
            width: WIDTH,
            height: HEIGHT,
            bitrate_bps: 2_000_000,
            fps: 30,
            max_qp: 36,
        }
    }

    /// A grey screen with a light 32x32 square whose left edge is at `x`: a small change from
    /// one to the next, as a pointer or a caret makes.
    fn screen(x: usize) -> Vec<u8> {
        let (width, height) = (WIDTH as usize, HEIGHT as usize);
        let mut i420 = vec![60; width * height];
        for row in 96..128 {
            i420[row * width + x..row * width + x + 32].fill(200);
        }
        i420.resize(width * height * 3 / 2, 128);
        i420
    }

    /// The NAL unit types of an Annex-B access unit, in order.
    fn nal_types(data: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut index = 0;
        while index + 3 < data.len() {
            if data[index..index + 3] == [0, 0, 1] {
                types.push(data[index + 3] & 0x1f);
                index += 3;
            }
            index += 1;
        }
        types
    }

    fn led_by_parameter_sets(data: &[u8]) -> bool {
        let types = nal_types(data);
        let idr = types.iter().position(|kind| *kind == 5);
        idr.is_some_and(|idr| types[..idr].contains(&7) && types[..idr].contains(&8))
    }

    /// The grey screen with a 160x120 patch of noise that is new in every picture: a quarter of
    /// the screen changes, so each picture is a P picture that spends what its budget allows.
    fn busy_screen(seed: u32) -> Vec<u8> {
        let (width, height) = (WIDTH as usize, HEIGHT as usize);
        let mut i420 = vec![60; width * height];
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        for row in 60..180 {
            for sample in &mut i420[row * width + 80..row * width + 240] {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *sample = (state >> 24) as u8;
            }
        }
        i420.resize(width * height * 3 / 2, 128);
        i420
    }

    /// The luma sample at (`x`, `y`) of a decoded picture.
    fn luma(picture: &Picture<'_>, x: usize, y: usize) -> i32 {
        i32::from(picture.y.bytes[y * picture.y.stride + x])
    }

    /// The system's openh264 codes a screen as a host sends it and decodes it back: an IDR
    /// picture led by SPS and PPS first, on request, and of its own accord when nearly the whole
    /// picture changed (screen-content mode keeps its scene-change detection on), P pictures
    /// otherwise, a bit rate raised and lowered and a frame rate changed in the running session
    /// without a key frame, and every access unit decoded at once to the picture coded. After a
    /// reset the decoder asks for a key frame until one comes.
    ///
    /// Needs openh264 2.3 to 2.6 installed (Ubuntu and Debian: `libopenh264-7`). Run on arm64
    /// Ubuntu 24.04 with 2.4.1 by
    /// `cargo test -p rdx-openh264 -- --ignored --exact tests::openh264_codes_a_screen_and_decodes_it_back`.
    #[test]
    #[ignore = "needs the system's openh264"]
    fn openh264_codes_a_screen_and_decodes_it_back() {
        let mut encoder = Encoder::open(settings()).expect("an encoder");
        let mut decoder = Decoder::open().expect("a decoder");
        let mut units = Vec::new();
        let mut code = |encoder: &mut Encoder, x: usize, at: i64| {
            let frame = encoder.encode(&screen(x), at).expect("coded");
            units.push(frame.data.clone());
            frame
        };
        let first = code(&mut encoder, 16, 0);
        assert!(first.is_key && led_by_parameter_sets(&first.data));
        for (step, x) in [24, 32, 40].into_iter().enumerate() {
            let frame = code(&mut encoder, x, 33 * (step as i64 + 1));
            assert!(!frame.is_key, "a small change is a P picture");
        }
        encoder.force_key_frame().unwrap();
        let asked = code(&mut encoder, 48, 133);
        assert!(asked.is_key && led_by_parameter_sets(&asked.data));
        encoder.set_bitrate(8_000_000).expect("a rise");
        encoder.set_bitrate(500_000).expect("a fall");
        encoder.set_frame_rate(15).expect("a frame rate");
        let after = code(&mut encoder, 56, 200);
        assert!(!after.is_key, "a new rate takes no key frame");
        let mut changed = screen(56);
        changed[..(WIDTH * HEIGHT) as usize]
            .iter_mut()
            .for_each(|y| *y = 255 - *y);
        let whole = encoder.encode(&changed, 233).expect("coded");
        assert!(
            whole.is_key,
            "a scene change is an IDR picture nobody asked for"
        );

        for (index, unit) in units.iter().enumerate() {
            let picture = decoder.decode(unit).expect("decoded").expect("a picture");
            assert_eq!((picture.width, picture.height), (WIDTH, HEIGHT));
            let x = [16, 24, 32, 40, 48, 56][index];
            assert!((luma(&picture, x + 16, 112) - 200).abs() <= 8, "the square");
            assert!(
                (luma(&picture, x + 48, 112) - 60).abs() <= 8,
                "the background"
            );
            assert!((i32::from(picture.cb.bytes[60 * picture.cb.stride + 80]) - 128).abs() <= 4);
        }

        decoder.reset().unwrap();
        assert!(
            decoder.decode(&units[0]).unwrap().is_some(),
            "the key frame again"
        );
        // The picture that follows that key frame, after a reset between them.
        decoder.reset().unwrap();
        assert_eq!(
            decoder.decode(&units[1]).err(),
            Some(DecodeError::NeedsKeyFrame),
            "the stream before the reset is forgotten"
        );
    }

    /// A running session spends the bit rate and frame rate it was last given: a rise to 8 Mb/s
    /// codes the same kind of pictures in many more bytes than 500 kb/s before and after it, and
    /// a third of the frame rate gives each picture more of the same bit rate. The rate
    /// controller is deterministic, so the bytes are the same in every run of one release.
    ///
    /// Needs openh264 2.3 to 2.6 installed (Ubuntu and Debian: `libopenh264-7`). Run on arm64
    /// Ubuntu 24.04 with 2.4.1 by
    /// `cargo test -p rdx-openh264 -- --ignored --exact tests::openh264_spends_the_rates_it_is_given_in_the_running_session`.
    #[test]
    #[ignore = "needs the system's openh264"]
    fn openh264_spends_the_rates_it_is_given_in_the_running_session() {
        let mut encoder = Encoder::open(EncoderSettings {
            bitrate_bps: 500_000,
            // No cap: the low rate is met by the QP alone.
            max_qp: 0,
            ..settings()
        })
        .expect("an encoder");
        let mut seed = 0;
        let mut at = 0;
        let mut spend = |encoder: &mut Encoder, interval: i64| -> usize {
            const SETTLING_FRAMES: usize = 25;
            (0..SETTLING_FRAMES + 15)
                .map(|index| {
                    seed += 1;
                    at += interval;
                    let frame = encoder.encode(&busy_screen(seed), at).expect("coded");
                    assert!(!frame.is_key, "a P picture");
                    if index < SETTLING_FRAMES {
                        0
                    } else {
                        frame.data.len()
                    }
                })
                .sum()
        };
        encoder.encode(&busy_screen(0), 0).expect("the key frame");
        let low = spend(&mut encoder, 33);
        encoder.set_bitrate(8_000_000).expect("a rise");
        let high = spend(&mut encoder, 33);
        encoder.set_bitrate(500_000).expect("a fall");
        let low_again = spend(&mut encoder, 33);
        encoder.set_frame_rate(10).expect("a frame rate");
        let slower = spend(&mut encoder, 100);
        assert!(
            high > 4 * low && high > 4 * low_again,
            "{low} {high} {low_again}"
        );
        assert!(10 * slower > 13 * low_again, "{low_again} {slower}");
    }

    /// A library that has openh264's functions and makes no encoder or decoder, as Fedora's
    /// `noopenh264` stand-in, is refused with a reason, never called further.
    ///
    /// Build the stand-in and run this test alone against it:
    /// `cc -shared -fPIC -o <dir>/libopenh264.so.7 crates/rdx-openh264/abi/stand_in.c` then
    /// `LD_LIBRARY_PATH=<dir> cargo test -p rdx-openh264 -- --ignored --exact tests::a_stand_in_without_the_codec_is_refused`.
    #[test]
    #[ignore = "needs a stand-in library on the library path"]
    fn a_stand_in_without_the_codec_is_refused() {
        let encoder = Encoder::open(settings()).err().expect("no encoder");
        let decoder = Decoder::open().err().expect("no decoder");
        assert!(encoder.contains("made no encoder"), "{encoder}");
        assert!(decoder.contains("made no decoder"), "{decoder}");
    }

    /// A library that makes an encoder and a decoder which answer every call and code nothing
    /// is refused too: its decoder is not taken, so a session window says there is no decoder
    /// rather than stay black, and its encoder's first picture fails.
    ///
    /// Build the stand-in and run this test alone against it:
    /// `cc -shared -fPIC -DRDX_STAND_IN_OBJECTS -o <dir>/libopenh264.so.7 crates/rdx-openh264/abi/stand_in.c`
    /// then `LD_LIBRARY_PATH=<dir> cargo test -p rdx-openh264 -- --ignored --exact tests::a_stand_in_that_codes_nothing_is_refused`.
    #[test]
    #[ignore = "needs a stand-in library on the library path"]
    fn a_stand_in_that_codes_nothing_is_refused() {
        let decoder = Decoder::open().err().expect("no decoder");
        assert!(decoder.contains("decoded no picture"), "{decoder}");
        let mut encoder = Encoder::open(settings()).expect("an encoder that answers");
        let coded = encoder.encode(&screen(16), 0).err().expect("no output");
        assert!(coded.contains("no output"), "{coded}");
    }

    /// A picture a decoder reports larger than H.264 allows is a failed decode, never read that
    /// far: the buffer the stand-in points at is far smaller.
    ///
    /// Build the stand-in and run this test alone against it:
    /// `cc -shared -fPIC -DRDX_STAND_IN_HUGE -o <dir>/libopenh264.so.7 crates/rdx-openh264/abi/stand_in.c`
    /// then `LD_LIBRARY_PATH=<dir> cargo test -p rdx-openh264 -- --ignored --exact tests::a_picture_larger_than_h264_allows_is_refused`.
    #[test]
    #[ignore = "needs a stand-in library on the library path"]
    fn a_picture_larger_than_h264_allows_is_refused() {
        let mut decoder = Decoder::open().expect("a decoder whose first picture is 16x16");
        let picture = decoder.decode(&[0, 0, 0, 1, 0x65, 0x88]).err();
        assert_eq!(picture, Some(DecodeError::Failed));
    }

    /// A library refused once is looked for again: openh264 installed after a process looked
    /// for it (the app's one instance) is found at the next look, and kept from then on.
    ///
    /// Build a refused and a taken stand-in into `<dir>`, put `<dir>/lib` first on the library
    /// path, and run this test alone:
    /// `cc -shared -fPIC -DRDX_STAND_IN_MINOR=9 -o <dir>/refused.so crates/rdx-openh264/abi/stand_in.c`,
    /// `cc -shared -fPIC -o <dir>/taken.so crates/rdx-openh264/abi/stand_in.c`, `mkdir <dir>/lib`,
    /// then `RDX_OPENH264_STAND_INS=<dir> LD_LIBRARY_PATH=<dir>/lib cargo test -p rdx-openh264 -- --ignored --exact tests::openh264_installed_after_a_failed_look_is_found`.
    #[test]
    #[ignore = "needs stand-in libraries and a library path to put them on"]
    fn openh264_installed_after_a_failed_look_is_found() {
        let dir = std::path::PathBuf::from(std::env::var_os("RDX_OPENH264_STAND_INS").unwrap());
        // A new file in place of the old, as a package manager installs one.
        let install = |stand_in: &str, file: &str| {
            let staged = dir.join("lib").join(format!("{file}.new"));
            std::fs::copy(dir.join(stand_in), &staged).unwrap();
            std::fs::rename(staged, dir.join("lib").join(file)).unwrap();
        };
        for release in abi::KNOWN {
            install("refused.so", release.file);
        }
        let refused = describe().expect_err("no openh264 RDX takes");
        assert!(refused.contains("2.9.1"), "{refused}");
        install("taken.so", "libopenh264.so.7");
        assert_eq!(describe(), Ok("openh264 2.4.1 (libopenh264.so.7)".into()));
        install("refused.so", "libopenh264.so.7");
        assert_eq!(
            describe(),
            Ok("openh264 2.4.1 (libopenh264.so.7)".into()),
            "kept once taken"
        );
    }
}
