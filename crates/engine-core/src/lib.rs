//! `engine-core`: Platform-agnostic audio engine controller, lock-free state
//! synchronization, PI clock-drift compensation, IPC protocol, and preset persistence.

pub mod clock_sync;
pub mod ipc;
pub mod profile;
pub mod rt;
pub mod traits;

use arc_swap::ArcSwap;
use core_dsp::graph::DspGraphConfig;
use profile::EngineProfile;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use traits::BusTelemetry;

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
        }
    }
}

impl AtomicBusTelemetry {
    /// Audio-thread write (lock-free, zero allocations).
    #[inline]
    pub fn store(
        &self,
        peak_db: f32,
        rms_db: f32,
        drift_ppm: f64,
        buffer_fill_pct: f32,
        delay_samples: u32,
        underruns: u64,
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
    /// Monotonically increasing config revision counter.
    generation: AtomicU64,
    /// Per-bus lock-free telemetry slots.
    pub telemetry: Vec<AtomicBusTelemetry>,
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
            generation: AtomicU64::new(1),
            telemetry,
        })
    }

    /// Publish an updated [`EngineProfile`] atomically to both control observers
    /// and the real-time DSP thread without ever blocking the audio callback.
    pub fn publish_profile(&self, new_profile: EngineProfile) {
        let gen_id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let dsp_cfg = new_profile.to_dsp_config(gen_id);
        self.dsp_config.store(Arc::new(dsp_cfg));
        self.dsp_generation.store(gen_id, Ordering::Release);
        self.profile.store(Arc::new(new_profile));
    }

    /// Mutate a cloned copy of the current profile via closure and publish atomically.
    pub fn update_profile(&self, f: impl FnOnce(&mut EngineProfile)) {
        let mut next = (**self.profile.load()).clone();
        f(&mut next);
        self.publish_profile(next);
    }

    /// Collect a lock-free telemetry snapshot for all currently configured buses.
    #[must_use]
    pub fn collect_telemetry(&self) -> Vec<BusTelemetry> {
        let count = self.profile.load().buses.len().min(self.telemetry.len());
        (0..count).map(|i| self.telemetry[i].snapshot(i)).collect()
    }
}
