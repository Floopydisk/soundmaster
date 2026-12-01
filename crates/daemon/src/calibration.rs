//! Acoustic Calibration Mode: plays a brief 60 ms exponential sine sweep (log-chirp)
//! sequentially through each assigned physical output endpoint, captures it via the
//! system microphone / line-in, estimates true acoustic round-trip latency (including
//! un-reported Bluetooth/HDMI/DSP delays), and locks relative alignment offsets into
//! `delay_ms` and `calibrated_os_latency_ms`.

use crate::sinks::{ManagerEvent, SinkEventSender};
use core_dsp::calibration::{
    compute_alignment_delays_ms, estimate_acoustic_delay, generate_log_chirp,
};
use engine_core::traits::{DeviceEnumerator, DeviceType};
use engine_core::SharedEngineState;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Duration of the calibration sweep in milliseconds.
pub const CHIRP_DURATION_MS: f32 = 60.0;
/// Lower sweep frequency in Hz.
pub const CHIRP_START_HZ: f32 = 400.0;
/// Upper sweep frequency in Hz.
pub const CHIRP_END_HZ: f32 = 4000.0;
/// Gentle playback amplitude (~-9 dBFS) so speakers/ears stay safe during sweep.
pub const CHIRP_AMPLITUDE: f32 = 0.35;

/// Deterministic 64-bit FNV-1a hash of a device ID string so the real-time DSP
/// thread can match target devices without allocating or acquiring locks.
#[inline]
#[must_use]
pub fn hash_device_id(id: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

/// Shared lock-free coordination state between the calibration control thread
/// and the real-time DSP output fan-out thread.
#[derive(Debug)]
pub struct CalibrationShared {
    pub trigger_counter: AtomicU64,
    pub target_device_hash: AtomicU64,
    pub recorded_frames_counter: AtomicU64,
    pub trigger_rec_frame: AtomicU64,
    pub active: AtomicBool,
    pub cancel: AtomicBool,
    pub status: Mutex<String>,
}

impl Default for CalibrationShared {
    fn default() -> Self {
        Self {
            trigger_counter: AtomicU64::new(0),
            target_device_hash: AtomicU64::new(0),
            recorded_frames_counter: AtomicU64::new(0),
            trigger_rec_frame: AtomicU64::new(0),
            active: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            status: Mutex::new(String::new()),
        }
    }
}

impl CalibrationShared {
    /// Request the DSP thread to inject one chirp exclusively into `device_id`.
    pub fn trigger_for(&self, device_id: &str) {
        self.target_device_hash
            .store(hash_device_id(device_id), Ordering::Release);
        self.trigger_counter.fetch_add(1, Ordering::AcqRel);
    }

    /// Update human-readable calibration status text (control plane only).
    pub fn set_status(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.status.lock() {
            *g = msg.into();
        }
    }

    /// Read current calibration status text (control plane only).
    #[must_use]
    pub fn status_text(&self) -> String {
        self.status
            .lock()
            .map_or_else(|_| String::new(), |g| g.clone())
    }
}

/// Pre-allocated real-time chirp injector owned by the DSP thread.
///
/// Zero heap allocations and zero locks inside all per-block methods.
pub struct CalibrationChirpInjector {
    chirp: Vec<f32>,
    seen_trigger: u64,
    active: bool,
    target_device_hash: u64,
    sample_pos: usize,
}

impl CalibrationChirpInjector {
    /// Pre-generate the reference log-chirp once at DSP thread startup.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        Self {
            chirp: generate_log_chirp(
                sample_rate,
                CHIRP_DURATION_MS,
                CHIRP_START_HZ,
                CHIRP_END_HZ,
                CHIRP_AMPLITUDE,
            ),
            seen_trigger: 0,
            active: false,
            target_device_hash: 0,
            sample_pos: 0,
        }
    }

    /// Poll for new calibration chirp triggers once per DSP block.
    #[inline]
    pub fn poll(&mut self, shared: &CalibrationShared) {
        let trig = shared.trigger_counter.load(Ordering::Acquire);
        if trig != self.seen_trigger {
            self.seen_trigger = trig;
            self.target_device_hash = shared.target_device_hash.load(Ordering::Acquire);
            self.sample_pos = 0;
            self.active = !self.chirp.is_empty();
            let rec_now = shared.recorded_frames_counter.load(Ordering::Acquire);
            shared.trigger_rec_frame.store(rec_now, Ordering::Release);
        }
    }

    /// If calibration is currently injecting onto `device_id`, overwrite mapped channels
    /// in interleaved `out_interleaved` (`frames` frames * `channels`) with the isolated
    /// calibration chirp and advance `sample_pos`.
    #[inline]
    pub fn apply_to_interleaved(
        &mut self,
        device_id: &str,
        out_interleaved: &mut [f32],
        channels: usize,
        channel_map: &[Option<usize>],
    ) {
        if !self.active || hash_device_id(device_id) != self.target_device_hash {
            return;
        }

        for frame in out_interleaved.chunks_exact_mut(channels) {
            if self.sample_pos >= self.chirp.len() {
                self.active = false;
                break;
            }
            let sample = self.chirp[self.sample_pos];
            self.sample_pos += 1;
            for (ch, out) in frame.iter_mut().enumerate() {
                *out = if channel_map.get(ch).copied().flatten().is_some() {
                    sample
                } else {
                    0.0
                };
            }
        }
    }
}

