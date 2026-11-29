//! Linkwitz-Riley (LR2, LR4, LR8) crossover filters for subwoofer / main speaker
//! management with flat summed magnitude response across the crossover frequency.

#![forbid(unsafe_code)]

use crate::biquad::{BiquadCoeffs, BiquadFilter};
use serde::{Deserialize, Serialize};
use std::f32::consts::FRAC_1_SQRT_2;

/// Linkwitz-Riley crossover slope order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrossoverOrder {
    /// 2nd-order Linkwitz-Riley (12 dB/octave): two cascaded 1st-order Butterworth filters.
    /// High-pass output is phase-inverted so `LP + HP` sums flat.
    Lr2,
    /// 4th-order Linkwitz-Riley (24 dB/octave): two cascaded 2nd-order Butterworth filters.
    /// In-phase at crossover; `LP + HP` sums completely flat.
    Lr4,
    /// 8th-order Linkwitz-Riley (48 dB/octave): two cascaded 4th-order Butterworth filters.
    /// Steep subwoofer/main separation with flat in-phase summation.
    Lr8,
}

/// Which output band of the crossover a bus should keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrossoverMode {
    /// Crossover bypassed (full-range audio).
    Bypass,
    /// Keep high-pass output (for main speakers).
    HighPass,
    /// Keep low-pass output (for subwoofer).
    LowPass,
}

/// Linkwitz-Riley crossover splitting an input signal into complementary
/// low-pass (`Sub`) and high-pass (`Mains`) bands.
#[derive(Debug, Clone)]
pub struct LinkwitzRileyCrossover {
    order: CrossoverOrder,
    crossover_freq: f32,
    sample_rate: f32,
    /// Up to 4 cascaded biquad stages for LR8 (only 2 used for LR2/LR4).
    low_stages: [BiquadFilter; 4],
    high_stages: [BiquadFilter; 4],
    num_stages: usize,
    invert_high: bool,
}

impl LinkwitzRileyCrossover {
    /// Create a new Linkwitz-Riley crossover at `crossover_freq` Hz.
    #[must_use]
    pub fn new(order: CrossoverOrder, crossover_freq: f32, sample_rate: f32) -> Self {
        let mut xo = Self {
            order,
            crossover_freq: crossover_freq.clamp(20.0, 2000.0),
            sample_rate,
            low_stages: [
                BiquadFilter::default(),
                BiquadFilter::default(),
                BiquadFilter::default(),
                BiquadFilter::default(),
            ],
            high_stages: [
                BiquadFilter::default(),
                BiquadFilter::default(),
                BiquadFilter::default(),
                BiquadFilter::default(),
            ],
            num_stages: 2,
            invert_high: false,
        };
        xo.recalculate();
        xo
    }

    /// Return current crossover order.
    #[inline]
    #[must_use]
    pub fn order(&self) -> CrossoverOrder {
        self.order
    }

    /// Return current crossover frequency in Hz.
    #[inline]
    #[must_use]
    pub fn frequency(&self) -> f32 {
        self.crossover_freq
    }

    /// Reconfigure crossover frequency and/or sample rate. Zero allocations.
    pub fn set_frequency(&mut self, freq: f32, sample_rate: f32) {
        let clamped = freq.clamp(20.0, (sample_rate * 0.45).min(2000.0));
        if (self.crossover_freq - clamped).abs() < 1e-4
            && (self.sample_rate - sample_rate).abs() < 1e-4
        {
            return;
        }
        self.crossover_freq = clamped;
        self.sample_rate = sample_rate;
        self.recalculate();
    }

    /// Reconfigure crossover order, frequency, and sample rate. Zero allocations.
    pub fn reconfigure(&mut self, order: CrossoverOrder, freq: f32, sample_rate: f32) {
        let clamped = freq.clamp(20.0, (sample_rate * 0.45).min(2000.0));
        if self.order == order
            && (self.crossover_freq - clamped).abs() < 1e-4
            && (self.sample_rate - sample_rate).abs() < 1e-4
        {
            return;
        }
        let order_changed = self.order != order;
        self.order = order;
        self.crossover_freq = clamped;
        self.sample_rate = sample_rate;
        self.recalculate();
        if order_changed {
            self.reset();
        }
    }

