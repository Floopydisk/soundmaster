//! Transposed Direct Form II biquad filters with Audio EQ Cookbook coefficient
//! generation and per-sample parameter ramping (de-zippering).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use wide::{f32x4, f32x8};

/// Supported parametric EQ filter topologies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterType {
    /// Bell-shaped peaking boost/cut around `freq_hz`.
    PeakingEq,
    /// Low-frequency shelving boost/cut below `freq_hz`.
    LowShelf,
    /// High-frequency shelving boost/cut above `freq_hz`.
    HighShelf,
    /// Second-order low-pass filter.
    LowPass,
    /// Second-order high-pass filter.
    HighPass,
    /// Band-reject notch filter at `freq_hz`.
    Notch,
    /// Unity passthrough (bypass).
    Bypass,
}

/// Declarative parameters for a single parametric EQ band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EqBandParams {
    pub filter_type: FilterType,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
    pub enabled: bool,
}

impl Default for EqBandParams {
    fn default() -> Self {
        Self {
            filter_type: FilterType::PeakingEq,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q: 0.707_106_77,
            enabled: false,
        }
    }
}

impl EqBandParams {
    /// Compute normalized biquad coefficients for this band at `sample_rate`.
    #[must_use]
    pub fn to_coeffs(&self, sample_rate: f32) -> BiquadCoeffs {
        if !self.enabled {
            return BiquadCoeffs::UNITY;
        }
        match self.filter_type {
            FilterType::PeakingEq | FilterType::LowShelf | FilterType::HighShelf
                if self.gain_db.abs() < 1e-3 =>
            {
                BiquadCoeffs::UNITY
            }
            FilterType::PeakingEq => {
                BiquadCoeffs::peaking_eq(sample_rate, self.freq_hz, self.gain_db, self.q)
            }
            FilterType::LowShelf => {
                BiquadCoeffs::low_shelf(sample_rate, self.freq_hz, self.gain_db, self.q)
            }
            FilterType::HighShelf => {
                BiquadCoeffs::high_shelf(sample_rate, self.freq_hz, self.gain_db, self.q)
            }
            FilterType::LowPass => BiquadCoeffs::low_pass(sample_rate, self.freq_hz, self.q),
            FilterType::HighPass => BiquadCoeffs::high_pass(sample_rate, self.freq_hz, self.q),
            FilterType::Notch => BiquadCoeffs::notch(sample_rate, self.freq_hz, self.q),
            FilterType::Bypass => BiquadCoeffs::UNITY,
        }
    }
}

/// Normalized biquad filter coefficients (`a0 = 1.0`).
///
/// Transfer function:
/// `H(z) = (b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)`
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::UNITY
    }
}

impl BiquadCoeffs {
    /// Unity passthrough coefficients (`y[n] = x[n]`).
    pub const UNITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Construct normalized coefficients from raw `(b0, b1, b2, a0, a1, a2)`.
    #[inline]
    #[must_use]
    pub fn from_raw(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        if a0.abs() < 1e-12 || !a0.is_finite() {
            return Self::UNITY;
        }
        let inv_a0 = 1.0 / a0;
        Self {
            b0: b0 * inv_a0,
            b1: b1 * inv_a0,
            b2: b2 * inv_a0,
            a1: a1 * inv_a0,
            a2: a2 * inv_a0,
        }
    }

    #[inline]
    fn clamp_freq(freq: f32, sample_rate: f32) -> f32 {
        let nyquist = (sample_rate * 0.495).max(20.0);
        freq.clamp(10.0, nyquist)
    }

    #[inline]
    fn clamp_q(q: f32) -> f32 {
        q.clamp(0.05, 30.0)
    }

