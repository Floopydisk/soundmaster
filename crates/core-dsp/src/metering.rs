//! Lock-free atomic peak & RMS level meters for audio-to-UI telemetry.

#![forbid(unsafe_code)]

use crate::linear_to_db;
use std::sync::atomic::{AtomicU32, Ordering};

/// Lock-free peak and exponential RMS level meter.
///
/// The audio thread calls [`LevelMeter::update`] without locking or allocating;
/// the UI/IPC thread calls `read_*` concurrently via relaxed atomics.
#[derive(Debug)]
pub struct LevelMeter {
    peak_bits: AtomicU32,
    rms_bits: AtomicU32,
    /// Running mean-square energy accumulator (audio thread only).
    rms_energy: f32,
    /// Per-sample smoothing factor derived from the RMS integration time constant.
    alpha: f32,
}

impl Clone for LevelMeter {
    fn clone(&self) -> Self {
        Self {
            peak_bits: AtomicU32::new(self.peak_bits.load(Ordering::Relaxed)),
            rms_bits: AtomicU32::new(self.rms_bits.load(Ordering::Relaxed)),
            rms_energy: self.rms_energy,
            alpha: self.alpha,
        }
    }
}

impl Default for LevelMeter {
    fn default() -> Self {
        Self::new(48_000.0, 0.300)
    }
}

impl LevelMeter {
    /// Construct a level meter with `sample_rate` and RMS time constant `tau_seconds`
    /// (typically `0.300` s = 300 ms).
    #[must_use]
    pub fn new(sample_rate: f32, tau_seconds: f32) -> Self {
        let tau = tau_seconds.max(0.005);
        let alpha = 1.0 - (-1.0 / (sample_rate.max(1.0) * tau)).exp();
        Self {
            peak_bits: AtomicU32::new(0.0_f32.to_bits()),
            rms_bits: AtomicU32::new(0.0_f32.to_bits()),
            rms_energy: 0.0,
            alpha,
        }
    }

    /// Update time constant after a sample rate change.
    pub fn set_sample_rate(&mut self, sample_rate: f32, tau_seconds: f32) {
        let tau = tau_seconds.max(0.005);
        self.alpha = 1.0 - (-1.0 / (sample_rate.max(1.0) * tau)).exp();
    }

    /// Reset meter readings to silence.
    pub fn reset(&mut self) {
        self.rms_energy = 0.0;
        self.peak_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.rms_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
    }

    /// Audio-thread update over an audio block. Zero allocations, lock-free.
    #[inline]
    pub fn update(&mut self, buf: &[f32]) {
        let mut peak = 0.0_f32;
        let mut energy = self.rms_energy;
        let alpha = self.alpha;
        let one_minus_alpha = 1.0 - alpha;

        for &sample in buf {
            let abs = sample.abs();
            if abs > peak {
                peak = abs;
            }
            energy = alpha * (sample * sample) + one_minus_alpha * energy;
        }

        if energy < 1e-24 {
            energy = 0.0;
        }
        self.rms_energy = energy;

        self.peak_bits.store(peak.to_bits(), Ordering::Relaxed);
        self.rms_bits
            .store(energy.sqrt().to_bits(), Ordering::Relaxed);
    }

    /// Read instantaneous block peak in linear amplitude `[0.0, ∞)`.
    #[inline]
    #[must_use]
    pub fn read_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    /// Read smoothed RMS level in linear amplitude `[0.0, ∞)`.
    #[inline]
    #[must_use]
    pub fn read_rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    /// Read block peak in dBFS, clamped to `-120.0` dB.
    #[inline]
    #[must_use]
    pub fn read_peak_db(&self) -> f32 {
        linear_to_db(self.read_peak())
    }

    /// Read smoothed RMS level in dBFS, clamped to `-120.0` dB.
    #[inline]
    #[must_use]
    pub fn read_rms_db(&self) -> f32 {
        linear_to_db(self.read_rms())
    }
}

/// Wrapper adding configurable peak-hold and smooth ballistic decay to [`LevelMeter`].
#[derive(Debug)]
pub struct PeakHoldMeter {
    meter: LevelMeter,
    held_peak_bits: AtomicU32,
    hold_duration_sec: f32,
    decay_db_per_sec: f32,
    hold_elapsed_sec: f32,
    held_peak_linear: f32,
}

impl Clone for PeakHoldMeter {
    fn clone(&self) -> Self {
        Self {
            meter: self.meter.clone(),
            held_peak_bits: AtomicU32::new(self.held_peak_bits.load(Ordering::Relaxed)),
            hold_duration_sec: self.hold_duration_sec,
            decay_db_per_sec: self.decay_db_per_sec,
            hold_elapsed_sec: self.hold_elapsed_sec,
            held_peak_linear: self.held_peak_linear,
        }
    }
}

