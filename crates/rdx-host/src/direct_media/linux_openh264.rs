//! A Linux host's software H.264 encoder (docs/direct.md §23.3): the system's openh264, through
//! `rdx-openh264`, which opens it at run time and takes only a release whose layout it checked.
//!
//! A session is opened for one picture size and quantiser cap, in openh264's realtime
//! screen-content mode. Within it a new bit rate or frame rate goes to the encoder before the
//! next picture, and a key frame is asked for in place. A new size opens a new session, and so
//! does a key frame when the quantiser cap changed, which openh264 takes only when a session
//! opens: a new cap waits for the next key frame, as on the Windows software encoder
//! (docs/direct.md §8.6).

use super::{Coded, Picture, PictureCoder, Rate};
use rdx_openh264::{Encoder, EncoderSettings};
use std::sync::Arc;

/// What the host log says of a session on openh264.
pub(super) fn describe() -> String {
    match rdx_openh264::describe() {
        Ok(name) => format!("Cisco's {name}"),
        Err(reason) => reason,
    }
}

/// Whether openh264 codes a picture on this computer: a release RDX takes loads, opens a
/// session with the settings above, and codes a small picture as a key frame. Err says why not.
pub(super) fn probe() -> Result<(), String> {
    let picture = Picture {
        bgra: Arc::new(vec![0x80; 64 * 64 * 4]),
        dmabuf: None,
        width: 64,
        height: 64,
        capture_us: 0,
    };
    let rate = Rate {
        bitrate_bps: 1_000_000,
        fps: 30,
        max_qp: 36,
    };
    let coded = Software::new().code(&picture, true, rate)?;
    if !coded.key || coded.data.is_empty() {
        return Err("openh264 gave no key frame".into());
    }
    Ok(())
}

/// The openh264 encoder of a session, with the encoding session it codes in now.
pub(super) struct Software {
    session: Option<Encoder>,
    i420_scratch: Vec<u8>,
}

impl Software {
    pub(super) fn new() -> Self {
        Self {
            session: None,
            i420_scratch: Vec::new(),
        }
    }
}

impl PictureCoder for Software {
    fn code(&mut self, picture: &Picture, key: bool, rate: Rate) -> Result<Coded, String> {
        let source = rdx_vaapi::BgraFrame::new(
            &picture.bgra,
            picture.width,
            picture.height,
            picture.width as usize * 4,
        )
        .map_err(|error| error.to_string())?;
        let (width, height) =
            rdx_vaapi::bgra_to_i420_into(&source, rdx_vaapi::Matrix::Bt709, &mut self.i420_scratch)
                .map_err(|error| error.to_string())?;
        let wanted = EncoderSettings {
            width,
            height,
            bitrate_bps: rate.bitrate_bps,
            fps: rate.fps,
            max_qp: rate.max_qp,
        };
        let session = match self.session.take() {
            Some(session) if !needs_new_session(session.settings(), wanted, key) => {
                let mut session = session;
                apply(&mut session, wanted, key)?;
                session
            }
            // The old session goes before the new one opens.
            old => {
                drop(old);
                Encoder::open(wanted)?
            }
        };
        let session = self.session.insert(session);
        // A failed session is not kept: the next picture opens a new one.
        let frame = session
            .encode(&self.i420_scratch, picture.capture_us / 1000)
            .inspect_err(|_| self.session = None)?;
        Ok(Coded {
            data: frame.data,
            key: frame.is_key,
            recovery: frame.is_recovery,
            width,
            height,
        })
    }

    fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        let acked_ms = acked_capture_us / 1000;
        let _ = session.mark_ltr_acknowledged(acked_ms);
        matches!(session.request_ltr_recovery(acked_ms), Ok(true))
    }
}

/// Whether a picture coded with `wanted` needs a session of its own: one of another size, or a
/// key frame when the quantiser cap changed.
fn needs_new_session(current: EncoderSettings, wanted: EncoderSettings, key: bool) -> bool {
    let is_resized = (current.width, current.height) != (wanted.width, wanted.height);
    is_resized || (key && current.max_qp != wanted.max_qp)
}

