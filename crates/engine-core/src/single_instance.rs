//! Cross-platform OS-level single-instance guard.
//!
//! On Windows, acquires a named Win32 Mutex (`CreateMutexW`) and checks
//! `GetLastError() == ERROR_ALREADY_EXISTS`, releasing the handle cleanly on `Drop`.
//! On Unix/Linux, provides a lightweight stub ready for lockfile/socket-lock integration.

use anyhow::Result;

/// Active single-instance process lock. Dropping the guard releases the OS lock.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: isize,
}

impl SingleInstanceGuard {
    /// Attempt to acquire the named OS single-instance lock.
    ///
    /// Returns:
    /// - `Ok(Some(guard))` if this process owns the unique lock.
    /// - `Ok(None)` if another running process already holds the lock.
    pub fn acquire(name: &str) -> Result<Option<Self>> {
        Self::acquire_impl(name)
    }

    #[cfg(windows)]
    fn acquire_impl(name: &str) -> Result<Option<Self>> {
        use anyhow::Context;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;

        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 valid for the call duration.
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .with_context(|| format!("CreateMutexW failed for {name}"))?;
        // SAFETY: Calling `GetLastError` immediately after `CreateMutexW` checks whether the mutex existed.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already_exists {
            // SAFETY: `handle` is a valid Win32 handle opened by `CreateMutexW`.
            let _ = unsafe { CloseHandle(handle) };
            return Ok(None);
        }

        Ok(Some(Self {
            handle: handle.0 as isize,
        }))
    }

    #[cfg(not(windows))]
    #[allow(clippy::unnecessary_wraps)]
    fn acquire_impl(_name: &str) -> Result<Option<Self>> {
        Ok(Some(Self {}))
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        let handle = HANDLE(self.handle as *mut core::ffi::c_void);
        if !handle.is_invalid() {
            // SAFETY: Valid Win32 mutex handle owned exclusively by this guard.
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::drop_non_drop)]
    fn duplicate_acquire_returns_none_until_first_guard_is_dropped() {
        let name = format!(
            r"Local\SoundMasterSingleInstanceTest_{}",
            std::process::id()
        );
        let first = SingleInstanceGuard::acquire(&name)
            .expect("first acquire must not error")
            .expect("first acquire must obtain guard");

        #[cfg(windows)]
        {
            let second =
                SingleInstanceGuard::acquire(&name).expect("second acquire must not error");
            assert!(
                second.is_none(),
                "expected second acquire while first is alive to return None"
            );
        }

        drop(first);

        let third = SingleInstanceGuard::acquire(&name)
            .expect("re-acquire after drop must not error")
            .expect("re-acquire after drop must succeed");
        drop(third);
    }
}
