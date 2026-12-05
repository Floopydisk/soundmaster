//! Windows Core Audio (`IMMDeviceEnumerator` & `IMMNotificationClient`) device
//! enumeration, endpoint classification, and real-time hot-plug notifications.

use anyhow::{Context, Result};
use engine_core::traits::{DeviceChangeListener, DeviceEnumerator, DeviceInfo, DeviceType};
use std::sync::Arc;
use windows::core::{implement, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

/// `PKEY_AudioEndpoint_FormFactor` (`{1da5d803-d492-4edd-8c23-e0c0ffee7f0e}, 0`).
const PKEY_AUDIO_ENDPOINT_FORM_FACTOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x1da5_d803_d492_4edd_8c23_e0c0_ffee_7f0e),
    pid: 0,
};

/// RAII wrapper ensuring `CoInitializeEx(COINIT_MULTITHREADED)` is paired with `CoUninitialize`.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn init_mta() -> Result<Self> {
        // SAFETY: Standard per-thread COM initialization.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
            // Thread already initialized COM in STA mode; usable without uninitializing.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(anyhow::anyhow!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches a successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Convert a `PWSTR` returned by Windows COM into a Rust `String` and free via `CoTaskMemFree`.
///
/// # Safety
/// `ptr` must have been allocated by the COM task allocator (e.g., `IMMDevice::GetId`).
unsafe fn pwstr_to_string_and_free(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Caller guarantees valid COM-allocated null-terminated UTF-16 string.
    let s = unsafe { ptr.to_string().unwrap_or_default() };
    // SAFETY: Caller guarantees allocation came from COM task allocator.
    unsafe { CoTaskMemFree(Some(ptr.0.cast())) };
    s
}

/// Returns `true` only for known local loopback virtual cable drivers that SoundMaster
/// intercepts or that would create an internal audio feedback loop if rendered into directly.
/// Playback endpoints that happen to include the word `"virtual"` (such as `spacedesk virtual Speaker`
/// or VR/spatial headsets) return `false` so they remain normal selectable outputs.
fn is_loopback_virtual_driver(lower_name: &str) -> bool {
    if lower_name.contains("soundmaster")
        || lower_name.contains("virtual audio driver by mtt")
        || lower_name.contains("virtual mic driver by mtt")
        || lower_name.contains("mtt virtual audio")
        || lower_name.contains("vb-audio virtual cable")
        || lower_name.contains("virtual audio cable")
        || lower_name.contains("hi-fi cable")
        || (lower_name.contains("vb-audio") && lower_name.contains("cable"))
    {
        return true;
    }

    !lower_name.contains("spacedesk")
        && (lower_name.contains("cable input")
            || lower_name.contains("cable in ")
            || lower_name.contains("cable output"))
}

/// Classify a Windows audio endpoint into [`DeviceType`] from its friendly name
/// and `EndpointFormFactor` property.
fn classify_device(name: &str, form_factor: Option<u32>) -> DeviceType {
    let lower = name.to_ascii_lowercase();
    // NVIDIA Virtual Audio Device is a GPU/display stub, not a loopback virtual soundcard.
    if lower.contains("nvidia") {
        return DeviceType::Hdmi;
    }
    if is_loopback_virtual_driver(&lower) {
        return DeviceType::Virtual;
    }
    if lower.contains("bluetooth")
        || lower.contains("bt-")
        || lower.contains("bt ")
        || lower.contains("hands-free")
        || lower.contains("airpods")
        || lower.contains("bose")
        || lower.contains("sony wh-")
        || lower.contains("a2dp")
    {
        return DeviceType::Bluetooth;
    }
    if lower.contains("usb") || lower.contains("dac") || lower.contains("focusrite") {
        return DeviceType::UsbDac;
    }
    if lower.contains("hdmi") || lower.contains("displayport") || lower.contains("intel(r) display")
    {
        return DeviceType::Hdmi;
    }

    // EndpointFormFactor values from Windows SDK mmdeviceapi.h:
    // 1 = Speakers, 3 = Headphones, 5 = Headset, 6 = Handset, 8 = SPDIF, 9 = DigitalAudioDisplayDevice (HDMI/DP)
    match form_factor {
        Some(1) => DeviceType::Speakers,
        Some(3 | 5 | 6) => DeviceType::Headphones,
        Some(8 | 9) => DeviceType::Hdmi,
        _ if lower.contains("speaker") => DeviceType::Speakers,
        _ if lower.contains("headphone") || lower.contains("headset") => DeviceType::Headphones,
        _ => DeviceType::Unknown,
    }
}

