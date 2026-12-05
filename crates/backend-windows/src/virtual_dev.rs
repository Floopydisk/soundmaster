//! Virtual Audio Endpoint discovery, priority selection, and capture binding.
//!
//! # Operating Modes
//! 1. **Production Virtual Endpoint Mode (`VirtualEndpoint`):**
//!    Locates a virtual playback device in strict priority order:
//!    - Priority 1: First-party `"SoundMaster Virtual"` driver endpoint (`ROOT\SoundMasterVAD`).
//!    - Priority 2: Bundled signed kernel audio driver `"Virtual Audio Driver by MTT"`
//!      (`ROOT\VirtualAudioDriver`, shipped in `drivers/mit-signed-vad`).
//!    - Priority 3: A standard signed stereo virtual cable (e.g., `"CABLE Input (VB-Audio Virtual Cable)"`),
//!      explicitly preferring 2-channel endpoints over `16ch` variants and ignoring GPU virtual stubs.
//!      System apps play into the virtual sink (automatically promoted to Windows Default via
//!      [`crate::policy_config::DefaultEndpointGuard`]), and SoundMaster captures and routes the
//!      processed audio to physical speakers/DACs/headsets.
//! 2. **Fallback Mode (`LoopbackFallback`):**
//!    If no virtual driver is installed yet, falls back to WASAPI loopback capture on the current
//!    default playback endpoint.

use crate::enumerator::WasapiDeviceEnumerator;
use crate::policy_config::{default_recovery_state_path, load_saved_physical_default};
use crate::wasapi_cap::WasapiLoopbackCapture;
use anyhow::{bail, Result};
use engine_core::rt::Wakeup;
use engine_core::traits::{DeviceEnumerator, DeviceInfo, DeviceType, StreamConfig};
use std::sync::Arc;

/// Indicates whether capture is bound to a dedicated virtual soundcard or the fallback loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSourceMode {
    /// Dedicated virtual playback endpoint (`SoundMaster Virtual Audio` / VB-Cable).
    VirtualEndpoint,
    /// Fallback WASAPI loopback on the OS default playback endpoint.
    LoopbackFallback,
}

impl CaptureSourceMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VirtualEndpoint => "virtual-intercept",
            Self::LoopbackFallback => "loopback-fallback",
        }
    }
}

/// Score a virtual endpoint candidate so stereo first-party and standard VB-Cable
/// endpoints beat 16-channel variants and unrelated virtual devices.
fn rank_virtual_candidate(dev: &DeviceInfo, needle: &str) -> Option<u32> {
    let lower = dev.name.to_ascii_lowercase();
    if lower.contains("nvidia") {
        return None;
    }

    let mut score = 0u32;
    let matches_pattern = !needle.is_empty() && lower.contains(needle);
    let is_bundled_signed_vad =
        lower.contains("virtual audio driver by mtt") || lower.contains("mtt virtual audio");
    if matches_pattern {
        score += 1000;
    } else if is_bundled_signed_vad {
        score += 850;
    } else if dev.device_type == DeviceType::Virtual {
        score += 500;
    } else {
        return None;
    }

    // Strongly prefer stereo (2-channel) endpoints over 16ch / multi-channel virtual cables.
    if dev.channels == 2 {
        score += 200;
    } else if dev.channels <= 8 {
        score += 50;
    }

    if lower.contains("16ch") {
        score = score.saturating_sub(150);
    }
    if lower.contains("cable input") {
        score += 100;
    }
    if dev.is_default {
        score += 25;
    }

    Some(score)
}

/// Pick the highest-priority virtual endpoint from an enumerated render device list.
#[must_use]
pub fn select_best_virtual_endpoint(
    outputs: &[DeviceInfo],
    name_pattern: &str,
) -> Option<DeviceInfo> {
    let needle = name_pattern.trim().to_ascii_lowercase();
    outputs
        .iter()
        .filter_map(|dev| rank_virtual_candidate(dev, &needle).map(|score| (score, dev)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, dev)| dev.clone())
}

