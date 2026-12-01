//! Lock-free, real-time-safe audio waveform and 28-band log-frequency spectrum analysis.
//!
//! Uses a fixed 1024-point Hann-windowed radix-2 Cooley-Tukey FFT intended for
//! control-plane / UI telemetry snapshots (~20 Hz) rather than the real-time audio callback.

#![forbid(unsafe_code)]

use std::f32::consts::PI;

/// FFT window size used for live spectrum and waveform analysis.
pub const VIZ_FFT_SIZE: usize = 1024;
/// Number of log-spaced equalizer/spectrum display bars.
pub const VIZ_SPECTRUM_BARS: usize = 28;
/// Number of waveform envelope slices returned per snapshot.
pub const VIZ_WAVE_POINTS: usize = 16;

/// Compute waveform upper/lower envelope slices and 28 log-spaced spectrum bars (`0.0..=1.0`)
/// from the latest `VIZ_FFT_SIZE` mono audio samples ordered oldest-to-newest.
#[must_use]
pub fn compute_visualizer_frame(
    samples: &[f32; VIZ_FFT_SIZE],
    sample_rate: f32,
) -> (
    [f32; VIZ_WAVE_POINTS],
    [f32; VIZ_WAVE_POINTS],
    [f32; VIZ_SPECTRUM_BARS],
) {
    let mut wave_upper = [0.0_f32; VIZ_WAVE_POINTS];
    let mut wave_lower = [0.0_f32; VIZ_WAVE_POINTS];

    // 1. Waveform envelope from newest 512 samples (16 slices of 32 frames ≈ 0.67 ms each at 48 kHz)
    let slice_len = 32usize;
    let start_idx = VIZ_FFT_SIZE - (VIZ_WAVE_POINTS * slice_len);
    for (i, chunk) in samples[start_idx..].chunks_exact(slice_len).enumerate() {
        let mut pos_peak = 0.0_f32;
        let mut neg_peak = 0.0_f32;
        for &s in chunk {
            if s > pos_peak {
                pos_peak = s;
            } else if -s > neg_peak {
                neg_peak = -s;
            }
        }
        // Subtle perceptual curve so quiet passages still register while full-scale stays <= 0.98
        wave_upper[i] = (pos_peak.clamp(0.0, 1.5).powf(0.65) * 0.92).clamp(0.02, 0.98);
        wave_lower[i] = (neg_peak.clamp(0.0, 1.5).powf(0.65) * 0.92).clamp(0.02, 0.98);
    }

    // 2. Hann-windowed 1024-point in-place radix-2 FFT
    let mut re = [0.0_f32; VIZ_FFT_SIZE];
    let mut im = [0.0_f32; VIZ_FFT_SIZE];
    let n_minus_1 = (VIZ_FFT_SIZE - 1) as f32;
    for (i, (&s, dst)) in samples.iter().zip(re.iter_mut()).enumerate() {
        let hann = 0.5 * (1.0 - (2.0 * PI * i as f32 / n_minus_1).cos());
        *dst = s * hann;
    }

    fft_radix2_1024(&mut re, &mut im);

    // 3. Map FFT bins (1..=N/2) into 28 log-spaced frequency bands [32 Hz .. 18 kHz]
    let sr = sample_rate.max(8_000.0);
    let nyquist = sr * 0.5;
    let max_freq = 18_000.0_f32.min(nyquist * 0.92);
    let min_freq = 32.0_f32.min(max_freq * 0.1);
    let bin_hz = sr / VIZ_FFT_SIZE as f32;
    let half = VIZ_FFT_SIZE / 2;

    // Normalize magnitude: Hann coherent gain = 0.5 => divide by N * 0.25 = N / 4
    let norm = 4.0 / VIZ_FFT_SIZE as f32;
    let mut spectrum = [0.0_f32; VIZ_SPECTRUM_BARS];
    let log_min = min_freq.ln();
    let log_max = max_freq.ln();

    for (band, slot) in spectrum.iter_mut().enumerate() {
        let t0 = band as f32 / VIZ_SPECTRUM_BARS as f32;
        let t1 = (band + 1) as f32 / VIZ_SPECTRUM_BARS as f32;
        let f_lo = (log_min + t0 * (log_max - log_min)).exp();
        let f_hi = (log_min + t1 * (log_max - log_min)).exp();

        let b_lo = ((f_lo / bin_hz).floor() as usize).clamp(1, half - 1);
        let b_hi = ((f_hi / bin_hz).ceil() as usize).clamp(b_lo, half - 1);

        let mut peak_mag_sq = 0.0_f32;
        for k in b_lo..=b_hi {
            let mag_sq = re[k] * re[k] + im[k] * im[k];
            if mag_sq > peak_mag_sq {
                peak_mag_sq = mag_sq;
            }
        }

        let mag = peak_mag_sq.sqrt() * norm;
        let db = if mag <= 1e-6 {
            -120.0
        } else {
            20.0 * mag.log10()
        };
        // Map -72 dBFS .. -2 dBFS cleanly to 0.0 .. 1.0
        *slot = ((db + 72.0) / 70.0).clamp(0.0, 1.0);
    }

    (wave_upper, wave_lower, spectrum)
}

fn fft_radix2_1024(re: &mut [f32; VIZ_FFT_SIZE], im: &mut [f32; VIZ_FFT_SIZE]) {
    let n = VIZ_FFT_SIZE;
    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Cooley-Tukey butterfly stages
    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle = -2.0 * PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();

        let mut start = 0usize;
        while start < n {
            let mut w_re = 1.0_f32;
            let mut w_im = 0.0_f32;
            for k in 0..half {
                let even = start + k;
                let odd = even + half;
                let tr = re[odd] * w_re - im[odd] * w_im;
                let ti = re[odd] * w_im + im[odd] * w_re;
                re[odd] = re[even] - tr;
                im[odd] = im[even] - ti;
                re[even] += tr;
                im[even] += ti;

                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            start += len;
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    #[test]
    fn silence_produces_near_zero_spectrum_and_flat_wave() {
        let silence = [0.0_f32; VIZ_FFT_SIZE];
        let (wu, wl, spec) = compute_visualizer_frame(&silence, 48_000.0);
        assert!(wu.iter().all(|&v| v <= 0.03));
        assert!(wl.iter().all(|&v| v <= 0.03));
        assert!(spec.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn pure_1khz_sine_peaks_in_mid_frequency_band() {
        let sr = 48_000.0;
        let mut sig = [0.0_f32; VIZ_FFT_SIZE];
        for (i, slot) in sig.iter_mut().enumerate() {
            *slot = 0.8 * (TAU * 1000.0 * i as f32 / sr).sin();
        }
        let (wu, _wl, spec) = compute_visualizer_frame(&sig, sr);
        assert!(wu.iter().any(|&v| v > 0.6));

        let (peak_idx, &peak_val) = spec
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .expect("non-empty spectrum");
        assert!(peak_val > 0.8, "expected strong 1 kHz peak, got {peak_val}");
        // 1 kHz sits around bar 14..=17 out of 28 log bars spanning 32 Hz..18 kHz
        assert!(
            (13..=17).contains(&peak_idx),
            "expected 1 kHz peak around middle bars, got idx={peak_idx}"
        );
        // Far ends (sub-bass / air) should stay very low compared to the tone
        assert!(spec[0] < 0.25 && spec[27] < 0.25);
    }
}
