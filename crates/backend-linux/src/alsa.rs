use crate::rt_sched::{apply_realtime_scheduling, quantum_budget_us, CallbackMetrics};
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig as CpalConfig,
    SupportedBufferSize, SupportedStreamConfigRange,
};
use engine_core::rt::{pop_frames, push_frames, Wakeup};
use engine_core::traits::{
    AudioBackend, AudioInputStream, AudioOutputStream, DeviceChangeListener, DeviceEnumerator,
    DeviceEvent, DeviceInfo, DeviceType, OutputTimingSnapshot, StreamConfig, StreamFactory,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct AlsaHotPlugPoller {
    listeners: Arc<Mutex<Vec<Arc<dyn DeviceChangeListener>>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for AlsaHotPlugPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Diff two device enumeration snapshots (outputs + inputs) to emit hot-plug [`DeviceEvent`]s
/// for the ALSA fallback backend (which lacks PipeWire's native registry events).
fn diff_device_snapshots(
    prev_outputs: &[DeviceInfo],
    next_outputs: &[DeviceInfo],
    prev_inputs: &[DeviceInfo],
    next_inputs: &[DeviceInfo],
) -> Vec<DeviceEvent> {
    let mut events = Vec::new();
    for (prev, next) in [(prev_outputs, next_outputs), (prev_inputs, next_inputs)] {
        for dev in next {
            if !prev.iter().any(|p| p.id == dev.id) {
                events.push(DeviceEvent::Added(dev.clone()));
            }
        }
        for dev in prev {
            if !next.iter().any(|n| n.id == dev.id) {
                events.push(DeviceEvent::Removed(dev.id.clone()));
            }
        }
        let prev_def = prev.iter().find(|d| d.is_default).map(|d| d.id.as_str());
        let next_def = next.iter().find(|d| d.is_default);
        if let Some(def) = next_def {
            if prev_def != Some(def.id.as_str()) {
                events.push(DeviceEvent::DefaultChanged(def.clone()));
            }
        }
    }
    events
}

#[derive(Clone)]
pub struct AlsaBackend {
    hotplug: Arc<Mutex<Option<AlsaHotPlugPoller>>>,
}

impl std::fmt::Debug for AlsaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlsaBackend").finish_non_exhaustive()
    }
}

