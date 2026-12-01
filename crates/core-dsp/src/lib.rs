//! `core-dsp`: Pure, OS-agnostic real-time DSP engine.
//!
//! All audio processing paths (`process_sample`, `process_block`, `process_interleaved`,
//! `process_planar`) are strictly real-time safe:
//! - Zero heap allocations
//! - Zero blocking locks
//! - Zero I/O or OS syscalls
//! - Contiguous planar `f32` buffers for cache locality and LLVM auto-vectorization

#![forbid(unsafe_code)]

pub mod biquad;
pub mod calibration;
pub mod crossover;
pub mod delay_line;
pub mod graph;
pub mod limiter;
pub mod matrix;
pub mod metering;
pub mod resampler;
pub mod spectrum;

/// Convert decibels to linear amplitude gain.
/// Values at or below `-120.0` dB map cleanly to `0.0` (hard silence).
#[inline]
#[must_use]
pub fn db_to_linear(db: f32) -> f32 {
    if db <= -120.0 {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Convert linear amplitude to decibels, clamped to `-120.0` dB floor.
#[inline]
#[must_use]
pub fn linear_to_db(linear: f32) -> f32 {
    let abs = linear.abs();
    if abs <= 1e-6 {
        -120.0
    } else {
        (20.0 * abs.log10()).max(-120.0)
    }
}
