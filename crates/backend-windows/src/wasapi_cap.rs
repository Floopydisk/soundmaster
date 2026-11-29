//! Event-driven WASAPI Loopback / Virtual Endpoint capture reader.
//!
//! Captures interleaved `f32` audio from either our custom SysVAD virtual playback
//! endpoint or a fallback physical endpoint via `AUDCLNT_STREAMFLAGS_LOOPBACK`,
//! pushing frames into an SPSC `rtrb::Producer<f32>` on an MMCSS `"Pro Audio"` thread.

use crate::enumerator::{find_imm_device, ComGuard};
use crate::mmcss::MmcssGuard;
use crate::wasapi_out::build_f32_waveformat;
use anyhow::{Context, Result};
use engine_core::rt::{frame_floor, Wakeup};
use engine_core::traits::{AudioInputStream, DeviceInfo, StreamConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// WASAPI loopback capture stream reading from a render endpoint into an SPSC ring buffer.
pub struct WasapiLoopbackCapture {
    device: DeviceInfo,
    config: StreamConfig,
    running: Arc<AtomicBool>,
    producer: Option<rtrb::Producer<f32>>,
    wakeup: Option<Arc<Wakeup>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    /// Create a stopped WASAPI loopback capture stream targeting `device`.
    #[must_use]
    pub fn new(device: DeviceInfo, config: StreamConfig, producer: rtrb::Producer<f32>) -> Self {
        Self {
            device,
            config,
            running: Arc::new(AtomicBool::new(false)),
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

    /// Borrow the endpoint metadata being captured.
    #[must_use]
    pub fn device_info(&self) -> &DeviceInfo {
        &self.device
    }
}

/// Run a single loopback capture session until `running` turns false or the device invalidates.
fn run_capture_session(
    device_id: &str,
    config: &StreamConfig,
    running: &AtomicBool,
    producer: &mut rtrb::Producer<f32>,
    wakeup: Option<&Wakeup>,
) -> Result<bool> {
    let device = find_imm_device(device_id)?;

    // SAFETY: Activating `IAudioClient` on a valid `IMMDevice`.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("IAudioClient activation failed for loopback capture")?;

    let wfx = build_f32_waveformat(config.sample_rate, config.channels);
    let hns_duration: i64 = ((u64::from(config.buffer_size) * 10_000_000)
        / u64::from(config.sample_rate.max(1))) as i64;

    // Request IEEE float stereo via WASAPI's built-in high-quality format converter + loopback.
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    // SAFETY: `wfx` is a valid `WAVEFORMATEX`.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            hns_duration.max(200_000),
            0,
            &wfx,
            None,
        )
    }
    .context("IAudioClient::Initialize(LOOPBACK) failed")?;

    // SAFETY: Auto-reset Win32 event handle.
    let event: HANDLE = unsafe { CreateEventW(None, false, false, None) }
        .context("CreateEventW failed for loopback capture")?;

    struct EventGuard(HANDLE);
    impl Drop for EventGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Valid handle created by `CreateEventW`.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }
    let _event_guard = EventGuard(event);

    // SAFETY: `event` outlives `client` in this function.
    unsafe { client.SetEventHandle(event) }.context("SetEventHandle failed")?;

    // SAFETY: `client` is initialized.
    let capture_client: IAudioCaptureClient =
        unsafe { client.GetService() }.context("GetService::<IAudioCaptureClient> failed")?;

    // SAFETY: Start loopback capture.
    unsafe { client.Start() }.context("IAudioClient::Start failed")?;

    let channels = usize::from(config.channels.max(1));
    let silence_quantum_samples = config.buffer_size as usize * channels;
    let mut invalidated = false;

    // --- Real-time capture loop: ZERO heap allocations, ZERO locks ---
    while running.load(Ordering::Acquire) {
        // NOTE: In Windows WASAPI loopback, when no app is actively playing audio,
        // the audio engine pauses signaling the loopback event. Using a short 10 ms
        // timeout keeps our master DSP clock ticking with clean silence frames so
        // follower devices never underrun during idle gaps.
        // SAFETY: `event` is valid.
        let _ = unsafe { WaitForSingleObject(event, 10) };

        let mut received_packet = false;
        loop {
            // SAFETY: Valid `IAudioCaptureClient`.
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
            received_packet = true;

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut buffer_flags: u32 = 0;

            // SAFETY: Pointers are valid stack variables for `GetBuffer`.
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

            let total_samples = num_frames as usize * channels;
            let is_silent = (buffer_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;

            if total_samples > 0 {
                let writable = frame_floor(producer.slots().min(total_samples), channels);
                if writable > 0 {
                    if let Ok(mut chunk) = producer.write_chunk(writable) {
                        let (s1, s2) = chunk.as_mut_slices();
                        if is_silent || data_ptr.is_null() {
                            s1.fill(0.0);
                            s2.fill(0.0);
                        } else {
                            // SAFETY: WASAPI guarantees `data_ptr` holds `num_frames * channels` `f32` samples.
                            let src = unsafe {
                                std::slice::from_raw_parts(data_ptr.cast::<f32>(), total_samples)
                            };
                            let n1 = s1.len();
                            s1.copy_from_slice(&src[..n1]);
                            if !s2.is_empty() {
                                s2.copy_from_slice(&src[n1..n1 + s2.len()]);
                            }
                        }
                        chunk.commit_all();
                        if let Some(w) = wakeup {
                            w.notify();
                        }
                    }
                }
            }

            // SAFETY: Matches `GetBuffer` with exact `num_frames`.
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

        // If loopback was idle for this 10 ms tick, push frame-aligned silence to keep master cadence alive.
        if !received_packet {
            let silence_writable = frame_floor(
                producer.slots().min(silence_quantum_samples),
                channels,
            );
            if silence_writable >= silence_quantum_samples && silence_writable > 0 {
                if let Ok(mut chunk) = producer.write_chunk(silence_writable) {
                    let (s1, s2) = chunk.as_mut_slices();
                    s1.fill(0.0);
                    s2.fill(0.0);
                    chunk.commit_all();
                    if let Some(w) = wakeup {
                        w.notify();
                    }
                }
            }
        }
    }

    // SAFETY: Stop capture cleanly.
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
            .context("loopback capture ring-buffer producer already moved")?;

        let device_id = self.device.id.clone();
        let device_name = self.device.name.clone();
        let config = self.config.clone();
        let running = Arc::clone(&self.running);
        let wakeup = self.wakeup.clone();

        running.store(true, Ordering::Release);

        let handle = thread::Builder::new()
            .name("wasapi-loopback-cap".to_string())
            .spawn(move || {
                let _com = match ComGuard::init_mta() {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::error!("WASAPI capture COM init failed: {e}");
                        running.store(false, Ordering::Release);
                        return;
                    }
                };
                let _mmcss = MmcssGuard::enter_pro_audio().ok();

                while running.load(Ordering::Acquire) {
                    match run_capture_session(
                        &device_id,
                        &config,
                        &running,
                        &mut producer,
                        wakeup.as_deref(),
                    ) {
                        Ok(true) => {
                            tracing::warn!(
                                device = %device_name,
                                "WASAPI capture endpoint invalidated; retrying in 500 ms"
                            );
                            thread::sleep(Duration::from_millis(500));
                        }
                        Ok(false) => break,
                        Err(err) => {
                            tracing::error!(
                                device = %device_name,
                                "WASAPI capture error (retrying in 1 s): {err}"
                            );
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
                tracing::info!(device = %device_name, "WASAPI capture thread exited");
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
}

impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
