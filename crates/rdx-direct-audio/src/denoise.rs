//! Off-RT client-side microphone noise suppression for 48 kHz mono Float32 PCM.
//!
//! Pipeline (runs on the viewer's dedicated non-RT encoder thread right before Opus encoding):
//! 1. **85 Hz 2nd-order Butterworth high-pass filter** removes wind buffeting, handling rumble,
//!    and DC offset before the neural suppressor sees the frame.
//! 2. **Pure-Rust RNNoise (`nnnoiseless::DenoiseState`, 480-sample / 10 ms native frames)**
//!    attenuates stationary and non-stationary background noise (fans, traffic, cafe chatter,
//!    keyboard noise, wind turbulence).
//! 3. **Phase-aligned anti-voice-eating safety floor:** `DenoiseState::process_frame` outputs
//!    overlap-add synthesis aligned with the previous 480-sample input frame. Blending with the
//!    1-frame-delayed high-pass signal using a smoothed VAD hold envelope (`~250 ms` release)
//!    preserves crisp soft consonants and guarantees a voice is never suppressed into total
//!    silence, with zero comb filtering.
//! 4. **Numerical fail-safe:** any non-finite or diverging output immediately resets the neural
//!    state and passes through clean high-pass-filtered audio.

use crate::{MIC_10MS_FRAME_LEN, MIC_FRAME_LEN, SAMPLE_RATE};
use nnnoiseless::DenoiseState;
use std::f64::consts::{PI, SQRT_2};
use std::fmt;

/// Native RNNoise frame length: 480 samples = 10 ms at 48 kHz.
pub const DENOISE_HOP_LEN: usize = DenoiseState::FRAME_SIZE;

const _: () = assert!(DENOISE_HOP_LEN == MIC_10MS_FRAME_LEN);
const _: () = assert!(MIC_FRAME_LEN == 2 * DENOISE_HOP_LEN);

/// High-pass cutoff frequency in Hz: removes wind thump and DC without thinning human speech.
const WIND_HPF_CUTOFF_HZ: f64 = 85.0;
/// RNNoise expects 16-bit PCM amplitude range stored in `f32` (`[-32768.0, 32767.0]`).
const RNNOISE_SCALE: f32 = i16::MAX as f32;
const RNNOISE_INV_SCALE: f32 = 1.0 / RNNOISE_SCALE;
/// Maximum allowed output amplitude (in RNNoise units) before triggering divergence fail-safe.
const MAX_RNNOISE_ABS: f32 = 4.0 * RNNOISE_SCALE;

/// Minimum phase-aligned HPF dry floor during pure background noise (~-28 dB) so silence stays
/// natural without hard robotic gating.
const NOISE_DRY_FLOOR: f32 = 0.04;
/// Protected phase-aligned HPF dry floor during and shortly after speech (~-17 dB) so soft
/// consonants, whispers, and unusual mics can never be eaten by over-suppression.
const SPEECH_DRY_FLOOR: f32 = 0.14;
/// Fast speech envelope attack (responds in ~10 ms to consonant onset).
const SPEECH_ENV_ATTACK: f32 = 0.65;
/// Slow speech envelope release (~250 ms hold across trailing consonants and word endings).
const SPEECH_ENV_RELEASE: f32 = 0.06;
/// Subnormal flush threshold for biquad filter state.
const DENORMAL_FLUSH: f32 = 1.0e-20;

/// Error returned when a frame passed to [`MicNoiseSuppressor`] does not match 10 ms or 20 ms at
/// 48 kHz mono.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenoiseError {
    /// Expected 480 (10 ms) or 960 (20 ms) mono samples.
    BadFrameLength { got: usize },
}

impl fmt::Display for DenoiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::BadFrameLength { got } => write!(
                f,
                "noise suppressor expects {MIC_10MS_FRAME_LEN} or {MIC_FRAME_LEN} mono samples, got {got}"
            ),
        }
    }
}

impl std::error::Error for DenoiseError {}

/// Per-frame telemetry returned by [`MicNoiseSuppressor::process_in_place`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DenoiseFrameInfo {
    /// Last 10 ms hop speech probability reported by RNNoise (`0.0..=1.0`).
    pub vad_probability: f32,
    /// Smoothed speech envelope driving the anti-voice-eating floor (`0.0..=1.0`).
    pub speech_envelope: f32,
    /// True if a non-finite/diverging neural output triggered fail-safe reset & dry bypass.
    pub bypassed_on_fault: bool,
}

