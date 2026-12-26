//! Multi-channel output sink management, lock-free channel mapping, real-time
//! audio fan-out, and background sink lifecycle reconciliation (`soundmaster-sinks`).

use crate::calibration::{CalibrationChirpInjector, CalibrationShared};
use anyhow::{Context, Result};
use core_dsp::graph::{DspGraph, DspGraphConfig};
use core_dsp::resampler::FractionalResampler;
use engine_core::clock_sync::DriftController;
use engine_core::rt::{frame_floor, push_frames};
use engine_core::traits::{
    AudioOutputStream, DeviceEnumerator, DeviceInfo, DeviceType, OutputTimingSnapshot,
    StreamConfig, StreamFactory,
};
use engine_core::SharedEngineState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Initial backoff delay before recreating a failed output stream.
const INITIAL_RECOVERY_BACKOFF: Duration = Duration::from_millis(250);

/// Maximum bounded backoff delay when an output stream repeatedly fails.
const MAX_RECOVERY_BACKOFF: Duration = Duration::from_secs(4);

/// If a recreated stream runs stably for at least this long before failing again,
/// reset its exponential backoff counter so single transient glitches recover quickly.
const HEALTHY_RESET_WINDOW: Duration = Duration::from_secs(5);

/// Lock-free counters updated by the DSP thread on every audio block so control/IPC
/// queries (`GetStatus`, startup connectivity self-test) can verify live audio flow.
#[derive(Debug, Default)]
pub struct SinkHealthCounters {
    pub active_sinks: AtomicUsize,
    pub total_rendered_frames: AtomicU64,
    pub total_render_underruns: AtomicU64,
    pub total_render_xruns: AtomicU64,
    pub total_render_overruns: AtomicU64,
    pub worst_render_callback_us: AtomicU64,
    pub negotiated_render_quantum: AtomicU32,
    pub negotiated_render_sample_rate: AtomicU32,
    /// Worst measured end-to-end render pipeline latency (SPSC + OS buffer) across active sinks, in µs.
    pub max_pipeline_latency_us: AtomicU32,
}

/// Maximum number of channels supported per output hardware device.
pub const MAX_DEVICE_CHANNELS: usize = 8;

/// Maximum number of concurrent output sinks driven by the real-time DSP thread.
pub const MAX_SINKS: usize = 16;

/// Capacity of the SPSC sink command queue (`SinkManager` -> DSP thread).
pub const SINK_COMMAND_QUEUE_CAPACITY: usize = 32;

/// Capacity of the SPSC garbage queue deferring deallocations off the DSP thread.
pub const GARBAGE_QUEUE_CAPACITY: usize = 64;

/// Fixed DSP-thread overflow buffer used if the garbage ring buffer is temporarily full.
pub const GARBAGE_OVERFLOW_SLOTS: usize = 8;

/// Heap-owning objects retired by the real-time DSP thread for deallocation on a
/// non-real-time control thread.
pub enum Garbage {
    Config(Arc<DspGraphConfig>),
    #[allow(dead_code)] // Variant owns the sink until dropped off the real-time thread
    Sink(Box<ActiveOutputSink>),
    #[allow(dead_code)] // Variant owns the device ID string until dropped off the real-time thread
    DeviceId(String),
}

/// Zero-allocation helper owned by the DSP thread that defers drops of [`Garbage`]
/// to `SinkManager` via an SPSC ring buffer backed by a fixed 8-slot overflow array.
pub struct GarbageRetirer {
    tx: rtrb::Producer<Garbage>,
    overflow: [Option<Garbage>; GARBAGE_OVERFLOW_SLOTS],
}

impl GarbageRetirer {
    #[must_use]
    pub fn new(tx: rtrb::Producer<Garbage>) -> Self {
        Self {
            tx,
            overflow: std::array::from_fn(|_| None),
        }
    }

    /// Retry pushing any overflowed items into the SPSC garbage ring buffer.
    pub fn flush(&mut self) {
        for slot in &mut self.overflow {
            if slot.is_none() {
                continue;
            }
            if self.tx.is_full() {
                break;
            }
            if let Some(item) = slot.take() {
                if let Err(rtrb::PushError::Full(returned)) = self.tx.push(item) {
                    *slot = Some(returned);
                    break;
                }
            }
        }
    }

    /// Returns `true` if at least `count` items can be retired without dropping on the calling thread.
    #[inline]
    #[must_use]
    pub fn has_capacity_for(&self, count: usize) -> bool {
        let free_overflow = self.overflow.iter().filter(|s| s.is_none()).count();
        self.tx.slots().saturating_add(free_overflow) >= count
    }

    /// Returns `true` if either the ring buffer or the fixed overflow array can accept an item
    /// without dropping it on the calling (audio) thread.
    #[inline]
    #[must_use]
    pub fn has_capacity(&self) -> bool {
        self.has_capacity_for(1)
    }

    /// Defer `item` for off-thread deallocation. Never drops `item` on the audio thread;
    /// returns `Err(item)` only if both the 64-slot ring buffer and all 8 overflow slots are full.
    pub fn retire(&mut self, item: Garbage) -> std::result::Result<(), Garbage> {
        self.flush();
        match self.tx.push(item) {
            Ok(()) => Ok(()),
            Err(rtrb::PushError::Full(returned)) => {
                for slot in &mut self.overflow {
                    if slot.is_none() {
                        *slot = Some(returned);
                        return Ok(());
                    }
                }
                Err(returned)
            }
        }
    }
}

/// Active follower output sink driven by the real-time DSP thread.
pub struct ActiveOutputSink {
    /// Target OS device identifier.
    pub device_id: String,
    /// Active interleaved channel count for this stream (`1..=MAX_DEVICE_CHANNELS`).
    pub channels: usize,
    /// Mapping from device channel index (`0..channels`) to DSP output bus index.
    pub channel_map: [Option<usize>; MAX_DEVICE_CHANNELS],
    /// Per-channel drift-lock resampling enable flags (`true` = resample this channel,
    /// `false` = bypass `FractionalResampler` 1:1 even if another channel on this sink is synced).
    pub channel_auto_sync: [bool; MAX_DEVICE_CHANNELS],
    /// Per-channel cubic Hermite fractional resamplers (zero allocation in audio loop).
    pub resamplers: [FractionalResampler; MAX_DEVICE_CHANNELS],
    /// SPSC producer feeding this device's dedicated render thread.
    pub producer: rtrb::Producer<f32>,
    /// Ring-buffer total capacity in samples.
    pub ring_capacity: usize,
    /// Master-vs-follower PI drift controller.
    pub drift_ctrl: DriftController,
    /// Active platform output stream.
    pub stream: Box<dyn AudioOutputStream>,
    /// Previous `zero_padded_frames()` reading for delta tracking.
    pub prev_zero_padded_frames: u64,
    /// Cumulative frames dropped due to SPSC ring-buffer overruns.
    pub overrun_dropped_frames: u64,
    /// Previous `overrun_dropped_frames` reading for delta tracking.
    pub prev_overrun_dropped_frames: u64,
    /// Latest measured raw render pipeline latency (SPSC + OS buffer, excluding manual/align delay) in ms.
    pub measured_latency_ms: f32,
}

impl ActiveOutputSink {
    /// Returns `true` if at least one active channel on this sink has clock drift-lock enabled.
    #[inline]
    #[must_use]
    pub fn any_auto_sync(&self) -> bool {
        let ch_limit = self.channels.clamp(1, MAX_DEVICE_CHANNELS);
        self.channel_auto_sync[..ch_limit].iter().any(|&v| v)
    }
}

/// Commands sent from [`SinkManager`] to the real-time DSP thread.
pub enum SinkCommand {
    Add(Box<ActiveOutputSink>),
    Remove(String),
}

/// Events waking the background [`SinkManager`] thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerEvent {
    RoutingChanged,
    DevicesChanged,
    /// Non-RT notification that an active output stream hit a fatal error or unexpected disconnect.
    StreamFailed(String),
    Shutdown,
}

/// Thread-safe (`Send + Sync`) sender wrapper for [`ManagerEvent`].
#[derive(Clone)]
pub struct SinkEventSender(Arc<Mutex<mpsc::Sender<ManagerEvent>>>);

impl SinkEventSender {
    #[must_use]
    pub fn new(tx: mpsc::Sender<ManagerEvent>) -> Self {
        Self(Arc::new(Mutex::new(tx)))
    }

    pub fn send(&self, event: ManagerEvent) {
        if let Ok(guard) = self.0.lock() {
            let _ = guard.send(event);
        }
    }
}

/// Populate `out` with the DSP bus index feeding each channel `0..channels.min(MAX_DEVICE_CHANNELS)`
/// of `device_id` without allocating.
///
/// When multiple active buses target the same `(device_id, device_channel)`, the last matching
/// bus wins.
pub fn compute_channel_map(
    cfg: &DspGraphConfig,
    device_id: &str,
    channels: usize,
    out: &mut [Option<usize>; MAX_DEVICE_CHANNELS],
) {
    out.fill(None);
    if device_id.is_empty() || channels == 0 {
        return;
    }
    let ch_limit = channels.min(MAX_DEVICE_CHANNELS);
    for (bus_idx, bus) in cfg.buses.iter().enumerate() {
        if !bus.active || bus.device_id != device_id {
            continue;
        }
        let ch = usize::from(bus.device_channel);
        if ch < ch_limit {
            out[ch] = Some(bus_idx);
        }
    }
}