    /// Audio EQ Cookbook: Peaking EQ.
    #[must_use]
    pub fn peaking_eq(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Audio EQ Cookbook: Low Shelf filter.
    #[must_use]
    pub fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Audio EQ Cookbook: High Shelf filter.
    #[must_use]
    pub fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Audio EQ Cookbook: 2nd-order Low-Pass filter.
    #[must_use]
    pub fn low_pass(sample_rate: f32, freq: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);

        let b0 = (1.0 - cos_w0) * 0.5;
        let b1 = 1.0 - cos_w0;
        let b2 = (1.0 - cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Audio EQ Cookbook: 2nd-order High-Pass filter.
    #[must_use]
    pub fn high_pass(sample_rate: f32, freq: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);

        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Audio EQ Cookbook: 1st-order Low-Pass filter embedded in biquad form
    /// (used for Linkwitz-Riley 2nd-order crossovers).
    #[must_use]
    pub fn first_order_low_pass(sample_rate: f32, freq: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let k = (PI * freq / sample_rate).tan();
        let norm = 1.0 / (1.0 + k);
        let b0 = k * norm;
        let b1 = b0;
        let a1 = (k - 1.0) * norm;
        Self {
            b0,
            b1,
            b2: 0.0,
            a1,
            a2: 0.0,
        }
    }

    /// Audio EQ Cookbook: 1st-order High-Pass filter embedded in biquad form
    /// (used for Linkwitz-Riley 2nd-order crossovers).
    #[must_use]
    pub fn first_order_high_pass(sample_rate: f32, freq: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let k = (PI * freq / sample_rate).tan();
        let norm = 1.0 / (1.0 + k);
        let b0 = norm;
        let b1 = -norm;
        let a1 = (k - 1.0) * norm;
        Self {
            b0,
            b1,
            b2: 0.0,
            a1,
            a2: 0.0,
        }
    }

    /// Audio EQ Cookbook: Band-reject Notch filter.
    #[must_use]
    pub fn notch(sample_rate: f32, freq: f32, q: f32) -> Self {
        let freq = Self::clamp_freq(freq, sample_rate);
        let q = Self::clamp_q(q);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);

        let b0 = 1.0;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// Evaluate exact linear magnitude response `|H(e^{j*w})|` at `freq_hz`.
    #[must_use]
    pub fn magnitude(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        let w = 2.0 * std::f64::consts::PI * f64::from(freq_hz) / f64::from(sample_rate);
        let cos_w = w.cos();
        let sin_w = w.sin();
        let cos_2w = (2.0 * w).cos();
        let sin_2w = (2.0 * w).sin();

        let b0 = f64::from(self.b0);
        let b1 = f64::from(self.b1);
        let b2 = f64::from(self.b2);
        let a1 = f64::from(self.a1);
        let a2 = f64::from(self.a2);

        let num_re = b0 + b1 * cos_w + b2 * cos_2w;
        let num_im = -b1 * sin_w - b2 * sin_2w;
        let den_re = 1.0 + a1 * cos_w + a2 * cos_2w;
        let den_im = -a1 * sin_w - a2 * sin_2w;

        let num_sq = num_re * num_re + num_im * num_im;
        let den_sq = (den_re * den_re + den_im * den_im).max(1e-24);
        (num_sq / den_sq).sqrt() as f32
    }

    /// Evaluate exact magnitude response in dB at `freq_hz`.
    #[must_use]
    pub fn magnitude_db(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        crate::linear_to_db(self.magnitude(freq_hz, sample_rate))
    }

    /// Linearly interpolate between `self` and `target` by `t` in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn lerp(self, target: Self, t: f32) -> Self {
        Self {
            b0: self.b0 + (target.b0 - self.b0) * t,
            b1: self.b1 + (target.b1 - self.b1) * t,
            b2: self.b2 + (target.b2 - self.b2) * t,
            a1: self.a1 + (target.a1 - self.a1) * t,
            a2: self.a2 + (target.a2 - self.a2) * t,
        }
    }
}

/// Transposed Direct Form II (TDF-II) biquad filter.
///
/// TDF-II offers superior numerical precision for `f32` audio compared to
/// Direct Form I/II, especially for low-frequency filters at high sample rates.
#[derive(Debug, Clone)]
pub struct BiquadFilter {
    coeffs: BiquadCoeffs,
    s1: f32,
    s2: f32,
}

impl Default for BiquadFilter {
    fn default() -> Self {
        Self::new(BiquadCoeffs::UNITY)
    }
}

impl BiquadFilter {
    /// Create a new biquad filter with the given normalized coefficients.
    #[must_use]
    pub fn new(coeffs: BiquadCoeffs) -> Self {
        Self {
            coeffs,
            s1: 0.0,
            s2: 0.0,
        }
    }

    /// Return the currently active coefficients.
    #[inline]
    #[must_use]
    pub fn coefficients(&self) -> BiquadCoeffs {
        self.coeffs
    }

