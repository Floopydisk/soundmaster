//! `SoundMaster` Desktop UI: Lightweight native `Slint` control surface
//! with Windows/desktop system tray integration.
//!
//! Communicates exclusively with `soundmaster-daemon` over local IPC (Named Pipes on
//! Windows, Unix Domain Sockets on Linux). Closing the window minimizes to the system
//! tray (~0% CPU) so background audio routing continues uninterrupted.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use core_dsp::biquad::{BiquadCoeffs, EqBandParams, FilterType};
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::matrix::{InputChannel, RouteConfig};
use engine_core::ipc::IpcClient;
use engine_core::profile::{EngineProfile, OutputBusProfile};
use engine_core::traits::{BusTelemetry, DeviceInfo, EngineStatus, IpcCommand, IpcResponse};
use slint::{
    CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode,
    VecModel, Weak,
};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

slint::include_modules!();

/// Event delivered asynchronously from the IPC worker thread back to the UI thread.
enum WorkerEvent {
    Connected { backend: String, sample_rate: u32 },
    Disconnected(String),
    Devices(Vec<DeviceInfo>),
    Profile(EngineProfile),
    Telemetry(Vec<BusTelemetry>),
    EngineStatus(EngineStatus),
    Profiles(Vec<String>),
    Status(String),
}

/// Request sent from the UI thread to the background IPC worker thread.
enum WorkerRequest {
    Reconnect,
    Command(IpcCommand),
}

