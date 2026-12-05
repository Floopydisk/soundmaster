//! Lightweight local IPC layer between the headless audio daemon and desktop UI:
//! - Windows: Named Pipes (`\\.\pipe\soundmaster-engine`)
//! - Unix / Linux: Unix Domain Sockets (`/tmp/soundmaster-engine.sock`)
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

/// Default local IPC endpoint address for the current OS.
#[cfg(windows)]
pub const DEFAULT_IPC_ENDPOINT: &str = r"\\.\pipe\soundmaster-engine";

/// Default local IPC endpoint address for the current OS.
#[cfg(unix)]
pub const DEFAULT_IPC_ENDPOINT: &str = "/tmp/soundmaster-engine.sock";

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
    task: Option<tokio::task::JoinHandle<()>>,
}

impl IpcServer {
    /// Start the IPC server on [`DEFAULT_IPC_ENDPOINT`].
    pub async fn start(handler: Arc<dyn IpcHandler>) -> Result<Self> {
        Self::start_at(DEFAULT_IPC_ENDPOINT, handler).await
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
        let pipe_name = endpoint.clone();

        // Create initial pipe instance synchronously with explicit DACL + remote rejection
        // so callers know the server is ready immediately.
        let initial_server = create_hardened_pipe_server(&pipe_name, true)
            .with_context(|| format!("failed to create named pipe {pipe_name}"))?;

        let task = tokio::spawn(async move {
            let mut server = initial_server;
            loop {
                tokio::select! {
                    () = shutdown_rx.notified() => {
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
            task: Some(task),
        })
    }

    /// Start the IPC server at an explicit Unix Domain Socket path.
    #[cfg(unix)]
    pub async fn start_at(
        endpoint: impl Into<String>,
        handler: Arc<dyn IpcHandler>,
    ) -> Result<Self> {
        use tokio::net::UnixListener;

        let endpoint = endpoint.into();
        let _ = std::fs::remove_file(&endpoint);
        let listener = UnixListener::bind(&endpoint)
            .with_context(|| format!("failed to bind Unix socket {endpoint}"))?;

        let shutdown = Arc::new(Notify::new());
        let shutdown_rx = Arc::clone(&shutdown);
        let sock_path = endpoint.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = shutdown_rx.notified() => {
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
        self.shutdown.notify_waiters();
        if let Some(handle) = self.task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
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
    /// Connect to the daemon on [`DEFAULT_IPC_ENDPOINT`].
    pub async fn connect() -> Result<Self> {
        Self::connect_at(DEFAULT_IPC_ENDPOINT).await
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
}