    /// Update coefficients immediately without resetting state.
    #[inline]
    pub fn set_coefficients(&mut self, coeffs: BiquadCoeffs) {
        self.coeffs = coeffs;
    }

    /// Zero internal delay state (`s1`, `s2`).
    #[inline]
    pub fn reset(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }

    /// Return current internal TDF-II delay state `(s1, s2)`.
    #[inline]
    #[must_use]
    pub fn state(&self) -> (f32, f32) {
        (self.s1, self.s2)
    }

    /// Restore internal TDF-II delay state `(s1, s2)`.
    #[inline]
    pub fn set_state(&mut self, s1: f32, s2: f32) {
        self.s1 = s1;
        self.s2 = s2;
    }

    /// Process a single sample through TDF-II. Zero allocations.
    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let y = self.coeffs.b0.mul_add(x, self.s1);
        self.s1 = self
            .coeffs
            .b1
            .mul_add(x, (-self.coeffs.a1).mul_add(y, self.s2));
        self.s2 = self.coeffs.b2.mul_add(x, -self.coeffs.a2 * y);
        // Flush denormals to zero to avoid CPU pipeline stalls on quiet passages.
        if self.s1.abs() < 1e-25 {
            self.s1 = 0.0;
        }
        if self.s2.abs() < 1e-25 {
            self.s2 = 0.0;
        }
        y
    }

    /// Process an audio buffer in-place. Zero allocations.
    #[inline]
    pub fn process_block(&mut self, buf: &mut [f32]) {
        let BiquadCoeffs { b0, b1, b2, a1, a2 } = self.coeffs;
        let mut s1 = self.s1;
        let mut s2 = self.s2;

        for sample in buf.iter_mut() {
            let x = *sample;
            let y = b0.mul_add(x, s1);
            s1 = b1.mul_add(x, (-a1).mul_add(y, s2));
            s2 = b2.mul_add(x, -a2 * y);
            *sample = y;
        }

        self.s1 = if s1.abs() < 1e-25 { 0.0 } else { s1 };
        self.s2 = if s2.abs() < 1e-25 { 0.0 } else { s2 };
    }
}

/// De-zippered biquad filter that smoothly ramps coefficients over `ramp_samples`
/// whenever parameters change, preventing audible clicks when dragging UI sliders.
#[derive(Debug, Clone)]
pub struct SmoothedBiquad {
    filter: BiquadFilter,
    start_coeffs: BiquadCoeffs,
    target_coeffs: BiquadCoeffs,
    ramp_samples: usize,
    ramp_remaining: usize,
}

impl Default for SmoothedBiquad {
    fn default() -> Self {
        Self::new(BiquadCoeffs::UNITY, 64)
    }
}

impl SmoothedBiquad {
    /// Default coefficient ramp length in samples (~1.33 ms at 48 kHz).
    pub const DEFAULT_RAMP_SAMPLES: usize = 64;

    /// Create a smoothed biquad with initial coefficients and ramp length.
    #[must_use]
    pub fn new(initial: BiquadCoeffs, ramp_samples: usize) -> Self {
        let ramp_samples = ramp_samples.max(1);
        Self {
            filter: BiquadFilter::new(initial),
            start_coeffs: initial,
            target_coeffs: initial,
            ramp_samples,
            ramp_remaining: 0,
        }
    }

    /// Return the target coefficients.
    #[inline]
    #[must_use]
    pub fn target_coefficients(&self) -> BiquadCoeffs {
        self.target_coeffs
    }

    /// True while a parameter smoothing ramp is in progress.
    #[inline]
    #[must_use]
    pub fn is_ramping(&self) -> bool {
        self.ramp_remaining > 0
    }

    /// Borrow the underlying steady-state [`BiquadFilter`].
    #[inline]
    #[must_use]
    pub fn filter(&self) -> &BiquadFilter {
        &self.filter
    }

    /// Mutably borrow the underlying steady-state [`BiquadFilter`].
    #[inline]
    pub fn filter_mut(&mut self) -> &mut BiquadFilter {
        &mut self.filter
    }

