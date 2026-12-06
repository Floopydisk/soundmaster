//! Lightweight local IPC layer between the headless audio daemon and desktop UI:
//! - Windows: Named Pipes (`\\.\pipe\soundmaster-engine`)
//! - Unix / Linux: Owner-only Unix Domain Socket (`$XDG_RUNTIME_DIR/soundmaster/engine.sock`,
//!   with per-user `/tmp/soundmaster-<uid>/engine.sock` fallback, directory mode `0700`,
//!   socket mode `0600`)
//!
//! Framing: 4-byte little-endian `u32` payload length followed by UTF-8 JSON.

use crate::traits::{IpcCommand, IpcResponse};
use anyhow::{bail, Context, Result};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

/// Maximum allowed single IPC frame size (4 MiB) to guard against malformed frames.
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Default local IPC endpoint address for Windows.
#[cfg(windows)]
pub const DEFAULT_IPC_ENDPOINT: &str = r"\\.\pipe\soundmaster-engine";

/// Resolve the per-user Unix runtime directory for SoundMaster sockets and locks:
/// prefers `$XDG_RUNTIME_DIR/soundmaster` and falls back to `/tmp/soundmaster-<uid>`.
#[cfg(unix)]
#[must_use]
pub(crate) fn user_runtime_dir() -> std::path::PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = std::path::PathBuf::from(xdg);
        if p.is_absolute() {
            return p.join("soundmaster");
        }
    }
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    std::path::PathBuf::from(format!("/tmp/soundmaster-{uid}"))
}

/// Create (if needed) and validate that the per-user Unix runtime directory is a real
/// directory (not a symlink) owned by the current effective UID with `0700` permissions.
#[cfg(unix)]
pub(crate) fn ensure_user_runtime_dir() -> Result<std::path::PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = user_runtime_dir();
    if !dir.exists() {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating user runtime directory {}", dir.display()))?;
    }
    let meta = std::fs::symlink_metadata(&dir)
        .with_context(|| format!("inspecting user runtime directory {}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        bail!(
            "refusing to use non-directory or symlink runtime path {}",
            dir.display()
        );
    }
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        bail!(
            "refusing to use runtime directory {} owned by uid {} (expected {})",
            dir.display(),
            meta.uid(),
            uid
        );
    }
    if (meta.mode() & 0o777) != 0o700 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting 0700 permissions on {}", dir.display()))?;
    }
    Ok(dir)
}

/// Resolve the default local IPC endpoint for the current user and platform.
#[must_use]
pub fn default_ipc_endpoint() -> String {
    #[cfg(windows)]
    {
        DEFAULT_IPC_ENDPOINT.to_string()
    }
    #[cfg(unix)]
    {
        user_runtime_dir()
            .join("engine.sock")
            .to_string_lossy()
            .into_owned()
    }
}

/// Hardened Windows DACL SDDL for the `SoundMaster` local IPC Named Pipe:
/// grants full access only to `LocalSystem` (`SY`), `Administrators` (`BA`),
/// `Interactive User` (`IU` — allows the desktop UI to talk to a `LocalSystem` service),
/// and `Creator Owner` (`OW` — covers non-interactive test runners).
#[cfg(windows)]
const PIPE_DACL_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)(A;;GA;;;OW)";

#[cfg(windows)]
struct PipeSecurityDescriptor {
    sd: windows::Win32::Security::PSECURITY_DESCRIPTOR,
}

#[cfg(windows)]
impl PipeSecurityDescriptor {
    fn new_hardened() -> std::io::Result<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::PSECURITY_DESCRIPTOR;

        let wide: Vec<u16> = PIPE_DACL_SDDL
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `sd` is an out-pointer populated by Win32.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| std::io::Error::other(format!("SDDL conversion failed: {e}")))?;

        Ok(Self { sd })
    }

    fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.sd.0
    }
}

#[cfg(windows)]
impl Drop for PipeSecurityDescriptor {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        if !self.sd.0.is_null() {
            // SAFETY: Descriptor buffer was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            let _ = unsafe { LocalFree(HLOCAL(self.sd.0)) };
        }
    }
}