/// Spawn the background acoustic calibration worker if not already running.
pub fn start_acoustic_calibration<B>(
    backend: B,
    state: Arc<SharedEngineState>,
    sink_events: SinkEventSender,
    shared: Arc<CalibrationShared>,
    sample_rate: u32,
    input_device_id: Option<String>,
) -> anyhow::Result<()>
where
    B: DeviceEnumerator + Send + 'static,
{
    if shared
        .active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        anyhow::bail!("acoustic calibration is already running");
    }

    shared.cancel.store(false, Ordering::Release);
    shared.set_status("Preparing acoustic calibration...");

    thread::Builder::new()
        .name("soundmaster-cal".to_string())
        .spawn(move || {
            run_calibration_worker(
                &backend,
                &state,
                &sink_events,
                &shared,
                sample_rate,
                input_device_id.as_deref(),
            );
            shared.active.store(false, Ordering::Release);
        })?;

    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_calibration_worker<B: DeviceEnumerator>(
    backend: &B,
    state: &Arc<SharedEngineState>,
    sink_events: &SinkEventSender,
    shared: &CalibrationShared,
    sample_rate: u32,
    input_device_id: Option<&str>,
) {
    let devices = match backend.enumerate_outputs() {
        Ok(list) => list,
        Err(err) => {
            shared.set_status(format!("Calibration aborted: enumeration failed ({err})"));
            return;
        }
    };

    let profile = state.profile.load();
    let mut seen = HashSet::new();
    let mut targets: Vec<(String, String)> = Vec::new();
    for bus in &profile.buses {
        if bus.device_id.is_empty() || !seen.insert(bus.device_id.clone()) {
            continue;
        }
        if let Some(dev) = devices.iter().find(|d| d.id == bus.device_id) {
            if dev.device_type != DeviceType::Virtual {
                targets.push((dev.id.clone(), dev.name.clone()));
            }
        }
    }

    if targets.is_empty() {
        shared.set_status("Assign at least one physical output device before calibrating");
        return;
    }

    let sr_f32 = sample_rate as f32;
    let reference = generate_log_chirp(
        sr_f32,
        CHIRP_DURATION_MS,
        CHIRP_START_HZ,
        CHIRP_END_HZ,
        CHIRP_AMPLITUDE,
    );

    let mut measured: Vec<(String, String, f32)> = Vec::new();
    let mut mic_label = String::from("Mic");

    for (dev_id, dev_name) in &targets {
        if shared.cancel.load(Ordering::Acquire) {
            shared.set_status("Acoustic calibration cancelled");
            return;
        }

        shared.set_status(format!("Calibrating '{dev_name}' — playing chirp..."));
        shared.recorded_frames_counter.store(0, Ordering::Release);
        shared.trigger_rec_frame.store(0, Ordering::Release);

        #[cfg(windows)]
        let rec_result = {
            let input_id = input_device_id.map(str::to_owned);
            let rec_counter = Arc::new(AtomicU64::new(0));
            let rec_counter_mirror = Arc::clone(&rec_counter);
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_mirror = Arc::clone(&cancel_flag);

            let rec_handle = thread::Builder::new()
                .name("cal-mic-rec".to_string())
                .spawn(move || {
                    backend_windows::wasapi_cap::record_calibration_input(
                        input_id.as_deref(),
                        sample_rate,
                        950,
                        &rec_counter_mirror,
                        &cancel_mirror,
                    )
                });

            // Wait for mic stream warmup (~140 ms) while forwarding frame progress to shared counter.
            for _ in 0..14 {
                if shared.cancel.load(Ordering::Acquire) {
                    cancel_flag.store(true, Ordering::Release);
                    break;
                }
                shared
                    .recorded_frames_counter
                    .store(rec_counter.load(Ordering::Acquire), Ordering::Release);
                thread::sleep(Duration::from_millis(10));
            }

            if shared.cancel.load(Ordering::Acquire) {
                cancel_flag.store(true, Ordering::Release);
                if let Ok(h) = rec_handle {
                    let _ = h.join();
                }
                shared.set_status("Acoustic calibration cancelled");
                return;
            }

            shared.trigger_for(dev_id);

            // Keep mirroring recorded frames and propagate cancellation while recorder runs.
            for _ in 0..41 {
                if shared.cancel.load(Ordering::Acquire) {
                    cancel_flag.store(true, Ordering::Release);
                    break;
                }
                shared
                    .recorded_frames_counter
                    .store(rec_counter.load(Ordering::Acquire), Ordering::Release);
                thread::sleep(Duration::from_millis(20));
            }
            if shared.cancel.load(Ordering::Acquire) {
                cancel_flag.store(true, Ordering::Release);
            }
            match rec_handle {
                Ok(h) => match h.join() {
                    Ok(r) => r,
                    Err(_) => Err(anyhow::anyhow!("calibration capture thread panicked")),
                },
                Err(e) => Err(anyhow::anyhow!("failed to spawn calibration capture: {e}")),
            }
        };

        #[cfg(not(windows))]
        let rec_result: anyhow::Result<(Vec<f32>, String)> = {
            let _ = (&input_device_id, dev_id);
            Err(anyhow::anyhow!(
                "acoustic mic capture requires Windows WASAPI (Linux Phase 2 pending)"
            ))
        };

        match rec_result {
            Ok((recorded, captured_mic_name)) => {
                mic_label = captured_mic_name;
                let trig_frame = shared.trigger_rec_frame.load(Ordering::Acquire) as usize;
                let slice = recorded.get(trig_frame.min(recorded.len())..).unwrap_or(&[]);
                if let Some(m) = estimate_acoustic_delay(&reference, slice, sr_f32, 2.0, 750.0) {
                    tracing::info!(
                        device = %dev_name,
                        delay_ms = m.delay_ms,
                        snr = m.snr_ratio,
                        "acoustic calibration chirp detected"
                    );
                    measured.push((dev_id.clone(), dev_name.clone(), m.delay_ms));
                } else {
                    tracing::warn!(
                        device = %dev_name,
                        "acoustic calibration chirp not detected above noise floor"
                    );
                    shared.set_status(format!(
                        "Could not hear chirp from '{dev_name}' on '{mic_label}' (check mic/volume)"
                    ));
                    return;
                }
            }
            Err(err) => {
                shared.set_status(format!("Calibration failed: {err:#}"));
                return;
            }
        }

        // Brief quiet gap between speakers so reverberation decays.
        thread::sleep(Duration::from_millis(120));
    }

    if measured.len() == 1 {
        let (dev_id, dev_name, lat_ms) = &measured[0];
        state.update_profile(|p| {
            for bus in &mut p.buses {
                if bus.device_id == *dev_id {
                    bus.calibrated_os_latency_ms = *lat_ms;
                }
            }
        });
        sink_events.send(ManagerEvent::RoutingChanged);
        shared.set_status(format!(
            "Measured '{dev_name}': {lat_ms:.1} ms via {mic_label} (assign 2+ outputs to align)"
        ));
        return;
    }

    let pairs: Vec<(String, f32)> = measured
        .iter()
        .map(|(id, _, lat)| (id.clone(), *lat))
        .collect();
    let aligned = compute_alignment_delays_ms(&pairs);

    state.update_profile(|p| {
        for bus in &mut p.buses {
            if let Some((_, _, lat)) = measured.iter().find(|(id, _, _)| *id == bus.device_id) {
                bus.calibrated_os_latency_ms = *lat;
            }
            if let Some((_, align_ms)) = aligned.iter().find(|(id, _)| *id == bus.device_id) {
                bus.delay_ms = *align_ms;
            }
        }
    });
    sink_events.send(ManagerEvent::RoutingChanged);

    let summary: Vec<String> = measured
        .iter()
        .zip(aligned.iter())
        .map(|((_, name, lat), (_, align))| format!("{name}: {lat:.1}ms (+{align:.1}ms)"))
        .collect();
    shared.set_status(format!("Calibrated via {mic_label}: {}", summary.join(" · ")));
}