/// Recompute `sink.channel_map` and per-channel `channel_auto_sync` flags, resetting only
/// those channel resamplers whose assigned bus or drift-lock state changed, and phase-locking
/// newly synced channels to any remaining unchanged synced channel.
pub fn update_sink_channel_map(sink: &mut ActiveOutputSink, cfg: &DspGraphConfig) {
    let prev = sink.channel_map;
    let prev_ch_sync = sink.channel_auto_sync;
    let prev_any_sync = sink.any_auto_sync();

    compute_channel_map(cfg, &sink.device_id, sink.channels, &mut sink.channel_map);
    let ch_limit = sink.channels.clamp(1, MAX_DEVICE_CHANNELS);
    sink.channel_auto_sync = [false; MAX_DEVICE_CHANNELS];
    for ch in 0..ch_limit {
        if let Some(bus_idx) = sink.channel_map[ch] {
            sink.channel_auto_sync[ch] = cfg.buses.get(bus_idx).is_some_and(|b| b.auto_sync);
        }
    }

    let next_any_sync = sink.any_auto_sync();
    let drift_toggled = next_any_sync != prev_any_sync;
    if drift_toggled {
        sink.drift_ctrl.reset();
    }

    let ref_phase = if drift_toggled {
        None
    } else {
        (0..ch_limit)
            .find(|&ch| {
                sink.channel_auto_sync[ch]
                    && prev_ch_sync[ch]
                    && sink.channel_map[ch].is_some()
                    && sink.channel_map[ch] == prev[ch]
            })
            .map(|ch| sink.resamplers[ch].phase())
    };

    for ch in 0..MAX_DEVICE_CHANNELS {
        let sync_changed = sink.channel_auto_sync[ch] != prev_ch_sync[ch];
        let bus_changed = sink.channel_map[ch] != prev[ch];
        if drift_toggled || sync_changed || bus_changed {
            sink.resamplers[ch].reset();
            if sink.channel_auto_sync[ch] {
                if let (Some(_), Some(phase)) = (sink.channel_map[ch], ref_phase) {
                    sink.resamplers[ch].set_phase(phase);
                }
            }
        }
    }
}

/// Recompute channel maps for all active sinks when DSP routing/configuration changes.
pub fn recompute_sink_maps(sinks: &mut [Box<ActiveOutputSink>], cfg: &DspGraphConfig) {
    for sink in sinks {
        update_sink_channel_map(sink, cfg);
    }
}

/// Drain pending [`SinkCommand`]s on the real-time DSP thread without allocating or dropping.
#[allow(clippy::vec_box)] // DSP thread owns `Vec<Box<ActiveOutputSink>>` to match `SinkCommand`/`Garbage`
pub fn drain_sink_commands(
    cmd_rx: &mut rtrb::Consumer<SinkCommand>,
    sinks: &mut Vec<Box<ActiveOutputSink>>,
    cfg: &DspGraphConfig,
    garbage: &mut GarbageRetirer,
) {
    // Each `Remove` can retire both the sink and the command's `String` (2 garbage slots).
    while garbage.has_capacity_for(2) {
        let Ok(cmd) = cmd_rx.pop() else {
            break;
        };
        match cmd {
            SinkCommand::Add(mut sink) => {
                update_sink_channel_map(&mut sink, cfg);
                if sinks.len() < MAX_SINKS {
                    sinks.push(sink);
                } else {
                    let _ = garbage.retire(Garbage::Sink(sink));
                }
            }
            SinkCommand::Remove(id) => {
                if let Some(pos) = sinks.iter().position(|s| s.device_id == id) {
                    let old = sinks.swap_remove(pos);
                    let _ = garbage.retire(Garbage::Sink(old));
                }
                let _ = garbage.retire(Garbage::DeviceId(id));
            }
        }
    }
}

/// Estimate sink pipeline latency in ms without running the PI drift controller
/// (used when `auto_sync` is bypassed to save CPU while keeping live latency readouts accurate).
#[inline]
fn instant_pipeline_latency_ms(
    spsc_fill_samples: usize,
    channels: usize,
    sample_rate: f32,
    timing: &OutputTimingSnapshot,
) -> f32 {
    let sr = sample_rate.max(8000.0);
    let spsc_ms = ((spsc_fill_samples as f32 / channels.max(1) as f32) / sr) * 1000.0;
    if timing.valid {
        let padding_ms = (timing.os_padding_frames as f32 / sr) * 1000.0;
        let os_ms = padding_ms.max(timing.stream_latency_ms.max(0.0));
        spsc_ms + os_ms
    } else {
        spsc_ms
    }
}

/// Resample (when `auto_sync` is enabled) or bypass 1:1 (when disabled), interleave,
/// apply cross-output auto-alignment trims, push frames to all active output sinks,
/// and update lock-free per-bus telemetry.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn fan_out_sinks(
    sinks: &mut [Box<ActiveOutputSink>],
    graph: &mut DspGraph,
    current_cfg: &DspGraphConfig,
    state: &SharedEngineState,
    health: &SinkHealthCounters,
    sample_rate: f32,
    resampled_chs: &mut [Vec<f32>; MAX_DEVICE_CHANNELS],
    out_interleaved: &mut [f32],
    mut calibration: Option<(&mut CalibrationChirpInjector, &CalibrationShared)>,
) {
    if let Some((ref mut inj, cal_shared)) = calibration {
        inj.poll(cal_shared);
    }

    // Step 1: Cross-output latency auto-alignment across buses that explicitly opt into
    // `auto_align` (strictly decoupled from `auto_sync` clock drift-lock resampling, and
    // never cancelling out user manual `delay_ms` or calibrated acoustic offsets).
    let mut max_uncal_ms = 0.0_f32;
    let mut max_cal_delta_ms = f32::NEG_INFINITY;
    for sink in sinks.iter() {
        if sink.measured_latency_ms <= 0.0 {
            continue;
        }
        let ch_limit = sink.channels.clamp(1, MAX_DEVICE_CHANNELS);
        for &bus_idx in sink.channel_map[..ch_limit].iter().flatten() {
            if let Some(bcfg) = current_cfg.buses.get(bus_idx) {
                if !bcfg.auto_align {
                    continue;
                }
                if bcfg.calibrated_os_latency_ms > 0.0 {
                    let delta = sink.measured_latency_ms - bcfg.calibrated_os_latency_ms;
                    max_cal_delta_ms = max_cal_delta_ms.max(delta);
                } else {
                    max_uncal_ms = max_uncal_ms.max(sink.measured_latency_ms);
                }
            }
        }
    }

    for sink in sinks.iter() {
        let ch_limit = sink.channels.clamp(1, MAX_DEVICE_CHANNELS);
        for &bus_idx in sink.channel_map[..ch_limit].iter().flatten() {
            if let Some(bcfg) = current_cfg.buses.get(bus_idx) {
                if bcfg.auto_align && sink.measured_latency_ms > 0.0 {
                    let target_trim = if bcfg.calibrated_os_latency_ms > 0.0 {
                        if max_cal_delta_ms.is_finite() {
                            let delta = sink.measured_latency_ms - bcfg.calibrated_os_latency_ms;
                            (max_cal_delta_ms - delta).max(0.0)
                        } else {
                            0.0
                        }
                    } else {
                        (max_uncal_ms - sink.measured_latency_ms).max(0.0)
                    };
                    let current_trim = graph.bus_auto_align_delay_ms(bus_idx);
                    if (target_trim - current_trim).abs() > 0.35 || target_trim == 0.0 {
                        graph.set_bus_auto_align_delay_ms(bus_idx, target_trim);
                    }
                } else {
                    graph.set_bus_auto_align_delay_ms(bus_idx, 0.0);
                }
            }
        }
    }
    for bus_idx in 0..current_cfg.buses.len().min(state.telemetry.len()) {
        let has_sink = sinks.iter().any(|s| {
            let ch = s.channels.clamp(1, MAX_DEVICE_CHANNELS);
            s.channel_map[..ch].contains(&Some(bus_idx))
        });
        if !has_sink {
            graph.set_bus_auto_align_delay_ms(bus_idx, 0.0);
        }
    }

    // Step 2: Per-sink drift-lock (or zero-cost 1:1 bypass) + interleaving + ring push + telemetry.
    let mut rendered_sum = 0u64;
    let mut underruns_sum = 0u64;
    let mut xruns_sum = 0u64;
    let mut overruns_sum = 0u64;
    let mut worst_cb_us = 0u64;
    let mut negotiated_quantum = 0u32;
    let mut negotiated_rate = 0u32;
    let mut max_pipeline_latency_ms = 0.0_f32;
    for sink in sinks.iter_mut() {
        rendered_sum = rendered_sum.saturating_add(sink.stream.rendered_frames());
        xruns_sum = xruns_sum.saturating_add(sink.stream.xrun_count());
        overruns_sum = overruns_sum.saturating_add(sink.stream.callback_overruns());
        worst_cb_us = worst_cb_us.max(sink.stream.worst_callback_us());
        negotiated_quantum = negotiated_quantum.max(sink.stream.negotiated_quantum());
        negotiated_rate = negotiated_rate.max(sink.stream.negotiated_sample_rate());
        let channels = sink.channels.clamp(1, MAX_DEVICE_CHANNELS);
        let fill_samples = sink.ring_capacity.saturating_sub(sink.producer.slots());
        let timing = sink.stream.timing_snapshot();
        let zero_padded = sink.stream.zero_padded_frames();
        let delta_padded = zero_padded.saturating_sub(sink.prev_zero_padded_frames);
        sink.prev_zero_padded_frames = zero_padded;
        let delta_dropped = sink
            .overrun_dropped_frames
            .saturating_sub(sink.prev_overrun_dropped_frames);
        sink.prev_overrun_dropped_frames = sink.overrun_dropped_frames;

        let any_synced = sink.any_auto_sync();
        let frames_out_opt: Option<usize> = if any_synced {
            let ratio = sink.drift_ctrl.update_pipeline(
                fill_samples,
                channels,
                &timing,
                delta_padded,
                delta_dropped,
            );
            sink.measured_latency_ms = sink.drift_ctrl.measured_latency_ms();

            let mut min_frames: Option<usize> = None;
            for ch in 0..channels {
                if let Some(bus_idx) = sink.channel_map[ch] {
                    if sink.channel_auto_sync[ch] {
                        let buf = graph.get_output_buffer(bus_idx);
                        let produced =
                            sink.resamplers[ch].process_block(buf, &mut resampled_chs[ch], ratio);
                        min_frames = Some(match min_frames {
                            Some(prev_min) => prev_min.min(produced),
                            None => produced,
                        });
                    }
                }
            }
            min_frames
        } else {
            // Bypass FractionalResampler completely — zero-cost 1:1 copy.
            let instant_ms =
                instant_pipeline_latency_ms(fill_samples, channels, sample_rate, &timing);
            sink.measured_latency_ms = if sink.measured_latency_ms <= 0.0 {
                instant_ms
            } else {
                0.15 * instant_ms + 0.85 * sink.measured_latency_ms
            };

            let mut min_frames: Option<usize> = None;
            for bus_idx in sink.channel_map[..channels].iter().flatten().copied() {
                let len = graph.get_output_buffer(bus_idx).len();
                min_frames = Some(match min_frames {
                    Some(prev_min) => prev_min.min(len),
                    None => len,
                });
            }
            min_frames
        };

        if let Some(frames_out) = frames_out_opt {
            if frames_out > 0 {
                let max_frames = out_interleaved.len() / channels;
                let frames_clamped = frames_out.min(max_frames);
                let samples_out = frames_clamped * channels;
                for (frame, out_frame) in out_interleaved[..samples_out]
                    .chunks_exact_mut(channels)
                    .enumerate()
                {
                    for (ch, out_sample) in out_frame.iter_mut().enumerate() {
                        *out_sample = if let Some(bus_idx) = sink.channel_map[ch] {
                            if sink.channel_auto_sync[ch] {
                                resampled_chs[ch][frame]
                            } else {
                                let buf = graph.get_output_buffer(bus_idx);
                                if buf.is_empty() {
                                    0.0
                                } else {
                                    buf[frame.min(buf.len() - 1)]
                                }
                            }
                        } else {
                            0.0
                        };
                    }
                }
                if let Some((ref mut inj, _)) = calibration {
                    inj.apply_to_interleaved(
                        &sink.device_id,
                        &mut out_interleaved[..samples_out],
                        channels,
                        &sink.channel_map[..channels],
                    );
                }
                let written = push_frames(
                    &mut sink.producer,
                    &out_interleaved[..samples_out],
                    channels,
                );
                if written < samples_out {
                    let dropped = ((samples_out - written) / channels) as u64;
                    sink.overrun_dropped_frames =
                        sink.overrun_dropped_frames.saturating_add(dropped);
                }
            }
        }

        let fill_pct = if sink.ring_capacity > 0 {
            (fill_samples as f32 / sink.ring_capacity as f32) * 100.0
        } else {
            0.0
        };
        let sink_drift_ppm = if any_synced {
            sink.drift_ctrl.current_drift_ppm()
        } else {
            0.0
        };
        let sink_sync_locked = any_synced && sink.drift_ctrl.is_stable();
        if sink.measured_latency_ms > 0.0 {
            max_pipeline_latency_ms = max_pipeline_latency_ms.max(sink.measured_latency_ms);
        }
        let underruns = sink.stream.underrun_count();
        underruns_sum = underruns_sum.saturating_add(underruns);
        let total_dropped = zero_padded.saturating_add(sink.overrun_dropped_frames);

        for bus_idx in sink.channel_map[..channels].iter().flatten().copied() {
            if let (Some(slot), Some(meter), Some(bcfg)) = (
                state.telemetry.get(bus_idx),
                graph.bus_meter(bus_idx),
                current_cfg.buses.get(bus_idx),
            ) {
                let bus_synced = sink.channel_map[..channels]
                    .iter()
                    .enumerate()
                    .any(|(ch, &b)| b == Some(bus_idx) && sink.channel_auto_sync[ch]);
                let total_delay_ms = graph.bus_total_delay_ms(bus_idx);
                let delay_samples = ((total_delay_ms * 0.001) * sample_rate).round() as u32;
                let auto_align_ms = if bcfg.auto_align {
                    graph.bus_auto_align_delay_ms(bus_idx)
                } else {
                    0.0
                };

                // Report raw render pipeline latency separately from intentional manual/alignment delay.
                slot.store(
                    meter.read_peak_db(),
                    meter.read_rms_db(),
                    if bus_synced { sink_drift_ppm } else { 0.0 },
                    fill_pct,
                    delay_samples,
                    underruns,
                    sink.measured_latency_ms,
                    auto_align_ms,
                    total_dropped,
                    bus_synced && sink_sync_locked,
                );
            }
        }
    }

    health.active_sinks.store(sinks.len(), Ordering::Relaxed);
    health
        .total_rendered_frames
        .store(rendered_sum, Ordering::Relaxed);
    health
        .total_render_underruns
        .store(underruns_sum, Ordering::Relaxed);
    health
        .total_render_xruns
        .store(xruns_sum, Ordering::Relaxed);
    health
        .total_render_overruns
        .store(overruns_sum, Ordering::Relaxed);
    health
        .worst_render_callback_us
        .fetch_max(worst_cb_us, Ordering::Relaxed);
    if negotiated_quantum > 0 {
        health
            .negotiated_render_quantum
            .store(negotiated_quantum, Ordering::Relaxed);
    }
    if negotiated_rate > 0 {
        health
            .negotiated_render_sample_rate
            .store(negotiated_rate, Ordering::Relaxed);
    }
    let pipeline_latency_us = if sinks.is_empty() || max_pipeline_latency_ms <= 0.0 {
        0
    } else {
        (f64::from(max_pipeline_latency_ms) * 1000.0)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32
    };
    health
        .max_pipeline_latency_us
        .store(pipeline_latency_us, Ordering::Relaxed);

    // Publish meter-only telemetry for buses not currently mapped to any active sink.
    for (bus_idx, _bcfg) in current_cfg
        .buses
        .iter()
        .enumerate()
        .take(state.telemetry.len())
    {
        let has_sink = sinks.iter().any(|s| {
            let ch = s.channels.clamp(1, MAX_DEVICE_CHANNELS);
            s.channel_map[..ch].contains(&Some(bus_idx))
        });
        if !has_sink {
            if let (Some(slot), Some(meter)) =
                (state.telemetry.get(bus_idx), graph.bus_meter(bus_idx))
            {
                let delay_samples =
                    ((graph.bus_total_delay_ms(bus_idx) * 0.001) * sample_rate).round() as u32;
                slot.store(
                    meter.read_peak_db(),
                    meter.read_rms_db(),
                    0.0,
                    0.0,
                    delay_samples,
                    0,
                    0.0,
                    0.0,
                    0,
                    false,
                );
            }
        }
    }
}

