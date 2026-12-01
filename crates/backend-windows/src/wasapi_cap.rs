//! WASAPI Virtual Endpoint & Loopback Capture Reader.
//!
//! Supports two Windows capture modes:
//! 1. **Native Virtual Cable Capture (`CaptureStreamKind::NativeCapture`)**:
//!    Used when a duplex virtual audio cable exposes a paired `eCapture` endpoint
//!    (e.g., `CABLE Input` -> `CABLE Output (VB-Audio Virtual Cable)`). Opens an
//!    event-driven shared-mode WASAPI capture stream (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`)
//!    for bit-exact, low-latency audio clocked natively by the virtual driver.
//! 2. **Render Endpoint Loopback (`CaptureStreamKind::RenderLoopback`)**:
//!    Used for render-only virtual endpoints (such as `SoundMaster Virtual Audio`
//!    WaveRT) or physical loopback fallback. Uses `AUDCLNT_STREAMFLAGS_LOOPBACK`
//!    (without `EVENTCALLBACK`, which Windows rejects with `E_INVALIDARG`) paired
//!    with a silent render keepalive and elapsed-time idle guard.

use crate::enumerator::{find_imm_device, ComGuard};
use crate::mmcss::MmcssGuard;
use crate::wasapi_out::build_f32_output_format;
use anyhow::{Context, Result};
use engine_core::rt::{frame_floor, Wakeup};
use engine_core::traits::{AudioInputStream, DeviceInfo, StreamConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// How the capture stream reads audio from Windows Core Audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStreamKind {
    /// Direct event-driven `eCapture` on a paired virtual cable output (e.g. `CABLE Output`).
    NativeCapture,
    /// Shared-mode `AUDCLNT_STREAMFLAGS_LOOPBACK` on a render endpoint (e.g. `SoundMaster Virtual Audio`).
    RenderLoopback,
}

/// Native sample encoding discovered from `IAudioClient::GetMixFormat()` during fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureSampleFormat {
    F32,
    I16,
    I24,
    I32,
}

/// Active capture format descriptor (either autoconverted stereo `f32` or native mix format).
#[derive(Debug, Clone, Copy)]
struct ActiveCaptureFormat {
    src_channels: usize,
    sample_format: CaptureSampleFormat,
}

/// RAII wrapper keeping a silent shared-mode render client running on a loopback
/// endpoint so Windows continuously clocks the loopback engine even during idle gaps.
struct LoopbackKeepalive {
    client: IAudioClient,
}

impl LoopbackKeepalive {
    fn try_start(device: &IMMDevice) -> Option<Self> {
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
        let fmt_ptr = unsafe { client.GetMixFormat() }.ok()?;
        if fmt_ptr.is_null() {
            return None;
        }
        let init_res = unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 200_000, 0, fmt_ptr, None)
        };
        unsafe { CoTaskMemFree(Some(fmt_ptr.cast())) };
        init_res.ok()?;

        let buffer_frames = unsafe { client.GetBufferSize() }.ok()?;
        let render: IAudioRenderClient = unsafe { client.GetService() }.ok()?;
        unsafe {
            let _ptr = render.GetBuffer(buffer_frames).ok()?;
            render
                .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                .ok()?;
            client.Start().ok()?;
        }
        Some(Self { client })
    }
}

