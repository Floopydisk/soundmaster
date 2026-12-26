//! Windows Service Control Manager (SCM), per-user Registry autostart,
//! and CLI mode parsing for `soundmaster-daemon`.

#[cfg(any(windows, target_os = "linux"))]
use anyhow::Context;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;

/// Registered Windows Service name (`SoundMasterAudio`).
pub const SERVICE_NAME: &str = "SoundMasterAudio";
/// Registered Linux `systemd --user` service unit name.
pub const SYSTEMD_UNIT_NAME: &str = "soundmaster-daemon.service";
/// Friendly Windows Service display name shown in `services.msc`.
pub const SERVICE_DISPLAY_NAME: &str = "SoundMaster Audio Engine";
/// Windows Service description text.
pub const SERVICE_DESCRIPTION: &str =
    "Low-latency virtual soundcard router, parametric EQ, crossover, and drift-lock DSP engine.";
/// Registry Run key path for non-elevated per-user autostart.
pub const AUTOSTART_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Registry Run value name for `soundmaster-daemon`.
pub const AUTOSTART_VALUE_NAME: &str = "SoundMasterDaemon";

/// Top-level action requested on the `soundmaster-daemon` command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAction {
    RunInteractive,
    RunService,
    InstallService,
    UninstallService,
    InstallAutostart,
    UninstallAutostart,
    PrintHelp,
}

/// Parsed CLI options for `soundmaster-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonCliOptions {
    pub action: DaemonAction,
    pub no_intercept: bool,
    pub self_test: bool,
    pub test_tone: bool,
    pub soak_test_secs: Option<u64>,
}

impl DaemonCliOptions {
    /// Parse command-line arguments (excluding program name if stripped or checking all args).
    pub fn parse<I, S>(args: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut action = DaemonAction::RunInteractive;
        let mut action_set = false;
        let mut no_intercept = false;
        let mut self_test = false;
        let mut test_tone = false;
        let mut soak_test_secs: Option<u64> = None;

        let mut set_action = |next: DaemonAction| -> Result<()> {
            if action_set && action != next {
                bail!("conflicting mode flags specified on command line");
            }
            action = next;
            action_set = true;
            Ok(())
        };

        for arg in args.into_iter().skip(1) {
            let s = arg.as_ref();
            if let Some(val) = s.strip_prefix("--soak-test=") {
                let secs: u64 = val
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --soak-test duration '{val}'"))?;
                if secs == 0 {
                    bail!("--soak-test duration must be at least 1 second");
                }
                soak_test_secs = Some(secs);
                continue;
            }
            match s {
                "--service" => set_action(DaemonAction::RunService)?,
                "--install-service" => set_action(DaemonAction::InstallService)?,
                "--uninstall-service" => set_action(DaemonAction::UninstallService)?,
                "--install-autostart" => set_action(DaemonAction::InstallAutostart)?,
                "--uninstall-autostart" => set_action(DaemonAction::UninstallAutostart)?,
                "--help" | "-h" => set_action(DaemonAction::PrintHelp)?,
                "--no-intercept" => no_intercept = true,
                "--self-test" => {
                    self_test = true;
                    test_tone = true;
                }
                "--soak-test" => {
                    soak_test_secs = Some(30);
                }
                "--test-tone" => test_tone = true,
                unknown => bail!("unknown flag '{unknown}' (run with --help for usage)"),
            }
        }

        Ok(Self {
            action,
            no_intercept,
            self_test,
            test_tone,
            soak_test_secs,
        })
    }

