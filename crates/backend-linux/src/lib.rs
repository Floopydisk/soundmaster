//! Linux audio backend supporting native PipeWire (preferred) with automatic
//! fallback to ALSA (`cpal`), plus Linux real-time thread scheduling (`SCHED_FIFO` / `SCHED_RR`).
//!
//! All real-time audio callbacks transfer samples exclusively via preallocated SPSC
//! ring buffers (`rtrb`), with zero allocations, zero locks, zero logging, and zero IPC.

pub mod rt_sched;

#[cfg(target_os = "linux")]
mod alsa;

#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub mod pipewire;

#[cfg(target_os = "linux")]
mod linux_backend {
    use crate::alsa::AlsaBackend;
    #[cfg(feature = "pipewire")]
    use crate::pipewire::{PipeWireBackend, PipeWireDefaultGuard};
    use anyhow::{anyhow, bail, Result};
    use engine_core::rt::Wakeup;
    use engine_core::traits::{
        AudioBackend, AudioInputStream, AudioOutputStream, DeviceChangeListener, DeviceEnumerator,
        DeviceInfo, DeviceType, StreamConfig, StreamFactory,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Active default-sink interception guard on Linux (backed by `PipeWire` metadata).
    pub struct LinuxDefaultGuard {
        #[cfg(feature = "pipewire")]
        inner: PipeWireDefaultGuard,
    }

    /// Bundle returned when initializing the `soundmaster_virtual` sink, capture stream,
    /// and default-route guard.
    pub type VirtualCaptureSetup = (DeviceInfo, Box<dyn AudioInputStream>, LinuxDefaultGuard);

    impl LinuxDefaultGuard {
        /// Engage system default-sink interception (`soundmaster_virtual`).
        pub fn engage(&mut self) -> Result<()> {
            #[cfg(feature = "pipewire")]
            {
                self.inner.engage()
            }
            #[cfg(not(feature = "pipewire"))]
            {
                anyhow::bail!("PipeWire feature is disabled in this build")
            }
        }

        /// Restore the user's previous physical default sink.
        pub fn restore(&mut self) -> Result<()> {
            #[cfg(feature = "pipewire")]
            {
                self.inner.restore()
            }
            #[cfg(not(feature = "pipewire"))]
            {
                Ok(())
            }
        }

        #[must_use]
        pub fn is_engaged(&self) -> bool {
            #[cfg(feature = "pipewire")]
            {
                self.inner.is_engaged()
            }
            #[cfg(not(feature = "pipewire"))]
            {
                false
            }
        }

        #[must_use]
        pub fn previous_physical_name(&self) -> Option<String> {
            #[cfg(feature = "pipewire")]
            {
                self.inner.previous_physical_name()
            }
            #[cfg(not(feature = "pipewire"))]
            {
                None
            }
        }
    }

    #[derive(Debug, Clone)]
    enum ActiveLinuxBackend {
        #[cfg(feature = "pipewire")]
        PipeWire(PipeWireBackend),
        Alsa(AlsaBackend),
    }

    /// Unified Linux audio backend: prefers native PipeWire automatically when
    /// available, and falls back seamlessly to ALSA otherwise.
    #[derive(Debug, Clone)]
    pub struct LinuxBackend {
        inner: ActiveLinuxBackend,
    }

    impl Default for LinuxBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl LinuxBackend {
        /// Initialize the Linux backend, automatically preferring native PipeWire
        /// unless `SOUNDMASTER_LINUX_BACKEND=alsa` is set or PipeWire is unavailable.
        #[must_use]
        pub fn new() -> Self {
            #[cfg(feature = "pipewire")]
            {
                let force_alsa = std::env::var("SOUNDMASTER_LINUX_BACKEND")
                    .is_ok_and(|v| v.eq_ignore_ascii_case("alsa"));
                if force_alsa {
                    tracing::info!(
                        "SOUNDMASTER_LINUX_BACKEND=alsa requested; using ALSA fallback backend"
                    );
                } else {
                    match PipeWireBackend::connect() {
                        Ok(pw) => {
                            tracing::info!("connected to native PipeWire audio backend");
                            return Self {
                                inner: ActiveLinuxBackend::PipeWire(pw),
                            };
                        }
                        Err(err) => {
                            tracing::warn!(
                                "PipeWire unavailable ({err:#}); falling back to ALSA backend"
                            );
                        }
                    }
                }
            }

            Self {
                inner: ActiveLinuxBackend::Alsa(AlsaBackend::new()),
            }
        }

        /// Force construction of the ALSA fallback backend (useful for testing/diagnostics).
        #[must_use]
        pub fn new_alsa_fallback() -> Self {
            Self {
                inner: ActiveLinuxBackend::Alsa(AlsaBackend::new()),
            }
        }

        /// Returns `true` when the native PipeWire backend is active.
        #[must_use]
        pub const fn is_pipewire(&self) -> bool {
            #[cfg(feature = "pipewire")]
            {
                matches!(self.inner, ActiveLinuxBackend::PipeWire(_))
            }
            #[cfg(not(feature = "pipewire"))]
            {
                false
            }
        }

        /// Register a hot-plug [`DeviceChangeListener`] (native registry on PipeWire,
        /// lightweight topology poller on ALSA fallback).
        pub fn register_hotplug_listener(&self, listener: Arc<dyn DeviceChangeListener>) {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.register_hotplug_listener(listener),
                ActiveLinuxBackend::Alsa(alsa) => alsa.register_hotplug_listener(listener),
            }
        }

        /// Create the `soundmaster_virtual` PipeWire sink, capture its monitor source into
        /// `producer`, and return its [`LinuxDefaultGuard`]. Returns `Ok(None)` when running
        /// on the ALSA fallback backend.
        pub fn create_virtual_capture_and_guard(
            &self,
            config: &StreamConfig,
            producer: rtrb::Producer<f32>,
            wakeup: Option<Arc<Wakeup>>,
        ) -> Result<Option<VirtualCaptureSetup>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => {
                    let (dev, stream, guard) =
                        pw.create_virtual_capture_and_guard(config, producer, wakeup)?;
                    Ok(Some((dev, stream, LinuxDefaultGuard { inner: guard })))
                }
                ActiveLinuxBackend::Alsa(_) => {
                    let _ = (config, producer, wakeup);
                    Ok(None)
                }
            }
        }

        /// Create a capture stream wired to an optional DSP wakeup primitive.
        pub fn create_capture_stream_with_wakeup(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            producer: rtrb::Producer<f32>,
            wakeup: Option<Arc<Wakeup>>,
        ) -> Result<Box<dyn AudioInputStream>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => {
                    pw.create_capture_stream_with_wakeup(device, config, producer, wakeup)
                }
                ActiveLinuxBackend::Alsa(alsa) => {
                    alsa.create_capture_stream_with_wakeup(device, config, producer, wakeup)
                }
            }
        }
    }

    /// Translate low-level PipeWire/ALSA open or permission errors into actionable Linux diagnostics.
    #[must_use]
    pub fn diagnose_device_access_error(action: &str, device_name: &str, detail: &str) -> String {
        let lower = detail.to_ascii_lowercase();
        if lower.contains("permission denied")
            || lower.contains("eacces")
            || lower.contains("eperm")
            || lower.contains("operation not permitted")
            || lower.contains("not authorized")
        {
            format!(
                "{action} '{device_name}' failed due to Linux audio permissions ({detail}). Check PipeWire/Flatpak audio portal permissions or add your user to the 'audio' group (`sudo usermod -aG audio $USER`)."
            )
        } else if lower.contains("device or resource busy") || lower.contains("ebusy") {
            format!(
                "{action} '{device_name}' failed because the device is busy ({detail}). Close exclusive ALSA clients or route through PipeWire."
            )
        } else if lower.contains("no such file")
            || lower.contains("connection refused")
            || lower.contains("host is down")
        {
            format!(
                "{action} '{device_name}' failed because the PipeWire/ALSA service is unreachable ({detail}). Verify `systemctl --user status pipewire wireplumber`."
            )
        } else {
            format!("{action} '{device_name}' failed: {detail}")
        }
    }

    /// Select the target calibration capture input from enumerated PipeWire/ALSA sources.
    pub fn resolve_calibration_input(
        inputs: &[DeviceInfo],
        requested_id: Option<&str>,
    ) -> Result<DeviceInfo> {
        if let Some(id) = requested_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(found) = inputs.iter().find(|d| d.id == id) {
                return Ok(found.clone());
            }
            bail!(
                "selected calibration input '{id}' is unavailable; refresh devices and check PipeWire/ALSA permissions"
            );
        }

        // Prefer the OS default physical microphone; otherwise first physical source;
        // finally fall back to any available monitor/loopback source.
        inputs
            .iter()
            .find(|d| d.is_default && d.device_type != DeviceType::Virtual)
            .or_else(|| inputs.iter().find(|d| d.device_type != DeviceType::Virtual))
            .or_else(|| inputs.first())
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "no Linux microphone or loopback capture source found; verify PipeWire/ALSA input permissions (`wpctl status` or `arecord -l`)"
                )
            })
    }

    /// Record mono `f32` audio from a PipeWire or ALSA microphone / loopback source
    /// for acoustic chirp calibration.
    ///
    /// Updates `recorded_frames_counter` after every captured chunk so the calibration
    /// coordinator knows the exact sample index at which the test chirp was triggered.
    pub fn record_calibration_input(
        backend: &LinuxBackend,
        capture_device_id: Option<&str>,
        sample_rate: u32,
        duration_ms: u32,
        recorded_frames_counter: &AtomicU64,
        cancel: &AtomicBool,
    ) -> Result<(Vec<f32>, String)> {
        let inputs = backend.enumerate_inputs().map_err(|err| {
            anyhow!(diagnose_device_access_error(
                "enumerating calibration inputs",
                "Linux audio",
                &format!("{err:#}"),
            ))
        })?;
        let device = resolve_calibration_input(&inputs, capture_device_id)?;
        let dev_name = device.name.clone();

        let cfg = StreamConfig {
            sample_rate: sample_rate.max(8_000),
            channels: 1,
            buffer_size: 480,
            exclusive_mode: false,
        };
        let target_frames =
            ((u64::from(duration_ms.max(100)) * u64::from(cfg.sample_rate)) / 1000) as usize;
        let ring_cap = (cfg.sample_rate as usize / 2).max(4096);
        let (producer, mut consumer) = rtrb::RingBuffer::<f32>::new(ring_cap);

        let mut stream = backend
            .create_capture_stream_with_wakeup(&device, &cfg, producer, None)
            .map_err(|err| {
                anyhow!(diagnose_device_access_error(
                    "opening calibration input",
                    &dev_name,
                    &format!("{err:#}"),
                ))
            })?;
        stream.start().map_err(|err| {
            anyhow!(diagnose_device_access_error(
                "starting calibration input",
                &dev_name,
                &format!("{err:#}"),
            ))
        })?;

        let mut recorded = Vec::with_capacity(target_frames + 1024);
        let deadline = Instant::now() + Duration::from_millis(u64::from(duration_ms) + 1500);

        while recorded.len() < target_frames && !cancel.load(Ordering::Acquire) {
            if let Some(err) = stream.last_error() {
                let _ = stream.stop();
                bail!(
                    "{}",
                    diagnose_device_access_error(
                        "capturing from calibration input",
                        &dev_name,
                        &err
                    )
                );
            }
            let available = consumer.slots();
            if available > 0 {
                let to_read = available
                    .min(1024)
                    .min(target_frames.saturating_sub(recorded.len()));
                if let Ok(chunk) = consumer.read_chunk(to_read) {
                    let (s1, s2) = chunk.as_slices();
                    recorded.extend_from_slice(s1);
                    recorded.extend_from_slice(s2);
                    chunk.commit_all();
                    recorded_frames_counter.store(recorded.len() as u64, Ordering::Release);
                }
            } else {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }

        let _ = stream.stop();
        if recorded.is_empty() && !cancel.load(Ordering::Acquire) {
            bail!(
                "no audio samples received from calibration input '{dev_name}'; verify the microphone is unmuted and PipeWire/ALSA permissions allow capture"
            );
        }
        Ok((recorded, dev_name))
    }

    impl AudioBackend for LinuxBackend {
        fn name(&self) -> &str {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.name(),
                ActiveLinuxBackend::Alsa(alsa) => alsa.name(),
            }
        }
    }

    impl DeviceEnumerator for LinuxBackend {
        fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.enumerate_outputs(),
                ActiveLinuxBackend::Alsa(alsa) => alsa.enumerate_outputs(),
            }
        }

        fn default_output(&self) -> Result<Option<DeviceInfo>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.default_output(),
                ActiveLinuxBackend::Alsa(alsa) => alsa.default_output(),
            }
        }

        fn enumerate_inputs(&self) -> Result<Vec<DeviceInfo>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.enumerate_inputs(),
                ActiveLinuxBackend::Alsa(alsa) => alsa.enumerate_inputs(),
            }
        }
    }

    impl StreamFactory for LinuxBackend {
        fn create_output_stream(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            consumer: rtrb::Consumer<f32>,
        ) -> Result<Box<dyn AudioOutputStream>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => {
                    pw.create_output_stream(device, config, consumer)
                }
                ActiveLinuxBackend::Alsa(alsa) => {
                    alsa.create_output_stream(device, config, consumer)
                }
            }
        }

        fn create_loopback_stream(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            producer: rtrb::Producer<f32>,
        ) -> Result<Box<dyn AudioInputStream>> {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => {
                    pw.create_loopback_stream(device, config, producer)
                }
                ActiveLinuxBackend::Alsa(alsa) => {
                    alsa.create_loopback_stream(device, config, producer)
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn alsa_fallback_reports_expected_backend_name() {
            let backend = LinuxBackend::new_alsa_fallback();
            assert_eq!(backend.name(), "linux-alsa");
            assert!(!backend.is_pipewire());
        }

        #[test]
        fn access_diagnostics_identify_permissions_busy_and_unreachable_errors() {
            let perm = diagnose_device_access_error(
                "opening input",
                "USB Mic",
                "Permission denied (EACCES)",
            );
            assert!(perm.contains("permissions"));
            assert!(perm.contains("audio"));

            let busy =
                diagnose_device_access_error("opening input", "USB Mic", "Device or resource busy");
            assert!(busy.contains("busy"));

            let down =
                diagnose_device_access_error("opening input", "USB Mic", "Connection refused");
            assert!(down.contains("pipewire"));
        }

        #[test]
        fn calibration_input_resolution_prefers_explicit_then_default_mic_then_loopback() {
            let inputs = vec![
                DeviceInfo {
                    id: "pw:monitor:alsa_output.usb.stereo".to_string(),
                    name: "USB DAC (Monitor Loopback)".to_string(),
                    sample_rate: 48_000,
                    channels: 2,
                    is_default: false,
                    device_type: DeviceType::Virtual,
                },
                DeviceInfo {
                    id: "pw:alsa_input.usb-Mic.mono".to_string(),
                    name: "USB Mono Mic".to_string(),
                    sample_rate: 48_000,
                    channels: 1,
                    is_default: true,
                    device_type: DeviceType::UsbDac,
                },
            ];

            let auto = resolve_calibration_input(&inputs, None).expect("auto select");
            assert_eq!(auto.id, "pw:alsa_input.usb-Mic.mono");

            let explicit =
                resolve_calibration_input(&inputs, Some("pw:monitor:alsa_output.usb.stereo"))
                    .expect("explicit loopback select");
            assert_eq!(explicit.id, "pw:monitor:alsa_output.usb.stereo");

            assert!(resolve_calibration_input(&inputs, Some("pw:missing")).is_err());
            assert!(resolve_calibration_input(&[], None).is_err());
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_backend::{
    diagnose_device_access_error, record_calibration_input, resolve_calibration_input,
    LinuxBackend, LinuxDefaultGuard, VirtualCaptureSetup,
};

#[cfg(not(target_os = "linux"))]
mod unsupported {
    use anyhow::{bail, Result};
    use engine_core::traits::{
        AudioBackend, AudioInputStream, AudioOutputStream, DeviceEnumerator, DeviceInfo,
        StreamConfig, StreamFactory,
    };

    #[derive(Debug, Default, Clone)]
    pub struct LinuxBackend;
    impl LinuxBackend {
        #[must_use]
        pub const fn new() -> Self {
            Self
        }
    }
    impl AudioBackend for LinuxBackend {
        fn name(&self) -> &str {
            "linux-unavailable"
        }
    }
    impl DeviceEnumerator for LinuxBackend {
        fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
            Ok(Vec::new())
        }
        fn default_output(&self) -> Result<Option<DeviceInfo>> {
            Ok(None)
        }
    }
    impl StreamFactory for LinuxBackend {
        fn create_output_stream(
            &self,
            _: &DeviceInfo,
            _: &StreamConfig,
            _: rtrb::Consumer<f32>,
        ) -> Result<Box<dyn AudioOutputStream>> {
            bail!("Linux audio unavailable on this host")
        }
        fn create_loopback_stream(
            &self,
            _: &DeviceInfo,
            _: &StreamConfig,
            _: rtrb::Producer<f32>,
        ) -> Result<Box<dyn AudioInputStream>> {
            bail!("Linux audio unavailable on this host")
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub use unsupported::LinuxBackend;
