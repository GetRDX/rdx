//! A guest's sound (development builds with `direct-audio`): the blocks a guest's capture
//! publishes, encoded by the Direct audio lane's own stream (`direct_audio::run`) and handed to the
//! guest's session as Opus packets. A Mac's guest capture publishes the blocks from
//! ScreenCaptureKit (`guest_mac`), a Windows host's from process loopback as a Direct session's
//! does (`guest_windows::sound`).
//!
//! The lane runs one stream for the whole session, which starts only once the guest says it
//! listens: before that no block is encoded, since the session would drop every packet. Its
//! first packet says RESET at seq 0, and the lane's rules hold from there as in a Direct session
//! (`direct_audio`): silence pauses the stream with three PAUSE packets, the first packet after a
//! pause starts a new stream with RESET, and seq counts every frame encoded, so a packet the
//! session's feed had no room for is a gap the guest tells by seq. The Direct body the stream
//! seals is read back here for its primary frame; its redundant frame is left out, since the
//! guest link runs over TCP, which loses nothing.
//!
//! A session that is over ends the lane, and so does a feed the capture closed: the lane lets go
//! of its sender, which ends the guest's sound and never the session.

use std::{
    io,
    sync::{mpsc, Arc},
    thread::{self, JoinHandle},
    time::Duration,
};

use rdx_direct_audio::decode_body;
use rdx_direct_media::host::AudioSendError;
use rdx_guest_link::{
    sound_feed, Sound, SoundFeed, SoundOpusProfile, SoundQuality, SoundSender, SoundSent,
};

use crate::audio_feed::AudioFeed;
use crate::direct_audio::{self, Control};
use crate::direct_media::AudioReport;

/// The one attempt of a guest's stream: the guest listens until its session ends.
const LISTENING: u64 = 1;

/// How long the sound's stop waits for its own capture to stop, as a Direct session's sound waits
/// (`direct_sound`): a capture thread ends at its stop event. Past it the capture is let
/// go of on the worker that stops it, and the stop goes on.
const STOP_LIMIT: Duration = Duration::from_secs(2);

/// One session's sound: the feed its capture publishes into, and the lane that encodes it.
pub(crate) struct GuestSound {
    audio: Arc<AudioFeed>,
    lane: Option<JoinHandle<AudioReport>>,
    /// The capture that publishes into the feed when the session's sound has one of its own (a
    /// Windows host's process loopback); a Mac's guest capture takes the sound with the picture.
    /// Stopped before the feed closes.
    capture: Option<Box<dyn Send>>,
}

impl GuestSound {
    /// Starts the lane, and gives the session's end of its sound.
    pub(crate) fn start() -> io::Result<(Self, SoundFeed)> {
        let (sender, feed) = sound_feed();
        let audio = Arc::new(AudioFeed::default());
        let lane = {
            let audio = Arc::clone(&audio);
            thread::Builder::new()
                .name("rdx-guest-sound".into())
                .spawn(move || lane(&audio, sender))?
        };
        Ok((
            Self {
                audio,
                lane: Some(lane),
                capture: None,
            },
            feed,
        ))
    }

    /// What the guest's capture publishes into.
    pub(crate) fn audio(&self) -> Arc<AudioFeed> {
        Arc::clone(&self.audio)
    }

    /// Keeps the capture that publishes into this sound's feed, to stop it with the sound.
    #[cfg(target_os = "windows")]
    pub(crate) fn keep_capture(&mut self, capture: impl Send + 'static) {
        self.capture = Some(Box::new(capture));
    }

    /// Stops the sound's own capture, if it has one, closes the feed and waits for the lane, which
    /// is at most one block's encode from seeing it; nothing reaches the session once this
    /// returns. Says once how the sound went.
    fn stop(&mut self) {
        if let Some(capture) = self.capture.take() {
            stop_capture(capture);
        }
        self.audio.close();
        let Some(lane) = self.lane.take() else {
            return;
        };
        let report = lane.join().unwrap_or(AudioReport {
            ended_by: Some(direct_audio::ENDED_BY_PANIC),
            ..AudioReport::default()
        });
        say(&format!(
            "guest_sound sent={} dropped={} pauses={} ended_by={}",
            report.sent,
            report.dropped,
            report.pauses,
            report.ended_by.unwrap_or("session")
        ));
    }
}

