//! The audio probe of the `development` feature: the tone challenge of
//! `scripts/audio_challenge.mjs` heard in the sound the core renders, in place of the Web
//! Audio analyser of the Electron viewer's `dev-audio-proof.ts` (the Direct audio design, §10
//! hardware checks).
//!
//! The host plays a quiet stereo sequence of six tone pairs; the sound crosses the real path
//! (host capture, Opus, the encrypted link, the buffer, the render the device calls) and the
//! detector listens for the pairs in the order they were played, in the channel they were
//! played in. The render copies the samples it just rendered into a [`Tap`], a ring of
//! atomics it fills without a lock or an allocation; this probe's own thread takes them out
//! and runs the detector, so the device callback does none of the analysis. Samples exist in
//! the ring and in the detector's two windows, and nowhere else: a record holds counts and
//! milli-fractions, never a sample, and names no device, address or key.
//!
//! The detector is `scripts/audio_detector.mjs` in Rust, rule for rule. It takes windows of
//! 2048 samples a channel; a step is heard when three windows in a row show its left tone in
//! the left channel and its right tone in the right one, each far stronger than the other
//! side's, and the steps must come in order.
//!
//! The probe is armed by `audio-probe-request.json` (`request`) and writes
//! `audio-probe-<run_id>.jsonl`: `armed` once the session's sound can play, and `done` with
//! how it ended. `scripts/latency_bench.py --audio-challenge` starts the host's playback on
//! `armed` and reads `done`.

use crate::audio::word;
use crate::facade::{AudioState, SessionState};
use crate::journal::Journal;
use crate::request::{AudioProbeRequest, AUDIO_STEPS};
use crate::shared::Shared;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Samples a channel in one analysis window.
pub(crate) const WINDOW: usize = 2048;
/// The challenge's rate: the render's own.
const SAMPLE_RATE: f64 = 48_000.0;
/// Windows in a row that make one step heard.
const WINDOWS_PER_STEP: u32 = 3;
/// A step's tone must hold this share of its channel's energy, and be this many times
/// stronger than the other side's tone in that channel.
const MIN_PURITY: f64 = 0.7;
const MIN_RATIO: f64 = 4.0;
/// A channel quieter than this (mean energy) has no tone in it.
const MIN_ENERGY: f64 = 1e-9;
/// The divisor floor of a ratio, and its cap as a number.
const RATIO_FLOOR: f64 = 1e-12;
const RATIO_CAP: f64 = 1e6;
/// Windows with no step in them, in a row, that end a run of steps.
const MAX_UNMATCHED: u32 = 12;
/// How long the sequence has to be heard once the sound can play: the Electron proof's.
const PROOF_DEADLINE: Duration = Duration::from_secs(12);
/// How long a session that presents with no sound settled is waited on before the probe says
/// there is none: the session's thread names the sound's state a turn after it presents.
const UNAVAILABLE_AFTER: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(10);
/// Interleaved samples the tap holds: one second.
const TAP_SAMPLES: usize = SAMPLE_RATE as usize * 2;

/// A sample outside -1 to 1 or not a number: not something a render makes of a tone, and
/// not something the detector measures.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invalid;

/// What the detector has heard so far (`result()` of the script's detector).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Detection {
    pub matched_steps: usize,
    pub analyzed_windows: u32,
    pub resets: u32,
    /// The least purity and channel ratio among the steps heard.
    pub min_purity: Option<f64>,
    pub min_ratio: Option<f64>,
}

impl Detection {
    pub(crate) fn is_detected(&self) -> bool {
        self.matched_steps == AUDIO_STEPS
    }
}

/// The mean energy of a window, and the energy at each of the challenge's frequencies.
struct Spectrum {
    mean_energy: f64,
    energies: [f64; 2 * AUDIO_STEPS],
}

pub(crate) struct Detector {
    /// cos and sin of one sample's angle at each frequency: step 0 left, step 0 right, ...
    rotations: [(f64, f64); 2 * AUDIO_STEPS],
    matched: usize,
    streak: u32,
    unmatched: u32,
    analyzed: u32,
    resets: u32,
    /// Purity and ratio of each step heard, by step.
    heard: [(f64, f64); AUDIO_STEPS],
    streak_purity: f64,
    streak_ratio: f64,
}

