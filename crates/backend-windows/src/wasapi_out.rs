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
use engine_core::traits::{AudioOutputStream, DeviceInfo, OutputTimingSnapshot, StreamConfig};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClient3, IAudioClock, IAudioRenderClient, IMMDevice,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

/// Lock-free hardware clock & OS buffer depth telemetry shared between the WASAPI
/// render thread and the DSP drift-lock thread.
#[derive(Debug, Default)]
struct AtomicOutputTiming {
    os_padding_frames: AtomicU32,
    os_buffer_frames: AtomicU32,
    stream_latency_ms_bits: AtomicU32,
    clock_position: AtomicU64,
    clock_frequency: AtomicU64,
    clock_qpc_100ns: AtomicU64,
    zero_padded_frames: AtomicU64,
    valid: AtomicBool,
}

impl AtomicOutputTiming {
    fn snapshot(&self) -> OutputTimingSnapshot {
        OutputTimingSnapshot {
            os_padding_frames: self.os_padding_frames.load(Ordering::Relaxed),
            os_buffer_frames: self.os_buffer_frames.load(Ordering::Relaxed),
            stream_latency_ms: f32::from_bits(self.stream_latency_ms_bits.load(Ordering::Relaxed)),
            clock_position: self.clock_position.load(Ordering::Relaxed),
            clock_frequency: self.clock_frequency.load(Ordering::Relaxed),
            clock_qpc_100ns: self.clock_qpc_100ns.load(Ordering::Relaxed),
            zero_padded_frames: self.zero_padded_frames.load(Ordering::Relaxed),
            valid: self.valid.load(Ordering::Relaxed),
        }
    }
}