/// Spawn a lightweight background worker thread that owns the async `IpcClient`
/// so the `egui` render loop never blocks on I/O.
#[allow(clippy::too_many_lines)]
fn spawn_ipc_worker(
    window_visible: Arc<AtomicBool>,
) -> (Sender<WorkerRequest>, Receiver<WorkerEvent>) {
    let (req_tx, req_rx) = mpsc::channel::<WorkerRequest>();
    let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();

    thread::Builder::new()
        .name("ui-ipc-worker".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio current-thread runtime");

            rt.block_on(async move {
                async fn try_connect(evt_tx: &Sender<WorkerEvent>) -> Option<IpcClient> {
                    match IpcClient::connect().await {
                        Ok(mut c) => {
                            if let Ok(IpcResponse::Pong {
                                backend,
                                sample_rate,
                            }) = c.send_command(IpcCommand::Ping).await
                            {
                                let _ = evt_tx.send(WorkerEvent::Connected {
                                    backend,
                                    sample_rate,
                                });
                            }
                            if let Ok(IpcResponse::Devices(devs)) =
                                c.send_command(IpcCommand::GetDevices).await
                            {
                                let _ = evt_tx.send(WorkerEvent::Devices(devs));
                            }
                            if let Ok(IpcResponse::Profile(prof)) =
                                c.send_command(IpcCommand::GetProfile).await
                            {
                                let _ = evt_tx.send(WorkerEvent::Profile(prof));
                            }
                            if let Ok(IpcResponse::Profiles(list)) =
                                c.send_command(IpcCommand::ListProfiles).await
                            {
                                let _ = evt_tx.send(WorkerEvent::Profiles(list));
                            }
                            if let Ok(IpcResponse::Status(st)) =
                                c.send_command(IpcCommand::GetStatus).await
                            {
                                let _ = evt_tx.send(WorkerEvent::EngineStatus(st));
                            }
                            Some(c)
                        }
                        Err(err) => {
                            let _ = evt_tx.send(WorkerEvent::Disconnected(err.to_string()));
                            None
                        }
                    }
                }

                let mut client = try_connect(&evt_tx).await;
                let mut last_telemetry = Instant::now();
                let mut last_status = Instant::now();

                loop {
                    // Drain all queued UI commands promptly.
                    while let Ok(req) = req_rx.try_recv() {
                        match req {
                            WorkerRequest::Reconnect => {
                                if let Some(mut c) = client.take() {
                                    c.disconnect().await;
                                }
                                client = try_connect(&evt_tx).await;
                            }
                            WorkerRequest::Command(cmd) => {
                                if let Some(c) = client.as_mut() {
                                    match c.send_command(cmd).await {
                                        Ok(IpcResponse::Devices(devs)) => {
                                            let _ = evt_tx.send(WorkerEvent::Devices(devs));
                                        }
                                        Ok(IpcResponse::Profile(prof)) => {
                                            let _ = evt_tx.send(WorkerEvent::Profile(prof));
                                        }
                                        Ok(IpcResponse::Telemetry(tel)) => {
                                            let _ = evt_tx.send(WorkerEvent::Telemetry(tel));
                                        }
                                        Ok(IpcResponse::Status(st)) => {
                                            let _ = evt_tx.send(WorkerEvent::EngineStatus(st));
                                        }
                                        Ok(IpcResponse::Profiles(list)) => {
                                            let _ = evt_tx.send(WorkerEvent::Profiles(list));
                                        }
                                        Ok(IpcResponse::Error(msg)) => {
                                            let _ = evt_tx.send(WorkerEvent::Status(msg));
                                        }
                                        Ok(_) => {}
                                        Err(err) => {
                                            client = None;
                                            let _ = evt_tx
                                                .send(WorkerEvent::Disconnected(err.to_string()));
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Poll live metering/clock telemetry at ~20 Hz ONLY when window is visible
                    // so minimized tray mode consumes ~0% CPU.
                    let visible = window_visible.load(Ordering::Relaxed);
                    if visible && last_telemetry.elapsed() >= Duration::from_millis(50) {
                        last_telemetry = Instant::now();
                        if let Some(c) = client.as_mut() {
                            match c.send_command(IpcCommand::GetTelemetry).await {
                                Ok(IpcResponse::Telemetry(tel)) => {
                                    let _ = evt_tx.send(WorkerEvent::Telemetry(tel));
                                }
                                Err(err) => {
                                    client = None;
                                    let _ = evt_tx.send(WorkerEvent::Disconnected(err.to_string()));
                                }
                                _ => {}
                            }
                        }
                    }

                    // Poll engine connectivity & capture status at ~2 Hz while visible.
                    if visible && last_status.elapsed() >= Duration::from_millis(500) {
                        last_status = Instant::now();
                        if let Some(c) = client.as_mut() {
                            if let Ok(IpcResponse::Status(st)) =
                                c.send_command(IpcCommand::GetStatus).await
                            {
                                let _ = evt_tx.send(WorkerEvent::EngineStatus(st));
                            }
                        }
                    }

                    let sleep_ms = if visible { 15 } else { 250 };
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
            });
        })
        .expect("spawn IPC worker thread");

    (req_tx, evt_rx)
}

fn build_tray_icon() -> Result<Icon> {
    let image = image::load_from_memory(include_bytes!("../../assets/icon.png"))?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}

/// Tray icon handle and menu item IDs.
struct TrayState {
    _tray: TrayIcon,
    show_id: MenuId,
    refresh_id: MenuId,
    quit_id: MenuId,
}

impl TrayState {
    fn try_new() -> Option<Self> {
        let menu = Menu::new();
        let show_item = MenuItem::new("Show SoundMaster", true, None);
        let refresh_item = MenuItem::new("Refresh Audio Devices", true, None);
        let quit_item = MenuItem::new("Quit SoundMaster UI", true, None);
        let show_id = show_item.id().clone();
        let refresh_id = refresh_item.id().clone();
        let quit_id = quit_item.id().clone();

        let _ = menu.append(&show_item);
        let _ = menu.append(&refresh_item);
        let _ = menu.append(&quit_item);

        let icon = build_tray_icon().ok()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("SoundMaster — Virtual Audio Router & DSP")
            .with_icon(icon)
            .build()
            .ok()?;

        Some(Self {
            _tray: tray,
            show_id,
            refresh_id,
            quit_id,
        })
    }
}

const INPUT_CHANNELS: [InputChannel; 5] = [
    InputChannel::Left,
    InputChannel::Right,
    InputChannel::MonoSum,
    InputChannel::Difference,
    InputChannel::SubSum,
];

const FILTER_TYPES: [FilterType; 6] = [
    FilterType::PeakingEq,
    FilterType::LowShelf,
    FilterType::HighShelf,
    FilterType::LowPass,
    FilterType::HighPass,
    FilterType::Notch,
];

fn filter_type_to_index(ft: FilterType) -> i32 {
    match ft {
        FilterType::PeakingEq | FilterType::Bypass => 0,
        FilterType::LowShelf => 1,
        FilterType::HighShelf => 2,
        FilterType::LowPass => 3,
        FilterType::HighPass => 4,
        FilterType::Notch => 5,
    }
}

fn index_to_filter_type(idx: i32) -> FilterType {
    FILTER_TYPES
        .get(usize::try_from(idx).unwrap_or(0))
        .copied()
        .unwrap_or(FilterType::PeakingEq)
}

fn crossover_mode_to_int(mode: CrossoverMode) -> i32 {
    match mode {
        CrossoverMode::Bypass => 0,
        CrossoverMode::HighPass => 1,
        CrossoverMode::LowPass => 2,
    }
}

fn int_to_crossover_mode(val: i32) -> CrossoverMode {
    match val {
        1 => CrossoverMode::HighPass,
        2 => CrossoverMode::LowPass,
        _ => CrossoverMode::Bypass,
    }
}

fn crossover_order_to_int(order: CrossoverOrder) -> i32 {
    match order {
        CrossoverOrder::Lr2 => 0,
        CrossoverOrder::Lr4 => 1,
        CrossoverOrder::Lr8 => 2,
    }
}

fn int_to_crossover_order(val: i32) -> CrossoverOrder {
    match val {
        0 => CrossoverOrder::Lr2,
        2 => CrossoverOrder::Lr8,
        _ => CrossoverOrder::Lr4,
    }
}

#[allow(clippy::struct_excessive_bools)]
struct UiState {
    ipc_tx: Sender<WorkerRequest>,
    connected: bool,
    backend_name: String,
    sample_rate: u32,
    status_line: String,
    devices: Vec<DeviceInfo>,
    profile: EngineProfile,
    telemetry: Vec<BusTelemetry>,
    engine_status: EngineStatus,
    saved_profiles: Vec<String>,
    selected_eq_bus: usize,
    selected_eq_band: usize,
    active_view: i32,
    sidebar_collapsed: bool,
    save_name_input: String,
    peak_hold: Vec<(f32, Instant)>,
    chrome_dirty: bool,
    status_dirty: bool,
    routing_dirty: bool,
    eq_dirty: bool,
    bus_model: Rc<VecModel<BusStripData>>,
    eq_model: Rc<VecModel<EqBandData>>,
    route_model: Rc<VecModel<RouteCellData>>,
    label_model: Rc<VecModel<SharedString>>,
    device_model: Rc<VecModel<DeviceEntry>>,
    device_name_model: Rc<VecModel<SharedString>>,
    saved_profile_model: Rc<VecModel<SharedString>>,
}

impl UiState {
    fn new(ipc_tx: Sender<WorkerRequest>, ui: &MainWindow) -> Self {
        let bus_model = Rc::new(VecModel::default());
        let eq_model = Rc::new(VecModel::default());
        let route_model = Rc::new(VecModel::default());
        let label_model = Rc::new(VecModel::default());
        let device_model = Rc::new(VecModel::default());
        let device_name_model = Rc::new(VecModel::default());
        let saved_profile_model = Rc::new(VecModel::default());

        ui.set_bus_strips(ModelRc::from(bus_model.clone()));
        ui.set_eq_bands(ModelRc::from(eq_model.clone()));
        ui.set_route_cells(ModelRc::from(route_model.clone()));
        ui.set_bus_labels(ModelRc::from(label_model.clone()));
        ui.set_devices(ModelRc::from(device_model.clone()));
        ui.set_device_names(ModelRc::from(device_name_model.clone()));
        ui.set_saved_profiles(ModelRc::from(saved_profile_model.clone()));

        Self {
            ipc_tx,
            connected: false,
            backend_name: "standalone-preview".to_string(),
            sample_rate: 48_000,
            status_line: "Connecting to soundmaster-daemon...".to_string(),
            devices: Vec::new(),
            profile: EngineProfile::default_profile(),
            telemetry: Vec::new(),
            engine_status: EngineStatus::default(),
            saved_profiles: vec!["default".to_string()],
            selected_eq_bus: 0,
            selected_eq_band: 0,
            active_view: 0,
            sidebar_collapsed: false,
            save_name_input: "default".to_string(),
            peak_hold: Vec::new(),
            chrome_dirty: true,
            status_dirty: true,
            routing_dirty: true,
            eq_dirty: true,
            bus_model,
            eq_model,
            route_model,
            label_model,
            device_model,
            device_name_model,
            saved_profile_model,
        }
    }

    fn send_cmd(&self, cmd: IpcCommand) {
        let _ = self.ipc_tx.send(WorkerRequest::Command(cmd));
    }

    fn telemetry_for(&self, bus_index: usize) -> BusTelemetry {
        self.telemetry
            .iter()
            .find(|t| t.bus_index == bus_index)
            .cloned()
            .unwrap_or(BusTelemetry {
                bus_index,
                peak_db: -120.0,
                rms_db: -120.0,
                drift_ppm: 0.0,
                buffer_fill_pct: 50.0,
                delay_samples: self.profile.buses.get(bus_index).map_or(0, |b| {
                    ((b.delay_ms * 0.001) * self.sample_rate as f32).round() as u32
                }),
                underruns: 0,
            })
    }

    fn apply_event(&mut self, evt: WorkerEvent) {
        match evt {
            WorkerEvent::Connected {
                backend,
                sample_rate,
            } => {
                self.connected = true;
                self.backend_name = backend;
                self.sample_rate = sample_rate;
                self.status_line = "Connected to SoundMaster daemon".to_string();
                self.chrome_dirty = true;
                self.status_dirty = true;
                self.eq_dirty = true;
            }
            WorkerEvent::Disconnected(reason) => {
                self.connected = false;
                self.status_line = format!("Daemon offline (Preview mode): {reason}");
                self.chrome_dirty = true;
                self.status_dirty = true;
            }
            WorkerEvent::Devices(devs) => {
                self.devices = devs;
                self.chrome_dirty = true;
            }
            WorkerEvent::Profile(prof) => {
                self.save_name_input.clone_from(&prof.name);
                self.sample_rate = prof.sample_rate;
                self.profile = prof;
                if !self.profile.buses.is_empty()
                    && self.selected_eq_bus >= self.profile.buses.len()
                {
                    self.selected_eq_bus = 0;
                    self.selected_eq_band = 0;
                }
                self.chrome_dirty = true;
                self.routing_dirty = true;
                self.eq_dirty = true;
            }
            WorkerEvent::Telemetry(tel) => {
                self.telemetry = tel;
            }
            WorkerEvent::EngineStatus(st) => {
                self.engine_status = st;
                self.status_dirty = true;
            }
            WorkerEvent::Profiles(list) => {
                self.saved_profiles = list;
                self.chrome_dirty = true;
            }
            WorkerEvent::Status(msg) => {
                self.status_line = msg;
                self.chrome_dirty = true;
            }
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut UiState) -> R) -> Option<R> {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        borrow.as_mut().map(f)
    })
}

fn sync_vec_model<T: Clone + 'static>(model: &VecModel<T>, items: Vec<T>) {
    if model.row_count() == items.len() {
        for (idx, item) in items.into_iter().enumerate() {
            model.set_row_data(idx, item);
        }
    } else {
        model.set_vec(items);
    }
}

fn eq_curve_path(bands: &[EqBandParams], sample_rate: f32) -> SharedString {
    let coeffs: Vec<BiquadCoeffs> = bands.iter().map(|b| b.to_coeffs(sample_rate)).collect();
    let num_pts = 240usize;
    let log_min = 20.0_f64.log10();
    let log_max = 20_000.0_f64.log10();

    let mut path = String::with_capacity(num_pts * 18);
    for i in 0..num_pts {
        let t = i as f64 / (num_pts - 1) as f64;
        let log_f = log_min + t * (log_max - log_min);
        let f = 10.0_f64.powf(log_f) as f32;
        let mut total_db = 0.0_f32;
        for c in &coeffs {
            total_db += c.magnitude_db(f, sample_rate);
        }
        let x = t * 1000.0;
        let y = 500.0 - (f64::from(total_db.clamp(-24.0, 24.0)) / 24.0) * 500.0;
        if i == 0 {
            let _ = write!(path, "M {x:.2} {y:.2}");
        } else {
            let _ = write!(path, " L {x:.2} {y:.2}");
        }
    }
    SharedString::from(path)
}

struct ChromeSnapshot {
    connected: bool,
    backend_name: SharedString,
    sample_rate_text: SharedString,
    status_line: SharedString,
    section_title: SharedString,
    active_view: i32,
    sidebar_collapsed: bool,
    save_name_input: SharedString,
    profile_name: SharedString,
    active_profile_index: i32,
    bus_count: i32,
    bus_labels: Vec<SharedString>,
    devices: Vec<DeviceEntry>,
    device_names: Vec<SharedString>,
    saved_profiles: Vec<SharedString>,
    label_model: Rc<VecModel<SharedString>>,
    device_model: Rc<VecModel<DeviceEntry>>,
    device_name_model: Rc<VecModel<SharedString>>,
    saved_profile_model: Rc<VecModel<SharedString>>,
}

struct StatusSnapshot {
    signal_path: i32,
    test_tone_active: bool,
    capture_device_name: SharedString,
    capture_mode: SharedString,
    intercepting_default: bool,
    previous_default_device: SharedString,
    capture_frames: i32,
    non_silent_frames: i32,
    active_sinks: i32,
    render_frames: i32,
    last_error: SharedString,
}

struct EqSnapshot {
    selected_bus: i32,
    selected_band: i32,
    bands: Vec<EqBandData>,
    curve: SharedString,
    eq_model: Rc<VecModel<EqBandData>>,
}

fn to_i32(v: usize) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

fn extract_chrome(st: &mut UiState) -> Option<ChromeSnapshot> {
    if !st.chrome_dirty {
        return None;
    }
    st.chrome_dirty = false;
    let section_title = match st.active_view {
        1 => "Routing",
        2 => "Outputs",
        3 => "Parametric EQ",
        _ => "Dashboard",
    };
    let active_profile_index = st
        .saved_profiles
        .iter()
        .position(|p| p == &st.profile.name)
        .map_or(-1, to_i32);

    let bus_labels: Vec<SharedString> = st
        .profile
        .buses
        .iter()
        .map(|b| SharedString::from(b.label.as_str()))
        .collect();

    let devices: Vec<DeviceEntry> = st
        .devices
        .iter()
        .map(|d| DeviceEntry {
            id: SharedString::from(d.id.as_str()),
            name: SharedString::from(d.name.as_str()),
            channels: i32::from(d.channels),
            is_default: d.is_default,
        })
        .collect();

    let mut device_names = Vec::with_capacity(st.devices.len() + 1);
    device_names.push(SharedString::from("Unassigned"));
    for d in &st.devices {
        device_names.push(SharedString::from(d.name.as_str()));
    }

    let saved_profiles: Vec<SharedString> = st
        .saved_profiles
        .iter()
        .map(|p| SharedString::from(p.as_str()))
        .collect();

    Some(ChromeSnapshot {
        connected: st.connected,
        backend_name: SharedString::from(st.backend_name.as_str()),
        sample_rate_text: SharedString::from(format!("{} kHz", st.sample_rate / 1000)),
        status_line: SharedString::from(st.status_line.as_str()),
        section_title: SharedString::from(section_title),
        active_view: st.active_view,
        sidebar_collapsed: st.sidebar_collapsed,
        save_name_input: SharedString::from(st.save_name_input.as_str()),
        profile_name: SharedString::from(st.profile.name.as_str()),
        active_profile_index,
        bus_count: to_i32(st.profile.buses.len()),
        bus_labels,
        devices,
        device_names,
        saved_profiles,
        label_model: st.label_model.clone(),
        device_model: st.device_model.clone(),
        device_name_model: st.device_name_model.clone(),
        saved_profile_model: st.saved_profile_model.clone(),
    })
}

fn extract_status(st: &mut UiState) -> Option<StatusSnapshot> {
    if !st.status_dirty {
        return None;
    }
    st.status_dirty = false;
    let es = &st.engine_status;
    let pipeline_live = st.connected
        && es.capture_frames > 0
        && es.active_sinks > 0
        && es.render_frames > 0
        && es.last_error.is_none();
    let signal_path = if pipeline_live {
        2
    } else {
        i32::from(st.connected)
    };
    Some(StatusSnapshot {
        signal_path,
        test_tone_active: es.test_tone_active,
        capture_device_name: SharedString::from(es.capture_device_name.as_str()),
        capture_mode: SharedString::from(es.capture_mode.as_str()),
        intercepting_default: es.intercepting_default,
        previous_default_device: SharedString::from(
            es.previous_default_device_name.as_deref().unwrap_or(""),
        ),
        capture_frames: es.capture_frames.min(i32::MAX as u64) as i32,
        non_silent_frames: es.non_silent_frames.min(i32::MAX as u64) as i32,
        active_sinks: to_i32(es.active_sinks),
        render_frames: es.render_frames.min(i32::MAX as u64) as i32,
        last_error: SharedString::from(es.last_error.as_deref().unwrap_or("")),
    })
}

fn extract_telemetry(st: &mut UiState, now: Instant) -> (Vec<BusStripData>, Rc<VecModel<BusStripData>>) {
    let bus_len = st.profile.buses.len();
    if st.peak_hold.len() != bus_len {
        st.peak_hold.resize(bus_len, (-120.0, now));
    }

    let mut strips = Vec::with_capacity(bus_len);
    for (idx, bus) in st.profile.buses.iter().enumerate() {
        let tel = st.telemetry_for(idx);
        let (prev_hold, prev_time) = st.peak_hold[idx];
        let dt = now.duration_since(prev_time).as_secs_f32();
        let decayed = prev_hold - 24.0 * dt;
        let hold = if tel.peak_db >= decayed {
            tel.peak_db
        } else {
            decayed.max(-120.0)
        };
        st.peak_hold[idx] = (hold, now);

        let selected_dev = st.devices.iter().position(|d| d.id == bus.device_id);
        let device_index = selected_dev.map_or(0, |i| to_i32(i + 1));
        let max_channels = selected_dev
            .map_or(2, |i| st.devices[i].channels)
            .clamp(2, 8);
        let delay_samples = ((bus.delay_ms * 0.001) * st.sample_rate as f32).round() as i32;

        strips.push(BusStripData {
            bus_index: to_i32(bus.bus_index),
            label: SharedString::from(bus.label.as_str()),
            device_id: SharedString::from(bus.device_id.as_str()),
            device_index,
            device_channel: i32::from(bus.device_channel),
            max_channels: i32::from(max_channels),
            gain_db: bus.gain_db,
            mute: bus.mute,
            solo: bus.solo,
            phase_invert: bus.phase_invert,
            delay_ms: bus.delay_ms,
            delay_samples,
            crossover_mode: crossover_mode_to_int(bus.crossover_mode),
            crossover_order: crossover_order_to_int(bus.crossover_order),
            crossover_freq_hz: bus.crossover_freq_hz,
            peak_db: tel.peak_db,
            rms_db: tel.rms_db,
            peak_hold_db: hold,
            drift_ppm: tel.drift_ppm as f32,
            buffer_fill_pct: tel.buffer_fill_pct,
            underruns: tel.underruns as i32,
            route_count: to_i32(bus.routes.len()),
        });
    }
    (strips, st.bus_model.clone())
}

fn extract_routing(st: &mut UiState) -> Option<(Vec<RouteCellData>, Rc<VecModel<RouteCellData>>)> {
    if !st.routing_dirty {
        return None;
    }
    st.routing_dirty = false;
    let mut cells = Vec::with_capacity(INPUT_CHANNELS.len() * 16);
    for (src_idx, &src_ch) in INPUT_CHANNELS.iter().enumerate() {
        for bus_idx in 0..16 {
            let route = st
                .profile
                .buses
                .get(bus_idx)
                .and_then(|b| b.routes.iter().find(|r| r.source == src_ch));
            cells.push(match route {
                Some(r) => RouteCellData {
                    source_index: to_i32(src_idx),
                    bus_index: to_i32(bus_idx),
                    active: true,
                    gain_db: r.gain_db,
                    phase_invert: r.phase_invert,
                },
                None => RouteCellData {
                    source_index: to_i32(src_idx),
                    bus_index: to_i32(bus_idx),
                    active: false,
                    gain_db: 0.0,
                    phase_invert: false,
                },
            });
        }
    }
    Some((cells, st.route_model.clone()))
}

fn extract_eq(st: &mut UiState) -> Option<EqSnapshot> {
    if !st.eq_dirty {
        return None;
    }
    st.eq_dirty = false;
    let bus_idx = st
        .selected_eq_bus
        .min(st.profile.buses.len().saturating_sub(1));
    let bands_slice = st
        .profile
        .buses
        .get(bus_idx)
        .map_or(&[][..], |b| b.eq_bands.as_slice());

    let log_min = 20.0_f32.log10();
    let log_span = 20_000.0_f32.log10() - log_min;
    let bands: Vec<EqBandData> = bands_slice
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let x = ((b.freq_hz.clamp(20.0, 20_000.0).log10() - log_min) / log_span)
                .clamp(0.0, 1.0);
            let y = ((24.0 - b.gain_db.clamp(-24.0, 24.0)) / 48.0).clamp(0.0, 1.0);
            EqBandData {
                index: to_i32(i),
                enabled: b.enabled,
                filter_type: filter_type_to_index(b.filter_type),
                freq_hz: b.freq_hz,
                gain_db: b.gain_db,
                q: b.q,
                selected: i == st.selected_eq_band,
                x,
                y,
            }
        })
        .collect();

    let curve = eq_curve_path(bands_slice, st.sample_rate as f32);
    Some(EqSnapshot {
        selected_bus: to_i32(bus_idx),
        selected_band: to_i32(st.selected_eq_band),
        bands,
        curve,
        eq_model: st.eq_model.clone(),
    })
}

fn push_all(ui: &MainWindow) {
    let now = Instant::now();

    // Extract all snapshots while borrowing STATE, then drop the borrow before
    // invoking any Slint property setters or VecModel updates.
    let extracted = with_state(|st| {
        (
            extract_chrome(st),
            extract_status(st),
            extract_telemetry(st, now),
            extract_routing(st),
            extract_eq(st),
        )
    });

    let Some((chrome, engine_status, (strips, bus_model), routing, eq)) = extracted else {
        return;
    };

    if let Some(c) = chrome {
        ui.set_connected(c.connected);
        ui.set_backend_name(c.backend_name);
        ui.set_sample_rate_text(c.sample_rate_text);
        ui.set_status_line(c.status_line);
        ui.set_section_title(c.section_title);
        ui.set_active_view(c.active_view);
        ui.set_sidebar_collapsed(c.sidebar_collapsed);
        ui.set_save_name_input(c.save_name_input);
        ui.set_profile_name(c.profile_name);
        ui.set_active_profile_index(c.active_profile_index);
        ui.set_bus_count(c.bus_count);
        sync_vec_model(&c.label_model, c.bus_labels);
        sync_vec_model(&c.device_model, c.devices);
        sync_vec_model(&c.device_name_model, c.device_names);
        sync_vec_model(&c.saved_profile_model, c.saved_profiles);
    }

    if let Some(es) = engine_status {
        ui.set_signal_path(es.signal_path);
        ui.set_test_tone_active(es.test_tone_active);
        ui.set_capture_device_name(es.capture_device_name);
        ui.set_capture_mode(es.capture_mode);
        ui.set_intercepting_default(es.intercepting_default);
        ui.set_previous_default_device(es.previous_default_device);
        ui.set_capture_frames(es.capture_frames);
        ui.set_non_silent_frames(es.non_silent_frames);
        ui.set_active_sinks(es.active_sinks);
        ui.set_render_frames(es.render_frames);
        ui.set_last_error(es.last_error);
    }

    sync_vec_model(&bus_model, strips);

    if let Some((cells, route_model)) = routing {
        sync_vec_model(&route_model, cells);
    }

    if let Some(eq) = eq {
        ui.set_selected_eq_bus(eq.selected_bus);
        ui.set_selected_eq_band(eq.selected_band);
        ui.set_eq_curve(eq.curve);
        sync_vec_model(&eq.eq_model, eq.bands);
    }
}

fn spawn_event_forwarder(evt_rx: Receiver<WorkerEvent>, weak: Weak<MainWindow>) {
    thread::Builder::new()
        .name("ui-evt-forwarder".to_string())
        .spawn(move || {
            while let Ok(evt) = evt_rx.recv() {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    with_state(|st| st.apply_event(evt));
                    push_all(&ui);
                });
            }
        })
        .expect("spawn UI event forwarder thread");
}