/// Determine the user's real physical default playback device before engaging
/// virtual default-endpoint interception (with crash-recovery fallback if Windows
/// was left pointing at the virtual device from a previous ungraceful exit).
#[must_use]
pub fn resolve_physical_default(
    outputs: &[DeviceInfo],
    current_default: Option<&DeviceInfo>,
    virtual_device_id: &str,
) -> Option<DeviceInfo> {
    // 1. If the current Windows default is already a real physical device, use it.
    if let Some(def) = current_default {
        if def.device_type != DeviceType::Virtual && def.id != virtual_device_id {
            return Some(def.clone());
        }
    }

    // 2. If a previous crash left Windows pointing at the virtual endpoint, recover
    //    the persisted physical default ID from disk if that device is still connected.
    if let Some(saved_id) = load_saved_physical_default(&default_recovery_state_path()) {
        if let Some(dev) = outputs
            .iter()
            .find(|d| d.id == saved_id && d.device_type != DeviceType::Virtual)
        {
            return Some(dev.clone());
        }
    }

    // 3. Otherwise pick the best available physical playback endpoint (Speakers / Headphones / USB DAC first).
    outputs
        .iter()
        .filter(|d| d.device_type != DeviceType::Virtual && d.id != virtual_device_id)
        .max_by_key(|d| match d.device_type {
            DeviceType::UsbDac => 5,
            DeviceType::Speakers => 4,
            DeviceType::Headphones => 3,
            DeviceType::Bluetooth => 2,
            DeviceType::Hdmi => 1,
            DeviceType::Unknown | DeviceType::Virtual => 0,
        })
        .cloned()
}

/// Find the paired `eCapture` endpoint for a duplex virtual audio cable render endpoint
/// (for example, `CABLE Input (VB-Audio Virtual Cable)` -> `CABLE Output (VB-Audio Virtual Cable)`).
///
/// Duplex virtual cable drivers route rendered audio straight to their paired capture
/// endpoint rather than exposing signal on render loopback.
#[must_use]
pub fn find_paired_capture_endpoint(
    render_device: &DeviceInfo,
    captures: &[DeviceInfo],
) -> Option<DeviceInfo> {
    let r_lower = render_device.name.to_ascii_lowercase();

    // Exact VB-Audio Virtual Cable pairing: "CABLE Input (...)" -> "CABLE Output (...)"
    if r_lower.contains("cable input") || r_lower.contains("vb-audio") {
        if let Some(cap) = captures.iter().find(|c| {
            let cl = c.name.to_ascii_lowercase();
            cl.contains("cable output") && cl.contains("vb-audio")
        }) {
            return Some(cap.clone());
        }
    }

    // Generic duplex virtual cable pairing: match parenthetical driver name (e.g. "(Virtual Audio Cable)")
    if let Some(paren_start) = render_device.name.find('(') {
        let suffix = render_device.name[paren_start..].to_ascii_lowercase();
        if let Some(cap) = captures.iter().find(|c| {
            let cl = c.name.to_ascii_lowercase();
            cl.contains(&suffix) && (cl.contains("output") || cl.contains("line"))
        }) {
            return Some(cap.clone());
        }
    }

    None
}

