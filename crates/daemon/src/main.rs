//! `SoundMaster` Daemon: Headless real-time audio router, DSP engine, clock-drift
//! synchronizer, Windows virtual-endpoint interceptor, and local IPC server.
//!
//! Runs continuously in the background even when `soundmaster-ui` is closed or
//! minimized to the system tray.

use soundmaster_daemon::{calibration, service, sinks};

use anyhow::{Context, Result};
use core_dsp::graph::{DspGraph, DspGraphConfig};
use core_dsp::matrix::InputChannel;
use engine_core::ipc::{IpcHandler, IpcServer};
use engine_core::profile::{EngineProfile, ProfileManager};
use engine_core::rt::{
    enable_denormal_ftz_daz, frame_floor, pop_frames, trim_capture_backlog, Wakeup,
};
use engine_core::single_instance::SingleInstanceGuard;
use engine_core::traits::{
    AudioBackend, AudioInputStream, DeviceChangeListener, DeviceEnumerator, DeviceInfo, DeviceType,
    EngineStatus, IpcCommand, IpcResponse, StreamConfig,
};
use engine_core::SharedEngineState;
use sinks::{
    drain_sink_commands, fan_out_sinks, recompute_sink_maps, ActiveOutputSink, Garbage,
    GarbageRetirer, ManagerEvent, SinkCommand, SinkEventSender, SinkHealthCounters, SinkManager,
    SinkManagerConfig, GARBAGE_QUEUE_CAPACITY, MAX_DEVICE_CHANNELS, MAX_SINKS,
    SINK_COMMAND_QUEUE_CAPACITY,
};
use std::f32::consts::TAU;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

/// Maximum pre-allocated output bus slots in the real-time DSP graph.
const MAX_BUSES: usize = 16;

/// Platform backend type alias.
#[cfg(windows)]
type PlatformBackend = backend_windows::WindowsBackend;

#[cfg(not(windows))]
type PlatformBackend = backend_linux::LinuxBackend;

/// Zero-allocation L -> R -> Both stereo chime generator injected into the DSP
/// input bus when a connectivity test is requested.
///
/// Tests the complete signal path: Routing Matrix -> Crossover -> PEQ -> Delay ->
/// Meters -> Clock-Sync Resampler -> SPSC Ring Buffer -> Physical WASAPI Output.
struct ConnectivityTestTone {
    sample_rate: f32,
    seen_trigger: u64,
    active: bool,
    frame_pos: usize,
    total_frames: usize,
    phase: f32,
}

impl ConnectivityTestTone {
    /// Amplitude corresponding to roughly `-18 dBFS` (clearly audible yet gentle).
    const AMPLITUDE: f32 = 0.125;

    fn new(sample_rate: f32) -> Self {
        let seg = ((sample_rate * 0.40).round() as usize).max(1);
        let gap = ((sample_rate * 0.08).round() as usize).max(1);
        Self {
            sample_rate: sample_rate.max(8000.0),
            seen_trigger: 0,
            active: false,
            frame_pos: 0,
            total_frames: seg * 3 + gap * 2,
            phase: 0.0,
        }
    }

    /// Poll `trigger_counter` and mix active test-tone frames into interleaved `buf`
    /// (`channels >= 2`). Preserves channels `2..channels` untouched. Zero heap allocations.
    fn process_interleaved(
        &mut self,
        trigger_counter: u64,
        buf: &mut [f32],
        channels: usize,
    ) -> bool {
        if trigger_counter != self.seen_trigger {
            self.seen_trigger = trigger_counter;
            self.active = true;
            self.frame_pos = 0;
            self.phase = 0.0;
        }
        if !self.active || channels < 2 {
            return false;
        }

        let seg = ((self.sample_rate * 0.40).round() as usize).max(1);
        let gap = ((self.sample_rate * 0.08).round() as usize).max(1);
        let fade = ((self.sample_rate * 0.012).round() as usize).max(1);

        let s0_end = seg;
        let s1_start = s0_end + gap;
        let s1_end = s1_start + seg;
        let s2_start = s1_end + gap;
        let s2_end = s2_start + seg;

        for frame in buf.chunks_exact_mut(channels) {
            if self.frame_pos >= self.total_frames {
                self.active = false;
                break;
            }
            let pos = self.frame_pos;
            self.frame_pos += 1;

            let (freq, local_pos, gain_l, gain_r) = if pos < s0_end {
                // Segment 1: Left channel (A4 = 440 Hz)
                (440.0_f32, pos, 1.0_f32, 0.0_f32)
            } else if pos >= s1_start && pos < s1_end {
                // Segment 2: Right channel (C#5 = 554.37 Hz)
                (554.37_f32, pos - s1_start, 0.0_f32, 1.0_f32)
            } else if pos >= s2_start && pos < s2_end {
                // Segment 3: Both channels / Mono+Sub verify (E5 = 659.25 Hz)
                (659.25_f32, pos - s2_start, 0.707_f32, 0.707_f32)
            } else {
                continue;
            };

            let env_in = (local_pos as f32 / fade as f32).min(1.0);
            let env_out =
                ((seg.saturating_sub(1).saturating_sub(local_pos)) as f32 / fade as f32).min(1.0);
            let env = env_in.min(env_out);

            self.phase = (self.phase + TAU * freq / self.sample_rate) % TAU;
            let sample = self.phase.sin() * Self::AMPLITUDE * env;
            frame[0] = (frame[0] + sample * gain_l).clamp(-1.0, 1.0);
            frame[1] = (frame[1] + sample * gain_r).clamp(-1.0, 1.0);
        }

        self.active
    }
}

/// Scheduling status reported by the DSP thread after attempting RT elevation.
#[derive(Debug, Clone)]
struct SchedulingSnapshot {
    realtime_active: bool,
    realtime_policy: String,
    scheduling_warning: Option<String>,
}

impl Default for SchedulingSnapshot {
    fn default() -> Self {
        Self {
            realtime_active: false,
            realtime_policy: "Initializing".to_string(),
            scheduling_warning: None,
        }
    }
}

/// Shared runtime status and interception controls queried by IPC and startup diagnostics.
struct EngineRuntime {
    backend_name: String,
    configured_sample_rate: u32,
    configured_block_size: u32,
    capture_device_id: String,
    capture_device_name: String,
    capture_mode: String,
    permission_warning: Mutex<Option<String>>,
    capture_stream: Mutex<Option<Box<dyn AudioInputStream>>>,
    #[cfg(windows)]
    default_guard: Mutex<Option<backend_windows::policy_config::DefaultEndpointGuard>>,
    #[cfg(target_os = "linux")]
    default_guard: Mutex<Option<backend_linux::LinuxDefaultGuard>>,
    sink_health: Arc<SinkHealthCounters>,
    scheduling: Arc<Mutex<SchedulingSnapshot>>,
    dsp_callback_overruns: Arc<AtomicU64>,
    dsp_worst_callback_us: Arc<AtomicU64>,
    capture_backlog_drops: Arc<AtomicU64>,
    device_generation: Arc<AtomicU64>,
    test_tone_trigger: Arc<AtomicU64>,
    test_tone_active: Arc<AtomicBool>,
    dsp_wakeup: Arc<Wakeup>,
    cal_shared: Arc<calibration::CalibrationShared>,
}

