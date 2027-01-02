//! Zero-dependency, real-time-safe acoustic echo canceller for 48 kHz mono audio
//! (Windows and Linux viewer fallback when OS APO / PipeWire echo-cancel is absent).
//!
//! Uses a 16-partition Overlap-Save Frequency-Domain Adaptive Filter (PBFDAF) with
//! 1024-point FFT and 480-sample (10 ms) blocks (160 ms echo tail, zero framing latency),
//! paired with a Geigel + normalized cross-correlation double-talk detector and a
//! zero-latency soft residual echo suppressor.

use crate::{MIC_10MS_FRAME_LEN, MIC_FRAME_LEN};
use std::f32::consts::TAU;

const FFT_LEN: usize = 1024;
const BINS: usize = FFT_LEN / 2 + 1;
const BLOCK_LEN: usize = MIC_10MS_FRAME_LEN;
const PAD_LEN: usize = FFT_LEN - 2 * BLOCK_LEN;
const PARTITIONS: usize = 16;
const CONSTRAIN_PER_BLOCK: usize = 4;

const HALF_FFT: usize = FFT_LEN / 2;
const _: () = assert!(BLOCK_LEN == 480);
const _: () = assert!(MIC_FRAME_LEN == 2 * BLOCK_LEN);
const _: () = assert!(PAD_LEN == 64);
const _: () = assert!(CONSTRAIN_PER_BLOCK.is_multiple_of(2));
const _: () = assert!(PAD_LEN.is_multiple_of(2) && BLOCK_LEN.is_multiple_of(2));

const STEP_SIZE: f32 = 0.45;
const POWER_ALPHA: f32 = 0.85;
const POWER_EPS: f32 = 1e-2;
const SUBNORMAL_FLOOR: f32 = 1e-20;
const SILENCE_ENERGY: f32 = 1e-8;
const DTD_HOLD_BLOCKS: u32 = 8;
const RES_MIN_GAIN: f32 = 0.12;
const RES_ATTACK: f32 = 0.35;
const RES_RELEASE: f32 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AecError {
    /// Block length must be 480 (10 ms) or 960 (20 ms) samples at 48 kHz.
    BlockLength,
    /// `far_end`, `near_end`, and `out` must have equal length.
    MismatchedLength,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AecStats {
    pub erle_db: f32,
    pub double_talk: bool,
    pub converged: bool,
}

#[derive(Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    #[inline]
    fn add(self, other: Self) -> Self {
        Self {
            re: self.re + other.re,
            im: self.im + other.im,
        }
    }

    #[inline]
    fn sub(self, other: Self) -> Self {
        Self {
            re: self.re - other.re,
            im: self.im - other.im,
        }
    }

    #[inline]
    fn mul(self, other: Self) -> Self {
        Self {
            re: self.re * other.re - self.im * other.im,
            im: self.re * other.im + self.im * other.re,
        }
    }

    #[inline]
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    #[inline]
    fn norm_sq(self) -> f32 {
        self.re * self.re + self.im * self.im
    }

    #[inline]
    fn is_finite(self) -> bool {
        self.re.is_finite() && self.im.is_finite()
    }

    #[inline]
    fn flush_subnormal(self) -> Self {
        Self {
            re: flush_subnormal(self.re),
            im: flush_subnormal(self.im),
        }
    }
}

struct FftTables {
    bit_rev: [u16; FFT_LEN],
    bit_rev_half: [u16; HALF_FFT],
    twiddles_fwd: [Complex; HALF_FFT],
    twiddles_inv: [Complex; HALF_FFT],
}

