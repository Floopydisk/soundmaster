//! Multi-channel output sink management, lock-free channel mapping, real-time
//! audio fan-out, and background sink lifecycle reconciliation (`soundmaster-sinks`).

use anyhow::{Context, Result};
use core_dsp::graph::{DspGraph, DspGraphConfig};
use core_dsp::resampler::FractionalResampler;
use engine_core::clock_sync::DriftController;
use engine_core::rt::{frame_floor, push_frames};
use engine_core::traits::{
    AudioOutputStream, DeviceEnumerator, DeviceInfo, DeviceType, StreamConfig, StreamFactory,
};
use engine_core::SharedEngineState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Lock-free counters updated by the DSP thread on every audio block so control/IPC
/// queries (`GetStatus`, startup connectivity self-test) can verify live audio flow.
#[derive(Debug, Default)]
pub struct SinkHealthCounters {
    pub active_sinks: AtomicUsize,
    pub total_rendered_frames: AtomicU64,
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
}

/// Commands sent from [`SinkManager`] to the real-time DSP thread.
pub enum SinkCommand {
    Add(Box<ActiveOutputSink>),
    Remove(String),
}

/// Events waking the background [`SinkManager`] thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerEvent {
    RoutingChanged,
    DevicesChanged,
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

/// Recompute `sink.channel_map` and reset only those channel resamplers whose assigned bus
/// changed, phase-locking newly mapped channels to any remaining unchanged active channel.
pub fn update_sink_channel_map(sink: &mut ActiveOutputSink, cfg: &DspGraphConfig) {
    let prev = sink.channel_map;
    compute_channel_map(cfg, &sink.device_id, sink.channels, &mut sink.channel_map);
    let ref_phase = (0..MAX_DEVICE_CHANNELS)
        .find(|&ch| sink.channel_map[ch].is_some() && sink.channel_map[ch] == prev[ch])
        .map(|ch| sink.resamplers[ch].phase());
    for ch in 0..MAX_DEVICE_CHANNELS {
        if sink.channel_map[ch] != prev[ch] {
            sink.resamplers[ch].reset();
            if let (Some(_), Some(phase)) = (sink.channel_map[ch], ref_phase) {
                sink.resamplers[ch].set_phase(phase);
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

/// Resample, interleave, and push audio frames to all active output sinks, and update
/// lock-free per-bus telemetry (including meter-only telemetry for unattached buses).
#[allow(clippy::too_many_arguments)]
pub fn fan_out_sinks(
    sinks: &mut [Box<ActiveOutputSink>],
    graph: &DspGraph,
    current_cfg: &DspGraphConfig,
    state: &SharedEngineState,
    health: &SinkHealthCounters,
    sample_rate: f32,
    resampled_chs: &mut [Vec<f32>; MAX_DEVICE_CHANNELS],
    out_interleaved: &mut [f32],
) {
    let mut rendered_sum = 0u64;
    for sink in sinks.iter_mut() {
        rendered_sum = rendered_sum.saturating_add(sink.stream.rendered_frames());
        let channels = sink.channels.clamp(1, MAX_DEVICE_CHANNELS);
        let fill_samples = sink.ring_capacity.saturating_sub(sink.producer.slots());
        let ratio = sink.drift_ctrl.update(fill_samples);

        let mut min_frames: Option<usize> = None;
        for ch in 0..channels {
            if let Some(bus_idx) = sink.channel_map[ch] {
                let buf = graph.get_output_buffer(bus_idx);
                let produced = sink.resamplers[ch].process_block(buf, &mut resampled_chs[ch], ratio);
                min_frames = Some(match min_frames {
                    Some(prev_min) => prev_min.min(produced),
                    None => produced,
                });
            }
        }

        if let Some(frames_out) = min_frames {
            if frames_out > 0 {
                let max_frames = out_interleaved.len() / channels;
                let frames_clamped = frames_out.min(max_frames);
                let samples_out = frames_clamped * channels;
                for (frame, out_frame) in out_interleaved[..samples_out]
                    .chunks_exact_mut(channels)
                    .enumerate()
                {
                    for (ch, out_sample) in out_frame.iter_mut().enumerate() {
                        *out_sample = if sink.channel_map[ch].is_some() {
                            resampled_chs[ch][frame]
                        } else {
                            0.0
                        };
                    }
                }
                push_frames(&mut sink.producer, &out_interleaved[..samples_out], channels);
            }
        }

        let fill_pct = if sink.ring_capacity > 0 {
            (fill_samples as f32 / sink.ring_capacity as f32) * 100.0
        } else {
            0.0
        };
        let drift_ppm = sink.drift_ctrl.current_drift_ppm();
        let underruns = sink.stream.underrun_count();

        for bus_idx in sink.channel_map[..channels].iter().flatten().copied() {
            if let (Some(slot), Some(meter), Some(bcfg)) = (
                state.telemetry.get(bus_idx),
                graph.bus_meter(bus_idx),
                current_cfg.buses.get(bus_idx),
            ) {
                let delay_samples = ((bcfg.delay_ms.max(0.0) * 0.001) * sample_rate).round() as u32;
                slot.store(
                    meter.read_peak_db(),
                    meter.read_rms_db(),
                    drift_ppm,
                    fill_pct,
                    delay_samples,
                    underruns,
                );
            }
        }
    }

    health.active_sinks.store(sinks.len(), Ordering::Relaxed);
    health
        .total_rendered_frames
        .store(rendered_sum, Ordering::Relaxed);

    // Publish meter-only telemetry for buses not currently mapped to any active sink.
    for (bus_idx, bcfg) in current_cfg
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
                let delay_samples = ((bcfg.delay_ms.max(0.0) * 0.001) * sample_rate).round() as u32;
                slot.store(
                    meter.read_peak_db(),
                    meter.read_rms_db(),
                    0.0,
                    0.0,
                    delay_samples,
                    0,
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
    active_devices: HashMap<String, usize>,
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
        }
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

        let mut wanted: HashMap<&str, &DeviceInfo> = HashMap::new();
        for bus in &profile.buses {
            if bus.device_id.is_empty() || wanted.contains_key(bus.device_id.as_str()) {
                continue;
            }
            if let Some(dev) = devices.iter().find(|d| d.id == bus.device_id) {
                if dev.device_type == DeviceType::Virtual
                    || self.cfg.captured_device_id.as_deref() == Some(dev.id.as_str())
                {
                    continue;
                }
                wanted.insert(dev.id.as_str(), dev);
            }
        }

        // Remove sinks no longer wanted or whose clamped channel count changed.
        let to_remove: Vec<String> = self
            .active_devices
            .iter()
            .filter_map(|(id, &opened_ch)| {
                let keep = wanted.get(id.as_str()).is_some_and(|dev| {
                    usize::from(dev.channels).clamp(1, MAX_DEVICE_CHANNELS) == opened_ch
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

        // Add sinks for newly wanted devices.
        for dev in wanted.into_values() {
            if !self.active_devices.contains_key(&dev.id) {
                self.add_sink_for_device(dev);
            }
        }
    }

    fn add_sink_for_device(&mut self, dev: &DeviceInfo) {
        let channels = usize::from(dev.channels).clamp(1, MAX_DEVICE_CHANNELS);
        let stream_cfg = StreamConfig {
            sample_rate: self.cfg.sample_rate,
            channels: channels as u16,
            buffer_size: self.cfg.block_size as u32,
            exclusive_mode: false,
        };
        let target_ms = dev.device_type.recommended_target_latency_ms();
        let raw_ring_cap = (((target_ms * 4.0 * 0.001) * self.cfg.sample_rate as f32) as usize
            * channels)
            .max(self.cfg.block_size * channels * 4);
        let ring_cap = frame_floor(raw_ring_cap.saturating_add(channels - 1), channels);
        let (prod, cons) = rtrb::RingBuffer::<f32>::new(ring_cap);

        let mut out_stream = match self.backend.create_output_stream(dev, &stream_cfg, cons) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(device = %dev.name, "failed to create output sink: {err}");
                return;
            }
        };
        if let Err(err) = out_stream.start() {
            tracing::warn!(device = %dev.name, "failed to start output sink: {err}");
            return;
        }

        let sink = Box::new(ActiveOutputSink {
            device_id: dev.id.clone(),
            channels,
            channel_map: [None; MAX_DEVICE_CHANNELS],
            resamplers: std::array::from_fn(|_| FractionalResampler::new(self.cfg.block_size)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl: DriftController::from_latency_ms(
                target_ms,
                self.cfg.sample_rate as f32,
                channels as u16,
            ),
            stream: out_stream,
        });

        match self.cmd_tx.push(SinkCommand::Add(sink)) {
            Ok(()) => {
                self.active_devices.insert(dev.id.clone(), channels);
                tracing::info!(
                    device = %dev.name,
                    channels,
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
                Ok(ManagerEvent::RoutingChanged | ManagerEvent::DevicesChanged) => {
                    self.drain_garbage();
                    let mut shutdown = false;
                    while let Ok(ev) = self.event_rx.try_recv() {
                        if matches!(ev, ManagerEvent::Shutdown) {
                            shutdown = true;
                            break;
                        }
                    }
                    if shutdown {
                        self.drain_garbage();
                        break;
                    }
                    self.reconcile();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.drain_garbage();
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
            resamplers: std::array::from_fn(|_| FractionalResampler::new(64)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl: DriftController::from_latency_ms(10.0, 48_000.0, channels as u16),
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
        };

        let mut map = [Some(99); MAX_DEVICE_CHANNELS];
        compute_channel_map(&cfg, "dev-a", 4, &mut map);
        assert_eq!(
            map,
            [
                Some(0),
                Some(2),
                None,
                None,
                None,
                None,
                None,
                None,
            ]
        );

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
            &graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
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
            resamplers: std::array::from_fn(|_| FractionalResampler::new(block_size)),
            producer: prod,
            ring_capacity: ring_cap,
            drift_ctrl,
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
        profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];
        profile.buses[1].device_id.clear();
        profile.buses[1].device_channel = 1;
        profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

        let state = SharedEngineState::new(profile, 8);
        let cfg1 = state.dsp_config.load_full();
        let mut graph = DspGraph::new(sample_rate, block_size, 8);
        graph.apply_config(&cfg1);

        let ring_cap = block_size * 2 * 16;
        let (mut sink, mut cons) = make_drift_test_sink("dev-2ch", block_size, sample_rate, ring_cap);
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
                &graph,
                &cfg1,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
            );
            let avail = cons.slots();
            let _ = engine_core::rt::pop_frames(&mut cons, &mut scratch[..avail], 2);
        }
        assert!((sinks[0].drift_ctrl.current_ratio() - 1.0005).abs() < 1e-9);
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
                &graph,
                &cfg2,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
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
}