/// Extract [`DeviceInfo`] metadata from an `IMMDevice` COM handle.
pub(crate) fn inspect_device(device: &IMMDevice, default_id: Option<&str>) -> Result<DeviceInfo> {
    // SAFETY: Valid `IMMDevice` COM pointer.
    let id = unsafe {
        let raw = device.GetId().context("IMMDevice::GetId failed")?;
        pwstr_to_string_and_free(raw)
    };

    // SAFETY: Reading read-only endpoint property store.
    let (name, form_factor) = unsafe {
        let store = device
            .OpenPropertyStore(STGM_READ)
            .context("IMMDevice::OpenPropertyStore failed")?;

        let friendly = match store.GetValue(&PKEY_Device_FriendlyName) {
            Ok(prop) => {
                let s = prop.to_string();
                if s.is_empty() {
                    "Unknown Audio Device".to_string()
                } else {
                    s
                }
            }
            Err(_) => "Unknown Audio Device".to_string(),
        };

        let ff = store
            .GetValue(&PKEY_AUDIO_ENDPOINT_FORM_FACTOR)
            .ok()
            .and_then(|pv| u32::try_from(&pv).ok());

        (friendly, ff)
    };

    // Query mix format for current sample rate and channel count.
    // SAFETY: Activating `IAudioClient` and freeing returned `WAVEFORMATEX` via `CoTaskMemFree`.
    let (sample_rate, channels) = unsafe {
        match device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
            Ok(client) => match client.GetMixFormat() {
                Ok(fmt_ptr) if !fmt_ptr.is_null() => {
                    let sr = (*fmt_ptr).nSamplesPerSec;
                    let ch = (*fmt_ptr).nChannels;
                    CoTaskMemFree(Some(fmt_ptr.cast()));
                    (sr, ch)
                }
                _ => (48_000, 2),
            },
            Err(_) => (48_000, 2),
        }
    };

    let is_default = default_id.is_some_and(|def| def == id);
    let device_type = classify_device(&name, form_factor);

    Ok(DeviceInfo {
        id,
        name,
        sample_rate,
        channels,
        is_default,
        device_type,
    })
}

/// Helper creating an `IMMDeviceEnumerator` COM instance on the current thread.
pub(crate) fn create_enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: Standard COM activation of `MMDeviceEnumerator` in-process server.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("failed to instantiate MMDeviceEnumerator")
}

/// Find a specific `IMMDevice` by endpoint ID, or return the system default render device
/// when `device_id` is empty.
pub(crate) fn find_imm_device(device_id: &str) -> Result<IMMDevice> {
    let enumerator = create_enumerator()?;
    if device_id.is_empty() {
        // SAFETY: Valid COM enumerator.
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .context("failed to get default render audio endpoint")
    } else {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid null-terminated UTF-16 slice alive across the call.
        unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
            .with_context(|| format!("failed to open WASAPI device with ID '{device_id}'"))
    }
}

/// Native Windows WASAPI device enumerator implementing [`DeviceEnumerator`].
#[derive(Debug, Default, Clone)]
pub struct WasapiDeviceEnumerator;

impl WasapiDeviceEnumerator {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Enumerate all active Windows capture (`eCapture`) audio endpoints (used to find
    /// paired virtual cable outputs such as `"CABLE Output (VB-Audio Virtual Cable)"`).
    pub fn enumerate_captures(&self) -> Result<Vec<DeviceInfo>> {
        let _com = ComGuard::init_mta()?;
        let enumerator = create_enumerator()?;

        // SAFETY: Valid COM enumerator.
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
            .ok()
            .and_then(|dev| {
                // SAFETY: Valid `IMMDevice`.
                unsafe { dev.GetId().ok().map(|p| pwstr_to_string_and_free(p)) }
            });

        // SAFETY: Valid COM enumerator.
        let collection = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) }
            .context("EnumAudioEndpoints(eCapture, ACTIVE) failed")?;

        // SAFETY: Valid `IMMDeviceCollection`.
        let count = unsafe { collection.GetCount() }.context("GetCount failed")?;
        let mut devices = Vec::with_capacity(count as usize);

        for i in 0..count {
            // SAFETY: `i < count` on valid collection.
            if let Ok(dev) = unsafe { collection.Item(i) } {
                match inspect_device(&dev, default_id.as_deref()) {
                    Ok(info) => devices.push(info),
                    Err(err) => tracing::warn!("skipping capture device index {i}: {err}"),
                }
            }
        }

        Ok(devices)
    }
}

impl DeviceEnumerator for WasapiDeviceEnumerator {
    fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
        let _com = ComGuard::init_mta()?;
        let enumerator = create_enumerator()?;