impl Drop for GuestSound {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stops a sound's own capture on a worker and waits for it for [`STOP_LIMIT`], so that a capture
/// whose stop hangs never holds the thread that stops the sound, which is the guest's desktop
/// thread or an owner's admission. Says once when it did not stop in time. A worker that cannot be
/// started leaves the capture to be stopped here.
fn stop_capture(capture: Box<dyn Send>) {
    let (done, stopped) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("rdx-guest-sound-stop".into())
        .spawn(move || {
            drop(capture);
            let _ = done.send(());
        });
    if worker.is_ok() && stopped.recv_timeout(STOP_LIMIT).is_err() {
        say("guest_sound capture=not_stopped");
    }
}

/// Says a line of fixed names and numbers where the host says its guests' lines: a Mac's
/// `lifecycle` log, a Windows host's output.
fn say(line: &str) {
    #[cfg(target_os = "macos")]
    crate::lifecycle_log::log_lifecycle(line);
    #[cfg(target_os = "windows")]
    eprintln!("{line}");
}

fn apply_policy(control: &Control, quality: SoundQuality, profile: SoundOpusProfile) {
    control.set_point(match quality {
        SoundQuality::Full => rdx_input::quality::SoundPoint::Full,
        SoundQuality::Reduced => rdx_input::quality::SoundPoint::Reduced,
        SoundQuality::Paused => rdx_input::quality::SoundPoint::Paused,
    });
    control.set_narrow_mono_dtx(match profile {
        SoundOpusProfile::NarrowMonoDtx { bitrate_bps } => Some(bitrate_bps),
        SoundOpusProfile::FullStereo | SoundOpusProfile::ReducedStereo => None,
    });
}

/// The lane of one session: every block `audio` gives, encoded once `is_listening` says the
/// guest listens and handed to `deliver`, until the feed closes or the session is over.
fn lane(audio: &AudioFeed, sender: SoundSender) -> AudioReport {
    let control = Control::new();
    let deliver = sender.clone();
    let mut send =
        move |_attempt: u64, body: &[u8]| forward(body, &mut |sound| deliver.send(sound));
    direct_audio::run(
        audio,
        &control,
        || {
            apply_policy(&control, sender.quality(), sender.opus_profile());
            attempt(sender.is_listening())
        },
        &mut send,
    )
}

/// The attempt a block is encoded for: the guest's one stream while it listens, none before.
fn attempt(is_listening: bool) -> Option<u64> {
    is_listening.then_some(LISTENING)
}

/// One sealed Direct body as the guest's packet. A packet the feed had no room for is a frame
/// lost before the wire; a session that is over ends the lane.
fn forward(
    body: &[u8],
    deliver: &mut impl FnMut(Sound) -> SoundSent,
) -> Result<(), AudioSendError> {
    let body = decode_body(body).map_err(|_| AudioSendError::Malformed)?;
    let capture_us = u64::try_from(body.capture_us).map_err(|_| AudioSendError::Malformed)?;
    let sound = Sound {
        seq: body.seq,
        capture_us,
        reset: body.flags.reset,
        pause: body.flags.pause,
        opus: body.primary.to_vec(),
    };
    match deliver(sound) {
        SoundSent::Taken => Ok(()),
        SoundSent::Dropped => Err(AudioSendError::WouldBlock),
        SoundSent::Gone => Err(AudioSendError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_audio::{tests::tone, Flow, Stream, Times};
    use rdx_direct_audio::{Decoder, FRAME_SAMPLES};
    use rdx_input::quality::SoundPoint;

    /// Blocks the lane takes before the guest listens.
    const BEFORE: usize = 3;
    /// Silent blocks the stream still sends before it pauses: 200 ms.
    const HOLD: usize = 20;
    /// One block's length on the capture clock.
    const BLOCK_US: i64 = 10_000;
    const SILENT: [i16; FRAME_SAMPLES] = [0; FRAME_SAMPLES];

    /// The stream of one session as the lane runs it, one block at a time on the test's own
    /// thread: each block taken the moment it was captured, for the attempt the guest's
    /// listening gives, its body handed to the session through `forward`, which answers with
    /// `answer`. No clock and no feed decide what is taken.
    struct Lane {
        stream: Stream,
        sent: Vec<Sound>,
        answer: SoundSent,
        next_us: i64,
    }

    impl Lane {
        fn new() -> Self {
            Self {
                stream: Stream::new(),
                sent: Vec::new(),
                answer: SoundSent::Taken,
                next_us: 1_000_000,
            }
        }

        /// Takes `block` while the guest listens or not; gives what the stream says of the
        /// lane and the block's capture time.
        fn take(&mut self, block: [i16; FRAME_SAMPLES], is_listening: bool) -> (Flow, i64) {
            let capture_us = self.next_us;
            self.next_us += BLOCK_US;
            let times = Times {
                capture_us,
                published_us: capture_us,
                taken_us: capture_us,
            };
            let (sent, answer) = (&mut self.sent, self.answer);
            let mut deliver = |sound: Sound| {
                sent.push(sound);
                answer
            };
            let mut send = |_attempt: u64, body: &[u8]| forward(body, &mut deliver);
            let attempt = attempt(is_listening);
            let flow = self
                .stream
                .take(&block, times, attempt, SoundPoint::Full, &mut send);
            (flow, capture_us)
        }

        /// Takes `block` while the guest listens, and gives the one packet it made.
        fn sound(&mut self, block: [i16; FRAME_SAMPLES]) -> (Sound, i64) {
            let (flow, capture_us) = self.take(block, true);
            assert_eq!(flow, Flow::Go);
            assert_eq!(self.sent.len(), 1, "one packet a block");
            (self.sent.remove(0), capture_us)
        }
    }

    /// Whether a packet is one valid Opus frame of 10 ms of 48 kHz stereo, which the decoder
    /// refuses any other duration of.
    fn decodes(decoder: &mut Decoder, sound: &Sound) -> bool {
        let mut out = [0f32; FRAME_SAMPLES];
        decoder.decode(Some(&sound.opus), &mut out).is_ok()
    }

    /// The guest hears nothing until it listens; then each block is one valid Opus packet, at
    /// its capture time, seq rising from 0 and the first saying RESET. Silence pauses the stream
    /// with three PAUSE packets and seq stands still; sound after it starts a new stream with
    /// RESET. A session that is over ends the lane by itself.
    #[test]
    fn a_guest_hears_valid_opus_with_a_rising_seq_once_it_listens() {
        let mut lane = Lane::new();
        for index in 0..BEFORE {
            assert_eq!(lane.take(tone(index), false).0, Flow::Go);
        }
        assert!(lane.sent.is_empty(), "nothing before the guest listens");

        let mut decoder = Decoder::new().expect("a decoder");
        for (seq, index) in (BEFORE..BEFORE + 5).enumerate() {
            let (sound, capture_us) = lane.sound(tone(index));
            let named = (sound.seq, sound.capture_us, sound.reset, sound.pause);
            let expected = (seq as u32, capture_us as u64, seq == 0, false);
            assert_eq!(named, expected, "block {index}");
            assert!(decodes(&mut decoder, &sound), "block {index}");
        }

        let pauses: Vec<bool> = (0..HOLD + 3).map(|_| lane.sound(SILENT).0.pause).collect();
        assert!(pauses[..HOLD].iter().all(|pause| !pause));
        assert!(pauses[HOLD..].iter().all(|pause| *pause));
        assert_eq!(lane.take(SILENT, true).0, Flow::Go);
        assert!(lane.sent.is_empty(), "nothing more while paused");
        let (resumed, resumed_at) = lane.sound(tone(0));
        let named = (
            resumed.seq,
            resumed.capture_us,
            resumed.reset,
            resumed.pause,
        );
        let seq = (5 + HOLD + 3) as u32;
        assert_eq!(
            named,
            (seq, resumed_at as u64, true, false),
            "seq stood still"
        );

        lane.answer = SoundSent::Gone;
        let (flow, _) = lane.take(tone(1), true);
        assert_eq!(flow, Flow::Stop(direct_audio::ENDED_BY_UNSUPPORTED));
    }

    fn left_only_tone(index: usize) -> [i16; FRAME_SAMPLES] {
        let mut block = tone(index);
        for pair in block.as_chunks_mut::<2>().0 {
            pair[1] = 0;
        }
        block
    }

    fn quiet_noise(index: usize) -> [i16; FRAME_SAMPLES] {
        // Peak 24: above Silence's 16 threshold (so normal Silence does NOT pause),
        // below NarrowMonoDtx's 32 DTX floor (so narrow-link DTX DOES pause).
        let mut block = [0i16; FRAME_SAMPLES];
        for (i, sample) in block.iter_mut().enumerate() {
            *sample = if (i + index).is_multiple_of(2) {
                24
            } else {
                -24
            };
        }
        block
    }

    fn channel_rms(samples: &[f32; FRAME_SAMPLES]) -> (f32, f32) {
        let (mut l_sum, mut r_sum) = (0.0f32, 0.0f32);
        let frames = (FRAME_SAMPLES / 2) as f32;
        for pair in samples.as_chunks::<2>().0 {
            l_sum += pair[0] * pair[0];
            r_sum += pair[1] * pair[1];
        }
        ((l_sum / frames).sqrt(), (r_sum / frames).sqrt())
    }

    #[test]
    fn narrow_mono_dtx_profile_reduces_bitrate_downmixes_mono_and_pauses_on_quiet_noise() {
        use rdx_host::media_primitives::StereoPcm10ms;
        use std::sync::Mutex;

        let feed = Arc::new(AudioFeed::default());
        let policy = Arc::new(Mutex::new((
            SoundQuality::Reduced,
            SoundOpusProfile::ReducedStereo,
        )));
        let (tx, rx) = mpsc::channel();
        let worker = {
            let feed = Arc::clone(&feed);
            let policy = Arc::clone(&policy);
            thread::spawn(move || {
                let control = Control::new();
                let mut send = move |_attempt: u64, body: &[u8]| {
                    forward(body, &mut |sound| {
                        let _ = tx.send(sound);
                        SoundSent::Taken
                    })
                };
                direct_audio::run(
                    &feed,
                    &control,
                    || {
                        let (quality, profile) = *policy.lock().unwrap();
                        apply_policy(&control, quality, profile);
                        attempt(true)
                    },
                    &mut send,
                )
            })
        };

        let mut next_ts = 1_000_000i64;
        let mut publish = |samples: [i16; FRAME_SAMPLES]| {
            let block = StereoPcm10ms::new(samples, next_ts).expect("valid 10ms block");
            next_ts += BLOCK_US;
            feed.publish(block).expect("publish block");
        };
        let mut decoder = Decoder::new().expect("decoder");
        let mut pcm = [0f32; FRAME_SAMPLES];

        // 1. ReducedStereo (64 kbps): ~80 B Opus frames with Left-only stereo separation intact.
        let mut reduced_last = None;
        for i in 0..6 {
            publish(left_only_tone(i));
            let pkt = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reduced pkt");
            decoder.decode(Some(&pkt.opus), &mut pcm).expect("decode");
            reduced_last = Some((pkt, channel_rms(&pcm)));
        }
        let (reduced_pkt, (l_red, r_red)) = reduced_last.unwrap();
        assert!(
            (65..=95).contains(&reduced_pkt.opus.len()),
            "64 kbps stereo should be ~80 B, got {}",
            reduced_pkt.opus.len()
        );
        assert!(
            l_red > r_red * 4.0 && l_red > 0.05,
            "ReducedStereo must keep stereo separation (L={l_red}, R={r_red})"
        );

        // 2. Switch live to NarrowMonoDtx (28 kbps mono + DTX): no encoder reset, ~35 B frames,
        // and Left-only input downmixed to mono (L ~= R).
        *policy.lock().unwrap() = (
            SoundQuality::Reduced,
            SoundOpusProfile::NarrowMonoDtx {
                bitrate_bps: 28_000,
            },
        );
        let mut narrow_last = None;
        for i in 6..14 {
            publish(left_only_tone(i));
            let pkt = rx.recv_timeout(Duration::from_secs(2)).expect("narrow pkt");
            assert!(
                !pkt.reset,
                "switching ReducedStereo -> NarrowMonoDtx must not reset the Opus encoder"
            );
            decoder.decode(Some(&pkt.opus), &mut pcm).expect("decode");
            narrow_last = Some((pkt, channel_rms(&pcm)));
        }
        let (narrow_pkt, (l_nar, r_nar)) = narrow_last.unwrap();
        assert!(
            narrow_pkt.opus.len() <= 48,
            "NarrowMonoDtx 28 kbps should emit <= 48 B frames (~35 B), got {} B",
            narrow_pkt.opus.len()
        );
        assert!(
            r_nar > 0.03 && (l_nar - r_nar).abs() < l_nar * 0.15,
            "NarrowMonoDtx must downmix to mono (L={l_nar}, R={r_nar})"
        );

        // 3. Quiet noise (peak 24, above Silence's 16 floor) must pause after 50 ms DTX hold +
        // 3 PAUSE packets, suppress subsequent quiet blocks, and resume cleanly with RESET.
        let mut pause_count = 0usize;
        let mut last_pause_seq = None;
        for i in 0..8 {
            publish(quiet_noise(i));
            let pkt = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("dtx hangover/pause pkt");
            if pkt.pause {
                pause_count += 1;
                last_pause_seq = Some(pkt.seq);
            }
        }
        assert_eq!(
            pause_count, 3,
            "NarrowMonoDtx must enter 3-packet PAUSE after 50 ms quiet hangover"
        );
        // Publish 4 more quiet blocks (one at a time, giving the lane thread time to consume each)
        // — all 4 must be suppressed by DTX without emitting packets or advancing seq.
        for i in 8..12 {
            publish(quiet_noise(i));
            assert!(
                rx.recv_timeout(Duration::from_millis(20)).is_err(),
                "quiet block {i} after DTX pause must emit no packet"
            );
        }
        publish(left_only_tone(20));
        let resumed = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("resumed pkt");
        assert!(resumed.reset && !resumed.pause);
        assert_eq!(
            resumed.seq,
            last_pause_seq.unwrap() + 1,
            "suppressed quiet DTX blocks must not advance seq"
        );

        // 4. Switch live back to FullStereo (128 kbps): no encoder reset, ~160 B frames, stereo
        // separation restored.
        *policy.lock().unwrap() = (SoundQuality::Full, SoundOpusProfile::FullStereo);
        let mut full_last = None;
        for i in 21..27 {
            publish(left_only_tone(i));
            let pkt = rx.recv_timeout(Duration::from_secs(2)).expect("full pkt");
            assert!(
                !pkt.reset,
                "switching NarrowMonoDtx -> FullStereo must not reset the Opus encoder"
            );
            decoder.decode(Some(&pkt.opus), &mut pcm).expect("decode");
            full_last = Some((pkt, channel_rms(&pcm)));
        }
        let (full_pkt, (l_full, r_full)) = full_last.unwrap();
        assert!(
            full_pkt.opus.len() >= 140,
            "FullStereo 128 kbps should restore ~160 B frames, got {} B",
            full_pkt.opus.len()
        );
        assert!(
            l_full > r_full * 4.0 && l_full > 0.05,
            "FullStereo must restore stereo separation (L={l_full}, R={r_full})"
        );

        feed.close();
        let report = worker.join().expect("lane joined");
        assert_eq!(report.ended_by, None);
    }

    /// A capture whose stop never returns (a hung loopback close) does not hold the thread that
    /// stops the guest's sound: the stop gives up on it within its limit and goes on, and the
    /// capture is still stopped once it can be.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_capture_that_never_stops_does_not_hold_the_sounds_stop() {
        use std::sync::mpsc;
        use std::time::Duration;

        /// Far beyond the stop's limit, so that only a stop that waits for the capture misses it.
        const GENEROUS: Duration = Duration::from_secs(20);

        /// Stands in for a capture whose stop hangs until the test lets it go.
        struct Hung {
            release: mpsc::Receiver<()>,
            stopped: mpsc::Sender<()>,
        }

        impl Drop for Hung {
            fn drop(&mut self) {
                let _ = self.release.recv();
                let _ = self.stopped.send(());
            }
        }

        let (release, released) = mpsc::channel();
        let (stops, stopped) = mpsc::channel();
        let (mut sound, _feed) = GuestSound::start().expect("a lane");
        sound.keep_capture(Hung {
            release: released,
            stopped: stops,
        });
        let (returns, returned) = mpsc::channel();
        let stopping = thread::spawn(move || {
            drop(sound);
            let _ = returns.send(());
        });
        let has_returned = returned.recv_timeout(GENEROUS).is_ok();
        release.send(()).expect("the capture is still held");
        assert!(
            has_returned,
            "the stop waited for a capture that never stopped"
        );
        stopping.join().expect("no panic");
        assert!(
            stopped.recv_timeout(GENEROUS).is_ok(),
            "the capture was stopped later"
        );
    }
}