impl Drop for LoopbackKeepalive {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Valid handle created by `CreateEventW`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Inspect a `WAVEFORMATEX` (potentially `WAVEFORMATEXTENSIBLE`) returned by `GetMixFormat`.
///
/// # Safety
/// `fmt_ptr` must be a valid non-null pointer returned by `IAudioClient::GetMixFormat`.
unsafe fn parse_mix_format(fmt_ptr: *const WAVEFORMATEX) -> Option<ActiveCaptureFormat> {
    let wfx = unsafe { std::ptr::read_unaligned(fmt_ptr) };
    let src_channels = usize::from(wfx.nChannels.max(1));
    let bits = wfx.wBitsPerSample;
    let tag = u32::from(wfx.wFormatTag);

    let sample_format = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        CaptureSampleFormat::F32
    } else if tag == WAVE_FORMAT_PCM && bits == 16 {
        CaptureSampleFormat::I16
    } else if tag == WAVE_FORMAT_PCM && bits == 24 {
        CaptureSampleFormat::I24
    } else if tag == WAVE_FORMAT_PCM && bits == 32 {
        CaptureSampleFormat::I32
    } else if tag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        let ext = unsafe { std::ptr::read_unaligned(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            CaptureSampleFormat::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
            CaptureSampleFormat::I16
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 24 {
            CaptureSampleFormat::I24
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 {
            CaptureSampleFormat::I32
        } else {
            return None;
        }
    } else {
        return None;
    };

    Some(ActiveCaptureFormat {
        src_channels,
        sample_format,
    })
}

/// Decode one sample `(frame, ch)` from raw WASAPI capture bytes into normalized `f32`.
///
/// # Safety
/// `data_ptr` must cover at least `num_frames * fmt.src_channels` samples of `fmt.sample_format`.
#[inline]
unsafe fn read_capture_sample(
    data_ptr: *const u8,
    frame: usize,
    ch: usize,
    fmt: ActiveCaptureFormat,
) -> f32 {
    let idx = frame * fmt.src_channels + ch;
    match fmt.sample_format {
        CaptureSampleFormat::F32 => unsafe {
            std::ptr::read_unaligned(data_ptr.cast::<f32>().add(idx))
        },
        CaptureSampleFormat::I16 => {
            let raw = unsafe { std::ptr::read_unaligned(data_ptr.cast::<i16>().add(idx)) };
            f32::from(raw) * (1.0 / 32_768.0)
        }
        CaptureSampleFormat::I24 => {
            // SAFETY: Caller guarantees `data_ptr` covers `(idx + 1) * 3` bytes.
            let b = unsafe { std::slice::from_raw_parts(data_ptr.add(idx * 3), 3) };
            let raw = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
            (raw as f32) * (1.0 / 8_388_608.0)
        }
        CaptureSampleFormat::I32 => {
            let raw = unsafe { std::ptr::read_unaligned(data_ptr.cast::<i32>().add(idx)) };
            (raw as f32) * (1.0 / 2_147_483_648.0)
        }
    }
}

/// Convert and copy `writable_frames` from raw WASAPI memory into the two ring-buffer slices,
/// preserving discrete multichannel layout up to `out_channels` (with mono duplication to L/R).
///
/// # Safety
/// `data_ptr` must be valid for `writable_frames * active_fmt.src_channels` samples of `active_fmt.sample_format`.
unsafe fn copy_converted_capture_frames(
    data_ptr: *const u8,
    writable_frames: usize,
    active_fmt: ActiveCaptureFormat,
    out_channels: usize,
    s1: &mut [f32],
    s2: &mut [f32],
) -> bool {
    let n1 = s1.len();
    let mut packet_has_signal = false;
    for f in 0..writable_frames {
        let mut ch0_sample = 0.0_f32;
        for ch in 0..out_channels {
            let val = if ch < active_fmt.src_channels {
                let s = unsafe { read_capture_sample(data_ptr, f, ch, active_fmt) };
                if ch == 0 {
                    ch0_sample = s;
                }
                if s.abs() > 1e-6 {
                    packet_has_signal = true;
                }
                s
            } else if active_fmt.src_channels == 1 && ch == 1 {
                ch0_sample
            } else {
                0.0
            };
            let pos = f * out_channels + ch;
            if pos < n1 {
                s1[pos] = val;
            } else {
                s2[pos - n1] = val;
            }
        }
    }
    packet_has_signal
}

/// WASAPI capture / loopback stream reading into an SPSC ring buffer.
pub struct WasapiLoopbackCapture {
    /// The virtual/render playback endpoint being intercepted (shown in UI and used for `IPolicyConfig`).
    device: DeviceInfo,
    /// The actual IMMDevice ID opened for WASAPI capture (equals `device.id` in loopback mode,
    /// or the paired `eCapture` endpoint ID such as `CABLE Output` in native capture mode).
    capture_device_id: String,
    capture_device_name: String,
    kind: CaptureStreamKind,
    config: StreamConfig,
    running: Arc<AtomicBool>,
    captured_frames: Arc<AtomicU64>,
    non_silent_frames: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
    producer: Option<rtrb::Producer<f32>>,
    wakeup: Option<Arc<Wakeup>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    /// Create a stopped WASAPI loopback capture stream targeting render endpoint `device`.
    #[must_use]
    pub fn new(device: DeviceInfo, config: StreamConfig, producer: rtrb::Producer<f32>) -> Self {
        let cap_id = device.id.clone();
        let cap_name = device.name.clone();
        Self {
            device,
            capture_device_id: cap_id,
            capture_device_name: cap_name,
            kind: CaptureStreamKind::RenderLoopback,
            config,
            running: Arc::new(AtomicBool::new(false)),
            captured_frames: Arc::new(AtomicU64::new(0)),
            non_silent_frames: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(Mutex::new(None)),
            producer: Some(producer),
            wakeup: None,
            thread: None,
        }
    }

    /// Create a stopped WASAPI native capture stream reading from paired `eCapture` endpoint
    /// `capture_device` while tracking `playback_device` as the intercepted render endpoint.
    #[must_use]
    pub fn new_paired_capture(
        playback_device: DeviceInfo,
        capture_device: &DeviceInfo,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Self {
        Self {
            device: playback_device,
            capture_device_id: capture_device.id.clone(),
            capture_device_name: capture_device.name.clone(),
            kind: CaptureStreamKind::NativeCapture,
            config,
            running: Arc::new(AtomicBool::new(false)),
            captured_frames: Arc::new(AtomicU64::new(0)),
            non_silent_frames: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(Mutex::new(None)),
            producer: Some(producer),
            wakeup: None,
            thread: None,
        }
    }

    /// Attach a [`Wakeup`] handle notified after each successful write into the
    /// capture ring buffer so the DSP thread wakes immediately without polling.
    #[must_use]
    pub fn with_wakeup(mut self, wakeup: Arc<Wakeup>) -> Self {
        self.wakeup = Some(wakeup);
        self
    }

    /// Borrow the intercepted playback endpoint metadata.
    #[must_use]
    pub fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    /// Capture stream mechanism currently configured.
    #[must_use]
    pub const fn kind(&self) -> CaptureStreamKind {
        self.kind
    }

    /// Friendly name of the actual WASAPI capture source endpoint.
    #[must_use]
    pub fn capture_source_name(&self) -> &str {
        &self.capture_device_name
    }
}

/// Initialize `client` for either native event-driven `eCapture` or timer-driven `LOOPBACK`.
fn initialize_capture_client(
    client: &IAudioClient,
    config: &StreamConfig,
    kind: CaptureStreamKind,
) -> Result<(ActiveCaptureFormat, Option<EventGuard>)> {
    let wfx = build_f32_output_format(config.sample_rate, config.channels);
    let hns_duration: i64 = ((u64::from(config.buffer_size) * 10_000_000)
        / u64::from(config.sample_rate.max(1))) as i64;

    let (base_flags, buf_hns) = match kind {
        CaptureStreamKind::NativeCapture => (AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 0),
        CaptureStreamKind::RenderLoopback => (AUDCLNT_STREAMFLAGS_LOOPBACK, hns_duration.max(200_000)),
    };

    let autoconvert_flags =
        base_flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    let active_fmt = if unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            autoconvert_flags,
            buf_hns,
            0,
            wfx.as_waveformat_ptr(),
            None,
        )
    }
    .is_ok()
    {
        ActiveCaptureFormat {
            src_channels: usize::from(config.channels.max(1)),
            sample_format: CaptureSampleFormat::F32,
        }
    } else {
        // Fallback to native device mix format without AUTOCONVERTPCM.
        let mix_ptr = unsafe { client.GetMixFormat() }.context("GetMixFormat failed")?;
        if mix_ptr.is_null() {
            anyhow::bail!("GetMixFormat returned null pointer");
        }
        let parsed = unsafe { parse_mix_format(mix_ptr) };
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                buf_hns,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        init_res.context("IAudioClient::Initialize(native mix format) failed")?;
        parsed.context("unsupported native WASAPI capture mix format")?
    };

    let event_guard = if kind == CaptureStreamKind::NativeCapture {
        let event: HANDLE =
            unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW failed")?;
        let guard = EventGuard(event);
        unsafe { client.SetEventHandle(event) }.context("IAudioClient::SetEventHandle failed")?;
        Some(guard)
    } else {
        None
    };

    Ok((active_fmt, event_guard))
}

/// Run a single capture session until `running` turns false or the device invalidates.
#[allow(clippy::too_many_arguments)]
fn run_capture_session(
    capture_device_id: &str,
    kind: CaptureStreamKind,
    config: &StreamConfig,
    running: &AtomicBool,
    captured_frames: &AtomicU64,
    non_silent_frames: &AtomicU64,
    last_error: &Mutex<Option<String>>,
    producer: &mut rtrb::Producer<f32>,
    wakeup: Option<&Wakeup>,
) -> Result<bool> {
    let device = find_imm_device(capture_device_id)?;

    // Only loopback mode needs a silent render keepalive; native `eCapture` is clocked directly.
    let _keepalive = if kind == CaptureStreamKind::RenderLoopback {
        LoopbackKeepalive::try_start(&device)
    } else {
        None
    };

    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("IAudioClient activation failed for capture")?;

    let (active_fmt, event_guard) = initialize_capture_client(&client, config, kind)?;

    let capture_client: IAudioCaptureClient =
        unsafe { client.GetService() }.context("GetService::<IAudioCaptureClient> failed")?;

    unsafe { client.Start() }.context("IAudioClient::Start failed")?;

    if let Ok(mut err_guard) = last_error.lock() {
        *err_guard = None;
    }

    let out_channels = usize::from(config.channels.max(1));
    let fast_f32_passthrough = active_fmt.sample_format == CaptureSampleFormat::F32
        && active_fmt.src_channels == out_channels;
    let silence_quantum_samples = config.buffer_size as usize * out_channels;
    let mut last_packet_at = Instant::now();
    let mut invalidated = false;

    // --- Real-time capture loop: ZERO heap allocations, ZERO locks ---
    while running.load(Ordering::Acquire) {
        if let Some(ev) = &event_guard {
            // Event-driven wait for native `eCapture` (e.g. `CABLE Output`).
            let wait = unsafe { WaitForSingleObject(ev.0, 50) };
            if wait != WAIT_OBJECT_0 {
                continue;
            }
        }

        loop {
            let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    invalidated = true;
                    break;
                }
                Err(_) => break,
            };

            if packet_frames == 0 {
                break;
            }
            last_packet_at = Instant::now();

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut buffer_flags: u32 = 0;

            if let Err(e) = unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut buffer_flags,
                    None,
                    None,
                )
            } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    invalidated = true;
                }
                break;
            }

            let frames_in = num_frames as usize;
            let total_out_samples = frames_in * out_channels;
            let is_silent = (buffer_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;

            if total_out_samples > 0 {
                let writable = frame_floor(producer.slots().min(total_out_samples), out_channels);
                let writable_frames = writable / out_channels;
                if writable > 0 {
                    if let Ok(mut chunk) = producer.write_chunk(writable) {
                        let (s1, s2) = chunk.as_mut_slices();
                        let mut packet_has_signal = false;

                        if is_silent || data_ptr.is_null() {
                            s1.fill(0.0);
                            s2.fill(0.0);
                        } else if fast_f32_passthrough {
                            let src = unsafe {
                                std::slice::from_raw_parts(
                                    data_ptr.cast::<f32>(),
                                    total_out_samples,
                                )
                            };
                            let n1 = s1.len();
                            s1.copy_from_slice(&src[..n1]);
                            if !s2.is_empty() {
                                s2.copy_from_slice(&src[n1..n1 + s2.len()]);
                            }
                            packet_has_signal = src[..writable].iter().any(|&v| v.abs() > 1e-6);
                        } else {
                            packet_has_signal = unsafe {
                                copy_converted_capture_frames(
                                    data_ptr,
                                    writable_frames,
                                    active_fmt,
                                    out_channels,
                                    s1,
                                    s2,
                                )
                            };
                        }

                        chunk.commit_all();
                        captured_frames.fetch_add(writable_frames as u64, Ordering::Relaxed);
                        if packet_has_signal {
                            non_silent_frames.fetch_add(writable_frames as u64, Ordering::Relaxed);
                        }
                        if let Some(w) = wakeup {
                            w.notify();
                        }
                    }
                }
            }

            if let Err(e) = unsafe { capture_client.ReleaseBuffer(num_frames) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    invalidated = true;
                }
                break;
            }
        }

        if invalidated {
            break;
        }

        if kind == CaptureStreamKind::RenderLoopback {
            thread::sleep(Duration::from_millis(4));

            // Only synthesize silence if Windows truly paused loopback for >= 25 ms
            // (prevents ever double-feeding samples on top of active WASAPI packets).
            if last_packet_at.elapsed() >= Duration::from_millis(25) {
                last_packet_at = Instant::now();
                let silence_writable =
                    frame_floor(producer.slots().min(silence_quantum_samples), out_channels);
                if silence_writable >= silence_quantum_samples && silence_writable > 0 {
                    if let Ok(mut chunk) = producer.write_chunk(silence_writable) {
                        let (s1, s2) = chunk.as_mut_slices();
                        s1.fill(0.0);
                        s2.fill(0.0);
                        chunk.commit_all();
                        captured_frames.fetch_add(
                            (silence_writable / out_channels) as u64,
                            Ordering::Relaxed,
                        );
                        if let Some(w) = wakeup {
                            w.notify();
                        }
                    }
                }
            }
        }
    }

    let _ = unsafe { client.Stop() };
    Ok(invalidated)
}

