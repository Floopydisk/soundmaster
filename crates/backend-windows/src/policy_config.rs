//! Windows default audio endpoint management via COM `IPolicyConfig` with
//! crash-safe persistence and automatic RAII restore on exit.
//!
//! When SoundMaster binds to a virtual playback endpoint (`SoundMaster Virtual Audio`
//! or a compatible signed virtual cable like `CABLE Input`), it saves the user's
//! current physical default playback endpoint and switches Windows' default playback
//! device (`eConsole`, `eMultimedia`, `eCommunications`) to the virtual endpoint so
//! all system applications flow cleanly through SoundMaster's DSP graph.
//!
//! Dropping [`DefaultEndpointGuard`] (or calling [`DefaultEndpointGuard::restore`])
//! immediately restores the original physical default device.

use crate::enumerator::ComGuard;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Media::Audio::{eCommunications, eConsole, eMultimedia};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

/// `CLSID_PolicyConfigClient` (`{870af99c-171d-4f9e-af0d-e63df40c2bc9}`).
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870a_f99c_171d_4f9e_af0d_e63d_f40c_2bc9);

#[allow(non_snake_case, clippy::missing_safety_doc)]
mod com_iface {
    use std::ffi::c_void;
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Media::Audio::ERole;

    /// Undocumented-but-standard Windows 7/8/10/11 `IPolicyConfig` COM interface
    /// (`{f8679f50-850a-41cf-9c72-430f290290c8}`) used to switch the OS default audio endpoint.
    #[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub(super) unsafe trait IPolicyConfig: windows_core::IUnknown {
        unsafe fn GetMixFormat(&self, device_id: PCWSTR, format: *mut *mut c_void) -> HRESULT;
        unsafe fn GetDeviceFormat(
            &self,
            device_id: PCWSTR,
            default: i32,
            format: *mut *mut c_void,
        ) -> HRESULT;
        unsafe fn ResetDeviceFormat(&self, device_id: PCWSTR) -> HRESULT;
        unsafe fn SetDeviceFormat(
            &self,
            device_id: PCWSTR,
            endpoint_format: *const c_void,
            mix_format: *const c_void,
        ) -> HRESULT;
        unsafe fn GetProcessingPeriod(
            &self,
            device_id: PCWSTR,
            default: i32,
            default_period: *mut i64,
            min_period: *mut i64,
        ) -> HRESULT;
        unsafe fn SetProcessingPeriod(&self, device_id: PCWSTR, period: *const i64) -> HRESULT;
        unsafe fn GetShareMode(&self, device_id: PCWSTR, mode: *mut c_void) -> HRESULT;
        unsafe fn SetShareMode(&self, device_id: PCWSTR, mode: *const c_void) -> HRESULT;
        unsafe fn GetPropertyValue(
            &self,
            device_id: PCWSTR,
            key: *const c_void,
            value: *mut c_void,
        ) -> HRESULT;
        unsafe fn SetPropertyValue(
            &self,
            device_id: PCWSTR,
            key: *const c_void,
            value: *const c_void,
        ) -> HRESULT;
        unsafe fn SetDefaultEndpoint(&self, device_id: PCWSTR, role: ERole) -> HRESULT;
        unsafe fn SetEndpointVisibility(&self, device_id: PCWSTR, visible: i32) -> HRESULT;
    }

    pub(super) unsafe fn set_default_endpoint_raw(
        policy: &IPolicyConfig,
        device_id: PCWSTR,
        role: ERole,
    ) -> HRESULT {
        // SAFETY: Caller guarantees `device_id` is a valid null-terminated UTF-16 string.
        unsafe { policy.SetDefaultEndpoint(device_id, role) }
    }
}
use com_iface::{set_default_endpoint_raw, IPolicyConfig};

/// Switch Windows' default audio endpoint across all three standard roles
/// (`eConsole`, `eMultimedia`, and `eCommunications`).
pub fn set_default_endpoint(device_id: &str) -> Result<()> {
    if device_id.is_empty() {
        anyhow::bail!("cannot set empty device ID as Windows default endpoint");
    }

    let _com = ComGuard::init_mta()?;

    // SAFETY: Standard COM activation of `CLSID_PolicyConfigClient` implementing `IPolicyConfig`.
    let policy: IPolicyConfig = unsafe {
        CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
            .context("failed to instantiate Windows IPolicyConfig COM client")?
    };

    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    let ptr = PCWSTR(wide.as_ptr());

    for role in [eConsole, eMultimedia, eCommunications] {
        // SAFETY: `ptr` points to a valid null-terminated UTF-16 string alive across the call.
        let hr = unsafe { set_default_endpoint_raw(&policy, ptr, role) };
        hr.ok().with_context(|| {
            format!("IPolicyConfig::SetDefaultEndpoint failed for role {role:?}")
        })?;
    }

    Ok(())
}