impl EngineRuntime {
    #[allow(clippy::too_many_lines)]
    fn snapshot_status(&self) -> EngineStatus {
        let (
            capture_frames,
            non_silent_frames,
            cap_dropped,
            cap_xruns,
            cap_overruns,
            cap_worst_us,
            cap_quantum,
            cap_rate,
            last_error,
        ) = self
            .capture_stream
            .lock()
            .ok()
            .and_then(|guard| {
                guard.as_ref().map(|cap| {
                    (
                        cap.captured_frames(),
                        cap.non_silent_frames(),
                        cap.dropped_frames(),
                        cap.xrun_count(),
                        cap.callback_overruns(),
                        cap.worst_callback_us(),
                        cap.negotiated_quantum(),
                        cap.negotiated_sample_rate(),
                        cap.last_error(),
                    )
                })
            })
            .unwrap_or((0, 0, 0, 0, 0, 0, 0, 0, None));

        #[cfg(any(windows, target_os = "linux"))]
        let (intercepting_default, previous_default_device_name) = self
            .default_guard
            .lock()
            .ok()
            .and_then(|guard| {
                guard.as_ref().map(|g| {
                    #[cfg(windows)]
                    let prev = g.previous_physical_name().map(ToOwned::to_owned);
                    #[cfg(target_os = "linux")]
                    let prev = g.previous_physical_name();
                    (g.is_engaged(), prev)
                })
            })
            .unwrap_or((false, None));

        #[cfg(not(any(windows, target_os = "linux")))]
        let (intercepting_default, previous_default_device_name) = (false, None);

        let sched = self
            .scheduling
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        let render_quantum = self
            .sink_health
            .negotiated_render_quantum
            .load(Ordering::Relaxed);
        let render_rate = self
            .sink_health
            .negotiated_render_sample_rate
            .load(Ordering::Relaxed);
        let negotiated_sample_rate = if cap_rate > 0 {
            cap_rate
        } else if render_rate > 0 {
            render_rate
        } else {
            self.configured_sample_rate
        };
        let negotiated_quantum = if cap_quantum > 0 {
            cap_quantum
        } else if render_quantum > 0 {
            render_quantum
        } else {
            self.configured_block_size
        };
        let negotiated_latency_us = if negotiated_sample_rate > 0 {
            ((u64::from(negotiated_quantum) * 1_000_000) / u64::from(negotiated_sample_rate))
                .min(u64::from(u32::MAX)) as u32
        } else {
            0
        };
        let measured_pipeline_latency_us = self
            .sink_health
            .max_pipeline_latency_us
            .load(Ordering::Relaxed);

        let dsp_overruns = self.dsp_callback_overruns.load(Ordering::Relaxed);
        let render_overruns = self
            .sink_health
            .total_render_overruns
            .load(Ordering::Relaxed);
        let render_xruns = self.sink_health.total_render_xruns.load(Ordering::Relaxed);
        let render_underruns = self
            .sink_health
            .total_render_underruns
            .load(Ordering::Relaxed);
        let backlog_drops = self.capture_backlog_drops.load(Ordering::Relaxed);
        let worst_callback_us = self
            .dsp_worst_callback_us
            .load(Ordering::Relaxed)
            .max(cap_worst_us)
            .max(
                self.sink_health
                    .worst_render_callback_us
                    .load(Ordering::Relaxed),
            );

        let virtual_sink_status = match self.capture_mode.as_str() {
            "virtual-intercept" => {
                if intercepting_default {
                    if self.backend_name == "linux-pipewire" {
                        "Active (soundmaster_virtual · default sink)".to_string()
                    } else {
                        "Active (virtual endpoint · default output)".to_string()
                    }
                } else if self.backend_name == "linux-pipewire" {
                    "Standby (soundmaster_virtual ready; manual route)".to_string()
                } else {
                    "Standby (virtual endpoint ready)".to_string()
                }
            }
            "alsa-input" => "ALSA fallback (no virtual sink)".to_string(),
            "loopback-fallback" => "Loopback fallback".to_string(),
            _ => "Unavailable".to_string(),
        };
        let mut permission_warning = self.permission_warning.lock().ok().and_then(|g| g.clone());
        if permission_warning.is_none() {
            if let Some(ref err) = last_error {
                let lower = err.to_ascii_lowercase();
                if lower.contains("permission")
                    || lower.contains("eacces")
                    || lower.contains("eperm")
                    || lower.contains("not authorized")
                    || lower.contains("metadata")
                {
                    permission_warning = Some(err.clone());
                }
            }
        }

        EngineStatus {
            capture_device_id: self.capture_device_id.clone(),
            capture_device_name: self.capture_device_name.clone(),
            capture_mode: self.capture_mode.clone(),
            intercepting_default,
            previous_default_device_name,
            capture_frames,
            non_silent_frames,
            active_sinks: self.sink_health.active_sinks.load(Ordering::Relaxed),
            render_frames: self
                .sink_health
                .total_rendered_frames
                .load(Ordering::Relaxed),
            test_tone_active: self.test_tone_active.load(Ordering::Relaxed),
            last_error,
            calibration_active: self.cal_shared.active.load(Ordering::Relaxed),
            calibration_status: self.cal_shared.status_text(),
            backend_name: self.backend_name.clone(),
            negotiated_sample_rate,
            negotiated_quantum,
            negotiated_latency_us,
            measured_pipeline_latency_us,
            realtime_active: sched.realtime_active,
            realtime_policy: sched.realtime_policy,
            scheduling_warning: sched.scheduling_warning,
            callback_overruns: dsp_overruns
                .saturating_add(cap_overruns)
                .saturating_add(render_overruns),
            xruns: cap_xruns.saturating_add(render_xruns),
            capture_ring_drops: cap_dropped.saturating_add(backlog_drops),
            render_underruns,
            worst_callback_us,
            device_generation: self.device_generation.load(Ordering::Acquire),
            virtual_sink_status,
            permission_warning,
        }
    }

    fn trigger_connectivity_test(&self) {
        self.test_tone_trigger.fetch_add(1, Ordering::AcqRel);
        self.dsp_wakeup.notify();
    }

    #[cfg(windows)]
    fn set_intercept_default(&self, enabled: bool) -> Result<()> {
        let mut guard = self
            .default_guard
            .lock()
            .map_err(|_| anyhow::anyhow!("default endpoint guard lock poisoned"))?;
        let Some(policy) = guard.as_mut() else {
            anyhow::bail!(
                "no dedicated virtual audio endpoint is active; install the bundled signed Virtual Audio Driver (drivers/mit-signed-vad) first"
            );
        };
        if enabled {
            policy.engage()
        } else {
            policy.restore()
        }
    }

    #[cfg(target_os = "linux")]
    fn set_intercept_default(&self, enabled: bool) -> Result<()> {
        let mut guard = self
            .default_guard
            .lock()
            .map_err(|_| anyhow::anyhow!("default sink guard lock poisoned"))?;
        let Some(policy) = guard.as_mut() else {
            anyhow::bail!(
                "PipeWire virtual sink interception is unavailable (running on ALSA fallback); start PipeWire or route audio manually"
            );
        };
        if enabled {
            policy.engage()
        } else {
            policy.restore()
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn set_intercept_default(&self, _enabled: bool) -> Result<()> {
        anyhow::bail!("default-endpoint switching is not supported on this platform")
    }

    fn shutdown(&self) {
        self.cal_shared.cancel.store(true, Ordering::Release);
        if let Ok(mut cap_guard) = self.capture_stream.lock() {
            if let Some(mut cap) = cap_guard.take() {
                let _ = cap.stop();
            }
        }
        #[cfg(any(windows, target_os = "linux"))]
        if let Ok(mut guard) = self.default_guard.lock() {
            if let Some(mut policy) = guard.take() {
                if let Err(err) = policy.restore() {
                    tracing::warn!("failed to restore previous default audio endpoint: {err}");
                }
            }
        }
    }
}

/// Control request sent to the daemon's main async loop to reconfigure or recover
/// the active audio pipeline session.
#[derive(Debug, Clone)]
enum SessionRestartRequest {
    Reconfigure { sample_rate: u32, block_size: u32 },
    RecoverCapture { reason: String },
}

/// Hot-plug listener logging device topology changes and refreshing cached endpoints.
struct DaemonDeviceListener {
    backend: PlatformBackend,
    devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    input_devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    session: Arc<SharedSessionHandle>,
    restart_tx: tokio::sync::mpsc::UnboundedSender<SessionRestartRequest>,
    device_generation: Arc<AtomicU64>,
}

impl DaemonDeviceListener {
    fn refresh(&self) {
        if let Ok(list) = self.backend.enumerate_outputs() {
            if let Ok(mut guard) = self.devices_cache.lock() {
                *guard = list;
            }
        }
        if let Ok(inputs) = self.backend.enumerate_inputs() {
            if let Ok(mut guard) = self.input_devices_cache.lock() {
                *guard = inputs;
            }
        }
        self.device_generation.fetch_add(1, Ordering::Release);
    }

    fn emit(&self, ev: ManagerEvent) {
        self.session.send_sink_event(ev);
    }
}

impl DeviceChangeListener for DaemonDeviceListener {
    fn on_device_added(&self, device: &DeviceInfo) {
        tracing::info!(id = %device.id, name = %device.name, "audio device connected");
        self.refresh();
        self.emit(ManagerEvent::DevicesChanged);
    }

    fn on_device_removed(&self, device_id: &str) {
        tracing::warn!(id = %device_id, "audio device disconnected");
        self.refresh();
        self.emit(ManagerEvent::DevicesChanged);
    }

    fn on_default_changed(&self, device: &DeviceInfo) {
        tracing::info!(id = %device.id, name = %device.name, "OS default audio device changed");
        self.refresh();
        self.emit(ManagerEvent::DevicesChanged);
    }

    fn on_format_changed(&self, device_id: &str, sample_rate: u32, channels: u16) {
        tracing::info!(
            id = %device_id,
            sample_rate,
            channels,
            "audio device format changed"
        );
        self.refresh();
        self.emit(ManagerEvent::DevicesChanged);
    }

    fn on_stream_failed(&self, device_id: &str, reason: &str) {
        let is_capture = self.session.runtime().is_some_and(|rt| {
            !rt.capture_device_id.is_empty() && rt.capture_device_id == device_id
        });
        if is_capture {
            tracing::warn!(
                id = %device_id,
                reason = %reason,
                "audio capture stream failed; scheduling automatic pipeline session recovery"
            );
            self.refresh();
            let _ = self.restart_tx.send(SessionRestartRequest::RecoverCapture {
                reason: reason.to_string(),
            });
            return;
        }
        tracing::warn!(
            id = %device_id,
            reason = %reason,
            "audio output stream failed; scheduling automatic recovery"
        );
        self.refresh();
        self.emit(ManagerEvent::StreamFailed(device_id.to_string()));
    }
}

/// Live references to the currently active audio pipeline session so IPC handlers
/// keep working seamlessly across sample-rate / buffer-size restarts.
struct SharedSessionHandle {
    runtime: Mutex<Option<Arc<EngineRuntime>>>,
    sink_events: Arc<Mutex<Option<SinkEventSender>>>,
}

impl SharedSessionHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            runtime: Mutex::new(None),
            sink_events: Arc::new(Mutex::new(None)),
        })
    }

    fn set_active(&self, runtime: Arc<EngineRuntime>, sink_events: SinkEventSender) {
        if let Ok(mut g) = self.runtime.lock() {
            *g = Some(runtime);
        }
        if let Ok(mut g) = self.sink_events.lock() {
            *g = Some(sink_events);
        }
    }

    fn clear(&self) {
        if let Ok(mut g) = self.runtime.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.sink_events.lock() {
            *g = None;
        }
    }

    fn runtime(&self) -> Option<Arc<EngineRuntime>> {
        self.runtime.lock().ok().and_then(|g| g.clone())
    }

    fn sink_events_clone(&self) -> Option<SinkEventSender> {
        self.sink_events.lock().ok().and_then(|g| g.clone())
    }

    fn send_sink_event(&self, ev: ManagerEvent) {
        if let Some(tx) = self.sink_events_clone() {
            tx.send(ev);
        }
    }
}