    /// True when no ramp is running and both current and target coefficients are `UNITY`.
    #[inline]
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.ramp_remaining == 0
            && self.target_coeffs == BiquadCoeffs::UNITY
            && self.filter.coefficients() == BiquadCoeffs::UNITY
    }

    /// Schedule a smooth transition to `new_coeffs`.
    /// No-op if `new_coeffs` already equals the current target.
    #[inline]
    pub fn set_target_coefficients(&mut self, new_coeffs: BiquadCoeffs) {
        if self.target_coeffs == new_coeffs {
            return;
        }
        // Clear any stale TDF-II delay state held over while this slot was skipped at identity.
        if self.is_identity() {
            self.filter.reset();
        }
        self.start_coeffs = self.filter.coefficients();
        self.target_coeffs = new_coeffs;
        self.ramp_remaining = self.ramp_samples;
    }

    /// Snap immediately to `coeffs` without ramping (use at stream init/reset).
    #[inline]
    pub fn set_coefficients_immediate(&mut self, coeffs: BiquadCoeffs) {
        self.start_coeffs = coeffs;
        self.target_coeffs = coeffs;
        self.ramp_remaining = 0;
        self.filter.set_coefficients(coeffs);
    }

    /// Reset internal filter state and cancel any pending ramp.
    #[inline]
    pub fn reset(&mut self) {
        self.filter.reset();
        self.ramp_remaining = 0;
        self.filter.set_coefficients(self.target_coeffs);
    }

    /// Process a single sample with coefficient smoothing.
    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        if self.ramp_remaining > 0 {
            self.ramp_remaining -= 1;
            let progress = 1.0 - (self.ramp_remaining as f32 / self.ramp_samples as f32);
            let interp = if self.ramp_remaining == 0 {
                self.target_coeffs
            } else {
                self.start_coeffs.lerp(self.target_coeffs, progress)
            };
            self.filter.set_coefficients(interp);
        }
        self.filter.process_sample(x)
    }

    /// Process a block in-place: interpolates per-sample while ramping, then
    /// switches directly to the fast steady-state block loop. Zero allocations.
    #[inline]
    pub fn process_block_smoothed(&mut self, buf: &mut [f32]) {
        if self.ramp_remaining == 0 {
            self.filter.process_block(buf);
            return;
        }

        let ramp_now = self.ramp_remaining.min(buf.len());
        let (head, tail) = buf.split_at_mut(ramp_now);

        for sample in head.iter_mut() {
            *sample = self.process_sample(*sample);
        }

        if !tail.is_empty() {
            self.filter.process_block(tail);
        }
    }
}

/// SIMD 4-channel parallel TDF-II biquad bank backed by `wide::f32x4`.
///
/// Processes 4 independent audio buses/channels simultaneously with zero `unsafe`.
#[derive(Debug, Clone)]
pub struct BiquadBank4 {
    b0: f32x4,
    b1: f32x4,
    b2: f32x4,
    a1: f32x4,
    a2: f32x4,
    s1: f32x4,
    s2: f32x4,
}

impl Default for BiquadBank4 {
    fn default() -> Self {
        Self::new([BiquadCoeffs::UNITY; 4])
    }
}

impl BiquadBank4 {
    /// Construct a 4-channel SIMD biquad bank from per-lane coefficients.
    #[must_use]
    pub fn new(coeffs: [BiquadCoeffs; 4]) -> Self {
        let mut bank = Self {
            b0: f32x4::ZERO,
            b1: f32x4::ZERO,
            b2: f32x4::ZERO,
            a1: f32x4::ZERO,
            a2: f32x4::ZERO,
            s1: f32x4::ZERO,
            s2: f32x4::ZERO,
        };
        bank.set_coefficients(coeffs);
        bank
    }

    /// Update coefficients across all 4 SIMD lanes. Zero allocations.
    #[inline]
    pub fn set_coefficients(&mut self, coeffs: [BiquadCoeffs; 4]) {
        self.b0 = f32x4::new([coeffs[0].b0, coeffs[1].b0, coeffs[2].b0, coeffs[3].b0]);
        self.b1 = f32x4::new([coeffs[0].b1, coeffs[1].b1, coeffs[2].b1, coeffs[3].b1]);
        self.b2 = f32x4::new([coeffs[0].b2, coeffs[1].b2, coeffs[2].b2, coeffs[3].b2]);
        self.a1 = f32x4::new([coeffs[0].a1, coeffs[1].a1, coeffs[2].a1, coeffs[3].a1]);
        self.a2 = f32x4::new([coeffs[0].a2, coeffs[1].a2, coeffs[2].a2, coeffs[3].a2]);
    }