impl AudioInputStream for WasapiLoopbackCapture {
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut producer = self
            .producer
            .take()
            .context("capture ring-buffer producer already moved")?;

        let capture_device_id = self.capture_device_id.clone();
        let capture_device_name = self.capture_device_name.clone();
        let kind = self.kind;
        let config = self.config.clone();
        let running = Arc::clone(&self.running);
        let captured_frames = Arc::clone(&self.captured_frames);
        let non_silent_frames = Arc::clone(&self.non_silent_frames);
        let last_error = Arc::clone(&self.last_error);
        let wakeup = self.wakeup.clone();

        running.store(true, Ordering::Release);

        let handle = thread::Builder::new()
            .name("wasapi-capture".to_string())
            .spawn(move || {
                let _com = match ComGuard::init_mta() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("WASAPI capture COM init failed: {e}");
                        tracing::error!("{msg}");
                        if let Ok(mut g) = last_error.lock() {
                            *g = Some(msg);
                        }
                        running.store(false, Ordering::Release);
                        return;
                    }
                };
                let _mmcss = MmcssGuard::enter_pro_audio().ok();

                while running.load(Ordering::Acquire) {
                    match run_capture_session(
                        &capture_device_id,
                        kind,
                        &config,
                        &running,
                        &captured_frames,
                        &non_silent_frames,
                        &last_error,
                        &mut producer,
                        wakeup.as_deref(),
                    ) {
                        Ok(true) => {
                            tracing::warn!(
                                device = %capture_device_name,
                                "WASAPI capture endpoint invalidated; retrying in 500 ms"
                            );
                            thread::sleep(Duration::from_millis(500));
                        }
                        Ok(false) => break,
                        Err(err) => {
                            let msg = format!("{err:#}");
                            tracing::error!(
                                device = %capture_device_name,
                                ?kind,
                                "WASAPI capture error (retrying in 1 s): {msg}"
                            );
                            if let Ok(mut g) = last_error.lock() {
                                *g = Some(msg);
                            }
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
                tracing::info!(device = %capture_device_name, ?kind, "WASAPI capture thread exited");
            })
            .context("failed to spawn WASAPI capture thread")?;

        self.thread = Some(handle);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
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
        self.captured_frames.load(Ordering::Relaxed)
    }