impl Detector {
    pub(crate) fn new(steps: &[(u16, u16); AUDIO_STEPS]) -> Self {
        let mut rotations = [(1.0, 0.0); 2 * AUDIO_STEPS];
        for (at, hz) in steps
            .iter()
            .flat_map(|&(left, right)| [left, right])
            .enumerate()
        {
            let angle = std::f64::consts::TAU * f64::from(hz) / SAMPLE_RATE;
            rotations[at] = (angle.cos(), angle.sin());
        }
        Self {
            rotations,
            matched: 0,
            streak: 0,
            unmatched: 0,
            analyzed: 0,
            resets: 0,
            heard: [(1.0, f64::INFINITY); AUDIO_STEPS],
            streak_purity: 1.0,
            streak_ratio: f64::INFINITY,
        }
    }

    fn spectrum(&self, window: &[f32]) -> Result<Spectrum, Invalid> {
        let mut mean_energy = 0.0;
        for &sample in window {
            if !sample.is_finite() || sample.abs() > 1.0 {
                return Err(Invalid);
            }
            mean_energy += f64::from(sample) * f64::from(sample);
        }
        mean_energy /= window.len() as f64;
        let mut energies = [0.0; 2 * AUDIO_STEPS];
        let size = window.len() as f64;
        for (energy, &(cosine_step, sine_step)) in energies.iter_mut().zip(&self.rotations) {
            // The phasor of one sample's angle, turned by it once a sample.
            let (mut cosine, mut sine, mut real, mut imaginary) = (1.0, 0.0, 0.0, 0.0);
            for &sample in window {
                let sample = f64::from(sample);
                real += sample * cosine;
                imaginary += sample * sine;
                let next = cosine * cosine_step - sine * sine_step;
                sine = sine * cosine_step + cosine * sine_step;
                cosine = next;
            }
            *energy = 2.0 * (real * real + imaginary * imaginary) / (size * size);
        }
        Ok(Spectrum {
            mean_energy,
            energies,
        })
    }

    /// The step both channels of this window show, with its purity and ratio, if any.
    fn observed(&self, channels: &[Spectrum; 2]) -> Option<(usize, f64, f64)> {
        if channels
            .iter()
            .any(|channel| channel.mean_energy < MIN_ENERGY)
        {
            return None;
        }
        (0..AUDIO_STEPS).find_map(|step| {
            let mut purity = 1.0f64;
            let mut ratio = RATIO_CAP;
            for (side, channel) in channels.iter().enumerate() {
                let own = channel.energies[step * 2 + side];
                let other = channel.energies[step * 2 + 1 - side];
                let (this_purity, this_ratio) =
                    (own / channel.mean_energy, own / other.max(RATIO_FLOOR));
                if this_purity < MIN_PURITY || this_ratio <= MIN_RATIO {
                    return None;
                }
                purity = purity.min(this_purity);
                ratio = ratio.min(this_ratio);
            }
            Some((step, purity, ratio))
        })
    }

    fn reset(&mut self) {
        if self.matched > 0 || self.streak > 0 {
            self.resets += 1;
        }
        self.matched = 0;
        self.streak = 0;
        self.unmatched = 0;
        self.streak_purity = 1.0;
        self.streak_ratio = f64::INFINITY;
    }

    /// One window of each channel, `WINDOW` samples long.
    pub(crate) fn consume(&mut self, left: &[f32], right: &[f32]) -> Result<(), Invalid> {
        debug_assert!(left.len() == WINDOW && right.len() == WINDOW);
        if self.matched == AUDIO_STEPS {
            return Ok(());
        }
        let channels = [self.spectrum(left)?, self.spectrum(right)?];
        self.analyzed += 1;
        let observed = self.observed(&channels);
        let step = observed.map(|(step, ..)| step);
        if step != Some(self.matched) {
            self.streak = 0;
            self.streak_purity = 1.0;
            self.streak_ratio = f64::INFINITY;
            // The step before, still sounding: neither a gap nor a break.
            if step.is_some() && self.matched > 0 && step == Some(self.matched - 1) {
                self.unmatched = 0;
                return Ok(());
            }
            if step.is_some() {
                self.reset();
            } else {
                self.unmatched += 1;
                if self.unmatched > MAX_UNMATCHED {
                    self.reset();
                }
            }
            if step != Some(0) {
                return Ok(());
            }
        }
        let Some((_, purity, ratio)) = observed else {
            return Ok(());
        };
        self.unmatched = 0;
        self.streak += 1;
        self.streak_purity = self.streak_purity.min(purity);
        self.streak_ratio = self.streak_ratio.min(ratio);
        if self.streak == WINDOWS_PER_STEP {
            self.heard[self.matched] = (self.streak_purity, self.streak_ratio);
            self.matched += 1;
            self.streak = 0;
            self.streak_purity = 1.0;
            self.streak_ratio = f64::INFINITY;
        }
        Ok(())
    }

