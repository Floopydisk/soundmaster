//! Master-vs-follower hardware clock-drift estimator using a Proportional-Integral
//! (PI) controller monitoring total pipeline latency (SPSC ring fill + OS endpoint
//! padding/stream latency + hardware `IAudioClock` drift & dropped/padded slip).
//!
//! Outputs a subtle resampling ratio (`1.0 ± 0.0005` by default, i.e. ±500 ppm)
//! fed directly into `core_dsp::resampler::FractionalResampler` so heterogeneous
//! audio hardware clocks stay locked indefinitely without audible pitch shift or
//! buffer underruns/overruns.

use crate::traits::OutputTimingSnapshot;

/// PI controller tracking pipeline latency watermark error and computing adaptive
/// fractional resampling ratios.
///
/// Strictly zero-allocation inside [`DriftController::update`] and
/// [`DriftController::update_pipeline`].
#[derive(Debug, Clone)]
pub struct DriftController {
    target_watermark: f64,
    base_target_watermark: f64,
    sample_rate: f64,
    channels: usize,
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
    /// EMA of per-block drift delta (ppm/block) so single-frame quantization never flickers lock.
    smoothed_delta_ppm: f64,
    /// Consecutive stable update ticks.
    stable_ticks: u32,
    /// Total update ticks since creation or reset (enforces startup grace window).
    update_ticks: u64,
    /// Number of underruns observed.
    underrun_events: u64,
    /// Baseline OS endpoint padding + stream latency latched on first valid timing snapshot.
    os_baseline_frames: f64,
    os_baseline_initialized: bool,
    /// Smoothed total pipeline latency in milliseconds (SPSC + OS buffer + stream latency).
    smoothed_total_latency_ms: f64,
    latency_ema_initialized: bool,
    /// Signed frame-slip offset caused by zero-padded underruns or dropped overruns.
    stall_offset_frames: f64,
    /// Previous `IAudioClock::GetPosition` & QPC timestamp for hardware rate estimation.
    prev_clock_pos: u64,
    prev_clock_qpc_100ns: u64,
    hw_clock_ppm: f64,
    /// Cumulative zero-padded & overrun-dropped frames accounted for.
    total_padded_frames: u64,
    total_dropped_frames: u64,
}

impl DriftController {
    /// Default proportional gain — gentle enough to avoid audible pitch wobble and keep BT lock stable.
    pub const DEFAULT_KP: f64 = 1.0e-6;
    /// Default integral gain — eliminates steady-state crystal offset (e.g. ±50..500 ppm).
    pub const DEFAULT_KI: f64 = 1.0e-8;
    /// Default maximum clock pull (`±1500 ppm` = `±0.15%`, below pitch JND while handling wireless/virtual clocks).
    pub const DEFAULT_MAX_ADJUSTMENT: f64 = 0.0015;
    /// Startup ticks during which zero-fill does not ratchet `target_watermark` upward.
    pub const STARTUP_GRACE_TICKS: u64 = 8;

    /// Construct a new PI drift controller targeting `target_watermark_samples` in the
    /// output SPSC ring buffer at `sample_rate` Hz.
    #[must_use]
    pub fn new(target_watermark_samples: usize, sample_rate: f32) -> Self {
        let target = (target_watermark_samples.max(64)) as f64;
        Self {
            target_watermark: target,
            base_target_watermark: target,
            sample_rate: f64::from(sample_rate.max(8000.0)),
            channels: 1,
            kp: Self::DEFAULT_KP,
            ki: Self::DEFAULT_KI,
            ema_alpha: 0.15,
            smoothed_fill: target,
            ema_initialized: false,
            integral: 0.0,
            max_adjustment: Self::DEFAULT_MAX_ADJUSTMENT,
            last_ratio: 1.0,
            prev_ratio: 1.0,
            smoothed_delta_ppm: 10.0,
            stable_ticks: 0,
            update_ticks: 0,
            underrun_events: 0,
            os_baseline_frames: 0.0,
            os_baseline_initialized: false,
            smoothed_total_latency_ms: 0.0,
            latency_ema_initialized: false,
            stall_offset_frames: 0.0,
            prev_clock_pos: 0,
            prev_clock_qpc_100ns: 0,
            hw_clock_ppm: 0.0,
            total_padded_frames: 0,
            total_dropped_frames: 0,
        }
    }