    /// CLI help banner text.
    #[must_use]
    pub const fn usage_text() -> &'static str {
        "\
SoundMaster Audio Daemon

USAGE:
    soundmaster-daemon [OPTIONS]

MODES:
    (default)               Run interactively in console/background
    --service               Run under Windows Service Control Manager (SCM)
    --install-service       Register daemon service (Windows SCM or Linux systemd --user)
    --uninstall-service     Remove daemon service (Windows SCM or Linux systemd --user)
    --install-autostart     Register per-user autostart (HKCU Run or systemd --user)
    --uninstall-autostart   Remove per-user autostart entry
    -h, --help              Show this help text

RUNTIME OPTIONS:
    --no-intercept          Do not switch system default playback device automatically
    --test-tone             Play startup L -> R -> Both connectivity chime
    --self-test             Run startup connectivity self-test and exit
    --soak-test[=SECONDS]   Run timed latency/XRUN soak test (default 30s) and emit telemetry JSON"
    }
}

/// Build `sc.exe create` argument list for registering [`SERVICE_NAME`].
///
/// Configures `start= auto` and `depend= Audiosrv/AudioEndpointBuilder` so Windows SCM
/// starts `soundmaster-daemon` automatically at system boot before any user logs in.
#[must_use]
pub fn build_service_create_args(exe_path: &Path) -> Vec<String> {
    vec![
        "create".to_string(),
        SERVICE_NAME.to_string(),
        "binPath=".to_string(),
        format!("\"{}\" --service", exe_path.display()),
        "start=".to_string(),
        "auto".to_string(),
        "depend=".to_string(),
        "Audiosrv/AudioEndpointBuilder".to_string(),
        "DisplayName=".to_string(),
        SERVICE_DISPLAY_NAME.to_string(),
    ]
}

/// Build `sc.exe config` argument list for idempotently updating an existing [`SERVICE_NAME`].
#[must_use]
pub fn build_service_config_args(exe_path: &Path) -> Vec<String> {
    vec![
        "config".to_string(),
        SERVICE_NAME.to_string(),
        "binPath=".to_string(),
        format!("\"{}\" --service", exe_path.display()),
        "start=".to_string(),
        "auto".to_string(),
        "depend=".to_string(),
        "Audiosrv/AudioEndpointBuilder".to_string(),
        "DisplayName=".to_string(),
        SERVICE_DISPLAY_NAME.to_string(),
    ]
}

/// Build `sc.exe description` argument list for [`SERVICE_NAME`].
#[must_use]
pub fn build_service_description_args() -> Vec<String> {
    vec![
        "description".to_string(),
        SERVICE_NAME.to_string(),
        SERVICE_DESCRIPTION.to_string(),
    ]
}

/// Build `sc.exe failure` argument list configuring automatic restart recovery.
#[must_use]
pub fn build_service_failure_args() -> Vec<String> {
    vec![
        "failure".to_string(),
        SERVICE_NAME.to_string(),
        "reset=".to_string(),
        "86400".to_string(),
        "actions=".to_string(),
        "restart/3000/restart/5000/restart/10000".to_string(),
    ]
}

/// Build `reg.exe add` argument list for per-user autostart under `HKCU\...\Run`.
#[must_use]
pub fn build_autostart_add_args(exe_path: &Path) -> Vec<String> {
    vec![
        "add".to_string(),
        AUTOSTART_REG_KEY.to_string(),
        "/v".to_string(),
        AUTOSTART_VALUE_NAME.to_string(),
        "/t".to_string(),
        "REG_SZ".to_string(),
        "/d".to_string(),
        format!("\"{}\"", exe_path.display()),
        "/f".to_string(),
    ]
}

/// Build `reg.exe delete` argument list for removing the per-user autostart entry.
#[must_use]
pub fn build_autostart_delete_args() -> Vec<String> {
    vec![
        "delete".to_string(),
        AUTOSTART_REG_KEY.to_string(),
        "/v".to_string(),
        AUTOSTART_VALUE_NAME.to_string(),
        "/f".to_string(),
    ]
}

