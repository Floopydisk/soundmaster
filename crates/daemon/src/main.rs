//! SoundMaster Daemon: Headless real-time audio router, DSP engine, clock-drift
//! synchronizer, and local IPC server.
//!
//! Runs continuously in the background even when `soundmaster-ui` is closed or
//! minimized to the system tray.

mod sinks;

use anyhow::{Context, Result};
use core_dsp::graph::{DspGraph, DspGraphConfig};
use core_dsp::matrix::InputChannel;
use engine_core::ipc::{IpcHandler, IpcServer};
use engine_core::profile::{EngineProfile, ProfileManager};
use engine_core::rt::{frame_floor, pop_frames, Wakeup};
use engine_core::traits::{
    AudioBackend, AudioInputStream, DeviceChangeListener, DeviceEnumerator, DeviceInfo,
    DeviceType, IpcCommand, IpcResponse, StreamConfig,
};
use engine_core::SharedEngineState;
use sinks::{
    drain_sink_commands, fan_out_sinks, recompute_sink_maps, ActiveOutputSink, Garbage,
    GarbageRetirer, ManagerEvent, SinkCommand, SinkEventSender, SinkManager, SinkManagerConfig,
    GARBAGE_QUEUE_CAPACITY, MAX_DEVICE_CHANNELS, MAX_SINKS, SINK_COMMAND_QUEUE_CAPACITY,
};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing_subscriber::EnvFilter;

/// Maximum pre-allocated output bus slots in the real-time DSP graph.
const MAX_BUSES: usize = 16;

/// Platform backend type alias.
#[cfg(windows)]
type PlatformBackend = backend_windows::WindowsBackend;

#[cfg(not(windows))]
type PlatformBackend = backend_linux::LinuxBackend;

/// Hot-plug listener logging device topology changes and refreshing cached endpoints.
struct DaemonDeviceListener {
    backend: PlatformBackend,
    devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    sink_events: SinkEventSender,
}

impl DaemonDeviceListener {
    fn refresh(&self) {
        if let Ok(list) = self.backend.enumerate_outputs() {
            if let Ok(mut guard) = self.devices_cache.lock() {
                *guard = list;
            }
        }
    }
}

impl DeviceChangeListener for DaemonDeviceListener {
    fn on_device_added(&self, device: &DeviceInfo) {
        tracing::info!(id = %device.id, name = %device.name, "audio device connected");
        self.refresh();
        self.sink_events.send(ManagerEvent::DevicesChanged);
    }

    fn on_device_removed(&self, device_id: &str) {
        tracing::warn!(id = %device_id, "audio device disconnected");
        self.refresh();
        self.sink_events.send(ManagerEvent::DevicesChanged);
    }

    fn on_default_changed(&self, device: &DeviceInfo) {
        tracing::info!(id = %device.id, name = %device.name, "OS default audio device changed");
        self.refresh();
        self.sink_events.send(ManagerEvent::DevicesChanged);
    }
}

/// IPC command handler bridging UI requests to the lock-free `SharedEngineState`.
struct DaemonIpcHandler {
    backend: PlatformBackend,
    state: Arc<SharedEngineState>,
    profiles: Arc<ProfileManager>,
    devices_cache: Arc<Mutex<Vec<DeviceInfo>>>,
    sink_events: SinkEventSender,
}