/// IPC command handler bridging UI requests to the lock-free `SharedEngineState`.
struct DaemonIpcHandler {
    backend: PlatformBackend,
    state: Arc<SharedEngineState>,
    profiles: Arc<ProfileManager>,
    devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    input_devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    session: Arc<SharedSessionHandle>,
    cal_shared: Arc<calibration::CalibrationShared>,
    restart_tx: tokio::sync::mpsc::UnboundedSender<SessionRestartRequest>,
}

impl DaemonIpcHandler {
    fn snapshot_status(&self) -> EngineStatus {
        self.session
            .runtime()
            .map_or_else(EngineStatus::default, |rt| rt.snapshot_status())
    }
}

impl IpcHandler for DaemonIpcHandler {
    #[allow(clippy::too_many_lines)]
    fn handle_command(
        &self,
        cmd: IpcCommand,
    ) -> Pin<Box<dyn Future<Output = IpcResponse> + Send + '_>> {
        Box::pin(async move {
            match cmd {
                IpcCommand::Ping => {
                    let sr = self.state.profile.load().sample_rate;
                    IpcResponse::Pong {
                        backend: self.backend.name().to_string(),
                        sample_rate: sr,
                    }
                }
                IpcCommand::GetDevices => match self.backend.enumerate_outputs() {
                    Ok(list) => {
                        if let Ok(mut guard) = self.devices_cache.lock() {
                            guard.clone_from(&list);
                        }
                        IpcResponse::Devices(list)
                    }
                    Err(e) => IpcResponse::Error(format!("device enumeration failed: {e}")),
                },
                IpcCommand::GetInputDevices => match self.backend.enumerate_inputs() {
                    Ok(list) => {
                        if let Ok(mut guard) = self.input_devices_cache.lock() {
                            guard.clone_from(&list);
                        }
                        IpcResponse::Devices(list)
                    }
                    Err(e) => IpcResponse::Error(format!("input enumeration failed: {e}")),
                },
                IpcCommand::GetProfile => {
                    IpcResponse::Profile((**self.state.profile.load()).clone())
                }
                IpcCommand::SetProfile(profile) => {
                    let prev = self.state.profile.load();
                    let sr_changed = prev.sample_rate != profile.sample_rate
                        || prev.block_size != profile.block_size;
                    let (sr, bs) = (profile.sample_rate, profile.block_size);
                    self.state.publish_profile(profile);
                    if sr_changed {
                        let _ = self.restart_tx.send(SessionRestartRequest::Reconfigure {
                            sample_rate: sr,
                            block_size: bs,
                        });
                    } else {
                        self.session.send_sink_event(ManagerEvent::RoutingChanged);
                    }
                    IpcResponse::Ok
                }
                IpcCommand::SetBusConfig { bus_index, config } => {
                    self.state.update_profile(|p| {
                        let prev_dev = p.buses.get(bus_index).map(|b| b.device_id.clone());
                        let next_dev = config.device_id.clone();
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            *bus = config;
                        }
                        if prev_dev.as_deref() != Some(next_dev.as_str()) && !next_dev.is_empty() {
                            let _ = calibration::reapply_persisted_calibration(p);
                        }
                    });
                    self.session.send_sink_event(ManagerEvent::RoutingChanged);
                    IpcResponse::Ok
                }
                IpcCommand::SetRouting { bus_index, routes } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.routes = routes;
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetEq { bus_index, bands } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.eq_bands = bands;
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetDelay {
                    bus_index,
                    delay_ms,
                } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.delay_ms = delay_ms.clamp(-2000.0, 2000.0);
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetAutoSync { bus_index, enabled } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.auto_sync = enabled;
                        }
                    });
                    self.session.send_sink_event(ManagerEvent::RoutingChanged);
                    IpcResponse::Ok
                }
                IpcCommand::SetAutoAlign { bus_index, enabled } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.auto_align = enabled;
                        }
                    });
                    self.session.send_sink_event(ManagerEvent::RoutingChanged);
                    IpcResponse::Ok
                }
                IpcCommand::SetExclusiveMode { bus_index, enabled } => {
                    self.state.update_profile(|p| {
                        let target_dev = p
                            .buses
                            .get(bus_index)
                            .map(|b| b.device_id.clone())
                            .unwrap_or_default();
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.exclusive_mode = enabled;
                        }
                        if !target_dev.is_empty() {
                            for bus in &mut p.buses {
                                if bus.device_id == target_dev {
                                    bus.exclusive_mode = enabled;
                                }
                            }
                        }
                    });
                    self.session.send_sink_event(ManagerEvent::RoutingChanged);
                    IpcResponse::Ok
                }
                IpcCommand::SetCrossover {
                    bus_index,
                    mode,
                    order,
                    frequency_hz,
                } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.crossover_mode = mode;
                            bus.crossover_order = order;
                            bus.crossover_freq_hz = frequency_hz.clamp(20.0, 2000.0);
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetMute { bus_index, mute } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.mute = mute;
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetSolo { bus_index, solo } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.solo = solo;
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetGain { bus_index, gain_db } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            bus.gain_db = gain_db.clamp(-120.0, 24.0);
                        }
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetMasterGain { gain_db } => {
                    self.state.update_profile(|p| {
                        p.master_gain_db = gain_db.clamp(-60.0, 24.0);
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetLimiter { enabled } => {
                    self.state.update_profile(|p| {
                        p.limiter_enabled = enabled;
                    });
                    IpcResponse::Ok
                }
                IpcCommand::SetStreamConfig {
                    sample_rate,
                    block_size,
                } => {
                    if !matches!(sample_rate, 44_100 | 48_000 | 96_000) {
                        return IpcResponse::Error(format!(
                            "unsupported sample rate {sample_rate} Hz"
                        ));
                    }
                    if !matches!(block_size, 128 | 256 | 480 | 512 | 1024 | 2048) {
                        return IpcResponse::Error(format!("unsupported block size {block_size}"));
                    }
                    self.state.update_profile(|p| {
                        p.sample_rate = sample_rate;
                        p.block_size = block_size;
                        if p.latency_preset
                            .is_some_and(|preset| preset.block_size() != block_size)
                        {
                            p.latency_preset = None;
                        }
                    });
                    let _ = self.restart_tx.send(SessionRestartRequest::Reconfigure {
                        sample_rate,
                        block_size,
                    });
                    let updated = (**self.state.profile.load()).clone();
                    IpcResponse::Profile(updated)
                }
                IpcCommand::SetLatencyPreset { preset } => {
                    let (sr, bs) = {
                        let current = self.state.profile.load();
                        let next_bs = preset.map_or(
                            current.block_size,
                            engine_core::profile::LatencyPreset::block_size,
                        );
                        (current.sample_rate, next_bs)
                    };
                    self.state.update_profile(|p| {
                        p.latency_preset = preset;
                        if let Some(selected) = preset {
                            p.block_size = selected.block_size();
                        }
                    });
                    let _ = self.restart_tx.send(SessionRestartRequest::Reconfigure {
                        sample_rate: sr,
                        block_size: bs,
                    });
                    let updated = (**self.state.profile.load()).clone();
                    IpcResponse::Profile(updated)
                }
                IpcCommand::GetTelemetry => IpcResponse::Telemetry(self.state.collect_telemetry()),
                IpcCommand::GetVisualizer => {
                    IpcResponse::Visualizer(self.state.snapshot_visualizer())
                }
                IpcCommand::GetStatus => IpcResponse::Status(self.snapshot_status()),
                IpcCommand::RunConnectivityTest => {
                    tracing::info!("connectivity test tone triggered via IPC");
                    if let Some(rt) = self.session.runtime() {
                        rt.trigger_connectivity_test();
                    }
                    IpcResponse::Status(self.snapshot_status())
                }
                IpcCommand::StartAcousticCalibration { input_device_id } => {
                    let sr = self.state.profile.load().sample_rate;
                    let Some(sink_events) = self.session.sink_events_clone() else {
                        return IpcResponse::Error(
                            "audio pipeline is restarting; retry calibration shortly".to_string(),
                        );
                    };
                    match calibration::start_acoustic_calibration(
                        self.backend.clone(),
                        Arc::clone(&self.state),
                        Some(Arc::clone(&self.profiles)),
                        sink_events,
                        Arc::clone(&self.cal_shared),
                        sr,
                        input_device_id,
                    ) {
                        Ok(()) => IpcResponse::Status(self.snapshot_status()),
                        Err(err) => IpcResponse::Error(format!("{err:#}")),
                    }
                }
                IpcCommand::CancelAcousticCalibration => {
                    self.cal_shared.cancel.store(true, Ordering::Release);
                    IpcResponse::Status(self.snapshot_status())
                }
                IpcCommand::SetInterceptDefault { enabled } => {
                    let res = self.session.runtime().map_or_else(
                        || Err(anyhow::anyhow!("audio runtime not active")),
                        |rt| rt.set_intercept_default(enabled),
                    );
                    match res {
                        Ok(()) => IpcResponse::Status(self.snapshot_status()),
                        Err(err) => IpcResponse::Error(format!("{err:#}")),
                    }
                }
                IpcCommand::SaveProfile { name } => {
                    let mut current = (**self.state.profile.load()).clone();
                    current.name = name;
                    match self.profiles.save(&current) {
                        Ok(()) => {
                            self.state.publish_profile(current);
                            IpcResponse::Ok
                        }
                        Err(e) => IpcResponse::Error(format!("failed to save profile: {e}")),
                    }
                }
                IpcCommand::LoadProfile { name } => match self.profiles.load(&name) {
                    Ok(loaded) => {
                        let prev = self.state.profile.load();
                        let sr_changed = prev.sample_rate != loaded.sample_rate
                            || prev.block_size != loaded.block_size;
                        let (sr, bs) = (loaded.sample_rate, loaded.block_size);
                        self.state.publish_profile(loaded.clone());
                        if sr_changed {
                            let _ = self.restart_tx.send(SessionRestartRequest::Reconfigure {
                                sample_rate: sr,
                                block_size: bs,
                            });
                        } else {
                            self.session.send_sink_event(ManagerEvent::RoutingChanged);
                        }
                        IpcResponse::Profile(loaded)
                    }
                    Err(e) => IpcResponse::Error(format!("failed to load profile: {e}")),
                },
                IpcCommand::ListProfiles => match self.profiles.list() {
                    Ok(list) => IpcResponse::Profiles(list),
                    Err(e) => IpcResponse::Error(format!("failed to list profiles: {e}")),
                },
            }
        })
    }
}