/// 2nd-order Butterworth high-pass biquad (Direct Form II Transposed) at 48 kHz / 85 Hz.
struct WindHpf {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl WindHpf {
    fn new() -> Self {
        let omega = 2.0 * PI * WIND_HPF_CUTOFF_HZ / f64::from(SAMPLE_RATE);
        let sin_w = omega.sin();
        let cos_w = omega.cos();
        // Butterworth Q = 1 / sqrt(2) => alpha = sin(omega) / (2 * Q) = sin(omega) / sqrt(2).
        let alpha = sin_w / SQRT_2;
        let a0 = 1.0 + alpha;
        let one_plus_cos = 1.0 + cos_w;
        Self {
            b0: (0.5 * one_plus_cos / a0) as f32,
            b1: (-one_plus_cos / a0) as f32,
            b2: (0.5 * one_plus_cos / a0) as f32,
            a1: (-2.0 * cos_w / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn process_hop(&mut self, input: &[f32], out: &mut [f32; DENOISE_HOP_LEN]) {
        for (&raw, dst) in input.iter().zip(out.iter_mut()) {
            let x = if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let y = self.b0 * x + self.z1;
            let mut z1 = self.b1 * x - self.a1 * y + self.z2;
            let mut z2 = self.b2 * x - self.a2 * y;
            if z1.abs() < DENORMAL_FLUSH || !z1.is_finite() {
                z1 = 0.0;
            }
            if z2.abs() < DENORMAL_FLUSH || !z2.is_finite() {
                z2 = 0.0;
            }
            self.z1 = z1;
            self.z2 = z2;
            *dst = if y.is_finite() {
                y.clamp(-1.0, 1.0)
            } else {
                self.reset();
                x
            };
        }
    }
}

/// Linear ramp length (~1.3 ms at 48 kHz) used when `dry_floor` changes between 10 ms hops so
/// fast noise-to-speech transitions never produce a hop-boundary step.
const DRY_FLOOR_RAMP_SAMPLES: usize = 64;

/// Stateful off-RT microphone noise suppressor (85 Hz wind HPF + RNNoise + anti-voice-eating floor).
///
/// Audio samples are never exposed in [`fmt::Debug`].
pub struct MicNoiseSuppressor {
    hpf: WindHpf,
    state: Box<DenoiseState<'static>>,
    /// Previous 10 ms high-pass-filtered frame, sample-aligned with `DenoiseState`'s overlap-add
    /// synthesis output so the dry safety floor introduces zero comb filtering.
    prev_hpf: [f32; DENOISE_HOP_LEN],
    primed: bool,
    speech_env: f32,
    last_vad: f32,
    prev_dry_floor: f32,
}

impl Default for MicNoiseSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MicNoiseSuppressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicNoiseSuppressor")
            .field("primed", &self.primed)
            .field("speech_env", &self.speech_env)
            .field("last_vad", &self.last_vad)
            .finish()
    }
}

impl MicNoiseSuppressor {
    /// Creates a fresh noise suppressor ready for 48 kHz mono 10 ms or 20 ms frames.
    pub fn new() -> Self {
        Self {
            hpf: WindHpf::new(),
            state: DenoiseState::new(),
            prev_hpf: [0.0; DENOISE_HOP_LEN],
            primed: false,
            speech_env: 0.0,
            last_vad: 0.0,
            prev_dry_floor: NOISE_DRY_FLOOR,
        }
    }

    /// Resets filter and neural state (for example on device change or after a fault).
    pub fn reset(&mut self) {
        self.hpf.reset();
        self.state = DenoiseState::new();
        self.prev_hpf.fill(0.0);
        self.primed = false;
        self.speech_env = 0.0;
        self.last_vad = 0.0;
        self.prev_dry_floor = NOISE_DRY_FLOOR;
    }

    /// Suppresses noise in-place on a 48 kHz mono frame (`480` or `960` samples, `[-1.0, 1.0]`).
    pub fn process_in_place(&mut self, pcm: &mut [f32]) -> Result<DenoiseFrameInfo, DenoiseError> {
        if pcm.len() != MIC_10MS_FRAME_LEN && pcm.len() != MIC_FRAME_LEN {
            return Err(DenoiseError::BadFrameLength { got: pcm.len() });
        }
        let mut bypassed = false;
        let (hops, _) = pcm.as_chunks_mut::<DENOISE_HOP_LEN>();
        for hop in hops {
            if self.process_hop_in_place(hop) {
                bypassed = true;
            }
        }
        Ok(DenoiseFrameInfo {
            vad_probability: self.last_vad,
            speech_envelope: self.speech_env,
            bypassed_on_fault: bypassed,
        })
    }