/// Configuration parameters for [`SinkManager`].
#[derive(Debug, Clone)]
pub struct SinkManagerConfig {
    pub sample_rate: u32,
    pub block_size: usize,
    pub captured_device_id: Option<String>,
}

/// Per-device failure recovery state used for bounded exponential backoff.
#[derive(Debug, Clone)]
struct RecoveryState {
    attempts: u32,
    next_retry_at: Option<Instant>,
    last_attached_at: Option<Instant>,
}

/// Background controller managing physical output streams at runtime and reclaiming
/// retired real-time resources off the audio thread.
pub struct SinkManager<B> {
    backend: B,
    state: Arc<SharedEngineState>,
    devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    cfg: SinkManagerConfig,
    cmd_tx: rtrb::Producer<SinkCommand>,
    garbage_rx: rtrb::Consumer<Garbage>,
    event_rx: mpsc::Receiver<ManagerEvent>,
    /// Tracks `(channels, exclusive_mode)` currently opened per device ID.
    active_devices: HashMap<String, (usize, bool)>,
    /// Tracks stream-failure recovery backoff per device ID.
    recovery_states: HashMap<String, RecoveryState>,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl<B> SinkManager<B>
where
    B: DeviceEnumerator + StreamFactory + Send + 'static,
{
    #[must_use]
    pub fn new(
        backend: B,
        state: Arc<SharedEngineState>,
        devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
        cfg: SinkManagerConfig,
        cmd_tx: rtrb::Producer<SinkCommand>,
        garbage_rx: rtrb::Consumer<Garbage>,
        event_rx: mpsc::Receiver<ManagerEvent>,
    ) -> Self {
        Self {
            backend,
            state,
            devices_cache,
            cfg,
            cmd_tx,
            garbage_rx,
            event_rx,
            active_devices: HashMap::new(),
            recovery_states: HashMap::new(),
            initial_backoff: INITIAL_RECOVERY_BACKOFF,
            max_backoff: MAX_RECOVERY_BACKOFF,
        }
    }

    #[cfg(test)]
    fn with_backoff_bounds(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_backoff = initial;
        self.max_backoff = max;
        self
    }

    fn compute_backoff_duration(initial: Duration, max: Duration, attempts: u32) -> Duration {
        let shift = attempts.saturating_sub(1).min(6);
        let base_ms = initial.as_millis() as u64;
        Duration::from_millis(base_ms.saturating_mul(1u64 << shift)).min(max)
    }

    #[cfg(test)]
    fn backoff_for_attempt(&self, attempts: u32) -> Duration {
        Self::compute_backoff_duration(self.initial_backoff, self.max_backoff, attempts)
    }

    fn schedule_recovery_backoff(&mut self, device_id: &str, now: Instant) -> Duration {
        let initial_backoff = self.initial_backoff;
        let max_backoff = self.max_backoff;
        let entry = self
            .recovery_states
            .entry(device_id.to_string())
            .or_insert(RecoveryState {
                attempts: 0,
                next_retry_at: None,
                last_attached_at: None,
            });
        if entry
            .last_attached_at
            .is_some_and(|attached| now.saturating_duration_since(attached) >= HEALTHY_RESET_WINDOW)
        {
            entry.attempts = 0;
        }
        entry.attempts = entry.attempts.saturating_add(1);
        let delay = Self::compute_backoff_duration(initial_backoff, max_backoff, entry.attempts);
        entry.next_retry_at = Some(now + delay);
        delay
    }

    fn has_due_recoveries(&self, now: Instant) -> bool {
        self.recovery_states
            .values()
            .any(|st| st.next_retry_at.is_some_and(|due| now >= due))
    }

    /// Retire a failed active output sink off the DSP thread and schedule a bounded-backoff
    /// recovery attempt (which will be cancelled automatically in `reconcile` if the device
    /// was physically removed).
    pub fn handle_stream_failed(&mut self, device_id: &str) {
        if self.active_devices.contains_key(device_id) {
            match self.cmd_tx.push(SinkCommand::Remove(device_id.to_string())) {
                Ok(()) => {
                    self.active_devices.remove(device_id);
                    tracing::warn!(
                        device_id = %device_id,
                        "retired failed output sink for automatic recovery"
                    );
                }
                Err(rtrb::PushError::Full(_)) => {
                    tracing::warn!(
                        device_id = %device_id,
                        "sink command queue full while retiring failed stream; will retry"
                    );
                }
            }
        }
        let delay = self.schedule_recovery_backoff(device_id, Instant::now());
        tracing::info!(
            device_id = %device_id,
            retry_in_ms = delay.as_millis() as u64,
            "scheduled bounded recovery backoff for failed output stream"
        );
    }

    /// Drain all pending retired items from the garbage queue, dropping them on this thread.
    pub fn drain_garbage(&mut self) {
        while let Ok(item) = self.garbage_rx.pop() {
            drop(item);
        }
    }

    /// Reconcile currently active output sinks against the profile's wanted devices and
    /// currently enumerated non-virtual, non-captured hardware endpoints.
    pub fn reconcile(&mut self) {
        let now = Instant::now();
        let profile = self.state.profile.load();
        let devices = match self.backend.enumerate_outputs() {
            Ok(list) => {
                if let Ok(mut guard) = self.devices_cache.lock() {
                    guard.clone_from(&list);
                }
                list
            }
            Err(err) => {
                tracing::warn!("sink manager device enumeration failed: {err}");
                return;
            }
        };

        let mut wanted: HashMap<&str, (&DeviceInfo, bool)> = HashMap::new();
        for bus in &profile.buses {
            if bus.device_id.is_empty() {
                continue;
            }
            if let Some(entry) = wanted.get_mut(bus.device_id.as_str()) {
                entry.1 |= bus.exclusive_mode;
                continue;
            }
            if let Some(dev) = devices.iter().find(|d| d.id == bus.device_id) {
                if dev.device_type == DeviceType::Virtual
                    || self.cfg.captured_device_id.as_deref() == Some(dev.id.as_str())
                {
                    continue;
                }
                wanted.insert(dev.id.as_str(), (dev, bus.exclusive_mode));
            }
        }

        // Distinguish removed devices from transient stream errors: if a device is no
        // longer present or no longer wanted, clear its recovery backoff so we never
        // thrash retries on an unplugged endpoint and re-plugging attaches immediately.
        self.recovery_states
            .retain(|id, _| wanted.contains_key(id.as_str()));

        // Remove sinks no longer wanted or whose clamped channel count or exclusive mode changed.
        let to_remove: Vec<String> = self
            .active_devices
            .iter()
            .filter_map(|(id, &(opened_ch, opened_excl))| {
                let keep = wanted.get(id.as_str()).is_some_and(|&(dev, want_excl)| {
                    usize::from(dev.channels).clamp(1, MAX_DEVICE_CHANNELS) == opened_ch
                        && want_excl == opened_excl
                });
                (!keep).then(|| id.clone())
            })
            .collect();

        for id in to_remove {
            match self.cmd_tx.push(SinkCommand::Remove(id.clone())) {
                Ok(()) => {
                    self.active_devices.remove(&id);
                    tracing::info!(device_id = %id, "queued removal of output sink");
                }
                Err(rtrb::PushError::Full(_)) => {
                    tracing::warn!(device_id = %id, "sink command queue full; deferring remove");
                }
            }
        }

        // Add sinks for newly wanted or recovered devices once any backoff window has elapsed.
        for (dev, exclusive_mode) in wanted.into_values() {
            if self.active_devices.contains_key(&dev.id) {
                continue;
            }
            if let Some(rec) = self.recovery_states.get(&dev.id) {
                if rec.next_retry_at.is_some_and(|due| now < due) {
                    continue;
                }
            }
            self.add_sink_for_device(dev, exclusive_mode, now);
        }
    }

    fn add_sink_for_device(&mut self, dev: &DeviceInfo, exclusive_mode: bool, now: Instant) {
        let channels = usize::from(dev.channels).clamp(1, MAX_DEVICE_CHANNELS);
        let stream_cfg = StreamConfig {
            sample_rate: self.cfg.sample_rate,
            channels: channels as u16,
            buffer_size: self.cfg.block_size as u32,
            exclusive_mode,
        };
        let target_ms = dev.device_type.recommended_target_latency_ms();
        let raw_ring_cap = (((target_ms * 4.0 * 0.001) * self.cfg.sample_rate as f32) as usize
            * channels)
            .max(self.cfg.block_size * channels * 4);
        let ring_cap = frame_floor(raw_ring_cap.saturating_add(channels - 1), channels);
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(ring_cap);

        // Pre-fill SPSC ring to its target watermark with silence before starting the OS
        // render stream so initial callbacks never underrun or ratchet target_watermark.
        let target_samples =
            ((target_ms * 0.001) * self.cfg.sample_rate as f32).round() as usize * channels;
        let prefill_samples = frame_floor(target_samples.min(ring_cap / 2), channels);
        if prefill_samples > 0 {
            if let Ok(mut chunk) = prod.write_chunk(prefill_samples) {
                let (s1, s2) = chunk.as_mut_slices();
                s1.fill(0.0);
                s2.fill(0.0);
                chunk.commit_all();
            }
        }

        let mut out_stream = match self.backend.create_output_stream(dev, &stream_cfg, cons) {
            Ok(s) => s,
            Err(err) => {
                let delay = self.schedule_recovery_backoff(&dev.id, now);
                tracing::warn!(
                    device = %dev.name,
                    retry_in_ms = delay.as_millis() as u64,
                    "failed to create output sink: {err}"
                );
                return;
            }
        };
        if let Err(err) = out_stream.start() {
            let delay = self.schedule_recovery_backoff(&dev.id, now);
            tracing::warn!(
                device = %dev.name,
                retry_in_ms = delay.as_millis() as u64,
                "failed to start output sink: {err}"
            );
            return;
        }

        let sink = Box::new(ActiveOutputSink {
            device_id: dev.id.clone(),
            channels,
            channel_map: [None; MAX_DEVICE_CHANNELS],
            channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
            resamplers: std::array::from_fn(|_| FractionalResampler::new(self.cfg.block_size)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl: DriftController::from_latency_ms(
                target_ms,
                self.cfg.sample_rate as f32,
                channels as u16,
            ),
            stream: out_stream,
            prev_zero_padded_frames: 0,
            overrun_dropped_frames: 0,
            prev_overrun_dropped_frames: 0,
            measured_latency_ms: target_ms,
        });

        match self.cmd_tx.push(SinkCommand::Add(sink)) {
            Ok(()) => {
                self.active_devices
                    .insert(dev.id.clone(), (channels, exclusive_mode));
                if let Some(rec) = self.recovery_states.get_mut(&dev.id) {
                    rec.next_retry_at = None;
                    rec.last_attached_at = Some(now);
                }
                tracing::info!(
                    device = %dev.name,
                    channels,
                    exclusive_mode,
                    target_ms,
                    "attached follower render sink"
                );
            }
            Err(rtrb::PushError::Full(SinkCommand::Add(returned))) => {
                tracing::warn!(
                    device = %dev.name,
                    "sink command queue full; dropping unattached sink"
                );
                drop(returned);
            }
            Err(rtrb::PushError::Full(_)) => {}
        }
    }

    /// Run the manager event loop until [`ManagerEvent::Shutdown`] or channel disconnect.
    pub fn run(mut self) {
        tracing::info!("sink manager thread started");
        loop {
            match self.event_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ManagerEvent::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.drain_garbage();
                    break;
                }
                Ok(first_ev) => {
                    self.drain_garbage();
                    let mut failed_ids = Vec::new();
                    if let ManagerEvent::StreamFailed(id) = first_ev {
                        failed_ids.push(id);
                    }
                    let mut shutdown = false;
                    while let Ok(ev) = self.event_rx.try_recv() {
                        match ev {
                            ManagerEvent::Shutdown => {
                                shutdown = true;
                                break;
                            }
                            ManagerEvent::StreamFailed(id) => failed_ids.push(id),
                            ManagerEvent::RoutingChanged | ManagerEvent::DevicesChanged => {}
                        }
                    }
                    if shutdown {
                        self.drain_garbage();
                        break;
                    }
                    for id in failed_ids {
                        self.handle_stream_failed(&id);
                    }
                    self.reconcile();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.drain_garbage();
                    if self.has_due_recoveries(Instant::now()) {
                        self.reconcile();
                    }
                }
            }
        }
        self.drain_garbage();
        tracing::info!("sink manager thread exited");
    }

