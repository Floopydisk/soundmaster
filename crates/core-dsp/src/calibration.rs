//! Acoustic latency calibration primitives: exponential sine sweep (log-chirp)
//! generation, two-stage cross-correlation delay estimation, and multi-device
//! relative alignment offset computation.

#![forbid(unsafe_code)]

use std::f32::consts::PI;

/// Result of estimating acoustic round-trip delay via chirp cross-correlation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibrationMatch {
    /// Sample lag at which maximum cross-correlation occurred.
    pub delay_samples: usize,
    /// Delay converted to milliseconds (`delay_samples * 1000.0 / sample_rate`).
    pub delay_ms: f32,
    /// Peak cross-correlation normalized by `reference_energy`.
    pub peak_correlation: f32,
    /// Ratio of peak correlation magnitude to mean coarse background correlation.
    pub snr_ratio: f32,
}

/// Generate a Hann-windowed exponential sine sweep (log-chirp) in `[-1.0, 1.0]`.
#[must_use]
pub fn generate_log_chirp(
    sample_rate: f32,
    duration_ms: f32,
    f_start_hz: f32,
    f_end_hz: f32,
    amplitude: f32,
) -> Vec<f32> {
    let sr = sample_rate.max(8_000.0);
    let total_samples = ((duration_ms.max(5.0) * 0.001) * sr).round() as usize;
    if total_samples < 4 {
        return Vec::new();
    }

    let f0 = f_start_hz.clamp(20.0, sr * 0.45);
    let f1 = f_end_hz.clamp(f0 * 1.05, sr * 0.48);
    let amp = amplitude.clamp(0.0, 1.0);
    let duration_sec = total_samples as f64 / f64::from(sr);
    let ratio = f64::from(f1) / f64::from(f0);
    let ln_ratio = ratio.ln();
    let k = 2.0 * std::f64::consts::PI * f64::from(f0) * duration_sec / ln_ratio;

    let mut out = Vec::with_capacity(total_samples);
    let denom = (total_samples - 1) as f32;
    for i in 0..total_samples {
        let t = i as f64 / f64::from(sr);
        let phase = k * (ratio.powf(t / duration_sec) - 1.0);
        // Smooth Hann fade-in/out window across the sweep edges to suppress clicks.
        let win_pos = i as f32 / denom;
        let hann = 0.5 * (1.0 - (2.0 * PI * win_pos).cos());
        let sample = (phase.sin() as f32) * amp * hann;
        out.push(sample.clamp(-1.0, 1.0));
    }
    out
}

/// Estimate acoustic delay of `reference` inside `recorded` via two-stage
/// cross-correlation (stride-4 coarse scan + fine `±16` sample refinement).
///
/// Returns `None` if inputs are too short, signal energy is negligible, or SNR
/// fails the detection threshold (`snr_ratio < 3.5`).
#[must_use]
pub fn estimate_acoustic_delay(
    reference: &[f32],
    recorded: &[f32],
    sample_rate: f32,
    min_delay_ms: f32,
    max_delay_ms: f32,
) -> Option<CalibrationMatch> {
    let sr = sample_rate.max(8_000.0);
    if reference.len() < 16 || recorded.len() <= reference.len() {
        return None;
    }

    let ref_energy: f64 = reference
        .iter()
        .map(|&s| f64::from(s) * f64::from(s))
        .sum();
    if ref_energy <= 1e-9 {
        return None;
    }

    let max_valid_lag = recorded.len() - reference.len();
    let min_lag = ((min_delay_ms.max(0.0) * 0.001) * sr).floor() as usize;
    let max_lag = (((max_delay_ms.max(min_delay_ms) * 0.001) * sr).ceil() as usize)
        .min(max_valid_lag);
    if min_lag > max_lag {
        return None;
    }

    let correlate_at = |lag: usize| -> f64 {
        let slice = &recorded[lag..lag + reference.len()];
        let dot: f64 = reference
            .iter()
            .zip(slice.iter())
            .map(|(&r, &y)| f64::from(r) * f64::from(y))
            .sum();
        dot / ref_energy
    };

    // Stage 1: Stride-4 coarse scan across [min_lag..=max_lag]
    let mut best_coarse_lag = min_lag;
    let mut best_coarse_abs = -1.0_f64;
    let mut coarse_sum_abs = 0.0_f64;
    let mut coarse_count = 0usize;

    let mut lag = min_lag;
    while lag <= max_lag {
        let corr_abs = correlate_at(lag).abs();
        coarse_sum_abs += corr_abs;
        coarse_count += 1;
        if corr_abs > best_coarse_abs {
            best_coarse_abs = corr_abs;
            best_coarse_lag = lag;
        }
        lag += 4;
    }

    if coarse_count == 0 {
        return None;
    }

    // Stage 2: Full-resolution refinement in ±16 samples around best coarse lag
    let fine_start = best_coarse_lag.saturating_sub(16).max(min_lag);
    let fine_end = best_coarse_lag.saturating_add(16).min(max_lag);

    let mut best_lag = best_coarse_lag;
    let mut best_abs = -1.0_f64;
    for l in fine_start..=fine_end {
        let corr_abs = correlate_at(l).abs();
        if corr_abs > best_abs {
            best_abs = corr_abs;
            best_lag = l;
        }
    }

    let mean_bg = (coarse_sum_abs / coarse_count as f64).max(1e-12);
    let snr_ratio = (best_abs / mean_bg) as f32;
    let peak_correlation = best_abs as f32;

    if peak_correlation < 1e-4 || snr_ratio < 3.5 {
        return None;
    }

    Some(CalibrationMatch {
        delay_samples: best_lag,
        delay_ms: (best_lag as f32 * 1000.0) / sr,
        peak_correlation,
        snr_ratio,
    })
}