    /// Construct a controller from target latency in milliseconds (e.g., `10.0` ms for
    /// wired DACs, `50.0` ms for Bluetooth A2DP).
    #[must_use]
    pub fn from_latency_ms(target_latency_ms: f32, sample_rate: f32, channels: u16) -> Self {
        let ch = usize::from(channels.max(1));
        let frames = ((target_latency_ms.max(2.0) * 0.001) * sample_rate).round() as usize;
        let samples = frames * ch;
        let mut ctrl = Self::new(samples, sample_rate);
        ctrl.channels = ch;
        ctrl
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
        self.target_watermark = self.base_target_watermark;
        self.smoothed_fill = self.target_watermark;
        self.ema_initialized = false;
        self.integral = 0.0;
        self.last_ratio = 1.0;
        self.prev_ratio = 1.0;
        self.smoothed_delta_ppm = 10.0;
        self.stable_ticks = 0;
        self.update_ticks = 0;
        self.os_baseline_frames = 0.0;
        self.os_baseline_initialized = false;
        self.smoothed_total_latency_ms = 0.0;
        self.latency_ema_initialized = false;
        self.stall_offset_frames = 0.0;
        self.prev_clock_pos = 0;
        self.prev_clock_qpc_100ns = 0;
        self.hw_clock_ppm = 0.0;
    }

    /// Update the PI controller with the current SPSC ring-buffer fill level (in samples)
    /// and return the new resampling ratio (`output_rate / input_rate`).
    ///
    /// Zero heap allocations.
    pub fn update(&mut self, current_fill_level: usize) -> f64 {
        let ch = self.channels.max(1);
        self.update_pipeline(
            current_fill_level,
            ch,
            &OutputTimingSnapshot::default(),
            0,
            0,
        )
    }

    /// Update the PI controller using the full audio pipeline state:
    /// - SPSC ring-buffer fill level (`spsc_fill_samples`)
    /// - OS render padding & stream latency (`IAudioClient::GetCurrentPadding` & `GetStreamLatency`)
    /// - Hardware sample clock rate (`IAudioClock::GetPosition` / `GetFrequency` vs QPC)
    /// - Exact zero-padded & overrun-dropped frames (`delta_padded_frames`, `delta_dropped_frames`)
    ///
    /// Zero heap allocations.
    pub fn update_pipeline(
        &mut self,
        spsc_fill_samples: usize,
        channels: usize,
        timing: &OutputTimingSnapshot,
        delta_padded_frames: u64,
        delta_dropped_frames: u64,
    ) -> f64 {
        let ch = channels.max(1);
        let ch_f64 = ch as f64;
        self.channels = ch;

        self.total_padded_frames = self.total_padded_frames.saturating_add(delta_padded_frames);
        self.total_dropped_frames = self.total_dropped_frames.saturating_add(delta_dropped_frames);

        // Only count & ratchet underruns after the startup grace window so empty initial
        // ticks never permanently inflate target_watermark.
        if spsc_fill_samples == 0 {
            self.underrun_events += 1;
            if self.update_ticks >= Self::STARTUP_GRACE_TICKS {
                let raised = (self.target_watermark * 1.1).min(self.base_target_watermark * 2.0);
                self.target_watermark = raised;
            }
        }
        self.update_ticks = self.update_ticks.saturating_add(1);

        let spsc_frames = spsc_fill_samples as f64 / ch_f64;
        let os_frames = if timing.valid {
            let stream_frames =
                f64::from(timing.stream_latency_ms.max(0.0)) * 0.001 * self.sample_rate;
            f64::from(timing.os_padding_frames) + stream_frames
        } else {
            0.0
        };

        if timing.valid && !self.os_baseline_initialized {
            self.os_baseline_frames = os_frames;
            self.os_baseline_initialized = true;
        }

        let total_pipeline_frames = spsc_frames + os_frames;
        let instant_latency_ms = (total_pipeline_frames / self.sample_rate) * 1000.0;
        if self.latency_ema_initialized {
            self.smoothed_total_latency_ms =
                0.10 * instant_latency_ms + 0.90 * self.smoothed_total_latency_ms;
        } else {
            self.smoothed_total_latency_ms = instant_latency_ms;
            self.latency_ema_initialized = true;
        }

        self.update_hw_clock_ppm(timing);

        // Account for exact frame slips (padded silence pushes follower ahead, dropped overrun frames
        // leave follower behind), then gently damp as the PI controller absorbs the offset.
        let base_frames = self.base_target_watermark / ch_f64;
        if delta_padded_frames > 0 || delta_dropped_frames > 0 {
            let net_slip = delta_padded_frames as f64 - delta_dropped_frames as f64;
            self.stall_offset_frames =
                (self.stall_offset_frames + net_slip).clamp(-base_frames, base_frames);
        }
        self.stall_offset_frames *= 0.985;
        if self.stall_offset_frames.abs() < 1e-3 {
            self.stall_offset_frames = 0.0;
        }

        // Drive the EMA & PI loop on total pipeline level (SPSC + OS delta relative to latched baseline).
        let os_delta_samples = if timing.valid && self.os_baseline_initialized {
            (os_frames - self.os_baseline_frames) * ch_f64
        } else {
            0.0
        };
        let effective_fill = (spsc_fill_samples as f64 + os_delta_samples).max(0.0);

        if self.ema_initialized {
            self.smoothed_fill =
                self.ema_alpha * effective_fill + (1.0 - self.ema_alpha) * self.smoothed_fill;
        } else {
            self.smoothed_fill = effective_fill;
            self.ema_initialized = true;
        }

        // Positive error => buffer below target => need higher ratio (> 1.0) to produce more samples.
        let error =
            self.target_watermark - self.smoothed_fill + (self.stall_offset_frames * ch_f64);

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

        // Track convergence stability using a smoothed slew metric (< 1.25 ppm/block)
        // so single-frame ring quantization or mild packet jitter doesn't flicker lock state.
        let delta_ppm = ((ratio - self.last_ratio).abs()) * 1_000_000.0;
        self.smoothed_delta_ppm = 0.10 * delta_ppm + 0.90 * self.smoothed_delta_ppm;
        if self.smoothed_delta_ppm < 1.25 {
            self.stable_ticks = self.stable_ticks.saturating_add(1);
        } else {
            self.stable_ticks = 0;
        }

        // Smoothly decay any ratcheted safety watermark back down to base once lock is stable,
        // slew-limiting the step so the resulting proportional delta stays < 0.25 ppm/block.
        if self.is_stable() && self.target_watermark > self.base_target_watermark {
            let slew_cap = if self.kp > 1.0e-9 {
                0.25e-6 / self.kp
            } else {
                2.0
            };
            let step = (self.base_target_watermark * 0.002)
                .min(slew_cap)
                .max(0.25);
            self.target_watermark = (self.target_watermark - step).max(self.base_target_watermark);
        }

        self.prev_ratio = self.last_ratio;
        self.last_ratio = ratio;
        ratio
    }