    /// Load TDF-II delay states `(s1, s2)` for all 4 lanes.
    #[inline]
    pub fn set_states(&mut self, s1: [f32; 4], s2: [f32; 4]) {
        self.s1 = f32x4::new(s1);
        self.s2 = f32x4::new(s2);
    }

    /// Read TDF-II delay states `(s1, s2)` across all 4 lanes.
    #[inline]
    #[must_use]
    pub fn states(&self) -> ([f32; 4], [f32; 4]) {
        (self.s1.to_array(), self.s2.to_array())
    }

    /// Zero delay states across all 4 lanes.
    #[inline]
    pub fn reset(&mut self) {
        self.s1 = f32x4::ZERO;
        self.s2 = f32x4::ZERO;
    }

    /// Process 1 sample per lane in parallel through TDF-II. Zero allocations.
    #[inline]
    pub fn process_sample_simd(&mut self, x: f32x4) -> f32x4 {
        let y = self.b0.mul_add(x, self.s1);
        self.s1 = self.b1.mul_add(x, (-self.a1).mul_add(y, self.s2));
        self.s2 = self.b2.mul_add(x, -(self.a2 * y));
        y
    }

    /// Process 4 equal-length planar buffers simultaneously in-place. Zero allocations.
    pub fn process_block_4(&mut self, chs: [&mut [f32]; 4]) {
        let [c0, c1, c2, c3] = chs;
        let frames = c0.len().min(c1.len()).min(c2.len()).min(c3.len());
        let b0 = self.b0;
        let b1 = self.b1;
        let b2 = self.b2;
        let neg_a1 = -self.a1;
        let a2 = self.a2;
        let mut s1 = self.s1;
        let mut s2 = self.s2;

        for i in 0..frames {
            let x = f32x4::new([c0[i], c1[i], c2[i], c3[i]]);
            let y = b0.mul_add(x, s1);
            s1 = b1.mul_add(x, neg_a1.mul_add(y, s2));
            s2 = b2.mul_add(x, -(a2 * y));
            let [y0, y1, y2, y3] = y.to_array();
            c0[i] = y0;
            c1[i] = y1;
            c2[i] = y2;
            c3[i] = y3;
        }

        let mut s1_arr = s1.to_array();
        let mut s2_arr = s2.to_array();
        for v in &mut s1_arr {
            if v.abs() < 1e-25 {
                *v = 0.0;
            }
        }
        for v in &mut s2_arr {
            if v.abs() < 1e-25 {
                *v = 0.0;
            }
        }
        self.s1 = f32x4::new(s1_arr);
        self.s2 = f32x4::new(s2_arr);
    }
}

/// SIMD 8-channel parallel TDF-II biquad bank backed by `wide::f32x8`.
///
/// Processes 8 independent audio buses/channels simultaneously with zero `unsafe`.
#[derive(Debug, Clone)]
pub struct BiquadBank8 {
    b0: f32x8,
    b1: f32x8,
    b2: f32x8,
    a1: f32x8,
    a2: f32x8,
    s1: f32x8,
    s2: f32x8,
}

impl Default for BiquadBank8 {
    fn default() -> Self {
        Self::new([BiquadCoeffs::UNITY; 8])
    }
}

impl BiquadBank8 {
    /// Construct an 8-channel SIMD biquad bank from per-lane coefficients.
    #[must_use]
    pub fn new(coeffs: [BiquadCoeffs; 8]) -> Self {
        let mut bank = Self {
            b0: f32x8::ZERO,
            b1: f32x8::ZERO,
            b2: f32x8::ZERO,
            a1: f32x8::ZERO,
            a2: f32x8::ZERO,
            s1: f32x8::ZERO,
            s2: f32x8::ZERO,
        };
        bank.set_coefficients(coeffs);
        bank
    }

    /// Update coefficients across all 8 SIMD lanes. Zero allocations.
    #[inline]
    pub fn set_coefficients(&mut self, coeffs: [BiquadCoeffs; 8]) {
        self.b0 = f32x8::new(std::array::from_fn(|i| coeffs[i].b0));
        self.b1 = f32x8::new(std::array::from_fn(|i| coeffs[i].b1));
        self.b2 = f32x8::new(std::array::from_fn(|i| coeffs[i].b2));
        self.a1 = f32x8::new(std::array::from_fn(|i| coeffs[i].a1));
        self.a2 = f32x8::new(std::array::from_fn(|i| coeffs[i].a2));
    }

