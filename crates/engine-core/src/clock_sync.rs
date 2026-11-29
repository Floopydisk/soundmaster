//! Master-vs-follower hardware clock-drift estimator using a Proportional-Integral
//! (PI) controller monitoring each output device's SPSC ring-buffer fill watermark.
//!
//! Outputs a subtle resampling ratio (`1.0 ± 0.0005` by default, i.e. ±500 ppm)
//! fed directly into `core_dsp::resampler::FractionalResampler` so heterogeneous
//! audio hardware clocks stay locked indefinitely without audible pitch shift or
//! buffer underruns/overruns.

/// PI controller tracking ring-buffer watermark error and computing adaptive
/// fractional resampling ratios.
///
/// Strictly zero-allocation inside [`DriftController::update`].
#[derive(Debug, Clone)]
pub struct DriftController {
    target_watermark: f64,
    base_target_watermark: f64,
    sample_rate: f64,
    /// Proportional gain (ratio adjustment per sample of watermark error).
    kp: f64,
    /// Integral gain (ratio adjustment per accumulated sample-block error).
    ki: f64,
    /// Exponential smoothing factor for noisy fill-level measurements.
    ema_alpha: f64,
    smoothed_fill: f64,
    ema_initialized: bool,
    /// Accumulated integral error (with anti-windup clamping).
    integral: f64,
    /// Maximum allowed ratio deviation from `1.0` (default `0.0005` = 500 ppm).
    max_adjustment: f64,
    /// Last computed resampling ratio.
    last_ratio: f64,
    /// Previous ratio used for convergence / stability detection.
    prev_ratio: f64,
    /// Consecutive stable update ticks.
    stable_ticks: u32,
    /// Number of underruns observed.
    underrun_events: u64,
}

impl DriftController {
    /// Default proportional gain — gentle enough to avoid audible pitch wobble.
    pub const DEFAULT_KP: f64 = 1.0e-6;
    /// Default integral gain — eliminates steady-state crystal offset (e.g. ±50 ppm).
    pub const DEFAULT_KI: f64 = 1.0e-8;
    /// Default maximum clock pull (`±500 ppm` = `±0.05%`, well below pitch perception threshold).
    pub const DEFAULT_MAX_ADJUSTMENT: f64 = 0.0005;

    /// Construct a new PI drift controller targeting `target_watermark_samples` in the
    /// output SPSC ring buffer at `sample_rate` Hz.
    #[must_use]
    pub fn new(target_watermark_samples: usize, sample_rate: f32) -> Self {
        let target = (target_watermark_samples.max(64)) as f64;
        Self {
            target_watermark: target,
            base_target_watermark: target,
            sample_rate: f64::from(sample_rate.max(8000.0)),
            kp: Self::DEFAULT_KP,
            ki: Self::DEFAULT_KI,
            ema_alpha: 0.15,
            smoothed_fill: target,
            ema_initialized: false,
            integral: 0.0,
            max_adjustment: Self::DEFAULT_MAX_ADJUSTMENT,
            last_ratio: 1.0,
            prev_ratio: 1.0,
            stable_ticks: 0,
            underrun_events: 0,
        }
    }

    /// Construct a controller from target latency in milliseconds (e.g., `10.0` ms for
    /// wired DACs, `50.0` ms for Bluetooth A2DP).
    #[must_use]
    pub fn from_latency_ms(target_latency_ms: f32, sample_rate: f32, channels: u16) -> Self {
        let frames = ((target_latency_ms.max(2.0) * 0.001) * sample_rate).round() as usize;
        let samples = frames * usize::from(channels.max(1));
        Self::new(samples, sample_rate)
    }

    /// Tune proportional and integral controller gains.
    pub fn set_gains(&mut self, kp: f64, ki: f64) {
        self.kp = kp.max(0.0);
        self.ki = ki.max(0.0);
    }

    /// Set the maximum ratio pull (e.g., `0.0005` for ±500 ppm or `0.001` for ±1000 ppm).
    pub fn set_max_adjustment(&mut self, max_adjustment: f64) {
        self.max_adjustment = max_adjustment.clamp(1.0e-5, 0.01);
    }

    /// Update the target fill-level watermark in samples.
    pub fn set_target_watermark(&mut self, samples: usize) {
        let target = (samples.max(64)) as f64;
        self.target_watermark = target;
        self.base_target_watermark = target;
    }

    /// Reset integrator and filter history (e.g., after a device reconnect).
    pub fn reset(&mut self) {
        self.smoothed_fill = self.target_watermark;
        self.ema_initialized = false;
        self.integral = 0.0;
        self.last_ratio = 1.0;
        self.prev_ratio = 1.0;
        self.stable_ticks = 0;
    }

