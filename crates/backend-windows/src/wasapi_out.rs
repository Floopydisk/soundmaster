//! Event-driven WASAPI shared/exclusive output render stream.
//!
//! Runs a dedicated MMCSS `"Pro Audio"` thread that waits on a Win32 event signaled
//! by WASAPI, drains interleaved `f32` samples from an SPSC `rtrb::Consumer<f32>`,
//! and writes directly into the hardware render buffer with zero heap allocations
//! inside the audio loop. Recovers gracefully from `AUDCLNT_E_DEVICE_INVALIDATED`
//! (e.g., USB DAC unplug/replug or Bluetooth reconnect).

use crate::enumerator::{find_imm_device, ComGuard};
use crate::mmcss::MmcssGuard;
use anyhow::{Context, Result};
use engine_core::rt::pop_frames;
use engine_core::traits::{AudioOutputStream, DeviceInfo, StreamConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioRenderClient, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

/// Event-driven WASAPI output render stream for a single physical/virtual endpoint.
pub struct WasapiOutputStream {
    device: DeviceInfo,
    config: StreamConfig,
    running: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    rendered_frames: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
    consumer: Option<rtrb::Consumer<f32>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiOutputStream {
    /// Construct a stopped WASAPI output stream bound to `device`, draining `consumer`.
    #[must_use]
    pub fn new(device: DeviceInfo, config: StreamConfig, consumer: rtrb::Consumer<f32>) -> Self {
        Self {
            device,
            config,
            running: Arc::new(AtomicBool::new(false)),
            underruns: Arc::new(AtomicU64::new(0)),
            rendered_frames: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(Mutex::new(None)),
            consumer: Some(consumer),
            thread: None,
        }
    }
}

/// Build an IEEE 32-bit float `WAVEFORMATEX` descriptor for WASAPI initialization.
pub(crate) fn build_f32_waveformat(sample_rate: u32, channels: u16) -> WAVEFORMATEX {
    let bits_per_sample = 32u16;
    let block_align = channels * (bits_per_sample / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

/// Standard speaker channel masks for multi-channel WASAPI output formats.
pub(crate) const fn channel_mask_for_channels(channels: u16) -> u32 {
    match channels {
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    }
}

/// Build an IEEE 32-bit float `WAVEFORMATEXTENSIBLE` descriptor for `> 2` channels.
pub(crate) fn build_f32_waveformat_extensible(
    sample_rate: u32,
    channels: u16,
) -> WAVEFORMATEXTENSIBLE {
    let bits_per_sample = 32u16;
    let block_align = channels * (bits_per_sample / 8);
    let cb_size =
        (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_sample,
            cbSize: cb_size,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: bits_per_sample,
        },
        dwChannelMask: channel_mask_for_channels(channels),
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Output format wrapper keeping either plain `WAVEFORMATEX` (`<= 2` ch) or
/// `WAVEFORMATEXTENSIBLE` (`> 2` ch) alive on the stack across `IAudioClient::Initialize`.
pub(crate) enum F32OutputFormat {
    Plain(WAVEFORMATEX),
    Extensible(WAVEFORMATEXTENSIBLE),
}

impl F32OutputFormat {
    fn as_waveformat_ptr(&self) -> *const WAVEFORMATEX {
        match self {
            Self::Plain(wfx) => std::ptr::addr_of!(*wfx),
            Self::Extensible(ext) => std::ptr::addr_of!(ext.Format),
        }
    }
}

/// Select `WAVEFORMATEX` for `<= 2` channels or `WAVEFORMATEXTENSIBLE` for `> 2` channels.
pub(crate) fn build_f32_output_format(sample_rate: u32, channels: u16) -> F32OutputFormat {
    if channels <= 2 {
        F32OutputFormat::Plain(build_f32_waveformat(sample_rate, channels))
    } else {
        F32OutputFormat::Extensible(build_f32_waveformat_extensible(sample_rate, channels))
    }
}

/// Run one WASAPI render session until `running` becomes false or the device invalidates.
/// Returns `Ok(true)` if the device was invalidated and should be reconnected, `Ok(false)` on clean stop.
#[allow(clippy::too_many_arguments)]
fn run_render_session(
    device_id: &str,
    config: &StreamConfig,
    running: &AtomicBool,
    underruns: &AtomicU64,
    rendered_frames: &AtomicU64,
    last_error: &Mutex<Option<String>>,
    consumer: &mut rtrb::Consumer<f32>,
) -> Result<bool> {
    let device = find_imm_device(device_id)?;

    // SAFETY: Activating `IAudioClient` on a valid `IMMDevice`.
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("IAudioClient activation failed")?;

    let fmt = build_f32_output_format(config.sample_rate, config.channels);

    // Requested period in 100-nanosecond REFERENCE_TIME units.
    let hns_duration: i64 = ((u64::from(config.buffer_size) * 10_000_000)
        / u64::from(config.sample_rate.max(1))) as i64;

    let (share_mode, flags, periodicity) = if config.exclusive_mode {
        (
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            hns_duration,
        )
    } else {
        (
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0,
        )
    };

    // SAFETY: `fmt` stays alive on the stack for `Initialize`, and `as_waveformat_ptr()`
    // points to either a plain `WAVEFORMATEX` or the `Format` header of `WAVEFORMATEXTENSIBLE`.
    // In shared mode, passing `0` lets Windows pick the exact hardware engine period cleanly.
    let requested_buf = if config.exclusive_mode {
        hns_duration.max(100_000)
    } else {
        0
    };
    unsafe {
        client.Initialize(
            share_mode,
            flags,
            requested_buf,
            periodicity,
            fmt.as_waveformat_ptr(),
            None,
        )
    }
    .context("IAudioClient::Initialize failed")?;

    // SAFETY: Creating an auto-reset Win32 event handle.
    let event: HANDLE =
        unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW failed")?;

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

    // SAFETY: `event` stays valid for the lifetime of `client` in this function.
    unsafe { client.SetEventHandle(event) }.context("IAudioClient::SetEventHandle failed")?;

    // SAFETY: `client` is initialized.
    let buffer_frames = unsafe { client.GetBufferSize() }.context("GetBufferSize failed")?;
    let render_client: IAudioRenderClient =
        unsafe { client.GetService() }.context("GetService::<IAudioRenderClient> failed")?;

    // Pre-fill buffer with silence before starting so the first callback does not glitch.
    // SAFETY: Valid render client before `Start()`.
    unsafe {
        let ptr = render_client.GetBuffer(buffer_frames)?;
        let total_samples = buffer_frames as usize * usize::from(config.channels);
        std::ptr::write_bytes(ptr, 0, total_samples * std::mem::size_of::<f32>());
        render_client.ReleaseBuffer(buffer_frames, 0)?;
        client.Start()?;
    }

    if let Ok(mut err_guard) = last_error.lock() {
        *err_guard = None;
    }

    let channels = usize::from(config.channels.max(1));
    let mut invalidated = false;

    // --- Real-time render loop: ZERO heap allocations, ZERO locks, ZERO I/O ---
    while running.load(Ordering::Acquire) {
        // SAFETY: `event` is valid; 200 ms timeout lets thread observe `running == false`.
        let wait = unsafe { WaitForSingleObject(event, 200) };
        if wait != WAIT_OBJECT_0 {
            continue;
        }

        // SAFETY: Valid initialized `IAudioClient`.
        let padding = match unsafe { client.GetCurrentPadding() } {
            Ok(p) => p,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                invalidated = true;
                break;
            }
            Err(_) => break,
        };

        let avail_frames = buffer_frames.saturating_sub(padding);
        if avail_frames == 0 {
            continue;
        }

        // SAFETY: Requesting `avail_frames` writable buffer from WASAPI.
        let raw_ptr = match unsafe { render_client.GetBuffer(avail_frames) } {
            Ok(p) => p,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                invalidated = true;
                break;
            }
            Err(_) => break,
        };

        let samples_needed = avail_frames as usize * channels;
        // SAFETY: WASAPI guarantees `raw_ptr` points to `avail_frames * channels` `f32` samples
        // (configured as `WAVE_FORMAT_IEEE_FLOAT`).
        let dst = unsafe { std::slice::from_raw_parts_mut(raw_ptr.cast::<f32>(), samples_needed) };

        let read = pop_frames(consumer, dst, channels);
        if read < samples_needed {
            underruns.fetch_add(1, Ordering::Relaxed);
        }

        // SAFETY: Releasing exactly `avail_frames` obtained from `GetBuffer`.
        if let Err(e) = unsafe { render_client.ReleaseBuffer(avail_frames, 0) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                invalidated = true;
            }
            break;
        }
        rendered_frames.fetch_add(u64::from(avail_frames), Ordering::Relaxed);
    }

    // SAFETY: Stop stream cleanly on exit.
    let _ = unsafe { client.Stop() };
    let _ = unsafe { SetEvent(event) };

    Ok(invalidated)
}

impl AudioOutputStream for WasapiOutputStream {
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut consumer = self
            .consumer
            .take()
            .context("output stream ring-buffer consumer already moved")?;

        let device_id = self.device.id.clone();
        let device_name = self.device.name.clone();
        let config = self.config.clone();
        let running = Arc::clone(&self.running);
        let underruns = Arc::clone(&self.underruns);
        let rendered_frames = Arc::clone(&self.rendered_frames);
        let last_error = Arc::clone(&self.last_error);

        running.store(true, Ordering::Release);

        let handle = thread::Builder::new()
            .name(format!("wasapi-out-{}", &device_name.chars().take(16).collect::<String>()))
            .spawn(move || {
                let _com = match ComGuard::init_mta() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("WASAPI output COM init failed for {device_name}: {e}");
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
                    match run_render_session(
                        &device_id,
                        &config,
                        &running,
                        &underruns,
                        &rendered_frames,
                        &last_error,
                        &mut consumer,
                    ) {
                        Ok(true) => {
                            tracing::warn!(
                                device = %device_name,
                                "WASAPI render device invalidated; attempting hot-plug recovery in 500 ms"
                            );
                            thread::sleep(Duration::from_millis(500));
                        }
                        Ok(false) => break,
                        Err(err) => {
                            let msg = format!("{err:#}");
                            tracing::error!(
                                device = %device_name,
                                "WASAPI render session error (retrying in 1 s): {msg}"
                            );
                            if let Ok(mut g) = last_error.lock() {
                                *g = Some(msg);
                            }
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
                tracing::info!(device = %device_name, "WASAPI output thread exited");
            })
            .context("failed to spawn WASAPI output thread")?;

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

    fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }

    fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn rendered_frames(&self) -> u64 {
        self.rendered_frames.load(Ordering::Relaxed)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for WasapiOutputStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_uses_plain_waveformatex_for_mono_and_stereo() {
        for channels in [1u16, 2] {
            match build_f32_output_format(48_000, channels) {
                F32OutputFormat::Plain(wfx) => {
                    let tag = wfx.wFormatTag;
                    let n_ch = wfx.nChannels;
                    let sr = wfx.nSamplesPerSec;
                    let bits = wfx.wBitsPerSample;
                    let align = wfx.nBlockAlign;
                    let avg = wfx.nAvgBytesPerSec;
                    let cb = wfx.cbSize;
                    assert_eq!(tag, WAVE_FORMAT_IEEE_FLOAT as u16);
                    assert_eq!(n_ch, channels);
                    assert_eq!(sr, 48_000);
                    assert_eq!(bits, 32);
                    assert_eq!(align, channels * 4);
                    assert_eq!(avg, 48_000 * u32::from(channels) * 4);
                    assert_eq!(cb, 0);
                }
                F32OutputFormat::Extensible(_) => {
                    panic!("expected plain WAVEFORMATEX for {channels} channels");
                }
            }
        }
    }

    #[test]
    fn output_format_uses_waveformat_extensible_with_expected_masks_for_multichannel() {
        let cases = [
            (3u16, 0u32),
            (4, 0x33),
            (5, 0),
            (6, 0x3F),
            (7, 0),
            (8, 0x63F),
        ];

        for (channels, expected_mask) in cases {
            match build_f32_output_format(96_000, channels) {
                F32OutputFormat::Extensible(ext) => {
                    let tag = ext.Format.wFormatTag;
                    let n_ch = ext.Format.nChannels;
                    let sr = ext.Format.nSamplesPerSec;
                    let bits = ext.Format.wBitsPerSample;
                    let align = ext.Format.nBlockAlign;
                    let avg = ext.Format.nAvgBytesPerSec;
                    let cb = ext.Format.cbSize;
                    let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
                    let mask = ext.dwChannelMask;
                    let sub = ext.SubFormat;

                    assert_eq!(tag, WAVE_FORMAT_EXTENSIBLE as u16);
                    assert_eq!(n_ch, channels);
                    assert_eq!(sr, 96_000);
                    assert_eq!(bits, 32);
                    assert_eq!(align, channels * 4);
                    assert_eq!(avg, 96_000 * u32::from(channels) * 4);
                    assert_eq!(cb, 22);
                    assert_eq!(valid_bits, 32);
                    assert_eq!(mask, expected_mask);
                    assert_eq!(sub, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
                }
                F32OutputFormat::Plain(_) => {
                    panic!("expected WAVEFORMATEXTENSIBLE for {channels} channels");
                }
            }
        }
    }
}