    fn process_hop_in_place(&mut self, hop: &mut [f32]) -> bool {
        let mut hpf_curr = [0.0f32; DENOISE_HOP_LEN];
        self.hpf.process_hop(hop, &mut hpf_curr);

        let mut rnnoise_in = [0.0f32; DENOISE_HOP_LEN];
        for (dst, &sample) in rnnoise_in.iter_mut().zip(hpf_curr.iter()) {
            *dst = sample * RNNOISE_SCALE;
        }
        let mut rnnoise_out = [0.0f32; DENOISE_HOP_LEN];
        let raw_vad = self.state.process_frame(&mut rnnoise_out, &rnnoise_in);

        let finite = raw_vad.is_finite()
            && rnnoise_out
                .iter()
                .all(|&s| s.is_finite() && s.abs() <= MAX_RNNOISE_ABS);
        if !finite {
            // Divergence fail-safe: recover cleanly and output phase-aligned dry HPF audio.
            let fallback = if self.primed { self.prev_hpf } else { hpf_curr };
            hop.copy_from_slice(&fallback);
            self.reset();
            return true;
        }

        let vad = raw_vad.clamp(0.0, 1.0);
        self.last_vad = vad;
        let alpha = if vad > self.speech_env {
            SPEECH_ENV_ATTACK
        } else {
            SPEECH_ENV_RELEASE
        };
        self.speech_env = (self.speech_env + alpha * (vad - self.speech_env)).clamp(0.0, 1.0);

        if !self.primed {
            // First 10 ms hop: RNNoise's synthesis window naturally fades in cleanly from zero.
            for (dst, &s) in hop.iter_mut().zip(rnnoise_out.iter()) {
                *dst = (s * RNNOISE_INV_SCALE).clamp(-1.0, 1.0);
            }
            self.prev_hpf = hpf_curr;
            self.primed = true;
            return false;
        }

        let target_dry_floor =
            NOISE_DRY_FLOOR + (SPEECH_DRY_FLOOR - NOISE_DRY_FLOOR) * self.speech_env;
        let start_dry_floor = self.prev_dry_floor;
        let delta = target_dry_floor - start_dry_floor;
        for i in 0..DENOISE_HOP_LEN {
            let dry_floor = if i < DRY_FLOOR_RAMP_SAMPLES {
                start_dry_floor + delta * ((i + 1) as f32 / DRY_FLOOR_RAMP_SAMPLES as f32)
            } else {
                target_dry_floor
            };
            let wet = 1.0 - dry_floor;
            let denoised = rnnoise_out[i] * RNNOISE_INV_SCALE;
            hop[i] = (wet * denoised + dry_floor * self.prev_hpf[i]).clamp(-1.0, 1.0);
        }
        self.prev_dry_floor = target_dry_floor;
        self.prev_hpf = hpf_curr;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / samples.len().max(1) as f64).sqrt() as f32
    }

    fn sine_frame(freq_hz: f32, amp: f32, start_sample: usize, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| {
                let t = (start_sample + i) as f32 / SAMPLE_RATE as f32;
                (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp
            })
            .collect()
    }

    /// Deterministic xorshift32 noise generator (no external RNG dependency).
    fn noise_frame(seed: &mut u32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|_| {
                let mut x = *seed;
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *seed = x;
                let norm = (x as f32 / u32::MAX as f32) * 2.0 - 1.0;
                norm * amp
            })
            .collect()
    }