/// Resolve the crash-recovery state file storing the previous physical default endpoint ID.
#[must_use]
pub fn default_recovery_state_path() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata)
            .join("SoundMaster")
            .join("previous_default_endpoint.txt");
    }
    PathBuf::from("previous_default_endpoint.txt")
}

/// Read a previously persisted physical default device ID, if present and non-empty.
#[must_use]
pub fn load_saved_physical_default(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn save_physical_default(path: &Path, device_id: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, device_id);
}

fn clear_saved_physical_default(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// RAII guard managing Windows default playback endpoint interception.
///
/// Switches Windows' default output to `virtual_device_id` on [`Self::engage`] and
/// guarantees restoration back to `previous_physical_id` on [`Self::restore`] or [`Drop`].
pub struct DefaultEndpointGuard {
    virtual_device_id: String,
    previous_physical_id: Option<String>,
    previous_physical_name: Option<String>,
    recovery_path: PathBuf,
    engaged: bool,
}

impl DefaultEndpointGuard {
    /// Prepare a guard without switching the OS default yet.
    #[must_use]
    pub fn new(
        virtual_device_id: String,
        previous_physical_id: Option<String>,
        previous_physical_name: Option<String>,
    ) -> Self {
        Self::with_recovery_path(
            virtual_device_id,
            previous_physical_id,
            previous_physical_name,
            default_recovery_state_path(),
        )
    }

    #[must_use]
    pub fn with_recovery_path(
        virtual_device_id: String,
        previous_physical_id: Option<String>,
        previous_physical_name: Option<String>,
        recovery_path: PathBuf,
    ) -> Self {
        Self {
            virtual_device_id,
            previous_physical_id,
            previous_physical_name,
            recovery_path,
            engaged: false,
        }
    }

    /// Engage system audio interception by switching the Windows default playback
    /// endpoint to `virtual_device_id` and persisting the physical fallback ID to disk.
    pub fn engage(&mut self) -> Result<()> {
        if self.engaged {
            return Ok(());
        }
        if let Some(prev_id) = &self.previous_physical_id {
            save_physical_default(&self.recovery_path, prev_id);
        }
        set_default_endpoint(&self.virtual_device_id)?;
        self.engaged = true;
        tracing::info!(
            virtual_id = %self.virtual_device_id,
            previous_default = ?self.previous_physical_name,
            "switched Windows default playback device to virtual endpoint"
        );
        Ok(())
    }

    /// Restore the saved physical playback device as the Windows default endpoint.
    pub fn restore(&mut self) -> Result<()> {
        if !self.engaged {
            return Ok(());
        }
        self.engaged = false;
        if let Some(prev_id) = &self.previous_physical_id {
            let res = set_default_endpoint(prev_id);
            clear_saved_physical_default(&self.recovery_path);
            res?;
            tracing::info!(
                restored_id = %prev_id,
                restored_name = ?self.previous_physical_name,
                "restored previous Windows default playback device"
            );
        } else {
            clear_saved_physical_default(&self.recovery_path);
        }
        Ok(())
    }

    /// Whether Windows default-endpoint interception is currently engaged.
    #[inline]
    #[must_use]
    pub const fn is_engaged(&self) -> bool {
        self.engaged
    }

    /// The ID of the physical playback device saved for restoration.
    #[inline]
    #[must_use]
    pub fn previous_physical_id(&self) -> Option<&str> {
        self.previous_physical_id.as_deref()
    }

    /// The friendly name of the physical playback device saved for restoration.
    #[inline]
    #[must_use]
    pub fn previous_physical_name(&self) -> Option<&str> {
        self.previous_physical_name.as_deref()
    }
}

impl Drop for DefaultEndpointGuard {
    fn drop(&mut self) {
        if self.engaged {
            if let Err(err) = self.restore() {
                tracing::warn!("failed to restore previous Windows default audio device: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_state_round_trip() {
        let path = std::env::temp_dir().join(format!(
            "soundmaster_policy_recovery_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        assert!(load_saved_physical_default(&path).is_none());

        save_physical_default(&path, "{0.0.0.00000000}.{1111-2222}");
        assert_eq!(
            load_saved_physical_default(&path).as_deref(),
            Some("{0.0.0.00000000}.{1111-2222}")
        );

        clear_saved_physical_default(&path);
        assert!(load_saved_physical_default(&path).is_none());
    }
}
