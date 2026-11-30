//! Pre-allocated circular buffer delay line with fractional linear interpolation
//! and smooth parameter ramping for click-free per-output latency alignment
//! (0 ms to 2000 ms).

#![forbid(unsafe_code)]

/// Pre-allocated circular buffer delay line supporting fractional sample delays.
///
/// Allocates its backing buffer once in [`DelayLine::new`]; all processing methods
/// perform zero heap allocations.
#[derive(Debug, Clone)]
pub struct DelayLine {
    buffer: Vec<f32>,
    write_pos: usize,
    delay_samples: f32,
    max_delay_samples: usize,
}

impl DelayLine {
    /// Allocate a delay line capable of delaying up to `max_delay_samples` samples.
    ///
    /// For 2000 ms at 48 kHz, pass `96_000` (or `192_000` for 96 kHz).
    #[must_use]
    pub fn new(max_delay_samples: usize) -> Self {
        // Extra 2 samples prevent read/write aliasing during fractional interpolation
        // at the maximum delay setting.
        let capacity = max_delay_samples.saturating_add(2);
        Self {
            buffer: vec![0.0; capacity],
            write_pos: 0,
            delay_samples: 0.0,
            max_delay_samples,
        }
    }

    /// Maximum delay supported in samples.
    #[inline]
    #[must_use]
    pub fn max_delay_samples(&self) -> usize {
        self.max_delay_samples
    }

    /// Current delay in fractional samples.
    #[inline]
    #[must_use]
    pub fn delay_samples(&self) -> f32 {
        self.delay_samples
    }

    /// Set the delay in fractional samples, clamped to `[0.0, max_delay_samples]`.
    #[inline]
    pub fn set_delay_samples(&mut self, delay: f32) {
        self.delay_samples = delay.clamp(0.0, self.max_delay_samples as f32);
    }

    /// Set the delay in milliseconds for a given `sample_rate`.
    #[inline]
    pub fn set_delay_ms(&mut self, delay_ms: f32, sample_rate: f32) {
        let samples = (delay_ms.max(0.0) * 0.001) * sample_rate;
        self.set_delay_samples(samples);
    }

    /// Clear all buffered audio to silence.
    pub fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_pos = 0;
    }

    /// Write one input sample and read the delayed sample using linear interpolation.
    /// Zero allocations.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        let len = self.buffer.len();
        self.buffer[self.write_pos] = input;

        let out = if self.delay_samples <= 0.0 {
            input
        } else {
            let int_delay = self.delay_samples.floor() as usize;
            let frac = self.delay_samples - int_delay as f32;

            let idx0 = (self.write_pos + len - (int_delay % len)) % len;
            let idx1 = if idx0 == 0 { len - 1 } else { idx0 - 1 };

            let s0 = self.buffer[idx0];
            let s1 = self.buffer[idx1];
            s0 + (s1 - s0) * frac
        };

        self.write_pos += 1;
        if self.write_pos >= len {
            self.write_pos = 0;
        }

        out
    }

    /// Process a block of samples in-place. Zero allocations.
    pub fn process_block(&mut self, buf: &mut [f32]) {
        for sample in buf.iter_mut() {
            *sample = self.process_sample(*sample);
        }
    }
}

/// Wrapper around [`DelayLine`] that smoothly ramps delay changes over `ramp_samples`
/// to avoid clicks or zipper noise when adjusting latency offsets live.
#[derive(Debug, Clone)]
pub struct SmoothedDelayLine {
    inner: DelayLine,
    target_delay: f32,
    step_per_sample: f32,
    ramp_samples: usize,
    ramp_remaining: usize,
    stale: bool,
}

impl SmoothedDelayLine {
    /// Default smoothing ramp length (~5.3 ms at 48 kHz).
    pub const DEFAULT_RAMP_SAMPLES: usize = 256;

    /// Allocate a smoothed delay line with maximum delay `max_delay_samples`.
    #[must_use]
    pub fn new(max_delay_samples: usize, ramp_samples: usize) -> Self {
        Self {
            inner: DelayLine::new(max_delay_samples),
            target_delay: 0.0,
            step_per_sample: 0.0,
            ramp_samples: ramp_samples.max(1),
            ramp_remaining: 0,
            stale: false,
        }
    }

    /// Maximum supported delay in samples.
    #[inline]
    #[must_use]
    pub fn max_delay_samples(&self) -> usize {
        self.inner.max_delay_samples()
    }

    /// Target delay in samples.
    #[inline]
    #[must_use]
    pub fn target_delay_samples(&self) -> f32 {
        self.target_delay
    }

    /// Schedule a smooth ramp to `delay_samples`.
    #[inline]
    pub fn set_delay_samples(&mut self, delay: f32) {
        let clamped = delay.clamp(0.0, self.inner.max_delay_samples() as f32);
        if (self.target_delay - clamped).abs() < 1e-4 {
            return;
        }
        if self.stale {
            self.inner.reset();
            self.stale = false;
        }
        self.target_delay = clamped;
        let current = self.inner.delay_samples();
        self.step_per_sample = (clamped - current) / self.ramp_samples as f32;
        self.ramp_remaining = self.ramp_samples;
    }

    /// Schedule a smooth ramp to `delay_ms` at `sample_rate`.
    #[inline]
    pub fn set_delay_ms(&mut self, delay_ms: f32, sample_rate: f32) {
        let samples = (delay_ms.max(0.0) * 0.001) * sample_rate;
        self.set_delay_samples(samples);
    }