    /// Spawn the manager on its dedicated `"soundmaster-sinks"` OS thread.
    pub fn spawn(self) -> Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("soundmaster-sinks".to_string())
            .spawn(move || self.run())
            .context("failed to spawn sink manager thread")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_dsp::graph::OutputBusConfig;
    use core_dsp::matrix::{InputChannel, RouteConfig};
    use engine_core::profile::EngineProfile;
    use engine_core::traits::AudioInputStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockOutputStream {
        info: DeviceInfo,
        cfg: StreamConfig,
        running: bool,
        underruns: u64,
        _consumer: Option<rtrb::Consumer<f32>>,
        drops: Option<Arc<AtomicUsize>>,
    }

    impl AudioOutputStream for MockOutputStream {
        fn start(&mut self) -> Result<()> {
            self.running = true;
            Ok(())
        }

        fn stop(&mut self) -> Result<()> {
            self.running = false;
            Ok(())
        }

        fn is_running(&self) -> bool {
            self.running
        }

        fn device_info(&self) -> &DeviceInfo {
            &self.info
        }

        fn stream_config(&self) -> &StreamConfig {
            &self.cfg
        }

        fn underrun_count(&self) -> u64 {
            self.underruns
        }
    }

    impl Drop for MockOutputStream {
        fn drop(&mut self) {
            if let Some(counter) = &self.drops {
                counter.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    struct DummyInputStream {
        cfg: StreamConfig,
    }

    impl AudioInputStream for DummyInputStream {
        fn start(&mut self) -> Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
        fn is_running(&self) -> bool {
            false
        }
        fn stream_config(&self) -> &StreamConfig {
            &self.cfg
        }
    }

    #[derive(Clone)]
    struct MockBackend {
        devices: Arc<Mutex<Vec<DeviceInfo>>>,
        opened_configs: Arc<Mutex<Vec<(String, StreamConfig)>>>,
        drop_counter: Arc<AtomicUsize>,
    }

    impl MockBackend {
        fn new(devices: Vec<DeviceInfo>) -> Self {
            Self {
                devices: Arc::new(Mutex::new(devices)),
                opened_configs: Arc::new(Mutex::new(Vec::new())),
                drop_counter: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl DeviceEnumerator for MockBackend {
        fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
            Ok(self.devices.lock().expect("lock").clone())
        }

        fn default_output(&self) -> Result<Option<DeviceInfo>> {
            Ok(self
                .devices
                .lock()
                .expect("lock")
                .iter()
                .find(|d| d.is_default)
                .cloned())
        }
    }

    impl StreamFactory for MockBackend {
        fn create_output_stream(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            consumer: rtrb::Consumer<f32>,
        ) -> Result<Box<dyn AudioOutputStream>> {
            self.opened_configs
                .lock()
                .expect("lock")
                .push((device.id.clone(), config.clone()));
            Ok(Box::new(MockOutputStream {
                info: device.clone(),
                cfg: config.clone(),
                running: false,
                underruns: 0,
                _consumer: Some(consumer),
                drops: Some(Arc::clone(&self.drop_counter)),
            }))
        }

        fn create_loopback_stream(
            &self,
            _device: &DeviceInfo,
            config: &StreamConfig,
            _producer: rtrb::Producer<f32>,
        ) -> Result<Box<dyn AudioInputStream>> {
            Ok(Box::new(DummyInputStream {
                cfg: config.clone(),
            }))
        }
    }

    fn make_dev(id: &str, channels: u16, is_default: bool, device_type: DeviceType) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: format!("Device {id}"),
            sample_rate: 48_000,
            channels,
            is_default,
            device_type,
        }
    }

    fn make_test_sink(
        device_id: &str,
        channels: usize,
        drops: Option<Arc<AtomicUsize>>,
    ) -> (Box<ActiveOutputSink>, rtrb::Consumer<f32>) {
        let ring_cap = 2048;
        let (prod, cons) = rtrb::RingBuffer::new(ring_cap);
        let dev = make_dev(device_id, channels as u16, false, DeviceType::UsbDac);
        let cfg = StreamConfig {
            sample_rate: 48_000,
            channels: channels as u16,
            buffer_size: 64,
            exclusive_mode: false,
        };
        let sink = Box::new(ActiveOutputSink {
            device_id: device_id.to_string(),
            channels,
            channel_map: [None; MAX_DEVICE_CHANNELS],
            channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
            resamplers: std::array::from_fn(|_| FractionalResampler::new(64)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl: DriftController::from_latency_ms(10.0, 48_000.0, channels as u16),
            prev_zero_padded_frames: 0,
            overrun_dropped_frames: 0,
            prev_overrun_dropped_frames: 0,
            measured_latency_ms: 0.0,
            stream: Box::new(MockOutputStream {
                info: dev,
                cfg,
                running: true,
                underruns: 3,
                _consumer: None,
                drops,
            }),
        });
        (sink, cons)
    }

    fn bus_cfg(device_id: &str, device_channel: u16, active: bool) -> OutputBusConfig {
        OutputBusConfig {
            device_id: device_id.to_string(),
            device_channel,
            active,
            ..OutputBusConfig::default()
        }
    }

    #[test]
    fn compute_channel_map_handles_multi_bus_range_unassigned_and_collision() {
        let cfg = DspGraphConfig {
            generation: 1,
            buses: vec![
                // Bus 0 -> dev-a ch 0
                bus_cfg("dev-a", 0, true),
                // Bus 1 -> dev-a ch 1
                bus_cfg("dev-a", 1, true),
                // Bus 2 -> dev-a ch 1 (collision: must win over Bus 1)
                bus_cfg("dev-a", 1, true),
                // Bus 3 -> dev-a ch 4 (outside 4-channel device range)
                bus_cfg("dev-a", 4, true),
                // Bus 4 -> unassigned (`active = false`) even though device_id matches
                bus_cfg("dev-a", 2, false),
                // Bus 5 -> different device
                bus_cfg("dev-b", 3, true),
                // Bus 6 -> empty device_id
                bus_cfg("", 3, true),
            ],
            ..DspGraphConfig::stereo_passthrough()
        };

        let mut map = [Some(99); MAX_DEVICE_CHANNELS];
        compute_channel_map(&cfg, "dev-a", 4, &mut map);
        assert_eq!(map, [Some(0), Some(2), None, None, None, None, None, None,]);

        // Empty device_id or zero channels clears everything.
        compute_channel_map(&cfg, "", 4, &mut map);
        assert_eq!(map, [None; MAX_DEVICE_CHANNELS]);
        compute_channel_map(&cfg, "dev-a", 0, &mut map);
        assert_eq!(map, [None; MAX_DEVICE_CHANNELS]);
    }

    #[test]
    fn update_sink_channel_map_resets_only_changed_channels() {
        let (mut sink, _cons) = make_test_sink("dev-a", 2, None);
        let cfg1 = DspGraphConfig {
            generation: 1,
            buses: vec![bus_cfg("dev-a", 0, true), bus_cfg("dev-a", 1, true)],
            ..DspGraphConfig::stereo_passthrough()
        };
        update_sink_channel_map(&mut sink, &cfg1);
        assert_eq!(sink.channel_map[0], Some(0));
        assert_eq!(sink.channel_map[1], Some(1));

        // Seed both resamplers with distinct non-zero blocks so they hold state.
        let mut out = [0.0_f32; 32];
        let in0 = [0.5_f32; 16];
        let in1 = [-0.5_f32; 16];
        sink.resamplers[0].process_block(&in0, &mut out, 1.0);
        sink.resamplers[1].process_block(&in1, &mut out, 1.0);

        // Keep ch 0 on bus 0, change ch 1 to bus 2.
        let cfg2 = DspGraphConfig {
            generation: 2,
            buses: vec![
                bus_cfg("dev-a", 0, true),
                bus_cfg("dev-a", 1, false),
                bus_cfg("dev-a", 1, true),
            ],
            ..DspGraphConfig::stereo_passthrough()
        };
        update_sink_channel_map(&mut sink, &cfg2);
        assert_eq!(sink.channel_map[0], Some(0));
        assert_eq!(sink.channel_map[1], Some(2));

        // Feeding zero to ch 0 blends from prior 0.5 history; ch 1 was reset so all-zero output.
        let zeros = [0.0_f32; 8];
        let mut out0 = [0.0_f32; 8];
        let mut out1 = [0.0_f32; 8];
        sink.resamplers[0].process_block(&zeros, &mut out0, 1.0);
        sink.resamplers[1].process_block(&zeros, &mut out1, 1.0);
        assert!(out0.iter().any(|&x| x.abs() > 0.01));
        assert!(out1.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn fan_out_sinks_interleaves_multichannel_zeros_unmapped_and_updates_telemetry() {
        let block_size = 32;
        let sample_rate = 48_000.0;
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;
        profile.buses[0].device_id = "dev-6ch".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];
        profile.buses[1].device_id = "dev-6ch".to_string();
        profile.buses[1].device_channel = 5;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];
        // Bus 2 stays unassigned.

        let state = SharedEngineState::new(profile, 8);
        let cfg = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg);

        let left = vec![0.4_f32; block_size];
        let right = vec![-0.7_f32; block_size];
        graph.process_planar(&left, &right);

        let (mut sink, mut cons) = make_test_sink("dev-6ch", 6, None);
        update_sink_channel_map(&mut sink, &cfg);
        let mut sinks = vec![sink];

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];

        let health = SinkHealthCounters::default();
        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        let avail = cons.slots();
        assert_eq!(avail % 6, 0);
        assert!(avail >= 6 * (block_size - 1));
        let mut popped = vec![0.0_f32; avail];
        let _ = engine_core::rt::pop_frames(&mut cons, &mut popped, 6);

        // Verify channel 0 (~0.4), unmapped channels 1..=4 (strictly 0.0), channel 5 (~-0.7).
        for frame in popped.chunks_exact(6) {
            assert!((frame[0] - 0.4).abs() < 0.05, "ch0={}", frame[0]);
            assert_eq!(frame[1], 0.0);
            assert_eq!(frame[2], 0.0);
            assert_eq!(frame[3], 0.0);
            assert_eq!(frame[4], 0.0);
            assert!((frame[5] - (-0.7)).abs() < 0.05, "ch5={}", frame[5]);
        }

        let tel = state.collect_telemetry();
        assert_eq!(tel[0].underruns, 3);
        assert_eq!(tel[1].underruns, 3);
        // Unattached bus 2 gets meter-only telemetry (`underruns == 0`, `fill == 0`).
        assert_eq!(tel[2].underruns, 0);
        assert_eq!(tel[2].buffer_fill_pct, 0.0);
    }

    #[test]
    fn drain_sink_commands_retires_removed_and_overflow_sinks_to_garbage() {
        let drops = Arc::new(AtomicUsize::new(0));
        let (mut cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(SINK_COMMAND_QUEUE_CAPACITY);
        let (garbage_tx, mut garbage_rx) = rtrb::RingBuffer::new(GARBAGE_QUEUE_CAPACITY);
        let mut garbage = GarbageRetirer::new(garbage_tx);
        let cfg = DspGraphConfig::stereo_passthrough();
        let mut sinks: Vec<Box<ActiveOutputSink>> = Vec::with_capacity(MAX_SINKS);

        for i in 0..=MAX_SINKS {
            let (sink, _cons) = make_test_sink(&format!("dev-{i}"), 2, Some(Arc::clone(&drops)));
            cmd_tx.push(SinkCommand::Add(sink)).expect("push add");
        }
        drain_sink_commands(&mut cmd_rx, &mut sinks, &cfg, &mut garbage);
        assert_eq!(sinks.len(), MAX_SINKS);
        // Overflow sink was NOT dropped on the caller (audio) thread.
        assert_eq!(drops.load(Ordering::Acquire), 0);

        cmd_tx
            .push(SinkCommand::Remove("dev-3".to_string()))
            .expect("push remove");
        drain_sink_commands(&mut cmd_rx, &mut sinks, &cfg, &mut garbage);
        assert_eq!(sinks.len(), MAX_SINKS - 1);
        assert!(!sinks.iter().any(|s| s.device_id == "dev-3"));
        assert_eq!(drops.load(Ordering::Acquire), 0);

        let mut retired_items = 0usize;
        while let Ok(item) = garbage_rx.pop() {
            drop(item);
            retired_items += 1;
        }
        // 1 overflow Sink + 1 removed Sink + 1 removed DeviceId = 3 items
        assert_eq!(retired_items, 3);
        assert_eq!(drops.load(Ordering::Acquire), 2);
    }

    #[test]
    fn sink_manager_reconciles_wanted_devices_channels_and_drains_garbage() {
        let devices = vec![
            make_dev("virt-1", 2, false, DeviceType::Virtual),
            make_dev("cap-1", 2, true, DeviceType::Speakers),
            make_dev("dac-6ch", 6, false, DeviceType::UsbDac),
            make_dev("hp-10ch", 10, false, DeviceType::Headphones),
        ];
        let backend = MockBackend::new(devices);

        let mut profile = EngineProfile::default_profile();
        // Route bus 0 to virtual (must be ignored), bus 1 to captured (ignored),
        // bus 2 to dac-6ch, and add bus 3 -> dac-6ch (distinct wanted set) + bus 4 -> hp-10ch (clamped to 8).
        profile.buses[0].device_id = "virt-1".to_string();
        profile.buses[1].device_id = "cap-1".to_string();
        profile.buses[2].device_id = "dac-6ch".to_string();
        let mut bus3 = profile.buses[0].clone();
        bus3.bus_index = 3;
        bus3.device_id = "dac-6ch".to_string();
        bus3.device_channel = 5;
        let mut bus4 = profile.buses[0].clone();
        bus4.bus_index = 4;
        bus4.device_id = "hp-10ch".to_string();
        bus4.device_channel = 7;
        profile.buses.push(bus3);
        profile.buses.push(bus4);

        let state = SharedEngineState::new(profile, 8);
        let devices_cache = Arc::new(Mutex::new(Vec::new()));
        let (cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(SINK_COMMAND_QUEUE_CAPACITY);
        let (garbage_tx, garbage_rx) = rtrb::RingBuffer::new(GARBAGE_QUEUE_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel();
        let sender = SinkEventSender::new(event_tx);

        let mgr = SinkManager::new(
            backend.clone(),
            Arc::clone(&state),
            devices_cache,
            SinkManagerConfig {
                sample_rate: 48_000,
                block_size: 480,
                captured_device_id: Some("cap-1".to_string()),
            },
            cmd_tx,
            garbage_rx,
            event_rx,
        );
        let handle = mgr.spawn().expect("spawn sink manager");

        let mut garbage = GarbageRetirer::new(garbage_tx);
        let cfg = state.dsp_config.load_full();
        let mut dsp_sinks: Vec<Box<ActiveOutputSink>> = Vec::new();

        sender.send(ManagerEvent::RoutingChanged);
        // Wait briefly for manager thread to enqueue Add commands.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while dsp_sinks.len() < 2 && std::time::Instant::now() < deadline {
            drain_sink_commands(&mut cmd_rx, &mut dsp_sinks, &cfg, &mut garbage);
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(dsp_sinks.len(), 2);
        let dac = dsp_sinks
            .iter()
            .find(|s| s.device_id == "dac-6ch")
            .expect("dac-6ch sink");
        assert_eq!(dac.channels, 6);
        let hp = dsp_sinks
            .iter()
            .find(|s| s.device_id == "hp-10ch")
            .expect("hp-10ch sink");
        assert_eq!(hp.channels, MAX_DEVICE_CHANNELS);

        // Verify StreamConfig passed to backend matched clamped channel counts.
        let opened = backend.opened_configs.lock().expect("lock").clone();
        assert!(opened
            .iter()
            .any(|(id, c)| id == "dac-6ch" && c.channels == 6));
        assert!(opened
            .iter()
            .any(|(id, c)| id == "hp-10ch" && c.channels == 8));
        assert!(!opened.iter().any(|(id, _)| id == "virt-1" || id == "cap-1"));

        // Unassign hp-10ch and verify Remove + off-thread garbage drop.
        state.update_profile(|p| {
            p.buses[4].device_id.clear();
        });
        sender.send(ManagerEvent::RoutingChanged);

        let deadline2 = std::time::Instant::now() + Duration::from_secs(2);
        while dsp_sinks.len() > 1 && std::time::Instant::now() < deadline2 {
            drain_sink_commands(&mut cmd_rx, &mut dsp_sinks, &cfg, &mut garbage);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(dsp_sinks.len(), 1);
        assert_eq!(dsp_sinks[0].device_id, "dac-6ch");

        // Trigger Shutdown and ensure garbage is drained on manager thread.
        sender.send(ManagerEvent::Shutdown);
        handle.join().expect("join sink manager");
        assert!(backend.drop_counter.load(Ordering::Acquire) >= 1);
    }

    fn make_drift_test_sink(
        device_id: &str,
        block_size: usize,
        sample_rate: f32,
        ring_cap: usize,
    ) -> (Box<ActiveOutputSink>, rtrb::Consumer<f32>) {
        let (prod, cons) = rtrb::RingBuffer::new(ring_cap);
        let dev = make_dev(device_id, 2, false, DeviceType::UsbDac);
        let stream_cfg = StreamConfig {
            sample_rate: sample_rate as u32,
            channels: 2,
            buffer_size: block_size as u32,
            exclusive_mode: false,
        };
        let mut drift_ctrl = DriftController::new(1_000_000, sample_rate);
        // Pin controller to +500 ppm (ratio = 1.0005) deterministically across all blocks.
        drift_ctrl.set_gains(1.0, 0.0);
        let sink = Box::new(ActiveOutputSink {
            device_id: device_id.to_string(),
            channels: 2,
            channel_map: [None; MAX_DEVICE_CHANNELS],
            channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
            resamplers: std::array::from_fn(|_| FractionalResampler::new(block_size)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl,
            prev_zero_padded_frames: 0,
            overrun_dropped_frames: 0,
            prev_overrun_dropped_frames: 0,
            measured_latency_ms: 0.0,
            stream: Box::new(MockOutputStream {
                info: dev,
                cfg: stream_cfg,
                running: true,
                underruns: 0,
                _consumer: None,
                drops: None,
            }),
        });
        (sink, cons)
    }

    #[test]
    fn fan_out_sinks_remains_phase_locked_when_remapping_channel_under_drift() {
        let block_size = 480;
        let sample_rate = 48_000.0_f32;
        let freq = 440.0_f32;

        // Start with only channel 0 mapped (bus 0 -> ch 0); bus 1 is unassigned.
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;
        profile.buses[0].device_id = "dev-2ch".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].auto_sync = true;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];
        profile.buses[1].device_id.clear();
        profile.buses[1].device_channel = 1;
        profile.buses[1].auto_sync = true;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

        let state = SharedEngineState::new(profile, 8);
        let cfg1 = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg1);

        let ring_cap = block_size * 2 * 16;
        let (mut sink, mut cons) =
            make_drift_test_sink("dev-2ch", block_size, sample_rate, ring_cap);
        update_sink_channel_map(&mut sink, &cfg1);
        let mut sinks = vec![sink];

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];

        let mut sample_idx = 0usize;
        let mut sine_block = vec![0.0_f32; block_size];
        let mut scratch = vec![0.0_f32; ring_cap];

        let health = SinkHealthCounters::default();
        // Warm up channel 0 for 3 blocks at ratio = 1.0005 so its resampler phase is non-zero.
        for _ in 0..3 {
            for s in &mut sine_block {
                *s = (2.0 * std::f32::consts::PI * freq * sample_idx as f32 / sample_rate).sin();
                sample_idx += 1;
            }
            graph.process_planar(&sine_block, &sine_block);
            fan_out_sinks(
                &mut sinks,
                &mut graph,
                &cfg1,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
                None,
            );
            let avail = cons.slots();
            let _ = engine_core::rt::pop_frames(&mut cons, &mut scratch[..avail], 2);
        }
        let expected_max_ratio = 1.0 + DriftController::DEFAULT_MAX_ADJUSTMENT;
        assert!((sinks[0].drift_ctrl.current_ratio() - expected_max_ratio).abs() < 1e-9);
        let warmup_phase = sinks[0].resamplers[0].phase();
        assert!(warmup_phase > 0.0, "expected non-zero warmup phase");

        // Now assign channel 1 while channel 0 stays active.
        state.update_profile(|p| {
            p.buses[1].device_id = "dev-2ch".to_string();
            p.buses[1].device_channel = 1;
        });
        let cfg2 = state.dsp_config.load_full();
        graph.apply_config(&cfg2);
        update_sink_channel_map(&mut sinks[0], &cfg2);
        assert!((sinks[0].resamplers[1].phase() - warmup_phase).abs() < 1e-12);

        let mut ch0_samples = Vec::with_capacity(200 * (block_size + 2));
        let mut ch1_samples = Vec::with_capacity(200 * (block_size + 2));

        for _ in 0..200 {
            for s in &mut sine_block {
                *s = (2.0 * std::f32::consts::PI * freq * sample_idx as f32 / sample_rate).sin();
                sample_idx += 1;
            }
            graph.process_planar(&sine_block, &sine_block);
            fan_out_sinks(
                &mut sinks,
                &mut graph,
                &cfg2,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
                None,
            );
            let avail = cons.slots();
            assert_eq!(avail % 2, 0);
            let read_samples = engine_core::rt::pop_frames(&mut cons, &mut scratch[..avail], 2);
            for frame in scratch[..read_samples].chunks_exact(2) {
                ch0_samples.push(frame[0]);
                ch1_samples.push(frame[1]);
            }
        }

        // At ratio = 1.0005 over 96,000 input frames, expected output is ~96,048 frames.
        // Without phase-locking, min_frames truncation drops ~48 frames and doubles max_step.
        assert_eq!(ch0_samples.len(), ch1_samples.len());
        assert!(
            ch0_samples.len() >= 96_045,
            "dropped frames detected: produced {} frames (expected ~96048)",
            ch0_samples.len()
        );

        let max_step_ch0 = ch0_samples[8..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        let max_step_ch1 = ch1_samples[8..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(max_step_ch0 < 0.065, "ch0 max_step={max_step_ch0}");
        assert!(max_step_ch1 < 0.065, "ch1 max_step={max_step_ch1}");
    }

    #[test]
    fn fan_out_sinks_bypasses_resampler_when_auto_sync_disabled() {
        let block_size = 32;
        let sample_rate = 48_000.0;
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;
        profile.buses[0].device_id = "dev-bypass".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].auto_sync = false;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];
        profile.buses[1].device_id.clear();

        let state = SharedEngineState::new(profile, 8);
        let cfg = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg);

        let ramp: Vec<f32> = (0..block_size).map(|i| (i as f32 + 1.0) * 0.01).collect();
        let zeros = vec![0.0_f32; block_size];
        graph.process_planar(&ramp, &zeros);

        let (mut sink, mut cons) = make_test_sink("dev-bypass", 2, None);
        // Force a non-1.0 drift ratio to prove the resampler is truly bypassed when auto_sync = false.
        sink.drift_ctrl.set_gains(1.0, 0.0);
        update_sink_channel_map(&mut sink, &cfg);
        assert!(!sink.any_auto_sync());
        let mut sinks = vec![sink];

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
        let health = SinkHealthCounters::default();

        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        let avail = cons.slots();
        assert_eq!(avail, block_size * 2);
        let mut popped = vec![0.0_f32; avail];
        let _ = engine_core::rt::pop_frames(&mut cons, &mut popped, 2);
        for (i, frame) in popped.chunks_exact(2).enumerate() {
            assert_eq!(frame[0], ramp[i], "expected exact 1:1 copy at sample {i}");
            assert_eq!(frame[1], 0.0);
        }

        let tel = state.collect_telemetry();
        assert_eq!(tel[0].drift_ppm, 0.0);
        assert!(!tel[0].sync_locked);
    }

    #[test]
    fn cross_output_auto_alignment_delays_faster_sink_to_match_slower_sink() {
        let block_size = 64;
        let sample_rate = 48_000.0;
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;
        profile.buses[0].device_id = "wired-dac".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].auto_sync = true;
        profile.buses[0].auto_align = true;
        profile.buses[0].calibrated_os_latency_ms = 0.0;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];