    /// Load TDF-II delay states `(s1, s2)` for all 8 lanes.
    #[inline]
    pub fn set_states(&mut self, s1: [f32; 8], s2: [f32; 8]) {
        self.s1 = f32x8::new(s1);
        self.s2 = f32x8::new(s2);
    }

    /// Read TDF-II delay states `(s1, s2)` across all 8 lanes.
    #[inline]
    #[must_use]
    pub fn states(&self) -> ([f32; 8], [f32; 8]) {
        (self.s1.to_array(), self.s2.to_array())
    }

    /// Zero delay states across all 8 lanes.
    #[inline]
    pub fn reset(&mut self) {
        self.s1 = f32x8::ZERO;
        self.s2 = f32x8::ZERO;
    }

    /// Process 1 sample per lane in parallel through TDF-II. Zero allocations.
    #[inline]
    pub fn process_sample_simd(&mut self, x: f32x8) -> f32x8 {
        let y = self.b0.mul_add(x, self.s1);
        self.s1 = self.b1.mul_add(x, (-self.a1).mul_add(y, self.s2));
        self.s2 = self.b2.mul_add(x, -(self.a2 * y));
        y
    }

    /// Process 8 equal-length planar buffers simultaneously in-place. Zero allocations.
    pub fn process_block_8(&mut self, chs: [&mut [f32]; 8]) {
        let [c0, c1, c2, c3, c4, c5, c6, c7] = chs;
        let frames = c0
            .len()
            .min(c1.len())
            .min(c2.len())
            .min(c3.len())
            .min(c4.len())
            .min(c5.len())
            .min(c6.len())
            .min(c7.len());
        let b0 = self.b0;
        let b1 = self.b1;
        let b2 = self.b2;
        let neg_a1 = -self.a1;
        let a2 = self.a2;
        let mut s1 = self.s1;
        let mut s2 = self.s2;

        for i in 0..frames {
            let x = f32x8::new([c0[i], c1[i], c2[i], c3[i], c4[i], c5[i], c6[i], c7[i]]);
            let y = b0.mul_add(x, s1);
            s1 = b1.mul_add(x, neg_a1.mul_add(y, s2));
            s2 = b2.mul_add(x, -(a2 * y));
            let [y0, y1, y2, y3, y4, y5, y6, y7] = y.to_array();
            c0[i] = y0;
            c1[i] = y1;
            c2[i] = y2;
            c3[i] = y3;
            c4[i] = y4;
            c5[i] = y5;
            c6[i] = y6;
            c7[i] = y7;
        }

        let mut s1_arr = s1.to_array();
        let mut s2_arr = s2.to_array();
        for v in &mut s1_arr {
            if v.abs() < 1e-25 {
                *v = 0.0;
            }
        }
        for v in &mut s2_arr {
            if v.abs() < 1e-25 {
                *v = 0.0;
            }
        }
        self.s1 = f32x8::new(s1_arr);
        self.s2 = f32x8::new(s2_arr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generate_sine(freq: f32, sample_rate: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * PI * freq * i as f32 / sample_rate).sin())
            .collect()
    }

    fn rms(buf: &[f32]) -> f32 {
        let sum_sq: f32 = buf.iter().map(|s| s * s).sum();
        (sum_sq / buf.len() as f32).sqrt()
    }

    #[test]
    fn low_pass_passes_low_and_attenuates_high() {
        let sr = 48_000.0;
        let coeffs = BiquadCoeffs::low_pass(sr, 1000.0, 0.707_106_77);

        let mut lp_low = BiquadFilter::new(coeffs);
        let mut sig_low = generate_sine(100.0, sr, 4800);
        lp_low.process_block(&mut sig_low);
        // Ignore initial transient (first 1000 samples)
        let low_gain_db = crate::linear_to_db(rms(&sig_low[1000..]) / 0.707_106_77);
        assert!(
            low_gain_db.abs() < 0.5,
            "100 Hz should pass near 0 dB, got {low_gain_db} dB"
        );

        let mut lp_high = BiquadFilter::new(coeffs);
        let mut sig_high = generate_sine(10_000.0, sr, 4800);
        lp_high.process_block(&mut sig_high);
        let high_gain_db = crate::linear_to_db(rms(&sig_high[1000..]) / 0.707_106_77);
        assert!(
            high_gain_db < -20.0,
            "10 kHz should be attenuated by >20 dB, got {high_gain_db} dB"
        );
    }