    pub(crate) fn result(&self) -> Detection {
        let heard = &self.heard[..self.matched];
        let least = |value: fn(&(f64, f64)) -> f64| heard.iter().map(value).reduce(f64::min);
        Detection {
            matched_steps: self.matched,
            analyzed_windows: self.analyzed,
            resets: self.resets,
            min_purity: least(|&(purity, _)| purity),
            min_ratio: least(|&(_, ratio)| ratio),
        }
    }
}

/// The ring the render fills and the probe's thread empties: interleaved samples as the bits
/// of `f32`s in atomics, and two counters. One writer (the device's callback) and one reader
/// (the probe's thread); neither takes a lock, allocates or waits.
pub(crate) struct Tap {
    samples: Box<[AtomicU32]>,
    /// Samples ever written, and ever read.
    written: AtomicU64,
    read: AtomicU64,
    /// Calls whose samples did not fit, and were let go whole.
    overruns: AtomicU64,
}

impl Tap {
    pub(crate) fn new() -> Self {
        Self {
            samples: (0..TAP_SAMPLES).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
        }
    }

    /// The render's side. A call that does not fit is let go whole and counted, so what is
    /// read is always whole calls, in order.
    pub(crate) fn push(&self, rendered: &[f32]) {
        let (written, read) = (
            self.written.load(Ordering::Relaxed),
            self.read.load(Ordering::Acquire),
        );
        let capacity = self.samples.len() as u64;
        if written - read + rendered.len() as u64 > capacity {
            self.overruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        for (offset, sample) in rendered.iter().enumerate() {
            let at = ((written + offset as u64) % capacity) as usize;
            self.samples[at].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.written
            .store(written + rendered.len() as u64, Ordering::Release);
    }

    /// The probe's side: up to `into.len()` samples, oldest first. How many were taken.
    pub(crate) fn pop(&self, into: &mut [f32]) -> usize {
        let (read, written) = (
            self.read.load(Ordering::Relaxed),
            self.written.load(Ordering::Acquire),
        );
        let capacity = self.samples.len() as u64;
        let count = (written - read).min(into.len() as u64) as usize;
        for (offset, slot) in into[..count].iter_mut().enumerate() {
            let at = ((read + offset as u64) % capacity) as usize;
            *slot = f32::from_bits(self.samples[at].load(Ordering::Relaxed));
        }
        self.read.store(read + count as u64, Ordering::Release);
        count
    }

    pub(crate) fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }
}

/// An armed audio probe: its request, and the journal it writes.
pub(crate) struct ArmedAudioProbe {
    pub request: AudioProbeRequest,
    pub journal: Journal,
}

/// Why a run ended, as the `done` record names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    /// All six steps were heard in order.
    Detected,
    /// The sound played, and the sequence was not heard in time.
    Expired,
    /// The sound never could play: nothing was settled, it failed, or the run's time ended
    /// first.
    NotPlaying,
    /// The session settled no sound: the host does not share it, or it was not asked for.
    Unavailable,
    /// What the render made was not sound the detector measures.
    AnalysisFailed,
    SessionEnded,
}

impl Done {
    fn name(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::Expired => "expired",
            Self::NotPlaying => "not_playing",
            Self::Unavailable => "unavailable",
            Self::AnalysisFailed => "analysis_failed",
            Self::SessionEnded => "session_ended",
        }
    }
}

/// Starts the probe on a thread of its own. It ends with the run or the session, and the
/// thread is done once its `done` record is written and its journal closed: the facade holds
/// the handle so that dropping the session can wait for that.
pub(crate) fn spawn(shared: Arc<Shared>, armed: ArmedAudioProbe) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rdx-viewer-audio-probe".into())
        .spawn(move || {
            let ArmedAudioProbe { request, journal } = armed;
            let tap = Arc::new(Tap::new());
            let mut runner = Runner {
                shared,
                journal,
                detector: Detector::new(&request.steps),
                tap,
                until: Instant::now() + request.duration,
                left: [0.0; WINDOW],
                right: [0.0; WINDOW],
                pending: Vec::with_capacity(4 * WINDOW),
            };
            let done = runner.drive();
            runner.finish(done);
        })
        .ok()
}