/// Compute non-negative relative alignment delays (`max_latency - device_latency`)
/// so faster physical outputs are delayed to arrive in sync with the slowest device.
#[must_use]
pub fn compute_alignment_delays_ms(measured_latencies_ms: &[(String, f32)]) -> Vec<(String, f32)> {
    let max_lat = measured_latencies_ms
        .iter()
        .map(|(_, lat)| *lat)
        .fold(0.0_f32, f32::max);

    measured_latencies_ms
        .iter()
        .map(|(id, lat)| {
            let align = (max_lat - *lat).max(0.0).clamp(0.0, 2000.0);
            (id.clone(), align)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_delayed_recording(
        chirp: &[f32],
        sr: f32,
        delay_ms: f32,
        total_ms: f32,
        noise_amp: f32,
    ) -> Vec<f32> {
        let total = ((total_ms * 0.001) * sr).round() as usize;
        let lag = ((delay_ms * 0.001) * sr).round() as usize;
        let mut rec = vec![0.0_f32; total];
        // Deterministic pseudo-noise LCG
        let mut state = 0x1234_5678_u32;
        for s in &mut rec {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let u = ((state >> 8) as f32 / 16_777_216.0) * 2.0 - 1.0;
            *s = u * noise_amp;
        }
        for (i, &c) in chirp.iter().enumerate() {
            if lag + i < rec.len() {
                rec[lag + i] += c * 0.5;
            }
        }
        rec
    }

    #[test]
    fn estimate_acoustic_delay_recovers_wired_and_bluetooth_latencies() {
        let sr = 48_000.0;
        let chirp = generate_log_chirp(sr, 60.0, 400.0, 4000.0, 0.25);

        for expected_ms in [22.5_f32, 183.0_f32] {
            let rec = synth_delayed_recording(&chirp, sr, expected_ms, 500.0, 0.005);
            let m = estimate_acoustic_delay(&chirp, &rec, sr, 2.0, 400.0)
                .expect("chirp should be detected");
            assert!(
                (m.delay_ms - expected_ms).abs() <= 0.5,
                "expected {expected_ms} ms, got {} ms (snr={})",
                m.delay_ms,
                m.snr_ratio
            );
        }
    }

    #[test]
    fn silent_recording_returns_none() {
        let sr = 48_000.0;
        let chirp = generate_log_chirp(sr, 60.0, 400.0, 4000.0, 0.25);
        let silence = vec![0.0_f32; 24_000];
        assert!(estimate_acoustic_delay(&chirp, &silence, sr, 2.0, 400.0).is_none());
    }

    #[test]
    fn compute_alignment_delays_sets_slowest_to_zero_and_delays_faster() {
        let measured = vec![
            ("usb-dac".to_string(), 18.0_f32),
            ("bt-speaker".to_string(), 182.5_f32),
            ("hdmi".to_string(), 42.5_f32),
        ];
        let aligned = compute_alignment_delays_ms(&measured);
        assert_eq!(aligned.len(), 3);
        assert!((aligned[0].1 - 164.5).abs() < 1e-4);
        assert!((aligned[1].1 - 0.0).abs() < 1e-4);
        assert!((aligned[2].1 - 140.0).abs() < 1e-4);
    }
}