impl FftTables {
    fn new() -> Box<Self> {
        let mut bit_rev = [0u16; FFT_LEN];
        let bits = FFT_LEN.trailing_zeros();
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            *slot = (i.reverse_bits() >> (usize::BITS - bits)) as u16;
        }
        let mut bit_rev_half = [0u16; HALF_FFT];
        let half_bits = HALF_FFT.trailing_zeros();
        for (i, slot) in bit_rev_half.iter_mut().enumerate() {
            *slot = (i.reverse_bits() >> (usize::BITS - half_bits)) as u16;
        }
        let mut twiddles_fwd = [Complex::default(); HALF_FFT];
        let mut twiddles_inv = [Complex::default(); HALF_FFT];
        for k in 0..HALF_FFT {
            let angle = TAU * (k as f32) / (FFT_LEN as f32);
            let (s, c) = angle.sin_cos();
            twiddles_fwd[k] = Complex { re: c, im: -s };
            twiddles_inv[k] = Complex { re: c, im: s };
        }
        Box::new(Self {
            bit_rev,
            bit_rev_half,
            twiddles_fwd,
            twiddles_inv,
        })
    }

    fn transform(&self, buf: &mut [Complex; FFT_LEN], inverse: bool) {
        for (i, &rev) in self.bit_rev.iter().enumerate() {
            let j = usize::from(rev);
            if i < j {
                buf.swap(i, j);
            }
        }
        let twiddles = if inverse {
            &self.twiddles_inv
        } else {
            &self.twiddles_fwd
        };
        let mut half = 1usize;
        let mut stride = HALF_FFT;
        while half < FFT_LEN {
            let step = half * 2;
            for base in (0..FFT_LEN).step_by(step) {
                for j in 0..half {
                    let w = twiddles[j * stride];
                    let u = buf[base + j];
                    let v = buf[base + j + half].mul(w);
                    buf[base + j] = u.add(v);
                    buf[base + j + half] = u.sub(v);
                }
            }
            half = step;
            stride >>= 1;
        }
        if inverse {
            let scale = 1.0 / FFT_LEN as f32;
            for sample in buf.iter_mut() {
                sample.re *= scale;
                sample.im *= scale;
            }
        }
    }

    fn transform_half(&self, buf: &mut [Complex; HALF_FFT], inverse: bool) {
        for (i, &rev) in self.bit_rev_half.iter().enumerate() {
            let j = usize::from(rev);
            if i < j {
                buf.swap(i, j);
            }
        }
        let twiddles = if inverse {
            &self.twiddles_inv
        } else {
            &self.twiddles_fwd
        };
        let mut half = 1usize;
        let mut stride = HALF_FFT;
        while half < HALF_FFT {
            let step = half * 2;
            for base in (0..HALF_FFT).step_by(step) {
                for j in 0..half {
                    let w = twiddles[j * stride];
                    let u = buf[base + j];
                    let v = buf[base + j + half].mul(w);
                    buf[base + j] = u.add(v);
                    buf[base + j + half] = u.sub(v);
                }
            }
            half = step;
            stride >>= 1;
        }
        if inverse {
            let scale = 1.0 / HALF_FFT as f32;
            for sample in buf.iter_mut() {
                sample.re *= scale;
                sample.im *= scale;
            }
        }
    }

    fn real_fft_fwd(&self, half_buf: &mut [Complex; HALF_FFT], out: &mut [Complex; BINS]) {
        self.transform_half(half_buf, false);
        let c0 = half_buf[0];
        out[0] = Complex {
            re: c0.re + c0.im,
            im: 0.0,
        };
        out[HALF_FFT] = Complex {
            re: c0.re - c0.im,
            im: 0.0,
        };
        for k in 1..HALF_FFT {
            let c1 = half_buf[k];
            let c2 = half_buf[HALF_FFT - k];
            let even = Complex {
                re: 0.5 * (c1.re + c2.re),
                im: 0.5 * (c1.im - c2.im),
            };
            let odd = Complex {
                re: 0.5 * (c1.im + c2.im),
                im: 0.5 * (c2.re - c1.re),
            };
            out[k] = even.add(self.twiddles_fwd[k].mul(odd));
        }
    }

    fn real_fft_inv(&self, spec: &[Complex; BINS], half_buf: &mut [Complex; HALF_FFT]) {
        let x0 = spec[0].re;
        let xn = spec[HALF_FFT].re;
        half_buf[0] = Complex {
            re: 0.5 * (x0 + xn),
            im: 0.5 * (x0 - xn),
        };
        for k in 1..HALF_FFT {
            let x1 = spec[k];
            let x2 = spec[HALF_FFT - k];
            let even = Complex {
                re: 0.5 * (x1.re + x2.re),
                im: 0.5 * (x1.im - x2.im),
            };
            let diff = Complex {
                re: 0.5 * (x1.re - x2.re),
                im: 0.5 * (x1.im + x2.im),
            };
            let odd = self.twiddles_inv[k].mul(diff);
            half_buf[k] = Complex {
                re: even.re - odd.im,
                im: even.im + odd.re,
            };
        }
        self.transform_half(half_buf, true);
    }
}

struct State {
    prev_far: [f32; BLOCK_LEN],
    lin_err: [f32; BLOCK_LEN],
    far_peak_ring: [f32; PARTITIONS],
    far_energy_ring: [f32; PARTITIONS],
    x_hist: [[Complex; BINS]; PARTITIONS],
    weights: [[Complex; BINS]; PARTITIONS],
    bin_power: [f32; BINS],
    y_spec: [Complex; BINS],
    e_spec: [Complex; BINS],
    fft_buf: [Complex; FFT_LEN],
    half_buf: [Complex; HALF_FFT],
    hist_head: usize,
    constrain_cursor: usize,
    erle_smooth: f32,
    dtd_hold: u32,
    res_gain: f32,
    stats: AecStats,
}

impl State {
    fn new() -> Box<Self> {
        Box::new(Self {
            prev_far: [0.0; BLOCK_LEN],
            lin_err: [0.0; BLOCK_LEN],
            far_peak_ring: [0.0; PARTITIONS],
            far_energy_ring: [0.0; PARTITIONS],
            x_hist: [[Complex::default(); BINS]; PARTITIONS],
            weights: [[Complex::default(); BINS]; PARTITIONS],
            bin_power: [POWER_EPS; BINS],
            y_spec: [Complex::default(); BINS],
            e_spec: [Complex::default(); BINS],
            fft_buf: [Complex::default(); FFT_LEN],
            half_buf: [Complex::default(); HALF_FFT],
            hist_head: 0,
            constrain_cursor: 0,
            erle_smooth: 1.0,
            dtd_hold: 0,
            res_gain: 1.0,
            stats: AecStats::default(),
        })
    }

    fn reset(&mut self) {
        self.prev_far.fill(0.0);
        self.lin_err.fill(0.0);
        self.far_peak_ring.fill(0.0);
        self.far_energy_ring.fill(0.0);
        for row in &mut self.x_hist {
            row.fill(Complex::default());
        }
        for row in &mut self.weights {
            row.fill(Complex::default());
        }
        self.bin_power.fill(POWER_EPS);
        self.y_spec.fill(Complex::default());
        self.e_spec.fill(Complex::default());
        self.fft_buf.fill(Complex::default());
        self.half_buf.fill(Complex::default());
        self.hist_head = 0;
        self.constrain_cursor = 0;
        self.erle_smooth = 1.0;
        self.dtd_hold = 0;
        self.res_gain = 1.0;
        self.stats = AecStats::default();
    }
}