impl Default for AlsaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AlsaBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            hotplug: Arc::new(Mutex::new(None)),
        }
    }

    /// Register a hot-plug listener backed by a lightweight 2-second ALSA topology poller.
    pub fn register_hotplug_listener(&self, listener: Arc<dyn DeviceChangeListener>) {
        let Ok(mut slot) = self.hotplug.lock() else {
            return;
        };
        if let Some(poller) = slot.as_ref() {
            if let Ok(mut list) = poller.listeners.lock() {
                list.push(listener);
            }
            return;
        }
        let listeners = Arc::new(Mutex::new(vec![listener]));
        let stop = Arc::new(AtomicBool::new(false));
        let listeners_bg = Arc::clone(&listeners);
        let stop_bg = Arc::clone(&stop);
        let backend_bg = Self::new();
        let handle = thread::Builder::new()
            .name("alsa-hotplug-poll".to_string())
            .spawn(move || {
                let mut prev_out = backend_bg.enumerate_outputs().unwrap_or_default();
                let mut prev_in = backend_bg.enumerate_inputs().unwrap_or_default();
                while !stop_bg.load(Ordering::Acquire) {
                    for _ in 0..20 {
                        if stop_bg.load(Ordering::Acquire) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    let next_out = match backend_bg.enumerate_outputs() {
                        Ok(list) => list,
                        Err(_) => continue,
                    };
                    let next_in = backend_bg.enumerate_inputs().unwrap_or_default();
                    let events = diff_device_snapshots(&prev_out, &next_out, &prev_in, &next_in);
                    prev_out = next_out;
                    prev_in = next_in;
                    if events.is_empty() {
                        continue;
                    }
                    let targets = listeners_bg.lock().map(|g| g.clone()).unwrap_or_default();
                    for ev in events {
                        for target in &targets {
                            match &ev {
                                DeviceEvent::Added(dev) => target.on_device_added(dev),
                                DeviceEvent::Removed(id) => target.on_device_removed(id),
                                DeviceEvent::DefaultChanged(dev) => target.on_default_changed(dev),
                                DeviceEvent::FormatChanged {
                                    device_id,
                                    sample_rate,
                                    channels,
                                } => target.on_format_changed(device_id, *sample_rate, *channels),
                                DeviceEvent::StreamFailed { device_id, reason } => {
                                    target.on_stream_failed(device_id, reason);
                                }
                            }
                        }
                    }
                }
            })
            .ok();
        *slot = Some(AlsaHotPlugPoller {
            listeners,
            stop,
            handle,
        });
    }
    fn host() -> cpal::Host {
        cpal::default_host()
    }
    fn outputs() -> Result<Vec<cpal::Device>> {
        Ok(Self::host()
            .output_devices()
            .context("enumerating ALSA outputs")?
            .collect())
    }
    fn inputs() -> Result<Vec<cpal::Device>> {
        Ok(Self::host()
            .input_devices()
            .context("enumerating ALSA inputs")?
            .collect())
    }
    fn describe(d: &cpal::Device, default: bool, input: bool) -> DeviceInfo {
        let name = d
            .name()
            .unwrap_or_else(|_| "Unknown ALSA device".to_owned());
        let cfg = if input {
            d.default_input_config().ok()
        } else {
            d.default_output_config().ok()
        };
        DeviceInfo {
            id: device_id(&name),
            name: name.clone(),
            sample_rate: cfg.as_ref().map_or(48_000, |c| c.sample_rate().0),
            channels: cfg
                .as_ref()
                .map_or(2, cpal::SupportedStreamConfig::channels),
            is_default: default,
            device_type: classify(&name),
        }
    }
    fn output(wanted: &DeviceInfo) -> Result<cpal::Device> {
        Self::outputs()?
            .into_iter()
            .find_map(|d| (device_id(&d.name().ok()?) == wanted.id).then_some(d))
            .ok_or_else(|| anyhow!("ALSA output '{}' is unavailable", wanted.name))
    }
    fn input(wanted: &DeviceInfo) -> Result<cpal::Device> {
        Self::inputs()?
            .into_iter()
            .find_map(|d| (device_id(&d.name().ok()?) == wanted.id).then_some(d))
            .ok_or_else(|| anyhow!("ALSA input '{}' is unavailable", wanted.name))
    }
}
fn device_id(name: &str) -> String {
    format!("alsa:{name}")
}
impl AudioBackend for AlsaBackend {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "linux-alsa"
    }
}
impl DeviceEnumerator for AlsaBackend {
    fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
        let default_name = Self::host()
            .default_output_device()
            .and_then(|d| d.name().ok());
        Ok(Self::outputs()?
            .iter()
            .map(|d| Self::describe(d, d.name().ok() == default_name, false))
            .collect())
    }
    fn default_output(&self) -> Result<Option<DeviceInfo>> {
        let Some(default) = Self::host().default_output_device() else {
            return Ok(None);
        };
        let name = default.name().ok();
        Ok(Self::outputs()?
            .iter()
            .find_map(|d| (d.name().ok() == name).then(|| Self::describe(d, true, false))))
    }
    fn enumerate_inputs(&self) -> Result<Vec<DeviceInfo>> {
        let default_name = Self::host()
            .default_input_device()
            .and_then(|d| d.name().ok());
        Ok(Self::inputs()?
            .iter()
            .map(|d| Self::describe(d, d.name().ok() == default_name, true))
            .collect())
    }
}
impl StreamFactory for AlsaBackend {
    fn create_output_stream(
        &self,
        d: &DeviceInfo,
        c: &StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn AudioOutputStream>> {
        Ok(Box::new(LinuxOutputStream::new(
            d.clone(),
            c.clone(),
            consumer,
        )))
    }
    fn create_loopback_stream(
        &self,
        d: &DeviceInfo,
        c: &StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<Box<dyn AudioInputStream>> {
        Ok(Box::new(LinuxInputStream::new(
            d.clone(),
            c.clone(),
            producer,
            None,
        )))
    }
}

impl AlsaBackend {
    pub fn create_capture_stream_with_wakeup(
        &self,
        d: &DeviceInfo,
        c: &StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Result<Box<dyn AudioInputStream>> {
        Ok(Box::new(LinuxInputStream::new(
            d.clone(),
            c.clone(),
            producer,
            wakeup,
        )))
    }
}
fn classify(name: &str) -> DeviceType {
    let n = name.to_ascii_lowercase();
    if n.contains("blue") || n.contains("a2dp") {
        DeviceType::Bluetooth
    } else if n.contains("hdmi") || n.contains("displayport") {
        DeviceType::Hdmi
    } else if n.contains("usb") || n.contains("dac") {
        DeviceType::UsbDac
    } else if n.contains("headphone") || n.contains("headset") {
        DeviceType::Headphones
    } else if n.contains("speaker") {
        DeviceType::Speakers
    } else {
        DeviceType::Unknown
    }
}
#[derive(Clone)]
struct NegotiatedConfig {
    config: CpalConfig,
    format: SampleFormat,
    channels: usize,
    period_frames: usize,
    engine_sample_rate: u32,
}

fn negotiate_config(
    ranges: impl Iterator<Item = SupportedStreamConfigRange>,
    requested: &StreamConfig,
) -> Result<NegotiatedConfig> {
    let mut candidates = ranges
        .filter_map(|range| {
            let format = range.sample_format();
            let format_rank = sample_format_rank(format)?;
            let channels = range.channels();
            let rate = requested
                .sample_rate
                .clamp(range.min_sample_rate().0, range.max_sample_rate().0);
            let period = match *range.buffer_size() {
                SupportedBufferSize::Range { min, max } => requested.buffer_size.clamp(min, max),
                SupportedBufferSize::Unknown => requested.buffer_size.max(32),
            };
            let supported = range.try_with_sample_rate(cpal::SampleRate(rate))?;
            let mut config = supported.config();
            config.buffer_size = BufferSize::Fixed(period);
            Some((
                (
                    channels.abs_diff(requested.channels.max(1)),
                    rate.abs_diff(requested.sample_rate),
                    format_rank,
                ),
                NegotiatedConfig {
                    config,
                    format,
                    channels: usize::from(channels),
                    period_frames: period as usize,
                    engine_sample_rate: requested.sample_rate.max(1),
                },
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(score, _)| *score);
    candidates
        .into_iter()
        .next()
        .map(|(_, config)| config)
        .ok_or_else(|| anyhow!("ALSA device has no supported sample configuration"))
}

fn sample_format_rank(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::I16 => Some(1),
        SampleFormat::U16 => Some(2),
        SampleFormat::I32 => Some(3),
        SampleFormat::U32 => Some(4),
        SampleFormat::F64 => Some(5),
        SampleFormat::I8 => Some(6),
        SampleFormat::U8 => Some(7),
        SampleFormat::I64 => Some(8),
        SampleFormat::U64 => Some(9),
        _ => None,
    }
}

fn output_config(device: &cpal::Device, requested: &StreamConfig) -> Result<NegotiatedConfig> {
    negotiate_config(
        device
            .supported_output_configs()
            .context("querying supported ALSA output configurations")?,
        requested,
    )
}

fn input_config(device: &cpal::Device, requested: &StreamConfig) -> Result<NegotiatedConfig> {
    negotiate_config(
        device
            .supported_input_configs()
            .context("querying supported ALSA input configurations")?,
        requested,
    )
}
struct OutputHandoff {
    consumer: Option<rtrb::Consumer<f32>>,
    returned: SyncSender<rtrb::Consumer<f32>>,
}

impl Drop for OutputHandoff {
    fn drop(&mut self) {
        if let Some(consumer) = self.consumer.take() {
            let _ = self.returned.try_send(consumer);
        }
    }
}

struct InputHandoff {
    producer: Option<rtrb::Producer<f32>>,
    returned: SyncSender<rtrb::Producer<f32>>,
}

impl Drop for InputHandoff {
    fn drop(&mut self) {
        if let Some(producer) = self.producer.take() {
            let _ = self.returned.try_send(producer);
        }
    }
}

fn record_error(errors: &Mutex<Option<String>>, epoch: &AtomicU64, message: String) {
    tracing::error!("{message}");
    if let Ok(mut slot) = errors.lock() {
        *slot = Some(message);
    }
    epoch.fetch_add(1, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::needless_pass_by_value)]
fn output_stream_for_format(
    device: &cpal::Device,
    negotiated: NegotiatedConfig,
    engine_channels: usize,
    consumer: rtrb::Consumer<f32>,
    returned: SyncSender<rtrb::Consumer<f32>>,
    underruns: Arc<AtomicU64>,
    rendered: Arc<AtomicU64>,
    zeros: Arc<AtomicU64>,
    timing: Arc<OutputTimingAtoms>,
    metrics: Arc<CallbackMetrics>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    device_name: String,
) -> Result<Stream> {
    macro_rules! build {
        ($sample:ty) => {
            build_output::<$sample>(
                device,
                negotiated,
                engine_channels,
                consumer,
                returned,
                underruns,
                rendered,
                zeros,
                timing,
                metrics,
                errors,
                error_epoch,
                device_name,
            )
        };
    }
    match negotiated.format {
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U32 => build!(u32),
        SampleFormat::U64 => build!(u64),
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        other => bail!("unsupported ALSA output sample format {other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::needless_pass_by_value)]
fn build_output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    negotiated: NegotiatedConfig,
    engine_channels: usize,
    consumer: rtrb::Consumer<f32>,
    returned: SyncSender<rtrb::Consumer<f32>>,
    underruns: Arc<AtomicU64>,
    rendered: Arc<AtomicU64>,
    zeros: Arc<AtomicU64>,
    timing: Arc<OutputTimingAtoms>,
    metrics: Arc<CallbackMetrics>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    device_name: String,
) -> Result<Stream> {
    let hardware_channels = negotiated.channels;
    let budget_us = quantum_budget_us(
        negotiated.period_frames as u32,
        negotiated.config.sample_rate.0,
    );
    let mut scratch = vec![0.0_f32; negotiated.period_frames.max(1) * engine_channels];
    let mut handoff = OutputHandoff {
        consumer: Some(consumer),
        returned,
    };
    let xrun_metrics = Arc::clone(&metrics);
    let stream = device
        .build_output_stream(
            &negotiated.config,
            move |buffer: &mut [T], info| {
                let started = Instant::now();
                update_output_timing(&timing, info, negotiated.engine_sample_rate);
                let frames = complete_frames(buffer.len(), hardware_channels);
                let capacity = scratch.len() / engine_channels;
                for start in (0..frames).step_by(capacity.max(1)) {
                    let chunk_frames = (frames - start).min(capacity);
                    let sample_count = chunk_frames * engine_channels;
                    let read = pop_frames(
                        handoff.consumer.as_mut().expect("consumer is present"),
                        &mut scratch[..sample_count],
                        engine_channels,
                    );
                    let read_frames = read / engine_channels;
                    if read_frames < chunk_frames {
                        underruns.fetch_add(1, Ordering::Relaxed);
                        zeros.fetch_add((chunk_frames - read_frames) as u64, Ordering::Relaxed);
                    }
                    for frame in 0..chunk_frames {
                        let source =
                            &scratch[frame * engine_channels..(frame + 1) * engine_channels];
                        let target_start = (start + frame) * hardware_channels;
                        for channel in 0..hardware_channels {
                            let sample = output_channel_sample(source, hardware_channels, channel);
                            buffer[target_start + channel] = T::from_sample(sample);
                        }
                    }
                }
                for sample in &mut buffer[frames * hardware_channels..] {
                    *sample = T::from_sample(0.0);
                }
                rendered.fetch_add(frames as u64, Ordering::Relaxed);
                metrics.record_duration(started.elapsed().as_micros() as u64, budget_us);
            },
            move |err| {
                xrun_metrics.record_xrun();
                record_error(
                    &errors,
                    &error_epoch,
                    format!("ALSA output '{device_name}' failed: {err}"),
                );
            },
            None,
        )
        .context("creating ALSA output callback")?;
    Ok(stream)
}

fn output_channel_sample(source: &[f32], output_channels: usize, channel: usize) -> f32 {
    if output_channels == 1 {
        return if source.len() >= 2 {
            (source[0] + source[1]) * 0.5
        } else {
            source.first().copied().unwrap_or(0.0)
        };
    }
    if source.len() == 1 && channel < 2 {
        source[0]
    } else if channel < source.len().min(2) {
        source[channel]
    } else {
        0.0
    }
}

fn input_channel_sample<T: Sample>(source: &[T], destination_channels: usize, channel: usize) -> f32
where
    f32: FromSample<T>,
{
    if source.len() == 1 {
        f32::from_sample(source[0])
    } else if destination_channels == 1 && channel == 0 {
        (f32::from_sample(source[0]) + f32::from_sample(source[1])) * 0.5
    } else if channel < source.len() && channel < 2 {
        f32::from_sample(source[channel])
    } else {
        0.0
    }
}

fn complete_frames(sample_count: usize, channels: usize) -> usize {
    sample_count / channels.max(1)
}

#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
fn input_stream_for_format(
    device: &cpal::Device,
    negotiated: NegotiatedConfig,
    engine_channels: usize,
    producer: rtrb::Producer<f32>,
    returned: SyncSender<rtrb::Producer<f32>>,
    captured: Arc<AtomicU64>,
    non_silent: Arc<AtomicU64>,
    metrics: Arc<CallbackMetrics>,
    wakeup: Option<Arc<Wakeup>>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    device_name: String,
) -> Result<Stream> {
    macro_rules! build {
        ($sample:ty) => {
            build_input::<$sample>(
                device,
                negotiated,
                engine_channels,
                producer,
                returned,
                captured,
                non_silent,
                metrics,
                wakeup,
                errors,
                error_epoch,
                device_name,
            )
        };
    }
    match negotiated.format {
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U32 => build!(u32),
        SampleFormat::U64 => build!(u64),
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        other => bail!("unsupported ALSA input sample format {other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::needless_pass_by_value)]
fn build_input<T: SizedSample + Sample>(
    device: &cpal::Device,
    negotiated: NegotiatedConfig,
    engine_channels: usize,
    producer: rtrb::Producer<f32>,
    returned: SyncSender<rtrb::Producer<f32>>,
    captured: Arc<AtomicU64>,
    non_silent: Arc<AtomicU64>,
    metrics: Arc<CallbackMetrics>,
    wakeup: Option<Arc<Wakeup>>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    device_name: String,
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    let hardware_channels = negotiated.channels;
    let budget_us = quantum_budget_us(
        negotiated.period_frames as u32,
        negotiated.config.sample_rate.0,
    );
    let mut scratch = vec![0.0_f32; negotiated.period_frames.max(1) * engine_channels];
    let mut handoff = InputHandoff {
        producer: Some(producer),
        returned,
    };
    let xrun_metrics = Arc::clone(&metrics);
    let stream = device
        .build_input_stream(
            &negotiated.config,
            move |samples: &[T], _| {
                let started = Instant::now();
                let frames = complete_frames(samples.len(), hardware_channels);
                let capacity = scratch.len() / engine_channels;
                for start in (0..frames).step_by(capacity.max(1)) {
                    let chunk_frames = (frames - start).min(capacity);
                    let sample_count = chunk_frames * engine_channels;
                    for frame in 0..chunk_frames {
                        let source_start = (start + frame) * hardware_channels;
                        let source = &samples[source_start..source_start + hardware_channels];
                        for channel in 0..engine_channels {
                            scratch[frame * engine_channels + channel] =
                                input_channel_sample(source, engine_channels, channel);
                        }
                    }
                    let written = push_frames(
                        handoff.producer.as_mut().expect("producer is present"),
                        &scratch[..sample_count],
                        engine_channels,
                    );
                    let written_frames = written / engine_channels;
                    if written_frames < chunk_frames {
                        metrics.record_capture_drops((chunk_frames - written_frames) as u64);
                    }
                    captured.fetch_add(written_frames as u64, Ordering::Relaxed);
                    let active_frames = scratch[..written]
                        .chunks_exact(engine_channels)
                        .filter(|frame| frame.iter().any(|sample| sample.abs() > 1.0e-5))
                        .count();
                    non_silent.fetch_add(active_frames as u64, Ordering::Relaxed);
                }
                if let Some(ref w) = wakeup {
                    w.notify();
                }
                metrics.record_duration(started.elapsed().as_micros() as u64, budget_us);
            },
            move |err| {
                xrun_metrics.record_xrun();
                record_error(
                    &errors,
                    &error_epoch,
                    format!("ALSA input '{device_name}' failed: {err}"),
                );
            },
            None,
        )
        .context("creating ALSA input callback")?;
    Ok(stream)
}

struct OutputTimingAtoms {
    padding_frames: AtomicU64,
    latency_ms_bits: AtomicU64,
    valid: AtomicBool,
}

impl Default for OutputTimingAtoms {
    fn default() -> Self {
        Self {
            padding_frames: AtomicU64::new(0),
            latency_ms_bits: AtomicU64::new(0.0_f64.to_bits()),
            valid: AtomicBool::new(false),
        }
    }
}

fn update_output_timing(
    timing: &OutputTimingAtoms,
    info: &cpal::OutputCallbackInfo,
    sample_rate: u32,
) {
    let timestamps = info.timestamp();
    let Some(delay) = timestamps.playback.duration_since(&timestamps.callback) else {
        timing.valid.store(false, Ordering::Release);
        return;
    };
    timing.padding_frames.store(
        (delay.as_secs_f64() * f64::from(sample_rate)).round() as u64,
        Ordering::Relaxed,
    );
    timing.latency_ms_bits.store(
        delay.as_secs_f64().mul_add(1000.0, 0.0).to_bits(),
        Ordering::Relaxed,
    );
    timing.valid.store(true, Ordering::Release);
}

#[allow(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
fn run_output(
    device_info: DeviceInfo,
    config: StreamConfig,
    mut consumer: rtrb::Consumer<f32>,
    running: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    rendered: Arc<AtomicU64>,
    zeros: Arc<AtomicU64>,
    timing: Arc<OutputTimingAtoms>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    ready: SyncSender<Result<()>>,
) -> rtrb::Consumer<f32> {
    let _ = apply_realtime_scheduling(65);
    let mut initial_attempt = true;
    while running.load(Ordering::Acquire) {
        let device_and_config = AlsaBackend::output(&device_info).and_then(|device| {
            output_config(&device, &config).map(|negotiated| (device, negotiated))
        });
        let (device, negotiated) = match device_and_config {
            Ok(opened) => opened,
            Err(error) => {
                if initial_attempt {
                    let message = Err(anyhow!(
                        "opening ALSA output '{}': {error:#}",
                        device_info.name
                    ));
                    let _ = ready.send(message);
                    running.store(false, Ordering::Release);
                    return consumer;
                }
                record_error(
                    &errors,
                    &error_epoch,
                    format!("ALSA output '{}' unavailable: {error:#}", device_info.name),
                );
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };
        let (returned, return_rx) = mpsc::sync_channel(1);
        negotiated_quantum.store(negotiated.period_frames as u32, Ordering::Relaxed);
        negotiated_sample_rate.store(negotiated.config.sample_rate.0, Ordering::Relaxed);
        let stream_result = output_stream_for_format(
            &device,
            negotiated,
            usize::from(config.channels.max(1)),
            consumer,
            returned,
            Arc::clone(&underruns),
            Arc::clone(&rendered),
            Arc::clone(&zeros),
            Arc::clone(&timing),
            Arc::clone(&metrics),
            Arc::clone(&errors),
            Arc::clone(&error_epoch),
            device_info.name.clone(),
        );
        let stream = match stream_result {
            Ok(stream) => stream,
            Err(error) => {
                consumer = return_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("ALSA output callback returned its ring consumer");
                if initial_attempt {
                    let _ = ready.send(Err(anyhow!(
                        "creating ALSA output '{}': {error:#}",
                        device_info.name
                    )));
                    running.store(false, Ordering::Release);
                    return consumer;
                }
                record_error(
                    &errors,
                    &error_epoch,
                    format!("reopening ALSA output '{}': {error:#}", device_info.name),
                );
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };
        if let Ok(mut slot) = errors.lock() {
            *slot = None;
        }
        let observed_epoch = error_epoch.load(Ordering::Acquire);
        if let Err(error) = stream.play() {
            drop(stream);
            consumer = return_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("ALSA output callback returned its ring consumer");
            if initial_attempt {
                let _ = ready.send(Err(anyhow!(
                    "starting ALSA output '{}': {error:#}",
                    device_info.name
                )));
                running.store(false, Ordering::Release);
                return consumer;
            }
            record_error(
                &errors,
                &error_epoch,
                format!("restarting ALSA output '{}': {error:#}", device_info.name),
            );
            thread::sleep(Duration::from_millis(300));
            continue;
        }
        timing.valid.store(false, Ordering::Release);
        if initial_attempt {
            let _ = ready.send(Ok(()));
            initial_attempt = false;
        }
        while running.load(Ordering::Acquire)
            && error_epoch.load(Ordering::Acquire) == observed_epoch
        {
            thread::sleep(Duration::from_millis(25));
        }
        drop(stream);
        timing.valid.store(false, Ordering::Release);
        consumer = return_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ALSA output callback returned its ring consumer");
        if running.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(300));
        }
    }
    consumer
}

#[allow(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
fn run_input(
    device_info: DeviceInfo,
    config: StreamConfig,
    mut producer: rtrb::Producer<f32>,
    running: Arc<AtomicBool>,
    captured: Arc<AtomicU64>,
    non_silent: Arc<AtomicU64>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    wakeup: Option<Arc<Wakeup>>,
    errors: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
    ready: SyncSender<Result<()>>,
) -> rtrb::Producer<f32> {
    let _ = apply_realtime_scheduling(65);
    let mut initial_attempt = true;
    while running.load(Ordering::Acquire) {
        let device_and_config = AlsaBackend::input(&device_info).and_then(|device| {
            input_config(&device, &config).map(|negotiated| (device, negotiated))
        });
        let (device, negotiated) = match device_and_config {
            Ok(opened) => opened,
            Err(error) => {
                if initial_attempt {
                    let _ = ready.send(Err(anyhow!(
                        "opening ALSA input '{}': {error:#}",
                        device_info.name
                    )));
                    running.store(false, Ordering::Release);
                    return producer;
                }
                record_error(
                    &errors,
                    &error_epoch,
                    format!("ALSA input '{}' unavailable: {error:#}", device_info.name),
                );
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };
        let (returned, return_rx) = mpsc::sync_channel(1);
        negotiated_quantum.store(negotiated.period_frames as u32, Ordering::Relaxed);
        negotiated_sample_rate.store(negotiated.config.sample_rate.0, Ordering::Relaxed);
        let stream_result = input_stream_for_format(
            &device,
            negotiated,
            usize::from(config.channels.max(1)),
            producer,
            returned,
            Arc::clone(&captured),
            Arc::clone(&non_silent),
            Arc::clone(&metrics),
            wakeup.clone(),
            Arc::clone(&errors),
            Arc::clone(&error_epoch),
            device_info.name.clone(),
        );
        let stream = match stream_result {
            Ok(stream) => stream,
            Err(error) => {
                producer = return_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("ALSA input callback returned its ring producer");
                if initial_attempt {
                    let _ = ready.send(Err(anyhow!(
                        "creating ALSA input '{}': {error:#}",
                        device_info.name
                    )));
                    running.store(false, Ordering::Release);
                    return producer;
                }
                record_error(
                    &errors,
                    &error_epoch,
                    format!("reopening ALSA input '{}': {error:#}", device_info.name),
                );
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };
        if let Ok(mut slot) = errors.lock() {
            *slot = None;
        }
        let observed_epoch = error_epoch.load(Ordering::Acquire);
        if let Err(error) = stream.play() {
            drop(stream);
            producer = return_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("ALSA input callback returned its ring producer");
            if initial_attempt {
                let _ = ready.send(Err(anyhow!(
                    "starting ALSA input '{}': {error:#}",
                    device_info.name
                )));
                running.store(false, Ordering::Release);
                return producer;
            }
            record_error(
                &errors,
                &error_epoch,
                format!("restarting ALSA input '{}': {error:#}", device_info.name),
            );
            thread::sleep(Duration::from_millis(300));
            continue;
        }
        if initial_attempt {
            let _ = ready.send(Ok(()));
            initial_attempt = false;
        }
        while running.load(Ordering::Acquire)
            && error_epoch.load(Ordering::Acquire) == observed_epoch
        {
            thread::sleep(Duration::from_millis(25));
        }
        drop(stream);
        producer = return_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ALSA input callback returned its ring producer");
        if running.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(300));
        }
    }
    producer
}

pub struct LinuxOutputStream {
    device: DeviceInfo,
    config: StreamConfig,
    consumer: Option<rtrb::Consumer<f32>>,
    thread: Option<JoinHandle<rtrb::Consumer<f32>>>,
    running: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    rendered: Arc<AtomicU64>,
    zero_padded: Arc<AtomicU64>,
    timing: Arc<OutputTimingAtoms>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    last_error: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
}

impl LinuxOutputStream {
    fn new(device: DeviceInfo, config: StreamConfig, consumer: rtrb::Consumer<f32>) -> Self {
        let negotiated_quantum = Arc::new(AtomicU32::new(config.buffer_size));
        let negotiated_sample_rate = Arc::new(AtomicU32::new(config.sample_rate));
        Self {
            device,
            config,
            consumer: Some(consumer),
            thread: None,
            running: Arc::new(AtomicBool::new(false)),
            underruns: Arc::new(AtomicU64::new(0)),
            rendered: Arc::new(AtomicU64::new(0)),
            zero_padded: Arc::new(AtomicU64::new(0)),
            timing: Arc::new(OutputTimingAtoms::default()),
            metrics: Arc::new(CallbackMetrics::default()),
            negotiated_quantum,
            negotiated_sample_rate,
            last_error: Arc::new(Mutex::new(None)),
            error_epoch: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl AudioOutputStream for LinuxOutputStream {
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let consumer = self
            .consumer
            .take()
            .ok_or_else(|| anyhow!("ALSA output ring buffer is unavailable"))?;
        let ring_endpoint = Arc::new(Mutex::new(Some(consumer)));
        let worker_endpoint = Arc::clone(&ring_endpoint);
        self.running.store(true, Ordering::Release);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("alsa-output-recovery".to_owned())
            .spawn({
                let device = self.device.clone();
                let config = self.config.clone();
                let running = Arc::clone(&self.running);
                let underruns = Arc::clone(&self.underruns);
                let rendered = Arc::clone(&self.rendered);
                let zeros = Arc::clone(&self.zero_padded);
                let timing = Arc::clone(&self.timing);
                let metrics = Arc::clone(&self.metrics);
                let negotiated_quantum = Arc::clone(&self.negotiated_quantum);
                let negotiated_sample_rate = Arc::clone(&self.negotiated_sample_rate);
                let errors = Arc::clone(&self.last_error);
                let error_epoch = Arc::clone(&self.error_epoch);
                move || {
                    let consumer = worker_endpoint
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                        .expect("output ring endpoint is available");
                    run_output(
                        device,
                        config,
                        consumer,
                        running,
                        underruns,
                        rendered,
                        zeros,
                        timing,
                        metrics,
                        negotiated_quantum,
                        negotiated_sample_rate,
                        errors,
                        error_epoch,
                        ready_tx,
                    )
                }
            });
        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                self.running.store(false, Ordering::Release);
                self.consumer = ring_endpoint
                    .lock()
                    .map_err(|_| anyhow!("ALSA output ring endpoint lock poisoned"))?
                    .take();
                return Err(error).context("starting ALSA output recovery thread");
            }
        };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(error)) => {
                self.running.store(false, Ordering::Release);
                self.consumer = Some(
                    handle
                        .join()
                        .map_err(|_| anyhow!("ALSA output thread panicked"))?,
                );
                Err(error)
            }
            Err(error) => {
                self.running.store(false, Ordering::Release);
                self.consumer = Some(
                    handle
                        .join()
                        .map_err(|_| anyhow!("ALSA output thread panicked"))?,
                );
                Err(anyhow!("ALSA output did not start: {error}"))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            self.consumer = Some(
                handle
                    .join()
                    .map_err(|_| anyhow!("ALSA output recovery thread panicked"))?,
            );
        }
        self.timing.valid.store(false, Ordering::Release);
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }

    fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn zero_padded_frames(&self) -> u64 {
        self.zero_padded.load(Ordering::Relaxed)
    }

    fn rendered_frames(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    fn xrun_count(&self) -> u64 {
        self.metrics.xrun_count()
    }

    fn callback_overruns(&self) -> u64 {
        self.metrics.overruns()
    }

    fn worst_callback_us(&self) -> u64 {
        self.metrics.worst_us()
    }

    fn negotiated_quantum(&self) -> u32 {
        self.negotiated_quantum.load(Ordering::Relaxed)
    }

    fn negotiated_sample_rate(&self) -> u32 {
        self.negotiated_sample_rate.load(Ordering::Relaxed)
    }

    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        OutputTimingSnapshot {
            os_padding_frames: self.timing.padding_frames.load(Ordering::Relaxed) as u32,
            stream_latency_ms: f64::from_bits(self.timing.latency_ms_bits.load(Ordering::Relaxed))
                as f32,
            zero_padded_frames: self.zero_padded_frames(),
            valid: self.timing.valid.load(Ordering::Acquire),
            ..OutputTimingSnapshot::default()
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|value| value.clone())
    }
}

impl Drop for LinuxOutputStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub struct LinuxInputStream {
    device: DeviceInfo,
    config: StreamConfig,
    producer: Option<rtrb::Producer<f32>>,
    thread: Option<JoinHandle<rtrb::Producer<f32>>>,
    running: Arc<AtomicBool>,
    captured: Arc<AtomicU64>,
    non_silent: Arc<AtomicU64>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    wakeup: Option<Arc<Wakeup>>,
    last_error: Arc<Mutex<Option<String>>>,
    error_epoch: Arc<AtomicU64>,
}

impl LinuxInputStream {
    fn new(
        device: DeviceInfo,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Self {
        let negotiated_quantum = Arc::new(AtomicU32::new(config.buffer_size));
        let negotiated_sample_rate = Arc::new(AtomicU32::new(config.sample_rate));
        Self {
            device,
            config,
            producer: Some(producer),
            thread: None,
            running: Arc::new(AtomicBool::new(false)),
            captured: Arc::new(AtomicU64::new(0)),
            non_silent: Arc::new(AtomicU64::new(0)),
            metrics: Arc::new(CallbackMetrics::default()),
            negotiated_quantum,
            negotiated_sample_rate,
            wakeup,
            last_error: Arc::new(Mutex::new(None)),
            error_epoch: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl AudioInputStream for LinuxInputStream {
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let producer = self
            .producer
            .take()
            .ok_or_else(|| anyhow!("ALSA input ring buffer is unavailable"))?;
        let ring_endpoint = Arc::new(Mutex::new(Some(producer)));
        let worker_endpoint = Arc::clone(&ring_endpoint);
        self.running.store(true, Ordering::Release);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("alsa-input-recovery".to_owned())
            .spawn({
                let device = self.device.clone();
                let config = self.config.clone();
                let running = Arc::clone(&self.running);
                let captured = Arc::clone(&self.captured);
                let non_silent = Arc::clone(&self.non_silent);
                let metrics = Arc::clone(&self.metrics);
                let negotiated_quantum = Arc::clone(&self.negotiated_quantum);
                let negotiated_sample_rate = Arc::clone(&self.negotiated_sample_rate);
                let wakeup = self.wakeup.clone();
                let errors = Arc::clone(&self.last_error);
                let error_epoch = Arc::clone(&self.error_epoch);
                move || {
                    let producer = worker_endpoint
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                        .expect("input ring endpoint is available");
                    run_input(
                        device,
                        config,
                        producer,
                        running,
                        captured,
                        non_silent,
                        metrics,
                        negotiated_quantum,
                        negotiated_sample_rate,
                        wakeup,
                        errors,
                        error_epoch,
                        ready_tx,
                    )
                }
            });
        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                self.running.store(false, Ordering::Release);
                self.producer = ring_endpoint
                    .lock()
                    .map_err(|_| anyhow!("ALSA input ring endpoint lock poisoned"))?
                    .take();
                return Err(error).context("starting ALSA input recovery thread");
            }
        };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(error)) => {
                self.running.store(false, Ordering::Release);
                self.producer = Some(
                    handle
                        .join()
                        .map_err(|_| anyhow!("ALSA input thread panicked"))?,
                );
                Err(error)
            }
            Err(error) => {
                self.running.store(false, Ordering::Release);
                self.producer = Some(
                    handle
                        .join()
                        .map_err(|_| anyhow!("ALSA input thread panicked"))?,
                );
                Err(anyhow!("ALSA input did not start: {error}"))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            self.producer = Some(
                handle
                    .join()
                    .map_err(|_| anyhow!("ALSA input recovery thread panicked"))?,
            );
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }

    fn captured_frames(&self) -> u64 {
        self.captured.load(Ordering::Relaxed)
    }

    fn non_silent_frames(&self) -> u64 {
        self.non_silent.load(Ordering::Relaxed)
    }

    fn dropped_frames(&self) -> u64 {
        self.metrics.capture_drops()
    }

    fn xrun_count(&self) -> u64 {
        self.metrics.xrun_count()
    }

    fn callback_overruns(&self) -> u64 {
        self.metrics.overruns()
    }

    fn worst_callback_us(&self) -> u64 {
        self.metrics.worst_us()
    }

    fn negotiated_quantum(&self) -> u32 {
        self.negotiated_quantum.load(Ordering::Relaxed)
    }

    fn negotiated_sample_rate(&self) -> u32 {
        self.negotiated_sample_rate.load(Ordering::Relaxed)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|value| value.clone())
    }
}

impl Drop for LinuxInputStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_do_not_depend_on_enumeration_position() {
        assert_eq!(device_id("USB Audio"), device_id("USB Audio"));
        assert_ne!(device_id("USB Audio"), device_id("Built-in Audio"));
    }

    #[test]
    fn negotiation_clamps_rate_channels_and_period_to_supported_ranges() {
        let range = SupportedStreamConfigRange::new(
            1,
            cpal::SampleRate(44_100),
            cpal::SampleRate(48_000),
            SupportedBufferSize::Range {
                min: 128,
                max: 1024,
            },
            SampleFormat::F32,
        );
        let negotiated = negotiate_config(
            [range].into_iter(),
            &StreamConfig {
                sample_rate: 96_000,
                channels: 2,
                buffer_size: 480,
                exclusive_mode: false,
            },
        )
        .unwrap();
        assert_eq!(negotiated.config.sample_rate.0, 48_000);
        assert_eq!(negotiated.channels, 1);
        assert_eq!(negotiated.period_frames, 480);
    }

    #[test]
    fn negotiation_prefers_float_stereo_and_requested_48khz_period() {
        let ranges = [
            SupportedStreamConfigRange::new(
                2,
                cpal::SampleRate(44_100),
                cpal::SampleRate(48_000),
                SupportedBufferSize::Range { min: 64, max: 2048 },
                SampleFormat::I16,
            ),
            SupportedStreamConfigRange::new(
                2,
                cpal::SampleRate(44_100),
                cpal::SampleRate(48_000),
                SupportedBufferSize::Range { min: 64, max: 2048 },
                SampleFormat::F32,
            ),
        ];
        let negotiated = negotiate_config(ranges.into_iter(), &StreamConfig::default()).unwrap();
        assert_eq!(negotiated.format, SampleFormat::F32);
        assert_eq!(negotiated.config.sample_rate.0, 48_000);
        assert_eq!(negotiated.config.channels, 2);
        assert_eq!(negotiated.period_frames, 480);
    }

    #[test]
    fn mono_capture_duplicates_samples_into_stereo() {
        assert_eq!(input_channel_sample(&[0.25], 2, 0), 0.25);
        assert_eq!(input_channel_sample(&[0.25], 2, 1), 0.25);
        assert_eq!(input_channel_sample(&[0.25, -0.5], 1, 0), -0.125);
    }

    #[test]
    fn output_channel_mapping_handles_mono_and_surround_endpoints() {
        assert_eq!(output_channel_sample(&[0.25, -0.5], 1, 0), -0.125);
        assert_eq!(output_channel_sample(&[0.25], 2, 0), 0.25);
        assert_eq!(output_channel_sample(&[0.25], 2, 1), 0.25);
        assert_eq!(output_channel_sample(&[0.25, -0.5], 4, 1), -0.5);
        assert_eq!(output_channel_sample(&[0.25, -0.5], 4, 2), 0.0);
    }

    #[test]
    fn sample_conversion_uses_cpal_normalized_sample_mapping() {
        assert_eq!(f32::from_sample(0_i16), 0.0);
        assert!((f32::from_sample(i16::MAX) - 1.0).abs() < 0.0001);
        assert_eq!(i16::from_sample(0.0_f32), 0);
    }

    #[test]
    fn output_handoff_returns_consumer_for_restart() {
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(8);
        let (returned, receive) = mpsc::sync_channel(1);
        drop(OutputHandoff {
            consumer: Some(consumer),
            returned,
        });
        let consumer = receive.try_recv().expect("consumer returned");
        assert_eq!(producer.slots(), 8);
        assert_eq!(consumer.slots(), 0);
    }

    #[test]
    fn input_handoff_returns_producer_for_restart() {
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(8);
        let (returned, receive) = mpsc::sync_channel(1);
        drop(InputHandoff {
            producer: Some(producer),
            returned,
        });
        let producer = receive.try_recv().expect("producer returned");
        assert_eq!(producer.slots(), 8);
        assert_eq!(consumer.slots(), 0);
    }

    #[test]
    fn callback_sample_counts_are_aligned_to_complete_frames() {
        assert_eq!(complete_frames(5, 2), 2);
        assert_eq!(complete_frames(7, 3), 2);
        assert_eq!(complete_frames(5, 0), 5);
    }

    #[test]
    fn diff_device_snapshots_detects_added_removed_and_default_changes() {
        let spk = DeviceInfo {
            id: "alsa:hw:0,0".to_string(),
            name: "Onboard".to_string(),
            sample_rate: 48_000,
            channels: 2,
            is_default: true,
            device_type: DeviceType::Speakers,
        };
        let mut dac = DeviceInfo {
            id: "alsa:hw:1,0".to_string(),
            name: "USB DAC".to_string(),
            sample_rate: 48_000,
            channels: 2,
            is_default: false,
            device_type: DeviceType::UsbDac,
        };
        let mic = DeviceInfo {
            id: "alsa:hw:2,0".to_string(),
            name: "USB Mic".to_string(),
            sample_rate: 48_000,
            channels: 1,
            is_default: true,
            device_type: DeviceType::UsbDac,
        };

        // Plug in USB DAC (becomes default) + USB Mic; unplug Onboard.
        dac.is_default = true;
        let events = diff_device_snapshots(
            std::slice::from_ref(&spk),
            std::slice::from_ref(&dac),
            &[],
            std::slice::from_ref(&mic),
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, DeviceEvent::Added(d) if d.id == dac.id)));
        assert!(events
            .iter()
            .any(|e| matches!(e, DeviceEvent::Removed(id) if id == &spk.id)));
        assert!(events
            .iter()
            .any(|e| matches!(e, DeviceEvent::DefaultChanged(d) if d.id == dac.id)));
        assert!(events
            .iter()
            .any(|e| matches!(e, DeviceEvent::Added(d) if d.id == mic.id)));
    }
}