        // SAFETY: Valid COM enumerator.
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|dev| {
                // SAFETY: Valid `IMMDevice`.
                unsafe { dev.GetId().ok().map(|p| pwstr_to_string_and_free(p)) }
            });

        // SAFETY: Valid COM enumerator.
        let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
            .context("EnumAudioEndpoints(eRender, ACTIVE) failed")?;

        // SAFETY: Valid `IMMDeviceCollection`.
        let count = unsafe { collection.GetCount() }.context("GetCount failed")?;
        let mut devices = Vec::with_capacity(count as usize);

        for i in 0..count {
            // SAFETY: `i < count` on valid collection.
            if let Ok(dev) = unsafe { collection.Item(i) } {
                match inspect_device(&dev, default_id.as_deref()) {
                    Ok(info) => devices.push(info),
                    Err(err) => tracing::warn!("skipping audio device index {i}: {err}"),
                }
            }
        }

        Ok(devices)
    }

    fn default_output(&self) -> Result<Option<DeviceInfo>> {
        let _com = ComGuard::init_mta()?;
        let enumerator = create_enumerator()?;

        // SAFETY: Valid COM enumerator.
        let Ok(dev) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
            return Ok(None);
        };
        let info = inspect_device(&dev, None)?;
        Ok(Some(DeviceInfo {
            is_default: true,
            ..info
        }))
    }
}

/// COM `IMMNotificationClient` bridge forwarding Windows hot-plug, unplug,
/// and default-device events to a platform-agnostic [`DeviceChangeListener`].
#[implement(IMMNotificationClient)]
struct NotificationClientBridge {
    listener: Arc<dyn DeviceChangeListener>,
}

impl IMMNotificationClient_Impl for NotificationClientBridge_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        // SAFETY: `pwstrdeviceid` is provided by Windows Core Audio for this callback.
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        tracing::info!(device_id = %id, state = dwnewstate.0, "WASAPI device state changed");

        if dwnewstate == DEVICE_STATE_ACTIVE {
            if let Ok(dev) = find_imm_device(&id) {
                if let Ok(info) = inspect_device(&dev, None) {
                    self.listener.on_device_added(&info);
                }
            }
        } else {
            self.listener.on_device_removed(&id);
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        // SAFETY: `pwstrdeviceid` is provided by Windows Core Audio for this callback.
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        tracing::info!(device_id = %id, "WASAPI device added");
        if let Ok(dev) = find_imm_device(&id) {
            if let Ok(info) = inspect_device(&dev, None) {
                self.listener.on_device_added(&info);
            }
        }
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        // SAFETY: `pwstrdeviceid` is provided by Windows Core Audio for this callback.
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        tracing::info!(device_id = %id, "WASAPI device removed");
        self.listener.on_device_removed(&id);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            // SAFETY: `pwstrdefaultdeviceid` is provided by Windows Core Audio.
            let id = unsafe { pwstrdefaultdeviceid.to_string().unwrap_or_default() };
            tracing::info!(device_id = %id, "WASAPI default render endpoint changed");
            if let Ok(dev) = find_imm_device(&id) {
                if let Ok(mut info) = inspect_device(&dev, Some(&id)) {
                    info.is_default = true;
                    self.listener.on_default_changed(&info);
                }
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Active registration of an [`IMMNotificationClient`] with Windows Core Audio.
///
/// Automatically unregisters on [`Drop`].
pub struct HotPlugMonitor {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    _com: ComGuard,
}

impl HotPlugMonitor {
    /// Register `listener` for live Windows audio device hot-plug notifications.
    pub fn register(listener: Arc<dyn DeviceChangeListener>) -> Result<Self> {
        let com = ComGuard::init_mta()?;
        let enumerator = create_enumerator()?;
        let client: IMMNotificationClient = NotificationClientBridge { listener }.into();

        // SAFETY: `enumerator` and `client` are valid COM pointers kept alive in `Self`.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
            .context("RegisterEndpointNotificationCallback failed")?;

        tracing::info!("registered WASAPI hot-plug device notification monitor");
        Ok(Self {
            enumerator,
            client,
            _com: com,
        })
    }
}

impl Drop for HotPlugMonitor {
    fn drop(&mut self) {
        // SAFETY: Matches `RegisterEndpointNotificationCallback` in `register`.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_device_keeps_third_party_virtual_playback_outputs_enabled() {
        assert_eq!(
            classify_device("Speakers (spacedesk virtual Speaker)", Some(1)),
            DeviceType::Speakers
        );
        assert_eq!(
            classify_device("Speakers (spacedesk virtual Speaker)", None),
            DeviceType::Speakers
        );
        assert_eq!(
            classify_device("Headphones (Oculus Virtual Audio Device)", Some(3)),
            DeviceType::Headphones
        );
        assert_eq!(
            classify_device("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)", Some(1)),
            DeviceType::Speakers
        );

        assert_eq!(
            classify_device("CABLE Input (VB-Audio Virtual Cable)", Some(1)),
            DeviceType::Virtual
        );
        assert_eq!(
            classify_device("CABLE In 16ch (VB-Audio Virtual Cable)", Some(1)),
            DeviceType::Virtual
        );
        assert_eq!(
            classify_device("SoundMaster Virtual Audio", Some(1)),
            DeviceType::Virtual
        );
        assert_eq!(
            classify_device("Speakers (Virtual Audio Driver by MTT)", Some(1)),
            DeviceType::Virtual
        );
        assert_eq!(
            classify_device("Microphone Array (Virtual Mic Driver by MTT)", None),
            DeviceType::Virtual
        );
    }
}