    /// Reset all internal filter states to zero.
    pub fn reset(&mut self) {
        for stage in &mut self.low_stages {
            stage.reset();
        }
        for stage in &mut self.high_stages {
            stage.reset();
        }
    }

    fn recalculate(&mut self) {
        let sr = self.sample_rate;
        let fc = self.crossover_freq;

        match self.order {
            CrossoverOrder::Lr2 => {
                // Two cascaded 1st-order Butterworth sections; invert HP for flat sum.
                let lp = BiquadCoeffs::first_order_low_pass(sr, fc);
                let hp = BiquadCoeffs::first_order_high_pass(sr, fc);
                self.low_stages[0].set_coefficients(lp);
                self.low_stages[1].set_coefficients(lp);
                self.high_stages[0].set_coefficients(hp);
                self.high_stages[1].set_coefficients(hp);
                self.num_stages = 2;
                self.invert_high = true;
            }
            CrossoverOrder::Lr4 => {
                // Two cascaded 2nd-order Butterworth sections (Q = 1/sqrt(2)).
                let lp = BiquadCoeffs::low_pass(sr, fc, FRAC_1_SQRT_2);
                let hp = BiquadCoeffs::high_pass(sr, fc, FRAC_1_SQRT_2);
                self.low_stages[0].set_coefficients(lp);
                self.low_stages[1].set_coefficients(lp);
                self.high_stages[0].set_coefficients(hp);
                self.high_stages[1].set_coefficients(hp);
                self.num_stages = 2;
                self.invert_high = false;
            }
            CrossoverOrder::Lr8 => {
                // Two cascaded 4th-order Butterworth sections:
                // 4th-order Butterworth Q values: 1/(2*cos(pi/8)) = 0.5411961 and 1/(2*cos(3*pi/8)) = 1.3065630
                const Q1: f32 = 0.541_196_1;
                const Q2: f32 = 1.306_563;
                let lp1 = BiquadCoeffs::low_pass(sr, fc, Q1);
                let lp2 = BiquadCoeffs::low_pass(sr, fc, Q2);
                let hp1 = BiquadCoeffs::high_pass(sr, fc, Q1);
                let hp2 = BiquadCoeffs::high_pass(sr, fc, Q2);
                self.low_stages[0].set_coefficients(lp1);
                self.low_stages[1].set_coefficients(lp2);
                self.low_stages[2].set_coefficients(lp1);
                self.low_stages[3].set_coefficients(lp2);
                self.high_stages[0].set_coefficients(hp1);
                self.high_stages[1].set_coefficients(hp2);
                self.high_stages[2].set_coefficients(hp1);
                self.high_stages[3].set_coefficients(hp2);
                self.num_stages = 4;
                self.invert_high = false;
            }
        }
    }