/// Clamp a virtual/loopback capture endpoint's native channel count to `SoundMaster`'s
/// supported DSP input layout (`2..=8`, supporting stereo through 5.1/7.1).
#[must_use]
pub const fn capture_channels_for_device(device: &DeviceInfo) -> u16 {
    let ch = device.channels;
    if ch < 2 {
        2
    } else if ch > 8 {
        8
    } else {
        ch
    }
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

    /// Search active Windows render endpoints for the best matching virtual audio endpoint.
    pub fn find_virtual_endpoint(&self) -> Result<Option<DeviceInfo>> {
        let outputs = self.enumerator.enumerate_outputs()?;
        Ok(select_best_virtual_endpoint(&outputs, &self.name_pattern))
    }

    /// Resolve the best capture endpoint: prefers a dedicated virtual audio endpoint,
    /// falling back to the OS default playback device if none is installed.
    pub fn resolve_capture_endpoint(&self) -> Result<(DeviceInfo, CaptureSourceMode)> {
        if let Some(vdev) = self.find_virtual_endpoint()? {
            tracing::info!(
                device = %vdev.name,
                channels = vdev.channels,
                sample_rate = vdev.sample_rate,
                "bound to dedicated Windows virtual audio endpoint"
            );
            return Ok((vdev, CaptureSourceMode::VirtualEndpoint));
        }

        if let Some(default_dev) = self.enumerator.default_output()? {
            tracing::warn!(
                device = %default_dev.name,
                pattern = %self.name_pattern,
                "virtual audio endpoint not found; falling back to WASAPI loopback on default device \
                 (run drivers/windows-vad/scripts/install_driver.ps1 to install the bundled signed driver in drivers/mit-signed-vad)"
            );
            return Ok((default_dev, CaptureSourceMode::LoopbackFallback));
        }

        bail!("no active Windows audio playback endpoints available for capture")
    }

    /// Create a [`WasapiLoopbackCapture`] stream bound to the resolved virtual or fallback
    /// endpoint, feeding captured `f32` audio into `producer` and optionally notifying `wakeup`.
    ///
    /// Automatically uses native event-driven `eCapture` when a duplex virtual cable
    /// exposes a paired output endpoint (e.g., `CABLE Input` -> `CABLE Output`), falling
    /// back to render loopback for render-only virtual endpoints (e.g., `SoundMaster Virtual Audio`).
    pub fn create_capture_stream(
        &self,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Result<(WasapiLoopbackCapture, CaptureSourceMode)> {
        let (device, mode) = self.resolve_capture_endpoint()?;
        let mut stream = if mode == CaptureSourceMode::VirtualEndpoint {
            let captures = self.enumerator.enumerate_captures().unwrap_or_default();
            if let Some(paired_cap) = find_paired_capture_endpoint(&device, &captures) {
                tracing::info!(
                    playback_device = %device.name,
                    capture_device = %paired_cap.name,
                    "paired duplex virtual cable detected; using native event-driven WASAPI capture"
                );
                WasapiLoopbackCapture::new_paired_capture(
                    device,
                    &paired_cap,
                    config.clone(),
                    producer,
                )
            } else {
                WasapiLoopbackCapture::new(device, config.clone(), producer)
            }
        } else {
            WasapiLoopbackCapture::new(device, config.clone(), producer)
        };
        if let Some(w) = wakeup {
            stream = stream.with_wakeup(w);
        }
        Ok((stream, mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str, ch: u16, is_default: bool, dt: DeviceType) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            sample_rate: 48_000,
            channels: ch,
            is_default,
            device_type: dt,
        }
    }

    #[test]
    fn prefers_soundmaster_virtual_then_stereo_vb_cable_over_16ch() {
        let devices = vec![
            dev(
                "realtek",
                "Speaker / Headphone (Realtek(R) Audio)",
                2,
                true,
                DeviceType::Speakers,
            ),
            dev(
                "vb16",
                "CABLE In 16ch (VB-Audio Virtual Cable)",
                16,
                false,
                DeviceType::Virtual,
            ),
            dev(
                "vb2",
                "CABLE Input (VB-Audio Virtual Cable)",
                2,
                false,
                DeviceType::Virtual,
            ),
        ];

        // Without SoundMaster Virtual, picks stereo CABLE Input over CABLE In 16ch.
        let picked = select_best_virtual_endpoint(&devices, "SoundMaster Virtual")
            .expect("should pick vb-cable stereo");
        assert_eq!(picked.id, "vb2");

        // With SoundMaster Virtual installed, prefers first-party driver over VB-Cable.
        let mut with_sm = devices;
        with_sm.push(dev(
            "sm",
            "SoundMaster Virtual Audio",
            2,
            false,
            DeviceType::Virtual,
        ));
        let picked_sm = select_best_virtual_endpoint(&with_sm, "SoundMaster Virtual")
            .expect("should pick SoundMaster Virtual");
        assert_eq!(picked_sm.id, "sm");
    }

    #[test]
    fn resolves_physical_default_even_when_os_default_is_already_virtual() {
        let realtek = dev(
            "realtek",
            "Speaker / Headphone (Realtek(R) Audio)",
            2,
            false,
            DeviceType::Speakers,
        );
        let cable = dev(
            "vb2",
            "CABLE Input (VB-Audio Virtual Cable)",
            2,
            true,
            DeviceType::Virtual,
        );
        let devices = vec![cable.clone(), realtek.clone()];

        let phys = resolve_physical_default(&devices, Some(&cable), "vb2")
            .expect("should find Realtek physical speaker");
        assert_eq!(phys.id, "realtek");
    }

    #[test]
    fn pairs_vb_cable_input_with_cable_output_capture() {
        let cable_in = dev(
            "vb-in",
            "CABLE Input (VB-Audio Virtual Cable)",
            2,
            true,
            DeviceType::Virtual,
        );
        let captures = vec![
            dev(
                "mic",
                "Microphone Array (Realtek(R) Audio)",
                2,
                true,
                DeviceType::Unknown,
            ),
            dev(
                "vb-out",
                "CABLE Output (VB-Audio Virtual Cable)",
                2,
                false,
                DeviceType::Virtual,
            ),
        ];

        let paired = find_paired_capture_endpoint(&cable_in, &captures)
            .expect("should pair CABLE Input with CABLE Output");
        assert_eq!(paired.id, "vb-out");

        // Render-only SoundMaster Virtual Audio has no paired capture endpoint -> uses loopback.
        let sm_vad = dev(
            "sm-vad",
            "SoundMaster Virtual Audio",
            2,
            true,
            DeviceType::Virtual,
        );
        assert!(find_paired_capture_endpoint(&sm_vad, &captures).is_none());
    }

    #[test]
    fn multichannel_virtual_endpoint_clamps_to_supported_input_channels() {
        let sm_8ch = dev(
            "sm-71",
            "SoundMaster Virtual Audio (7.1)",
            8,
            false,
            DeviceType::Virtual,
        );
        let vb_16 = dev(
            "vb16",
            "CABLE In 16ch (VB-Audio Virtual Cable)",
            16,
            false,
            DeviceType::Virtual,
        );
        let devices = vec![vb_16.clone(), sm_8ch.clone()];
        let picked = select_best_virtual_endpoint(&devices, "SoundMaster Virtual")
            .expect("should select SoundMaster 8ch");
        assert_eq!(picked.id, "sm-71");
        assert_eq!(capture_channels_for_device(&picked), 8);
        assert_eq!(capture_channels_for_device(&vb_16), 8);
        assert_eq!(
            capture_channels_for_device(&dev("mono", "Mono", 1, false, DeviceType::Virtual)),
            2
        );
    }

    #[test]
    fn prefers_bundled_mit_signed_vad_over_vb_cable_and_uses_loopback() {
        let mtt_speaker = dev(
            "mtt-spk",
            "Speakers (Virtual Audio Driver by MTT)",
            2,
            false,
            DeviceType::Virtual,
        );
        let vb2 = dev(
            "vb2",
            "CABLE Input (VB-Audio Virtual Cable)",
            2,
            false,
            DeviceType::Virtual,
        );
        let realtek = dev(
            "realtek",
            "Speakers (Realtek(R) Audio)",
            2,
            true,
            DeviceType::Speakers,
        );

        let devices = vec![realtek, vb2, mtt_speaker.clone()];
        let picked = select_best_virtual_endpoint(&devices, "SoundMaster Virtual")
            .expect("should select bundled signed Virtual Audio Driver by MTT");
        assert_eq!(picked.id, "mtt-spk");

        // MTT Virtual Audio Driver is SysVAD-based; its mic array is not a duplex cable output,
        // so SoundMaster captures via native WASAPI RenderLoopback.
        let captures = vec![dev(
            "mtt-mic",
            "Microphone Array (Virtual Mic Driver by MTT)",
            2,
            false,
            DeviceType::Virtual,
        )];
        assert!(find_paired_capture_endpoint(&mtt_speaker, &captures).is_none());
    }
}