    /// Protects core noise suppression contracts:
    /// 1. Rejects non-10ms/20ms frame sizes without mutating state.
    /// 2. Heavily attenuates 35 Hz wind rumble and broadband stationary noise.
    /// 3. Preserves phase-aligned voice-band energy so speech is never eaten into silence.
    /// 4. Handles NaN/Inf inputs safely without poisoning subsequent frames or leaking samples in Debug.
    #[test]
    fn suppressor_cuts_wind_and_noise_preserves_voice_and_recovers_from_non_finite_input() {
        let mut ns = MicNoiseSuppressor::new();
        assert_eq!(
            ns.process_in_place(&mut [0.0; 100]),
            Err(DenoiseError::BadFrameLength { got: 100 })
        );

        // 1) Low-frequency wind rumble (35 Hz, amp 0.4): 85 Hz HPF + RNNoise cut it by >15 dB.
        let mut wind_out = Vec::new();
        for frame_idx in 0..30 {
            let mut frame = sine_frame(35.0, 0.4, frame_idx * MIC_FRAME_LEN, MIC_FRAME_LEN);
            let info = ns.process_in_place(&mut frame).expect("20ms wind frame");
            assert!(!info.bypassed_on_fault);
            if frame_idx >= 10 {
                wind_out.extend_from_slice(&frame);
            }
        }
        let wind_in_rms = 0.4 / std::f32::consts::SQRT_2;
        let wind_out_rms = rms(&wind_out);
        assert!(
            wind_out_rms < wind_in_rms * 0.15,
            "35 Hz wind rumble must be strongly attenuated: in={wind_in_rms:.4}, out={wind_out_rms:.4}"
        );

        // 2) Broadband room/fan noise (1-pole pink/brown-tilted noise typical of fans, HVAC, and
        //    ambient room hiss at -30 dBFS): strongly attenuated by RNNoise while preserving voice.
        ns.reset();
        let mut seed = 0x1234_5678u32;
        let mut lp_state = 0.0f32;
        let mut noise_in_sq = 0.0f64;
        let mut noise_out_sq = 0.0f64;
        for frame_idx in 0..80 {
            let mut frame = noise_frame(&mut seed, 0.06, MIC_FRAME_LEN);
            for s in &mut frame {
                lp_state = 0.85 * lp_state + 0.15 * *s;
                *s = lp_state;
            }
            if frame_idx >= 30 {
                noise_in_sq += frame
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
            ns.process_in_place(&mut frame).expect("20ms noise frame");
            if frame_idx >= 30 {
                noise_out_sq += frame
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
        }
        let noise_ratio = (noise_out_sq / noise_in_sq).sqrt();
        assert!(
            noise_ratio < 0.25,
            "ambient fan/room noise must drop by >12 dB (ratio={noise_ratio:.3})"
        );

        // 3) Quiet harmonic voice-band signal (220 Hz + 660 Hz + 1100 Hz) must NEVER be
        //    canceled into silence (anti-voice-eating floor guarantees strong preservation).
        ns.reset();
        let mut voice_in_sq = 0.0f64;
        let mut voice_out_sq = 0.0f64;
        for frame_idx in 0..30 {
            let base = frame_idx * MIC_10MS_FRAME_LEN;
            let mut frame: Vec<f32> = (0..MIC_10MS_FRAME_LEN)
                .map(|i| {
                    let t = (base + i) as f32 / SAMPLE_RATE as f32;
                    0.06 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                        + 0.04 * (2.0 * std::f32::consts::PI * 660.0 * t).sin()
                        + 0.03 * (2.0 * std::f32::consts::PI * 1100.0 * t).sin()
                })
                .collect();
            if frame_idx >= 10 {
                voice_in_sq += frame
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
            ns.process_in_place(&mut frame).expect("10ms voice frame");
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if frame_idx >= 10 {
                voice_out_sq += frame
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
        }
        let voice_ratio = (voice_out_sq / voice_in_sq).sqrt();
        assert!(
            voice_ratio > 0.45,
            "voice-band harmonic signal must stay intelligible (ratio={voice_ratio:.3})"
        );

        // 4) Non-finite input produces finite bounded output and leaves subsequent frames clean.
        let mut poisoned = vec![f32::NAN; MIC_FRAME_LEN];
        poisoned[10] = f32::INFINITY;
        poisoned[20] = f32::NEG_INFINITY;
        ns.process_in_place(&mut poisoned).expect("poisoned frame");
        assert!(poisoned.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let mut after = sine_frame(440.0, 0.2, 0, MIC_FRAME_LEN);
        ns.process_in_place(&mut after).expect("recovery frame");
        assert!(after.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(rms(&after) > 0.02, "must recover cleanly after NaN frame");

        // Debug representation omits raw audio samples.
        let dbg = format!("{ns:?}");
        assert!(dbg.contains("MicNoiseSuppressor"));
        assert!(!dbg.contains("prev_hpf"));
    }
}