    /// Process a single sample and return `(low_pass, high_pass)`. Zero allocations.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> (f32, f32) {
        let mut low = input;
        let mut high = input;
        for i in 0..self.num_stages {
            low = self.low_stages[i].process_sample(low);
            high = self.high_stages[i].process_sample(high);
        }
        if self.invert_high {
            high = -high;
        }
        (low, high)
    }

    /// Process a block into separate `low_out` and `high_out` buffers. Zero allocations.
    pub fn process_block(&mut self, input: &[f32], low_out: &mut [f32], high_out: &mut [f32]) {
        let len = input.len().min(low_out.len()).min(high_out.len());
        low_out[..len].copy_from_slice(&input[..len]);
        high_out[..len].copy_from_slice(&input[..len]);

        for i in 0..self.num_stages {
            self.low_stages[i].process_block(&mut low_out[..len]);
            self.high_stages[i].process_block(&mut high_out[..len]);
        }

        if self.invert_high {
            for s in &mut high_out[..len] {
                *s = -*s;
            }
        }
    }

    /// Process an audio buffer in-place, keeping only the band selected by `mode`.
    /// Zero allocations.
    pub fn process_in_place(&mut self, buf: &mut [f32], mode: CrossoverMode) {
        match mode {
            CrossoverMode::Bypass => {}
            CrossoverMode::LowPass => {
                for i in 0..self.num_stages {
                    self.low_stages[i].process_block(buf);
                }
            }
            CrossoverMode::HighPass => {
                for i in 0..self.num_stages {
                    self.high_stages[i].process_block(buf);
                }
                if self.invert_high {
                    for s in buf.iter_mut() {
                        *s = -*s;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    fn sine(freq: f32, sr: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * PI * freq * i as f32 / sr).sin())
            .collect()
    }

    fn rms(buf: &[f32]) -> f32 {
        let sum_sq: f32 = buf.iter().map(|s| s * s).sum();
        (sum_sq / buf.len() as f32).sqrt()
    }

    #[test]
    fn lr4_splits_40hz_and_200hz_cleanly() {
        let sr = 48_000.0;
        let mut xo = LinkwitzRileyCrossover::new(CrossoverOrder::Lr4, 80.0, sr);
        let len = 24_000;
        let sig_40 = sine(40.0, sr, len);
        let mut low = vec![0.0; len];
        let mut high = vec![0.0; len];

        xo.process_block(&sig_40, &mut low, &mut high);
        let in_rms = rms(&sig_40[8000..]);
        let low_db = 20.0 * (rms(&low[8000..]) / in_rms).log10();
        let high_db = 20.0 * (rms(&high[8000..]) / in_rms).log10();
        assert!(
            low_db > -3.0,
            "40 Hz low output should be > -3 dB, got {low_db}"
        );
        assert!(
            high_db < -18.0,
            "40 Hz high output should be heavily attenuated, got {high_db}"
        );

        xo.reset();
        let sig_200 = sine(200.0, sr, len);
        xo.process_block(&sig_200, &mut low, &mut high);
        let in_rms = rms(&sig_200[8000..]);
        let low_db = 20.0 * (rms(&low[8000..]) / in_rms).log10();
        let high_db = 20.0 * (rms(&high[8000..]) / in_rms).log10();
        assert!(
            high_db > -3.0,
            "200 Hz high output should be > -3 dB, got {high_db}"
        );
        assert!(
            low_db < -24.0,
            "200 Hz low output should be heavily attenuated, got {low_db}"
        );
    }

    #[test]
    fn lr4_and_lr2_and_lr8_sum_flat_at_crossover() {
        let sr = 48_000.0;
        let fc = 80.0;
        let len = 32_000;
        let sig = sine(fc, sr, len);
        let in_rms = rms(&sig[12_000..]);

        for order in [
            CrossoverOrder::Lr2,
            CrossoverOrder::Lr4,
            CrossoverOrder::Lr8,
        ] {
            let mut xo = LinkwitzRileyCrossover::new(order, fc, sr);
            let mut low = vec![0.0; len];
            let mut high = vec![0.0; len];
            xo.process_block(&sig, &mut low, &mut high);

            let summed: Vec<f32> = low[12_000..]
                .iter()
                .zip(high[12_000..].iter())
                .map(|(l, h)| l + h)
                .collect();
            let sum_db = 20.0 * (rms(&summed) / in_rms).log10();
            assert!(
                sum_db.abs() < 0.25,
                "{order:?} LP+HP should sum to 0 dB at crossover, got {sum_db} dB"
            );
        }
    }

    #[test]
    fn block_matches_sample_processing() {
        let sr = 48_000.0;
        let sig = sine(120.0, sr, 512);
        let mut xo_sample = LinkwitzRileyCrossover::new(CrossoverOrder::Lr4, 100.0, sr);
        let mut low_s = Vec::with_capacity(sig.len());
        let mut high_s = Vec::with_capacity(sig.len());
        for &x in &sig {
            let (l, h) = xo_sample.process_sample(x);
            low_s.push(l);
            high_s.push(h);
        }

        let mut xo_block = LinkwitzRileyCrossover::new(CrossoverOrder::Lr4, 100.0, sr);
        let mut low_b = vec![0.0; sig.len()];
        let mut high_b = vec![0.0; sig.len()];
        xo_block.process_block(&sig, &mut low_b, &mut high_b);

        for i in 0..sig.len() {
            assert!((low_s[i] - low_b[i]).abs() < 1e-6);
            assert!((high_s[i] - high_b[i]).abs() < 1e-6);
        }
    }
}
