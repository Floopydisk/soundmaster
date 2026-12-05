//! Lightweight adaptive cubic Hermite fractional resampler for real-time
//! hardware clock-drift compensation (e.g. `ratio = 1.0 ± 0.0005`).
//!
//! Operates completely allocation-free inside [`FractionalResampler::process_block`]
//! and maintains phase/history continuity seamlessly across block boundaries.

#![forbid(unsafe_code)]

/// Real-time 4-point cubic Hermite fractional resampler (single channel).
#[derive(Debug, Clone)]
pub struct FractionalResampler {
    /// Pre-allocated contiguous work buffer: `[prev_3, prev_2, prev_1, prev_0, input...]`.
    work: Vec<f32>,
    /// Last 4 samples from the previous block (indices `0..4`, oldest to newest).
    history: [f32; 4],
    /// Fractional read cursor relative to the start of the current input slice (`0.0` = `input[0]`).
    /// Internally offset by `+3.0` into `work` so `s0 = work[i-1], s1 = work[i], s2 = work[i+1], s3 = work[i+2]`.
    phase: f64,
    /// True before the first block has seeded history.
    initialized: bool,
}

impl FractionalResampler {
    /// Construct a resampler with pre-allocated scratch capacity for blocks up to `max_block_size`.
    #[must_use]
    pub fn new(max_block_size: usize) -> Self {
        Self {
            work: vec![0.0; max_block_size + 4],
            history: [0.0; 4],
            phase: 0.0,
            initialized: false,
        }
    }

    /// Reset interpolation history and phase accumulator.
    pub fn reset(&mut self) {
        self.history = [0.0; 4];
        self.phase = 0.0;
        self.initialized = false;
    }

    /// Current fractional read cursor relative to the start of the next input block.
    #[inline]
    #[must_use]
    pub fn phase(&self) -> f64 {
        self.phase
    }

    /// Set the fractional read cursor (e.g. to phase-lock a newly mapped channel to an
    /// active channel on the same sink). Non-finite or non-positive values normalize to `0.0`.
    #[inline]
    pub fn set_phase(&mut self, phase: f64) {
        self.phase = if phase.is_finite() && phase > 0.0 {
            phase
        } else {
            0.0
        };
    }

    /// Evaluate 4-point, 3rd-order cubic Hermite (Catmull-Rom) spline at `t in [0, 1)`.
    #[inline]
    fn hermite(s0: f32, s1: f32, s2: f32, s3: f32, t: f32) -> f32 {
        let a = -0.5 * s0 + 1.5 * s1 - 1.5 * s2 + 0.5 * s3;
        let b = s0 - 2.5 * s1 + 2.0 * s2 - 0.5 * s3;
        let c = -0.5 * s0 + 0.5 * s2;
        let d = s1;
        ((a * t + b) * t + c) * t + d
    }

    /// Resample `input` into `output` at playback ratio `ratio = output_rate / input_rate`.
    ///
    /// - `ratio > 1.0`: produces slightly *more* output samples than input samples (upsampling).
    /// - `ratio < 1.0`: produces slightly *fewer* output samples than input samples (downsampling).
    /// - `ratio == 1.0`: 1:1 passthrough (with 2-sample cubic lookahead latency).
    ///
    /// Returns the number of samples written to `output`. Zero heap allocations.
    pub fn process_block(&mut self, input: &[f32], output: &mut [f32], ratio: f64) -> usize {
        if input.is_empty() || output.is_empty() || !ratio.is_finite() || ratio <= 0.0 {
            return 0;
        }

        // Clamp block length to pre-allocated scratch capacity (never allocate on audio thread).
        let max_in = self.work.len().saturating_sub(4);
        let in_len = input.len().min(max_in);
        if in_len == 0 {
            return 0;
        }

        if !self.initialized {
            // Seed history with first input sample so DC signals have zero startup transient.
            self.history = [input[0]; 4];
            self.initialized = true;
        }

        // Assemble contiguous buffer: [4 history samples | in_len new samples]
        self.work[..4].copy_from_slice(&self.history);
        self.work[4..4 + in_len].copy_from_slice(&input[..in_len]);

        // Step through input per output sample is `1.0 / ratio`.
        let step = 1.0 / ratio;
        let total_len = 4 + in_len;
        // We need `idx + 2 < total_len`, where `idx = floor(phase) + 2`.
        // That means `floor(phase) + 4 < total_len` => `phase < in_len as f64`.
        let limit = in_len as f64;

        let mut written = 0usize;
        while self.phase < limit && written < output.len() {
            let int_part = self.phase.floor() as usize;
            let t = (self.phase - int_part as f64) as f32;

            // `base` sits at `work[int_part + 2]`, so `s0..s3` are `[base-1, base, base+1, base+2]`.
            // Since `int_part < in_len`, `int_part + 4 <= total_len - 1` holds!
            let base = int_part + 2;
            debug_assert!(base + 2 < total_len);
            let s0 = self.work[base - 1];
            let s1 = self.work[base];
            let s2 = self.work[base + 1];
            let s3 = self.work[base + 2];

            output[written] = Self::hermite(s0, s1, s2, s3, t);
            written += 1;
            self.phase += step;
        }

        // Shift phase relative to next block and save last 4 samples as history.
        self.phase -= in_len as f64;
        if self.phase < 0.0 {
            self.phase = 0.0;
        }
        self.history
            .copy_from_slice(&self.work[total_len - 4..total_len]);

        written
    }
}

