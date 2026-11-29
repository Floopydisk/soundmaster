//! `backend-linux`: Phase 2 trait stubs for PipeWire / ALSA so the entire
//! workspace compiles cleanly cross-platform while strictly decoupling OS bindings.

use anyhow::{bail, Result};
use engine_core::traits::{
    AudioBackend, AudioInputStream, AudioOutputStream, DeviceEnumerator, DeviceInfo, StreamConfig,
    StreamFactory,
};

/// Stub Linux PipeWire / ALSA backend (Phase 2).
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
        "linux-pipewire-stub"
    }
}

impl DeviceEnumerator for LinuxBackend {
    fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
        tracing::warn!("Linux PipeWire/ALSA device enumeration is scheduled for Phase 2");
        Ok(Vec::new())
    }

    fn default_output(&self) -> Result<Option<DeviceInfo>> {
        tracing::warn!("Linux PipeWire/ALSA default device query is scheduled for Phase 2");
        Ok(None)
    }
}

/// Stub Linux output stream.
pub struct LinuxOutputStream {
    device: DeviceInfo,
    config: StreamConfig,
}

impl AudioOutputStream for LinuxOutputStream {
    fn start(&mut self) -> Result<()> {
        bail!("Linux PipeWire/ALSA output stream is not yet implemented (Phase 2)")
    }

    fn stop(&mut self) -> Result<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }
}

/// Stub Linux loopback input stream.
pub struct LinuxInputStream {
    config: StreamConfig,
}

impl AudioInputStream for LinuxInputStream {
    fn start(&mut self) -> Result<()> {
        bail!("Linux PipeWire/ALSA capture stream is not yet implemented (Phase 2)")
    }

    fn stop(&mut self) -> Result<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }
}

impl StreamFactory for LinuxBackend {
    fn create_output_stream(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        _consumer: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn AudioOutputStream>> {
        Ok(Box::new(LinuxOutputStream {
            device: device.clone(),
            config: config.clone(),
        }))
    }

    fn create_loopback_stream(
        &self,
        _device: &DeviceInfo,
        config: &StreamConfig,
        _producer: rtrb::Producer<f32>,
    ) -> Result<Box<dyn AudioInputStream>> {
        Ok(Box::new(LinuxInputStream {
            config: config.clone(),
        }))
    }
}