impl PeakHoldMeter {
    /// Construct a peak-hold meter (default hold = 2.0 s, decay = 20 dB/s).
    #[must_use]
    pub fn new(sample_rate: f32, hold_duration_sec: f32, decay_db_per_sec: f32) -> Self {
        Self {
            meter: LevelMeter::new(sample_rate, 0.300),
            held_peak_bits: AtomicU32::new(0.0_f32.to_bits()),
            hold_duration_sec: hold_duration_sec.max(0.0),
            decay_db_per_sec: decay_db_per_sec.max(1.0),
            hold_elapsed_sec: 0.0,
            held_peak_linear: 0.0,
        }
    }

    /// Update underlying meter and peak-hold ballistics on the audio thread.
    #[inline]
    pub fn update_block(&mut self, buf: &[f32], sample_rate: f32) {
        self.meter.update(buf);
        self.update_hold(buf.len(), sample_rate);
    }

    /// Advance peak-hold state for `block_size` samples at `sample_rate`.
    #[inline]
    pub fn update_hold(&mut self, block_size: usize, sample_rate: f32) {
        let current_peak = self.meter.read_peak();
        let dt = block_size as f32 / sample_rate.max(1.0);

        if current_peak >= self.held_peak_linear {
            self.held_peak_linear = current_peak;
            self.hold_elapsed_sec = 0.0;
        } else {
            self.hold_elapsed_sec += dt;
            if self.hold_elapsed_sec > self.hold_duration_sec {
                let decay_factor = crate::db_to_linear(-self.decay_db_per_sec * dt);
                self.held_peak_linear *= decay_factor;
                if self.held_peak_linear < 1e-6 {
                    self.held_peak_linear = 0.0;
                }
            }
        }

        self.held_peak_bits
            .store(self.held_peak_linear.to_bits(), Ordering::Relaxed);
    }

    /// Access the underlying instantaneous [`LevelMeter`].
    #[inline]
    #[must_use]
    pub fn meter(&self) -> &LevelMeter {
        &self.meter
    }

    /// Read held peak in linear amplitude.
    #[inline]
    #[must_use]
    pub fn read_held_peak(&self) -> f32 {
        f32::from_bits(self.held_peak_bits.load(Ordering::Relaxed))
    }

    /// Read held peak in dBFS.
    #[inline]
    #[must_use]
    pub fn read_held_peak_db(&self) -> f32 {
        linear_to_db(self.read_held_peak())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn silence_reads_zero_and_floor_db() {
        let mut meter = LevelMeter::new(48_000.0, 0.3);
        let silence = [0.0_f32; 512];
        meter.update(&silence);
        assert_eq!(meter.read_peak(), 0.0);
        assert_eq!(meter.read_rms(), 0.0);
        assert_eq!(meter.read_peak_db(), -120.0);
        assert_eq!(meter.read_rms_db(), -120.0);
    }

    #[test]
    fn full_scale_sine_converges_to_expected_peak_and_rms() {
        let sr = 48_000.0;
        let mut meter = LevelMeter::new(sr, 0.05); // 50 ms tau for fast convergence in test
        let sine: Vec<f32> = (0..480)
            .map(|i| (2.0 * PI * 1000.0 * i as f32 / sr).sin())
            .collect();

        for _ in 0..40 {
            meter.update(&sine);
        }

        assert!((meter.read_peak() - 1.0).abs() < 1e-3);
        assert!(
            (meter.read_rms() - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "RMS={}, expected ~0.707",
            meter.read_rms()
        );
    }

    #[test]
    fn db_conversion_half_amplitude() {
        let mut meter = LevelMeter::new(48_000.0, 0.3);
        meter.update(&[0.5; 64]);
        assert!((meter.read_peak_db() - (-6.0206)).abs() < 0.05);
    }

    #[test]
    fn peak_hold_retains_then_decays() {
        let sr = 48_000.0;
        let mut ph = PeakHoldMeter::new(sr, 0.1, 40.0);
        ph.update_block(&[1.0; 480], sr);
        assert!((ph.read_held_peak() - 1.0).abs() < 1e-5);

        // During hold window (~50 ms < 100 ms)
        for _ in 0..5 {
            ph.update_block(&[0.0; 480], sr);
        }
        assert!((ph.read_held_peak() - 1.0).abs() < 1e-5);

        // Past hold window (~300 ms)
        for _ in 0..30 {
            ph.update_block(&[0.0; 480], sr);
        }
        assert!(ph.read_held_peak() < 0.5);
    }
}