    /// Estimate hardware crystal drift from `IAudioClock::GetPosition` vs QPC when available.
    fn update_hw_clock_ppm(&mut self, timing: &OutputTimingSnapshot) {
        if !timing.valid || timing.clock_frequency == 0 || timing.clock_qpc_100ns == 0 {
            return;
        }
        if self.prev_clock_qpc_100ns > 0
            && timing.clock_qpc_100ns > self.prev_clock_qpc_100ns
            && timing.clock_position >= self.prev_clock_pos
        {
            let dt_sec =
                (timing.clock_qpc_100ns - self.prev_clock_qpc_100ns) as f64 / 10_000_000.0;
            if dt_sec >= 0.05 {
                let dp = (timing.clock_position - self.prev_clock_pos) as f64;
                let measured_hz = dp / dt_sec;
                let ppm = ((measured_hz - timing.clock_frequency as f64)
                    / timing.clock_frequency as f64)
                    * 1_000_000.0;
                if ppm.is_finite() && ppm.abs() < 10_000.0 {
                    self.hw_clock_ppm = 0.2 * ppm + 0.8 * self.hw_clock_ppm;
                }
                self.prev_clock_pos = timing.clock_position;
                self.prev_clock_qpc_100ns = timing.clock_qpc_100ns;
            }
        } else {
            self.prev_clock_pos = timing.clock_position;
            self.prev_clock_qpc_100ns = timing.clock_qpc_100ns;
        }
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

    /// Measured end-to-end pipeline latency (SPSC + OS padding + stream latency) in ms.
    #[inline]
    #[must_use]
    pub fn measured_latency_ms(&self) -> f32 {
        self.smoothed_total_latency_ms as f32
    }

    /// Hardware sample-clock offset estimated from `IAudioClock::GetPosition` vs QPC in ppm.
    #[inline]
    #[must_use]
    pub fn hw_clock_ppm(&self) -> f64 {
        self.hw_clock_ppm
    }

    /// Target watermark in samples.
    #[inline]
    #[must_use]
    pub fn target_watermark(&self) -> f64 {
        self.target_watermark
    }

    /// Baseline target watermark in samples before any temporary underrun ratcheting.
    #[inline]
    #[must_use]
    pub fn base_target_watermark(&self) -> f64 {
        self.base_target_watermark
    }

    /// Sample rate configured for this controller.
    #[inline]
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Returns `true` once the smoothed ratio slew settles below `1.25 ppm` per block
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

    /// Cumulative zero-padded + overrun-dropped frames accounted for by this controller.
    #[inline]
    #[must_use]
    pub fn total_dropped_and_padded_frames(&self) -> u64 {
        self.total_padded_frames
            .saturating_add(self.total_dropped_frames)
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
                (0.9995 - 1e-12..=1.0005 + 1e-12).contains(&r),
                "ratio out of bounds: {r}"
            );
        }