        profile.buses[1].device_id = "bt-speaker".to_string();
        profile.buses[1].device_channel = 0;
        profile.buses[1].auto_sync = true;
        profile.buses[1].auto_align = true;
        profile.buses[1].calibrated_os_latency_ms = 0.0;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

        let state = SharedEngineState::new(profile, 8);
        let cfg1 = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg1);

        let (mut wired_sink, mut wired_cons) = make_test_sink("wired-dac", 2, None);
        // Slower BT/buffered sink with 80 ms ring prefill.
        let bt_ring_cap = 16_384;
        let (mut bt_sink, mut bt_cons) =
            make_drift_test_sink("bt-speaker", block_size, sample_rate, bt_ring_cap);
        bt_sink.drift_ctrl = DriftController::from_latency_ms(80.0, sample_rate, 2);

        // Pre-fill rings to 10 ms (480 frames) and 80 ms (3840 frames).
        let wired_prefill = vec![0.0_f32; 480 * 2];
        let _ = engine_core::rt::push_frames(&mut wired_sink.producer, &wired_prefill, 2);
        let bt_prefill = vec![0.0_f32; 3840 * 2];
        let _ = engine_core::rt::push_frames(&mut bt_sink.producer, &bt_prefill, 2);

        update_sink_channel_map(&mut wired_sink, &cfg1);
        update_sink_channel_map(&mut bt_sink, &cfg1);
        let mut sinks = vec![wired_sink, bt_sink];

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
        let health = SinkHealthCounters::default();
        let silence = vec![0.0_f32; block_size];
        let mut pop_buf = vec![0.0_f32; block_size * 2];

