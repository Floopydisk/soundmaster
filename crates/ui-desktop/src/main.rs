//! SoundMaster Desktop UI: Lightweight native `egui` / `eframe` control surface
//! with Windows/desktop system tray integration.
//!
//! Communicates exclusively with `soundmaster-daemon` over local IPC (Named Pipes on
//! Windows, Unix Domain Sockets on Linux). Closing the window minimizes to the system
//! tray (~0% CPU) so background audio routing continues uninterrupted.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use core_dsp::biquad::{BiquadCoeffs, FilterType};
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::matrix::{InputChannel, RouteConfig};
use eframe::egui::{self, Color32, RichText, Stroke, Vec2};
use egui_plot::{HLine, Line, Plot, PlotPoints, Points};
use engine_core::ipc::IpcClient;
use engine_core::profile::{EngineProfile, OutputBusProfile};
use engine_core::traits::{BusTelemetry, DeviceInfo, EngineStatus, IpcCommand, IpcResponse};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// Primary UI tab navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Dashboard,
    RoutingMatrix,
    ChannelStrips,
    ParametricEq,
}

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

/// Load the shared application and tray icon from the embedded PNG asset.
fn load_icon_data() -> Result<egui::IconData> {
    let image = image::load_from_memory(include_bytes!("../../assets/icon.png"))?.into_rgba8();
    let (width, height) = image.dimensions();

    Ok(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

fn build_tray_icon() -> Result<Icon> {
    let icon = load_icon_data()?;
    Ok(Icon::from_rgba(icon.rgba, icon.width, icon.height)?)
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

/// Main `eframe` application state.
struct SoundMasterApp {
    tab: ActiveTab,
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
    sidebar_collapsed: bool,
    save_name_input: String,
    ipc_tx: Sender<WorkerRequest>,
    ipc_rx: Receiver<WorkerEvent>,
    window_visible: Arc<AtomicBool>,
    tray: Option<TrayState>,
    allow_quit: bool,
}

impl SoundMasterApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Graphite control-room theme.  Visual work stays entirely on the UI thread;
        // IPC and metering retain their existing bounded update cadence.
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(10, 14, 19);
        visuals.window_fill = Color32::from_rgb(18, 24, 32);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(20, 28, 38);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(28, 38, 50);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(31, 62, 76);
        visuals.widgets.active.bg_fill = Color32::from_rgb(13, 139, 168);
        visuals.selection.bg_fill = Color32::from_rgb(9, 113, 141);
        visuals.window_rounding = egui::Rounding::same(10.0);
        cc.egui_ctx.set_visuals(visuals);
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(11.0, 7.0);
        style.spacing.window_margin = egui::Margin::same(16.0);
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(21.0));
        cc.egui_ctx.set_style(style);

        let window_visible = Arc::new(AtomicBool::new(true));
        let (ipc_tx, ipc_rx) = spawn_ipc_worker(Arc::clone(&window_visible));
        let tray = TrayState::try_new();

        Self {
            tab: ActiveTab::Dashboard,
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
            sidebar_collapsed: false,
            save_name_input: "default".to_string(),
            ipc_tx,
            ipc_rx,
            window_visible,
            tray,
            allow_quit: false,
        }
    }

    fn send_cmd(&self, cmd: IpcCommand) {
        let _ = self.ipc_tx.send(WorkerRequest::Command(cmd));
    }

    fn poll_worker_events(&mut self) {
        while let Ok(evt) = self.ipc_rx.try_recv() {
            match evt {
                WorkerEvent::Connected {
                    backend,
                    sample_rate,
                } => {
                    self.connected = true;
                    self.backend_name = backend;
                    self.sample_rate = sample_rate;
                    self.status_line = "Connected to SoundMaster daemon".to_string();
                }
                WorkerEvent::Disconnected(reason) => {
                    self.connected = false;
                    self.status_line = format!("Daemon offline (Preview mode): {reason}");
                }
                WorkerEvent::Devices(devs) => {
                    self.devices = devs;
                }
                WorkerEvent::Profile(prof) => {
                    self.save_name_input = prof.name.clone();
                    self.sample_rate = prof.sample_rate;
                    self.profile = prof;
                }
                WorkerEvent::Telemetry(tel) => {
                    self.telemetry = tel;
                }
                WorkerEvent::EngineStatus(st) => {
                    self.engine_status = st;
                }
                WorkerEvent::Profiles(list) => {
                    self.saved_profiles = list;
                }
                WorkerEvent::Status(msg) => {
                    self.status_line = msg;
                }
            }
        }
    }

    fn poll_tray_events(&mut self, ctx: &egui::Context) {
        let Some(tray) = &self.tray else {
            return;
        };
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == tray.show_id {
                self.window_visible.store(true, Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if event.id == tray.refresh_id {
                self.send_cmd(IpcCommand::GetDevices);
            } else if event.id == tray.quit_id {
                self.allow_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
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

    fn draw_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let mark = if self.connected { "◈" } else { "◇" };
                ui.label(
                    RichText::new(mark)
                        .strong()
                        .size(23.0)
                        .color(Color32::from_rgb(36, 202, 232)),
                );
                ui.vertical(|ui| {
                    ui.label(RichText::new("SOUNDMASTER").strong().size(16.0));
                    ui.label(RichText::new("AUDIO CONTROL ROOM").small().weak());
                });
                ui.separator();
                let section = match self.tab {
                    ActiveTab::Dashboard => "Dashboard",
                    ActiveTab::RoutingMatrix => "Routing",
                    ActiveTab::ChannelStrips => "Outputs",
                    ActiveTab::ParametricEq => "Parametric EQ",
                };
                ui.label(RichText::new(section).size(15.0).color(Color32::from_rgb(185, 203, 215)));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("×").on_hover_text("Quit SoundMaster UI").clicked() {
                        self.allow_quit = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui
                        .button("Reconnect")
                        .on_hover_text("Reconnect to the audio daemon")
                        .clicked()
                    {
                        let _ = self.ipc_tx.send(WorkerRequest::Reconnect);
                    }
                    if ui.button("↻").on_hover_text("Refresh audio devices").clicked() {
                        self.send_cmd(IpcCommand::GetDevices);
                    }
                    let (badge_text, badge_color) = if self.connected {
                        (
                            "● ENGINE ONLINE",
                            Color32::from_rgb(50, 214, 154),
                        )
                    } else {
                        ("● ENGINE OFFLINE", Color32::from_rgb(245, 171, 66))
                    };
                    ui.label(RichText::new(badge_text).color(badge_color).small());
                    ui.label(RichText::new(format!("{} kHz", self.sample_rate / 1000)).small().weak());
                });
            });
        });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        let width = if self.sidebar_collapsed { 58.0 } else { 202.0 };
        egui::SidePanel::left("app_sidebar").exact_width(width).show(ctx, |ui| {
            ui.add_space(8.0);
            if ui.button(if self.sidebar_collapsed { "›" } else { "‹  Collapse" }).clicked() {
                self.sidebar_collapsed = !self.sidebar_collapsed;
            }
            ui.add_space(15.0);
            let items = [
                (ActiveTab::Dashboard, "◌", "Dashboard"),
                (ActiveTab::RoutingMatrix, "⌘", "Routing"),
                (ActiveTab::ChannelStrips, "▥", "Outputs"),
                (ActiveTab::ParametricEq, "⌁", "Parametric EQ"),
            ];
            for (tab, icon, label) in items {
                let text = if self.sidebar_collapsed { icon.to_owned() } else { format!("{icon}   {label}") };
                if ui.selectable_label(self.tab == tab, text).on_hover_text(label).clicked() {
                    self.tab = tab;
                }
                ui.add_space(3.0);
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.separator();
                if !self.sidebar_collapsed {
                    ui.label(RichText::new(if self.connected { "DAEMON CONNECTED" } else { "DAEMON UNAVAILABLE" }).small().color(if self.connected { Color32::from_rgb(50, 214, 154) } else { Color32::from_rgb(245, 171, 66) }));
                    ui.label(RichText::new(&self.backend_name).small().weak());
                }
            });
        });
    }

    fn surface<R>(&self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(19, 27, 37))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(43, 61, 75)))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(16.0)
            .show(ui, add).inner
    }

    fn draw_dashboard(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.heading("Control room");
                ui.label(RichText::new(format!("Profile · {}", self.profile.name)).weak());
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("dashboard_profile")
                    .selected_text("Load profile")
                    .show_ui(ui, |ui| for name in self.saved_profiles.clone() {
                        if ui.selectable_label(false, &name).clicked() { self.send_cmd(IpcCommand::LoadProfile { name }); }
                    });
                if ui.button("Save profile").clicked() && !self.save_name_input.trim().is_empty() {
                    self.send_cmd(IpcCommand::SaveProfile { name: self.save_name_input.trim().to_owned() });
                }
                ui.add(egui::TextEdit::singleline(&mut self.save_name_input).desired_width(130.0));
            });
        });
        ui.add_space(12.0);
        ui.columns(4, |columns| {
            let status = if self.connected { "Online" } else { "Offline" };
            let sample_rate = format!("{} kHz", self.sample_rate / 1000);
            let bus_count = self.profile.buses.len().to_string();
            let stats = [("ENGINE", status), ("SAMPLE RATE", &sample_rate), ("OUTPUT BUSES", &bus_count), ("ACTIVE PROFILE", &self.profile.name)];
            for (col, (label, value)) in columns.iter_mut().zip(stats) {
                self.surface(col, |ui| { ui.label(RichText::new(label).small().weak()); ui.add_space(6.0); ui.label(RichText::new(value).strong().size(19.0).color(Color32::from_rgb(208, 227, 235))); });
            }
        });
        ui.add_space(14.0);
        self.surface(ui, |ui| {
            let st = self.engine_status.clone();
            let pipeline_live =
                self.connected && st.capture_frames > 0 && st.active_sinks > 0 && st.render_frames > 0 && st.last_error.is_none();
            ui.horizontal(|ui| {
                ui.heading("Audio interception & connectivity");
                let (badge, color) = if pipeline_live {
                    ("● SIGNAL PATH LIVE", Color32::from_rgb(50, 214, 154))
                } else if self.connected {
                    ("● CHECK ROUTING", Color32::from_rgb(245, 171, 66))
                } else {
                    ("● OFFLINE", Color32::from_rgb(239, 68, 68))
                };
                ui.label(RichText::new(badge).small().color(color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let test_label = if st.test_tone_active {
                        "Playing L -> R Chime..."
                    } else {
                        "Play Test Tone (L -> R)"
                    };
                    if ui
                        .add_enabled(self.connected && !st.test_tone_active, egui::Button::new(test_label))
                        .on_hover_text("Inject a gentle -18 dBFS Left -> Right -> Both chime through the DSP graph and active outputs")
                        .clicked()
                    {
                        self.send_cmd(IpcCommand::RunConnectivityTest);
                    }
                    if st.capture_mode == "virtual-intercept" {
                        let intercept_btn = if st.intercepting_default {
                            "Release Windows Default"
                        } else {
                            "Intercept Windows Default"
                        };
                        if ui
                            .add_enabled(self.connected, egui::Button::new(intercept_btn))
                            .on_hover_text("Automatically switch Windows Default Playback to the virtual input and restore your speakers on exit")
                            .clicked()
                        {
                            self.send_cmd(IpcCommand::SetInterceptDefault {
                                enabled: !st.intercepting_default,
                            });
                        }
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Capture: {}", st.capture_device_name)).strong());
                ui.label(RichText::new(format!("({})", st.capture_mode)).small().weak());
                ui.separator();
                ui.label(RichText::new(format!("Captured: {} frames", st.capture_frames)).small().weak());
                ui.separator();
                ui.label(RichText::new(format!("Active audio: {} frames", st.non_silent_frames)).small().weak());
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "Outputs: {} active ({} rendered frames)",
                        st.active_sinks, st.render_frames
                    ))
                    .small()
                    .weak(),
                );
            });
            if let Some(prev) = &st.previous_default_device_name {
                if st.intercepting_default {
                    ui.label(
                        RichText::new(format!(
                            "Windows default audio is routed into SoundMaster · '{}' will be restored automatically on stop.",
                            prev
                        ))
                        .small()
                        .color(Color32::from_rgb(138, 198, 224)),
                    );
                }
            }
            if let Some(err) = &st.last_error {
                ui.label(
                    RichText::new(format!("Capture warning: {err}"))
                        .small()
                        .color(Color32::from_rgb(239, 68, 68)),
                );
            }
        });
        ui.add_space(14.0);
        self.surface(ui, |ui| {
            ui.horizontal(|ui| { ui.heading("Output monitoring"); ui.label(RichText::new("Live engine telemetry · 20 Hz").small().weak()); });
            ui.add_space(10.0);
            ui.columns(self.profile.buses.len().max(1), |columns| {
                for (idx, col) in columns.iter_mut().enumerate() {
                    if let Some(bus) = self.profile.buses.get(idx) {
                        let tel = self.telemetry_for(idx);
                        col.label(RichText::new(format!("BUS {:02}", idx + 1)).small().color(Color32::from_rgb(36, 202, 232)));
                        col.label(RichText::new(&bus.label).strong());
                        col.horizontal(|ui| { Self::draw_meter_bar(ui, tel.peak_db, tel.rms_db); ui.vertical(|ui| { ui.label(format!("{:+.1} dB", tel.peak_db)); ui.label(RichText::new(format!("RMS {:+.1} dB", tel.rms_db)).small().weak()); ui.label(RichText::new(format!("Ring {:.0}%", tel.buffer_fill_pct)).small().weak()); }); });
                    }
                }
            });
        });
        ui.add_space(14.0);
        self.surface(ui, |ui| {
            ui.horizontal(|ui| { ui.heading("Signal flow"); ui.label(RichText::new("Active route count per output").small().weak()); });
            for bus in &self.profile.buses { ui.horizontal(|ui| { ui.label("Virtual input"); ui.label(RichText::new("───────▶").color(Color32::from_rgb(36, 202, 232))); ui.strong(&bus.label); ui.label(RichText::new(format!("{} routes", bus.routes.len())).small().weak()); }); }
        });
        if !self.connected {
            ui.add_space(14.0);
            self.surface(ui, |ui| {
                ui.heading("Audio engine unavailable");
                ui.label("SoundMaster cannot read live device, meter, or routing state until the local daemon is running.");
                if ui.button("Reconnect to engine").clicked() { let _ = self.ipc_tx.send(WorkerRequest::Reconnect); }
            });
        }
    }

    fn draw_routing_matrix(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Routing workspace");
            ui.label(RichText::new("Build the signal path from virtual sources to physical buses").weak());
        });
        ui.label(
            RichText::new(
                "Select a connection to enable it. Gain trim and polarity are available only for active paths.",
            )
            .weak(),
        );
        ui.add_space(8.0);

        let sources = [
            (InputChannel::Left, "Virtual Left (L)"),
            (InputChannel::Right, "Virtual Right (R)"),
            (InputChannel::MonoSum, "Mono Sum (L+R)/2"),
            (InputChannel::Difference, "Difference (L-R)"),
            (InputChannel::SubSum, "Subwoofer Sum"),
        ];

        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(22, 29, 39))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(49, 61, 75)))
            .rounding(egui::Rounding::same(7.0))
            .inner_margin(12.0)
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("routing_matrix_grid")
                            .striped(true)
                            .min_col_width(130.0)
                            .spacing([18.0, 10.0])
                            .show(ui, |ui| {
                                ui.strong("Input Source");
                                for bus in &self.profile.buses {
                                    ui.strong(format!("Bus {}: {}", bus.bus_index, bus.label));
                                }
                                ui.end_row();

                                for (src, label) in sources {
                                    ui.label(label);
                                    for bus_idx in 0..self.profile.buses.len() {
                                        let existing_pos = self.profile.buses[bus_idx]
                                            .routes
                                            .iter()
                                            .position(|r| r.source == src);

                                        let mut active = existing_pos.is_some();
                                        ui.horizontal(|ui| {
                                            if ui.checkbox(&mut active, "").changed() {
                                                if active {
                                                    self.profile.buses[bus_idx]
                                                        .routes
                                                        .push(RouteConfig::new(src));
                                                } else if let Some(pos) = existing_pos {
                                                    self.profile.buses[bus_idx].routes.remove(pos);
                                                }
                                                self.send_cmd(IpcCommand::SetRouting {
                                                    bus_index: bus_idx,
                                                    routes: self.profile.buses[bus_idx]
                                                        .routes
                                                        .clone(),
                                                });
                                            }

                                            if let Some(pos) = self.profile.buses[bus_idx]
                                                .routes
                                                .iter()
                                                .position(|r| r.source == src)
                                            {
                                                let route =
                                                    &mut self.profile.buses[bus_idx].routes[pos];
                                                let mut changed = false;
                                                changed |= ui
                                                    .add(
                                                        egui::DragValue::new(&mut route.gain_db)
                                                            .range(-60.0..=12.0)
                                                            .speed(0.2)
                                                            .suffix(" dB"),
                                                    )
                                                    .changed();
                                                if ui
                                                    .selectable_label(route.phase_invert, "Ø")
                                                    .on_hover_text("180° Phase Invert")
                                                    .clicked()
                                                {
                                                    route.phase_invert = !route.phase_invert;
                                                    changed = true;
                                                }
                                                if changed {
                                                    self.send_cmd(IpcCommand::SetRouting {
                                                        bus_index: bus_idx,
                                                        routes: self.profile.buses[bus_idx]
                                                            .routes
                                                            .clone(),
                                                    });
                                                }
                                            }
                                        });
                                    }
                                    ui.end_row();
                                }
                            });
                    })
            });

        ui.add_space(12.0);
        if ui.button("+ Add Output Bus").clicked() && self.profile.buses.len() < 16 {
            let idx = self.profile.buses.len();
            self.profile.buses.push(OutputBusProfile {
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
            self.send_cmd(IpcCommand::SetProfile(self.profile.clone()));
        }
    }

    fn draw_meter_bar(ui: &mut egui::Ui, peak_db: f32, rms_db: f32) {
        let size = Vec2::new(16.0, 116.0);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, Color32::from_rgb(8, 11, 15));

        let norm = |db: f32| ((db + 60.0) / 60.0).clamp(0.0, 1.0);
        let rms_h = rect.height() * norm(rms_db);
        let peak_h = rect.height() * norm(peak_db);

        let rms_rect = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 3.0, rect.bottom() - rms_h),
            egui::pos2(rect.right() - 3.0, rect.bottom()),
        );
        let bar_color = if peak_db > -1.0 {
            Color32::from_rgb(239, 68, 68)
        } else if peak_db > -12.0 {
            Color32::from_rgb(245, 158, 11)
        } else {
            Color32::from_rgb(34, 197, 94)
        };
        painter.rect_filled(rms_rect, 2.0, bar_color);

        let peak_y = rect.bottom() - peak_h;
        painter.line_segment(
            [
                egui::pos2(rect.left() + 2.0, peak_y),
                egui::pos2(rect.right() - 2.0, peak_y),
            ],
            Stroke::new(2.0_f32, Color32::WHITE),
        );
    }

    fn draw_channel_strips(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Output buses");
            ui.label(RichText::new("Live gain, crossover, alignment and clock health").weak());
        });
        ui.add_space(4.0);

        let devices = self.devices.clone();
        let sample_rate = self.sample_rate;

        egui::ScrollArea::vertical()
            // Keep the content constrained to the viewport width. A vertical-only
            // ScrollArea otherwise gives horizontal_wrapped an unbounded canvas.
            .auto_shrink([true, false])
            .show(ui, |ui| {
                let card_width = 344.0;
                ui.horizontal_wrapped(|ui| {
                    for bus_idx in 0..self.profile.buses.len() {
                        let tel = self.telemetry_for(bus_idx);
                        let mut bus_changed = false;
                        let mut gain_changed = false;
                        let mut mute_changed = false;
                        let mut solo_changed = false;
                        let mut delay_changed = false;
                        let mut xo_changed = false;

                        // Reserve an explicit tile. This is what makes the strip view
                        // responsive: cards wrap at the current viewport instead of
                        // expanding into a horizontal scroll surface.
                        ui.allocate_ui_with_layout(
                            Vec2::new(card_width, 398.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                egui::Frame::group(ui.style())
                                    .fill(Color32::from_rgb(22, 29, 39))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(49, 61, 75)))
                                    .rounding(egui::Rounding::same(7.0))
                                    .inner_margin(12.0)
                                    .show(ui, |ui| {
                                        ui.set_width(card_width - 28.0);
                                        let bus = &mut self.profile.buses[bus_idx];

                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "BUS {:02}",
                                                    bus.bus_index + 1
                                                ))
                                                .small()
                                                .color(Color32::from_rgb(56, 189, 248)),
                                            );
                                            ui.strong(&bus.label);
                                        });

                                        // Target output endpoint & channel selectors
                                        let selected_dev =
                                            devices.iter().find(|d| d.id == bus.device_id);
                                        let selected_dev_name = selected_dev
                                            .map_or("Unassigned", |d| d.name.as_str())
                                            .to_string();
                                        let max_ch = selected_dev
                                            .map_or(2, |d| d.channels)
                                            .clamp(2, 8);

                                        ui.horizontal(|ui| {
                                            egui::ComboBox::from_id_salt(format!(
                                                "dev_combo_{bus_idx}"
                                            ))
                                            .selected_text(selected_dev_name)
                                            .width(card_width - 108.0)
                                            .show_ui(
                                                ui,
                                                |ui| {
                                                    if ui
                                                        .selectable_label(
                                                            bus.device_id.is_empty(),
                                                            "Unassigned",
                                                        )
                                                        .clicked()
                                                    {
                                                        bus.device_id.clear();
                                                        bus_changed = true;
                                                    }
                                                    for dev in &devices {
                                                        if ui
                                                            .selectable_label(
                                                                bus.device_id == dev.id,
                                                                &dev.name,
                                                            )
                                                            .clicked()
                                                        {
                                                            bus.device_id.clone_from(&dev.id);
                                                            bus.device_channel = bus
                                                                .device_channel
                                                                .min(
                                                                    dev.channels
                                                                        .clamp(1, 8)
                                                                        .saturating_sub(1),
                                                                );
                                                            bus_changed = true;
                                                        }
                                                    }
                                                },
                                            );

                                            egui::ComboBox::from_id_salt(format!(
                                                "ch_combo_{bus_idx}"
                                            ))
                                            .selected_text(format!(
                                                "Ch {}",
                                                u32::from(bus.device_channel) + 1
                                            ))
                                            .width(68.0)
                                            .show_ui(
                                                ui,
                                                |ui| {
                                                    for ch in 1..=max_ch {
                                                        let ch_idx = ch - 1;
                                                        if ui
                                                            .selectable_label(
                                                                bus.device_channel == ch_idx,
                                                                format!("Ch {ch}"),
                                                            )
                                                            .clicked()
                                                        {
                                                            bus.device_channel = ch_idx;
                                                            bus_changed = true;
                                                        }
                                                    }
                                                },
                                            );
                                        });

                                        ui.separator();

                                        // Meter + vertical gain fader
                                        ui.horizontal(|ui| {
                                            Self::draw_meter_bar(ui, tel.peak_db, tel.rms_db);
                                            gain_changed |= ui
                                                .add_sized(
                                                    [30.0, 116.0],
                                                    egui::Slider::new(
                                                        &mut bus.gain_db,
                                                        -60.0..=12.0,
                                                    )
                                                    .vertical()
                                                    .show_value(false),
                                                )
                                                .changed();
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{:+.1} dB",
                                                        bus.gain_db
                                                    ))
                                                    .size(18.0)
                                                    .strong(),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "PEAK  {:>5.1}",
                                                        tel.peak_db
                                                    ))
                                                    .small()
                                                    .monospace(),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "RMS   {:>5.1}",
                                                        tel.rms_db
                                                    ))
                                                    .small()
                                                    .monospace()
                                                    .weak(),
                                                );
                                                ui.add_space(4.0);

                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .selectable_label(
                                                            bus.mute,
                                                            RichText::new("MUTE").strong(),
                                                        )
                                                        .clicked()
                                                    {
                                                        bus.mute = !bus.mute;
                                                        mute_changed = true;
                                                    }
                                                    if ui
                                                        .selectable_label(
                                                            bus.solo,
                                                            RichText::new("SOLO").strong(),
                                                        )
                                                        .clicked()
                                                    {
                                                        bus.solo = !bus.solo;
                                                        solo_changed = true;
                                                    }
                                                    if ui
                                                        .selectable_label(bus.phase_invert, "Ø")
                                                        .on_hover_text("Invert polarity (180°)")
                                                        .clicked()
                                                    {
                                                        bus.phase_invert = !bus.phase_invert;
                                                        bus_changed = true;
                                                    }
                                                });
                                            });
                                        });

                                        ui.separator();

                                        // Subwoofer / Mains Linkwitz-Riley Crossover controls
                                        ui.label(
                                            RichText::new("CROSSOVER")
                                                .small()
                                                .color(Color32::from_rgb(148, 163, 184)),
                                        );
                                        ui.horizontal(|ui| {
                                            for (mode, lbl) in [
                                                (CrossoverMode::Bypass, "Off"),
                                                (CrossoverMode::HighPass, "HPF"),
                                                (CrossoverMode::LowPass, "LPF"),
                                            ] {
                                                if ui
                                                    .selectable_label(
                                                        bus.crossover_mode == mode,
                                                        lbl,
                                                    )
                                                    .clicked()
                                                {
                                                    bus.crossover_mode = mode;
                                                    xo_changed = true;
                                                }
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            for (ord, lbl) in [
                                                (CrossoverOrder::Lr2, "LR2"),
                                                (CrossoverOrder::Lr4, "LR4"),
                                                (CrossoverOrder::Lr8, "LR8"),
                                            ] {
                                                if ui
                                                    .selectable_label(
                                                        bus.crossover_order == ord,
                                                        lbl,
                                                    )
                                                    .clicked()
                                                {
                                                    bus.crossover_order = ord;
                                                    xo_changed = true;
                                                }
                                            }
                                        });
                                        xo_changed |= ui
                                            .add_enabled(
                                                bus.crossover_mode != CrossoverMode::Bypass,
                                                egui::Slider::new(
                                                    &mut bus.crossover_freq_hz,
                                                    40.0..=200.0,
                                                )
                                                .logarithmic(true)
                                                .text("Hz"),
                                            )
                                            .changed();

                                        ui.separator();

                                        // Per-output Latency Delay & Clock Drift Sync readout
                                        ui.label(
                                            RichText::new("ALIGNMENT & CLOCK")
                                                .small()
                                                .color(Color32::from_rgb(148, 163, 184)),
                                        );
                                        delay_changed |= ui
                                            .add(
                                                egui::Slider::new(&mut bus.delay_ms, 0.0..=2000.0)
                                                    .text("ms"),
                                            )
                                            .changed();

                                        let exact_samples =
                                            ((bus.delay_ms * 0.001) * sample_rate as f32).round()
                                                as u32;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!("{exact_samples} samples"))
                                                    .small()
                                                    .monospace(),
                                            );
                                            ui.separator();
                                            ui.label(
                                                RichText::new(format!("{:+.1} ppm", tel.drift_ppm))
                                                    .small()
                                                    .monospace(),
                                            );
                                        });
                                        ui.add(
                                            egui::ProgressBar::new(
                                                (tel.buffer_fill_pct / 100.0).clamp(0.0, 1.0),
                                            )
                                            .text(
                                                format!(
                                                    "Ring {:.0}% (underruns: {})",
                                                    tel.buffer_fill_pct, tel.underruns
                                                ),
                                            ),
                                        );
                                    });
                            },
                        );

                        // Dispatch live IPC commands immediately upon control change.
                        let bus_snapshot = self.profile.buses[bus_idx].clone();
                        if bus_changed {
                            self.send_cmd(IpcCommand::SetBusConfig {
                                bus_index: bus_idx,
                                config: bus_snapshot,
                            });
                        } else {
                            if gain_changed {
                                self.send_cmd(IpcCommand::SetGain {
                                    bus_index: bus_idx,
                                    gain_db: bus_snapshot.gain_db,
                                });
                            }
                            if mute_changed {
                                self.send_cmd(IpcCommand::SetMute {
                                    bus_index: bus_idx,
                                    mute: bus_snapshot.mute,
                                });
                            }
                            if solo_changed {
                                self.send_cmd(IpcCommand::SetSolo {
                                    bus_index: bus_idx,
                                    solo: bus_snapshot.solo,
                                });
                            }
                            if delay_changed {
                                self.send_cmd(IpcCommand::SetDelay {
                                    bus_index: bus_idx,
                                    delay_ms: bus_snapshot.delay_ms,
                                });
                            }
                            if xo_changed {
                                self.send_cmd(IpcCommand::SetCrossover {
                                    bus_index: bus_idx,
                                    mode: bus_snapshot.crossover_mode,
                                    order: bus_snapshot.crossover_order,
                                    frequency_hz: bus_snapshot.crossover_freq_hz,
                                });
                            }
                        }
                    }
                });
            });
    }

    fn draw_parametric_eq(&mut self, ui: &mut egui::Ui) {
        if self.profile.buses.is_empty() {
            return;
        }
        if self.selected_eq_bus >= self.profile.buses.len() {
            self.selected_eq_bus = 0;
        }

        ui.horizontal_wrapped(|ui| {
            ui.heading("Parametric EQ Editor");
            ui.separator();
            for i in 0..self.profile.buses.len() {
                let lbl = format!("Bus {}: {}", i, self.profile.buses[i].label);
                if ui
                    .selectable_label(self.selected_eq_bus == i, lbl)
                    .clicked()
                {
                    self.selected_eq_bus = i;
                    self.selected_eq_band = 0;
                }
            }
            if ui
                .button("Flatten selected bus")
                .on_hover_text("Set every EQ band on the selected bus to 0 dB")
                .clicked()
            {
                for b in &mut self.profile.buses[self.selected_eq_bus].eq_bands {
                    b.gain_db = 0.0;
                }
                self.send_cmd(IpcCommand::SetEq {
                    bus_index: self.selected_eq_bus,
                    bands: self.profile.buses[self.selected_eq_bus].eq_bands.clone(),
                });
            }
        });

        let sr = self.sample_rate as f32;
        let bus_idx = self.selected_eq_bus;
        let mut eq_changed = false;

        // Compute composite frequency response across logarithmic 20 Hz .. 20 kHz grid.
        let coeffs: Vec<BiquadCoeffs> = self.profile.buses[bus_idx]
            .eq_bands
            .iter()
            .map(|b| b.to_coeffs(sr))
            .collect();

        let num_pts = 240usize;
        let log_min = 20.0_f64.log10();
        let log_max = 20_000.0_f64.log10();

        let composite_pts: PlotPoints = (0..num_pts)
            .map(|i| {
                let t = i as f64 / (num_pts - 1) as f64;
                let log_f = log_min + t * (log_max - log_min);
                let f = 10.0_f64.powf(log_f) as f32;
                let mut total_db = 0.0_f32;
                for c in &coeffs {
                    total_db += c.magnitude_db(f, sr);
                }
                [log_f, f64::from(total_db.clamp(-30.0, 30.0))]
            })
            .collect();

        let node_pts: Vec<[f64; 2]> = self.profile.buses[bus_idx]
            .eq_bands
            .iter()
            .map(|b| [f64::from(b.freq_hz.max(20.0)).log10(), f64::from(b.gain_db)])
            .collect();

        // Interactive logarithmic frequency response plot (drag nearest band node directly on graph!)
        let plot_resp = Plot::new("peq_response_plot")
            .height(300.0)
            .allow_zoom(false)
            .allow_drag(false)
            .allow_scroll(false)
            .include_x(log_min)
            .include_x(log_max)
            .include_y(-24.0)
            .include_y(24.0)
            .x_axis_formatter(|mark, _range| {
                let hz = 10.0_f64.powf(mark.value);
                if hz >= 1000.0 {
                    format!("{:.1}k", hz / 1000.0)
                } else {
                    format!("{hz:.0}")
                }
            })
            .y_axis_formatter(|mark, _range| format!("{:+.0} dB", mark.value))
            .show(ui, |plot_ui| {
                plot_ui.hline(HLine::new(0.0).color(Color32::from_gray(90)).width(1.0_f32));
                plot_ui.line(
                    Line::new(composite_pts)
                        .name("Composite EQ")
                        .color(Color32::from_rgb(56, 189, 248))
                        .width(2.5_f32),
                );
                plot_ui.points(
                    Points::new(PlotPoints::from(node_pts.clone()))
                        .name("EQ Nodes")
                        .color(Color32::from_rgb(250, 204, 21))
                        .radius(6.0_f32),
                );

                // Support dragging the active EQ node right on the frequency curve!
                if plot_ui.response().drag_started() {
                    if let Some(ptr) = plot_ui.pointer_coordinate() {
                        if let Some((nearest_idx, _)) =
                            node_pts.iter().enumerate().min_by(|a, b| {
                                let da = (a.1[0] - ptr.x).hypot((a.1[1] - ptr.y) / 12.0);
                                let db = (b.1[0] - ptr.x).hypot((b.1[1] - ptr.y) / 12.0);
                                da.total_cmp(&db)
                            })
                        {
                            self.selected_eq_band = nearest_idx;
                        }
                    }
                }
                if plot_ui.response().dragged() {
                    if let Some(ptr) = plot_ui.pointer_coordinate() {
                        if let Some(band) = self.profile.buses[bus_idx]
                            .eq_bands
                            .get_mut(self.selected_eq_band)
                        {
                            band.freq_hz = (10.0_f64.powf(ptr.x.clamp(log_min, log_max)) as f32)
                                .clamp(20.0, 20_000.0);
                            band.gain_db = (ptr.y as f32).clamp(-24.0, 24.0);
                            eq_changed = true;
                        }
                    }
                }
            });
        let _ = plot_resp;

        ui.add_space(8.0);

        // Per-band parameter strip
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(22, 29, 39))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(49, 61, 75)))
            .rounding(egui::Rounding::same(7.0))
            .inner_margin(10.0)
            .show(ui, |ui| {
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    egui::Grid::new("eq_bands_grid")
                        .striped(true)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.strong("Band");
                            ui.strong("On");
                            ui.strong("Type");
                            ui.strong("Frequency (Hz)");
                            ui.strong("Gain (dB)");
                            ui.strong("Q Factor");
                            ui.end_row();

                            for (idx, band) in
                                self.profile.buses[bus_idx].eq_bands.iter_mut().enumerate()
                            {
                                let selected = idx == self.selected_eq_band;
                                if ui
                                    .selectable_label(selected, format!("B{}", idx + 1))
                                    .clicked()
                                {
                                    self.selected_eq_band = idx;
                                }
                                eq_changed |= ui.checkbox(&mut band.enabled, "").changed();

                                egui::ComboBox::from_id_salt(format!("eq_type_{bus_idx}_{idx}"))
                                    .selected_text(format!("{:?}", band.filter_type))
                                    .width(105.0)
                                    .show_ui(ui, |ui| {
                                        for ft in [
                                            FilterType::PeakingEq,
                                            FilterType::LowShelf,
                                            FilterType::HighShelf,
                                            FilterType::LowPass,
                                            FilterType::HighPass,
                                            FilterType::Notch,
                                        ] {
                                            if ui
                                                .selectable_label(
                                                    band.filter_type == ft,
                                                    format!("{ft:?}"),
                                                )
                                                .clicked()
                                            {
                                                band.filter_type = ft;
                                                eq_changed = true;
                                            }
                                        }
                                    });

                                eq_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut band.freq_hz, 20.0..=20_000.0)
                                            .logarithmic(true),
                                    )
                                    .changed();
                                eq_changed |= ui
                                    .add(egui::Slider::new(&mut band.gain_db, -24.0..=24.0))
                                    .changed();
                                eq_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut band.q, 0.1..=18.0)
                                            .logarithmic(true),
                                    )
                                    .changed();
                                ui.end_row();
                            }
                        });
                })
            });

        if eq_changed {
            self.send_cmd(IpcCommand::SetEq {
                bus_index: bus_idx,
                bands: self.profile.buses[bus_idx].eq_bands.clone(),
            });
        }
    }
}

