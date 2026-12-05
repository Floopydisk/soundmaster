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
    use anyhow::Result;
    use engine_core::rt::Wakeup;
    use engine_core::traits::{
        AudioBackend, AudioInputStream, AudioOutputStream, DeviceChangeListener, DeviceEnumerator,
        DeviceInfo, StreamConfig, StreamFactory,
    };
    use std::sync::Arc;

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
        pub const fn is_engaged(&self) -> bool {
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
        pub fn previous_physical_name(&self) -> Option<&str> {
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
        pub const fn new_alsa_fallback() -> Self {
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

        /// Register a hot-plug [`DeviceChangeListener`] (active on PipeWire).
        pub fn register_hotplug_listener(&self, listener: Arc<dyn DeviceChangeListener>) {
            match &self.inner {
                #[cfg(feature = "pipewire")]
                ActiveLinuxBackend::PipeWire(pw) => pw.register_hotplug_listener(listener),
                ActiveLinuxBackend::Alsa(_) => {
                    let _ = listener;
                }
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
    }
}

#[cfg(target_os = "linux")]
pub use linux_backend::{LinuxBackend, LinuxDefaultGuard};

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
