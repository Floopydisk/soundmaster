//! Virtual Audio Endpoint integration layer.
//!
//! # Why a Virtual Driver Is Needed on Windows
//! Windows Core Audio (`MMDevice` / WASAPI) does not expose a user-mode API to register
//! a brand-new playback device in the Sound Control Panel. To act as the OS default
//! soundcard and intercept all application audio cleanly before it reaches physical
//! hardware, SoundMaster pairs with a lightweight SysVAD-derived WDM/UMDF virtual audio
//! render endpoint (see `docs/WINDOWS_DRIVER_GUIDE.md`) — or a compatible virtual audio
//! cable driver (e.g., VB-Cable).
//!
//! # Two Operating Modes
//! 1. **Production Virtual Endpoint Mode:** Locates the installed virtual playback device
//!    matching `name_pattern` (default `"SoundMaster Virtual"`) and opens a low-latency
//!    WASAPI loopback capture session on it. System apps play into the virtual sink, and
//!    our engine routes the processed audio to every physical output.
//! 2. **Immediate-Testing Fallback Mode:** If no virtual driver is installed yet, falls
//!    back to WASAPI loopback capture on the current default playback endpoint so DSP,
//!    routing, and multi-output fan-out can be developed and tested on day one.

use crate::enumerator::WasapiDeviceEnumerator;
use crate::wasapi_cap::WasapiLoopbackCapture;
use anyhow::{bail, Result};
use engine_core::rt::Wakeup;
use engine_core::traits::{DeviceEnumerator, DeviceInfo, DeviceType, StreamConfig};
use std::sync::Arc;

/// Indicates whether capture is bound to a dedicated virtual soundcard or the fallback loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSourceMode {
    /// Dedicated virtual playback endpoint (SysVAD / Virtual Cable).
    VirtualEndpoint,
    /// Fallback WASAPI loopback on the OS default playback endpoint.
    LoopbackFallback,
}

/// Manages discovery and capture binding for SoundMaster's virtual audio input endpoint.
#[derive(Debug, Clone)]
pub struct VirtualEndpointManager {
    name_pattern: String,
    enumerator: WasapiDeviceEnumerator,
}

impl Default for VirtualEndpointManager {
    fn default() -> Self {
        Self::new("SoundMaster Virtual")
    }
}

impl VirtualEndpointManager {
    /// Create a manager searching for virtual playback devices whose friendly name
    /// contains `name_pattern` (case-insensitive).
    #[must_use]
    pub fn new(name_pattern: impl Into<String>) -> Self {
        Self {
            name_pattern: name_pattern.into(),
            enumerator: WasapiDeviceEnumerator::new(),
        }
    }

    /// Search active Windows render endpoints for a matching virtual audio endpoint.
    pub fn find_virtual_endpoint(&self) -> Result<Option<DeviceInfo>> {
        let outputs = self.enumerator.enumerate_outputs()?;
        let needle = self.name_pattern.to_ascii_lowercase();

        // Priority 1: Exact substring match on configured pattern (e.g., "SoundMaster Virtual").
        if let Some(dev) = outputs
            .iter()
            .find(|d| d.name.to_ascii_lowercase().contains(&needle))
        {
            return Ok(Some(dev.clone()));
        }

        // Priority 2: Any known virtual audio cable endpoint installed on the host.
        if let Some(dev) = outputs
            .iter()
            .find(|d| d.device_type == DeviceType::Virtual)
        {
            return Ok(Some(dev.clone()));
        }

        Ok(None)
    }

    /// Resolve the best capture endpoint: prefers the dedicated virtual audio endpoint,
    /// falling back to the OS default playback device if none is installed.
    pub fn resolve_capture_endpoint(&self) -> Result<(DeviceInfo, CaptureSourceMode)> {
        if let Some(vdev) = self.find_virtual_endpoint()? {
            tracing::info!(
                device = %vdev.name,
                "bound to dedicated Windows virtual audio endpoint"
            );
            return Ok((vdev, CaptureSourceMode::VirtualEndpoint));
        }

        if let Some(default_dev) = self.enumerator.default_output()? {
            tracing::warn!(
                device = %default_dev.name,
                pattern = %self.name_pattern,
                "virtual audio endpoint not found; falling back to WASAPI loopback on default device \
                 (see docs/WINDOWS_DRIVER_GUIDE.md to install the SysVAD virtual endpoint)"
            );
            return Ok((default_dev, CaptureSourceMode::LoopbackFallback));
        }

        bail!("no active Windows audio playback endpoints available for capture")
    }

    /// Create a [`WasapiLoopbackCapture`] stream bound to the resolved virtual or fallback
    /// endpoint, feeding captured `f32` audio into `producer` and optionally notifying `wakeup`.
    pub fn create_capture_stream(
        &self,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Result<(WasapiLoopbackCapture, CaptureSourceMode)> {
        let (device, mode) = self.resolve_capture_endpoint()?;
        let mut stream = WasapiLoopbackCapture::new(device, config.clone(), producer);
        if let Some(w) = wakeup {
            stream = stream.with_wakeup(w);
        }
        Ok((stream, mode))
    }
}
