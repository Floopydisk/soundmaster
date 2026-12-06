//! Platform-agnostic audio backend traits and daemon-to-UI IPC protocol types.

use crate::profile::{EngineProfile, LatencyPreset, OutputBusProfile};
use core_dsp::biquad::EqBandParams;
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::matrix::RouteConfig;
use serde::{Deserialize, Serialize};

/// Classification of an audio endpoint device for UI icons and default latency setpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceType {
    Speakers,
    Headphones,
    Hdmi,
    Bluetooth,
    UsbDac,
    Virtual,
    Unknown,
}

impl DeviceType {
    /// Recommended target ring-buffer watermark latency in milliseconds for clock sync.
    #[must_use]
    pub const fn recommended_target_latency_ms(self) -> f32 {
        match self {
            Self::Bluetooth => 50.0,
            Self::Hdmi => 25.0,
            Self::UsbDac | Self::Headphones | Self::Speakers | Self::Virtual | Self::Unknown => {
                10.0
            }
        }
    }
}

/// Platform-independent descriptor of a physical or virtual audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Opaque OS device identifier (e.g., WASAPI endpoint ID string or PipeWire node name).
    pub id: String,
    /// Human-readable friendly name (e.g., `"Speakers (USB Audio DAC)"`).
    pub name: String,
    /// Current / preferred sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count (typically `2` for stereo).
    pub channels: u16,
    /// Whether this device is currently the OS default playback endpoint.
    pub is_default: bool,
    /// Hardware form factor / transport category.
    pub device_type: DeviceType,
}

/// Audio stream initialization parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// Desired callback period in frames (e.g., `480` = 10 ms at 48 kHz).
    pub buffer_size: u32,
    /// Request hardware exclusive mode when supported by the backend.
    pub exclusive_mode: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            buffer_size: 480,
            exclusive_mode: false,
        }
    }
}

/// Hot-plug device topology and stream health events emitted by the OS backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    Added(DeviceInfo),
    Removed(String),
    DefaultChanged(DeviceInfo),
    FormatChanged {
        device_id: String,
        sample_rate: u32,
        channels: u16,
    },
    StreamFailed {
        device_id: String,
        reason: String,
    },
}

/// Top-level platform audio backend descriptor.
pub trait AudioBackend: Send + Sync {
    /// Human-readable backend identifier (e.g., `"windows-wasapi"`, `"linux-pipewire"`).
    fn name(&self) -> &str;
}

/// Hardware render buffer telemetry snapshot reported by an [`AudioOutputStream`]
/// for pipeline-wide drift-lock & raw latency measurement.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OutputTimingSnapshot {
    /// Queued frames currently buffered inside the OS render endpoint (`GetCurrentPadding`).
    pub os_padding_frames: u32,
    /// Total hardware/endpoint buffer capacity in frames (`GetBufferSize`).
    pub os_buffer_frames: u32,
    /// Endpoint stream latency reported by the OS in milliseconds (`GetStreamLatency`).
    pub stream_latency_ms: f32,
    /// Cumulative zero-padded frames inserted on render underruns.
    pub zero_padded_frames: u64,
    /// True once the render thread has populated valid OS buffer data.
    pub valid: bool,
}

/// Platform device enumerator for playback and capture endpoints.
pub trait DeviceEnumerator: Send + Sync {
    /// Enumerate all active render (playback) endpoints.
    fn enumerate_outputs(&self) -> anyhow::Result<Vec<DeviceInfo>>;

    /// Query the OS default render endpoint, if one exists.
    fn default_output(&self) -> anyhow::Result<Option<DeviceInfo>>;

    /// Enumerate active capture (microphone/line-in) endpoints for acoustic calibration.
    fn enumerate_inputs(&self) -> anyhow::Result<Vec<DeviceInfo>> {
        Ok(Vec::new())
    }
}

/// Listener notified asynchronously when OS audio devices are plugged, unplugged,
/// or change default status.
pub trait DeviceChangeListener: Send + Sync {
    fn on_device_added(&self, device: &DeviceInfo);
    fn on_device_removed(&self, device_id: &str);
    fn on_default_changed(&self, device: &DeviceInfo);
    fn on_format_changed(&self, _device_id: &str, _sample_rate: u32, _channels: u16) {}
    fn on_stream_failed(&self, _device_id: &str, _reason: &str) {}
}