    #[test]
    fn peaking_eq_boosts_center_frequency() {
        let sr = 48_000.0;
        let coeffs = BiquadCoeffs::peaking_eq(sr, 1000.0, 6.0, 1.414);
        let mut filter = BiquadFilter::new(coeffs);
        let mut sig = generate_sine(1000.0, sr, 4800);
        let in_rms = rms(&sig[1000..]);
        filter.process_block(&mut sig);
        let out_rms = rms(&sig[1000..]);
        let gain_db = 20.0 * (out_rms / in_rms).log10();
        assert!(
            (gain_db - 6.0).abs() < 0.5,
            "expected ~+6 dB boost at 1 kHz, got {gain_db} dB"
        );
        // Also verify analytic magnitude_db matches empirical measurement
        let analytic_db = coeffs.magnitude_db(1000.0, sr);
        assert!((analytic_db - 6.0).abs() < 0.1);
    }

    #[test]
    fn block_matches_sample_processing() {
        let sr = 48_000.0;
        let coeffs = BiquadCoeffs::high_shelf(sr, 4000.0, -4.5, 0.9);
        let input = generate_sine(2500.0, sr, 512);

        let mut f_sample = BiquadFilter::new(coeffs);
        let out_sample: Vec<f32> = input.iter().map(|&x| f_sample.process_sample(x)).collect();

        let mut f_block = BiquadFilter::new(coeffs);
        let mut out_block = input;
        f_block.process_block(&mut out_block);

        for (a, b) in out_sample.iter().zip(out_block.iter()) {
            assert!((a - b).abs() < 1e-6, "sample={a}, block={b}");
        }
    }