/// Resolve the directory used to persist TOML/JSON presets.
fn default_profiles_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("SoundMaster").join("profiles");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("soundmaster")
            .join("profiles");
    }
    PathBuf::from("profiles")
}

/// Assign `Left`/`Right` buses to channels `0`/`1` of the first eligible output device
/// (preferring `preferred_device_id`, then `is_default`, then first non-virtual/non-captured)
/// when no bus has a `device_id` yet.
fn apply_first_run_routing(
    profile: &mut EngineProfile,
    devices: &[DeviceInfo],
    captured_device_id: Option<&str>,
    preferred_device_id: Option<&str>,
) -> Option<String> {
    if profile.buses.iter().any(|b| !b.device_id.is_empty()) {
        return None;
    }

    let is_eligible = |d: &&DeviceInfo| {
        d.device_type != DeviceType::Virtual && captured_device_id != Some(d.id.as_str())
    };
    let target = preferred_device_id
        .and_then(|pref| devices.iter().find(|d| is_eligible(d) && d.id == pref))
        .or_else(|| devices.iter().find(|d| is_eligible(d) && d.is_default))
        .or_else(|| devices.iter().find(is_eligible))?;

    let mut assigned = false;
    for bus in &mut profile.buses {
        if bus.routes.iter().any(|r| r.source == InputChannel::Left) {
            bus.device_id.clone_from(&target.id);
            bus.device_channel = 0;
            assigned = true;
        } else if bus.routes.iter().any(|r| r.source == InputChannel::Right) {
            bus.device_id.clone_from(&target.id);
            bus.device_channel = 1;
            assigned = true;
        }
    }

    assigned.then(|| target.name.clone())
}

/// Spawn the real-time DSP processing & multi-output fan-out thread.
///
/// Inside the audio loop: zero heap allocations, zero deallocations, zero blocking locks, zero I/O.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn spawn_dsp_thread(
    sample_rate: u32,
    block_size: usize,
    capture_channels: usize,
    mut capture_consumer: rtrb::Consumer<f32>,
    mut cmd_rx: rtrb::Consumer<SinkCommand>,
    state: Arc<SharedEngineState>,
    sink_health: Arc<SinkHealthCounters>,
    scheduling: Arc<Mutex<SchedulingSnapshot>>,
    dsp_callback_overruns: Arc<AtomicU64>,
    dsp_worst_callback_us: Arc<AtomicU64>,
    capture_backlog_drops: Arc<AtomicU64>,
    test_tone_trigger: Arc<AtomicU64>,
    test_tone_active: Arc<AtomicBool>,
    garbage_tx: rtrb::Producer<Garbage>,
    cal_shared: Arc<calibration::CalibrationShared>,
    wakeup: Arc<Wakeup>,
    running: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    let handle = thread::Builder::new()
        .name("soundmaster-dsp".to_string())
        .spawn(move || {
            #[cfg(windows)]
            let _mmcss = match backend_windows::mmcss::boost_thread_priority() {
                Ok(guard) => {
                    if let Ok(mut slot) = scheduling.lock() {
                        *slot = SchedulingSnapshot {
                            realtime_active: true,
                            realtime_policy: "MMCSS Pro Audio".to_string(),
                            scheduling_warning: None,
                        };
                    }
                    Some(guard)
                }
                Err(err) => {
                    if let Ok(mut slot) = scheduling.lock() {
                        *slot = SchedulingSnapshot {
                            realtime_active: false,
                            realtime_policy: "Standard".to_string(),
                            scheduling_warning: Some(format!(
                                "MMCSS Pro Audio priority unavailable: {err}"
                            )),
                        };
                    }
                    None
                }
            };
            #[cfg(target_os = "linux")]
            {
                let report = backend_linux::rt_sched::apply_realtime_scheduling(70);
                if let Ok(mut slot) = scheduling.lock() {
                    *slot = SchedulingSnapshot {
                        realtime_active: report.active,
                        realtime_policy: report.policy,
                        scheduling_warning: report.warning,
                    };
                }
            }
            #[cfg(not(any(windows, target_os = "linux")))]
            {
                if let Ok(mut slot) = scheduling.lock() {
                    *slot = SchedulingSnapshot {
                        realtime_active: false,
                        realtime_policy: "Standard".to_string(),
                        scheduling_warning: None,
                    };
                }
            }
            let _denormal_guard = enable_denormal_ftz_daz();

            wakeup.register_current();

            let capture_channels = capture_channels.clamp(2, core_dsp::matrix::MAX_INPUT_CHANNELS);
            let sr_f32 = sample_rate as f32;
            let mut graph = DspGraph::new(sr_f32, block_size, MAX_BUSES);
            let mut garbage = GarbageRetirer::new(garbage_tx);
            let mut sinks: Vec<Box<ActiveOutputSink>> = Vec::with_capacity(MAX_SINKS);
            let mut test_tone = ConnectivityTestTone::new(sr_f32);
            let mut cal_injector = calibration::CalibrationChirpInjector::new(sr_f32);

            // Capture initial config snapshot before entering the real-time loop.
            let mut current_cfg: Arc<DspGraphConfig> = state.dsp_config.load_full();
            let mut current_gen: u64 = current_cfg.generation;
            graph.apply_config(&current_cfg);

            // Pre-allocated real-time scratch buffers — NEVER reallocated in the loop.
            let quantum_samples = block_size * capture_channels;
            // Cap capture-to-DSP backlog at ~20 ms (or 2 blocks) and trim to 1 block (~10 ms)
            // so scheduling stalls never accumulate hundreds of milliseconds of stale input lag.
            let max_capture_backlog = frame_floor(
                ((sample_rate as usize * capture_channels * 20) / 1000).max(quantum_samples * 2),
                capture_channels,
            );
            let mut input_interleaved = vec![0.0_f32; quantum_samples];
            let max_resampled_frames = block_size + 32;
            let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
                std::array::from_fn(|_| vec![0.0_f32; max_resampled_frames]);
            let mut out_interleaved = vec![0.0_f32; max_resampled_frames * MAX_DEVICE_CHANNELS];

            tracing::info!(
                sample_rate,
                block_size,
                capture_channels,
                "real-time DSP processing thread started"
            );

            while running.load(Ordering::Acquire) {
                // 0. Drain pending sink add/remove commands and flush overflowed garbage
                //    before any early `continue` on capture availability.
                garbage.flush();
                drain_sink_commands(&mut cmd_rx, &mut sinks, &current_cfg, &mut garbage);
                sink_health
                    .active_sinks
                    .store(sinks.len(), Ordering::Relaxed);

                if capture_consumer.slots() < quantum_samples {
                    wakeup.wait(Duration::from_millis(20));
                    continue;
                }

                // 0b. Keep capture queue latency bounded to ~10–20 ms across scheduling stalls.
                let trimmed = trim_capture_backlog(
                    &mut capture_consumer,
                    quantum_samples,
                    max_capture_backlog,
                    capture_channels,
                );
                if trimmed > 0 {
                    capture_backlog_drops
                        .fetch_add((trimmed / capture_channels) as u64, Ordering::Relaxed);
                }

                // 1. Drain one frame-aligned quantum of interleaved `f32` from capture.
                let read = pop_frames(
                    &mut capture_consumer,
                    &mut input_interleaved,
                    capture_channels,
                );
                if read < quantum_samples {
                    continue;
                }
                let block_started = Instant::now();

                // 2. Check atomic generation; only load a new Arc<DspGraphConfig> on change,
                //    and retire the previous Arc to the non-RT garbage queue so we never free here.
                let latest_gen = state.dsp_generation.load(Ordering::Acquire);
                if latest_gen != current_gen && garbage.has_capacity() {
                    let next_cfg = state.dsp_config.load_full();
                    graph.apply_config(&next_cfg);
                    recompute_sink_maps(&mut sinks, &next_cfg);
                    let old_cfg = std::mem::replace(&mut current_cfg, next_cfg);
                    if let Err(Garbage::Config(returned)) = garbage.retire(Garbage::Config(old_cfg))
                    {
                        current_cfg = returned;
                    } else {
                        current_gen = latest_gen;
                    }
                }

                // 2b. Mix optional connectivity test tone (L -> R -> Both chime) into DSP input.
                let tone_now = test_tone.process_interleaved(
                    test_tone_trigger.load(Ordering::Acquire),
                    &mut input_interleaved,
                    capture_channels,
                );
                test_tone_active.store(tone_now, Ordering::Relaxed);

                // 3. Execute master DSP graph (deinterleave -> matrix -> crossover -> EQ -> delay -> limiter -> meters).
                graph.process_interleaved(&input_interleaved, capture_channels);
                state.push_visualizer_samples(graph.viz_mix());

                // 4. Fan out to every active physical output sink with per-device PI clock-drift compensation.
                fan_out_sinks(
                    &mut sinks,
                    &mut graph,
                    &current_cfg,
                    &state,
                    &sink_health,
                    sr_f32,
                    &mut resampled_chs,
                    &mut out_interleaved,
                    Some((&mut cal_injector, &cal_shared)),
                );

                let elapsed_us = block_started.elapsed().as_micros() as u64;
                dsp_worst_callback_us.fetch_max(elapsed_us, Ordering::Relaxed);
                let budget_us = if sample_rate > 0 {
                    (block_size as u64 * 1_000_000) / u64::from(sample_rate)
                } else {
                    0
                };
                if budget_us > 0 && elapsed_us > budget_us {
                    dsp_callback_overruns.fetch_add(1, Ordering::Relaxed);
                }
            }

            // Stop all active output streams cleanly on shutdown and retire remaining sinks/commands.
            for sink in &mut sinks {
                let _ = sink.stream.stop();
            }
            while let Some(sink) = sinks.pop() {
                let _ = garbage.retire(Garbage::Sink(sink));
            }
            while let Ok(cmd) = cmd_rx.pop() {
                match cmd {
                    SinkCommand::Add(sink) => {
                        let _ = garbage.retire(Garbage::Sink(sink));
                    }
                    SinkCommand::Remove(id) => {
                        let _ = garbage.retire(Garbage::DeviceId(id));
                    }
                }
            }
            garbage.flush();
            tracing::info!("real-time DSP processing thread exited");
        })
        .context("failed to spawn DSP processing thread")?;

    Ok(handle)
}

