//! Real-time zero-allocation brickwall safety peak limiter.
//!
//! Uses instantaneous attack envelope tracking with smooth exponential release
//! so transient overshoots are caught immediately without pumping or zipper noise.

#![forbid(unsafe_code)]

use crate::db_to_linear;

/// Real-time brickwall peak limiter with `-0.3 dBFS` ceiling.
#[derive(Debug, Clone)]
pub struct PeakLimiter {
    ceiling: f32,
    release_coeff: f32,
    envelope: f32,
}

impl PeakLimiter {
    /// Default safety ceiling in dBFS (`-0.3 dBFS` ≈ `0.96605` linear).
    pub const DEFAULT_CEILING_DB: f32 = -0.3;

    /// Construct a pre-configured peak limiter for `sample_rate`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let mut limiter = Self {
            ceiling: db_to_linear(Self::DEFAULT_CEILING_DB),
            release_coeff: 0.999,
            envelope: 1.0,
        };
        limiter.set_sample_rate(sample_rate);
        limiter
    }

    /// Update release time constant (`~60 ms`) when sample rate changes.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sample_rate.max(8_000.0);
        let release_samples = 0.060 * sr;
        self.release_coeff = (-1.0 / release_samples).exp();
    }

    /// Reset gain-reduction envelope back to unity (`1.0`).
    pub fn reset(&mut self) {
        self.envelope = 1.0;
    }

    /// Limit `samples` in-place when enabled. Signals within `[-ceiling, +ceiling]`
    /// with unity envelope pass through unmodified. Zero allocations.
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        let ceiling = self.ceiling;
        let release = self.release_coeff;
        let mut env = self.envelope;

        for s in samples.iter_mut() {
            let abs = s.abs();
            let target_gain = if abs > ceiling { ceiling / abs } else { 1.0 };

            if target_gain < env {
                // Fast transient catch (~0.4 ms attack to avoid hard clipping steps)
                env += 0.35 * (target_gain - env);
            } else {
                env = release * env + (1.0 - release) * target_gain;
            }

            let out = *s * env;
            *s = out.clamp(-ceiling, ceiling);
        }

        self.envelope = env;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    #[test]
    fn signals_below_ceiling_pass_at_unity() {
        let mut lim = PeakLimiter::new(48_000.0);
        let orig: Vec<f32> = (0..480)
            .map(|i| 0.5 * (TAU * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut buf = orig.clone();
        lim.process_in_place(&mut buf);
        assert_eq!(buf, orig);
    }

    #[test]
    fn hot_signal_is_clamped_below_ceiling_and_recovers() {
        let mut lim = PeakLimiter::new(48_000.0);
        let mut hot: Vec<f32> = (0..960)
            .map(|i| 2.0 * (TAU * 100.0 * i as f32 / 48_000.0).sin())
            .collect();
        lim.process_in_place(&mut hot);
        let ceil = db_to_linear(PeakLimiter::DEFAULT_CEILING_DB) + 1e-6;
        assert!(
            hot.iter().all(|s| s.abs() <= ceil),
            "limiter allowed sample above ceiling"
        );

        let mut silence = vec![0.0_f32; 48_000];
        lim.process_in_place(&mut silence);
        assert!(
            (lim.envelope - 1.0).abs() < 1e-3,
            "expected limiter envelope to recover near 1.0, got {}",
            lim.envelope
        );
    }
}