fn install_tray_timer(
    ui: &MainWindow,
    tray: Rc<RefCell<Option<TrayState>>>,
    window_visible: Arc<AtomicBool>,
    allow_quit: Arc<AtomicBool>,
) -> Timer {
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let ids = {
            let borrow = tray.borrow();
            borrow
                .as_ref()
                .map(|t| (t.show_id.clone(), t.refresh_id.clone(), t.quit_id.clone()))
        };
        let Some((show_id, refresh_id, quit_id)) = ids else {
            return;
        };

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == show_id {
                window_visible.store(true, Ordering::Relaxed);
                if let Some(win) = weak.upgrade() {
                    let _ = win.show();
                }
            } else if event.id == refresh_id {
                with_state(|st| st.send_cmd(IpcCommand::GetDevices));
            } else if event.id == quit_id {
                allow_quit.store(true, Ordering::Relaxed);
                let _ = slint::quit_event_loop();
            }
        }
    });
    timer
}

fn wire_callbacks(ui: &MainWindow, allow_quit: &Arc<AtomicBool>) {
    let weak = ui.as_weak();
    ui.on_refresh_devices(move || {
        with_state(|st| st.send_cmd(IpcCommand::GetDevices));
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    ui.on_reconnect(|| {
        with_state(|st| {
            let _ = st.ipc_tx.send(WorkerRequest::Reconnect);
        });
    });

    let quit_flag = Arc::clone(allow_quit);
    ui.on_quit_app(move || {
        quit_flag.store(true, Ordering::Relaxed);
        let _ = slint::quit_event_loop();
    });

    let weak = ui.as_weak();
    ui.on_navigate(move |view_idx| {
        with_state(|st| {
            st.active_view = view_idx;
            st.chrome_dirty = true;
            if view_idx == 3 {
                st.eq_dirty = true;
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_toggle_sidebar(move || {
        with_state(|st| {
            st.sidebar_collapsed = !st.sidebar_collapsed;
            st.chrome_dirty = true;
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    ui.on_save_profile(|name| {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            let owned = trimmed.to_owned();
            with_state(|st| st.send_cmd(IpcCommand::SaveProfile { name: owned }));
        }
    });

    ui.on_load_profile(|name| {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            let owned = trimmed.to_owned();
            with_state(|st| st.send_cmd(IpcCommand::LoadProfile { name: owned }));
        }
    });

    ui.on_run_test_tone(|| {
        with_state(|st| st.send_cmd(IpcCommand::RunConnectivityTest));
    });

    ui.on_set_intercept(|enabled| {
        with_state(|st| st.send_cmd(IpcCommand::SetInterceptDefault { enabled }));
    });

    let weak = ui.as_weak();
    ui.on_add_bus(move || {
        with_state(|st| {
            if st.profile.buses.len() < 16 {
                let idx = st.profile.buses.len();
                st.profile.buses.push(OutputBusProfile {
                    bus_index: idx,
                    label: format!("Aux Out {}", idx + 1),
                    device_id: String::new(),
                    device_channel: 0,
                    routes: vec![RouteConfig::new(InputChannel::MonoSum)],
                    eq_bands: OutputBusProfile::default_eq_bands(),
                    crossover_mode: CrossoverMode::Bypass,
                    crossover_order: CrossoverOrder::Lr4,
                    crossover_freq_hz: 80.0,
                    delay_ms: 0.0,
                    gain_db: 0.0,
                    mute: false,
                    solo: false,
                    phase_invert: false,
                });
                st.chrome_dirty = true;
                st.routing_dirty = true;
                st.send_cmd(IpcCommand::SetProfile(st.profile.clone()));
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    wire_routing_callbacks(ui);
    wire_output_callbacks(ui);
    wire_eq_callbacks(ui);
}

fn wire_routing_callbacks(ui: &MainWindow) {
    let weak = ui.as_weak();
    ui.on_set_route(move |bus_idx, src_idx, active| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let Some(&src_ch) = usize::try_from(src_idx)
                .ok()
                .and_then(|i| INPUT_CHANNELS.get(i))
            else {
                return;
            };
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            let existing = bus.routes.iter().position(|r| r.source == src_ch);
            if active && existing.is_none() {
                bus.routes.push(RouteConfig::new(src_ch));
            } else if !active {
                if let Some(pos) = existing {
                    bus.routes.remove(pos);
                }
            }
            let routes = bus.routes.clone();
            st.routing_dirty = true;
            st.send_cmd(IpcCommand::SetRouting {
                bus_index: bus_u,
                routes,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_route_gain(move |bus_idx, src_idx, gain_db| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let Some(&src_ch) = usize::try_from(src_idx)
                .ok()
                .and_then(|i| INPUT_CHANNELS.get(i))
            else {
                return;
            };
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            if let Some(route) = bus.routes.iter_mut().find(|r| r.source == src_ch) {
                route.gain_db = gain_db.clamp(-60.0, 12.0);
                let routes = bus.routes.clone();
                st.routing_dirty = true;
                st.send_cmd(IpcCommand::SetRouting {
                    bus_index: bus_u,
                    routes,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_route_phase(move |bus_idx, src_idx, phase_invert| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let Some(&src_ch) = usize::try_from(src_idx)
                .ok()
                .and_then(|i| INPUT_CHANNELS.get(i))
            else {
                return;
            };
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            if let Some(route) = bus.routes.iter_mut().find(|r| r.source == src_ch) {
                route.phase_invert = phase_invert;
                let routes = bus.routes.clone();
                st.routing_dirty = true;
                st.send_cmd(IpcCommand::SetRouting {
                    bus_index: bus_u,
                    routes,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });
}

fn wire_output_callbacks(ui: &MainWindow) {
    wire_output_level_callbacks(ui);
    wire_output_dsp_callbacks(ui);
}

fn wire_output_level_callbacks(ui: &MainWindow) {
    let weak = ui.as_weak();
    ui.on_set_bus_device(move |bus_idx, device_id, channel| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let max_ch = st
                .devices
                .iter()
                .find(|d| d.id == device_id.as_str())
                .map_or(2, |d| d.channels)
                .clamp(2, 8);
            let clamped_ch = (channel.max(0) as u16).min(max_ch.saturating_sub(1));
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            bus.device_id = device_id.to_string();
            bus.device_channel = clamped_ch;
            let config = bus.clone();
            st.send_cmd(IpcCommand::SetBusConfig {
                bus_index: bus_u,
                config,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_gain(move |bus_idx, gain_db| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let clamped = gain_db.clamp(-60.0, 12.0);
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.gain_db = clamped;
                st.send_cmd(IpcCommand::SetGain {
                    bus_index: bus_u,
                    gain_db: clamped,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_mute(move |bus_idx, mute| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.mute = mute;
                st.send_cmd(IpcCommand::SetMute {
                    bus_index: bus_u,
                    mute,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_solo(move |bus_idx, solo| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.solo = solo;
                st.send_cmd(IpcCommand::SetSolo {
                    bus_index: bus_u,
                    solo,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_phase(move |bus_idx, phase_invert| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.phase_invert = phase_invert;
                let config = bus.clone();
                st.send_cmd(IpcCommand::SetBusConfig {
                    bus_index: bus_u,
                    config,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });
}

fn wire_output_dsp_callbacks(ui: &MainWindow) {

    let weak = ui.as_weak();
    ui.on_set_delay(move |bus_idx, delay_ms| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let clamped = delay_ms.clamp(0.0, 2000.0);
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.delay_ms = clamped;
                st.send_cmd(IpcCommand::SetDelay {
                    bus_index: bus_u,
                    delay_ms: clamped,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_crossover(move |bus_idx, mode, order, freq_hz| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let xo_mode = int_to_crossover_mode(mode);
            let xo_order = int_to_crossover_order(order);
            let clamped_freq = freq_hz.clamp(40.0, 200.0);
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.crossover_mode = xo_mode;
                bus.crossover_order = xo_order;
                bus.crossover_freq_hz = clamped_freq;
                st.send_cmd(IpcCommand::SetCrossover {
                    bus_index: bus_u,
                    mode: xo_mode,
                    order: xo_order,
                    frequency_hz: clamped_freq,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });
}

fn wire_eq_callbacks(ui: &MainWindow) {
    let weak = ui.as_weak();
    ui.on_select_eq_bus(move |bus_idx| {
        with_state(|st| {
            if let Ok(bus_u) = usize::try_from(bus_idx) {
                if bus_u < st.profile.buses.len() {
                    st.selected_eq_bus = bus_u;
                    st.selected_eq_band = 0;
                    st.eq_dirty = true;
                }
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_select_eq_band(move |band_idx| {
        with_state(|st| {
            if let Ok(band_u) = usize::try_from(band_idx) {
                st.selected_eq_band = band_u;
                st.eq_dirty = true;
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_eq_band(move |bus_idx, band_idx, enabled, ft, freq_hz, gain_db, q| {
        with_state(|st| {
            let (Ok(bus_u), Ok(band_u)) = (usize::try_from(bus_idx), usize::try_from(band_idx))
            else {
                return;
            };
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            let Some(band) = bus.eq_bands.get_mut(band_u) else {
                return;
            };
            band.enabled = enabled;
            band.filter_type = index_to_filter_type(ft);
            band.freq_hz = freq_hz.clamp(20.0, 20_000.0);
            band.gain_db = gain_db.clamp(-24.0, 24.0);
            band.q = q.clamp(0.1, 18.0);
            let bands = bus.eq_bands.clone();
            st.eq_dirty = true;
            st.send_cmd(IpcCommand::SetEq {
                bus_index: bus_u,
                bands,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_flatten_eq(move |bus_idx| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let Some(bus) = st.profile.buses.get_mut(bus_u) else {
                return;
            };
            for band in &mut bus.eq_bands {
                band.gain_db = 0.0;
            }
            let bands = bus.eq_bands.clone();
            st.eq_dirty = true;
            st.send_cmd(IpcCommand::SetEq {
                bus_index: bus_u,
                bands,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let window_visible = Arc::new(AtomicBool::new(true));
    let allow_quit = Arc::new(AtomicBool::new(false));

    let ui = MainWindow::new()?;
    let tray = Rc::new(RefCell::new(TrayState::try_new()));
    let (ipc_tx, evt_rx) = spawn_ipc_worker(Arc::clone(&window_visible));

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(UiState::new(ipc_tx, &ui));
    });

    wire_callbacks(&ui, &allow_quit);
    push_all(&ui);
    spawn_event_forwarder(evt_rx, ui.as_weak());
    let _tray_timer = install_tray_timer(
        &ui,
        Rc::clone(&tray),
        Arc::clone(&window_visible),
        Arc::clone(&allow_quit),
    );

    let vis_close = Arc::clone(&window_visible);
    let quit_close = Arc::clone(&allow_quit);
    ui.window().on_close_requested(move || {
        if quit_close.load(Ordering::Relaxed) {
            let _ = slint::quit_event_loop();
        } else {
            vis_close.store(false, Ordering::Relaxed);
        }
        CloseRequestResponse::HideWindow
    });

    ui.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}
