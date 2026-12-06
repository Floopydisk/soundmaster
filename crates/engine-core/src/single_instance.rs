//! Cross-platform OS-level single-instance guard.
//!
//! - On Windows, acquires a named Win32 Mutex (`CreateMutexW`) and checks
//!   `GetLastError() == ERROR_ALREADY_EXISTS`, releasing the handle cleanly on `Drop`.
//! - On Unix/Linux, opens a user-scoped lock file inside `$XDG_RUNTIME_DIR/soundmaster`
//!   (falling back safely to `/tmp/soundmaster-<uid>`) and acquires a non-blocking
//!   exclusive advisory lock (`flock(LOCK_EX | LOCK_NB)`), which the kernel automatically
//!   releases when the guard is dropped or the process exits.

use anyhow::Result;

/// Active single-instance process lock. Dropping the guard releases the OS lock.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: isize,
    #[cfg(unix)]
    _lock_file: std::fs::File,
}

#[cfg(unix)]
fn sanitize_lock_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 5);
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("soundmaster");
    }
    out.push_str(".lock");
    out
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

    #[cfg(unix)]
    fn acquire_impl(name: &str) -> Result<Option<Self>> {
        use anyhow::Context;
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let dir = crate::ipc::ensure_user_runtime_dir()?;
        let lock_path = dir.join(sanitize_lock_filename(name));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| {
                format!("opening single-instance lock file {}", lock_path.display())
            })?;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));

        // SAFETY: `file.as_raw_fd()` is a live file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { _lock_file: file }));
        }

        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        Err(err).with_context(|| format!("flock failed for {}", lock_path.display()))
    }

    #[cfg(not(any(windows, unix)))]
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

        #[cfg(any(windows, unix))]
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

    #[cfg(unix)]
    #[test]
    fn lock_filename_sanitizes_windows_style_mutex_names() {
        assert_eq!(
            sanitize_lock_filename(r"Local\SoundMasterDaemon_v1"),
            "local-soundmasterdaemon_v1.lock"
        );
        assert_eq!(
            sanitize_lock_filename(r"Global\SoundMasterDaemon_v1"),
            "global-soundmasterdaemon_v1.lock"
        );
    }
}