struct Runner {
    shared: Arc<Shared>,
    journal: Journal,
    detector: Detector,
    tap: Arc<Tap>,
    /// The end of the run's time.
    until: Instant,
    left: [f32; WINDOW],
    right: [f32; WINDOW],
    /// Interleaved samples taken from the tap and not yet part of a whole window.
    pending: Vec<f32>,
}

impl Runner {
    fn is_live(&self) -> bool {
        !self.shared.is_closing()
            && !matches!(
                self.shared.state(),
                SessionState::Failed { .. } | SessionState::Ended { .. }
            )
    }

    fn drive(&mut self) -> Done {
        if !self.shared.sound.output.install_tap(self.tap.clone()) {
            return Done::NotPlaying;
        }
        if let Some(done) = self.wait_for_sound() {
            return done;
        }
        self.journal.record(
            "armed",
            json!({"audio_state": word(self.shared.sound.state())}),
        );
        self.listen()
    }

    /// Waits until the session's sound can play, taking and letting go of what the render
    /// makes meanwhile.
    fn wait_for_sound(&mut self) -> Option<Done> {
        let mut unavailable_since: Option<Instant> = None;
        loop {
            if !self.is_live() {
                return Some(Done::SessionEnded);
            }
            match self.shared.sound.state() {
                AudioState::Idle | AudioState::Playing => return None,
                AudioState::Failed { .. } => return Some(Done::NotPlaying),
                AudioState::Unavailable if self.shared.state() == SessionState::Presenting => {
                    let since = *unavailable_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= UNAVAILABLE_AFTER {
                        return Some(Done::Unavailable);
                    }
                }
                _ => unavailable_since = None,
            }
            if Instant::now() >= self.until {
                return Some(Done::NotPlaying);
            }
            self.discard();
            std::thread::sleep(POLL);
        }
    }

    fn discard(&mut self) {
        let mut sink = [0.0f32; 1024];
        while self.tap.pop(&mut sink) == sink.len() {}
    }

    /// Runs the detector on the render's output until the sequence is heard or the time for
    /// it is up.
    fn listen(&mut self) -> Done {
        let end = self.until.min(Instant::now() + PROOF_DEADLINE);
        loop {
            if let Some(done) = self.analyze() {
                return done;
            }
            if !self.is_live() {
                return Done::SessionEnded;
            }
            if Instant::now() >= end {
                return Done::Expired;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Takes what the tap holds and runs the detector on each whole window of it.
    fn analyze(&mut self) -> Option<Done> {
        let mut block = [0.0f32; 1024];
        loop {
            let taken = self.tap.pop(&mut block);
            self.pending.extend_from_slice(&block[..taken]);
            while self.pending.len() >= 2 * WINDOW {
                let (pairs, _) = self.pending[..2 * WINDOW].as_chunks::<2>();
                for (at, [left, right]) in pairs.iter().enumerate() {
                    (self.left[at], self.right[at]) = (*left, *right);
                }
                self.pending.drain(..2 * WINDOW);
                if self.detector.consume(&self.left, &self.right).is_err() {
                    return Some(Done::AnalysisFailed);
                }
                if self.detector.result().is_detected() {
                    return Some(Done::Detected);
                }
            }
            if taken < block.len() {
                return None;
            }
        }
    }

    fn finish(self, done: Done) {
        let detection = self.detector.result();
        let milli = |value: Option<f64>, limit: f64| {
            value.map(|value| (value * 1000.0).round().clamp(0.0, limit) as u64)
        };
        self.journal.record(
            "done",
            json!({
                "state": done.name(),
                "audio_state": word(self.shared.sound.state()),
                "matched_steps": detection.matched_steps,
                "analyzed_windows": detection.analyzed_windows,
                "resets": detection.resets,
                "min_purity_milli": milli(detection.min_purity, 1000.0),
                "min_channel_ratio_milli": milli(detection.min_ratio, RATIO_CAP * 1000.0),
                "overruns": self.tap.overruns(),
            }),
        );
        self.journal.finish(if done == Done::SessionEnded {
            "viewer_finished"
        } else {
            "done"
        });
    }
}

/// A journal's started fields: what is armed, in numbers.
pub(crate) fn started_fields() -> Value {
    json!({
        "config": {
            "steps": AUDIO_STEPS,
            "window": WINDOW,
            "sample_rate": SAMPLE_RATE as u32,
            "proof_ms": PROOF_DEADLINE.as_millis() as u64,
        }
    })
}

#[cfg(test)]
mod tests;