/// Real-time-safe pure-Rust acoustic echo canceller for 48 kHz mono 10 ms / 20 ms blocks.
pub struct AecProcessor {
    tables: Box<FftTables>,
    state: Box<State>,
}

impl Default for AecProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl AecProcessor {
    pub fn new() -> Self {
        Self {
            tables: FftTables::new(),
            state: State::new(),
        }
    }

    pub fn reset(&mut self) {
        self.state.reset();
    }

    pub fn stats(&self) -> AecStats {
        self.state.stats
    }

    /// Cancels `far_end` speaker echo present in `near_end` microphone PCM, writing into `out`.
    /// Accepts 480-sample (10 ms) or 960-sample (20 ms) 48 kHz mono blocks without allocating.
    pub fn process(
        &mut self,
        far_end: &[f32],
        near_end: &[f32],
        out: &mut [f32],
    ) -> Result<(), AecError> {
        if far_end.len() != near_end.len() || near_end.len() != out.len() {
            return Err(AecError::MismatchedLength);
        }
        match far_end.len() {
            BLOCK_LEN => {
                self.process_10ms(far_end, near_end, out);
                Ok(())
            }
            MIC_FRAME_LEN => {
                self.process_10ms(
                    &far_end[..BLOCK_LEN],
                    &near_end[..BLOCK_LEN],
                    &mut out[..BLOCK_LEN],
                );
                self.process_10ms(
                    &far_end[BLOCK_LEN..],
                    &near_end[BLOCK_LEN..],
                    &mut out[BLOCK_LEN..],
                );
                Ok(())
            }
            _ => Err(AecError::BlockLength),
        }
    }

    /// In-place variant of [`Self::process`].
    pub fn process_in_place(
        &mut self,
        far_end: &[f32],
        near_end: &mut [f32],
    ) -> Result<(), AecError> {
        if far_end.len() != near_end.len() {
            return Err(AecError::MismatchedLength);
        }
        match far_end.len() {
            BLOCK_LEN => {
                let mut scratch = [0.0f32; BLOCK_LEN];
                self.process_10ms(far_end, near_end, &mut scratch);
                near_end.copy_from_slice(&scratch);
                Ok(())
            }
            MIC_FRAME_LEN => {
                let mut scratch = [0.0f32; BLOCK_LEN];
                self.process_10ms(&far_end[..BLOCK_LEN], &near_end[..BLOCK_LEN], &mut scratch);
                near_end[..BLOCK_LEN].copy_from_slice(&scratch);
                self.process_10ms(&far_end[BLOCK_LEN..], &near_end[BLOCK_LEN..], &mut scratch);
                near_end[BLOCK_LEN..].copy_from_slice(&scratch);
                Ok(())
            }
            _ => Err(AecError::BlockLength),
        }
    }