/// Render a `systemd --user` unit file for `soundmaster-daemon` with PipeWire
/// ordering, restart recovery, and real-time scheduling limits.
#[must_use]
pub fn render_systemd_user_unit(exe_path: &Path) -> String {
    let escaped_exe = exe_path.display().to_string().replace('"', "\\\"");
    format!(
        "\
[Unit]
Description={SERVICE_DISPLAY_NAME}
Documentation=https://github.com/soundmaster/soundmaster
After=pipewire.service pipewire-pulse.service wireplumber.service sound.target
Wants=pipewire.service wireplumber.service
PartOf=graphical-session.target

[Service]
Type=simple
ExecStart=\"{escaped_exe}\"
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info
LimitMEMLOCK=infinity
LimitRTPRIO=95
LimitNICE=-19

[Install]
WantedBy=default.target
"
    )
}

/// Resolve the user's `systemd --user` unit path (`~/.config/systemd/user/soundmaster-daemon.service`).
pub fn systemd_user_unit_path() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg)
            .join("systemd")
            .join("user")
            .join(SYSTEMD_UNIT_NAME));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".config")
            .join("systemd")
            .join("user")
            .join(SYSTEMD_UNIT_NAME));
    }
    bail!("could not resolve systemd user unit directory (HOME and XDG_CONFIG_HOME are unset)")
}

#[cfg(any(windows, target_os = "linux"))]
fn run_tool(program: &str, args: &[String]) -> Result<()> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to launch {program}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{program} {:?} exited with {}: {} {}",
            args,
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

/// Register (or idempotently reconfigure) the `SoundMasterAudio` Windows Service pointing
/// at the current executable with `--service` so it starts automatically at boot before login.
#[cfg(windows)]
pub fn install_service() -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve daemon executable path")?;
    let service_exists =
        run_tool("sc.exe", &["query".to_string(), SERVICE_NAME.to_string()]).is_ok();
    if service_exists {
        let _ = run_tool("sc.exe", &["stop".to_string(), SERVICE_NAME.to_string()]);
        run_tool("sc.exe", &build_service_config_args(&exe))
            .context("sc.exe config failed (run from an elevated Administrator prompt)")?;
    } else {
        run_tool("sc.exe", &build_service_create_args(&exe))
            .context("sc.exe create failed (run from an elevated Administrator prompt)")?;
    }
    run_tool("sc.exe", &build_service_description_args())?;
    let _ = run_tool("sc.exe", &build_service_failure_args());
    tracing::info!(service = SERVICE_NAME, exe = %exe.display(), "registered Windows service");
    Ok(())
}

/// Stop and unregister the `SoundMasterAudio` Windows Service.
#[cfg(windows)]
pub fn uninstall_service() -> Result<()> {
    let _ = run_tool("sc.exe", &["stop".to_string(), SERVICE_NAME.to_string()]);
    run_tool("sc.exe", &["delete".to_string(), SERVICE_NAME.to_string()])
        .context("sc.exe delete failed (run from an elevated Administrator prompt)")?;
    tracing::info!(service = SERVICE_NAME, "unregistered Windows service");
    Ok(())
}

/// Register per-user autostart in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
#[cfg(windows)]
pub fn install_autostart() -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve daemon executable path")?;
    run_tool("reg.exe", &build_autostart_add_args(&exe))?;
    tracing::info!(value = AUTOSTART_VALUE_NAME, exe = %exe.display(), "enabled per-user autostart");
    Ok(())
}

/// Remove per-user autostart from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
#[cfg(windows)]
pub fn uninstall_autostart() -> Result<()> {
    run_tool("reg.exe", &build_autostart_delete_args())?;
    tracing::info!(value = AUTOSTART_VALUE_NAME, "disabled per-user autostart");
    Ok(())
}

