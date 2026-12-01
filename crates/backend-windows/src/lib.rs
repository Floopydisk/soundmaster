//! `backend-windows`: Native Windows 10/11 WASAPI, MMCSS, and Virtual Endpoint backend.

#[cfg(windows)]
pub mod enumerator;
#[cfg(windows)]
pub mod mmcss;
#[cfg(windows)]
pub mod policy_config;
#[cfg(windows)]
pub mod virtual_dev;
#[cfg(windows)]
pub mod wasapi_cap;
#[cfg(windows)]
pub mod wasapi_out;

#[cfg(windows)]
mod backend_impl {
    use crate::enumerator::WasapiDeviceEnumerator;
    use crate::wasapi_cap::WasapiLoopbackCapture;
    use crate::wasapi_out::WasapiOutputStream;
    use anyhow::Result;
    use engine_core::traits::{
        AudioBackend, AudioInputStream, AudioOutputStream, DeviceEnumerator, DeviceInfo,
        StreamConfig, StreamFactory,
    };

    /// Native Windows WASAPI audio backend implementing all `engine-core` platform traits.
    #[derive(Debug, Default, Clone)]
    pub struct WindowsBackend {
        enumerator: WasapiDeviceEnumerator,
    }

    impl WindowsBackend {
        #[must_use]
        pub const fn new() -> Self {
            Self {
                enumerator: WasapiDeviceEnumerator::new(),
            }
        }
    }

    impl AudioBackend for WindowsBackend {
        fn name(&self) -> &str {
            "windows-wasapi"
        }
    }

    impl DeviceEnumerator for WindowsBackend {
        fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
            self.enumerator.enumerate_outputs()
        }

        fn default_output(&self) -> Result<Option<DeviceInfo>> {
            self.enumerator.default_output()
        }

        fn enumerate_inputs(&self) -> Result<Vec<DeviceInfo>> {
            self.enumerator.enumerate_captures()
        }
    }

    impl StreamFactory for WindowsBackend {
        fn create_output_stream(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            consumer: rtrb::Consumer<f32>,
        ) -> Result<Box<dyn AudioOutputStream>> {
            Ok(Box::new(WasapiOutputStream::new(
                device.clone(),
                config.clone(),
                consumer,
            )))
        }

        fn create_loopback_stream(
            &self,
            device: &DeviceInfo,
            config: &StreamConfig,
            producer: rtrb::Producer<f32>,
        ) -> Result<Box<dyn AudioInputStream>> {
            Ok(Box::new(WasapiLoopbackCapture::new(
                device.clone(),
                config.clone(),
                producer,
            )))
        }
    }
}

#[cfg(windows)]
pub use backend_impl::WindowsBackend;