/// Event-driven WASAPI output render stream for a single physical/virtual endpoint.
pub struct WasapiOutputStream {
    device: DeviceInfo,
    config: StreamConfig,
    running: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    rendered_frames: Arc<AtomicU64>,
    timing: Arc<AtomicOutputTiming>,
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
            timing: Arc::new(AtomicOutputTiming::default()),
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

/// Output format wrapper keeping either plain `WAVEFORMATEX` or
/// `WAVEFORMATEXTENSIBLE` alive on the stack across `IAudioClient::Initialize`.
pub(crate) enum WaveFormatBuffer {
    Plain(WAVEFORMATEX),
    Extensible(WAVEFORMATEXTENSIBLE),
}

impl WaveFormatBuffer {
    pub(crate) fn as_waveformat_ptr(&self) -> *const WAVEFORMATEX {
        match self {
            Self::Plain(wfx) => std::ptr::addr_of!(*wfx),
            Self::Extensible(ext) => std::ptr::addr_of!(ext.Format),
        }
    }
}

/// Select `WAVEFORMATEX` for `<= 2` channels or `WAVEFORMATEXTENSIBLE` for `> 2` channels.
pub(crate) fn build_f32_output_format(sample_rate: u32, channels: u16) -> WaveFormatBuffer {
    if channels <= 2 {
        WaveFormatBuffer::Plain(build_f32_waveformat(sample_rate, channels))
    } else {
        WaveFormatBuffer::Extensible(build_f32_waveformat_extensible(sample_rate, channels))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputSampleFormat {
    F32,
    I16,
    I24,
    I24In32,
    I32,
}

fn build_pcm_waveformat_extensible(
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    valid_bits_per_sample: u16,
) -> WAVEFORMATEXTENSIBLE {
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
            wValidBitsPerSample: valid_bits_per_sample,
        },
        dwChannelMask: channel_mask_for_channels(channels),
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    }
}

fn build_pcm_waveformat(sample_rate: u32, channels: u16, bits_per_sample: u16) -> WAVEFORMATEX {
    let block_align = channels * (bits_per_sample / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

fn build_exclusive_candidate_format(
    sample_rate: u32,
    channels: u16,
    fmt: OutputSampleFormat,
) -> WaveFormatBuffer {
    match fmt {
        OutputSampleFormat::F32 => build_f32_output_format(sample_rate, channels),
        OutputSampleFormat::I32 => {
            if channels <= 2 {
                WaveFormatBuffer::Plain(build_pcm_waveformat(sample_rate, channels, 32))
            } else {
                WaveFormatBuffer::Extensible(build_pcm_waveformat_extensible(
                    sample_rate,
                    channels,
                    32,
                    32,
                ))
            }
        }
        OutputSampleFormat::I24In32 => WaveFormatBuffer::Extensible(
            build_pcm_waveformat_extensible(sample_rate, channels, 32, 24),
        ),
        OutputSampleFormat::I24 => {
            if channels <= 2 {
                WaveFormatBuffer::Plain(build_pcm_waveformat(sample_rate, channels, 24))
            } else {
                WaveFormatBuffer::Extensible(build_pcm_waveformat_extensible(
                    sample_rate,
                    channels,
                    24,
                    24,
                ))
            }
        }
        OutputSampleFormat::I16 => {
            if channels <= 2 {
                WaveFormatBuffer::Plain(build_pcm_waveformat(sample_rate, channels, 16))
            } else {
                WaveFormatBuffer::Extensible(build_pcm_waveformat_extensible(
                    sample_rate,
                    channels,
                    16,
                    16,
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveOutputMode {
    sample_rate: u32,
    channels: usize,
    sample_format: OutputSampleFormat,
    period_ms: u64,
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

/// Inspect a `WAVEFORMATEX` (possibly `WAVEFORMATEXTENSIBLE`) returned by `GetMixFormat`.
///
/// # Safety
/// `fmt_ptr` must be a valid non-null pointer returned by `IAudioClient::GetMixFormat`.
unsafe fn parse_output_mix_format(
    fmt_ptr: *const WAVEFORMATEX,
    period_ms: u64,
) -> Option<ActiveOutputMode> {
    let wfx = unsafe { std::ptr::read_unaligned(fmt_ptr) };
    let channels = usize::from(wfx.nChannels.max(1));
    let sample_rate = wfx.nSamplesPerSec.max(8_000);
    let bits = wfx.wBitsPerSample;
    let tag = u32::from(wfx.wFormatTag);

    let sample_format = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        OutputSampleFormat::F32
    } else if tag == WAVE_FORMAT_PCM && bits == 16 {
        OutputSampleFormat::I16
    } else if tag == WAVE_FORMAT_PCM && bits == 24 {
        OutputSampleFormat::I24
    } else if tag == WAVE_FORMAT_PCM && bits == 32 {
        OutputSampleFormat::I32
    } else if tag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        let ext = unsafe { std::ptr::read_unaligned(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
        let sub = ext.SubFormat;
        let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            OutputSampleFormat::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
            OutputSampleFormat::I16
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 24 {
            OutputSampleFormat::I24
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 && valid_bits == 24 {
            OutputSampleFormat::I24In32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 {
            OutputSampleFormat::I32
        } else {
            return None;
        }
    } else {
        return None;
    };

    Some(ActiveOutputMode {
        sample_rate,
        channels,
        sample_format,
        period_ms,
    })
}

#[inline]
unsafe fn write_output_sample(
    raw_ptr: *mut u8,
    idx: usize,
    sample: f32,
    fmt: OutputSampleFormat,
) {
    let clamped = sample.clamp(-1.0, 1.0);
    match fmt {
        OutputSampleFormat::F32 => unsafe {
            std::ptr::write_unaligned(raw_ptr.cast::<f32>().add(idx), sample);
        },
        OutputSampleFormat::I16 => {
            let v = (clamped * 32_767.0).round() as i16;
            unsafe {
                std::ptr::write_unaligned(raw_ptr.cast::<i16>().add(idx), v);
            }
        }
        OutputSampleFormat::I24 => {
            let v = (f64::from(clamped) * 8_388_607.0).round() as i32;
            let bytes = v.to_le_bytes();
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw_ptr.add(idx * 3), 3);
            }
        }
        OutputSampleFormat::I24In32 => {
            let v24 = (f64::from(clamped) * 8_388_607.0).round() as i32;
            let v32 = v24 << 8;
            unsafe {
                std::ptr::write_unaligned(raw_ptr.cast::<i32>().add(idx), v32);
            }
        }
        OutputSampleFormat::I32 => {
            let v = (f64::from(clamped) * 2_147_483_647.0).round() as i32;
            unsafe {
                std::ptr::write_unaligned(raw_ptr.cast::<i32>().add(idx), v);
            }
        }
    }
}

#[must_use]
fn compute_aligned_hns_duration(aligned_frames: u32, sample_rate: u32) -> i64 {
    ((10_000_000.0 * f64::from(aligned_frames)) / f64::from(sample_rate.max(1))).round() as i64
}

#[must_use]
fn select_shared_engine_period(
    requested_frames: u32,
    min_period: u32,
    max_period: u32,
    fundamental_period: u32,
) -> u32 {
    let min_p = min_period.max(1);
    let max_p = max_period.max(min_p);
    let fund = fundamental_period.max(1);
    let clamped = requested_frames.clamp(min_p, max_p);
    let offset = clamped.saturating_sub(min_p);
    let steps = (offset + fund / 2) / fund;
    (min_p + steps * fund).clamp(min_p, max_p)
}

fn attach_event_handle(client: &IAudioClient) -> Result<EventGuard> {
    let event =
        unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW failed")?;
    let guard = EventGuard(event);
    unsafe { client.SetEventHandle(event) }.context("IAudioClient::SetEventHandle failed")?;
    Ok(guard)
}

fn try_initialize_exclusive(
    device: &IMMDevice,
    config: &StreamConfig,
    hns_duration: i64,
) -> Result<(IAudioClient, ActiveOutputMode, Option<EventGuard>)> {
    let mut client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("IAudioClient activation failed")?;
    let mut def_period = 0i64;
    let mut min_period = 0i64;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut def_period), Some(&mut min_period)) };
    let req_hns = hns_duration.max(min_period).max(10_000);
    let period_ms = u64::try_from((req_hns + 5_000) / 10_000).unwrap_or(10);

    let candidates = [
        OutputSampleFormat::F32,
        OutputSampleFormat::I32,
        OutputSampleFormat::I24In32,
        OutputSampleFormat::I24,
        OutputSampleFormat::I16,
    ];

    let mut chosen: Option<(WaveFormatBuffer, OutputSampleFormat)> = None;
    for candidate_fmt in candidates {
        let buf = build_exclusive_candidate_format(config.sample_rate, config.channels, candidate_fmt);
        let hr = unsafe {
            client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, buf.as_waveformat_ptr(), None)
        };
        if hr == S_OK {
            chosen = Some((buf, candidate_fmt));
            break;
        }
    }

    let Some((chosen_buf, active_fmt)) = chosen else {
        anyhow::bail!(
            "no exclusive format supported for {} Hz / {} ch",
            config.sample_rate,
            config.channels
        );
    };

    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            req_hns,
            req_hns,
            chosen_buf.as_waveformat_ptr(),
            None,
        )
    };

    if let Err(err) = init_res {
        if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            let aligned_frames = unsafe { client.GetBufferSize() }
                .context("GetBufferSize failed after AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED")?;
            let aligned_hns = compute_aligned_hns_duration(aligned_frames, config.sample_rate);
            drop(client);
            client = unsafe { device.Activate(CLSCTX_ALL, None) }
                .context("IAudioClient re-activation failed after alignment")?;
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    aligned_hns,
                    aligned_hns,
                    chosen_buf.as_waveformat_ptr(),
                    None,
                )
            }
            .context("IAudioClient::Initialize(exclusive aligned retry) failed")?;
        } else {
            return Err(err).context("IAudioClient::Initialize(exclusive) failed");
        }
    }

    let guard = attach_event_handle(&client)?;
    let mode = ActiveOutputMode {
        sample_rate: config.sample_rate,
        channels: usize::from(config.channels.max(1)),
        sample_format: active_fmt,
        period_ms,
    };
    tracing::info!(
        sample_rate = mode.sample_rate,
        channels = mode.channels,
        format = ?mode.sample_format,
        "initialized WASAPI exclusive output stream"
    );
    Ok((client, mode, Some(guard)))
}

fn try_initialize_shared_audioclient3(
    device: &IMMDevice,
    config: &StreamConfig,
    fallback_period_ms: u64,
) -> Option<(IAudioClient, ActiveOutputMode, Option<EventGuard>)> {
    let client3: IAudioClient3 = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let mix_ptr = unsafe { client3.GetMixFormat() }.ok()?;
    if mix_ptr.is_null() {
        return None;
    }

    let parsed = unsafe { parse_output_mix_format(mix_ptr, fallback_period_ms) };
    let Some(mut mode) = parsed else {
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        return None;
    };

    // InitializeSharedAudioStream forbids AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, so require
    // an exact sample rate match with our DSP graph before using IAudioClient3.
    if mode.sample_rate != config.sample_rate {
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        return None;
    }

    let mut default_p = 0u32;
    let mut fundamental_p = 0u32;
    let mut min_p = 0u32;
    let mut max_p = 0u32;
    let period_ok = unsafe {
        client3.GetSharedModeEnginePeriod(
            mix_ptr,
            &mut default_p,
            &mut fundamental_p,
            &mut min_p,
            &mut max_p,
        )
    }
    .is_ok();
    if !period_ok {
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        return None;
    }

    let target_period =
        select_shared_engine_period(config.buffer_size, min_p, max_p, fundamental_p);
    let init_ok = unsafe {
        client3.InitializeSharedAudioStream(
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            target_period,
            mix_ptr,
            None,
        )
    }
    .is_ok();
    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
    if !init_ok {
        return None;
    }

    let client: IAudioClient = client3.cast().ok()?;
    let guard = attach_event_handle(&client).ok()?;
    let achieved_ms =
        ((f64::from(target_period) * 1000.0) / f64::from(mode.sample_rate.max(1))).round() as u64;
    mode.period_ms = achieved_ms.max(1);
    tracing::info!(
        sample_rate = mode.sample_rate,
        channels = mode.channels,
        period_frames = target_period,
        min_period_frames = min_p,
        format = ?mode.sample_format,
        "initialized WASAPI shared low-latency stream via IAudioClient3"
    );
    Some((client, mode, Some(guard)))
}

fn initialize_render_client(
    device: &IMMDevice,
    config: &StreamConfig,
) -> Result<(IAudioClient, ActiveOutputMode, Option<EventGuard>)> {
    let hns_duration: i64 = ((u64::from(config.buffer_size) * 10_000_000)
        / u64::from(config.sample_rate.max(1))) as i64;
    let fmt = build_f32_output_format(config.sample_rate, config.channels);

    if config.exclusive_mode {
        match try_initialize_exclusive(device, config, hns_duration) {
            Ok(res) => return Ok(res),
            Err(err) => {
                tracing::warn!(
                    "WASAPI exclusive mode initialization failed ({err:#}); falling back to shared mode"
                );
            }
        }
    }

    let autoconvert_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    let client1: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("IAudioClient activation failed")?;
    let mut def_period = 0i64;
    let mut _min_period = 0i64;
    let _ = unsafe { client1.GetDevicePeriod(Some(&mut def_period), Some(&mut _min_period)) };
    let period_ms = u64::try_from((def_period.max(10_000) + 5_000) / 10_000).unwrap_or(10);

    // Tier 0: Low-latency shared audio engine period via IAudioClient3.
    if let Some(res) = try_initialize_shared_audioclient3(device, config, period_ms) {
        return Ok(res);
    }

    // Tier 1: Shared event-driven f32 with AUTOCONVERTPCM (zero hnsBufferDuration).
    if unsafe {
        client1.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            autoconvert_flags,
            0,
            0,
            fmt.as_waveformat_ptr(),
            None,
        )
    }
    .is_ok()
    {
        if let Ok(guard) = attach_event_handle(&client1) {
            return Ok((
                client1,
                ActiveOutputMode {
                    sample_rate: config.sample_rate,
                    channels: usize::from(config.channels.max(1)),
                    sample_format: OutputSampleFormat::F32,
                    period_ms,
                },
                Some(guard),
            ));
        }
    }