    fn process_10ms(&mut self, far: &[f32], near: &[f32], out: &mut [f32]) {
        let s = &mut *self.state;
        let tables = &*self.tables;
        let pad_half = PAD_LEN / 2;
        let block_half = BLOCK_LEN / 2;
        let offset_half = pad_half + block_half;

        // Overlap-save layout: [0..PAD_LEN]=0, [PAD_LEN..PAD_LEN+BLOCK_LEN]=prev_far,
        // [PAD_LEN+BLOCK_LEN..FFT_LEN]=far. Constrained 480-tap partitions then yield exact
        // zero-latency linear convolution on [PAD_LEN+BLOCK_LEN..FFT_LEN].
        s.half_buf[..pad_half].fill(Complex::default());
        let mut far_energy = 0.0f32;
        let mut far_peak = 0.0f32;
        for m in 0..block_half {
            let i0 = 2 * m;
            let i1 = i0 + 1;
            let prev0 = sanitize(s.prev_far[i0]);
            let prev1 = sanitize(s.prev_far[i1]);
            let cur0 = sanitize(far[i0]);
            let cur1 = sanitize(far[i1]);
            s.half_buf[pad_half + m] = Complex {
                re: prev0,
                im: prev1,
            };
            s.half_buf[offset_half + m] = Complex { re: cur0, im: cur1 };
            s.prev_far[i0] = cur0;
            s.prev_far[i1] = cur1;
            far_energy += cur0 * cur0 + cur1 * cur1;
            far_peak = far_peak.max(cur0.abs()).max(cur1.abs());
        }
        far_energy /= BLOCK_LEN as f32;

        s.hist_head = (s.hist_head + PARTITIONS - 1) % PARTITIONS;
        tables.real_fft_fwd(&mut s.half_buf, &mut s.x_hist[s.hist_head]);
        s.far_peak_ring[s.hist_head] = far_peak;
        s.far_energy_ring[s.hist_head] = far_energy;

        let tail_peak = s.far_peak_ring.iter().copied().fold(0.0f32, f32::max);
        let tail_energy = s.far_energy_ring.iter().copied().fold(0.0f32, f32::max);

        s.y_spec.fill(Complex::default());
        for p in 0..PARTITIONS {
            let x_idx = (s.hist_head + p) % PARTITIONS;
            let x_row = &s.x_hist[x_idx];
            let w_row = &s.weights[p];
            for b in 0..BINS {
                s.y_spec[b] = s.y_spec[b].add(w_row[b].mul(x_row[b]));
            }
        }

        tables.real_fft_inv(&s.y_spec, &mut s.half_buf);

        let mut near_energy = 0.0f32;
        let mut echo_energy = 0.0f32;
        let mut err_energy = 0.0f32;
        let mut near_peak = 0.0f32;
        let mut dot_dy = 0.0f32;

        for m in 0..block_half {
            let pair = s.half_buf[offset_half + m];
            for (k, raw_y) in [(2 * m, pair.re), (2 * m + 1, pair.im)] {
                let d = sanitize(near[k]);
                let y = sanitize(raw_y);
                let e = flush_subnormal(d - y);
                s.lin_err[k] = e;
                out[k] = e;
                near_energy += d * d;
                echo_energy += y * y;
                err_energy += e * e;
                near_peak = near_peak.max(d.abs());
                dot_dy += d * y;
            }
        }
        near_energy /= BLOCK_LEN as f32;
        echo_energy /= BLOCK_LEN as f32;
        err_energy /= BLOCK_LEN as f32;

        // Guard against transient overshoot amplifying the microphone signal.
        let use_echo = tail_energy > SILENCE_ENERGY && err_energy <= near_energy * 1.25;
        if !use_echo {
            for i in 0..BLOCK_LEN {
                out[i] = sanitize(near[i]);
            }
        }
        let eff_err_energy = if use_echo { err_energy } else { near_energy };

        let far_active = tail_energy > SILENCE_ENERGY;
        let converged = s.erle_smooth > 2.2;
        let corr_dy = if near_energy > SILENCE_ENERGY && echo_energy > SILENCE_ENERGY {
            (dot_dy / (BLOCK_LEN as f32 * (near_energy * echo_energy).sqrt())).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        // Combine Geigel peak ratio with post-convergence residual-vs-echo energy and correlation.
        // True double-talk with a converged filter keeps positive `d`-`y` correlation and
        // `err_energy < near_energy` (while very loud speech triggers `geigel_dt`), whereas an
        // echo-path delay shift decorrelates `d` and `y` and must not lock DTD.
        let geigel_dt =
            far_active && near_peak > 1.25 * tail_peak && near_energy > 2.5 * tail_energy;
        let residual_dt = far_active
            && converged
            && err_energy < near_energy
            && near_energy > SILENCE_ENERGY * 10.0
            && (err_energy > echo_energy * 0.45
                && near_energy > echo_energy * 1.25
                && corr_dy > 0.22
                && corr_dy < 0.78);
        if geigel_dt || residual_dt {
            s.dtd_hold = DTD_HOLD_BLOCKS;
        } else if s.dtd_hold > 0 {
            s.dtd_hold -= 1;
        }
        let double_talk = s.dtd_hold > 0;

        if far_active && near_energy > SILENCE_ENERGY * 10.0 {
            if !double_talk {
                let inst_erle =
                    (near_energy / (eff_err_energy + SILENCE_ENERGY)).clamp(1.0, 1000.0);
                let next_erle = 0.9 * s.erle_smooth + 0.1 * inst_erle;
                s.erle_smooth = if next_erle.is_finite() {
                    next_erle
                } else {
                    1.0
                };
            } else if !geigel_dt && err_energy >= near_energy {
                // If `y` is actively worsening `d` without Geigel loud near-end speech, decay
                // `erle_smooth` promptly so a shifted echo path cannot stay pinned as "converged".
                let next_erle = 0.7 * s.erle_smooth + 0.3;
                s.erle_smooth = if next_erle.is_finite() {
                    next_erle
                } else {
                    1.0
                };
            }
        }

        // Adapt frequency-domain NLMS weights on the true linear error `e = d - y` (never on the
        // bypassed `out` fallback) when far-end is active and no double-talk is detected.
        if far_active && !double_talk {
            s.half_buf[..offset_half].fill(Complex::default());
            for m in 0..block_half {
                s.half_buf[offset_half + m] = Complex {
                    re: s.lin_err[2 * m],
                    im: s.lin_err[2 * m + 1],
                };
            }
            tables.real_fft_fwd(&mut s.half_buf, &mut s.e_spec);

            let mut inst_power = [0.0f32; BINS];
            for p in 0..PARTITIONS {
                let x_idx = (s.hist_head + p) % PARTITIONS;
                let x_row = &s.x_hist[x_idx];
                for b in 0..BINS {
                    inst_power[b] += x_row[b].norm_sq();
                }
            }
            for b in 0..BINS {
                let ip = inst_power[b];
                let next_power = POWER_ALPHA * s.bin_power[b] + (1.0 - POWER_ALPHA) * ip;
                s.bin_power[b] = if next_power.is_finite() {
                    next_power.max(POWER_EPS)
                } else {
                    POWER_EPS
                };
                let denom = s.bin_power[b].max(ip).max(POWER_EPS);
                let step = STEP_SIZE / denom;
                s.e_spec[b] = Complex {
                    re: s.e_spec[b].re * step,
                    im: s.e_spec[b].im * step,
                };
            }
            let mut weights_ok = true;
            for p in 0..PARTITIONS {
                let x_idx = (s.hist_head + p) % PARTITIONS;
                let x_row = &s.x_hist[x_idx];
                let w_row = &mut s.weights[p];
                for b in 0..BINS {
                    let delta = x_row[b].conj().mul(s.e_spec[b]);
                    let next = w_row[b].add(delta);
                    if !next.is_finite() {
                        weights_ok = false;
                    }
                    w_row[b] = next.flush_subnormal();
                }
            }

            // Project a slice of partitions onto causal [0..BLOCK_LEN) support each hop to prevent
            // circular wrap-around while bounding per-block FFT work.
            if weights_ok {
                for _ in 0..(CONSTRAIN_PER_BLOCK / 2) {
                    let p0 = s.constrain_cursor;
                    let p1 = (p0 + 1) % PARTITIONS;
                    s.constrain_cursor = (p0 + 2) % PARTITIONS;
                    s.fft_buf[0] = Complex {
                        re: s.weights[p0][0].re,
                        im: s.weights[p1][0].re,
                    };
                    s.fft_buf[HALF_FFT] = Complex {
                        re: s.weights[p0][BINS - 1].re,
                        im: s.weights[p1][BINS - 1].re,
                    };
                    for b in 1..HALF_FFT {
                        let a = s.weights[p0][b];
                        let c = s.weights[p1][b];
                        s.fft_buf[b] = Complex {
                            re: a.re - c.im,
                            im: a.im + c.re,
                        };
                        s.fft_buf[FFT_LEN - b] = Complex {
                            re: a.re + c.im,
                            im: c.re - a.im,
                        };
                    }
                    tables.transform(&mut s.fft_buf, true);
                    s.fft_buf[BLOCK_LEN..].fill(Complex::default());
                    tables.transform(&mut s.fft_buf, false);
                    let z0 = s.fft_buf[0];
                    let zn = s.fft_buf[HALF_FFT];
                    let w0_0 = Complex { re: z0.re, im: 0.0 };
                    let w1_0 = Complex { re: z0.im, im: 0.0 };
                    let w0_n = Complex { re: zn.re, im: 0.0 };
                    let w1_n = Complex { re: zn.im, im: 0.0 };
                    if !w0_0.is_finite()
                        || !w1_0.is_finite()
                        || !w0_n.is_finite()
                        || !w1_n.is_finite()
                    {
                        weights_ok = false;
                    }
                    s.weights[p0][0] = w0_0.flush_subnormal();
                    s.weights[p1][0] = w1_0.flush_subnormal();
                    s.weights[p0][BINS - 1] = w0_n.flush_subnormal();
                    s.weights[p1][BINS - 1] = w1_n.flush_subnormal();
                    for b in 1..HALF_FFT {
                        let z1 = s.fft_buf[b];
                        let z2 = s.fft_buf[FFT_LEN - b];
                        let w0 = Complex {
                            re: 0.5 * (z1.re + z2.re),
                            im: 0.5 * (z1.im - z2.im),
                        };
                        let w1 = Complex {
                            re: 0.5 * (z1.im + z2.im),
                            im: 0.5 * (z2.re - z1.re),
                        };
                        if !w0.is_finite() || !w1.is_finite() {
                            weights_ok = false;
                        }
                        s.weights[p0][b] = w0.flush_subnormal();
                        s.weights[p1][b] = w1.flush_subnormal();
                    }
                }
            }
            if !weights_ok {
                for row in &mut s.weights {
                    row.fill(Complex::default());
                }
                s.bin_power.fill(POWER_EPS);
                s.erle_smooth = 1.0;
                s.res_gain = 1.0;
                s.dtd_hold = 0;
            }
        }

        // Soft zero-latency residual echo suppressor: gently attenuates residual echo during
        // single-talk far-end playback while releasing immediately to unity during double-talk.
        let target_gain = if !far_active || double_talk || !use_echo {
            1.0
        } else if echo_energy > SILENCE_ENERGY * 10.0 && s.erle_smooth > 1.8 {
            let residual_share = (echo_energy * 0.25
                / (eff_err_energy + echo_energy * 0.25 + SILENCE_ENERGY))
                .clamp(0.0, 1.0);
            (1.0 - 0.88 * residual_share).clamp(RES_MIN_GAIN, 1.0)
        } else {
            1.0
        };

        let start_gain = s.res_gain;
        let alpha = if target_gain < start_gain {
            RES_ATTACK
        } else {
            RES_RELEASE
        };
        let end_gain = start_gain + alpha * (target_gain - start_gain);
        s.res_gain = end_gain;

        let step = (end_gain - start_gain) / BLOCK_LEN as f32;
        for (i, sample) in out.iter_mut().enumerate() {
            let g = start_gain + step * i as f32;
            *sample = (*sample * g).clamp(-1.0, 1.0);
        }

        let erle_db = if far_active && s.erle_smooth > 1.0 {
            10.0 * s.erle_smooth.log10()
        } else {
            0.0
        };
        s.stats = AecStats {
            erle_db,
            double_talk,
            converged: s.erle_smooth > 2.2,
        };
    }
}

#[inline]
fn flush_subnormal(v: f32) -> f32 {
    if v.abs() < SUBNORMAL_FLOOR {
        0.0
    } else {
        v
    }
}

#[inline]
fn sanitize(v: f32) -> f32 {
    if v.is_finite() {
        flush_subnormal(v.clamp(-16.0, 16.0))
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SAMPLE_RATE;

    struct Rng(u64);

    impl Rng {
        fn next_f32(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            let bits = ((self.0 >> 40) as u32) as f32 / ((1u32 << 24) as f32);
            bits * 2.0 - 1.0
        }
    }

    /// Generates a deterministic speech-like colored far-end signal (AR(2) filtered noise +
    /// voiced cadence bursts) so adaptation is exercised on realistic non-white spectra.
    fn speech_like(seed: u64, len: usize) -> Vec<f32> {
        let mut rng = Rng(seed);
        let mut out = vec![0.0f32; len];
        let (mut y1, mut y2) = (0.0f32, 0.0f32);
        for (i, sample) in out.iter_mut().enumerate() {
            let white = rng.next_f32() * 0.25;
            let colored = white + 0.65 * y1 - 0.25 * y2;
            y2 = y1;
            y1 = colored;
            let t = i as f32 / SAMPLE_RATE as f32;
            let mod_env = 0.65 + 0.35 * (TAU * 3.5 * t).sin();
            *sample = (colored * mod_env).clamp(-0.9, 0.9);
        }
        out
    }

    /// Applies a synthetic multi-tap delayed room impulse response (25 ms bulk delay + early
    /// reflections and reverberant tail spanning up to 55 ms).
    fn convolve_rir(far: &[f32]) -> Vec<f32> {
        let taps: [(usize, f32); 12] = [
            (1200, 0.52), // 25.0 ms direct acoustic path
            (1265, -0.24),
            (1340, 0.19),
            (1480, -0.15),
            (1620, 0.12),
            (1790, -0.09),
            (1960, 0.07),
            (2120, -0.05),
            (2290, 0.04),
            (2420, -0.03),
            (2550, 0.025),
            (2640, -0.018), // 55.0 ms tail
        ];
        let mut echo = vec![0.0f32; far.len()];
        for (n, dst) in echo.iter_mut().enumerate() {
            let mut sum = 0.0f32;
            for &(delay, gain) in &taps {
                if n >= delay {
                    sum += gain * far[n - delay];
                }
            }
            *dst = sum;
        }
        echo
    }

    fn energy(samples: &[f32]) -> f64 {
        samples
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / samples.len().max(1) as f64
    }

    /// Proves real acoustic echo attenuation (>= 15 dB ERLE) on a synthetic delayed multi-tap room
    /// impulse response across both 20 ms and 10 ms blocks, and verifies near-end speech is
    /// preserved during double-talk without diverging the adaptive filter.
    #[test]
    fn cancels_delayed_room_echo_and_preserves_near_end_during_double_talk() {
        let total_samples = SAMPLE_RATE as usize * 3; // 3.0 s
        let far = speech_like(0x5eed_aec1, total_samples);
        let echo = convolve_rir(&far);

        // Near-end speaker talks from 1.6 s to 2.2 s (double-talk window); pure echo before & after.
        let dt_start = (SAMPLE_RATE as usize * 16) / 10;
        let dt_end = (SAMPLE_RATE as usize * 22) / 10;
        let mut near_speech = vec![0.0f32; total_samples];
        for (i, sample) in near_speech
            .iter_mut()
            .enumerate()
            .take(dt_end)
            .skip(dt_start)
        {
            let t = i as f32 / SAMPLE_RATE as f32;
            *sample = 0.35 * (TAU * 310.0 * t).sin() + 0.18 * (TAU * 930.0 * t).sin();
        }
        let mic: Vec<f32> = echo
            .iter()
            .zip(&near_speech)
            .map(|(&e, &n)| (e + n).clamp(-1.0, 1.0))
            .collect();

        for block_len in [MIC_FRAME_LEN, MIC_10MS_FRAME_LEN] {
            let mut aec = AecProcessor::new();
            let mut out = vec![0.0f32; total_samples];
            for start in (0..total_samples).step_by(block_len) {
                let end = start + block_len;
                aec.process(&far[start..end], &mic[start..end], &mut out[start..end])
                    .expect("valid block");
            }

            // Steady-state single-talk echo window (1.0 s..1.5 s): must achieve >= 15 dB ERLE.
            let eval_start = SAMPLE_RATE as usize;
            let eval_end = (SAMPLE_RATE as usize * 15) / 10;
            let erle_pre_dt = 10.0
                * (energy(&mic[eval_start..eval_end])
                    / energy(&out[eval_start..eval_end]).max(1e-12))
                .log10();
            assert!(
                erle_pre_dt >= 15.0,
                "block_len={block_len}: expected >= 15 dB ERLE on delayed RIR, got {erle_pre_dt:.2} dB"
            );

            // Double-talk window (1.7 s..2.1 s): near-end speech must be preserved cleanly.
            let dt_eval_start = (SAMPLE_RATE as usize * 17) / 10;
            let dt_eval_end = (SAMPLE_RATE as usize * 21) / 10;
            let speech_slice = &near_speech[dt_eval_start..dt_eval_end];
            let out_dt = &out[dt_eval_start..dt_eval_end];
            let speech_e = energy(speech_slice);
            let out_dt_e = energy(out_dt);
            let corr: f64 = speech_slice
                .iter()
                .zip(out_dt)
                .map(|(&a, &b)| f64::from(a) * f64::from(b))
                .sum::<f64>()
                / (speech_slice.len() as f64 * (speech_e * out_dt_e).sqrt().max(1e-12));
            assert!(
                corr > 0.75 && out_dt_e > speech_e * 0.45,
                "block_len={block_len}: near-end speech degraded during double-talk (corr={corr:.3}, energy_ratio={:.3})",
                out_dt_e / speech_e
            );

            // Post-double-talk echo window (2.4 s..2.9 s): weights must NOT have diverged.
            let post_start = (SAMPLE_RATE as usize * 24) / 10;
            let post_end = (SAMPLE_RATE as usize * 29) / 10;
            let erle_post_dt = 10.0
                * (energy(&mic[post_start..post_end])
                    / energy(&out[post_start..post_end]).max(1e-12))
                .log10();
            assert!(
                erle_post_dt >= 15.0,
                "block_len={block_len}: filter diverged after double-talk, post-DT ERLE={erle_post_dt:.2} dB"
            );
        }
    }

    #[test]
    fn zero_far_end_passes_near_end_through_and_invalid_lengths_are_rejected() {
        let mut aec = AecProcessor::new();
        let far = [0.0f32; MIC_FRAME_LEN];
        let mut near = [0.0f32; MIC_FRAME_LEN];
        for (i, sample) in near.iter_mut().enumerate() {
            *sample = 0.4 * (TAU * 440.0 * i as f32 / SAMPLE_RATE as f32).sin();
        }
        let mut out = [0.0f32; MIC_FRAME_LEN];
        aec.process(&far, &near, &mut out).unwrap();
        for (a, b) in near.iter().zip(&out) {
            assert!((a - b).abs() < 1e-6);
        }

        assert_eq!(
            aec.process(&[0.0; 100], &[0.0; 100], &mut [0.0; 100]),
            Err(AecError::BlockLength)
        );
        assert_eq!(
            aec.process(&[0.0; MIC_FRAME_LEN], &[0.0; MIC_10MS_FRAME_LEN], &mut out),
            Err(AecError::MismatchedLength)
        );
    }

    /// Protects NLMS adaptation from positive-feedback divergence and NaN poisoning when speaker
    /// volume drops by > 53% (forcing `!use_echo`), and verifies clean re-convergence on mute,
    /// echo-delay shift, non-finite/subnormal/huge inputs, `process_in_place`, and `reset`.
    #[test]
    fn converges_cleanly_after_speaker_volume_drop_delay_shift_and_adversarial_inputs() {
        let total = SAMPLE_RATE as usize * 6; // 6.0 s
        let far = speech_like(0x5eed_d209, total);
        let base_echo = convolve_rir(&far);

        // Phase 1 (0..2 s): full echo gain 1.0 (converge).
        // Phase 2 (2..4 s): >53% speaker volume drop (1.0 -> 0.25, triggering `!use_echo`).
        // Phase 3 (4..6 s): echo path shifted +10 ms (+480 samples) at gain 0.6.
        let p2 = SAMPLE_RATE as usize * 2;
        let p3 = SAMPLE_RATE as usize * 4;
        let mut mic = vec![0.0f32; total];
        for i in 0..total {
            mic[i] = if i < p2 {
                base_echo[i]
            } else if i < p3 {
                base_echo[i] * 0.25
            } else if i >= 480 {
                base_echo[i - 480] * 0.6
            } else {
                0.0
            };
        }

        let mut aec = AecProcessor::new();
        let mut out = vec![0.0f32; total];
        for start in (0..total).step_by(MIC_FRAME_LEN) {
            let end = start + MIC_FRAME_LEN;
            aec.process(&far[start..end], &mic[start..end], &mut out[start..end])
                .expect("valid 20 ms block");
        }
        assert!(
            out.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "AEC output must stay finite and clamped"
        );
        assert!(
            aec.state
                .weights
                .iter()
                .flatten()
                .all(|w| w.re.is_finite() && w.im.is_finite()),
            "AEC weights must stay finite after >53% speaker volume drop"
        );

        let erle = |from_ms: usize, to_ms: usize| -> f64 {
            let a = (SAMPLE_RATE as usize / 1000) * from_ms;
            let b = (SAMPLE_RATE as usize / 1000) * to_ms;
            10.0 * (energy(&mic[a..b]) / energy(&out[a..b]).max(1e-12)).log10()
        };
        let erle_initial = erle(1200, 1900);
        let erle_after_drop = erle(3400, 4000);
        let erle_after_shift = erle(5200, 5900);
        assert!(
            erle_initial >= 15.0,
            "initial ERLE expected >= 15 dB, got {erle_initial:.2} dB"
        );
        assert!(
            erle_after_drop >= 14.0,
            "ERLE after >53% speaker volume drop expected >= 14 dB (must not diverge), got {erle_after_drop:.2} dB"
        );
        assert!(
            erle_after_shift >= 12.0,
            "ERLE after +10 ms echo delay shift expected >= 12 dB (must not lock DTD), got {erle_after_shift:.2} dB"
        );

        // Speaker mute (d = 0): weights must adapt down toward zero instead of freezing.
        let weight_norm_before: f32 = aec
            .state
            .weights
            .iter()
            .flatten()
            .map(|w| w.norm_sq())
            .sum();
        let silence = [0.0f32; MIC_FRAME_LEN];
        let mut muted_out = [0.0f32; MIC_FRAME_LEN];
        for start in (0..SAMPLE_RATE as usize).step_by(MIC_FRAME_LEN) {
            aec.process(&far[start..start + MIC_FRAME_LEN], &silence, &mut muted_out)
                .unwrap();
        }
        let weight_norm_after: f32 = aec
            .state
            .weights
            .iter()
            .flatten()
            .map(|w| w.norm_sq())
            .sum();
        assert!(
            weight_norm_after < weight_norm_before * 0.2,
            "speaker mute must decay weights rather than freeze (before={weight_norm_before:.3}, after={weight_norm_after:.3})"
        );

        // Adversarial inputs (NaN, ±Inf, subnormals, huge values) + process_in_place + reset + odd/zero lengths.
        assert_eq!(aec.process(&[], &[], &mut []), Err(AecError::BlockLength));
        assert_eq!(
            aec.process_in_place(&[0.0; 479], &mut [0.0; 479]),
            Err(AecError::BlockLength)
        );
        let mut bad_far = [0.0f32; MIC_FRAME_LEN];
        let mut bad_near = [0.0f32; MIC_FRAME_LEN];
        bad_far[0] = f32::NAN;
        bad_far[1] = f32::INFINITY;
        bad_far[2] = f32::NEG_INFINITY;
        bad_far[3] = 1e-40;
        bad_far[4] = 1e30;
        bad_near[0] = f32::NAN;
        bad_near[1] = f32::NEG_INFINITY;
        bad_near[2] = 1e-40;
        bad_near[3] = -1e30;
        aec.process_in_place(&bad_far, &mut bad_near).unwrap();
        assert!(bad_near.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(
            aec.state
                .bin_power
                .iter()
                .all(|&p| p.is_finite() && p >= POWER_EPS),
            "bin_power must remain >= POWER_EPS and never decay into subnormals"
        );

        // Reset restores clean convergence via process_in_place.
        aec.reset();
        let mut in_place = base_echo[..p2].to_vec();
        for start in (0..p2).step_by(MIC_10MS_FRAME_LEN) {
            let end = start + MIC_10MS_FRAME_LEN;
            aec.process_in_place(&far[start..end], &mut in_place[start..end])
                .unwrap();
        }
        let erle_reset = 10.0
            * (energy(&base_echo[SAMPLE_RATE as usize..p2])
                / energy(&in_place[SAMPLE_RATE as usize..p2]).max(1e-12))
            .log10();
        assert!(
            erle_reset >= 15.0,
            "post-reset process_in_place ERLE expected >= 15 dB, got {erle_reset:.2} dB"
        );
    }

    #[test]
    fn real_fft_and_packed_constraint_match_complex_fft() {
        let tables = FftTables::new();
        let mut rng = Rng(0x1234_5678_9abc_def0);
        let mut a_time = [0.0f32; FFT_LEN];
        let mut b_time = [0.0f32; FFT_LEN];
        for i in 0..FFT_LEN {
            a_time[i] = rng.next_f32();
            b_time[i] = rng.next_f32();
        }

        let mut full_a = [Complex::default(); FFT_LEN];
        let mut full_b = [Complex::default(); FFT_LEN];
        for i in 0..FFT_LEN {
            full_a[i] = Complex {
                re: a_time[i],
                im: 0.0,
            };
            full_b[i] = Complex {
                re: b_time[i],
                im: 0.0,
            };
        }
        tables.transform(&mut full_a, false);
        tables.transform(&mut full_b, false);

        let mut half = [Complex::default(); HALF_FFT];
        for m in 0..HALF_FFT {
            half[m] = Complex {
                re: a_time[2 * m],
                im: a_time[2 * m + 1],
            };
        }
        let mut spec_a = [Complex::default(); BINS];
        tables.real_fft_fwd(&mut half, &mut spec_a);
        for k in 0..BINS {
            assert!((spec_a[k].re - full_a[k].re).abs() < 1e-4, "bin {k} re");
            assert!((spec_a[k].im - full_a[k].im).abs() < 1e-4, "bin {k} im");
        }

        let mut half_inv = [Complex::default(); HALF_FFT];
        tables.real_fft_inv(&spec_a, &mut half_inv);
        for m in 0..HALF_FFT {
            assert!((half_inv[m].re - a_time[2 * m]).abs() < 1e-4);
            assert!((half_inv[m].im - a_time[2 * m + 1]).abs() < 1e-4);
        }

        let mut packed = [Complex::default(); FFT_LEN];
        packed[0] = Complex {
            re: full_a[0].re,
            im: full_b[0].re,
        };
        packed[HALF_FFT] = Complex {
            re: full_a[BINS - 1].re,
            im: full_b[BINS - 1].re,
        };
        for k in 1..HALF_FFT {
            let a = full_a[k];
            let b = full_b[k];
            packed[k] = Complex {
                re: a.re - b.im,
                im: a.im + b.re,
            };
            packed[FFT_LEN - k] = Complex {
                re: a.re + b.im,
                im: b.re - a.im,
            };
        }
        tables.transform(&mut packed, true);
        packed[BLOCK_LEN..].fill(Complex::default());
        tables.transform(&mut packed, false);

        tables.transform(&mut full_a, true);
        for slot in &mut full_a[..BLOCK_LEN] {
            slot.im = 0.0;
        }
        full_a[BLOCK_LEN..].fill(Complex::default());
        tables.transform(&mut full_a, false);

        tables.transform(&mut full_b, true);
        for slot in &mut full_b[..BLOCK_LEN] {
            slot.im = 0.0;
        }
        full_b[BLOCK_LEN..].fill(Complex::default());
        tables.transform(&mut full_b, false);

        assert!((packed[0].re - full_a[0].re).abs() < 1e-4);
        assert!((packed[0].im - full_b[0].re).abs() < 1e-4);
        assert!((packed[HALF_FFT].re - full_a[BINS - 1].re).abs() < 1e-4);
        assert!((packed[HALF_FFT].im - full_b[BINS - 1].re).abs() < 1e-4);
        for k in 1..HALF_FFT {
            let z1 = packed[k];
            let z2 = packed[FFT_LEN - k];
            let a = Complex {
                re: 0.5 * (z1.re + z2.re),
                im: 0.5 * (z1.im - z2.im),
            };
            let b = Complex {
                re: 0.5 * (z1.im + z2.im),
                im: 0.5 * (z2.re - z1.re),
            };
            assert!((a.re - full_a[k].re).abs() < 1e-4, "a bin {k} re");
            assert!((a.im - full_a[k].im).abs() < 1e-4, "a bin {k} im");
            assert!((b.re - full_b[k].re).abs() < 1e-4, "b bin {k} re");
            assert!((b.im - full_b[k].im).abs() < 1e-4, "b bin {k} im");
        }
    }
}