/// Active audio render stream draining samples from an SPSC ring buffer into a physical device.
pub trait AudioOutputStream: Send {
    fn start(&mut self) -> anyhow::Result<()>;
    fn stop(&mut self) -> anyhow::Result<()>;
    fn is_running(&self) -> bool;
    fn device_info(&self) -> &DeviceInfo;
    fn stream_config(&self) -> &StreamConfig;
    /// Cumulative number of buffer underruns observed by the render callback.
    fn underrun_count(&self) -> u64 {
        0
    }
    /// Cumulative zero-padded frames submitted during partial or full underruns.
    fn zero_padded_frames(&self) -> u64 {
        0
    }
    /// Live OS endpoint buffer & hardware clock snapshot for drift-lock telemetry.
    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        OutputTimingSnapshot::default()
    }
    /// Cumulative audio frames successfully submitted to the OS render endpoint.
    fn rendered_frames(&self) -> u64 {
        0
    }
    /// Cumulative backend XRUNs (overruns/underruns reported by PipeWire/ALSA).
    fn xrun_count(&self) -> u64 {
        0
    }
    /// Cumulative render callbacks whose execution exceeded the quantum budget.
    fn callback_overruns(&self) -> u64 {
        0
    }
    /// Worst observed render callback execution duration in microseconds.
    fn worst_callback_us(&self) -> u64 {
        0
    }
    /// Negotiated stream quantum / period size in frames.
    fn negotiated_quantum(&self) -> u32 {
        self.stream_config().buffer_size
    }
    /// Negotiated stream sample rate in Hz.
    fn negotiated_sample_rate(&self) -> u32 {
        self.stream_config().sample_rate
    }
    /// Most recent stream initialization or runtime error, if any.
    fn last_error(&self) -> Option<String> {
        None
    }
}

/// Active audio capture / loopback stream pushing interleaved `f32` frames into an SPSC ring buffer.
pub trait AudioInputStream: Send {
    fn start(&mut self) -> anyhow::Result<()>;
    fn stop(&mut self) -> anyhow::Result<()>;
    fn is_running(&self) -> bool;
    fn stream_config(&self) -> &StreamConfig;
    /// Cumulative audio frames captured (including idle keepalive frames).
    fn captured_frames(&self) -> u64 {
        0
    }
    /// Cumulative non-silent audio frames observed from system applications.
    fn non_silent_frames(&self) -> u64 {
        0
    }
    /// Cumulative frames dropped when the capture SPSC ring buffer was full.
    fn dropped_frames(&self) -> u64 {
        0
    }
    /// Cumulative backend XRUNs reported on the capture stream.
    fn xrun_count(&self) -> u64 {
        0
    }
    /// Cumulative capture callbacks whose execution exceeded the quantum budget.
    fn callback_overruns(&self) -> u64 {
        0
    }
    /// Worst observed capture callback execution duration in microseconds.
    fn worst_callback_us(&self) -> u64 {
        0
    }
    /// Negotiated capture stream quantum / period size in frames.
    fn negotiated_quantum(&self) -> u32 {
        self.stream_config().buffer_size
    }
    /// Negotiated capture stream sample rate in Hz.
    fn negotiated_sample_rate(&self) -> u32 {
        self.stream_config().sample_rate
    }
    /// Most recent capture initialization or runtime error, if any.
    fn last_error(&self) -> Option<String> {
        None
    }
}