impl eframe::App for SoundMasterApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker_events();
        self.poll_tray_events(ctx);

        // Intercept OS window close button -> minimize to system tray instead of killing app.
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_quit && self.tray.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.window_visible.store(false, Ordering::Relaxed);
        }

        self.draw_top_bar(ctx);
        self.draw_sidebar(ctx);

        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status_line).small().weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(
                            "Closing window minimizes to tray · Audio daemon runs independently",
                        )
                        .small()
                        .weak(),
                    );
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            ActiveTab::Dashboard => self.draw_dashboard(ui),
            ActiveTab::RoutingMatrix => self.draw_routing_matrix(ui),
            ActiveTab::ChannelStrips => self.draw_channel_strips(ui),
            ActiveTab::ParametricEq => self.draw_parametric_eq(ui),
        });

        // Smooth meter refresh while visible; near-zero wakeups while hidden in tray.
        if self.window_visible.load(Ordering::Relaxed) {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }
}

fn main() -> eframe::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SoundMaster — Virtual Audio Router & DSP")
            .with_inner_size([1120.0, 680.0])
            .with_min_inner_size([840.0, 520.0])
            .with_icon(load_icon_data().expect("failed to load embedded application icon")),
        ..Default::default()
    };

    eframe::run_native(
        "SoundMaster",
        native_options,
        Box::new(|cc| Ok(Box::new(SoundMasterApp::new(cc)))),
    )
}
