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
use engine_core::profile::{EngineProfile, LatencyPreset, OutputBusProfile};
use engine_core::single_instance::SingleInstanceGuard;
use engine_core::traits::{
    BusTelemetry, DeviceInfo, DeviceType, EngineStatus, IpcCommand, IpcResponse, VisualizerData,
};
use serde::{Deserialize, Serialize};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel, Weak,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedSender},
    Notify,
};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

slint::include_modules!();

const SPECTRUM_BARS: usize = 28;
const WAVEFORM_HISTORY: usize = 160;
const LATENCY_HISTORY: usize = 36;
const WAVE_IMG_W: u32 = 480;
const WAVE_IMG_H: u32 = 72;

#[cfg(windows)]
const UI_AUTOSTART_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const UI_AUTOSTART_VALUE_NAME: &str = "SoundMasterUI";
#[cfg(windows)]
const UI_SHOW_EVENT_NAME: &str = r"Local\SoundMasterUi_Show_v1";

/// Persisted UI startup & window behavior preferences (`ui_settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiPreferences {
    /// Start hidden in the system tray and only show the window when prompted.
    #[serde(default = "default_start_minimized")]
    start_minimized: bool,
}

const fn default_start_minimized() -> bool {
    true
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            start_minimized: true,
        }
    }
}

fn ui_preferences_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|dir| {
                PathBuf::from(dir)
                    .join("SoundMaster")
                    .join("ui_settings.json")
            })
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Some(
                PathBuf::from(xdg)
                    .join("soundmaster")
                    .join("ui_settings.json"),
            );
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("soundmaster")
                    .join("ui_settings.json")
            })
    }
}

impl UiPreferences {
    fn load() -> Self {
        let Some(path) = ui_preferences_path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save(&self) -> Result<()> {
        let Some(path) = ui_preferences_path() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, body)?;
        Ok(())
    }
}

#[cfg(windows)]
fn is_ui_autostart_enabled() -> bool {
    std::process::Command::new("reg.exe")
        .args(["query", UI_AUTOSTART_REG_KEY, "/v", UI_AUTOSTART_VALUE_NAME])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(windows)]
fn set_ui_autostart(enabled: bool, start_minimized: bool) -> Result<()> {
    if enabled {
        let exe = std::env::current_exe()?;
        let value = if start_minimized {
            format!("\"{}\" --minimized", exe.display())
        } else {
            format!("\"{}\"", exe.display())
        };
        let out = std::process::Command::new("reg.exe")
            .args([
                "add",
                UI_AUTOSTART_REG_KEY,
                "/v",
                UI_AUTOSTART_VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &value,
                "/f",
            ])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "reg.exe add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    } else {
        let _ = std::process::Command::new("reg.exe")
            .args([
                "delete",
                UI_AUTOSTART_REG_KEY,
                "/v",
                UI_AUTOSTART_VALUE_NAME,
                "/f",
            ])
            .output();
    }
    Ok(())
}

#[cfg(not(windows))]
fn linux_autostart_desktop_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join("autostart")
                .join("soundmaster-ui.desktop"),
        );
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("autostart")
                .join("soundmaster-ui.desktop")
        })
}

#[cfg(not(windows))]
fn is_ui_autostart_enabled() -> bool {
    linux_autostart_desktop_path().is_some_and(|p| p.exists())
}

#[cfg(not(windows))]
fn set_ui_autostart(enabled: bool, start_minimized: bool) -> Result<()> {
    let Some(path) = linux_autostart_desktop_path() else {
        anyhow::bail!("could not resolve XDG autostart directory");
    };
    if enabled {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let exe = std::env::current_exe()?;
        let exec_line = if start_minimized {
            format!("\"{}\" --minimized", exe.display())
        } else {
            format!("\"{}\"", exe.display())
        };
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=SoundMaster\nComment=Virtual Audio Router & DSP Control UI\nExec={exec_line}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        std::fs::write(path, entry)?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Cross-instance wake-up handle so launching `soundmaster-ui` while an existing instance
/// is hidden in the system tray immediately brings the existing window to the foreground.
struct ShowWindowSignal {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
    #[cfg(unix)]
    listener: std::os::unix::net::UnixListener,
    #[cfg(unix)]
    path: PathBuf,
}

#[cfg(unix)]
fn unix_show_signal_path() -> PathBuf {
    engine_core::ipc::user_runtime_dir().join("ui-show.sock")
}

impl ShowWindowSignal {
    #[cfg(windows)]
    fn create() -> Option<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::System::Threading::CreateEventW;

        let wide: Vec<u16> = UI_SHOW_EVENT_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16; creates an auto-reset named event.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR(wide.as_ptr())) }.ok()?;
        Some(Self { handle })
    }

    #[cfg(unix)]
    fn create() -> Option<Self> {
        let dir = engine_core::ipc::ensure_user_runtime_dir().ok()?;
        Self::create_at(dir.join("ui-show.sock"))
    }

    #[cfg(unix)]
    fn create_at(path: PathBuf) -> Option<Self> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        use std::os::unix::net::{UnixListener, UnixStream};

        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() {
                return None;
            }
            match UnixStream::connect(&path) {
                Ok(_) => return None,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(_) => return None,
            }
        }
        let listener = UnixListener::bind(&path).ok()?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true).ok()?;
        Some(Self { listener, path })
    }

    #[cfg(not(any(windows, unix)))]
    const fn create() -> Option<Self> {
        Some(Self {})
    }

    #[cfg(windows)]
    fn poll(&self) -> bool {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;

        // SAFETY: `self.handle` is a valid event handle owned by `Self`.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    #[cfg(unix)]
    fn poll(&self) -> bool {
        let mut triggered = false;
        while let Ok((stream, _)) = self.listener.accept() {
            drop(stream);
            triggered = true;
        }
        triggered
    }

    #[cfg(not(any(windows, unix)))]
    const fn poll(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn notify_existing_instance() {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

        let wide: Vec<u16> = UI_SHOW_EVENT_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16; handle is closed immediately after signaling.
        unsafe {
            if let Ok(handle) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) {
                let _ = SetEvent(handle);
                let _ = CloseHandle(handle);
            }
        }
    }

    #[cfg(unix)]
    fn notify_existing_instance() {
        Self::notify_at(&unix_show_signal_path());
    }

    #[cfg(unix)]
    fn notify_at(path: &std::path::Path) {
        let _ = std::os::unix::net::UnixStream::connect(path);
    }

    #[cfg(not(any(windows, unix)))]
    const fn notify_existing_instance() {}
}