    // Tier 2: Explicit default device period buffer duration + EVENTCALLBACK | AUTOCONVERTPCM.
    if def_period > 0 {
        if let Ok(client2) = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            if unsafe {
                client2.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    autoconvert_flags,
                    def_period,
                    0,
                    fmt.as_waveformat_ptr(),
                    None,
                )
            }
            .is_ok()
            {
                if let Ok(guard) = attach_event_handle(&client2) {
                    return Ok((
                        client2,
                        ActiveOutputMode {
                            sample_rate: config.sample_rate,
                            channels: usize::from(config.channels.max(1)),
                            sample_format: OutputSampleFormat::F32,
                            period_ms,
                        },
                        Some(guard),
                    ));
                }
            }
        }
    }

    // Tier 3: Native GetMixFormat() + EVENTCALLBACK (for drivers rejecting AUTOCONVERTPCM or WAVEFORMATEX).
    if let Ok(client3) = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
        if let Ok(mix_ptr) = unsafe { client3.GetMixFormat() } {
            if !mix_ptr.is_null() {
                let parsed = unsafe { parse_output_mix_format(mix_ptr, period_ms) };
                let init_ok = parsed.is_some()
                    && unsafe {
                        client3.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            def_period.max(0),
                            0,
                            mix_ptr,
                            None,
                        )
                    }
                    .is_ok();
                unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
                if init_ok {
                    if let (Some(mode), Ok(guard)) = (parsed, attach_event_handle(&client3)) {
                        return Ok((client3, mode, Some(guard)));
                    }
                }
            }
        }
    }

    // Tier 4: Timer-driven native GetMixFormat() (for virtual/BT drivers rejecting EVENTCALLBACK).
    let client4: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("IAudioClient activation failed (timer fallback)")?;
    let mix_ptr = unsafe { client4.GetMixFormat() }.context("GetMixFormat failed")?;
    if mix_ptr.is_null() {
        anyhow::bail!("GetMixFormat returned null pointer");
    }
    let parsed = unsafe { parse_output_mix_format(mix_ptr, period_ms) };
    let init_res = unsafe {
        client4.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            def_period.max(200_000),
            0,
            mix_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
    init_res.context("IAudioClient::Initialize failed across all shared/native tiers")?;
    let mode = parsed.context("unsupported native WASAPI output mix format")?;
    Ok((client4, mode, None))
}

