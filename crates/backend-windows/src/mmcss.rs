//! Windows Multimedia Class Scheduler Service (MMCSS) RAII guard.
//!
//! Registers audio capture, DSP, and render threads under the `"Pro Audio"` task
//! class with `AVRT_PRIORITY_CRITICAL` so Windows schedules them with real-time
//! priority ahead of background workloads, preventing audio dropouts under CPU load.

use anyhow::{Context, Result};
use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    AVRT_PRIORITY_CRITICAL,
};

/// RAII handle for a thread registered with Windows MMCSS `"Pro Audio"`.
///
/// Automatically reverts thread characteristics on [`Drop`].
pub struct MmcssGuard {
    handle: HANDLE,
    task_index: u32,
}

impl MmcssGuard {
    /// Register the current OS thread as `"Pro Audio"` with critical priority.
    pub fn enter_pro_audio() -> Result<Self> {
        let mut task_index: u32 = 0;

        // SAFETY: `w!("Pro Audio")` is a valid static null-terminated UTF-16 string
        // and `task_index` is a valid mutable pointer for the duration of the call.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }
            .context("AvSetMmThreadCharacteristicsW(\"Pro Audio\") failed")?;

        // SAFETY: `handle` was just returned by `AvSetMmThreadCharacteristicsW` and is valid.
        if let Err(err) = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL) } {
            tracing::warn!("AvSetMmThreadPriority(CRITICAL) failed (continuing with default Pro Audio priority): {err}");
        }

        tracing::debug!(task_index, "thread elevated to MMCSS Pro Audio");
        Ok(Self { handle, task_index })
    }

    /// Return the MMCSS task index assigned by Windows.
    #[inline]
    #[must_use]
    pub fn task_index(&self) -> u32 {
        self.task_index
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` was created by `AvSetMmThreadCharacteristicsW` on this
            // thread and is reverted exactly once upon Drop.
            if let Err(err) = unsafe { AvRevertMmThreadCharacteristics(self.handle) } {
                tracing::warn!("AvRevertMmThreadCharacteristics failed: {err}");
            }
        }
    }
}

/// Convenience helper elevating the calling thread to Windows MMCSS `"Pro Audio"` priority.
pub fn boost_thread_priority() -> Result<MmcssGuard> {
    MmcssGuard::enter_pro_audio()
}