#[cfg(windows)]
impl Drop for ShowWindowSignal {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` was created by `CreateEventW` and owned exclusively by `Self`.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(unix)]
impl Drop for ShowWindowSignal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Best-effort local daemon launcher invoked when the user clicks Reconnect (or on Linux
/// first-run from an extracted tarball) while `soundmaster-daemon` is not yet running.
/// Safe to call repeatedly because `soundmaster-daemon` enforces OS single-instance locking.
#[cfg(target_os = "linux")]
fn try_start_local_daemon() -> bool {
    use std::process::{Command, Stdio};

    // 1. Prefer the installed `systemd --user` service if present.
    let unit_ok = Command::new("systemctl")
        .args(["--user", "cat", "soundmaster-daemon.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if unit_ok {
        let started = Command::new("systemctl")
            .args(["--user", "start", "soundmaster-daemon.service"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if started {
            return true;
        }
    }

    // 2. Otherwise spawn a sibling `soundmaster-daemon` binary (e.g. extracted tarball) or PATH binary.
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join("soundmaster-daemon")))
        .filter(|p| p.is_file());
    let candidate = sibling.unwrap_or_else(|| PathBuf::from("soundmaster-daemon"));
    Command::new(candidate)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
const fn try_start_local_daemon() -> bool {
    false
}

/// Event delivered asynchronously from the IPC worker thread back to the UI thread.
#[allow(clippy::large_enum_variant)]
enum WorkerEvent {
    Connected { backend: String, sample_rate: u32 },
    Disconnected(String),
    Devices(Vec<DeviceInfo>),
    InputDevices(Vec<DeviceInfo>),
    Profile(EngineProfile),
    Telemetry(Vec<BusTelemetry>),
    Visualizer(VisualizerData),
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
/// so the UI render loop never blocks on I/O, and sleeps with zero wakeups while
/// the window is minimized to the tray.
#[allow(clippy::too_many_lines)]
fn spawn_ipc_worker(
    window_visible: Arc<AtomicBool>,
    vis_notify: Arc<Notify>,
) -> (UnboundedSender<WorkerRequest>, Receiver<WorkerEvent>) {
    let (req_tx, mut req_rx) = unbounded_channel::<WorkerRequest>();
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
                            if let Ok(IpcResponse::Devices(inputs)) =
                                c.send_command(IpcCommand::GetInputDevices).await
                            {
                                let _ = evt_tx.send(WorkerEvent::InputDevices(inputs));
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

                async fn handle_request(
                    req: WorkerRequest,
                    client: &mut Option<IpcClient>,
                    evt_tx: &Sender<WorkerEvent>,
                ) {
                    match req {
                        WorkerRequest::Reconnect => {
                            if let Some(mut c) = client.take() {
                                c.disconnect().await;
                            }
                            *client = try_connect(evt_tx).await;
                            if client.is_none() && try_start_local_daemon() {
                                let _ = evt_tx.send(WorkerEvent::Status(
                                    "Started soundmaster-daemon; connecting...".to_string(),
                                ));
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                *client = try_connect(evt_tx).await;
                            }
                        }
                        WorkerRequest::Command(cmd) => {
                            if let Some(c) = client.as_mut() {
                                let is_input_query = matches!(cmd, IpcCommand::GetInputDevices);
                                match c.send_command(cmd).await {
                                    Ok(IpcResponse::Devices(devs)) => {
                                        if is_input_query {
                                            let _ = evt_tx.send(WorkerEvent::InputDevices(devs));
                                        } else {
                                            let _ = evt_tx.send(WorkerEvent::Devices(devs));
                                        }
                                    }
                                    Ok(IpcResponse::Profile(prof)) => {
                                        let _ = evt_tx.send(WorkerEvent::Profile(prof));
                                    }
                                    Ok(IpcResponse::Telemetry(tel)) => {
                                        let _ = evt_tx.send(WorkerEvent::Telemetry(tel));
                                    }
                                    Ok(IpcResponse::Visualizer(viz)) => {
                                        let _ = evt_tx.send(WorkerEvent::Visualizer(viz));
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
                                        *client = None;
                                        let _ =
                                            evt_tx.send(WorkerEvent::Disconnected(err.to_string()));
                                    }
                                }
                            }
                        }
                    }
                }

                let mut client = try_connect(&evt_tx).await;
                if client.is_none() && try_start_local_daemon() {
                    let _ = evt_tx.send(WorkerEvent::Status(
                        "Starting local soundmaster-daemon...".to_string(),
                    ));
                    tokio::time::sleep(Duration::from_millis(550)).await;
                    client = try_connect(&evt_tx).await;
                }
                let mut last_status = Instant::now();
                let mut last_device_gen: u64 = 0;
                let mut viz_tick = tokio::time::interval(Duration::from_millis(50));
                viz_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    while let Ok(req) = req_rx.try_recv() {
                        handle_request(req, &mut client, &evt_tx).await;
                    }

                    if !window_visible.load(Ordering::Relaxed) {
                        // Zero periodic wakeups while minimized to the system tray.
                        tokio::select! {
                            biased;
                            maybe_req = req_rx.recv() => {
                                match maybe_req {
                                    Some(req) => handle_request(req, &mut client, &evt_tx).await,
                                    None => break,
                                }
                            }
                            () = vis_notify.notified() => {}
                        }
                        continue;
                    }

                    tokio::select! {
                        biased;
                        maybe_req = req_rx.recv() => {
                            match maybe_req {
                                Some(req) => handle_request(req, &mut client, &evt_tx).await,
                                None => break,
                            }
                        }
                        () = vis_notify.notified() => {}
                        _ = viz_tick.tick() => {
                            if let Some(c) = client.as_mut() {
                                match c.send_command(IpcCommand::GetTelemetry).await {
                                    Ok(IpcResponse::Telemetry(tel)) => {
                                        let _ = evt_tx.send(WorkerEvent::Telemetry(tel));
                                    }
                                    Err(err) => {
                                        client = None;
                                        let _ = evt_tx
                                            .send(WorkerEvent::Disconnected(err.to_string()));
                                        continue;
                                    }
                                    _ => {}
                                }
                                match c.send_command(IpcCommand::GetVisualizer).await {
                                    Ok(IpcResponse::Visualizer(viz)) => {
                                        let _ = evt_tx.send(WorkerEvent::Visualizer(viz));
                                    }
                                    Err(err) => {
                                        client = None;
                                        let _ = evt_tx
                                            .send(WorkerEvent::Disconnected(err.to_string()));
                                        continue;
                                    }
                                    _ => {}
                                }
                                if last_status.elapsed() >= Duration::from_millis(250) {
                                    last_status = Instant::now();
                                    if let Ok(IpcResponse::Status(st)) =
                                        c.send_command(IpcCommand::GetStatus).await
                                    {
                                        let gen_now = st.device_generation;
                                        let _ = evt_tx.send(WorkerEvent::EngineStatus(st));
                                        if last_device_gen != 0 && gen_now != last_device_gen {
                                            if let Ok(IpcResponse::Devices(devs)) =
                                                c.send_command(IpcCommand::GetDevices).await
                                            {
                                                let _ = evt_tx.send(WorkerEvent::Devices(devs));
                                            }
                                            if let Ok(IpcResponse::Devices(inputs)) =
                                                c.send_command(IpcCommand::GetInputDevices).await
                                            {
                                                let _ =
                                                    evt_tx.send(WorkerEvent::InputDevices(inputs));
                                            }
                                        }
                                        if gen_now != 0 {
                                            last_device_gen = gen_now;
                                        }
                                    }
                                }
                            }
                        }
                    }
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

struct TrayInitOutcome {
    state: Option<TrayState>,
    available: bool,
    status_note: String,
}

#[cfg(target_os = "linux")]
fn linux_has_status_notifier_host() -> Option<bool> {
    // Query D-Bus for an active StatusNotifierHost (KDE Plasma, AppIndicator GNOME extension, Waybar, etc.).
    let output = std::process::Command::new("busctl")
        .args([
            "--user",
            "get-property",
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
            "IsStatusNotifierHostRegistered",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return Some(false);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(stdout.contains("true"))
}

fn initialize_tray(disable_tray: bool) -> TrayInitOutcome {
    if disable_tray {
        return TrayInitOutcome {
            state: None,
            available: false,
            status_note: "System tray disabled (--no-tray / SOUNDMASTER_NO_TRAY). Closing the window exits the UI while soundmaster-daemon keeps running in the background.".to_string(),
        };
    }

    #[cfg(target_os = "linux")]
    if linux_has_status_notifier_host() == Some(false) {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let hint = if desktop.to_ascii_lowercase().contains("gnome") {
            " On GNOME, install the AppIndicator extension for tray support."
        } else {
            ""
        };
        tracing::info!(
            desktop = %desktop,
            "No StatusNotifier/AppIndicator tray host registered; enabling close-exits-UI fallback"
        );
        return TrayInitOutcome {
            state: None,
            available: false,
            status_note: format!(
                "No system tray (StatusNotifier/AppIndicator) detected in this Linux session. Closing this window exits the UI while soundmaster-daemon continues routing audio in the background.{hint}"
            ),
        };
    }

    if let Some(state) = TrayState::try_new() {
        TrayInitOutcome {
            state: Some(state),
            available: true,
            status_note: "Closing the window minimizes SoundMaster to the system tray (~0% CPU) while audio routing continues uninterrupted.".to_string(),
        }
    } else {
        tracing::warn!(
            "System tray unavailable; closing window will exit UI while daemon keeps running"
        );
        TrayInitOutcome {
            state: None,
            available: false,
            status_note: "System tray integration is unavailable in this desktop environment. Closing this window exits the UI while soundmaster-daemon continues routing audio in the background.".to_string(),
        }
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

fn device_type_to_int(dt: DeviceType) -> i32 {
    match dt {
        DeviceType::Speakers => 0,
        DeviceType::Headphones => 1,
        DeviceType::Hdmi => 2,
        DeviceType::Bluetooth => 3,
        DeviceType::UsbDac => 4,
        DeviceType::Virtual => 5,
        DeviceType::Unknown => 6,
    }
}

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

fn sample_rate_to_index(sr: u32) -> i32 {
    match sr {
        ..=44_100 => 0,
        44_101..=48_000 => 1,
        _ => 2,
    }
}

fn block_size_to_index(bs: u32) -> i32 {
    match bs {
        ..=256 => 0,
        257..=480 => 1,
        481..=512 => 2,
        _ => 3,
    }
}

#[allow(clippy::struct_excessive_bools)]
struct UiState {
    ipc_tx: UnboundedSender<WorkerRequest>,
    connected: bool,
    backend_name: String,
    sample_rate: u32,
    status_line: String,
    devices: Vec<DeviceInfo>,
    input_devices: Vec<DeviceInfo>,
    selected_calibration_input: usize,
    profile: EngineProfile,
    telemetry: Vec<BusTelemetry>,
    engine_status: EngineStatus,
    saved_profiles: Vec<String>,
    selected_eq_bus: usize,
    selected_eq_band: usize,
    active_view: i32,
    sidebar_collapsed: bool,
    save_name_input: String,
    master_gain_db: f32,
    limiter_enabled: bool,
    peak_hold: Vec<(f32, Instant)>,
    // Rolling visualization buffers
    wave_upper: VecDeque<f32>,
    wave_lower: VecDeque<f32>,
    spectrum_smooth: [f32; SPECTRUM_BARS],
    latency_history: VecDeque<f32>,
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
    input_name_model: Rc<VecModel<SharedString>>,
    saved_profile_model: Rc<VecModel<SharedString>>,
    spectrum_model: Rc<VecModel<f32>>,
}

impl UiState {
    fn new(ipc_tx: UnboundedSender<WorkerRequest>, ui: &MainWindow) -> Self {
        let bus_model = Rc::new(VecModel::default());
        let eq_model = Rc::new(VecModel::default());
        let route_model = Rc::new(VecModel::default());
        let label_model = Rc::new(VecModel::default());
        let device_model = Rc::new(VecModel::default());
        let device_name_model = Rc::new(VecModel::default());
        let input_name_model = Rc::new(VecModel::from(vec![SharedString::from(
            "Default Mic / Input",
        )]));
        let saved_profile_model = Rc::new(VecModel::default());
        let spectrum_model = Rc::new(VecModel::from(vec![0.12_f32; SPECTRUM_BARS]));

        ui.set_bus_strips(ModelRc::from(bus_model.clone()));
        ui.set_eq_bands(ModelRc::from(eq_model.clone()));
        ui.set_route_cells(ModelRc::from(route_model.clone()));
        ui.set_bus_labels(ModelRc::from(label_model.clone()));
        ui.set_devices(ModelRc::from(device_model.clone()));
        ui.set_device_names(ModelRc::from(device_name_model.clone()));
        ui.set_input_device_names(ModelRc::from(input_name_model.clone()));
        ui.set_saved_profiles(ModelRc::from(saved_profile_model.clone()));
        ui.set_spectrum_bars(ModelRc::from(spectrum_model.clone()));

        // Seed initial aesthetic waveform envelope so top banner looks crisp on first frame
        let mut wave_upper = VecDeque::with_capacity(WAVEFORM_HISTORY);
        let mut wave_lower = VecDeque::with_capacity(WAVEFORM_HISTORY);
        for i in 0..WAVEFORM_HISTORY {
            let t = i as f32 / WAVEFORM_HISTORY as f32;
            let u = 0.22
                + 0.26 * (t * 9.5).sin().abs()
                + 0.16 * (t * 23.0 + 0.7).cos().abs()
                + 0.10 * (t * 47.0).sin().abs();
            let l = 0.16 + 0.20 * (t * 7.2 + 1.4).sin().abs() + 0.14 * (t * 19.0).cos().abs();
            wave_upper.push_back(u.clamp(0.06, 0.92));
            wave_lower.push_back(l.clamp(0.05, 0.80));
        }

        let mut latency_history = VecDeque::with_capacity(LATENCY_HISTORY);
        for i in 0..LATENCY_HISTORY {
            let t = i as f32 * 0.35;
            latency_history.push_back(10.0 + 0.45 * t.sin() + 0.25 * (t * 2.1).cos());
        }

        let mut spectrum_smooth = [0.10_f32; SPECTRUM_BARS];
        for (i, slot) in spectrum_smooth.iter_mut().enumerate() {
            let x = i as f32 / (SPECTRUM_BARS - 1) as f32;
            let bell = (-((x - 0.45) * 2.6).powi(2)).exp();
            *slot = (0.08 + 0.42 * bell * (0.65 + 0.35 * (x * 19.0).sin().abs())).clamp(0.05, 0.85);
        }

        Self {
            ipc_tx,
            connected: false,
            backend_name: "standalone-preview".to_string(),
            sample_rate: 48_000,
            status_line: "Connecting to soundmaster-daemon...".to_string(),
            devices: Vec::new(),
            input_devices: Vec::new(),
            selected_calibration_input: 0,
            profile: EngineProfile::default_profile(),
            telemetry: Vec::new(),
            engine_status: EngineStatus::default(),
            saved_profiles: vec!["default".to_string()],
            selected_eq_bus: 0,
            selected_eq_band: 0,
            active_view: 0,
            sidebar_collapsed: false,
            save_name_input: "default".to_string(),
            master_gain_db: 0.0,
            limiter_enabled: true,
            peak_hold: Vec::new(),
            wave_upper,
            wave_lower,
            spectrum_smooth,
            latency_history,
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
            input_name_model,
            saved_profile_model,
            spectrum_model,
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
                measured_latency_ms: 0.0,
                auto_align_delay_ms: 0.0,
                dropped_frames: 0,
                sync_locked: false,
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
            WorkerEvent::InputDevices(inputs) => {
                self.input_devices = inputs;
                if self.selected_calibration_input > self.input_devices.len() {
                    self.selected_calibration_input = 0;
                }
                self.chrome_dirty = true;
            }
            WorkerEvent::Profile(prof) => {
                self.save_name_input.clone_from(&prof.name);
                self.sample_rate = prof.sample_rate;
                self.master_gain_db = prof.master_gain_db;
                self.limiter_enabled = prof.limiter_enabled;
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
                self.update_latency_history();
            }
            WorkerEvent::Visualizer(viz) => {
                self.apply_visualizer_frame(&viz);
            }
            WorkerEvent::EngineStatus(st) => {
                let was_calibrating = self.engine_status.calibration_active;
                self.engine_status = st;
                self.status_dirty = true;
                if was_calibrating && !self.engine_status.calibration_active {
                    self.send_cmd(IpcCommand::GetProfile);
                }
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

    fn apply_visualizer_frame(&mut self, viz: &VisualizerData) {
        for (&u, &l) in viz.wave_upper.iter().zip(viz.wave_lower.iter()) {
            if self.wave_upper.len() >= WAVEFORM_HISTORY {
                self.wave_upper.pop_front();
            }
            if self.wave_lower.len() >= WAVEFORM_HISTORY {
                self.wave_lower.pop_front();
            }
            self.wave_upper.push_back(u.clamp(0.02, 0.98));
            self.wave_lower.push_back(l.clamp(0.02, 0.98));
        }

        for (i, slot) in self.spectrum_smooth.iter_mut().enumerate() {
            let target = viz.spectrum.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let alpha = if target > *slot { 0.55 } else { 0.22 };
            *slot += (target - *slot) * alpha;
        }
    }

    fn update_latency_history(&mut self) {
        // Update latency rolling sparkline from live sink telemetry when available
        let max_measured = self
            .telemetry
            .iter()
            .map(|t| t.measured_latency_ms)
            .fold(0.0_f32, f32::max);
        let est_latency = if max_measured > 0.1 {
            max_measured
        } else {
            (self.profile.block_size as f32 / self.sample_rate.max(1) as f32) * 1000.0
        };
        if self.latency_history.len() >= LATENCY_HISTORY {
            self.latency_history.pop_front();
        }
        self.latency_history.push_back(est_latency);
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

fn eq_curve_paths(
    bands: &[EqBandParams],
    sample_rate: f32,
    db_range: f32,
    num_pts: usize,
) -> (SharedString, SharedString) {
    let coeffs: Vec<BiquadCoeffs> = bands.iter().map(|b| b.to_coeffs(sample_rate)).collect();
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
        let y =
            500.0 - (f64::from(total_db.clamp(-db_range, db_range)) / f64::from(db_range)) * 500.0;
        if i == 0 {
            let _ = write!(path, "M {x:.1} {y:.1}");
        } else {
            let _ = write!(path, " L {x:.1} {y:.1}");
        }
    }
    let mut fill = path.clone();
    fill.push_str(" L 1000.0 1000.0 L 0.0 1000.0 Z");
    (SharedString::from(path), SharedString::from(fill))
}

fn mini_eq_nodes(bands: &[EqBandParams], db_range: f32) -> ModelRc<MiniEqNode> {
    let log_min = 20.0_f32.log10();
    let log_span = 20_000.0_f32.log10() - log_min;
    let nodes: Vec<MiniEqNode> = bands
        .iter()
        .map(|b| {
            let x =
                ((b.freq_hz.clamp(20.0, 20_000.0).log10() - log_min) / log_span).clamp(0.0, 1.0);
            let y = ((db_range - b.gain_db.clamp(-db_range, db_range)) / (2.0 * db_range))
                .clamp(0.0, 1.0);
            MiniEqNode {
                x,
                y,
                enabled: b.enabled,
            }
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(nodes)))
}

fn latency_sparkline_paths(history: &VecDeque<f32>) -> (SharedString, SharedString) {
    if history.len() < 2 {
        return (SharedString::default(), SharedString::default());
    }
    let mut min_v = f32::MAX;
    let mut max_v = f32::MIN;
    for &v in history {
        min_v = min_v.min(v);
        max_v = max_v.max(v);
    }
    let span = (max_v - min_v).max(2.0);
    let mid = (min_v + max_v) * 0.5;
    let lo = mid - span * 0.65;
    let hi = mid + span * 0.65;

    let mut path = String::with_capacity(history.len() * 18);
    let n = history.len();
    for (i, &v) in history.iter().enumerate() {
        let x = (i as f32 / (n - 1) as f32) * 1000.0;
        let norm = ((v - lo) / (hi - lo)).clamp(0.08, 0.92);
        let y = (1.0 - norm) * 1000.0;
        if i == 0 {
            let _ = write!(path, "M {x:.1} {y:.1}");
        } else {
            let _ = write!(path, " L {x:.1} {y:.1}");
        }
    }
    let mut fill = path.clone();
    fill.push_str(" L 1000.0 1000.0 L 0.0 1000.0 Z");
    (SharedString::from(path), SharedString::from(fill))
}

#[inline]
fn blend_pixel(buf: &mut [Rgba8Pixel], idx: usize, r: u8, g: u8, b: u8, a: f32) {
    let alpha = a.clamp(0.0, 1.0);
    let dst = buf[idx];
    let inv = 1.0 - alpha;
    buf[idx] = Rgba8Pixel {
        r: (f32::from(r) * alpha + f32::from(dst.r) * inv).min(255.0) as u8,
        g: (f32::from(g) * alpha + f32::from(dst.g) * inv).min(255.0) as u8,
        b: (f32::from(b) * alpha + f32::from(dst.b) * inv).min(255.0) as u8,
        a: (alpha * 255.0 + f32::from(dst.a) * inv).min(255.0) as u8,
    };
}

/// Render the iconic dual-layer emerald (upper) + warm golden-amber (lower) audio waveform
/// into a crisp GPU-friendly `slint::Image`.
fn render_waveform_image(upper: &VecDeque<f32>, lower: &VecDeque<f32>) -> Image {
    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(WAVE_IMG_W, WAVE_IMG_H);
    let pixels = pixel_buf.make_mut_slice();
    let w = WAVE_IMG_W as usize;
    let h = WAVE_IMG_H as usize;

    // Subtle dark horizontal center baseline
    let mid_y = (h as f32) * 0.56;
    for x in 0..w {
        let idx = (mid_y as usize).min(h - 1) * w + x;
        pixels[idx] = Rgba8Pixel {
            r: 26,
            g: 52,
            b: 56,
            a: 110,
        };
    }

    let n_u = upper.len().max(2);
    let n_l = lower.len().max(2);

    for x in 0..w {
        let tx = x as f32 / (w - 1) as f32;
        // Soft edge fade at left and right ends
        let edge_fade = (tx * 16.0).min(1.0) * ((1.0 - tx) * 16.0).min(1.0);

        // Interpolate upper emerald envelope directly from captured peak slices
        let fu = tx * (n_u - 1) as f32;
        let iu = (fu as usize).min(n_u - 2);
        let frac_u = fu - iu as f32;
        let base_u = upper[iu] * (1.0 - frac_u) + upper[iu + 1] * frac_u;
        let amp_u = (base_u * edge_fade).clamp(0.02, 0.96);

        let top_y = ((mid_y - amp_u * (mid_y - 3.0)) as isize).clamp(1, (h - 2) as isize) as usize;
        let base_u_y = mid_y as usize;

        // Fill emerald body under top ridge
        for y in top_y..=base_u_y {
            let depth = (y - top_y) as f32 / (base_u_y.saturating_sub(top_y).max(1)) as f32;
            let a = (0.48 * (1.0 - depth * 0.78) * edge_fade).clamp(0.0, 0.55);
            blend_pixel(pixels, y * w + x, 24, 212, 152, a);
        }
        // Bright emerald crest highlight
        blend_pixel(pixels, top_y * w + x, 72, 248, 190, 0.92 * edge_fade);
        if top_y + 1 < h {
            blend_pixel(pixels, (top_y + 1) * w + x, 36, 226, 162, 0.65 * edge_fade);
        }

        // Interpolate lower golden-amber envelope directly from captured troughs
        let fl = tx * (n_l - 1) as f32;
        let il = (fl as usize).min(n_l - 2);
        let frac_l = fl - il as f32;
        let base_l = lower[il] * (1.0 - frac_l) + lower[il + 1] * frac_l;
        let amp_l = (base_l * edge_fade).clamp(0.02, 0.92);

        let ridge_l = ((h as f32 * 0.78) - amp_l * (h as f32 * 0.42))
            .clamp(mid_y * 0.55, (h - 3) as f32) as usize;
        let bot_y = h - 2;

        // Fill golden-amber body
        for y in ridge_l..=bot_y {
            let depth = (y - ridge_l) as f32 / (bot_y.saturating_sub(ridge_l).max(1)) as f32;
            let a = (0.50 * (1.0 - depth * 0.72) * edge_fade).clamp(0.0, 0.58);
            blend_pixel(pixels, y * w + x, 245, 178, 48, a);
        }
        // Bright gold crest highlight
        blend_pixel(pixels, ridge_l * w + x, 255, 208, 86, 0.92 * edge_fade);
        if ridge_l + 1 < h {
            blend_pixel(
                pixels,
                (ridge_l + 1) * w + x,
                245,
                174,
                48,
                0.65 * edge_fade,
            );
        }
    }

    Image::from_rgba8(pixel_buf)
}

struct ChromeSnapshot {
    connected: bool,
    backend_name: SharedString,
    sample_rate_text: SharedString,
    sample_rate_index: i32,
    buffer_size_index: i32,
    latency_preset_index: i32,
    status_line: SharedString,
    section_title: SharedString,
    active_view: i32,
    sidebar_collapsed: bool,
    master_gain_db: f32,
    limiter_enabled: bool,
    save_name_input: SharedString,
    profile_name: SharedString,
    active_profile_index: i32,
    bus_count: i32,
    bus_labels: Vec<SharedString>,
    devices: Vec<DeviceEntry>,
    device_names: Vec<SharedString>,
    input_device_names: Vec<SharedString>,
    selected_calibration_input: i32,
    saved_profiles: Vec<SharedString>,
    label_model: Rc<VecModel<SharedString>>,
    device_model: Rc<VecModel<DeviceEntry>>,
    device_name_model: Rc<VecModel<SharedString>>,
    input_name_model: Rc<VecModel<SharedString>>,
    saved_profile_model: Rc<VecModel<SharedString>>,
}

struct StatusSnapshot {
    signal_path: i32,
    test_tone_active: bool,
    calibration_active: bool,
    calibration_status: SharedString,
    capture_device_name: SharedString,
    capture_mode: SharedString,
    intercepting_default: bool,
    previous_default_device: SharedString,
    capture_frames: i32,
    non_silent_frames: i32,
    active_sinks: i32,
    render_frames: i32,
    last_error: SharedString,
    negotiated_latency_text: SharedString,
    virtual_sink_status: SharedString,
    permission_warning: SharedString,
    realtime_active: bool,
    realtime_policy: SharedString,
    scheduling_warning: SharedString,
    callback_overruns: i32,
    xruns: i32,
    capture_ring_drops: i32,
    render_underruns: i32,
    worst_callback_us: i32,
}

struct VisualizerSnapshot {
    waveform_image: Image,
    spectrum: Vec<f32>,
    spectrum_model: Rc<VecModel<f32>>,
    latency_text: SharedString,
    latency_sparkline: SharedString,
    latency_sparkline_fill: SharedString,
}

struct EqSnapshot {
    selected_bus: i32,
    selected_band: i32,
    bands: Vec<EqBandData>,
    curve: SharedString,
    curve_fill: SharedString,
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
        1 => "Routing Matrix",
        2 => "Device Manager",
        3 => "Parametric EQ",
        4 => "Settings",
        5 => "About",
        _ => "Mixer",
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
            sample_rate: d.sample_rate as i32,
            is_default: d.is_default,
            device_type: device_type_to_int(d.device_type),
        })
        .collect();

    let mut device_names = Vec::with_capacity(st.devices.len() + 1);
    device_names.push(SharedString::from("Unassigned"));
    for d in &st.devices {
        device_names.push(SharedString::from(d.name.as_str()));
    }

    let mut input_device_names = Vec::with_capacity(st.input_devices.len() + 1);
    input_device_names.push(SharedString::from("Default Mic / Input"));
    for d in &st.input_devices {
        input_device_names.push(SharedString::from(d.name.as_str()));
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
        sample_rate_index: sample_rate_to_index(st.sample_rate),
        buffer_size_index: block_size_to_index(st.profile.block_size),
        latency_preset_index: match st.profile.latency_preset {
            None => 0,
            Some(LatencyPreset::Safe) => 1,
            Some(LatencyPreset::LowLatency) => 2,
            Some(LatencyPreset::ProAudio) => 3,
        },
        status_line: SharedString::from(st.status_line.as_str()),
        section_title: SharedString::from(section_title),
        active_view: st.active_view,
        sidebar_collapsed: st.sidebar_collapsed,
        master_gain_db: st.master_gain_db,
        limiter_enabled: st.limiter_enabled,
        save_name_input: SharedString::from(st.save_name_input.as_str()),
        profile_name: SharedString::from(st.profile.name.as_str()),
        active_profile_index,
        bus_count: to_i32(st.profile.buses.len()),
        bus_labels,
        devices,
        device_names,
        input_device_names,
        selected_calibration_input: to_i32(st.selected_calibration_input),
        saved_profiles,
        label_model: st.label_model.clone(),
        device_model: st.device_model.clone(),
        device_name_model: st.device_name_model.clone(),
        input_name_model: st.input_name_model.clone(),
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
    let negotiated_rate = if es.negotiated_sample_rate > 0 {
        es.negotiated_sample_rate
    } else {
        st.sample_rate
    };
    let negotiated_quantum = if es.negotiated_quantum > 0 {
        es.negotiated_quantum
    } else {
        st.profile.block_size
    };
    let period_ms = if es.negotiated_latency_us > 0 {
        es.negotiated_latency_us as f32 / 1000.0
    } else if negotiated_rate > 0 {
        (negotiated_quantum as f32 / negotiated_rate as f32) * 1000.0
    } else {
        0.0
    };
    let negotiated_latency_text = if es.measured_pipeline_latency_us > 0 {
        let pipeline_ms = es.measured_pipeline_latency_us as f32 / 1000.0;
        SharedString::from(format!(
            "{} kHz · {negotiated_quantum} f ({period_ms:.1} ms period · {pipeline_ms:.1} ms est.)",
            negotiated_rate / 1000
        ))
    } else {
        SharedString::from(format!(
            "{} kHz · {negotiated_quantum} f ({period_ms:.1} ms period)",
            negotiated_rate / 1000
        ))
    };
    let realtime_policy = if es.realtime_policy.is_empty() {
        "Unknown"
    } else {
        es.realtime_policy.as_str()
    };
    let virtual_sink_status = if es.virtual_sink_status.is_empty() {
        format!("{} ({})", es.capture_device_name, es.capture_mode)
    } else {
        es.virtual_sink_status.clone()
    };
    Some(StatusSnapshot {
        signal_path,
        test_tone_active: es.test_tone_active,
        calibration_active: es.calibration_active,
        calibration_status: SharedString::from(es.calibration_status.as_str()),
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
        negotiated_latency_text,
        virtual_sink_status: SharedString::from(virtual_sink_status),
        permission_warning: SharedString::from(es.permission_warning.as_deref().unwrap_or("")),
        realtime_active: es.realtime_active,
        realtime_policy: SharedString::from(realtime_policy),
        scheduling_warning: SharedString::from(es.scheduling_warning.as_deref().unwrap_or("")),
        callback_overruns: es.callback_overruns.min(i32::MAX as u64) as i32,
        xruns: es.xruns.min(i32::MAX as u64) as i32,
        capture_ring_drops: es.capture_ring_drops.min(i32::MAX as u64) as i32,
        render_underruns: es.render_underruns.min(i32::MAX as u64) as i32,
        worst_callback_us: es.worst_callback_us.min(i32::MAX as u64) as i32,
    })
}

fn extract_telemetry(
    st: &mut UiState,
    now: Instant,
) -> (Vec<BusStripData>, Rc<VecModel<BusStripData>>) {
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
        let (device_name, device_type, max_channels) = match selected_dev {
            Some(i) => (
                SharedString::from(st.devices[i].name.as_str()),
                device_type_to_int(st.devices[i].device_type),
                st.devices[i].channels.clamp(1, 8),
            ),
            None => (SharedString::from("Unassigned"), 6, 2),
        };
        let delay_samples = if st.connected {
            tel.delay_samples as i32
        } else {
            ((bus.delay_ms * 0.001) * st.sample_rate as f32).round() as i32
        };

        let route_l = bus.routes.iter().any(|r| r.source == InputChannel::Left);
        let route_r = bus.routes.iter().any(|r| r.source == InputChannel::Right);
        let route_lr = bus.routes.iter().any(|r| r.source == InputChannel::MonoSum);
        let route_diff = bus
            .routes
            .iter()
            .any(|r| r.source == InputChannel::Difference);
        let route_sub = bus.routes.iter().any(|r| r.source == InputChannel::SubSum);

        let (mini_eq_curve, mini_eq_fill) =
            eq_curve_paths(&bus.eq_bands, st.sample_rate as f32, 15.0, 64);
        let mini_nodes = mini_eq_nodes(&bus.eq_bands, 15.0);

        strips.push(BusStripData {
            bus_index: to_i32(bus.bus_index),
            label: SharedString::from(bus.label.as_str()),
            device_id: SharedString::from(bus.device_id.as_str()),
            device_name,
            device_type,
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
            route_l,
            route_r,
            route_lr,
            route_diff,
            route_sub,
            mini_eq_curve,
            mini_eq_fill,
            mini_eq_nodes: mini_nodes,
            auto_sync: bus.auto_sync,
            auto_align: bus.auto_align,
            measured_latency_ms: tel.measured_latency_ms,
            auto_align_delay_ms: tel.auto_align_delay_ms,
            sync_locked: tel.sync_locked,
            dropped_frames: tel.dropped_frames.min(i32::MAX as u64) as i32,
            exclusive_mode: bus.exclusive_mode,
        });
    }
    (strips, st.bus_model.clone())
}

fn extract_visualizers(st: &UiState) -> VisualizerSnapshot {
    let waveform_image = render_waveform_image(&st.wave_upper, &st.wave_lower);
    let latest_lat = st.latency_history.back().copied().unwrap_or(10.0);
    let latency_text = SharedString::from(format!("{latest_lat:.1} ms"));
    let (latency_sparkline, latency_sparkline_fill) = latency_sparkline_paths(&st.latency_history);

    VisualizerSnapshot {
        waveform_image,
        spectrum: st.spectrum_smooth.to_vec(),
        spectrum_model: st.spectrum_model.clone(),
        latency_text,
        latency_sparkline,
        latency_sparkline_fill,
    }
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
            let x =
                ((b.freq_hz.clamp(20.0, 20_000.0).log10() - log_min) / log_span).clamp(0.0, 1.0);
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

    let (curve, curve_fill) = eq_curve_paths(bands_slice, st.sample_rate as f32, 24.0, 200);
    Some(EqSnapshot {
        selected_bus: to_i32(bus_idx),
        selected_band: to_i32(st.selected_eq_band),
        bands,
        curve,
        curve_fill,
        eq_model: st.eq_model.clone(),
    })
}

fn push_all(ui: &MainWindow) {
    let now = Instant::now();

    let extracted = with_state(|st| {
        (
            extract_chrome(st),
            extract_status(st),
            extract_telemetry(st, now),
            extract_visualizers(st),
            extract_routing(st),
            extract_eq(st),
        )
    });

    let Some((chrome, engine_status, (strips, bus_model), viz, routing, eq)) = extracted else {
        return;
    };

    if let Some(c) = chrome {
        ui.set_connected(c.connected);
        ui.set_backend_name(c.backend_name);
        ui.set_sample_rate_text(c.sample_rate_text);
        ui.set_sample_rate_index(c.sample_rate_index);
        ui.set_buffer_size_index(c.buffer_size_index);
        ui.set_latency_preset_index(c.latency_preset_index);
        ui.set_status_line(c.status_line);
        ui.set_section_title(c.section_title);
        ui.set_active_view(c.active_view);
        ui.set_sidebar_collapsed(c.sidebar_collapsed);
        ui.set_master_gain_db(c.master_gain_db);
        ui.set_limiter_enabled(c.limiter_enabled);
        ui.set_save_name_input(c.save_name_input);
        ui.set_profile_name(c.profile_name);
        ui.set_active_profile_index(c.active_profile_index);
        ui.set_bus_count(c.bus_count);
        ui.set_selected_calibration_input(c.selected_calibration_input);
        sync_vec_model(&c.label_model, c.bus_labels);
        sync_vec_model(&c.device_model, c.devices);
        sync_vec_model(&c.device_name_model, c.device_names);
        sync_vec_model(&c.input_name_model, c.input_device_names);
        sync_vec_model(&c.saved_profile_model, c.saved_profiles);
    }

    if let Some(es) = engine_status {
        ui.set_signal_path(es.signal_path);
        ui.set_test_tone_active(es.test_tone_active);
        ui.set_calibration_active(es.calibration_active);
        ui.set_calibration_status(es.calibration_status);
        ui.set_capture_device_name(es.capture_device_name);
        ui.set_capture_mode(es.capture_mode);
        ui.set_intercepting_default(es.intercepting_default);
        ui.set_previous_default_device(es.previous_default_device);
        ui.set_capture_frames(es.capture_frames);
        ui.set_non_silent_frames(es.non_silent_frames);
        ui.set_active_sinks(es.active_sinks);
        ui.set_render_frames(es.render_frames);
        ui.set_last_error(es.last_error);
        ui.set_negotiated_latency_text(es.negotiated_latency_text);
        ui.set_virtual_sink_status(es.virtual_sink_status);
        ui.set_permission_warning(es.permission_warning);
        ui.set_realtime_active(es.realtime_active);
        ui.set_realtime_policy(es.realtime_policy);
        ui.set_scheduling_warning(es.scheduling_warning);
        ui.set_callback_overruns(es.callback_overruns);
        ui.set_xruns(es.xruns);
        ui.set_capture_ring_drops(es.capture_ring_drops);
        ui.set_render_underruns(es.render_underruns);
        ui.set_worst_callback_us(es.worst_callback_us);
    }

    sync_vec_model(&bus_model, strips);

    ui.set_waveform_image(viz.waveform_image);
    ui.set_latency_text(viz.latency_text);
    ui.set_latency_sparkline(viz.latency_sparkline);
    ui.set_latency_sparkline_fill(viz.latency_sparkline_fill);
    sync_vec_model(&viz.spectrum_model, viz.spectrum);

    if let Some((cells, route_model)) = routing {
        sync_vec_model(&route_model, cells);
    }

    if let Some(eq) = eq {
        ui.set_selected_eq_bus(eq.selected_bus);
        ui.set_selected_eq_band(eq.selected_band);
        ui.set_eq_curve(eq.curve);
        ui.set_eq_curve_fill(eq.curve_fill);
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

#[cfg(windows)]
fn win32_hwnd(window: &slint::Window) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let window_handle = window.window_handle();
    let handle = window_handle.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(windows::Win32::Foundation::HWND(
            win32.hwnd.get() as *mut core::ffi::c_void
        )),
        _ => None,
    }
}

/// Ensure frameless (`no-frame: true`) Windows windows retain `WS_MINIMIZEBOX` and
/// `WS_SYSMENU` so clicking the custom minimize button, clicking the taskbar icon,
/// or pressing `Win+Down` minimizes and restores the window natively.
#[cfg(windows)]
fn configure_frameless_window_styles(window: &slint::Window) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_MINIMIZEBOX, WS_SYSMENU,
    };

    let Some(hwnd) = win32_hwnd(window) else {
        return;
    };

    // SAFETY: `hwnd` is a live top-level Win32 window owned by Slint on the UI thread.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let desired = style | (WS_MINIMIZEBOX.0 as isize) | (WS_SYSMENU.0 as isize);
        if desired != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, desired);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

#[cfg(not(windows))]
fn configure_frameless_window_styles(_window: &slint::Window) {}

/// Minimize the window to the OS taskbar reliably across frameless Windows, X11, and Wayland.
fn minimize_window(window: &slint::Window) {
    #[cfg(windows)]
    {
        // Reset cached minimized flag first in case Windows restored the window without
        // toggling Slint's internal property back to `false`.
        window.set_minimized(false);
        window.set_minimized(true);

        if let Some(hwnd) = win32_hwnd(window) {
            use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MINIMIZE};
            // SAFETY: `hwnd` is a valid top-level window handle on the UI thread.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
    }

    #[cfg(not(windows))]
    {
        // On Wayland compositors (Mutter/KWin) and X11 WMs, avoid rapid false->true
        // toggling which some Wayland shells ignore.
        window.set_minimized(true);
    }
}

/// Restore the window from either hidden-to-tray or minimized-to-taskbar state.
fn restore_and_focus_window(win: &MainWindow) {
    win.window().set_minimized(false);
    let _ = win.show();
    configure_frameless_window_styles(win.window());

    #[cfg(windows)]
    if let Some(hwnd) = win32_hwnd(win.window()) {
        use windows::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        // SAFETY: `hwnd` is a valid top-level window handle on the UI thread.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn install_tray_timer(
    ui: &MainWindow,
    tray: Rc<RefCell<Option<TrayState>>>,
    show_signal: Option<ShowWindowSignal>,
    window_visible: Arc<AtomicBool>,
    vis_notify: Arc<Notify>,
    allow_quit: Arc<AtomicBool>,
) -> Timer {
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        if show_signal.as_ref().is_some_and(ShowWindowSignal::poll) {
            window_visible.store(true, Ordering::Relaxed);
            vis_notify.notify_one();
            if let Some(win) = weak.upgrade() {
                restore_and_focus_window(&win);
            }
        }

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
                vis_notify.notify_one();
                if let Some(win) = weak.upgrade() {
                    restore_and_focus_window(&win);
                }
            } else if event.id == refresh_id {
                with_state(|st| st.send_cmd(IpcCommand::GetDevices));
            } else if event.id == quit_id {
                allow_quit.store(true, Ordering::Relaxed);
                let _ = slint::quit_event_loop();
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let should_restore = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if should_restore {
                window_visible.store(true, Ordering::Relaxed);
                vis_notify.notify_one();
                if let Some(win) = weak.upgrade() {
                    restore_and_focus_window(&win);
                }
            }
        }
    });
    timer
}

fn wire_callbacks(ui: &MainWindow, allow_quit: &Arc<AtomicBool>) {
    let weak = ui.as_weak();
    ui.on_minimize_window(move || {
        if let Some(win) = weak.upgrade() {
            minimize_window(win.window());
        }
    });

    let weak = ui.as_weak();
    ui.on_refresh_devices(move || {
        with_state(|st| {
            st.send_cmd(IpcCommand::GetDevices);
            st.send_cmd(IpcCommand::GetInputDevices);
        });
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
    ui.on_set_start_with_system(move |enabled| {
        let prefs = UiPreferences::load();
        match set_ui_autostart(enabled, prefs.start_minimized) {
            Ok(()) => {
                let actual = is_ui_autostart_enabled();
                if let Some(win) = weak.upgrade() {
                    win.set_start_with_system(actual);
                }
                with_state(|st| {
                    st.status_line = if actual {
                        "SoundMaster UI will start automatically at sign-in".to_string()
                    } else {
                        "Disabled automatic UI launch at sign-in".to_string()
                    };
                    st.chrome_dirty = true;
                });
            }
            Err(err) => {
                tracing::warn!("failed to update UI autostart setting: {err:#}");
                with_state(|st| {
                    st.status_line = format!("Failed to update startup setting: {err}");
                    st.chrome_dirty = true;
                });
            }
        }
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_start_minimized(move |minimized| {
        let mut prefs = UiPreferences::load();
        prefs.start_minimized = minimized;
        if let Err(err) = prefs.save() {
            tracing::warn!("failed to save ui_settings.json: {err:#}");
        }
        if is_ui_autostart_enabled() {
            if let Err(err) = set_ui_autostart(true, minimized) {
                tracing::warn!("failed to sync autostart --minimized flag: {err:#}");
            }
        }
        if let Some(win) = weak.upgrade() {
            win.set_start_minimized(minimized);
        }
        with_state(|st| {
            st.status_line = if minimized {
                "UI will start minimized to the system tray until opened".to_string()
            } else {
                "UI will show its window immediately at launch".to_string()
            };
            st.chrome_dirty = true;
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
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
    ui.on_open_bus_eq(move |bus_idx| {
        with_state(|st| {
            if let Ok(bus_u) = usize::try_from(bus_idx) {
                if bus_u < st.profile.buses.len() {
                    st.selected_eq_bus = bus_u;
                    st.selected_eq_band = 0;
                }
            }
            st.active_view = 3;
            st.chrome_dirty = true;
            st.eq_dirty = true;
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

    let weak = ui.as_weak();
    ui.on_select_calibration_input(move |idx| {
        with_state(|st| {
            let idx_u = usize::try_from(idx).unwrap_or(0);
            st.selected_calibration_input = idx_u.min(st.input_devices.len());
            st.chrome_dirty = true;
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    ui.on_run_acoustic_calibration(|| {
        with_state(|st| {
            if st.engine_status.calibration_active {
                st.send_cmd(IpcCommand::CancelAcousticCalibration);
            } else {
                let input_device_id = st
                    .selected_calibration_input
                    .checked_sub(1)
                    .and_then(|i| st.input_devices.get(i))
                    .map(|d| d.id.clone());
                st.send_cmd(IpcCommand::StartAcousticCalibration { input_device_id });
            }
        });
    });

    ui.on_set_intercept(|enabled| {
        with_state(|st| st.send_cmd(IpcCommand::SetInterceptDefault { enabled }));
    });

    let weak = ui.as_weak();
    ui.on_set_latency_preset(move |idx| {
        let preset = match idx {
            1 => Some(LatencyPreset::Safe),
            2 => Some(LatencyPreset::LowLatency),
            3 => Some(LatencyPreset::ProAudio),
            _ => None,
        };
        with_state(|st| {
            st.profile.latency_preset = preset;
            if let Some(p) = preset {
                st.profile.block_size = p.block_size();
            }
            st.chrome_dirty = true;
            st.send_cmd(IpcCommand::SetLatencyPreset { preset });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_master_gain(move |gain_db| {
        with_state(|st| {
            let clamped = gain_db.clamp(-24.0, 12.0);
            st.master_gain_db = clamped;
            st.profile.master_gain_db = clamped;
            st.send_cmd(IpcCommand::SetMasterGain { gain_db: clamped });
            st.chrome_dirty = true;
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_limiter(move |enabled| {
        with_state(|st| {
            st.limiter_enabled = enabled;
            st.profile.limiter_enabled = enabled;
            st.send_cmd(IpcCommand::SetLimiter { enabled });
            st.chrome_dirty = true;
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_sample_rate(move |idx| {
        let sr = match idx {
            0 => 44_100,
            2 => 96_000,
            _ => 48_000,
        };
        with_state(|st| {
            st.sample_rate = sr;
            st.profile.sample_rate = sr;
            let bs = st.profile.block_size;
            st.chrome_dirty = true;
            st.send_cmd(IpcCommand::SetStreamConfig {
                sample_rate: sr,
                block_size: bs,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_buffer_size(move |idx| {
        let bs = match idx {
            0 => 256,
            2 => 512,
            3 => 1024,
            _ => 480,
        };
        with_state(|st| {
            st.profile.block_size = bs;
            let sr = st.profile.sample_rate;
            st.chrome_dirty = true;
            st.send_cmd(IpcCommand::SetStreamConfig {
                sample_rate: sr,
                block_size: bs,
            });
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_add_bus(move || {
        with_state(|st| {
            if st.profile.buses.len() < 16 {
                let idx = st.profile.buses.len();
                st.profile.buses.push(OutputBusProfile {
                    bus_index: idx,
                    label: format!("Channel {}", idx + 1),
                    device_id: String::new(),
                    device_channel: 0,
                    routes: vec![RouteConfig::new(InputChannel::MonoSum)],
                    eq_bands: OutputBusProfile::default_eq_bands(),
                    crossover_mode: CrossoverMode::Bypass,
                    crossover_order: CrossoverOrder::Lr4,
                    crossover_freq_hz: 80.0,
                    delay_ms: 0.0,
                    calibrated_os_latency_ms: 0.0,
                    auto_sync: false,
                    auto_align: false,
                    exclusive_mode: false,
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

    let weak = ui.as_weak();
    ui.on_remove_bus(move |bus_idx| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            // Protect the core 3 channels (0: Main L, 1: Main R, 2: Subwoofer)
            if bus_u < 3 || st.profile.buses.len() <= 3 || bus_u >= st.profile.buses.len() {
                return;
            }
            st.profile.buses.remove(bus_u);
            for (i, bus) in st.profile.buses.iter_mut().enumerate() {
                bus.bus_index = i;
            }
            if st.selected_eq_bus >= st.profile.buses.len() {
                st.selected_eq_bus = st.profile.buses.len().saturating_sub(1);
                st.selected_eq_band = 0;
            }
            if bus_u < st.peak_hold.len() {
                st.peak_hold.remove(bus_u);
            }
            st.chrome_dirty = true;
            st.routing_dirty = true;
            st.eq_dirty = true;
            st.send_cmd(IpcCommand::SetProfile(st.profile.clone()));
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_rename_bus(move |bus_idx, new_name| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let trimmed = new_name.trim();
            if trimmed.is_empty() {
                return;
            }
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.label = trimmed.to_owned();
                let config = bus.clone();
                st.chrome_dirty = true;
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
                .clamp(1, 8);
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
            let clamped = delay_ms.clamp(-2000.0, 2000.0);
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
    ui.on_set_auto_sync(move |bus_idx, enabled| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.auto_sync = enabled;
                st.send_cmd(IpcCommand::SetAutoSync {
                    bus_index: bus_u,
                    enabled,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_auto_align(move |bus_idx, enabled| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.auto_align = enabled;
                st.send_cmd(IpcCommand::SetAutoAlign {
                    bus_index: bus_u,
                    enabled,
                });
            }
        });
        if let Some(win) = weak.upgrade() {
            push_all(&win);
        }
    });

    let weak = ui.as_weak();
    ui.on_set_exclusive_mode(move |bus_idx, enabled| {
        with_state(|st| {
            let Ok(bus_u) = usize::try_from(bus_idx) else {
                return;
            };
            let target_dev = st
                .profile
                .buses
                .get(bus_u)
                .map(|b| b.device_id.clone())
                .unwrap_or_default();
            if let Some(bus) = st.profile.buses.get_mut(bus_u) {
                bus.exclusive_mode = enabled;
                if !target_dev.is_empty() {
                    for sibling in &mut st.profile.buses {
                        if sibling.device_id == target_dev {
                            sibling.exclusive_mode = enabled;
                        }
                    }
                }
                st.send_cmd(IpcCommand::SetExclusiveMode {
                    bus_index: bus_u,
                    enabled,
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

    let args: Vec<String> = std::env::args().collect();
    let force_minimized = args.iter().any(|a| a == "--minimized");
    let force_show = args.iter().any(|a| a == "--show");

    let Some(_instance_guard) = SingleInstanceGuard::acquire(r"Local\SoundMasterUi_v1")? else {
        if !force_minimized {
            ShowWindowSignal::notify_existing_instance();
        }
        tracing::info!(
            "Another instance of SoundMaster UI is already running; signaled existing window."
        );
        return Ok(());
    };

    let show_signal = ShowWindowSignal::create();
    let prefs = UiPreferences::load();
    let start_with_system = is_ui_autostart_enabled();

    let disable_tray = args.iter().any(|a| a == "--no-tray")
        || std::env::var("SOUNDMASTER_NO_TRAY")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));

    let ui = MainWindow::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_start_with_system(start_with_system);
    ui.set_start_minimized(prefs.start_minimized);

    let tray_outcome = initialize_tray(disable_tray);
    let tray_available = tray_outcome.available;
    ui.set_tray_available(tray_available);
    ui.set_tray_status_note(SharedString::from(tray_outcome.status_note));
    let tray = Rc::new(RefCell::new(tray_outcome.state));

    let should_start_hidden =
        tray_available && !force_show && (force_minimized || prefs.start_minimized);
    let window_visible = Arc::new(AtomicBool::new(!should_start_hidden));
    let vis_notify = Arc::new(Notify::new());
    let allow_quit = Arc::new(AtomicBool::new(false));

    let (ipc_tx, evt_rx) = spawn_ipc_worker(Arc::clone(&window_visible), Arc::clone(&vis_notify));

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(UiState::new(ipc_tx, &ui));
    });

    wire_callbacks(&ui, &allow_quit);
    push_all(&ui);
    spawn_event_forwarder(evt_rx, ui.as_weak());
    let _tray_timer = install_tray_timer(
        &ui,
        Rc::clone(&tray),
        show_signal,
        Arc::clone(&window_visible),
        Arc::clone(&vis_notify),
        Arc::clone(&allow_quit),
    );

    let vis_close = Arc::clone(&window_visible);
    let quit_close = Arc::clone(&allow_quit);
    ui.window().on_close_requested(move || {
        if !tray_available || quit_close.load(Ordering::Relaxed) {
            let _ = slint::quit_event_loop();
        } else {
            vis_close.store(false, Ordering::Relaxed);
        }
        CloseRequestResponse::HideWindow
    });

    if should_start_hidden {
        tracing::info!(
            "SoundMaster UI started minimized to system tray; click tray icon or shortcut to open."
        );
    } else {
        ui.show()?;
        configure_frameless_window_styles(ui.window());
    }
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn unix_show_window_signal_round_trips_and_cleans_up() {
        let sock_path = PathBuf::from(format!(
            "/tmp/soundmaster-ui-show-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);

        let sig = ShowWindowSignal::create_at(sock_path.clone()).expect("bind show signal");
        assert!(!sig.poll(), "no wakeups should be pending initially");

        ShowWindowSignal::notify_at(&sock_path);
        assert!(sig.poll(), "first poll after notify must return true");
        assert!(!sig.poll(), "subsequent poll must return false");

        drop(sig);
        assert!(
            !sock_path.exists(),
            "dropping ShowWindowSignal must clean up socket file"
        );
    }
}