/// Run one WASAPI render session until `running` becomes false or the device invalidates.
/// Returns `Ok(true)` if the device was invalidated and should be reconnected, `Ok(false)` on clean stop.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_render_session(
    device_id: &str,
    config: &StreamConfig,
    running: &AtomicBool,
    underruns: &AtomicU64,
    rendered_frames: &AtomicU64,
    timing: &AtomicOutputTiming,
    last_error: &Mutex<Option<String>>,
    consumer: &mut rtrb::Consumer<f32>,
) -> Result<bool> {
    let device = find_imm_device(device_id)?;
    let (client, active_mode, event_guard) = initialize_render_client(&device, config)?;

    // SAFETY: `client` is initialized.
    let buffer_frames = unsafe { client.GetBufferSize() }.context("GetBufferSize failed")?;
    let stream_latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
    let stream_latency_ms = (stream_latency_hns.max(0) as f32) / 10_000.0;
    let render_client: IAudioRenderClient =
        unsafe { client.GetService() }.context("GetService::<IAudioRenderClient> failed")?;
    let audio_clock: Option<IAudioClock> = unsafe { client.GetService() }.ok();
    let clock_freq = audio_clock
        .as_ref()
        .and_then(|clk| unsafe { clk.GetFrequency() }.ok())
        .unwrap_or(0);

    timing.os_buffer_frames.store(buffer_frames, Ordering::Relaxed);
    timing
        .stream_latency_ms_bits
        .store(stream_latency_ms.to_bits(), Ordering::Relaxed);
    timing.clock_frequency.store(clock_freq, Ordering::Relaxed);

    // Pre-fill buffer with silence before starting so the first callback does not glitch.
    // SAFETY: Valid render client before `Start()`.
    let dst_bytes_per_sample = match active_mode.sample_format {
        OutputSampleFormat::F32 | OutputSampleFormat::I32 | OutputSampleFormat::I24In32 => 4usize,
        OutputSampleFormat::I24 => 3usize,
        OutputSampleFormat::I16 => 2usize,
    };
    unsafe {
        let ptr = render_client.GetBuffer(buffer_frames)?;
        let total_samples = buffer_frames as usize * active_mode.channels;
        std::ptr::write_bytes(ptr, 0, total_samples * dst_bytes_per_sample);
        render_client.ReleaseBuffer(buffer_frames, 0)?;
        client.Start()?;
    }

    if let Ok(mut err_guard) = last_error.lock() {
        *err_guard = None;
    }

    let src_channels = usize::from(config.channels.max(1));
    let dst_channels = active_mode.channels.max(1);
    let src_sr = f64::from(config.sample_rate.max(8_000));
    let dst_sr = f64::from(active_mode.sample_rate.max(8_000));
    let is_fast_path = src_channels == dst_channels
        && config.sample_rate == active_mode.sample_rate
        && active_mode.sample_format == OutputSampleFormat::F32;

    // Pre-allocate staging scratch once per session for native fallback rate/format conversion.
    let max_in_frames = ((f64::from(buffer_frames) * (src_sr / dst_sr)).ceil() as usize + 8)
        .max(buffer_frames as usize + 8);
    let mut src_scratch = if is_fast_path {
        Vec::new()
    } else {
        vec![0.0_f32; max_in_frames * src_channels]
    };
    let timer_sleep = Duration::from_millis((active_mode.period_ms / 2).clamp(2, 8));
    let mut invalidated = false;

    // --- Real-time render loop: ZERO heap allocations, ZERO locks, ZERO I/O ---
    while running.load(Ordering::Acquire) {
        if let Some(ev) = &event_guard {
            // SAFETY: `ev` is valid; 200 ms timeout lets thread observe `running == false`.
            let wait = unsafe { WaitForSingleObject(ev.0, 200) };
            if wait != WAIT_OBJECT_0 {
                continue;
            }
        } else {
            thread::sleep(timer_sleep);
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

        if is_fast_path {
            let samples_needed = avail_frames as usize * src_channels;
            // SAFETY: WASAPI guarantees `raw_ptr` points to `avail_frames * src_channels` `f32` samples.
            let dst = unsafe {
                std::slice::from_raw_parts_mut(raw_ptr.cast::<f32>(), samples_needed)
            };

            let read = pop_frames(consumer, dst, src_channels);
            if read < samples_needed {
                underruns.fetch_add(1, Ordering::Relaxed);
                let padded_frames = ((samples_needed - read) / src_channels) as u64;
                timing
                    .zero_padded_frames
                    .fetch_add(padded_frames, Ordering::Relaxed);
            }
        } else {
            let out_frames = avail_frames as usize;
            let in_frames = if config.sample_rate == active_mode.sample_rate {
                out_frames
            } else {
                ((out_frames as f64 * (src_sr / dst_sr)).round() as usize).clamp(1, max_in_frames)
            };
            let samples_needed = in_frames * src_channels;
            let scratch = &mut src_scratch[..samples_needed];
            let read = pop_frames(consumer, scratch, src_channels);
            if read < samples_needed {
                underruns.fetch_add(1, Ordering::Relaxed);
                let padded_frames = ((samples_needed - read) / src_channels) as u64;
                timing
                    .zero_padded_frames
                    .fetch_add(padded_frames, Ordering::Relaxed);
            }

            for of in 0..out_frames {
                let (i0, i1, frac) = if config.sample_rate == active_mode.sample_rate {
                    (of, of, 0.0_f32)
                } else {
                    let pos = if out_frames > 1 && in_frames > 1 {
                        (of as f64 / (out_frames - 1) as f64) * (in_frames - 1) as f64
                    } else {
                        0.0
                    };
                    let idx0 = (pos.floor() as usize).min(in_frames - 1);
                    let idx1 = (idx0 + 1).min(in_frames - 1);
                    (idx0, idx1, (pos - idx0 as f64) as f32)
                };

                for ch in 0..dst_channels {
                    let s = if dst_channels == 1 && src_channels >= 2 {
                        let l0 = scratch[i0 * src_channels];
                        let r0 = scratch[i0 * src_channels + 1];
                        let l1 = scratch[i1 * src_channels];
                        let r1 = scratch[i1 * src_channels + 1];
                        0.5 * ((l0 + (l1 - l0) * frac) + (r0 + (r1 - r0) * frac))
                    } else if ch < src_channels {
                        let s0 = scratch[i0 * src_channels + ch];
                        let s1 = scratch[i1 * src_channels + ch];
                        s0 + (s1 - s0) * frac
                    } else if src_channels == 1 {
                        let s0 = scratch[i0 * src_channels];
                        let s1 = scratch[i1 * src_channels];
                        s0 + (s1 - s0) * frac
                    } else {
                        0.0
                    };
                    unsafe {
                        write_output_sample(
                            raw_ptr,
                            of * dst_channels + ch,
                            s,
                            active_mode.sample_format,
                        );
                    }
                }
            }
        }

        // SAFETY: Releasing exactly `avail_frames` obtained from `GetBuffer`.
        if let Err(e) = unsafe { render_client.ReleaseBuffer(avail_frames, 0) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                invalidated = true;
            }
            break;
        }
        rendered_frames.fetch_add(u64::from(avail_frames), Ordering::Relaxed);

        // Publish live OS buffer depth and hardware clock progress for total-pipeline drift-lock.
        let queued_padding = padding.saturating_add(avail_frames).min(buffer_frames);
        timing
            .os_padding_frames
            .store(queued_padding, Ordering::Relaxed);
        if let Some(clk) = &audio_clock {
            let mut pos: u64 = 0;
            let mut qpc: u64 = 0;
            if unsafe { clk.GetPosition(&mut pos, Some(&mut qpc)) }.is_ok() {
                timing.clock_position.store(pos, Ordering::Relaxed);
                timing.clock_qpc_100ns.store(qpc, Ordering::Relaxed);
            }
        }
        timing.valid.store(true, Ordering::Release);
    }

    // SAFETY: Stop stream cleanly on exit.
    let _ = unsafe { client.Stop() };
    if let Some(ev) = &event_guard {
        let _ = unsafe { SetEvent(ev.0) };
    }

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
        let timing = Arc::clone(&self.timing);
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
                        &timing,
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

    fn zero_padded_frames(&self) -> u64 {
        self.timing.zero_padded_frames.load(Ordering::Relaxed)
    }

    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        self.timing.snapshot()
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
                WaveFormatBuffer::Plain(wfx) => {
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
                WaveFormatBuffer::Extensible(_) => {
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
                WaveFormatBuffer::Extensible(ext) => {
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
                WaveFormatBuffer::Plain(_) => {
                    panic!("expected WAVEFORMATEXTENSIBLE for {channels} channels");
                }
            }
        }
    }

    #[test]
    fn write_output_sample_encodes_all_pcm_and_float_formats() {
        let mut f32_buf = [0.0_f32; 2];
        unsafe {
            write_output_sample(f32_buf.as_mut_ptr().cast(), 0, 0.25, OutputSampleFormat::F32);
            write_output_sample(f32_buf.as_mut_ptr().cast(), 1, -0.5, OutputSampleFormat::F32);
        }
        assert_eq!(f32_buf, [0.25, -0.5]);

        let mut i16_buf = [0_i16; 3];
        unsafe {
            write_output_sample(i16_buf.as_mut_ptr().cast(), 0, 1.5, OutputSampleFormat::I16);
            write_output_sample(i16_buf.as_mut_ptr().cast(), 1, -1.5, OutputSampleFormat::I16);
            write_output_sample(i16_buf.as_mut_ptr().cast(), 2, 0.5, OutputSampleFormat::I16);
        }
        assert_eq!(i16_buf[0], i16::MAX);
        assert_eq!(i16_buf[1], -i16::MAX);
        assert!((i16_buf[2] - 16_384).abs() <= 1);

        let mut i24_buf = [0_u8; 9];
        unsafe {
            write_output_sample(i24_buf.as_mut_ptr(), 0, 1.0, OutputSampleFormat::I24);
            write_output_sample(i24_buf.as_mut_ptr(), 1, -1.0, OutputSampleFormat::I24);
            write_output_sample(i24_buf.as_mut_ptr(), 2, 0.0, OutputSampleFormat::I24);
        }
        assert_eq!(&i24_buf[0..3], &[0xFF, 0xFF, 0x7F]);
        assert_eq!(&i24_buf[3..6], &[0x01, 0x00, 0x80]);
        assert_eq!(&i24_buf[6..9], &[0x00, 0x00, 0x00]);

        let mut i24_in_32_buf = [0_i32; 2];
        unsafe {
            write_output_sample(
                i24_in_32_buf.as_mut_ptr().cast(),
                0,
                1.0,
                OutputSampleFormat::I24In32,
            );
            write_output_sample(
                i24_in_32_buf.as_mut_ptr().cast(),
                1,
                -1.0,
                OutputSampleFormat::I24In32,
            );
        }
        assert_eq!(i24_in_32_buf[0], 8_388_607 << 8);
        assert_eq!(i24_in_32_buf[1], (-8_388_607) << 8);

        let mut i32_buf = [0_i32; 2];
        unsafe {
            write_output_sample(i32_buf.as_mut_ptr().cast(), 0, 1.0, OutputSampleFormat::I32);
            write_output_sample(i32_buf.as_mut_ptr().cast(), 1, -1.0, OutputSampleFormat::I32);
        }
        assert_eq!(i32_buf[0], i32::MAX);
        assert_eq!(i32_buf[1], -i32::MAX);
    }

    #[test]
    fn aligned_hns_and_shared_engine_period_helpers_behave_as_expected() {
        // 480 frames @ 48 kHz = exactly 100,000 HNS (10 ms)
        assert_eq!(compute_aligned_hns_duration(480, 48_000), 100_000);
        // 512 frames @ 44.1 kHz = 116,100 HNS rounded
        assert_eq!(compute_aligned_hns_duration(512, 44_100), 116_100);

        // Snap 480-frame request to multiple of 64 frames above min=128 up to max=1024.
        // 128 + 5*64 = 448, 128 + 6*64 = 512 -> nearest to 480 is 448 or 512 (32 away each).
        assert_eq!(select_shared_engine_period(256, 128, 1024, 64), 256);
        assert_eq!(select_shared_engine_period(32, 128, 1024, 64), 128);
        assert_eq!(select_shared_engine_period(2048, 128, 1024, 64), 1024);
    }

    #[test]
    fn exclusive_candidate_formats_parse_back_consistently() {
        for (fmt, ch) in [
            (OutputSampleFormat::F32, 2u16),
            (OutputSampleFormat::I32, 2),
            (OutputSampleFormat::I24In32, 2),
            (OutputSampleFormat::I24, 2),
            (OutputSampleFormat::I16, 2),
            (OutputSampleFormat::I24In32, 6),
        ] {
            let buf = build_exclusive_candidate_format(48_000, ch, fmt);
            let parsed = unsafe { parse_output_mix_format(buf.as_waveformat_ptr(), 10) }
                .expect("should parse candidate");
            assert_eq!(parsed.sample_rate, 48_000);
            assert_eq!(parsed.channels, usize::from(ch));
            assert_eq!(parsed.sample_format, fmt);
        }
    }
}
