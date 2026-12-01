//! `engine-core`: Platform-agnostic audio engine controller, lock-free state
//! synchronization, PI clock-drift compensation, IPC protocol, and preset persistence.

pub mod clock_sync;
pub mod ipc;
pub mod profile;
pub mod rt;
pub mod single_instance;
pub mod traits;

use arc_swap::ArcSwap;
use core_dsp::graph::DspGraphConfig;
use core_dsp::spectrum::{compute_visualizer_frame, VIZ_FFT_SIZE};
use profile::EngineProfile;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use traits::{BusTelemetry, VisualizerData};

/// Lock-free atomic telemetry slot shared between the real-time audio/DSP thread
/// and the control/IPC thread (one slot per output bus).
#[derive(Debug)]
pub struct AtomicBusTelemetry {
    peak_db_bits: AtomicU32,
    rms_db_bits: AtomicU32,
    drift_ppm_bits: AtomicU64,
    buffer_fill_pct_bits: AtomicU32,
    delay_samples: AtomicU32,
    underruns: AtomicU64,
    measured_latency_ms_bits: AtomicU32,
    auto_align_delay_ms_bits: AtomicU32,
    dropped_frames: AtomicU64,
    sync_locked: AtomicBool,
}

impl Default for AtomicBusTelemetry {
    fn default() -> Self {
        Self {
            peak_db_bits: AtomicU32::new((-120.0_f32).to_bits()),
            rms_db_bits: AtomicU32::new((-120.0_f32).to_bits()),
            drift_ppm_bits: AtomicU64::new(0.0_f64.to_bits()),
            buffer_fill_pct_bits: AtomicU32::new(0.0_f32.to_bits()),
            delay_samples: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            measured_latency_ms_bits: AtomicU32::new(0.0_f32.to_bits()),
            auto_align_delay_ms_bits: AtomicU32::new(0.0_f32.to_bits()),
            dropped_frames: AtomicU64::new(0),
            sync_locked: AtomicBool::new(false),
        }
    }
}

impl AtomicBusTelemetry {
    /// Audio-thread write (lock-free, zero allocations).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn store(
        &self,
        peak_db: f32,
        rms_db: f32,
        drift_ppm: f64,
        buffer_fill_pct: f32,
        delay_samples: u32,
        underruns: u64,
        measured_latency_ms: f32,
        auto_align_delay_ms: f32,
        dropped_frames: u64,
        sync_locked: bool,
    ) {
        self.peak_db_bits
            .store(peak_db.to_bits(), Ordering::Relaxed);
        self.rms_db_bits.store(rms_db.to_bits(), Ordering::Relaxed);
        self.drift_ppm_bits
            .store(drift_ppm.to_bits(), Ordering::Relaxed);
        self.buffer_fill_pct_bits
            .store(buffer_fill_pct.to_bits(), Ordering::Relaxed);
        self.delay_samples.store(delay_samples, Ordering::Relaxed);
        self.underruns.store(underruns, Ordering::Relaxed);
        self.measured_latency_ms_bits
            .store(measured_latency_ms.to_bits(), Ordering::Relaxed);
        self.auto_align_delay_ms_bits
            .store(auto_align_delay_ms.to_bits(), Ordering::Relaxed);
        self.dropped_frames.store(dropped_frames, Ordering::Relaxed);
        self.sync_locked.store(sync_locked, Ordering::Relaxed);
    }

    /// Control/IPC-thread read snapshot.
    #[inline]
    #[must_use]
    pub fn snapshot(&self, bus_index: usize) -> BusTelemetry {
        BusTelemetry {
            bus_index,
            peak_db: f32::from_bits(self.peak_db_bits.load(Ordering::Relaxed)),
            rms_db: f32::from_bits(self.rms_db_bits.load(Ordering::Relaxed)),
            drift_ppm: f64::from_bits(self.drift_ppm_bits.load(Ordering::Relaxed)),
            buffer_fill_pct: f32::from_bits(self.buffer_fill_pct_bits.load(Ordering::Relaxed)),
            delay_samples: self.delay_samples.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            measured_latency_ms: f32::from_bits(
                self.measured_latency_ms_bits.load(Ordering::Relaxed),
            ),
            auto_align_delay_ms: f32::from_bits(
                self.auto_align_delay_ms_bits.load(Ordering::Relaxed),
            ),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            sync_locked: self.sync_locked.load(Ordering::Relaxed),
        }
    }
}

/// Pre-allocated lock-free circular audio tap for live UI waveform & FFT spectrum.
///
/// Audio thread performs only relaxed atomic stores (`O(block_size)`, zero allocations);
/// control/IPC thread reads the latest window and runs FFT off the audio thread.
pub struct AtomicVisualizerRing {
    samples: Box<[AtomicU32]>,
    write_pos: AtomicUsize,
}

impl Default for AtomicVisualizerRing {
    fn default() -> Self {
        let zero = 0.0_f32.to_bits();
        let samples = (0..VIZ_FFT_SIZE)
            .map(|_| AtomicU32::new(zero))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            samples,
            write_pos: AtomicUsize::new(0),
        }
    }
}

impl AtomicVisualizerRing {
    /// Real-time audio thread push (zero allocations, zero locks).
    #[inline]
    pub fn push(&self, mono_samples: &[f32]) {
        if mono_samples.is_empty() {
            return;
        }
        let mut cursor = self.write_pos.load(Ordering::Relaxed);
        let mask = VIZ_FFT_SIZE - 1;
        for &s in mono_samples {
            self.samples[cursor & mask].store(s.to_bits(), Ordering::Relaxed);
            cursor = cursor.wrapping_add(1);
        }
        self.write_pos.store(cursor, Ordering::Release);
    }