/// Install, reload, enable, and start the Linux `systemd --user` service unit.
#[cfg(target_os = "linux")]
pub fn install_service() -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve daemon executable path")?;
    let unit_path = systemd_user_unit_path()?;
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create systemd user unit directory {}",
                parent.display()
            )
        })?;
    }
    let unit_body = render_systemd_user_unit(&exe);
    std::fs::write(&unit_path, unit_body)
        .with_context(|| format!("failed to write {}", unit_path.display()))?;

    run_tool(
        "systemctl",
        &["--user".to_string(), "daemon-reload".to_string()],
    )
    .context("systemctl --user daemon-reload failed")?;
    run_tool(
        "systemctl",
        &[
            "--user".to_string(),
            "enable".to_string(),
            "--now".to_string(),
            SYSTEMD_UNIT_NAME.to_string(),
        ],
    )
    .context("systemctl --user enable --now failed")?;

    tracing::info!(
        unit = SYSTEMD_UNIT_NAME,
        path = %unit_path.display(),
        exe = %exe.display(),
        "installed and started systemd user service (inspect with `systemctl --user status {}`)",
        SYSTEMD_UNIT_NAME
    );
    Ok(())
}

/// Stop, disable, and remove the Linux `systemd --user` service unit.
#[cfg(target_os = "linux")]
pub fn uninstall_service() -> Result<()> {
    let _ = run_tool(
        "systemctl",
        &[
            "--user".to_string(),
            "disable".to_string(),
            "--now".to_string(),
            SYSTEMD_UNIT_NAME.to_string(),
        ],
    );
    let unit_path = systemd_user_unit_path()?;
    if unit_path.exists() {
        std::fs::remove_file(&unit_path)
            .with_context(|| format!("failed to remove {}", unit_path.display()))?;
    }
    let _ = run_tool(
        "systemctl",
        &["--user".to_string(), "daemon-reload".to_string()],
    );
    tracing::info!(
        unit = SYSTEMD_UNIT_NAME,
        path = %unit_path.display(),
        "uninstalled systemd user service"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_autostart() -> Result<()> {
    install_service()
}

#[cfg(target_os = "linux")]
pub fn uninstall_autostart() -> Result<()> {
    uninstall_service()
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn install_service() -> Result<()> {
    bail!("service registration is only supported on Windows and Linux")
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn uninstall_service() -> Result<()> {
    bail!("service removal is only supported on Windows and Linux")
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn install_autostart() -> Result<()> {
    bail!("autostart registration is only supported on Windows and Linux")
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn uninstall_autostart() -> Result<()> {
    bail!("autostart removal is only supported on Windows and Linux")
}

#[cfg(windows)]
mod scm_runtime {
    use super::{Result, SERVICE_NAME};
    use anyhow::Context;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Notify;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::NO_ERROR;
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };

    type ServiceEntryBox = Box<dyn FnOnce(Arc<Notify>) -> Result<()> + Send + 'static>;

    static PENDING_ENTRY: OnceLock<Mutex<Option<ServiceEntryBox>>> = OnceLock::new();
    static CTRL_STATE: OnceLock<Mutex<Option<ServiceCtrlState>>> = OnceLock::new();

    #[derive(Clone)]
    struct ServiceCtrlState {
        status_handle: isize,
        shutdown: Arc<Notify>,
        checkpoint: u32,
    }

    fn set_status(handle: SERVICE_STATUS_HANDLE, state_val: u32, exit_code: u32, checkpoint: u32) {
        let accepted = if state_val == SERVICE_RUNNING.0 {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(
                state_val,
            ),
            dwControlsAccepted: accepted,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: checkpoint,
            dwWaitHint: if state_val == SERVICE_START_PENDING.0
                || state_val == SERVICE_STOP_PENDING.0
            {
                5_000
            } else {
                0
            },
        };
        // SAFETY: `handle` is a valid SCM status handle registered in `service_main`.
        let _ = unsafe { SetServiceStatus(handle, &raw const status) };
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
            if let Some(lock) = CTRL_STATE.get() {
                if let Ok(mut guard) = lock.lock() {
                    if let Some(st) = guard.as_mut() {
                        st.checkpoint = st.checkpoint.saturating_add(1);
                        let handle = SERVICE_STATUS_HANDLE(st.status_handle as *mut c_void);
                        set_status(handle, SERVICE_STOP_PENDING.0, 0, st.checkpoint);
                        st.shutdown.notify_waiters();
                    }
                }
            }
            return NO_ERROR.0;
        }
        if control == SERVICE_CONTROL_INTERROGATE {
            return NO_ERROR.0;
        }
        NO_ERROR.0
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let wide_name: Vec<u16> = SERVICE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide_name` is NUL-terminated UTF-16 and `service_ctrl_handler` matches LPHANDLER_FUNCTION_EX.
        let Ok(handle) = (unsafe {
            RegisterServiceCtrlHandlerExW(
                PCWSTR(wide_name.as_ptr()),
                Some(service_ctrl_handler),
                None,
            )
        }) else {
            return;
        };

        let shutdown = Arc::new(Notify::new());
        let state_cell = CTRL_STATE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = state_cell.lock() {
            *guard = Some(ServiceCtrlState {
                status_handle: handle.0 as isize,
                shutdown: Arc::clone(&shutdown),
                checkpoint: 1,
            });
        }

        set_status(handle, SERVICE_START_PENDING.0, 0, 1);

        let entry = PENDING_ENTRY
            .get()
            .and_then(|m| m.lock().ok())
            .and_then(|mut g| g.take());

        set_status(handle, SERVICE_RUNNING.0, 0, 0);

        let exit_code = match entry {
            Some(run) => match run(shutdown) {
                Ok(()) => 0,
                Err(err) => {
                    tracing::error!("Windows service runtime exited with error: {err:#}");
                    1
                }
            },
            None => 1,
        };

        set_status(handle, SERVICE_STOPPED.0, exit_code, 0);
        if let Ok(mut guard) = state_cell.lock() {
            *guard = None;
        }
    }

    pub fn dispatch<F>(run_engine: F) -> Result<()>
    where
        F: FnOnce(Arc<Notify>) -> Result<()> + Send + 'static,
    {
        let slot = PENDING_ENTRY.get_or_init(|| Mutex::new(None));
        {
            let mut guard = slot
                .lock()
                .map_err(|_| anyhow::anyhow!("service dispatcher lock poisoned"))?;
            *guard = Some(Box::new(run_engine));
        }

        let mut wide_name: Vec<u16> = SERVICE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(wide_name.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR::null(),
                lpServiceProc: None,
            },
        ];

        // SAFETY: `table` is NULL-terminated as required by `StartServiceCtrlDispatcherW`
        // and `wide_name` remains alive for the duration of the dispatch call.
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
            .context("StartServiceCtrlDispatcherW failed (must be launched by Windows SCM; use without --service for interactive mode)")
    }
}

/// Dispatch the daemon lifecycle via the Windows Service Control Manager (`--service`).
#[cfg(windows)]
pub fn run_as_windows_service<F>(run_engine: F) -> Result<()>
where
    F: FnOnce(Arc<Notify>) -> Result<()> + Send + 'static,
{
    scm_runtime::dispatch(run_engine)
}

/// Non-Windows stub for `--service`.
#[cfg(not(windows))]
pub fn run_as_windows_service<F>(_run_engine: F) -> Result<()>
where
    F: FnOnce(Arc<Notify>) -> Result<()> + Send + 'static,
{
    bail!("Windows SCM service dispatch is only supported on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn cli_parser_handles_service_autostart_and_runtime_flags() {
        let def = DaemonCliOptions::parse(["soundmaster-daemon"]).expect("default");
        assert_eq!(def.action, DaemonAction::RunInteractive);
        assert!(!def.no_intercept);
        assert!(!def.self_test);
        assert!(!def.test_tone);

        let svc = DaemonCliOptions::parse([
            "soundmaster-daemon",
            "--service",
            "--no-intercept",
            "--test-tone",
        ])
        .expect("service");
        assert_eq!(svc.action, DaemonAction::RunService);
        assert!(svc.no_intercept);
        assert!(svc.test_tone);

        let inst = DaemonCliOptions::parse(["exe", "--install-service"]).expect("install-service");
        assert_eq!(inst.action, DaemonAction::InstallService);

        let uninst =
            DaemonCliOptions::parse(["exe", "--uninstall-service"]).expect("uninstall-service");
        assert_eq!(uninst.action, DaemonAction::UninstallService);

        let auto_on =
            DaemonCliOptions::parse(["exe", "--install-autostart"]).expect("install-autostart");
        assert_eq!(auto_on.action, DaemonAction::InstallAutostart);

        let auto_off =
            DaemonCliOptions::parse(["exe", "--uninstall-autostart"]).expect("uninstall-autostart");
        assert_eq!(auto_off.action, DaemonAction::UninstallAutostart);

        let help = DaemonCliOptions::parse(["exe", "--help"]).expect("help");
        assert_eq!(help.action, DaemonAction::PrintHelp);

        let soak_def = DaemonCliOptions::parse(["exe", "--soak-test"]).expect("soak default");
        assert_eq!(soak_def.soak_test_secs, Some(30));

        let soak_custom = DaemonCliOptions::parse(["exe", "--soak-test=120", "--no-intercept"])
            .expect("soak 120");
        assert_eq!(soak_custom.soak_test_secs, Some(120));
        assert!(soak_custom.no_intercept);

        assert!(DaemonCliOptions::parse(["exe", "--soak-test=0"]).is_err());
        assert!(DaemonCliOptions::parse(["exe", "--service", "--install-service"]).is_err());
        assert!(DaemonCliOptions::parse(["exe", "--bogus-flag"]).is_err());
    }

    #[test]
    fn systemd_user_unit_includes_pipewire_ordering_restart_and_rt_limits() {
        let exe = PathBuf::from("/usr/local/bin/soundmaster-daemon");
        let unit = render_systemd_user_unit(&exe);
        assert!(unit.contains("After=pipewire.service pipewire-pulse.service wireplumber.service"));
        assert!(unit.contains("Wants=pipewire.service wireplumber.service"));
        assert!(unit.contains("ExecStart=\"/usr/local/bin/soundmaster-daemon\""));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("Environment=RUST_LOG=info"));
        assert!(unit.contains("LimitRTPRIO=95"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn sc_and_reg_command_builders_format_expected_arguments() {
        let exe = PathBuf::from(r"C:\Program Files\SoundMaster\soundmaster-daemon.exe");

        let sc_args = build_service_create_args(&exe);
        assert_eq!(sc_args[0], "create");
        assert_eq!(sc_args[1], SERVICE_NAME);
        assert_eq!(sc_args[2], "binPath=");
        assert_eq!(
            sc_args[3],
            r#""C:\Program Files\SoundMaster\soundmaster-daemon.exe" --service"#
        );
        assert_eq!(sc_args[4], "start=");
        assert_eq!(sc_args[5], "auto");
        assert_eq!(sc_args[6], "depend=");
        assert_eq!(sc_args[7], "Audiosrv/AudioEndpointBuilder");

        let cfg_args = build_service_config_args(&exe);
        assert_eq!(cfg_args[0], "config");
        assert_eq!(cfg_args[1], SERVICE_NAME);
        assert_eq!(cfg_args[5], "auto");
        assert_eq!(cfg_args[7], "Audiosrv/AudioEndpointBuilder");

        let fail_args = build_service_failure_args();
        assert_eq!(fail_args[0], "failure");
        assert_eq!(fail_args[1], SERVICE_NAME);

        let reg_add = build_autostart_add_args(&exe);
        assert_eq!(reg_add[0], "add");
        assert_eq!(reg_add[1], AUTOSTART_REG_KEY);
        assert_eq!(reg_add[3], AUTOSTART_VALUE_NAME);
        assert_eq!(
            reg_add[7],
            r#""C:\Program Files\SoundMaster\soundmaster-daemon.exe""#
        );

        let reg_del = build_autostart_delete_args();
        assert_eq!(reg_del[0], "delete");
        assert_eq!(reg_del[3], AUTOSTART_VALUE_NAME);
    }
}