    /// Set delay immediately without ramping (for initialization).
    #[inline]
    pub fn set_delay_immediate(&mut self, delay_samples: f32) {
        let clamped = delay_samples.clamp(0.0, self.inner.max_delay_samples() as f32);
        if self.stale {
            self.inner.reset();
            self.stale = false;
        }
        self.target_delay = clamped;
        self.ramp_remaining = 0;
        self.step_per_sample = 0.0;
        self.inner.set_delay_samples(clamped);
    }

    /// Reset buffered audio and snap delay to target.
    pub fn reset(&mut self) {
        self.inner.reset();
        self.inner.set_delay_samples(self.target_delay);
        self.ramp_remaining = 0;
        self.stale = false;
    }

    /// Process one sample with delay smoothing. Zero allocations.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        if self.ramp_remaining > 0 {
            self.ramp_remaining -= 1;
            let next = if self.ramp_remaining == 0 {
                self.target_delay
            } else {
                self.inner.delay_samples() + self.step_per_sample
            };
            self.inner.set_delay_samples(next);
        }
        self.inner.process_sample(input)
    }

    /// Process a block in-place with delay smoothing. Zero allocations.
    #[allow(clippy::float_cmp)] // `target_delay` and `inner.delay_samples` are assigned exact 0.0.
    pub fn process_block(&mut self, buf: &mut [f32]) {
        if self.ramp_remaining == 0
            && self.target_delay == 0.0
            && self.inner.delay_samples() == 0.0
        {
            self.stale = true;
            return;
        }
        if self.ramp_remaining == 0 {
            self.inner.process_block(buf);
            return;
        }
        let ramp_now = self.ramp_remaining.min(buf.len());
        let (head, tail) = buf.split_at_mut(ramp_now);
        for sample in head.iter_mut() {
            *sample = self.process_sample(*sample);
        }
        if !tail.is_empty() {
            self.inner.process_block(tail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_delay_impulse_response() {
        let mut dl = DelayLine::new(16);
        dl.set_delay_samples(3.0);

        let mut buf = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        dl.process_block(&mut buf);
        assert_eq!(buf, [0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn fractional_delay_interpolates() {
        let mut dl = DelayLine::new(16);
        dl.set_delay_samples(0.5);

        let mut buf = [1.0, 0.0, 0.0, 0.0];
        dl.process_block(&mut buf);
        assert!((buf[0] - 0.5).abs() < 1e-6);
        assert!((buf[1] - 0.5).abs() < 1e-6);
        assert!(buf[2].abs() < 1e-6);
    }

    #[test]
    fn delay_ms_conversion_accuracy() {
        let mut dl = DelayLine::new(96_000);
        dl.set_delay_ms(10.0, 48_000.0);
        assert!((dl.delay_samples() - 480.0).abs() < 1e-3);
    }

    #[test]
    fn clamping_and_zero_delay_do_not_panic() {
        let mut dl = DelayLine::new(10);
        dl.set_delay_samples(0.0);
        assert_eq!(dl.process_sample(0.75), 0.75);

        dl.set_delay_samples(999.0);
        assert!((dl.delay_samples() - 10.0).abs() < 1e-6);
        let mut block = [1.0; 32];
        dl.process_block(&mut block);

        dl.set_delay_samples(-5.0);
        assert!((dl.delay_samples()).abs() < 1e-6);
    }

    #[test]
    fn block_matches_sample_processing() {
        let mut dl_s = DelayLine::new(32);
        let mut dl_b = DelayLine::new(32);
        dl_s.set_delay_samples(4.25);
        dl_b.set_delay_samples(4.25);

        let input: Vec<f32> = (0..64).map(|i| (i as f32 * 0.1).sin()).collect();
        let out_s: Vec<f32> = input.iter().map(|&x| dl_s.process_sample(x)).collect();
        let mut out_b = input;
        dl_b.process_block(&mut out_b);

        for (a, b) in out_s.iter().zip(out_b.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn zero_delay_bypass_then_raise_outputs_zeros_not_stale_audio() {
        let mut dl = SmoothedDelayLine::new(1024, SmoothedDelayLine::DEFAULT_RAMP_SAMPLES);
        dl.set_delay_immediate(100.0);

        // Fill the entire circular buffer with 1.0.
        let mut ones = vec![1.0_f32; 2048];
        dl.process_block(&mut ones);

        // Ramp delay back down to 0.0 (256-sample ramp completes inside 512 samples).
        dl.set_delay_samples(0.0);
        let mut ramp_buf = vec![1.0_f32; 512];
        dl.process_block(&mut ramp_buf);

        // Next block at steady-state 0 delay must bypass untouched and mark stale.
        let input = vec![1.0_f32; 512];
        let mut bypass_buf = input.clone();
        dl.process_block(&mut bypass_buf);
        assert_eq!(bypass_buf, input);
        assert!(dl.stale);

        // Raising delay back above 0 must reset stale audio first so zeros produce only zeros.
        dl.set_delay_samples(100.0);
        let mut zeros = vec![0.0_f32; 512];
        dl.process_block(&mut zeros);
        assert!(
            zeros.iter().all(|&s| s == 0.0),
            "stale audio leaked after zero-delay bypass"
        );
    }
}