    fn non_silent_frames(&self) -> u64 {
        self.non_silent_frames.load(Ordering::Relaxed)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Record mono-summed `f32` audio for Acoustic Calibration Mode from either an explicit
/// `eCapture` device ID or the OS default capture (microphone) endpoint.
///
/// Updates `recorded_frames_counter` after every captured packet so the calibration
/// coordinator knows the exact sample index at which the test chirp was triggered.
pub fn record_calibration_input(
    capture_device_id: Option<&str>,
    sample_rate: u32,
    duration_ms: u32,
    recorded_frames_counter: &AtomicU64,
    cancel: &AtomicBool,
) -> Result<(Vec<f32>, String)> {
    use crate::enumerator::create_enumerator;
    use windows::Win32::Media::Audio::{eCapture, eConsole};

    let _com = ComGuard::init_mta()?;
    let enumerator = create_enumerator()?;

    let device = if let Some(id) = capture_device_id.filter(|s| !s.is_empty()) {
        find_imm_device(id)?
    } else {
        unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
            .context("no default Windows capture (microphone) endpoint found for calibration")?
    };

    let dev_name = crate::enumerator::inspect_device(&device, None)
        .map_or_else(|_| "Default Microphone".to_string(), |d| d.name);

    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("IAudioClient activation failed for calibration input")?;

    let cfg = StreamConfig {
        sample_rate,
        channels: 1,
        buffer_size: 480,
        exclusive_mode: false,
    };

    let (active_fmt, event_guard) =
        initialize_capture_client(&client, &cfg, CaptureStreamKind::NativeCapture)?;
    let capture_client: IAudioCaptureClient =
        unsafe { client.GetService() }.context("GetService::<IAudioCaptureClient> failed")?;

    let target_frames = ((u64::from(duration_ms.max(100)) * u64::from(sample_rate)) / 1000) as usize;
    let mut recorded = Vec::with_capacity(target_frames + 1024);

    unsafe { client.Start() }.context("IAudioClient::Start failed for calibration input")?;

    let deadline = Instant::now() + Duration::from_millis(u64::from(duration_ms) + 800);
    while recorded.len() < target_frames
        && !cancel.load(Ordering::Acquire)
        && Instant::now() < deadline
    {
        if let Some(ev) = &event_guard {
            let wait = unsafe { WaitForSingleObject(ev.0, 50) };
            if wait != WAIT_OBJECT_0 {
                continue;
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }

        loop {
            let Ok(packet_frames) = (unsafe { capture_client.GetNextPacketSize() }) else {
                break;
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut buffer_flags: u32 = 0;
            if unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut buffer_flags,
                    None,
                    None,
                )
            }
            .is_err()
            {
                break;
            }

            let frames_in = num_frames as usize;
            let is_silent = (buffer_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if frames_in > 0 {
                if is_silent || data_ptr.is_null() {
                    recorded.resize(recorded.len() + frames_in, 0.0);
                } else {
                    let ch_count = active_fmt.src_channels.max(1);
                    for f in 0..frames_in {
                        let mut sum = 0.0_f32;
                        for ch in 0..ch_count {
                            sum += unsafe { read_capture_sample(data_ptr, f, ch, active_fmt) };
                        }
                        recorded.push(sum / ch_count as f32);
                    }
                }
                recorded_frames_counter.store(recorded.len() as u64, Ordering::Release);
            }

            let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
            if recorded.len() >= target_frames {
                break;
            }
        }
    }

    let _ = unsafe { client.Stop() };
    Ok((recorded, dev_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_converted_capture_frames_preserves_multichannel_and_i24() {
        // Construct 2 frames of 6-channel 24-bit PCM interleaved data (center/LFE/surround non-zero).
        let samples_norm = [
            0.25_f32, -0.5, 0.75, 0.125, -0.25, 0.5, // frame 0
            0.0, 0.0, 0.0, -1.0, 0.5, -0.25, // frame 1
        ];
        let mut raw_i24 = Vec::with_capacity(samples_norm.len() * 3);
        for &s in &samples_norm {
            let v = (f64::from(s.clamp(-1.0, 1.0)) * 8_388_607.0).round() as i32;
            raw_i24.extend_from_slice(&v.to_le_bytes()[0..3]);
        }

        let active_fmt = ActiveCaptureFormat {
            src_channels: 6,
            sample_format: CaptureSampleFormat::I24,
        };
        let mut s1 = vec![0.0_f32; 8];
        let mut s2 = vec![0.0_f32; 4];
        let has_sig = unsafe {
            copy_converted_capture_frames(raw_i24.as_ptr(), 2, active_fmt, 6, &mut s1, &mut s2)
        };
        assert!(has_sig);
        let mut out = Vec::new();
        out.extend_from_slice(&s1);
        out.extend_from_slice(&s2);
        for (got, expected) in out.iter().zip(samples_norm.iter()) {
            assert!(
                (got - expected).abs() < 1e-5,
                "got {got}, expected {expected}"
            );
        }

        // Verify signal detection triggers when only surround/LFE channels (ch >= 2) are non-zero.
        let mut surround_only = [0.0_f32; 8];
        surround_only[5] = 0.25;
        let fmt_f32 = ActiveCaptureFormat {
            src_channels: 8,
            sample_format: CaptureSampleFormat::F32,
        };
        let mut dst1 = [0.0_f32; 8];
        let mut dst2 = [];
        let surround_sig = unsafe {
            copy_converted_capture_frames(
                surround_only.as_ptr().cast(),
                1,
                fmt_f32,
                8,
                &mut dst1,
                &mut dst2,
            )
        };
        assert!(surround_sig);
        assert!((dst1[5] - 0.25).abs() < 1e-6);
    }
}
