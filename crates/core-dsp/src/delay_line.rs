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
        self.buffer[self.write_pos] = input;
        let out = self.read_at_delay(self.delay_samples);
        self.advance_write_pos();
        out
    }

    /// Write one input sample and crossfade smoothly between two fractional delay
    /// taps `delay_a` and `delay_b` using a raised-cosine (`0.5 * (1 - cos(pi * t))`)
    /// curve for `t` in `[0.0, 1.0]`. Zero allocations.
    #[inline]
    pub fn process_dual_tap(&mut self, input: f32, delay_a: f32, delay_b: f32, t: f32) -> f32 {
        self.buffer[self.write_pos] = input;
        let a = self.read_at_delay(delay_a);
        let b = self.read_at_delay(delay_b);
        self.advance_write_pos();
        let t = t.clamp(0.0, 1.0);
        let gain_b = 0.5 * (1.0 - (std::f32::consts::PI * t).cos());
        let gain_a = 1.0 - gain_b;
        a * gain_a + b * gain_b
    }

    #[inline]
    fn read_at_delay(&self, delay_samples: f32) -> f32 {
        if delay_samples <= 0.0 {
            return self.buffer[self.write_pos];
        }
        let len = self.buffer.len();
        let clamped = delay_samples.min(self.max_delay_samples as f32);
        let int_delay = clamped.floor() as usize;
        let frac = clamped - int_delay as f32;

        let idx0 = (self.write_pos + len - (int_delay % len)) % len;
        let idx1 = if idx0 == 0 { len - 1 } else { idx0 - 1 };

        let s0 = self.buffer[idx0];
        let s1 = self.buffer[idx1];
        s0 + (s1 - s0) * frac
    }

    #[inline]
    fn advance_write_pos(&mut self) {
        self.write_pos += 1;
        if self.write_pos >= self.buffer.len() {
            self.write_pos = 0;
        }
    }

    /// Process a block of samples in-place. Zero allocations.
    pub fn process_block(&mut self, buf: &mut [f32]) {
        for sample in buf.iter_mut() {
            *sample = self.process_sample(*sample);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelayTransition {
    Steady,
    LinearRamp,
    Crossfade,
}

/// Wrapper around [`DelayLine`] that smoothly transitions delay changes:
/// - Small changes (`<= 32` samples) use a linear sample-rate ramp (`ramp_samples`)
///   so fractional alignment tweaks stay continuous without comb filtering.
/// - Large jumps (`> 32` samples, e.g. `0 ms -> 150 ms`) use a raised-cosine
///   dual-tap crossfade (`crossfade_samples`) to eliminate audible pitch chirps and clicks.
#[derive(Debug, Clone)]
pub struct SmoothedDelayLine {
    inner: DelayLine,
    old_delay: f32,
    target_delay: f32,
    step_per_sample: f32,
    ramp_samples: usize,
    crossfade_samples: usize,
    transition_remaining: usize,
    transition: DelayTransition,
    stale: bool,
}

impl SmoothedDelayLine {
    /// Default smoothing ramp length for micro adjustments (~5.3 ms at 48 kHz).
    pub const DEFAULT_RAMP_SAMPLES: usize = 256;
    /// Delay delta threshold (in samples) above which dual-tap crossfade is used
    /// instead of a linear sample-pointer ramp.
    pub const CROSSFADE_THRESHOLD_SAMPLES: f32 = 32.0;
    /// Default raised-cosine dual-tap crossfade length (~10.7 ms at 48 kHz).
    pub const DEFAULT_CROSSFADE_SAMPLES: usize = 512;

    /// Allocate a smoothed delay line with maximum delay `max_delay_samples`.
    #[must_use]
    pub fn new(max_delay_samples: usize, ramp_samples: usize) -> Self {
        Self {
            inner: DelayLine::new(max_delay_samples),
            old_delay: 0.0,
            target_delay: 0.0,
            step_per_sample: 0.0,
            ramp_samples: ramp_samples.max(1),
            crossfade_samples: Self::DEFAULT_CROSSFADE_SAMPLES,
            transition_remaining: 0,
            transition: DelayTransition::Steady,
            stale: false,
        }
    }

    /// Override the dual-tap crossfade duration used for large delay jumps.
    #[must_use]
    pub fn with_crossfade_samples(mut self, samples: usize) -> Self {
        self.crossfade_samples = samples.max(1);
        self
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

    /// True while a dual-tap crossfade for a large delay jump is active.
    #[inline]
    #[must_use]
    pub fn is_crossfading(&self) -> bool {
        self.transition == DelayTransition::Crossfade && self.transition_remaining > 0
    }

    /// Schedule a smooth ramp (for small tweaks `<= 32` samples) or raised-cosine
    /// dual-tap crossfade (for larger jumps) to `delay_samples`.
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
        let current =
            if self.transition == DelayTransition::Crossfade && self.transition_remaining > 0 {
                let elapsed = self
                    .crossfade_samples
                    .saturating_sub(self.transition_remaining);
                let progress = elapsed as f32 / self.crossfade_samples as f32;
                let picked = if progress >= 0.5 {
                    self.target_delay
                } else {
                    self.old_delay
                };
                self.inner.set_delay_samples(picked);
                picked
            } else {
                self.inner.delay_samples()
            };

        self.old_delay = current;
        self.target_delay = clamped;
        if (clamped - current).abs() > Self::CROSSFADE_THRESHOLD_SAMPLES {
            self.step_per_sample = 0.0;
            self.transition_remaining = self.crossfade_samples;
            self.transition = DelayTransition::Crossfade;
        } else {
            self.step_per_sample = (clamped - current) / self.ramp_samples as f32;
            self.transition_remaining = self.ramp_samples;
            self.transition = DelayTransition::LinearRamp;
        }
    }

    /// Schedule a smooth transition to `delay_ms` at `sample_rate`.
    #[inline]
    pub fn set_delay_ms(&mut self, delay_ms: f32, sample_rate: f32) {
        let samples = (delay_ms.max(0.0) * 0.001) * sample_rate;
        self.set_delay_samples(samples);
    }

    /// Set delay immediately without ramping or crossfading (for initialization).
    #[inline]
    pub fn set_delay_immediate(&mut self, delay_samples: f32) {
        let clamped = delay_samples.clamp(0.0, self.inner.max_delay_samples() as f32);
        if self.stale {
            self.inner.reset();
            self.stale = false;
        }
        self.old_delay = clamped;
        self.target_delay = clamped;
        self.transition_remaining = 0;
        self.transition = DelayTransition::Steady;
        self.step_per_sample = 0.0;
        self.inner.set_delay_samples(clamped);
    }

    /// Reset buffered audio and snap delay to target.
    pub fn reset(&mut self) {
        self.inner.reset();
        self.inner.set_delay_samples(self.target_delay);
        self.old_delay = self.target_delay;
        self.transition_remaining = 0;
        self.transition = DelayTransition::Steady;
        self.step_per_sample = 0.0;
        self.stale = false;
    }

    /// Process one sample with delay smoothing / crossfading. Zero allocations.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        match self.transition {
            DelayTransition::Steady => self.inner.process_sample(input),
            DelayTransition::LinearRamp => {
                if self.transition_remaining > 0 {
                    self.transition_remaining -= 1;
                    let next = if self.transition_remaining == 0 {
                        self.transition = DelayTransition::Steady;
                        self.target_delay
                    } else {
                        self.inner.delay_samples() + self.step_per_sample
                    };
                    self.inner.set_delay_samples(next);
                } else {
                    self.transition = DelayTransition::Steady;
                }
                self.inner.process_sample(input)
            }
            DelayTransition::Crossfade => {
                if self.transition_remaining == 0 {
                    self.inner.set_delay_samples(self.target_delay);
                    self.transition = DelayTransition::Steady;
                    return self.inner.process_sample(input);
                }
                self.transition_remaining -= 1;
                let t = 1.0 - (self.transition_remaining as f32 / self.crossfade_samples as f32);
                let out = self
                    .inner
                    .process_dual_tap(input, self.old_delay, self.target_delay, t);
                if self.transition_remaining == 0 {
                    self.inner.set_delay_samples(self.target_delay);
                    self.transition = DelayTransition::Steady;
                }
                out
            }
        }
    }

    /// Process a block in-place with delay smoothing / crossfading. Zero allocations.
    #[allow(clippy::float_cmp)] // `target_delay` and `inner.delay_samples` are assigned exact 0.0.
    pub fn process_block(&mut self, buf: &mut [f32]) {
        if self.transition == DelayTransition::Steady
            && self.transition_remaining == 0
            && self.target_delay == 0.0
            && self.inner.delay_samples() == 0.0
        {
            self.stale = true;
            return;
        }
        if self.transition == DelayTransition::Steady || self.transition_remaining == 0 {
            self.inner.process_block(buf);
            return;
        }
        let trans_now = self.transition_remaining.min(buf.len());
        let (head, tail) = buf.split_at_mut(trans_now);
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

    #[test]
    fn large_delay_jump_uses_crossfade_without_pitch_chirp_or_click() {
        let sr = 48_000.0;
        let freq = 440.0;
        let mut dl = SmoothedDelayLine::new(96_000, SmoothedDelayLine::DEFAULT_RAMP_SAMPLES);
        // Start with a small active delay (10 ms = 480 samples) so the ring buffer is actively
        // populated with the continuous 440 Hz sine before jumping to 150 ms.
        dl.set_delay_ms(10.0, sr);

        let warmup: Vec<f32> = (0..16_384)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin())
            .collect();
        let mut warm_buf = warmup;
        dl.process_block(&mut warm_buf);

        // Jump 10 ms -> 150 ms (480 -> 7,200 samples), which would cause an audible chirp under linear ramp.
        dl.set_delay_ms(150.0, sr);
        assert!(dl.is_crossfading());

        let mut trans_buf: Vec<f32> = (16_384..16_384 + 1024)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin())
            .collect();
        dl.process_block(&mut trans_buf);
        assert!(!dl.is_crossfading());

        // Transition region must remain click-free and close to 440 Hz step size (~0.058).
        let fade_slice = &trans_buf[..SmoothedDelayLine::DEFAULT_CROSSFADE_SAMPLES];
        let max_delta = fade_slice
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_delta < 0.12,
            "large delay jump produced discontinuity/chirp: max_delta={max_delta}"
        );

        let zero_crossings = fade_slice
            .windows(2)
            .filter(|w| (w[0] <= 0.0 && w[1] > 0.0) || (w[0] >= 0.0 && w[1] < 0.0))
            .count();
        assert!(
            (8..=12).contains(&zero_crossings),
            "unexpected zero crossings during crossfade (chirp indicator): {zero_crossings}"
        );

        // Post-crossfade output must exactly reflect the 7,200-sample delay.
        for (k, &sample) in trans_buf[512..1024].iter().enumerate() {
            let src_idx = 16_384 + 512 + k - 7_200;
            let expected = (2.0 * std::f32::consts::PI * freq * src_idx as f32 / sr).sin();
            assert!((sample - expected).abs() < 1e-4);
        }
    }

    #[test]
    fn small_delay_adjustment_uses_linear_ramp() {
        let mut dl = SmoothedDelayLine::new(1024, 64);
        dl.set_delay_immediate(10.0);
        dl.set_delay_samples(20.0);
        assert!(!dl.is_crossfading());

        let mut buf = vec![0.0_f32; 128];
        buf[80] = 1.0;
        dl.process_block(&mut buf);
        assert!((dl.inner.delay_samples() - 20.0).abs() < 1e-6);
        assert!((buf[100] - 1.0).abs() < 1e-6);
    }
}