/// Platform factory for creating output render streams and virtual/loopback capture streams.
pub trait StreamFactory: Send + Sync {
    /// Create a render output stream that reads interleaved `f32` samples from `consumer`.
    fn create_output_stream(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> anyhow::Result<Box<dyn AudioOutputStream>>;

    /// Create a capture / loopback input stream that writes interleaved `f32` samples into `producer`.
    fn create_loopback_stream(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> anyhow::Result<Box<dyn AudioInputStream>>;
}

/// Real-time telemetry snapshot for a single output bus, polled lock-freely by the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BusTelemetry {
    pub bus_index: usize,
    pub peak_db: f32,
    pub rms_db: f32,
    /// Estimated hardware clock drift relative to master clock in parts per million (ppm).
    pub drift_ppm: f64,
    /// Current ring-buffer fill level as a percentage `[0.0, 100.0]`.
    pub buffer_fill_pct: f32,
    /// Active delay offset in exact samples.
    pub delay_samples: u32,
    /// Cumulative render underrun count.
    pub underruns: u64,
    /// Live measured end-to-end pipeline latency (SPSC + OS buffer + stream + bus delay) in ms.
    #[serde(default)]
    pub measured_latency_ms: f32,
    /// Dynamic cross-output alignment delay currently applied in ms.
    #[serde(default)]
    pub auto_align_delay_ms: f32,
    /// Cumulative dropped/zero-padded frames on this sink.
    #[serde(default)]
    pub dropped_frames: u64,
    /// True when `auto_sync` is enabled and the PI drift controller has locked onto the clock.
    #[serde(default)]
    pub sync_locked: bool,
}

/// Summary of an acoustically calibrated output endpoint's baseline latency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationResultEntry {
    pub device_id: String,
    pub device_name: String,
    pub measured_latency_ms: f32,
    pub applied_delay_ms: f32,
}

/// Live post-DSP audio waveform envelope & 28-band log-frequency spectrum snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualizerData {
    pub wave_upper: Vec<f32>,
    pub wave_lower: Vec<f32>,
    pub spectrum: Vec<f32>,
}

/// Live capture, interception, and connectivity status reported by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    /// Endpoint ID currently being captured (empty if capture is unavailable).
    pub capture_device_id: String,
    /// Human-readable friendly name of the capture endpoint.
    pub capture_device_name: String,
    /// Capture operating mode (`"virtual-intercept"`, `"loopback-fallback"`, `"unavailable"`).
    pub capture_mode: String,
    /// True when the daemon is actively managing the OS default playback device.
    pub intercepting_default: bool,
    /// Previous physical default playback endpoint that will be restored on stop.
    pub previous_default_device_name: Option<String>,
    /// Cumulative frames delivered by capture into the DSP pipeline.
    pub capture_frames: u64,
    /// Cumulative non-silent frames received from applications.
    pub non_silent_frames: u64,
    /// Number of active follower render sinks currently open.
    pub active_sinks: usize,
    /// Cumulative frames rendered across active physical output sinks.
    pub render_frames: u64,
    /// True while the built-in L/R connectivity test tone is playing.
    pub test_tone_active: bool,
    /// True while acoustic mic/loopback latency calibration is in progress.
    #[serde(default)]
    pub calibration_active: bool,
    /// Human-readable status or latest summary from acoustic calibration.
    #[serde(default)]
    pub calibration_status: String,
    /// Latest audio-device / capture initialization or runtime error, if any.
    pub last_error: Option<String>,
    /// Active audio backend identifier (e.g., `"linux-pipewire"`, `"linux-alsa"`, `"windows-wasapi"`).
    #[serde(default)]
    pub backend_name: String,
    /// Actual negotiated sample rate in Hz reported by the active backend.
    #[serde(default)]
    pub negotiated_sample_rate: u32,
    /// Actual negotiated callback quantum / period in frames.
    #[serde(default)]
    pub negotiated_quantum: u32,
    /// Negotiated nominal callback period (`quantum / sample_rate`) in microseconds.
    #[serde(default)]
    pub negotiated_latency_us: u32,
    /// Live measured render pipeline latency (OS/PipeWire buffering + SPSC ring fill) in microseconds across active sinks (`0` when no active sinks are attached).
    #[serde(default)]
    pub measured_pipeline_latency_us: u32,
    /// Whether elevated real-time scheduling (`SCHED_FIFO`/`SCHED_RR`/MMCSS) is active.
    #[serde(default)]
    pub realtime_active: bool,
    /// Human-readable active scheduling policy (e.g. `"SCHED_FIFO (prio 70)"` or `"SCHED_OTHER"`).
    #[serde(default)]
    pub realtime_policy: String,
    /// Non-fatal scheduling advisory (distinct from `last_error` audio-device errors).
    #[serde(default)]
    pub scheduling_warning: Option<String>,
    /// Cumulative callback / DSP block executions that exceeded their quantum budget.
    #[serde(default)]
    pub callback_overruns: u64,
    /// Cumulative backend XRUNs across capture and render streams.
    #[serde(default)]
    pub xruns: u64,
    /// Cumulative capture-ring dropped/trimmed frames.
    #[serde(default)]
    pub capture_ring_drops: u64,
    /// Cumulative render underrun events across active output streams.
    #[serde(default)]
    pub render_underruns: u64,
    /// Worst observed audio/DSP callback duration in microseconds.
    #[serde(default)]
    pub worst_callback_us: u64,
    /// Monotonic counter incremented whenever audio device topology changes (hot-plug).
    #[serde(default)]
    pub device_generation: u64,
    /// Human-readable status of the virtual sink (`soundmaster_virtual` / Windows VAD).
    #[serde(default)]
    pub virtual_sink_status: String,
    /// Dedicated PipeWire / audio-device permission advisory (e.g., Flatpak portal, EACCES, metadata denial).
    #[serde(default)]
    pub permission_warning: Option<String>,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            capture_device_id: String::new(),
            capture_device_name: "None".to_string(),
            capture_mode: "unavailable".to_string(),
            intercepting_default: false,
            previous_default_device_name: None,
            capture_frames: 0,
            non_silent_frames: 0,
            active_sinks: 0,
            render_frames: 0,
            test_tone_active: false,
            calibration_active: false,
            calibration_status: String::new(),
            last_error: None,
            backend_name: String::new(),
            negotiated_sample_rate: 48_000,
            negotiated_quantum: 480,
            negotiated_latency_us: 10_000,
            measured_pipeline_latency_us: 0,
            realtime_active: false,
            realtime_policy: "Unknown".to_string(),
            scheduling_warning: None,
            callback_overruns: 0,
            xruns: 0,
            capture_ring_drops: 0,
            render_underruns: 0,
            worst_callback_us: 0,
            device_generation: 0,
            virtual_sink_status: "Unavailable".to_string(),
            permission_warning: None,
        }
    }
}