    /// Control/IPC thread snapshot producing ordered oldest-to-newest window + FFT spectrum.
    #[must_use]
    pub fn snapshot(&self, sample_rate: f32) -> VisualizerData {
        let end = self.write_pos.load(Ordering::Acquire);
        let mask = VIZ_FFT_SIZE - 1;
        let mut window = [0.0_f32; VIZ_FFT_SIZE];
        let start = end.wrapping_sub(VIZ_FFT_SIZE);
        for (i, dst) in window.iter_mut().enumerate() {
            let bits = self.samples[start.wrapping_add(i) & mask].load(Ordering::Relaxed);
            let val = f32::from_bits(bits);
            *dst = if val.is_finite() { val } else { 0.0 };
        }
        let (wu, wl, spec) = compute_visualizer_frame(&window, sample_rate);
        VisualizerData {
            wave_upper: wu.to_vec(),
            wave_lower: wl.to_vec(),
            spectrum: spec.to_vec(),
        }
    }
}

/// Shared lock-free state bridge between the control plane (IPC/profile manager)
/// and the real-time DSP audio engine thread.
pub struct SharedEngineState {
    /// Atomically swapped immutable DSP configuration read by the audio thread via `.load_full()`
    /// only when [`SharedEngineState::dsp_generation`] advances.
    pub dsp_config: ArcSwap<DspGraphConfig>,
    /// Published DSP config generation counter stored with `Release` after `dsp_config.store`.
    /// Read with `Acquire` on the real-time DSP thread to avoid touching `ArcSwap` every block.
    pub dsp_generation: AtomicU64,
    /// Current full UI/persisted profile.
    pub profile: ArcSwap<EngineProfile>,
    /// Control-plane serialization lock preventing lost read-modify-write updates across
    /// concurrent IPC requests (never acquired by the real-time DSP thread).
    profile_lock: Mutex<()>,
    /// Monotonically increasing config revision counter.
    generation: AtomicU64,
    /// Per-bus lock-free telemetry slots.
    pub telemetry: Vec<AtomicBusTelemetry>,
    /// Lock-free post-DSP mono audio ring buffer for real-time spectrum/waveform UI.
    visualizer: AtomicVisualizerRing,
}

impl SharedEngineState {
    /// Initialize shared engine state from `initial_profile` with `max_buses` telemetry slots.
    #[must_use]
    pub fn new(initial_profile: EngineProfile, max_buses: usize) -> Arc<Self> {
        let initial_dsp = initial_profile.to_dsp_config(1);
        let telemetry = (0..max_buses)
            .map(|_| AtomicBusTelemetry::default())
            .collect();
        Arc::new(Self {
            dsp_config: ArcSwap::from_pointee(initial_dsp),
            dsp_generation: AtomicU64::new(1),
            profile: ArcSwap::from_pointee(initial_profile),
            profile_lock: Mutex::new(()),
            generation: AtomicU64::new(1),
            telemetry,
            visualizer: AtomicVisualizerRing::default(),
        })
    }

    fn publish_profile_unlocked(&self, new_profile: EngineProfile) {
        let gen_id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let dsp_cfg = new_profile.to_dsp_config(gen_id);
        self.dsp_config.store(Arc::new(dsp_cfg));
        self.dsp_generation.store(gen_id, Ordering::Release);
        self.profile.store(Arc::new(new_profile));
    }

    /// Publish an updated [`EngineProfile`] atomically to both control observers
    /// and the real-time DSP thread without ever blocking the audio callback.
    pub fn publish_profile(&self, new_profile: EngineProfile) {
        let _guard = self
            .profile_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.publish_profile_unlocked(new_profile);
    }

    /// Mutate a cloned copy of the current profile via closure and publish atomically.
    pub fn update_profile(&self, f: impl FnOnce(&mut EngineProfile)) {
        let _guard = self
            .profile_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = (**self.profile.load()).clone();
        f(&mut next);
        self.publish_profile_unlocked(next);
    }

    /// Audio-thread write of mono mix samples for real-time UI visualizers. Zero allocations/locks.
    #[inline]
    pub fn push_visualizer_samples(&self, mono_samples: &[f32]) {
        self.visualizer.push(mono_samples);
    }

    /// Control/IPC-thread snapshot of live waveform envelope + 28-band spectrum.
    #[must_use]
    pub fn snapshot_visualizer(&self) -> VisualizerData {
        let sr = self.profile.load().sample_rate as f32;
        self.visualizer.snapshot(sr)
    }

    /// Collect a lock-free telemetry snapshot for all currently configured buses.
    #[must_use]
    pub fn collect_telemetry(&self) -> Vec<BusTelemetry> {
        let count = self.profile.load().buses.len().min(self.telemetry.len());
        (0..count).map(|i| self.telemetry[i].snapshot(i)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_update_profile_preserves_disjoint_mutations() {
        let state = SharedEngineState::new(EngineProfile::default_profile(), 4);
        std::thread::scope(|s| {
            let st1 = Arc::clone(&state);
            s.spawn(move || {
                for _ in 0..50 {
                    st1.update_profile(|p| p.master_gain_db += 0.1);
                }
            });
            let st2 = Arc::clone(&state);
            s.spawn(move || {
                for _ in 0..50 {
                    st2.update_profile(|p| p.buses[0].gain_db -= 0.1);
                }
            });
        });
        let p = state.profile.load();
        assert!((p.master_gain_db - 5.0).abs() < 1e-3);
        assert!((p.buses[0].gain_db + 5.0).abs() < 1e-3);
    }
}