fn load_initial_profile(profiles: &ProfileManager) -> EngineProfile {
    if let Ok(mut p) = profiles.load("default") {
        let _ = calibration::reapply_persisted_calibration(&mut p);
        tracing::info!(dir = %profiles.profiles_dir().display(), "loaded default profile");
        p
    } else {
        let def = ProfileManager::default_profile();
        let _ = profiles.save(&def);
        tracing::info!("created default profile");
        def
    }
}

struct CaptureInitResult {
    stream: Option<Box<dyn AudioInputStream>>,
    captured_device_id: Option<String>,
    captured_device_name: String,
    capture_mode: String,
    permission_warning: Option<String>,
    preferred_physical_id: Option<String>,
    #[cfg(windows)]
    default_guard: Option<backend_windows::policy_config::DefaultEndpointGuard>,
    #[cfg(target_os = "linux")]
    default_guard: Option<backend_linux::LinuxDefaultGuard>,
}

#[cfg(windows)]
fn start_capture_and_interception(
    _backend: &PlatformBackend,
    virtual_pattern: &str,
    stream_cfg: &StreamConfig,
    cap_producer: rtrb::Producer<f32>,
    dsp_wakeup: &Arc<Wakeup>,
    devices: &[DeviceInfo],
    auto_intercept_default: bool,
) -> CaptureInitResult {
    use backend_windows::policy_config::DefaultEndpointGuard;
    use backend_windows::virtual_dev::{
        resolve_physical_default, CaptureSourceMode, VirtualEndpointManager,
    };

    let current_default = devices.iter().find(|d| d.is_default);
    let vdev_mgr = VirtualEndpointManager::new(virtual_pattern);

    match vdev_mgr.create_capture_stream(stream_cfg, cap_producer, Some(Arc::clone(dsp_wakeup))) {
        Ok((mut cap, mode)) => {
            let captured_id = cap.device_info().id.clone();
            let captured_name = cap.device_info().name.clone();
            let physical_default = resolve_physical_default(devices, current_default, &captured_id);
            let preferred_physical_id = physical_default.as_ref().map(|d| d.id.clone());

            let mut default_guard = if mode == CaptureSourceMode::VirtualEndpoint {
                let mut guard = DefaultEndpointGuard::new(
                    captured_id.clone(),
                    physical_default.as_ref().map(|d| d.id.clone()),
                    physical_default.as_ref().map(|d| d.name.clone()),
                );
                if auto_intercept_default {
                    if let Err(err) = guard.engage() {
                        tracing::warn!(
                            "could not switch Windows default playback endpoint automatically: {err:#}"
                        );
                    }
                }
                Some(guard)
            } else {
                None
            };

            if let Err(err) = cap.start() {
                tracing::error!("failed to start WASAPI capture stream: {err}");
                if let Some(g) = default_guard.as_mut() {
                    let _ = g.restore();
                }
                CaptureInitResult {
                    stream: None,
                    captured_device_id: None,
                    captured_device_name: "None".to_string(),
                    capture_mode: "unavailable".to_string(),
                    permission_warning: None,
                    preferred_physical_id,
                    default_guard: None,
                }
            } else {
                tracing::info!(
                    ?mode,
                    device = %captured_name,
                    intercepting_default = default_guard.as_ref().is_some_and(DefaultEndpointGuard::is_engaged),
                    "capture stream active"
                );
                CaptureInitResult {
                    stream: Some(Box::new(cap)),
                    captured_device_id: Some(captured_id),
                    captured_device_name: captured_name,
                    capture_mode: mode.as_str().to_string(),
                    permission_warning: None,
                    preferred_physical_id,
                    default_guard,
                }
            }
        }
        Err(err) => {
            tracing::warn!("audio capture unavailable (running IPC-only mode): {err}");
            CaptureInitResult {
                stream: None,
                captured_device_id: None,
                captured_device_name: "None".to_string(),
                capture_mode: "unavailable".to_string(),
                permission_warning: None,
                preferred_physical_id: None,
                default_guard: None,
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn start_capture_and_interception(
    backend: &PlatformBackend,
    _virtual_pattern: &str,
    stream_cfg: &StreamConfig,
    cap_producer: rtrb::Producer<f32>,
    dsp_wakeup: &Arc<Wakeup>,
    devices: &[DeviceInfo],
    auto_intercept_default: bool,
) -> CaptureInitResult {
    let preferred_physical_id = devices
        .iter()
        .find(|d| d.is_default && d.device_type != DeviceType::Virtual)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.device_type != DeviceType::Virtual)
        })
        .map(|d| d.id.clone());

    if backend.is_pipewire() {
        match backend.create_virtual_capture_and_guard(
            stream_cfg,
            cap_producer,
            Some(Arc::clone(dsp_wakeup)),
        ) {
            Ok(Some((virtual_dev, mut capture, mut guard))) => {
                let mut permission_warning = None;
                if auto_intercept_default {
                    if let Err(err) = guard.engage() {
                        let msg = format!(
                            "Could not switch PipeWire default sink automatically ({err:#}); route audio to soundmaster_virtual manually or check PipeWire metadata permissions."
                        );
                        tracing::warn!("{msg}");
                        permission_warning = Some(msg);
                    }
                }
                match capture.start() {
                    Ok(()) => {
                        tracing::info!(
                            device = %virtual_dev.name,
                            intercepting_default = guard.is_engaged(),
                            "PipeWire virtual sink monitor capture stream active"
                        );
                        return CaptureInitResult {
                            stream: Some(capture),
                            captured_device_id: Some(virtual_dev.id),
                            captured_device_name: virtual_dev.name,
                            capture_mode: "virtual-intercept".to_string(),
                            permission_warning,
                            preferred_physical_id,
                            default_guard: Some(guard),
                        };
                    }
                    Err(err) => {
                        let diag = backend_linux::diagnose_device_access_error(
                            "starting PipeWire virtual monitor capture",
                            &virtual_dev.name,
                            &format!("{err:#}"),
                        );
                        tracing::error!("{diag}");
                        let _ = guard.restore();
                        return CaptureInitResult {
                            stream: None,
                            captured_device_id: None,
                            captured_device_name: "None".to_string(),
                            capture_mode: "unavailable".to_string(),
                            permission_warning: Some(diag),
                            preferred_physical_id,
                            default_guard: None,
                        };
                    }
                }
            }
            Ok(None) => unreachable!("is_pipewire() checked above"),
            Err(err) => {
                let diag = backend_linux::diagnose_device_access_error(
                    "creating PipeWire virtual sink",
                    "soundmaster_virtual",
                    &format!("{err:#}"),
                );
                tracing::error!("{diag}");
                return CaptureInitResult {
                    stream: None,
                    captured_device_id: None,
                    captured_device_name: "None".to_string(),
                    capture_mode: "unavailable".to_string(),
                    permission_warning: Some(diag),
                    preferred_physical_id,
                    default_guard: None,
                };
            }
        }
    }

    // ALSA fallback capture path: exclude physical output devices to prevent feedback loops.
    let inputs = match backend.enumerate_inputs() {
        Ok(inputs) => inputs,
        Err(err) => {
            tracing::warn!("could not enumerate Linux capture devices: {err:#}");
            Vec::new()
        }
    };
    let output_ids: std::collections::HashSet<&str> =
        devices.iter().map(|d| d.id.as_str()).collect();
    let eligible_inputs: Vec<&DeviceInfo> = inputs
        .iter()
        .filter(|d| !output_ids.contains(d.id.as_str()))
        .collect();
    let selected = eligible_inputs
        .iter()
        .copied()
        .find(|d| d.is_default)
        .or_else(|| eligible_inputs.first().copied());
    let Some(device) = selected else {
        tracing::warn!(
            "no Linux capture device available; routing will run without an input stream"
        );
        return CaptureInitResult {
            stream: None,
            captured_device_id: None,
            captured_device_name: "None".to_string(),
            capture_mode: "unavailable".to_string(),
            permission_warning: None,
            preferred_physical_id,
            default_guard: None,
        };
    };
    match backend.create_capture_stream_with_wakeup(
        device,
        stream_cfg,
        cap_producer,
        Some(Arc::clone(dsp_wakeup)),
    ) {
        Ok(mut capture) => match capture.start() {
            Ok(()) => CaptureInitResult {
                stream: Some(capture),
                captured_device_id: Some(device.id.clone()),
                captured_device_name: device.name.clone(),
                capture_mode: "alsa-input".to_string(),
                permission_warning: None,
                preferred_physical_id,
                default_guard: None,
            },
            Err(err) => {
                let diag = backend_linux::diagnose_device_access_error(
                    "starting Linux capture stream",
                    &device.name,
                    &format!("{err:#}"),
                );
                tracing::warn!("{diag}");
                CaptureInitResult {
                    stream: None,
                    captured_device_id: None,
                    captured_device_name: "None".to_string(),
                    capture_mode: "unavailable".to_string(),
                    permission_warning: Some(diag),
                    preferred_physical_id,
                    default_guard: None,
                }
            }
        },
        Err(err) => {
            let diag = backend_linux::diagnose_device_access_error(
                "creating Linux capture stream",
                &device.name,
                &format!("{err:#}"),
            );
            tracing::warn!("{diag}");
            CaptureInitResult {
                stream: None,
                captured_device_id: None,
                captured_device_name: "None".to_string(),
                capture_mode: "unavailable".to_string(),
                permission_warning: Some(diag),
                preferred_physical_id,
                default_guard: None,
            }
        }
    }
}

fn maybe_apply_first_run_routing(
    state: &SharedEngineState,
    devices: &[DeviceInfo],
    captured_device_id: Option<&str>,
    preferred_physical_id: Option<&str>,
) {
    let mut profile_snapshot = (**state.profile.load()).clone();
    if let Some(dev_name) = apply_first_run_routing(
        &mut profile_snapshot,
        devices,
        captured_device_id,
        preferred_physical_id,
    ) {
        tracing::info!(
            device = %dev_name,
            "applied first-run stereo routing (not saved to disk)"
        );
        state.publish_profile(profile_snapshot);
    }
}

#[cfg(windows)]
fn register_hotplug_monitor(
    backend: &PlatformBackend,
    devices_cache: &Arc<Mutex<Vec<DeviceInfo>>>,
    input_devices_cache: &Arc<Mutex<Vec<DeviceInfo>>>,
    session: &Arc<SharedSessionHandle>,
    restart_tx: &tokio::sync::mpsc::UnboundedSender<SessionRestartRequest>,
    device_generation: &Arc<AtomicU64>,
) -> Option<backend_windows::enumerator::HotPlugMonitor> {
    let listener = Arc::new(DaemonDeviceListener {
        backend: backend.clone(),
        devices_cache: Arc::clone(devices_cache),
        input_devices_cache: Arc::clone(input_devices_cache),
        session: Arc::clone(session),
        restart_tx: restart_tx.clone(),
        device_generation: Arc::clone(device_generation),
    });
    match backend_windows::enumerator::HotPlugMonitor::register(listener) {
        Ok(mon) => Some(mon),
        Err(err) => {
            tracing::warn!("hot-plug notification monitor unavailable: {err}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn register_hotplug_monitor(
    backend: &PlatformBackend,
    devices_cache: &Arc<Mutex<Vec<DeviceInfo>>>,
    input_devices_cache: &Arc<Mutex<Vec<DeviceInfo>>>,
    session: &Arc<SharedSessionHandle>,
    restart_tx: &tokio::sync::mpsc::UnboundedSender<SessionRestartRequest>,
    device_generation: &Arc<AtomicU64>,
) {
    let listener = Arc::new(DaemonDeviceListener {
        backend: backend.clone(),
        devices_cache: Arc::clone(devices_cache),
        input_devices_cache: Arc::clone(input_devices_cache),
        session: Arc::clone(session),
        restart_tx: restart_tx.clone(),
        device_generation: Arc::clone(device_generation),
    });
    backend.register_hotplug_listener(listener);
}

/// Run an automatic startup connectivity check confirming both capture and render
/// pipelines are actively moving frames without WASAPI errors.
/// Returns `true` when the full `capture -> DSP -> render` signal path is verified live.
async fn run_startup_connectivity_check(runtime: Arc<EngineRuntime>, play_tone: bool) -> bool {
    if play_tone {
        tracing::info!("--test-tone requested: playing initial L -> R -> Both connectivity chime");
        runtime.trigger_connectivity_test();
    }
    tokio::time::sleep(Duration::from_millis(if play_tone { 1600 } else { 750 })).await;
    let st = runtime.snapshot_status();

    let passed = st.capture_frames > 0
        && st.active_sinks > 0
        && st.render_frames > 0
        && st.last_error.is_none();

    if passed {
        tracing::info!(
            capture_device = %st.capture_device_name,
            mode = %st.capture_mode,
            intercepting_default = st.intercepting_default,
            capture_frames = st.capture_frames,
            non_silent_frames = st.non_silent_frames,
            active_sinks = st.active_sinks,
            render_frames = st.render_frames,
            "CONNECTIVITY SELF-TEST PASSED: capture -> DSP -> render pipeline is live"
        );
    } else {
        tracing::warn!(
            capture_device = %st.capture_device_name,
            mode = %st.capture_mode,
            intercepting_default = st.intercepting_default,
            capture_frames = st.capture_frames,
            active_sinks = st.active_sinks,
            render_frames = st.render_frames,
            last_error = ?st.last_error,
            "CONNECTIVITY SELF-TEST INCOMPLETE: verify virtual audio device and physical output assignment"
        );
    }
    passed
}

/// Run a timed latency/XRUN soak test against the live audio pipeline and print a
/// structured JSON telemetry report to stdout for repeatable hardware validation.
async fn run_soak_test(runtime: Arc<EngineRuntime>, duration_secs: u64, play_tone: bool) -> bool {
    tracing::info!(
        duration_secs,
        play_tone,
        "starting SoundMaster latency/XRUN soak test"
    );
    if play_tone {
        runtime.trigger_connectivity_test();
    }
    let start = Instant::now();
    let target = Duration::from_secs(duration_secs.max(1));
    let mut samples_collected = 0u64;
    while start.elapsed() < target {
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples_collected += 1;
        if play_tone && samples_collected % 10 == 0 {
            runtime.trigger_connectivity_test();
        }
    }
    let st = runtime.snapshot_status();
    let passed = st.last_error.is_none() && st.xruns == 0 && st.callback_overruns == 0;
    let report = serde_json::json!({
        "duration_secs": duration_secs,
        "passed": passed,
        "backend": st.backend_name,
        "capture_mode": st.capture_mode,
        "virtual_sink_status": st.virtual_sink_status,
        "negotiated_sample_rate": st.negotiated_sample_rate,
        "negotiated_quantum": st.negotiated_quantum,
        "callback_period_ms": f64::from(st.negotiated_latency_us) / 1000.0,
        "measured_pipeline_latency_ms": f64::from(st.measured_pipeline_latency_us) / 1000.0,
        "realtime_active": st.realtime_active,
        "realtime_policy": st.realtime_policy,
        "scheduling_warning": st.scheduling_warning,
        "permission_warning": st.permission_warning,
        "active_sinks": st.active_sinks,
        "capture_frames": st.capture_frames,
        "render_frames": st.render_frames,
        "xruns": st.xruns,
        "callback_overruns": st.callback_overruns,
        "capture_ring_drops": st.capture_ring_drops,
        "render_underruns": st.render_underruns,
        "worst_callback_us": st.worst_callback_us,
        "last_error": st.last_error,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
    );
    passed
}

struct AudioPipelineSession {
    sample_rate: u32,
    block_size: usize,
    running: Arc<AtomicBool>,
    dsp_wakeup: Arc<Wakeup>,
    runtime: Arc<EngineRuntime>,
    sink_events: SinkEventSender,
    dsp_thread: Option<JoinHandle<()>>,
    sink_mgr_thread: Option<JoinHandle<()>>,
}

impl AudioPipelineSession {
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn start(
        sample_rate: u32,
        block_size: usize,
        virtual_pattern: &str,
        backend: &PlatformBackend,
        state: &Arc<SharedEngineState>,
        devices_cache: &Arc<Mutex<Vec<DeviceInfo>>>,
        device_generation: &Arc<AtomicU64>,
        cal_shared: &Arc<calibration::CalibrationShared>,
        shared_session: &SharedSessionHandle,
        auto_intercept_default: bool,
        apply_first_run: bool,
    ) -> Result<Self> {
        let devices = backend.enumerate_outputs().unwrap_or_default();
        if let Ok(mut guard) = devices_cache.lock() {
            guard.clone_from(&devices);
        }

        let (event_tx, event_rx) = mpsc::channel::<ManagerEvent>();
        let sink_events = SinkEventSender::new(event_tx);
        let running = Arc::new(AtomicBool::new(true));
        let dsp_wakeup = Arc::new(Wakeup::new());
        let sink_health = Arc::new(SinkHealthCounters::default());
        let scheduling = Arc::new(Mutex::new(SchedulingSnapshot::default()));
        let dsp_callback_overruns = Arc::new(AtomicU64::new(0));
        let dsp_worst_callback_us = Arc::new(AtomicU64::new(0));
        let capture_backlog_drops = Arc::new(AtomicU64::new(0));
        let test_tone_trigger = Arc::new(AtomicU64::new(0));
        let test_tone_active = Arc::new(AtomicBool::new(false));

        #[cfg(windows)]
        let capture_channels: usize =
            backend_windows::virtual_dev::VirtualEndpointManager::new(virtual_pattern)
                .resolve_capture_endpoint()
                .map_or(2, |(dev, _)| {
                    usize::from(backend_windows::virtual_dev::capture_channels_for_device(
                        &dev,
                    ))
                    .clamp(2, core_dsp::matrix::MAX_INPUT_CHANNELS)
                });
        #[cfg(not(windows))]
        let capture_channels: usize = 2;

        let stream_cfg = StreamConfig {
            sample_rate,
            channels: capture_channels as u16,
            buffer_size: block_size as u32,
            exclusive_mode: false,
        };
        let channels = usize::from(stream_cfg.channels.max(1));
        // Keep capture ring compact (~40 ms capacity, trimmed to ~10–20 ms in DSP loop)
        // so input stalls can never build up hundreds of milliseconds of backlog.
        let raw_cap_ring = (sample_rate as usize * channels * 40) / 1000;
        let cap_ring_capacity = frame_floor(raw_cap_ring.saturating_add(channels - 1), channels)
            .max(block_size * channels * 4);
        let (cap_producer, cap_consumer) = rtrb::RingBuffer::<f32>::new(cap_ring_capacity);

        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::<SinkCommand>::new(SINK_COMMAND_QUEUE_CAPACITY);
        let (garbage_tx, garbage_rx) = rtrb::RingBuffer::<Garbage>::new(GARBAGE_QUEUE_CAPACITY);

        let cap_init = start_capture_and_interception(
            backend,
            virtual_pattern,
            &stream_cfg,
            cap_producer,
            &dsp_wakeup,
            &devices,
            auto_intercept_default,
        );
        if apply_first_run {
            maybe_apply_first_run_routing(
                state,
                &devices,
                cap_init.captured_device_id.as_deref(),
                cap_init.preferred_physical_id.as_deref(),
            );
        }

        let captured_device_id = cap_init.captured_device_id.clone();
        let runtime = Arc::new(EngineRuntime {
            backend_name: backend.name().to_string(),
            configured_sample_rate: sample_rate,
            configured_block_size: block_size as u32,
            capture_device_id: cap_init.captured_device_id.unwrap_or_default(),
            capture_device_name: cap_init.captured_device_name,
            capture_mode: cap_init.capture_mode,
            permission_warning: Mutex::new(cap_init.permission_warning),
            capture_stream: Mutex::new(cap_init.stream),
            #[cfg(any(windows, target_os = "linux"))]
            default_guard: Mutex::new(cap_init.default_guard),
            sink_health: Arc::clone(&sink_health),
            scheduling: Arc::clone(&scheduling),
            dsp_callback_overruns: Arc::clone(&dsp_callback_overruns),
            dsp_worst_callback_us: Arc::clone(&dsp_worst_callback_us),
            capture_backlog_drops: Arc::clone(&capture_backlog_drops),
            device_generation: Arc::clone(device_generation),
            test_tone_trigger: Arc::clone(&test_tone_trigger),
            test_tone_active: Arc::clone(&test_tone_active),
            dsp_wakeup: Arc::clone(&dsp_wakeup),
            cal_shared: Arc::clone(cal_shared),
        });

        let dsp_thread = spawn_dsp_thread(
            sample_rate,
            block_size,
            channels,
            cap_consumer,
            cmd_rx,
            Arc::clone(state),
            Arc::clone(&sink_health),
            Arc::clone(&scheduling),
            Arc::clone(&dsp_callback_overruns),
            Arc::clone(&dsp_worst_callback_us),
            Arc::clone(&capture_backlog_drops),
            Arc::clone(&test_tone_trigger),
            Arc::clone(&test_tone_active),
            garbage_tx,
            Arc::clone(cal_shared),
            Arc::clone(&dsp_wakeup),
            Arc::clone(&running),
        )?;

        let sink_mgr = SinkManager::new(
            backend.clone(),
            Arc::clone(state),
            Arc::clone(devices_cache),
            SinkManagerConfig {
                sample_rate,
                block_size,
                captured_device_id,
            },
            cmd_tx,
            garbage_rx,
            event_rx,
        );
        let sink_mgr_thread = sink_mgr.spawn()?;
        shared_session.set_active(Arc::clone(&runtime), sink_events.clone());
        sink_events.send(ManagerEvent::RoutingChanged);

        Ok(Self {
            sample_rate,
            block_size,
            running,
            dsp_wakeup,
            runtime,
            sink_events,
            dsp_thread: Some(dsp_thread),
            sink_mgr_thread: Some(sink_mgr_thread),
        })
    }

    fn stop(mut self, shared_session: &SharedSessionHandle) {
        shared_session.clear();
        self.running.store(false, Ordering::Release);
        self.dsp_wakeup.notify();
        self.runtime.shutdown();
        if let Some(h) = self.dsp_thread.take() {
            let _ = h.join();
        }
        self.sink_events.send(ManagerEvent::Shutdown);
        if let Some(h) = self.sink_mgr_thread.take() {
            let _ = h.join();
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let opts = service::DaemonCliOptions::parse(std::env::args())?;
    match opts.action {
        service::DaemonAction::PrintHelp => {
            println!("{}", service::DaemonCliOptions::usage_text());
            Ok(())
        }
        service::DaemonAction::InstallService => service::install_service(),
        service::DaemonAction::UninstallService => service::uninstall_service(),
        service::DaemonAction::InstallAutostart => service::install_autostart(),
        service::DaemonAction::UninstallAutostart => service::uninstall_autostart(),
        service::DaemonAction::RunService => {
            service::run_as_windows_service(move |shutdown| run_daemon(opts, Some(shutdown), true))
        }
        service::DaemonAction::RunInteractive => run_daemon(opts, None, false),
    }
}

/// Wait for an OS termination signal (`SIGINT`, `SIGTERM`, or `SIGHUP` on Unix; `Ctrl+C` on Windows)
/// so `systemctl --user stop`, desktop logout, or terminal interrupt always runs graceful teardown
/// (restoring `PipeWire`'s default sink and removing the IPC socket).
async fn wait_for_os_shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            () = async {
                match sigterm.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => "SIGTERM",
            () = async {
                match sighup.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => "SIGHUP",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

fn run_daemon(
    opts: service::DaemonCliOptions,
    external_shutdown: Option<Arc<tokio::sync::Notify>>,
    service_mode: bool,
) -> Result<()> {
    let mutex_name = if service_mode {
        r"Global\SoundMasterDaemon_v1"
    } else {
        r"Local\SoundMasterDaemon_v1"
    };
    let Some(_instance_guard) = SingleInstanceGuard::acquire(mutex_name)? else {
        tracing::info!(
            mutex = mutex_name,
            "another instance of SoundMaster daemon is already running; exiting cleanly"
        );
        return Ok(());
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio daemon runtime")?;
    rt.block_on(run_daemon_async(opts, external_shutdown))
}

#[allow(clippy::too_many_lines)]
async fn run_daemon_async(
    opts: service::DaemonCliOptions,
    external_shutdown: Option<Arc<tokio::sync::Notify>>,
) -> Result<()> {
    let auto_intercept_default = !opts.no_intercept;
    let self_test_mode = opts.self_test;
    let startup_test_tone = opts.test_tone;

    tracing::info!(
        auto_intercept_default,
        startup_test_tone,
        self_test_mode,
        service_mode = external_shutdown.is_some(),
        "starting SoundMaster headless audio daemon"
    );

    let profiles = Arc::new(ProfileManager::new(default_profiles_dir())?);
    let initial_profile = load_initial_profile(&profiles);

    let sample_rate = initial_profile.sample_rate;
    let block_size = initial_profile.block_size as usize;
    let virtual_pattern = initial_profile.virtual_input_pattern.clone();

    let state = SharedEngineState::new(initial_profile, MAX_BUSES);
    let backend = PlatformBackend::new();
    let initial_devices = backend.enumerate_outputs().unwrap_or_default();
    let initial_inputs = backend.enumerate_inputs().unwrap_or_default();
    tracing::info!(
        backend = backend.name(),
        output_count = initial_devices.len(),
        input_count = initial_inputs.len(),
        "initialized audio backend"
    );

    let devices_cache = Arc::new(Mutex::new(initial_devices));
    let input_devices_cache = Arc::new(Mutex::new(initial_inputs));
    let device_generation = Arc::new(AtomicU64::new(1));
    let shared_session = SharedSessionHandle::new();
    let cal_shared = Arc::new(calibration::CalibrationShared::default());
    let (restart_tx, mut restart_rx) =
        tokio::sync::mpsc::unbounded_channel::<SessionRestartRequest>();

    #[cfg(windows)]
    let _hotplug_monitor = register_hotplug_monitor(
        &backend,
        &devices_cache,
        &input_devices_cache,
        &shared_session,
        &restart_tx,
        &device_generation,
    );
    #[cfg(target_os = "linux")]
    register_hotplug_monitor(
        &backend,
        &devices_cache,
        &input_devices_cache,
        &shared_session,
        &restart_tx,
        &device_generation,
    );

    let mut session = AudioPipelineSession::start(
        sample_rate,
        block_size,
        &virtual_pattern,
        &backend,
        &state,
        &devices_cache,
        &device_generation,
        &cal_shared,
        &shared_session,
        auto_intercept_default,
        true,
    )?;

    let ipc_handler = Arc::new(DaemonIpcHandler {
        backend: backend.clone(),
        state: Arc::clone(&state),
        profiles: Arc::clone(&profiles),
        devices_cache: Arc::clone(&devices_cache),
        input_devices_cache: Arc::clone(&input_devices_cache),
        session: Arc::clone(&shared_session),
        cal_shared: Arc::clone(&cal_shared),
        restart_tx,
    });
    let mut ipc_server = IpcServer::start(ipc_handler).await?;
    tracing::info!(endpoint = ipc_server.endpoint(), "IPC server listening");

    let shutdown_notify = external_shutdown.unwrap_or_else(|| Arc::new(tokio::sync::Notify::new()));

    let self_test_passed = if let Some(soak_secs) = opts.soak_test_secs {
        tokio::time::sleep(Duration::from_millis(250)).await;
        run_soak_test(Arc::clone(&session.runtime), soak_secs, startup_test_tone).await
    } else if self_test_mode {
        // Wait briefly for SinkManager to attach outputs before playing the L -> R chime.
        tokio::time::sleep(Duration::from_millis(250)).await;
        run_startup_connectivity_check(Arc::clone(&session.runtime), true).await
    } else {
        tokio::spawn(run_startup_connectivity_check(
            Arc::clone(&session.runtime),
            startup_test_tone,
        ));
        tracing::info!("SoundMaster daemon running — waiting for shutdown signal");
        loop {
            tokio::select! {
                sig = wait_for_os_shutdown_signal() => {
                    tracing::info!(signal = sig, "OS shutdown signal received; stopping cleanly");
                    break;
                }
                () = shutdown_notify.notified() => {
                    tracing::info!("service control shutdown signal received");
                    break;
                }
                Some(req) = restart_rx.recv() => {
                    let mut target = req;
                    while let Ok(newer) = restart_rx.try_recv() {
                        target = newer;
                    }
                    match target {
                        SessionRestartRequest::Reconfigure {
                            sample_rate: new_sr,
                            block_size: new_bs_u32,
                        } => {
                            let new_bs = new_bs_u32 as usize;
                            if new_sr != session.sample_rate || new_bs != session.block_size {
                                tracing::info!(
                                    sample_rate = new_sr,
                                    block_size = new_bs,
                                    "reconfiguring live audio stream parameters"
                                );
                                session.stop(&shared_session);
                                let vpat = state.profile.load().virtual_input_pattern.clone();
                                session = AudioPipelineSession::start(
                                    new_sr,
                                    new_bs,
                                    &vpat,
                                    &backend,
                                    &state,
                                    &devices_cache,
                                    &device_generation,
                                    &cal_shared,
                                    &shared_session,
                                    auto_intercept_default,
                                    false,
                                )?;
                            }
                        }
                        SessionRestartRequest::RecoverCapture { reason } => {
                            tracing::warn!(
                                reason = %reason,
                                "recovering audio capture pipeline after stream failure"
                            );
                            tokio::time::sleep(Duration::from_millis(750)).await;
                            while restart_rx.try_recv().is_ok() {}
                            let cur_sr = session.sample_rate;
                            let cur_bs = session.block_size;
                            session.stop(&shared_session);
                            let vpat = state.profile.load().virtual_input_pattern.clone();
                            session = AudioPipelineSession::start(
                                cur_sr,
                                cur_bs,
                                &vpat,
                                &backend,
                                &state,
                                &devices_cache,
                                &device_generation,
                                &cal_shared,
                                &shared_session,
                                auto_intercept_default,
                                false,
                            )?;
                        }
                    }
                }
            }
        }
        true
    };

    ipc_server.stop().await;
    session.stop(&shared_session);

    tracing::info!("SoundMaster daemon stopped cleanly");
    if !self_test_passed {
        anyhow::bail!("connectivity self-test failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sinks::GARBAGE_OVERFLOW_SLOTS;
    use engine_core::profile::EngineProfile;

    #[test]
    fn garbage_retirer_overflows_and_flushes_without_dropping_on_audio_thread() {
        let (tx, mut rx) = rtrb::RingBuffer::<Garbage>::new(4);
        let mut retirer = GarbageRetirer::new(tx);

        // Keep weak refs so we can prove nothing is deallocated while retired on the audio thread.
        let mut weaks = Vec::new();
        for gen_id in 1..=(4 + GARBAGE_OVERFLOW_SLOTS as u64) {
            let mut cfg = DspGraphConfig::stereo_passthrough();
            cfg.generation = gen_id;
            let arc = Arc::new(cfg);
            weaks.push(Arc::downgrade(&arc));
            assert!(retirer.has_capacity());
            assert!(retirer.retire(Garbage::Config(arc)).is_ok());
        }

        // Queue (4) + overflow (8) are all full; EVERY Arc must still be alive (none dropped yet).
        assert!(!retirer.has_capacity());
        assert!(weaks.iter().all(|w| w.upgrade().is_some()));

        // Drain the ring buffer on the "control thread" and flush overflow from the "DSP thread".
        let mut reaped = 0usize;
        while reaped < weaks.len() {
            while let Ok(item) = rx.pop() {
                drop(item);
                reaped += 1;
            }
            retirer.flush();
        }

        assert_eq!(reaped, 4 + GARBAGE_OVERFLOW_SLOTS);
        assert!(weaks.iter().all(|w| w.upgrade().is_none()));
        assert!(retirer.has_capacity());
    }

    #[test]
    fn shared_state_generation_advances_after_dsp_config_store() {
        let state = SharedEngineState::new(EngineProfile::default_profile(), MAX_BUSES);
        assert_eq!(state.dsp_generation.load(Ordering::Acquire), 1);

        let initial = state.dsp_config.load_full();
        assert_eq!(initial.generation, 1);

        state.update_profile(|p| {
            p.buses[0].gain_db = -3.0;
        });

        let next_gen = state.dsp_generation.load(Ordering::Acquire);
        assert_eq!(next_gen, 2);
        let next_cfg = state.dsp_config.load_full();
        assert_eq!(next_cfg.generation, 2);
        assert!((next_cfg.buses[0].gain_db - (-3.0)).abs() < 1e-6);
    }

    #[test]
    fn apply_first_run_routing_prefers_default_skips_virtual_and_captured() {
        let devices = vec![
            DeviceInfo {
                id: "virt".to_string(),
                name: "Virtual".to_string(),
                sample_rate: 48_000,
                channels: 2,
                is_default: true,
                device_type: DeviceType::Virtual,
            },
            DeviceInfo {
                id: "cap".to_string(),
                name: "Captured".to_string(),
                sample_rate: 48_000,
                channels: 2,
                is_default: true,
                device_type: DeviceType::Speakers,
            },
            DeviceInfo {
                id: "usb-non-default".to_string(),
                name: "USB Non-Default".to_string(),
                sample_rate: 48_000,
                channels: 2,
                is_default: false,
                device_type: DeviceType::UsbDac,
            },
            DeviceInfo {
                id: "dac-default".to_string(),
                name: "DAC Default".to_string(),
                sample_rate: 48_000,
                channels: 6,
                is_default: true,
                device_type: DeviceType::UsbDac,
            },
        ];

        let mut profile = EngineProfile::default_profile();
        let assigned = apply_first_run_routing(&mut profile, &devices, Some("cap"), None);
        assert_eq!(assigned.as_deref(), Some("DAC Default"));
        assert_eq!(profile.buses[0].device_id, "dac-default");
        assert_eq!(profile.buses[0].device_channel, 0);
        assert_eq!(profile.buses[1].device_id, "dac-default");
        assert_eq!(profile.buses[1].device_channel, 1);
        assert_eq!(profile.buses[2].device_id, "");

        // Explicit preferred physical device overrides default order.
        let mut p_pref = EngineProfile::default_profile();
        let assigned_pref =
            apply_first_run_routing(&mut p_pref, &devices, Some("cap"), Some("usb-non-default"));
        assert_eq!(assigned_pref.as_deref(), Some("USB Non-Default"));
        assert_eq!(p_pref.buses[0].device_id, "usb-non-default");

        // Calling again when a bus already has a device_id is a no-op.
        profile.buses[0].device_id = "custom".to_string();
        profile.buses[1].device_id.clear();
        assert!(apply_first_run_routing(&mut profile, &devices, Some("cap"), None).is_none());
        assert_eq!(profile.buses[0].device_id, "custom");
        assert_eq!(profile.buses[1].device_id, "");
    }

    #[test]
    fn connectivity_test_tone_plays_left_then_right_then_both_and_stops() {
        let sr = 48_000.0;
        let mut gen = ConnectivityTestTone::new(sr);
        let mut buf = vec![0.0_f32; 480 * 2];

        // Idle until triggered
        assert!(!gen.process_interleaved(0, &mut buf, 2));
        assert!(buf.iter().all(|&x| x == 0.0));

        // Trigger = 1 -> Segment 1 (Left only)
        buf.fill(0.0);
        assert!(gen.process_interleaved(1, &mut buf, 2));
        let l_peak: f32 = buf.iter().step_by(2).map(|x| x.abs()).fold(0.0, f32::max);
        let r_peak: f32 = buf
            .iter()
            .skip(1)
            .step_by(2)
            .map(|x| x.abs())
            .fold(0.0, f32::max);
        assert!(l_peak > 0.05, "expected Left tone, got l_peak={l_peak}");
        assert_eq!(r_peak, 0.0, "Right should be silent during Left segment");

        // Advance into Segment 2 (Right only, around 0.55s = 55 blocks)
        for _ in 0..55 {
            buf.fill(0.0);
            let _ = gen.process_interleaved(1, &mut buf, 2);
        }
        let l_peak2: f32 = buf.iter().step_by(2).map(|x| x.abs()).fold(0.0, f32::max);
        let r_peak2: f32 = buf
            .iter()
            .skip(1)
            .step_by(2)
            .map(|x| x.abs())
            .fold(0.0, f32::max);
        assert_eq!(l_peak2, 0.0, "Left should be silent during Right segment");
        assert!(r_peak2 > 0.05, "expected Right tone, got r_peak={r_peak2}");

        // Advance past full duration (~1.5s = 150 blocks) -> returns false and silent
        for _ in 0..120 {
            buf.fill(0.0);
            let _ = gen.process_interleaved(1, &mut buf, 2);
        }
        buf.fill(0.0);
        assert!(!gen.process_interleaved(1, &mut buf, 2));
        assert!(buf.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn connectivity_test_tone_multichannel_preserves_frame_layout() {
        for ch in [2usize, 6, 8] {
            let mut gen = ConnectivityTestTone::new(48_000.0);
            let frames = 480usize;
            let mut buf = vec![0.0_f32; frames * ch];
            for f in 0..frames {
                for c in 2..ch {
                    buf[f * ch + c] = 0.25;
                }
            }
            assert!(gen.process_interleaved(1, &mut buf, ch));
            let l_peak = (0..frames)
                .map(|f| buf[f * ch].abs())
                .fold(0.0_f32, f32::max);
            assert!(l_peak > 0.05, "expected chime on ch 0 for {ch}ch");
            for f in 0..frames {
                for c in 2..ch {
                    assert!((buf[f * ch + c] - 0.25).abs() < 1e-6);
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_sigterm_and_sighup_handlers_register_cleanly() {
        use tokio::signal::unix::{signal, SignalKind};
        let _sigterm = signal(SignalKind::terminate()).expect("register SIGTERM handler");
        let _sighup = signal(SignalKind::hangup()).expect("register SIGHUP handler");
    }
}