        // Run a few blocks so both sinks measure pipeline latency and apply cross-output trim.
        for _ in 0..4 {
            graph.process_planar(&silence, &silence);
            fan_out_sinks(
                &mut sinks,
                &mut graph,
                &cfg1,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
                None,
            );
            let _ = engine_core::rt::pop_frames(&mut wired_cons, &mut pop_buf, 2);
            let _ = engine_core::rt::pop_frames(&mut bt_cons, &mut pop_buf, 2);
        }

        let tel1 = state.collect_telemetry();
        assert!(
            tel1[0].auto_align_delay_ms > 50.0,
            "expected wired bus to receive positive alignment delay, got {}",
            tel1[0].auto_align_delay_ms
        );
        assert!(
            graph.bus_auto_align_delay_ms(0) > 50.0,
            "expected DspGraph bus 0 trim delay > 50 ms"
        );
        assert_eq!(tel1[1].auto_align_delay_ms, 0.0);
        assert_eq!(graph.bus_auto_align_delay_ms(1), 0.0);

        // Disabling auto_align on bus 0 must immediately clear its alignment trim to 0 ms.
        state.update_profile(|p| {
            p.buses[0].auto_align = false;
        });
        let cfg2 = state.dsp_config.load_full();
        graph.apply_config(&cfg2);
        for s in &mut sinks {
            update_sink_channel_map(s, &cfg2);
        }
        graph.process_planar(&silence, &silence);
        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg2,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        let tel2 = state.collect_telemetry();
        assert_eq!(tel2[0].auto_align_delay_ms, 0.0);
        assert_eq!(graph.bus_auto_align_delay_ms(0), 0.0);
    }

    #[test]
    fn cross_output_auto_alignment_preserves_manual_and_calibrated_offsets() {
        let block_size = 480usize;
        let sample_rate = 48_000.0;
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;

        // Bus 0: wired DAC calibrated with 25 ms OS baseline and +155 ms acoustic offset.
        profile.buses[0].device_id = "wired-dac".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].auto_sync = true;
        profile.buses[0].auto_align = true;
        profile.buses[0].calibrated_os_latency_ms = 25.0;
        profile.buses[0].delay_ms = 155.0;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];

        // Bus 1: Bluetooth speaker calibrated with 55 ms OS baseline, later swelling to 70 ms (+15 ms OS drift).
        profile.buses[1].device_id = "bt-speaker".to_string();
        profile.buses[1].device_channel = 0;
        profile.buses[1].auto_sync = true;
        profile.buses[1].auto_align = true;
        profile.buses[1].calibrated_os_latency_ms = 55.0;
        profile.buses[1].delay_ms = 0.0;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

        // Bus 2: uncalibrated sink with user manual delay (+400 ms) must not be cancelled by auto_align.
        profile.buses[2].device_id = "remote-spk".to_string();
        profile.buses[2].device_channel = 0;
        profile.buses[2].auto_sync = true;
        profile.buses[2].auto_align = true;
        profile.buses[2].calibrated_os_latency_ms = 0.0;
        profile.buses[2].delay_ms = 400.0;
        profile.buses[2].routes = vec![RouteConfig::new(InputChannel::MonoSum)];

        let state = SharedEngineState::new(profile, 8);
        let cfg = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg);

        let (mut wired_sink, _wc) =
            make_drift_test_sink("wired-dac", block_size, sample_rate, 8192);
        wired_sink.measured_latency_ms = 25.0;
        let (mut bt_sink, _bc) = make_drift_test_sink("bt-speaker", block_size, sample_rate, 8192);
        bt_sink.drift_ctrl = DriftController::from_latency_ms(70.0, sample_rate, 2);
        bt_sink.measured_latency_ms = 70.0;
        let (mut rem_sink, _rc) = make_drift_test_sink("remote-spk", block_size, sample_rate, 8192);
        rem_sink.measured_latency_ms = 25.0;

        let wired_fill = vec![0.0_f32; 1200 * 2];
        let _ = engine_core::rt::push_frames(&mut wired_sink.producer, &wired_fill, 2);
        let bt_fill = vec![0.0_f32; 3360 * 2];
        let _ = engine_core::rt::push_frames(&mut bt_sink.producer, &bt_fill, 2);
        let rem_fill = vec![0.0_f32; 1200 * 2];
        let _ = engine_core::rt::push_frames(&mut rem_sink.producer, &rem_fill, 2);

        let mut sinks = vec![wired_sink, bt_sink, rem_sink];
        for s in &mut sinks {
            update_sink_channel_map(s, &cfg);
        }

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
        let health = SinkHealthCounters::default();
        let silence = vec![0.0_f32; block_size];

        graph.process_planar(&silence, &silence);
        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        let tel = state.collect_telemetry();
        // Wired bus trims +15 ms to track BT's +15 ms OS buffer swell; BT stays at 0 trim.
        assert!(
            (tel[0].auto_align_delay_ms - 15.0).abs() < 2.0,
            "wired bus should trim ~15 ms for BT OS drift, got {}",
            tel[0].auto_align_delay_ms
        );
        assert_eq!(tel[1].auto_align_delay_ms, 0.0);
        // Remote speaker's +400 ms manual offset is preserved without fighting other channels,
        // and raw measured_latency_ms excludes the +400 ms manual delay.
        assert_eq!(tel[2].auto_align_delay_ms, 0.0);
        assert!((graph.bus_total_delay_ms(2) - 400.0).abs() < 0.1);
        assert!(
            tel[2].measured_latency_ms < 50.0,
            "raw measured_latency_ms should not include +400 ms manual delay, got {}",
            tel[2].measured_latency_ms
        );
    }

    #[test]
    fn mixed_auto_sync_channels_on_single_sink_bypasses_unsynced_channel() {
        let block_size = 64usize;
        let sample_rate = 48_000.0_f32;
        let mut profile = EngineProfile::default_profile();
        profile.block_size = block_size as u32;

        // Stereo physical sink with Left (Bus 0) auto_sync=false and Right (Bus 1) auto_sync=true.
        profile.buses[0].device_id = "stereo-dac".to_string();
        profile.buses[0].device_channel = 0;
        profile.buses[0].auto_sync = false;
        profile.buses[0].auto_align = false;
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];

        profile.buses[1].device_id = "stereo-dac".to_string();
        profile.buses[1].device_channel = 1;
        profile.buses[1].auto_sync = true;
        profile.buses[1].auto_align = false;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

        let state = SharedEngineState::new(profile, 8);
        let cfg = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg);

        let left_ramp: Vec<f32> = (0..block_size).map(|i| (i as f32 + 1.0) * 0.01).collect();
        let right_sine: Vec<f32> = (0..block_size)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sample_rate).sin())
            .collect();
        graph.process_planar(&left_ramp, &right_sine);

        let (mut sink, mut cons) =
            make_drift_test_sink("stereo-dac", block_size, sample_rate, 4096);
        update_sink_channel_map(&mut sink, &cfg);
        assert!(
            !sink.channel_auto_sync[0],
            "Left channel must stay bypassed"
        );
        assert!(
            sink.channel_auto_sync[1],
            "Right channel must be drift-locked"
        );
        let mut sinks = vec![sink];

        let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
            std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
        let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
        let health = SinkHealthCounters::default();

        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        let avail = cons.slots();
        assert!(avail > 0);
        let mut popped = vec![0.0_f32; avail];
        let _ = engine_core::rt::pop_frames(&mut cons, &mut popped, 2);

        // Left channel (ch 0) was NOT resampled: its output samples must match `left_ramp` 1:1.
        for (i, frame) in popped.chunks_exact(2).enumerate() {
            let expected_l = left_ramp[i.min(left_ramp.len() - 1)];
            assert_eq!(
                frame[0], expected_l,
                "unsynced Left channel should bypass resampler at frame {i}"
            );
        }

        // Telemetry reflects per-bus sync state independently: L is 0 ppm / unlocked, R has active drift.
        let tel = state.collect_telemetry();
        assert_eq!(tel[0].drift_ppm, 0.0);
        assert!(!tel[0].sync_locked);
        assert!(
            tel[1].drift_ppm.abs() > 0.0,
            "expected active drift_ppm on synced Right bus"
        );
        // Neither bus opted into auto_align, so auto_align_delay_ms stays 0.
        assert_eq!(tel[0].auto_align_delay_ms, 0.0);
        assert_eq!(tel[1].auto_align_delay_ms, 0.0);
    }

    #[test]
    fn sink_manager_reopens_sink_when_exclusive_mode_toggles() {
        let dev = make_dev("dac-excl", 2, false, DeviceType::UsbDac);
        let backend = MockBackend::new(vec![dev]);
        let opened_configs = Arc::clone(&backend.opened_configs);

        let mut profile = EngineProfile::default_profile();
        profile.buses[0].device_id = "dac-excl".to_string();
        profile.buses[0].exclusive_mode = false;
        let state = Arc::new(SharedEngineState::new(profile, 8));
        let devices_cache = Arc::new(Mutex::new(Vec::new()));
        let (cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(16);
        let (_garbage_tx, garbage_rx) = rtrb::RingBuffer::new(16);
        let (_ev_tx, ev_rx) = mpsc::channel();

        let mut manager = SinkManager::new(
            backend,
            Arc::clone(&state),
            devices_cache,
            SinkManagerConfig {
                sample_rate: 48_000,
                block_size: 480,
                captured_device_id: None,
            },
            cmd_tx,
            garbage_rx,
            ev_rx,
        );

        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Add(_))));
        {
            let opened = opened_configs.lock().expect("lock");
            assert_eq!(opened.len(), 1);
            assert!(!opened[0].1.exclusive_mode);
        }

        // Enabling exclusive_mode must queue removal of the old stream and open a new exclusive stream.
        state.update_profile(|p| {
            p.buses[0].exclusive_mode = true;
        });
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Remove(ref id)) if id == "dac-excl"));
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Add(_))));
        {
            let opened = opened_configs.lock().expect("lock");
            assert_eq!(opened.len(), 2);
            assert!(opened[1].1.exclusive_mode);
        }
    }

    #[test]
    fn hotplug_disconnect_reconnect_and_format_change_reconciles_pipewire_sinks() {
        let virtual_sink = make_dev("pw:soundmaster_virtual", 2, true, DeviceType::Virtual);
        let usb_dac_2ch = make_dev(
            "pw:alsa_output.usb-DAC-00.analog-stereo",
            2,
            false,
            DeviceType::UsbDac,
        );
        let backend = MockBackend::new(vec![virtual_sink.clone(), usb_dac_2ch.clone()]);
        let backend_devices = Arc::clone(&backend.devices);
        let opened_configs = Arc::clone(&backend.opened_configs);

        let mut profile = EngineProfile::default_profile();
        profile.buses[0].device_id = usb_dac_2ch.id.clone();
        profile.buses[1].device_id = usb_dac_2ch.id.clone();
        let state = SharedEngineState::new(profile, 8);
        let devices_cache = Arc::new(Mutex::new(Vec::new()));
        let (cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(16);
        let (_garbage_tx, garbage_rx) = rtrb::RingBuffer::new(16);
        let (_ev_tx, ev_rx) = mpsc::channel();

        let mut manager = SinkManager::new(
            backend,
            Arc::clone(&state),
            Arc::clone(&devices_cache),
            SinkManagerConfig {
                sample_rate: 48_000,
                block_size: 256,
                captured_device_id: Some(virtual_sink.id.clone()),
            },
            cmd_tx,
            garbage_rx,
            ev_rx,
        );

        // 1. Initial attach: virtual sink is skipped, physical USB DAC attaches at 2ch.
        manager.reconcile();
        assert!(
            matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac_2ch.id && s.channels == 2)
        );
        assert!(cmd_rx.pop().is_err());

        // 2. Unplug USB DAC: SinkManager queues removal without restarting daemon.
        *backend_devices.lock().expect("lock") = vec![virtual_sink.clone()];
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Remove(ref id)) if id == &usb_dac_2ch.id));

        // 3. Re-plug USB DAC with the same stable PipeWire ID: stream reattaches automatically.
        *backend_devices.lock().expect("lock") = vec![virtual_sink.clone(), usb_dac_2ch.clone()];
        manager.reconcile();
        assert!(
            matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac_2ch.id && s.channels == 2)
        );

        // 4. PipeWire format-change (2ch -> 6ch): old stream removed and reopened at 6ch.
        let mut usb_dac_6ch = usb_dac_2ch.clone();
        usb_dac_6ch.channels = 6;
        *backend_devices.lock().expect("lock") = vec![virtual_sink, usb_dac_6ch];
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Remove(ref id)) if id == &usb_dac_2ch.id));
        assert!(
            matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac_2ch.id && s.channels == 6)
        );
        assert_eq!(opened_configs.lock().expect("lock").len(), 3);
    }

    #[test]
    fn stream_failure_recovers_with_bounded_backoff_and_distinguishes_removed_devices() {
        let usb_dac = make_dev(
            "pw:alsa_output.usb-DAC-00.analog-stereo",
            2,
            false,
            DeviceType::UsbDac,
        );
        let backend = MockBackend::new(vec![usb_dac.clone()]);
        let backend_devices = Arc::clone(&backend.devices);
        let opened_configs = Arc::clone(&backend.opened_configs);

        let mut profile = EngineProfile::default_profile();
        profile.buses[0].device_id = usb_dac.id.clone();
        let state = SharedEngineState::new(profile, 8);
        let devices_cache = Arc::new(Mutex::new(Vec::new()));
        let (cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(16);
        let (_garbage_tx, garbage_rx) = rtrb::RingBuffer::new(16);
        let (_ev_tx, ev_rx) = mpsc::channel();

        let mut manager = SinkManager::new(
            backend,
            Arc::clone(&state),
            Arc::clone(&devices_cache),
            SinkManagerConfig {
                sample_rate: 48_000,
                block_size: 256,
                captured_device_id: None,
            },
            cmd_tx,
            garbage_rx,
            ev_rx,
        )
        .with_backoff_bounds(Duration::from_millis(20), Duration::from_millis(80));

        // 1. Initial attach succeeds.
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac.id));
        assert_eq!(opened_configs.lock().expect("lock").len(), 1);

        // 2. Transient PipeWire stream error while device is still present:
        //    must retire the failed stream and NOT recreate immediately before backoff elapses.
        manager.handle_stream_failed(&usb_dac.id);
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Remove(ref id)) if id == &usb_dac.id));
        manager.reconcile();
        assert!(
            cmd_rx.pop().is_err(),
            "must wait for backoff before recreating failed stream"
        );

        // 3. After backoff elapses, reconcile recreates the stream automatically.
        std::thread::sleep(Duration::from_millis(30));
        assert!(manager.has_due_recoveries(Instant::now()));
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac.id));
        assert_eq!(opened_configs.lock().expect("lock").len(), 2);

        // 4. Repeated failure escalates backoff bounded at max_backoff (80ms).
        assert_eq!(manager.backoff_for_attempt(1), Duration::from_millis(20));
        assert_eq!(manager.backoff_for_attempt(2), Duration::from_millis(40));
        assert_eq!(manager.backoff_for_attempt(3), Duration::from_millis(80));
        assert_eq!(manager.backoff_for_attempt(10), Duration::from_millis(80));

        // 5. Device removed when stream fails: retires cleanly and clears backoff (no thrashing).
        *backend_devices.lock().expect("lock") = Vec::new();
        manager.handle_stream_failed(&usb_dac.id);
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Remove(ref id)) if id == &usb_dac.id));
        manager.reconcile();
        assert!(
            !manager.has_due_recoveries(Instant::now() + Duration::from_secs(10)),
            "removed device must not keep pending recovery backoff"
        );

        // 6. When device is plugged back in later, it reattaches immediately without stale backoff.
        *backend_devices.lock().expect("lock") = vec![usb_dac.clone()];
        manager.reconcile();
        assert!(matches!(cmd_rx.pop(), Ok(SinkCommand::Add(ref s)) if s.device_id == usb_dac.id));
        assert_eq!(opened_configs.lock().expect("lock").len(), 3);
    }
}