/// Stereo convenience wrapper combining two synchronized [`FractionalResampler`] channels.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    left: FractionalResampler,
    right: FractionalResampler,
}

impl StereoResampler {
    /// Allocate stereo resampler for blocks up to `max_block_size` frames.
    #[must_use]
    pub fn new(max_block_size: usize) -> Self {
        Self {
            left: FractionalResampler::new(max_block_size),
            right: FractionalResampler::new(max_block_size),
        }
    }

    /// Reset both channels.
    pub fn reset(&mut self) {
        self.left.reset();
        self.right.reset();
    }

    /// Resample planar stereo buffers with identical `ratio`. Returns frames written.
    pub fn process_planar(
        &mut self,
        in_l: &[f32],
        in_r: &[f32],
        out_l: &mut [f32],
        out_r: &mut [f32],
        ratio: f64,
    ) -> usize {
        let nl = self.left.process_block(in_l, out_l, ratio);
        let nr = self.right.process_block(in_r, out_r, ratio);
        nl.min(nr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn unity_ratio_passthrough_after_latency() {
        let mut r = FractionalResampler::new(256);
        let input: Vec<f32> = (0..128).map(|i| (i as f32 * 0.1).sin()).collect();
        let mut output = vec![0.0; 256];

        let n = r.process_block(&input, &mut output, 1.0);
        assert_eq!(n, 128);
        // Hermite has 2-sample lookahead latency: output[k + 2] == input[k]
        for k in 0..120 {
            assert!(
                (output[k + 2] - input[k]).abs() < 1e-5,
                "mismatch at {k}: out={}, in={}",
                output[k + 2],
                input[k]
            );
        }
    }

    #[test]
    fn upsampling_and_downsampling_counts() {
        let input = vec![0.5_f32; 100];

        let mut up = FractionalResampler::new(256);
        let mut out_up = vec![0.0; 256];
        let n_up = up.process_block(&input, &mut out_up, 2.0);
        assert_eq!(n_up, 200);
        for &s in &out_up[..n_up] {
            assert!((s - 0.5).abs() < 1e-5);
        }

        let mut down = FractionalResampler::new(256);
        let mut out_down = vec![0.0; 256];
        let n_down = down.process_block(&input, &mut out_down, 0.5);
        assert_eq!(n_down, 50);
        for &s in &out_down[..n_down] {
            assert!((s - 0.5).abs() < 1e-5);
        }
    }

    #[test]
    fn dc_signal_preserved_at_drift_ratios() {
        let mut r = FractionalResampler::new(512);
        let input = vec![1.0_f32; 256];
        let mut output = vec![0.0; 300];

        for ratio in [0.9995, 1.0, 1.0005] {
            let n = r.process_block(&input, &mut output, ratio);
            assert!((254..=258).contains(&n));
            for &s in &output[..n] {
                assert!((s - 1.0).abs() < 1e-5, "DC drifted to {s} at ratio {ratio}");
            }
        }
    }

    #[test]
    fn block_boundary_continuity_on_sine() {
        let sr = 48_000.0;
        let freq = 440.0;
        let total = 64 * 16;
        let sine: Vec<f32> = (0..total)
            .map(|i| (2.0 * PI * freq * i as f32 / sr).sin())
            .collect();

        let mut r = FractionalResampler::new(128);
        let mut stitched = Vec::new();
        let mut chunk_out = vec![0.0; 128];

        for chunk in sine.chunks(64) {
            let n = r.process_block(chunk, &mut chunk_out, 1.0001);
            stitched.extend_from_slice(&chunk_out[..n]);
        }

        // Max expected sample-to-sample step for 440 Hz @ 48 kHz is ~2*pi*440/48000 ≈ 0.0576
        let max_delta = stitched[8..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_delta < 0.08,
            "discontinuity across block boundary detected: max_delta={max_delta}"
        );
    }

    #[test]
    fn phase_getter_and_setter_preserve_alignment_and_sanitize() {
        let mut r0 = FractionalResampler::new(480);
        let mut r1 = FractionalResampler::new(480);
        let input: Vec<f32> = (0..480).map(|i| (i as f32 * 0.05).sin()).collect();
        let mut out0 = vec![0.0; 512];
        let mut out1 = vec![0.0; 512];

        // Advance r0 at +500 ppm and -500 ppm to verify phase() reflects non-zero fractional state.
        for ratio in [1.0005, 0.9995] {
            r0.reset();
            for _ in 0..3 {
                let _ = r0.process_block(&input, &mut out0, ratio);
            }
            let p = r0.phase();
            assert!(p > 0.0, "expected non-zero phase at ratio={ratio}, got {p}");

            // Resetting and calling set_phase must survive initial history seeding in process_block.
            r1.reset();
            r1.set_phase(p);
            assert!((r1.phase() - p).abs() < 1e-12);

            let n0 = r0.process_block(&input, &mut out0, ratio);
            let n1 = r1.process_block(&input, &mut out1, ratio);
            assert_eq!(n0, n1, "sample counts diverged at ratio={ratio}");
            assert!((r0.phase() - r1.phase()).abs() < 1e-12);
        }

        // Invalid / non-positive values normalize to +0.0.
        for bad in [-1.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            r1.set_phase(bad);
            assert_eq!(r1.phase().to_bits(), 0.0_f64.to_bits());
        }
    }
}