impl IpcHandler for DaemonIpcHandler {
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
                IpcCommand::GetProfile => {
                    IpcResponse::Profile((**self.state.profile.load()).clone())
                }
                IpcCommand::SetProfile(profile) => {
                    self.state.publish_profile(profile);
                    self.sink_events.send(ManagerEvent::RoutingChanged);
                    IpcResponse::Ok
                }
                IpcCommand::SetBusConfig { bus_index, config } => {
                    self.state.update_profile(|p| {
                        if let Some(bus) = p.buses.get_mut(bus_index) {
                            *bus = config;
                        }
                    });
                    self.sink_events.send(ManagerEvent::RoutingChanged);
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
                            bus.delay_ms = delay_ms.clamp(0.0, 2000.0);
                        }
                    });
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
                IpcCommand::GetTelemetry => IpcResponse::Telemetry(self.state.collect_telemetry()),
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
                        self.state.publish_profile(loaded.clone());
                        self.sink_events.send(ManagerEvent::RoutingChanged);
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
/// (non-`Virtual`, non-captured, preferring `is_default`) when no bus has a `device_id` yet.
fn apply_first_run_routing(
    profile: &mut EngineProfile,
    devices: &[DeviceInfo],
    captured_device_id: Option<&str>,
) -> Option<String> {
    if profile.buses.iter().any(|b| !b.device_id.is_empty()) {
        return None;
    }

    let is_eligible = |d: &&DeviceInfo| {
        d.device_type != DeviceType::Virtual && captured_device_id != Some(d.id.as_str())
    };
    let target = devices
        .iter()
        .find(|d| is_eligible(d) && d.is_default)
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
#[allow(clippy::too_many_arguments)]
fn spawn_dsp_thread(
    sample_rate: u32,
    block_size: usize,
    mut capture_consumer: rtrb::Consumer<f32>,
    mut cmd_rx: rtrb::Consumer<SinkCommand>,
    state: Arc<SharedEngineState>,
    garbage_tx: rtrb::Producer<Garbage>,
    wakeup: Arc<Wakeup>,
    running: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    let handle = thread::Builder::new()
        .name("soundmaster-dsp".to_string())
        .spawn(move || {
            #[cfg(windows)]
            let _mmcss = backend_windows::mmcss::boost_thread_priority().ok();

            wakeup.register_current();

            let sr_f32 = sample_rate as f32;
            let mut graph = DspGraph::new(sr_f32, block_size, MAX_BUSES);
            let mut garbage = GarbageRetirer::new(garbage_tx);
            let mut sinks: Vec<Box<ActiveOutputSink>> = Vec::with_capacity(MAX_SINKS);

            // Capture initial config snapshot before entering the real-time loop.
            let mut current_cfg: Arc<DspGraphConfig> = state.dsp_config.load_full();
            let mut current_gen: u64 = current_cfg.generation;
            graph.apply_config(&current_cfg);

            // Pre-allocated real-time scratch buffers — NEVER reallocated in the loop.
            let quantum_samples = block_size * 2;
            let mut input_interleaved = vec![0.0_f32; quantum_samples];
            let max_resampled_frames = block_size + 32;
            let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
                std::array::from_fn(|_| vec![0.0_f32; max_resampled_frames]);
            let mut out_interleaved = vec![0.0_f32; max_resampled_frames * MAX_DEVICE_CHANNELS];

            tracing::info!(
                sample_rate,
                block_size,
                "real-time DSP processing thread started"
            );

            while running.load(Ordering::Acquire) {
                // 0. Drain pending sink add/remove commands and flush overflowed garbage
                //    before any early `continue` on capture availability.
                garbage.flush();
                drain_sink_commands(&mut cmd_rx, &mut sinks, &current_cfg, &mut garbage);

                if capture_consumer.slots() < quantum_samples {
                    wakeup.wait(Duration::from_millis(20));
                    continue;
                }

                // 1. Drain one frame-aligned quantum of interleaved stereo `f32` from capture.
                let read = pop_frames(&mut capture_consumer, &mut input_interleaved, 2);
                if read < quantum_samples {
                    continue;
                }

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

                // 3. Execute master DSP graph (deinterleave -> matrix -> crossover -> EQ -> delay -> meters).
                graph.process_interleaved(&input_interleaved, 2);

                // 4. Fan out to every active physical output sink with per-device PI clock-drift compensation.
                fan_out_sinks(
                    &mut sinks,
                    &graph,
                    &current_cfg,
                    &state,
                    sr_f32,
                    &mut resampled_chs,
                    &mut out_interleaved,
                );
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
    if let Ok(p) = profiles.load("default") {
        tracing::info!(dir = %profiles.profiles_dir().display(), "loaded default profile");
        p
    } else {
        let def = ProfileManager::default_profile();
        let _ = profiles.save(&def);
        tracing::info!("created default profile");
        def
    }
}

#[cfg(windows)]
fn start_capture_stream(
    virtual_pattern: &str,
    stream_cfg: &StreamConfig,
    cap_producer: rtrb::Producer<f32>,
    dsp_wakeup: &Arc<Wakeup>,
) -> (Option<Box<dyn AudioInputStream>>, Option<String>) {
    let vdev_mgr = backend_windows::virtual_dev::VirtualEndpointManager::new(virtual_pattern);
    match vdev_mgr.create_capture_stream(stream_cfg, cap_producer, Some(Arc::clone(dsp_wakeup))) {
        Ok((mut cap, mode)) => {
            let captured_id = cap.device_info().id.clone();
            if let Err(err) = cap.start() {
                tracing::error!("failed to start WASAPI capture stream: {err}");
                (None, None)
            } else {
                tracing::info!(?mode, device = %cap.device_info().name, "capture stream active");
                (Some(Box::new(cap)), Some(captured_id))
            }
        }
        Err(err) => {
            tracing::warn!("audio capture unavailable (running IPC-only mode): {err}");
            (None, None)
        }
    }
}

#[cfg(not(windows))]
fn start_capture_stream(
    _virtual_pattern: &str,
    _stream_cfg: &StreamConfig,
    _cap_producer: rtrb::Producer<f32>,
    _dsp_wakeup: &Arc<Wakeup>,
) -> (Option<Box<dyn AudioInputStream>>, Option<String>) {
    tracing::warn!(
        "non-Windows host detected: running in IPC-only stub mode (Linux Phase 2 pending)"
    );
    (None, None)
}

fn maybe_apply_first_run_routing(
    state: &SharedEngineState,
    devices: &[DeviceInfo],
    captured_device_id: Option<&str>,
) {
    let mut profile_snapshot = (**state.profile.load()).clone();
    if let Some(dev_name) =
        apply_first_run_routing(&mut profile_snapshot, devices, captured_device_id)
    {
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
    sink_events: &SinkEventSender,
) -> Option<backend_windows::enumerator::HotPlugMonitor> {
    let listener = Arc::new(DaemonDeviceListener {
        backend: backend.clone(),
        devices_cache: Arc::clone(devices_cache),
        sink_events: sink_events.clone(),
    });
    match backend_windows::enumerator::HotPlugMonitor::register(listener) {
        Ok(mon) => Some(mon),
        Err(err) => {
            tracing::warn!("hot-plug notification monitor unavailable: {err}");
            None
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    tracing::info!("starting SoundMaster headless audio daemon");

    let profiles = Arc::new(ProfileManager::new(default_profiles_dir())?);
    let initial_profile = load_initial_profile(&profiles);

    let sample_rate = initial_profile.sample_rate;
    let block_size = initial_profile.block_size as usize;
    let virtual_pattern = initial_profile.virtual_input_pattern.clone();

    let state = SharedEngineState::new(initial_profile, MAX_BUSES);
    let backend = PlatformBackend::new();
    let devices = backend.enumerate_outputs().unwrap_or_default();
    tracing::info!(
        backend = backend.name(),
        output_count = devices.len(),
        "initialized audio backend"
    );

    let devices_cache = Arc::new(Mutex::new(devices.clone()));
    let (event_tx, event_rx) = mpsc::channel::<ManagerEvent>();
    let sink_events = SinkEventSender::new(event_tx);

    #[cfg(windows)]
    let _hotplug_monitor = register_hotplug_monitor(&backend, &devices_cache, &sink_events);

    let ipc_handler = Arc::new(DaemonIpcHandler {
        backend: backend.clone(),
        state: Arc::clone(&state),
        profiles: Arc::clone(&profiles),
        devices_cache: Arc::clone(&devices_cache),
        sink_events: sink_events.clone(),
    });
    let mut ipc_server = IpcServer::start(ipc_handler).await?;
    tracing::info!(endpoint = ipc_server.endpoint(), "IPC server listening");

    let running = Arc::new(AtomicBool::new(true));
    let dsp_wakeup = Arc::new(Wakeup::new());
    let stream_cfg = StreamConfig {
        sample_rate,
        channels: 2,
        buffer_size: block_size as u32,
        exclusive_mode: false,
    };

    let channels = usize::from(stream_cfg.channels.max(1));
    let raw_cap_ring = (sample_rate as usize * channels) / 4; // ~250 ms capture buffer
    let cap_ring_capacity = frame_floor(raw_cap_ring.saturating_add(channels - 1), channels)
        .max(block_size * channels * 4);
    let (cap_producer, cap_consumer) = rtrb::RingBuffer::<f32>::new(cap_ring_capacity);

    let (cmd_tx, cmd_rx) = rtrb::RingBuffer::<SinkCommand>::new(SINK_COMMAND_QUEUE_CAPACITY);
    let (garbage_tx, garbage_rx) = rtrb::RingBuffer::<Garbage>::new(GARBAGE_QUEUE_CAPACITY);

    let (capture_stream, captured_device_id) =
        start_capture_stream(&virtual_pattern, &stream_cfg, cap_producer, &dsp_wakeup);
    maybe_apply_first_run_routing(&state, &devices, captured_device_id.as_deref());

    let dsp_thread = spawn_dsp_thread(
        sample_rate,
        block_size,
        cap_consumer,
        cmd_rx,
        Arc::clone(&state),
        garbage_tx,
        Arc::clone(&dsp_wakeup),
        Arc::clone(&running),
    )?;

    let sink_mgr = SinkManager::new(
        backend,
        Arc::clone(&state),
        Arc::clone(&devices_cache),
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
    sink_events.send(ManagerEvent::RoutingChanged);

    tracing::info!("SoundMaster daemon running — press Ctrl+C to stop");
    tokio::signal::ctrl_c().await?;
    tracing::info!("shutdown signal received");

    running.store(false, Ordering::Release);
    dsp_wakeup.notify();
    ipc_server.stop().await;

    if let Some(mut cap) = capture_stream {
        let _ = cap.stop();
    }
    let _ = dsp_thread.join();
    sink_events.send(ManagerEvent::Shutdown);
    let _ = sink_mgr_thread.join();

    tracing::info!("SoundMaster daemon stopped cleanly");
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
        use engine_core::traits::DeviceType;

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
        let assigned = apply_first_run_routing(&mut profile, &devices, Some("cap"));
        assert_eq!(assigned.as_deref(), Some("DAC Default"));
        assert_eq!(profile.buses[0].device_id, "dac-default");
        assert_eq!(profile.buses[0].device_channel, 0);
        assert_eq!(profile.buses[1].device_id, "dac-default");
        assert_eq!(profile.buses[1].device_channel, 1);
        // Subwoofer bus (SubSum) stays unassigned.
        assert_eq!(profile.buses[2].device_id, "");

        // Calling again when a bus already has a device_id is a no-op.
        profile.buses[0].device_id = "custom".to_string();
        profile.buses[1].device_id.clear();
        assert!(apply_first_run_routing(&mut profile, &devices, Some("cap")).is_none());
        assert_eq!(profile.buses[0].device_id, "custom");
        assert_eq!(profile.buses[1].device_id, "");

        // Falls back to first eligible non-default device when no eligible default exists.
        let non_default_only = vec![
            devices[0].clone(),
            devices[1].clone(),
            devices[2].clone(),
        ];
        let mut p2 = EngineProfile::default_profile();
        let assigned2 = apply_first_run_routing(&mut p2, &non_default_only, Some("cap"));
        assert_eq!(assigned2.as_deref(), Some("USB Non-Default"));
        assert_eq!(p2.buses[0].device_id, "usb-non-default");
        assert_eq!(p2.buses[1].device_id, "usb-non-default");
    }
}