    #[test]
    fn smoothed_biquad_avoids_clicks_on_jump() {
        let sr = 48_000.0;
        let mut smooth = SmoothedBiquad::new(BiquadCoeffs::UNITY, 128);
        let mut sig = generate_sine(440.0, sr, 512);

        // Warm up at unity
        smooth.process_block_smoothed(&mut sig[..128]);
        // Abrupt +12 dB boost at 440 Hz
        smooth.set_target_coefficients(BiquadCoeffs::peaking_eq(sr, 440.0, 12.0, 1.0));
        smooth.process_block_smoothed(&mut sig[128..]);

        // Ensure no harsh discontinuity at the transition boundary
        let max_delta = sig[120..260]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_delta < 0.35,
            "smoothed transition should stay click-free, max_delta={max_delta}"
        );
    }

    #[test]
    fn flat_gain_bands_map_to_unity() {
        let sr = 48_000.0;
        for ft in [
            FilterType::PeakingEq,
            FilterType::LowShelf,
            FilterType::HighShelf,
        ] {
            for gain in [0.0_f32, 0.0009, -0.0009] {
                let p = EqBandParams {
                    filter_type: ft,
                    freq_hz: 1000.0,
                    gain_db: gain,
                    q: 1.0,
                    enabled: true,
                };
                assert_eq!(
                    p.to_coeffs(sr),
                    BiquadCoeffs::UNITY,
                    "{ft:?} at {gain} dB should map to UNITY"
                );
            }
            let active = EqBandParams {
                filter_type: ft,
                freq_hz: 1000.0,
                gain_db: 0.01,
                q: 1.0,
                enabled: true,
            };
            assert_ne!(
                active.to_coeffs(sr),
                BiquadCoeffs::UNITY,
                "{ft:?} at 0.01 dB should not be UNITY"
            );
        }

        let lp = EqBandParams {
            filter_type: FilterType::LowPass,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q: 0.707_106_77,
            enabled: true,
        };
        assert_ne!(lp.to_coeffs(sr), BiquadCoeffs::UNITY);
    }

    #[test]
    fn is_identity_lifecycle_and_reset_from_identity() {
        let sr = 48_000.0;
        let mut smooth = SmoothedBiquad::new(BiquadCoeffs::UNITY, 64);
        assert!(smooth.is_identity());

        let boost = BiquadCoeffs::peaking_eq(sr, 1000.0, 6.0, 1.0);
        smooth.set_target_coefficients(boost);
        assert!(!smooth.is_identity());

        let mut sig = generate_sine(1000.0, sr, 256);
        smooth.process_block_smoothed(&mut sig);
        assert!(!smooth.is_identity());
        assert!(smooth.filter.s1 != 0.0 || smooth.filter.s2 != 0.0);

        smooth.set_target_coefficients(BiquadCoeffs::UNITY);
        assert!(!smooth.is_identity());

        // Process fewer than 64 samples: still ramping -> not identity.
        let mut ramp_part = vec![0.1_f32; 32];
        smooth.process_block_smoothed(&mut ramp_part);
        assert!(!smooth.is_identity());

        // Finish the remaining 32 samples of the 64-sample ramp.
        smooth.process_block_smoothed(&mut ramp_part);
        assert!(smooth.is_identity());

        // Re-enabling from identity must reset stale filter state before ramping.
        smooth.set_target_coefficients(boost);
        assert_eq!(smooth.filter.s1, 0.0);
        assert_eq!(smooth.filter.s2, 0.0);
    }

    #[test]
    fn biquad_bank4_matches_scalar_filters() {
        let sr = 48_000.0;
        let coeffs = [
            BiquadCoeffs::peaking_eq(sr, 200.0, 4.5, 1.1),
            BiquadCoeffs::low_shelf(sr, 90.0, -3.0, 0.7),
            BiquadCoeffs::high_pass(sr, 120.0, 0.707_106_77),
            BiquadCoeffs::notch(sr, 1000.0, 4.0),
        ];

        let mut bank = BiquadBank4::new(coeffs);
        let mut scalars = coeffs.map(BiquadFilter::new);

        let inputs: [Vec<f32>; 4] = std::array::from_fn(|ch| {
            let f = 150.0 + (ch as f32) * 320.0;
            generate_sine(f, sr, 257)
        });
        let mut simd_bufs = inputs.clone();
        let mut scalar_bufs = inputs;

        for (f, b) in scalars.iter_mut().zip(scalar_bufs.iter_mut()) {
            f.process_block(b);
        }
        let [b0, b1, b2, b3] = &mut simd_bufs;
        bank.process_block_4([b0.as_mut_slice(), b1, b2, b3]);

        for ch in 0..4 {
            for (i, (&s, &v)) in scalar_bufs[ch].iter().zip(simd_bufs[ch].iter()).enumerate() {
                assert!(
                    (s - v).abs() < 1e-4,
                    "BiquadBank4 ch={ch} sample={i}: scalar={s}, simd={v}"
                );
            }
        }
    }

    #[test]
    fn biquad_bank8_matches_scalar_filters() {
        let sr = 48_000.0;
        let coeffs = [
            BiquadCoeffs::peaking_eq(sr, 100.0, 3.0, 1.0),
            BiquadCoeffs::peaking_eq(sr, 500.0, -4.0, 1.5),
            BiquadCoeffs::low_shelf(sr, 80.0, 5.0, 0.707),
            BiquadCoeffs::high_shelf(sr, 6000.0, -2.5, 0.8),
            BiquadCoeffs::low_pass(sr, 2500.0, 0.707),
            BiquadCoeffs::high_pass(sr, 200.0, 0.707),
            BiquadCoeffs::notch(sr, 1200.0, 5.0),
            BiquadCoeffs::UNITY,
        ];

        let mut bank = BiquadBank8::new(coeffs);
        let mut scalars = coeffs.map(BiquadFilter::new);

        let inputs: [Vec<f32>; 8] = std::array::from_fn(|ch| {
            let f = 120.0 + (ch as f32) * 240.0;
            generate_sine(f, sr, 259)
        });
        let mut simd_bufs = inputs.clone();
        let mut scalar_bufs = inputs;

        for (f, b) in scalars.iter_mut().zip(scalar_bufs.iter_mut()) {
            f.process_block(b);
        }
        let [b0, b1, b2, b3, b4, b5, b6, b7] = &mut simd_bufs;
        bank.process_block_8([b0.as_mut_slice(), b1, b2, b3, b4, b5, b6, b7]);

        for ch in 0..8 {
            for (i, (&s, &v)) in scalar_bufs[ch].iter().zip(simd_bufs[ch].iter()).enumerate() {
                assert!(
                    (s - v).abs() < 5e-5,
                    "BiquadBank8 ch={ch} sample={i}: scalar={s}, simd={v}"
                );
            }
        }
    }
}