/// Commands sent from the UI client to the background audio daemon over local IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IpcCommand {
    Ping,
    GetDevices,
    GetInputDevices,
    GetProfile,
    SetProfile(EngineProfile),
    SetBusConfig {
        bus_index: usize,
        config: OutputBusProfile,
    },
    SetRouting {
        bus_index: usize,
        routes: Vec<RouteConfig>,
    },
    SetEq {
        bus_index: usize,
        bands: Vec<EqBandParams>,
    },
    SetDelay {
        bus_index: usize,
        delay_ms: f32,
    },
    SetAutoSync {
        bus_index: usize,
        enabled: bool,
    },
    SetAutoAlign {
        bus_index: usize,
        enabled: bool,
    },
    SetExclusiveMode {
        bus_index: usize,
        enabled: bool,
    },
    SetCrossover {
        bus_index: usize,
        mode: CrossoverMode,
        order: CrossoverOrder,
        frequency_hz: f32,
    },
    SetMute {
        bus_index: usize,
        mute: bool,
    },
    SetSolo {
        bus_index: usize,
        solo: bool,
    },
    SetGain {
        bus_index: usize,
        gain_db: f32,
    },
    SetMasterGain {
        gain_db: f32,
    },
    SetLimiter {
        enabled: bool,
    },
    SetStreamConfig {
        sample_rate: u32,
        block_size: u32,
    },
    SetLatencyPreset {
        preset: Option<LatencyPreset>,
    },
    GetTelemetry,
    GetVisualizer,
    GetStatus,
    RunConnectivityTest,
    StartAcousticCalibration {
        input_device_id: Option<String>,
    },
    CancelAcousticCalibration,
    SetInterceptDefault {
        enabled: bool,
    },
    SaveProfile {
        name: String,
    },
    LoadProfile {
        name: String,
    },
    ListProfiles,
}

/// Responses sent by the daemon back to the UI client over local IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum IpcResponse {
    Pong { backend: String, sample_rate: u32 },
    Devices(Vec<DeviceInfo>),
    Profile(EngineProfile),
    Telemetry(Vec<BusTelemetry>),
    Visualizer(VisualizerData),
    Status(EngineStatus),
    Profiles(Vec<String>),
    Ok,
    Error(String),
}