        // Immediately returning to below target should respond quickly (no huge windup lag)
        for _ in 0..500 {
            let _ = ctrl.update(100);
        }
        assert!(ctrl.current_ratio() > 1.0, "anti-windup failed to recover");
    }

    #[test]
    fn startup_grace_ignores_zero_fill_then_decays_post_warmup_ratchet() {
        let mut ctrl = DriftController::from_latency_ms(10.0, 48_000.0, 2);
        let base = ctrl.base_target_watermark();
        assert!((ctrl.target_watermark() - base).abs() < 1e-6);

        // Startup zero-fill ticks within STARTUP_GRACE_TICKS must NOT permanently inflate watermark.
        for _ in 0..DriftController::STARTUP_GRACE_TICKS {
            let _ = ctrl.update(0);
        }
        assert!(
            (ctrl.target_watermark() - base).abs() < 1e-6,
            "target_watermark should not ratchet during startup grace"
        );

        // Post-grace underrun raises watermark safely.
        let _ = ctrl.update(0);
        assert!(ctrl.target_watermark() > base);

        // Sustained stability decays watermark cleanly back to base_target_watermark.
        for _ in 0..1000 {
            let target_now = ctrl.target_watermark().round() as usize;
            let _ = ctrl.update(target_now);
        }
        assert!(
            (ctrl.target_watermark() - base).abs() <= 1.0,
            "target_watermark failed to decay back to base: {} vs {base}",
            ctrl.target_watermark()
        );
    }

    #[test]
    fn pipeline_update_tracks_os_latency_slips_and_hw_clock_ppm() {
        let mut ctrl = DriftController::from_latency_ms(10.0, 48_000.0, 2);

        // Simulate 10 ms SPSC (480 frames) + 10 ms OS padding (480 frames) + 5 ms stream latency = 25 ms total.
        // Plus a +100 ppm hardware clock rate on IAudioClock.
        for i in 0..40 {
            let qpc = 1_000_000_u64 + (i as u64) * 1_000_000; // 100 ms steps
            let pos = (i as u64) * 4800 + (i as u64) / 2; // ~+104 ppm above 48000 Hz
            let timing = OutputTimingSnapshot {
                os_padding_frames: 480,
                os_buffer_frames: 960,
                stream_latency_ms: 5.0,
                clock_position: pos,
                clock_frequency: 48_000,
                clock_qpc_100ns: qpc,
                zero_padded_frames: 0,
                valid: true,
            };
            let _ = ctrl.update_pipeline(960, 2, &timing, 0, 0);
        }

        assert!(
            (ctrl.measured_latency_ms() - 25.0).abs() < 0.5,
            "expected ~25.0 ms pipeline latency, got {}",
            ctrl.measured_latency_ms()
        );
        assert!(
            ctrl.hw_clock_ppm() > 50.0 && ctrl.hw_clock_ppm() < 150.0,
            "expected hw_clock_ppm near +104 ppm, got {}",
            ctrl.hw_clock_ppm()
        );

        // Feed padded frames and verify slip compensation nudges ratio > 1.0.
        let timing = OutputTimingSnapshot {
            os_padding_frames: 480,
            os_buffer_frames: 960,
            stream_latency_ms: 5.0,
            clock_position: 40 * 4800,
            clock_frequency: 48_000,
            clock_qpc_100ns: 1_000_000 + 40 * 1_000_000,
            zero_padded_frames: 120,
            valid: true,
        };
        let ratio = ctrl.update_pipeline(960, 2, &timing, 120, 0);
        assert!(ratio > 1.0, "expected ratio > 1.0 after padded frames slip");
        assert_eq!(ctrl.total_dropped_and_padded_frames(), 120);
    }
}