    /// Update the PI controller with the current SPSC ring-buffer fill level (in samples)
    /// and return the new resampling ratio (`output_rate / input_rate`).
    ///
    /// Convention for `FractionalResampler`:
    /// - When ring buffer is **draining** (`fill < target`, meaning follower clock is faster
    ///   than master), `error = target - fill > 0`, so `ratio > 1.0` produces slightly *more*
    ///   samples per master block to keep the buffer filled.
    /// - When ring buffer is **filling up** (`fill > target`, meaning follower clock is slower
    ///   than master), `error = target - fill < 0`, so `ratio < 1.0` produces slightly *fewer*
    ///   samples per master block to drain excess latency.
    ///
    /// Zero heap allocations.
    pub fn update(&mut self, current_fill_level: usize) -> f64 {
        let fill = current_fill_level as f64;

        // Detect hard underrun and gently raise safety watermark (up to 2x base).
        if current_fill_level == 0 {
            self.underrun_events += 1;
            let raised = (self.target_watermark * 1.1).min(self.base_target_watermark * 2.0);
            self.target_watermark = raised;
        }

        // Exponentially smooth raw fill level to reject single-quantum OS jitter.
        if !self.ema_initialized {
            self.smoothed_fill = fill;
            self.ema_initialized = true;
        } else {
            self.smoothed_fill =
                self.ema_alpha * fill + (1.0 - self.ema_alpha) * self.smoothed_fill;
        }

        // Positive error => buffer below target => need higher ratio (> 1.0) to produce more samples.
        let error = self.target_watermark - self.smoothed_fill;

        // Anti-windup: clamp integral contribution within ±max_adjustment.
        let max_integral = if self.ki > 0.0 {
            self.max_adjustment / self.ki
        } else {
            0.0
        };
        self.integral = (self.integral + error).clamp(-max_integral, max_integral);

        let adjustment = (self.kp * error + self.ki * self.integral)
            .clamp(-self.max_adjustment, self.max_adjustment);
        let ratio = 1.0 + adjustment;

        // Track convergence stability (< 0.5 ppm delta between successive updates).
        let delta_ppm = ((ratio - self.last_ratio).abs()) * 1_000_000.0;
        if delta_ppm < 0.5 {
            self.stable_ticks = self.stable_ticks.saturating_add(1);
        } else {
            self.stable_ticks = 0;
        }

        self.prev_ratio = self.last_ratio;
        self.last_ratio = ratio;
        ratio
    }

    /// Current resampling ratio (`1.0` = nominal).
    #[inline]
    #[must_use]
    pub fn current_ratio(&self) -> f64 {
        self.last_ratio
    }

    /// Estimated hardware clock drift in parts per million (ppm).
    #[inline]
    #[must_use]
    pub fn current_drift_ppm(&self) -> f64 {
        (self.last_ratio - 1.0) * 1_000_000.0
    }

    /// Target watermark in samples.
    #[inline]
    #[must_use]
    pub fn target_watermark(&self) -> f64 {
        self.target_watermark
    }

    /// Sample rate configured for this controller.
    #[inline]
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Returns `true` once the ratio has settled within `< 0.5 ppm` per block
    /// for at least 32 consecutive update cycles.
    #[inline]
    #[must_use]
    pub fn is_stable(&self) -> bool {
        self.stable_ticks >= 32
    }

    /// Cumulative number of zero-fill underrun events detected.
    #[inline]
    #[must_use]
    pub fn underrun_events(&self) -> u64 {
        self.underrun_events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_drift_stays_at_unity() {
        let mut ctrl = DriftController::new(960, 48_000.0);
        for _ in 0..100 {
            let ratio = ctrl.update(960);
            assert!((ratio - 1.0).abs() < 1e-12);
        }
        assert!(ctrl.is_stable());
        assert!(ctrl.current_drift_ppm().abs() < 1e-6);
    }

    #[test]
    fn converges_to_plus_50_ppm_follower_clock() {
        // Simulate master producing 480 frames/block while follower drains 480 * 1.00005 frames/block.
        let mut ctrl = DriftController::new(960, 48_000.0);
        ctrl.set_gains(5.0e-6, 5.0e-7);

        let mut buffer_fill = 960.0_f64;
        let block = 480.0_f64;
        let follower_rate = 1.00005_f64; // +50 ppm faster consumer

        let mut ratio = 1.0;
        // 3000 blocks @ 10 ms/block = 30 s of simulated audio, enough for the
        // gentle pitch-safe PI loop to lock onto a +50 ppm crystal offset.
        for _ in 0..3000 {
            // Producer pushes `block * ratio`, consumer drains `block * follower_rate`.
            buffer_fill = (buffer_fill + block * ratio - block * follower_rate).max(0.0);
            ratio = ctrl.update(buffer_fill.round() as usize);
        }

        let ppm = ctrl.current_drift_ppm();
        assert!(
            (ppm - 50.0).abs() < 5.0,
            "expected convergence near +50 ppm, got {ppm:.2} ppm (fill={buffer_fill:.1})"
        );
    }

    #[test]
    fn anti_windup_and_clamping_prevent_explosion() {
        let mut ctrl = DriftController::new(960, 48_000.0);
        ctrl.set_max_adjustment(0.0005);

        // Sustained overflow far above target
        for _ in 0..10_000 {
            let r = ctrl.update(50_000);
            assert!(
                r >= 0.9995 - 1e-12 && r <= 1.0005 + 1e-12,
                "ratio out of bounds: {r}"
            );
        }

        // Immediately returning to below target should respond quickly (no huge windup lag)
        for _ in 0..500 {
            let _ = ctrl.update(100);
        }
        assert!(ctrl.current_ratio() > 1.0, "anti-windup failed to recover");
    }
}