/// Gives the running session the rates of `wanted`, and asks for a key frame when `key`.
fn apply(session: &mut Encoder, wanted: EncoderSettings, key: bool) -> Result<(), String> {
    let current = session.settings();
    if current.bitrate_bps != wanted.bitrate_bps {
        session.set_bitrate(wanted.bitrate_bps)?;
    }
    if current.fps != wanted.fps {
        session.set_frame_rate(wanted.fps)?;
    }
    if key {
        session.force_key_frame()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: EncoderSettings = EncoderSettings {
        width: 320,
        height: 240,
        bitrate_bps: 4_000_000,
        fps: 30,
        max_qp: 36,
    };

    /// A session is opened again only for another size, or for a key frame under another
    /// quantiser cap; a new bit rate or frame rate, and a key frame under the same cap, go to
    /// the running one, and a new cap without a key frame waits.
    #[test]
    fn only_a_new_size_or_a_keyed_new_cap_opens_a_new_session() {
        let other = |change: fn(&mut EncoderSettings)| {
            let mut settings = SETTINGS;
            change(&mut settings);
            settings
        };
        let cases = [
            (SETTINGS, false, false),
            (SETTINGS, true, false),
            (other(|s| s.bitrate_bps = 500_000), true, false),
            (other(|s| s.fps = 15), true, false),
            (other(|s| s.max_qp = 30), false, false),
            (other(|s| s.max_qp = 30), true, true),
            (other(|s| s.width = 160), false, true),
            (other(|s| s.height = 120), false, true),
        ];
        for (wanted, key, opens) in cases {
            assert_eq!(
                needs_new_session(SETTINGS, wanted, key),
                opens,
                "{wanted:?}, key {key}"
            );
        }
    }

    /// A dark screen whose middle quarter is noise, new in every picture: a P picture that
    /// spends what its budget allows. The seed also moves the timestamp on by a frame.
    fn busy(seed: u32, width: u32, height: u32) -> Picture {
        let mut bgra = vec![0x30; (width * height * 4) as usize];
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        for row in height / 4..height * 3 / 4 {
            let start = ((row * width + width / 4) * 4) as usize;
            for sample in &mut bgra[start..start + (width / 2 * 4) as usize] {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *sample = (state >> 24) as u8;
            }
        }
        Picture {
            bgra: Arc::new(bgra),
            dmabuf: None,
            width,
            height,
            capture_us: i64::from(seed) * 33_000,
        }
    }

    /// The system's openh264, as a host codes with it, judged by what it codes: the first
    /// picture is a key frame, a new bit rate reaches the running session without a key frame,
    /// a key frame comes on request, a new quantiser cap waits for a key frame and holds from
    /// it, and a new size brings a key frame with an odd edge cropped to even.
    ///
    /// Needs openh264 2.3 to 2.6 (Ubuntu and Debian: `libopenh264-7`). Run on arm64 Ubuntu 24.04
    /// with 2.4.1 by `RDX_BUILD_CHANNEL=development cargo test -p rdx-host --features
    /// public-session,linux-direct-session --bin rdx-host -- --ignored the_systems_openh264`.
    #[test]
    #[ignore = "needs the system's openh264"]
    fn the_systems_openh264_codes_key_frames_only_when_asked_and_changes_rates_in_place() {
        let mut coder = Software::new();
        let mut pictures = (0..).map(|seed| busy(seed, 320, 240));
        fn spend(
            coder: &mut Software,
            rate: Rate,
            pictures: &mut impl Iterator<Item = Picture>,
        ) -> usize {
            const SETTLING_FRAMES: usize = 25;
            (0..SETTLING_FRAMES + 10)
                .map(|index| {
                    let coded = coder.code(&pictures.next().unwrap(), false, rate).unwrap();
                    assert!(!coded.key, "a P picture");
                    if index < SETTLING_FRAMES {
                        0
                    } else {
                        coded.data.len()
                    }
                })
                .sum()
        }
        let low = Rate {
            bitrate_bps: 500_000,
            fps: 30,
            max_qp: 51,
        };
        let first = coder.code(&pictures.next().unwrap(), false, low).unwrap();
        assert!(first.key);
        let before = spend(&mut coder, low, &mut pictures);
        let raised = spend(
            &mut coder,
            Rate {
                bitrate_bps: 8_000_000,
                ..low
            },
            &mut pictures,
        );
        assert!(raised > 4 * before, "{before} {raised}");

        let asked = coder.code(&pictures.next().unwrap(), true, low).unwrap();
        assert!(asked.key);
        let capped = Rate { max_qp: 20, ..low };
        let waiting = spend(&mut coder, capped, &mut pictures);
        let keyed = coder.code(&pictures.next().unwrap(), true, capped).unwrap();
        assert!(keyed.key);
        let held = spend(&mut coder, capped, &mut pictures);
        assert!(held > 2 * waiting, "{waiting} {held}");

        let resized = coder.code(&busy(300, 161, 121), false, capped).unwrap();
        assert!(resized.key);
        assert_eq!((resized.width, resized.height), (160, 120));
    }
}