#[cfg(windows)]
fn create_hardened_pipe_server(
    pipe_name: &str,
    first_instance: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows::Win32::Foundation::FALSE;
    use windows::Win32::Security::SECURITY_ATTRIBUTES;

    let desc = PipeSecurityDescriptor::new_hardened()?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: desc.as_ptr(),
        bInheritHandle: FALSE,
    };

    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true);

    // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` whose security descriptor
    // stays alive for the synchronous `CreateNamedPipeW` call inside Tokio.
    unsafe {
        opts.create_with_security_attributes_raw(pipe_name, std::ptr::addr_of_mut!(sa).cast())
    }
}

/// Command handler implemented by the daemon to service IPC requests.
pub trait IpcHandler: Send + Sync {
    fn handle_command(
        &self,
        cmd: IpcCommand,
    ) -> Pin<Box<dyn Future<Output = IpcResponse> + Send + '_>>;
}

async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let payload = serde_json::to_vec(msg).context("failed to serialize IPC message")?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "IPC message exceeds maximum frame size ({} bytes)",
            payload.len()
        );
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid IPC frame length: {len}");
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let parsed = serde_json::from_slice(&payload).context("failed to deserialize IPC message")?;
    Ok(Some(parsed))
}

async fn serve_connection<S>(mut stream: S, handler: Arc<dyn IpcHandler>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    loop {
        match read_frame::<_, IpcCommand>(&mut stream).await {
            Ok(Some(cmd)) => {
                let response = handler.handle_command(cmd).await;
                if let Err(err) = write_frame(&mut stream, &response).await {
                    tracing::debug!("IPC client write closed: {err}");
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!("IPC client read error: {err}");
                break;
            }
        }
    }
}

/// Asynchronous local IPC server running inside the audio daemon.
pub struct IpcServer {
    endpoint: String,
    shutdown: Arc<Notify>,
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl IpcServer {
    /// Start the IPC server on the platform default endpoint ([`default_ipc_endpoint`]).
    pub async fn start(handler: Arc<dyn IpcHandler>) -> Result<Self> {
        #[cfg(unix)]
        {
            let dir = ensure_user_runtime_dir()?;
            let endpoint = dir.join("engine.sock").to_string_lossy().into_owned();
            Self::start_at(endpoint, handler).await
        }
        #[cfg(windows)]
        {
            Self::start_at(DEFAULT_IPC_ENDPOINT, handler).await
        }
    }

    /// Start the IPC server at an explicit Named Pipe or Unix socket path.
    #[cfg(windows)]
    pub async fn start_at(
        endpoint: impl Into<String>,
        handler: Arc<dyn IpcHandler>,
    ) -> Result<Self> {
        let endpoint = endpoint.into();
        let shutdown = Arc::new(Notify::new());
        let shutdown_rx = Arc::clone(&shutdown);
        let shutdown_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_flag_rx = Arc::clone(&shutdown_flag);
        let pipe_name = endpoint.clone();

        // Create initial pipe instance synchronously with explicit DACL + remote rejection
        // so callers know the server is ready immediately.
        let initial_server = create_hardened_pipe_server(&pipe_name, true)
            .with_context(|| format!("failed to create named pipe {pipe_name}"))?;

        let task = tokio::spawn(async move {
            let mut server = initial_server;
            loop {
                let notified = shutdown_rx.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if shutdown_flag_rx.load(std::sync::atomic::Ordering::Acquire) {
                    tracing::info!("IPC named pipe server shutting down");
                    break;
                }
                tokio::select! {
                    () = &mut notified => {
                        tracing::info!("IPC named pipe server shutting down");
                        break;
                    }
                    res = server.connect() => {
                        match res {
                            Ok(()) => {
                                let connected = server;
                                let h = Arc::clone(&handler);
                                tokio::spawn(serve_connection(connected, h));

                                match create_hardened_pipe_server(&pipe_name, false) {
                                    Ok(next) => server = next,
                                    Err(err) => {
                                        tracing::error!("failed to recreate pipe instance: {err}");
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!("IPC named pipe accept error: {err}");
                                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            endpoint,
            shutdown,
            shutdown_flag,
            task: Some(task),
        })
    }

    /// Start the IPC server at an explicit Unix Domain Socket path with `0600`
    /// owner-only permissions and safe stale-socket cleanup.
    #[cfg(unix)]
    pub async fn start_at(
        endpoint: impl Into<String>,
        handler: Arc<dyn IpcHandler>,
    ) -> Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        use std::path::Path;
        use tokio::net::UnixListener;

        let endpoint = endpoint.into();
        let sock_path_ref = Path::new(&endpoint);
        if let Some(parent) = sock_path_ref.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating IPC directory {}", parent.display()))?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("setting 0700 on {}", parent.display()))?;
            }
        }

        // Never unconditionally unlink an unknown, foreign-owned, or actively-listened path.
        if let Ok(meta) = std::fs::symlink_metadata(sock_path_ref) {
            // SAFETY: `geteuid` is thread-safe and has no preconditions.
            let uid = unsafe { libc::geteuid() };
            if meta.uid() != uid {
                bail!(
                    "refusing to replace IPC path {endpoint} owned by uid {} (expected {uid})",
                    meta.uid()
                );
            }
            if !meta.file_type().is_socket() {
                bail!("refusing to remove non-socket path at IPC endpoint {endpoint}");
            }
            match tokio::net::UnixStream::connect(sock_path_ref).await {
                Ok(_) => {
                    bail!("IPC socket {endpoint} is already in use by another running process");
                }
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(sock_path_ref)
                        .with_context(|| format!("removing stale IPC socket {endpoint}"))?;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("probing existing IPC socket {endpoint}"));
                }
            }
        }

        let listener = UnixListener::bind(&endpoint)
            .with_context(|| format!("failed to bind Unix socket {endpoint}"))?;
        if let Err(err) =
            std::fs::set_permissions(sock_path_ref, std::fs::Permissions::from_mode(0o600))
        {
            drop(listener);
            let _ = std::fs::remove_file(sock_path_ref);
            return Err(err)
                .with_context(|| format!("setting 0600 permissions on IPC socket {endpoint}"));
        }

        let shutdown = Arc::new(Notify::new());
        let shutdown_rx = Arc::clone(&shutdown);
        let shutdown_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_flag_rx = Arc::clone(&shutdown_flag);
        let sock_path = endpoint.clone();

        let task = tokio::spawn(async move {
            loop {
                let notified = shutdown_rx.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if shutdown_flag_rx.load(std::sync::atomic::Ordering::Acquire) {
                    tracing::info!("IPC Unix socket server shutting down");
                    break;
                }
                tokio::select! {
                    () = &mut notified => {
                        tracing::info!("IPC Unix socket server shutting down");
                        break;
                    }
                    res = listener.accept() => {
                        match res {
                            Ok((stream, _)) => {
                                let h = Arc::clone(&handler);
                                tokio::spawn(serve_connection(stream, h));
                            }
                            Err(err) => {
                                tracing::warn!("IPC accept error: {err}");
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&sock_path);
        });

        Ok(Self {
            endpoint,
            shutdown,
            shutdown_flag,
            task: Some(task),
        })
    }

    /// Endpoint path this server is bound to.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Gracefully stop the IPC server.
    pub async fn stop(&mut self) {
        self.shutdown_flag
            .store(true, std::sync::atomic::Ordering::Release);
        self.shutdown.notify_waiters();
        if let Some(handle) = self.task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown_flag
            .store(true, std::sync::atomic::Ordering::Release);
        self.shutdown.notify_waiters();
    }
}

/// Platform-specific stream wrapper for [`IpcClient`].
#[cfg(windows)]
type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
type ClientStream = tokio::net::UnixStream;

/// Asynchronous local IPC client used by the desktop UI or CLI tools.
pub struct IpcClient {
    stream: Option<ClientStream>,
}

impl IpcClient {
    /// Connect to the daemon on the platform default endpoint ([`default_ipc_endpoint`]).
    pub async fn connect() -> Result<Self> {
        let endpoint = default_ipc_endpoint();
        Self::connect_at(&endpoint).await
    }

    /// Connect to a specific Named Pipe endpoint on Windows.
    #[cfg(windows)]
    pub async fn connect_at(endpoint: &str) -> Result<Self> {
        use tokio::net::windows::named_pipe::ClientOptions;

        // Windows ERROR_PIPE_BUSY = 231; retry briefly while server spins up next instance.
        for attempt in 0..10 {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => {
                    return Ok(Self {
                        stream: Some(client),
                    })
                }
                Err(e) if e.raw_os_error() == Some(231) && attempt < 9 => {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to open named pipe {endpoint}"));
                }
            }
        }
        bail!("named pipe {endpoint} remained busy")
    }

    /// Connect to a specific Unix Domain Socket endpoint on Unix/Linux.
    #[cfg(unix)]
    pub async fn connect_at(endpoint: &str) -> Result<Self> {
        let stream = tokio::net::UnixStream::connect(endpoint)
            .await
            .with_context(|| format!("failed to connect to Unix socket {endpoint}"))?;
        Ok(Self {
            stream: Some(stream),
        })
    }

    /// Send a single command and await the daemon's response.
    pub async fn send_command(&mut self, cmd: IpcCommand) -> Result<IpcResponse> {
        let stream = self.stream.as_mut().context("IPC client is disconnected")?;
        write_frame(stream, &cmd).await?;
        match read_frame::<_, IpcResponse>(stream).await? {
            Some(resp) => Ok(resp),
            None => {
                self.stream = None;
                bail!("IPC daemon closed connection unexpectedly")
            }
        }
    }

    /// Close the IPC connection cleanly.
    pub async fn disconnect(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let _ = s.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{DeviceInfo, DeviceType};

    struct MockHandler;

    impl IpcHandler for MockHandler {
        fn handle_command(
            &self,
            cmd: IpcCommand,
        ) -> Pin<Box<dyn Future<Output = IpcResponse> + Send + '_>> {
            Box::pin(async move {
                match cmd {
                    IpcCommand::Ping => IpcResponse::Pong {
                        backend: "mock".to_string(),
                        sample_rate: 48_000,
                    },
                    IpcCommand::GetDevices => IpcResponse::Devices(vec![DeviceInfo {
                        id: "dev-1".to_string(),
                        name: "Mock DAC".to_string(),
                        sample_rate: 48_000,
                        channels: 2,
                        is_default: true,
                        device_type: DeviceType::UsbDac,
                    }]),
                    _ => IpcResponse::Ok,
                }
            })
        }
    }

    #[tokio::test]
    async fn ipc_round_trip_and_shutdown() {
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\soundmaster-test-{}", std::process::id());
        #[cfg(unix)]
        let endpoint = format!("/tmp/soundmaster-test-{}.sock", std::process::id());

        let mut server = IpcServer::start_at(&endpoint, Arc::new(MockHandler))
            .await
            .expect("server should start");

        let mut client = IpcClient::connect_at(&endpoint)
            .await
            .expect("client should connect");

        let pong = client
            .send_command(IpcCommand::Ping)
            .await
            .expect("ping should succeed");
        assert!(matches!(
            pong,
            IpcResponse::Pong {
                sample_rate: 48_000,
                ..
            }
        ));

        let devs = client
            .send_command(IpcCommand::GetDevices)
            .await
            .expect("get devices should succeed");
        match devs {
            IpcResponse::Devices(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].name, "Mock DAC");
            }
            other => panic!("unexpected response: {other:?}"),
        }

        client.disconnect().await;
        server.stop().await;
    }

    #[cfg(windows)]
    #[test]
    fn hardened_pipe_sddl_descriptor_builds_and_drops_cleanly() {
        let desc = PipeSecurityDescriptor::new_hardened()
            .expect("SDDL pipe security descriptor must construct cleanly");
        assert!(!desc.as_ptr().is_null());
        drop(desc);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_ipc_enforces_owner_only_permissions_and_safe_stale_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let base_dir =
            std::path::PathBuf::from(format!("/tmp/soundmaster-ipc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let sock_path = base_dir.join("engine.sock");
        let endpoint = sock_path.to_string_lossy().into_owned();

        let mut server = IpcServer::start_at(&endpoint, Arc::new(MockHandler))
            .await
            .expect("start unix IPC server");

        let dir_mode = std::fs::metadata(&base_dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "IPC parent directory must be 0700");

        let sock_mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600, "IPC socket must be 0600");

        // Attempting to start a second server on an active socket must fail instead of unlinking.
        let duplicate = IpcServer::start_at(&endpoint, Arc::new(MockHandler)).await;
        assert!(
            duplicate.is_err(),
            "active IPC socket must not be clobbered by a second listener"
        );

        server.stop().await;

        // Simulate a stale socket left behind by a crashed daemon and verify safe recovery.
        {
            let _raw_listener =
                std::os::unix::net::UnixListener::bind(&sock_path).expect("create stale socket");
        }
        assert!(sock_path.exists());

        let mut recovered = IpcServer::start_at(&endpoint, Arc::new(MockHandler))
            .await
            .expect("stale socket owned by current user should recover cleanly");
        recovered.stop().await;
        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
