//! Linux real-time thread scheduling (`SCHED_FIFO` / `SCHED_RR`) and lock-free
//! audio callback telemetry counters.
//!
//! Missing `rtkit` or `RLIMIT_RTPRIO` / `CAP_SYS_NICE` privileges are handled
//! gracefully: thread elevation never fails daemon startup and reports an
//! actionable scheduling advisory distinct from audio-device errors.

use std::sync::atomic::{AtomicU64, Ordering};

/// Outcome of attempting to elevate a Linux audio/DSP thread to real-time priority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulingReport {
    /// True when `SCHED_FIFO` or `SCHED_RR` was successfully applied.
    pub active: bool,
    /// Human-readable scheduling policy description (e.g. `"SCHED_FIFO (prio 70)"`).
    pub policy: String,
    /// Applied POSIX real-time priority (`0` when running under `SCHED_OTHER`).
    pub priority: i32,
    /// Non-fatal scheduling advisory when real-time elevation was unavailable.
    pub warning: Option<String>,
}

impl Default for SchedulingReport {
    fn default() -> Self {
        Self {
            active: false,
            policy: "SCHED_OTHER (standard)".to_string(),
            priority: 0,
            warning: None,
        }
    }
}

/// Lock-free atomic callback health metrics updated from real-time audio callbacks.
///
/// Every method performs only relaxed atomic operations with zero allocations and zero locks.
#[derive(Debug, Default)]
pub struct CallbackMetrics {
    pub callback_overruns: AtomicU64,
    pub xruns: AtomicU64,
    pub capture_ring_drops: AtomicU64,
    pub worst_callback_us: AtomicU64,
}

impl CallbackMetrics {
    /// Record an audio callback execution duration in microseconds against the
    /// nominal quantum budget in microseconds.
    #[inline]
    pub fn record_duration(&self, elapsed_us: u64, budget_us: u64) {
        self.worst_callback_us
            .fetch_max(elapsed_us, Ordering::Relaxed);
        if budget_us > 0 && elapsed_us > budget_us {
            self.callback_overruns.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_capture_drops(&self, dropped_frames: u64) {
        if dropped_frames > 0 {
            self.capture_ring_drops
                .fetch_add(dropped_frames, Ordering::Relaxed);
        }
    }

    #[inline]
    #[must_use]
    pub fn overruns(&self) -> u64 {
        self.callback_overruns.load(Ordering::Relaxed)
    }

    #[inline]
    #[must_use]
    pub fn xrun_count(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }

    #[inline]
    #[must_use]
    pub fn capture_drops(&self) -> u64 {
        self.capture_ring_drops.load(Ordering::Relaxed)
    }

    #[inline]
    #[must_use]
    pub fn worst_us(&self) -> u64 {
        self.worst_callback_us.load(Ordering::Relaxed)
    }
}

/// Compute the nominal callback time budget in microseconds for `frames` at `sample_rate`.
#[inline]
#[must_use]
pub const fn quantum_budget_us(frames: u32, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    (frames as u64 * 1_000_000) / sample_rate as u64
}

/// Clamp a requested RT priority into the range permitted by `rtkit-daemon`
/// (`1..=max_rt_priority`, returning `None` if `max_rt_priority < 1`).
#[must_use]
pub fn clamp_rtkit_priority(desired_priority: i32, max_rt_priority: i32) -> Option<u32> {
    if max_rt_priority < 1 {
        return None;
    }
    let clamped = desired_priority.clamp(1, max_rt_priority);
    u32::try_from(clamped).ok()
}

/// Compute a safe `RLIMIT_RTTIME` microsecond cap for `rtkit-daemon` (`MakeThreadRealtime`
/// requires `RLIMIT_RTTIME` to be finite and `<= RTTimeUSecMax`).
#[must_use]
pub fn compute_rtkit_rttime_limit(rttime_usec_max: i64) -> Option<u64> {
    if rttime_usec_max <= 0 {
        return None;
    }
    u64::try_from(rttime_usec_max).ok().map(|v| v.min(200_000))
}

/// Attempt to elevate the calling thread to real-time priority:
/// 1. Direct `SCHED_FIFO` via `pthread_setschedparam` (when `RLIMIT_RTPRIO` / `CAP_SYS_NICE` is set)
/// 2. `rtkit-daemon` over system D-Bus (`org.freedesktop.RealtimeKit1.MakeThreadRealtime`),
///    which grants unprivileged desktop users real-time priority out of the box on Ubuntu/Fedora/Arch
/// 3. Direct `SCHED_RR` fallback
///
/// Never fails startup: if all elevation mechanisms are unavailable, returns `active: false`
/// with a clear `warning` explaining how to configure Linux real-time limits.
#[cfg(target_os = "linux")]
#[must_use]
pub fn apply_realtime_scheduling(target_priority: i32) -> SchedulingReport {
    if let Ok(prio) = try_set_policy(libc::SCHED_FIFO, target_priority) {
        tracing::info!(
            policy = "SCHED_FIFO",
            priority = prio,
            "enabled Linux real-time thread scheduling"
        );
        return SchedulingReport {
            active: true,
            policy: format!("SCHED_FIFO (prio {prio})"),
            priority: prio,
            warning: None,
        };
    }

    match try_rtkit_realtime(target_priority) {
        Ok(prio) => {
            tracing::info!(
                policy = "SCHED_RR (rtkit)",
                priority = prio,
                "enabled Linux real-time thread scheduling via rtkit-daemon"
            );
            return SchedulingReport {
                active: true,
                policy: format!("rtkit RT (prio {prio})"),
                priority: prio as i32,
                warning: None,
            };
        }
        Err(rtkit_err) => {
            tracing::debug!("rtkit realtime elevation unavailable: {rtkit_err}");
        }
    }

    let rr_target = (target_priority - 10).max(1);
    if let Ok(prio) = try_set_policy(libc::SCHED_RR, rr_target) {
        tracing::info!(
            policy = "SCHED_RR",
            priority = prio,
            "enabled Linux round-robin real-time scheduling"
        );
        return SchedulingReport {
            active: true,
            policy: format!("SCHED_RR (prio {prio})"),
            priority: prio,
            warning: None,
        };
    }

    let last_err = std::io::Error::last_os_error();
    let warning = format!(
        "Real-time scheduling unavailable ({last_err}; rtkit also unavailable): configure /etc/security/limits.d/99-soundmaster-realtime.conf or ensure rtkit-daemon is running (see docs/LINUX_LATENCY_GUIDE.md); running with standard priority"
    );
    tracing::warn!("{warning}");
    SchedulingReport {
        active: false,
        policy: "SCHED_OTHER (standard)".to_string(),
        priority: 0,
        warning: Some(warning),
    }
}

/// Request real-time thread scheduling from `rtkit-daemon` (`org.freedesktop.RealtimeKit1`)
/// over the Linux system D-Bus. Runs once at thread startup (never inside RT callbacks).
#[cfg(target_os = "linux")]
fn try_rtkit_realtime(desired_priority: i32) -> Result<u32, String> {
    let conn = zbus::blocking::Connection::system().map_err(|e| format!("system D-Bus: {e}"))?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.RealtimeKit1",
        "/org/freedesktop/RealtimeKit1",
        "org.freedesktop.RealtimeKit1",
    )
    .map_err(|e| format!("rtkit proxy: {e}"))?;

    let max_prio: i32 = proxy
        .get_property("MaxRealtimePriority")
        .map_err(|e| format!("MaxRealtimePriority: {e}"))?;
    let prio = clamp_rtkit_priority(desired_priority, max_prio)
        .ok_or_else(|| format!("rtkit MaxRealtimePriority={max_prio} disallows RT"))?;

    let rttime_max: i64 = proxy
        .get_property("RTTimeUSecMax")
        .map_err(|e| format!("RTTimeUSecMax: {e}"))?;
    let rttime_limit = compute_rtkit_rttime_limit(rttime_max)
        .ok_or_else(|| format!("rtkit RTTimeUSecMax={rttime_max} is invalid"))?;

    // Set finite RLIMIT_RTTIME as required by rtkit-daemon before MakeThreadRealtime.
    let mut current_limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current_limit` is a valid out-pointer for `getrlimit(RLIMIT_RTTIME)`.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &raw mut current_limit) } == 0 {
        let hard = if current_limit.rlim_max == libc::RLIM_INFINITY {
            rttime_limit
        } else {
            current_limit.rlim_max.min(rttime_limit)
        };
        let soft = hard.min(rttime_limit);
        let desired = libc::rlimit {
            rlim_cur: soft,
            rlim_max: hard,
        };
        // SAFETY: `desired` is a valid initialized `rlimit` struct for `setrlimit(RLIMIT_RTTIME)`.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &raw const desired) };
    }

    // SAFETY: `SYS_gettid` takes no arguments and returns the current kernel thread ID.
    let tid_raw = unsafe { libc::syscall(libc::SYS_gettid) };
    let tid = u64::try_from(tid_raw).map_err(|_| format!("invalid kernel tid {tid_raw}"))?;

    proxy
        .call_method("MakeThreadRealtime", &(tid, prio))
        .map_err(|e| format!("MakeThreadRealtime(tid={tid}, prio={prio}): {e}"))?;
    Ok(prio)
}

#[cfg(target_os = "linux")]
fn try_set_policy(policy: libc::c_int, desired_priority: i32) -> Result<i32, i32> {
    // SAFETY: `sched_get_priority_min` / `sched_get_priority_max` are standard POSIX queries
    // taking only the scheduling policy constant.
    let min_prio = unsafe { libc::sched_get_priority_min(policy) };
    let max_prio = unsafe { libc::sched_get_priority_max(policy) };
    if min_prio < 0 || max_prio < 0 {
        return Err(libc::EINVAL);
    }
    let clamped = desired_priority.clamp(min_prio, max_prio);
    let param = libc::sched_param {
        sched_priority: clamped,
    };
    // SAFETY: `pthread_self()` returns the calling thread handle and `&param` points to a
    // valid initialized `sched_param` struct for the duration of the syscall.
    let rc = unsafe { libc::pthread_setschedparam(libc::pthread_self(), policy, &raw const param) };
    if rc == 0 {
        Ok(clamped)
    } else {
        Err(rc)
    }
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn apply_realtime_scheduling(_target_priority: i32) -> SchedulingReport {
    SchedulingReport::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantum_budget_calculates_microseconds_accurately() {
        assert_eq!(quantum_budget_us(480, 48_000), 10_000);
        assert_eq!(quantum_budget_us(256, 48_000), 5_333);
        assert_eq!(quantum_budget_us(128, 48_000), 2_666);
        assert_eq!(quantum_budget_us(512, 0), 0);
    }

    #[test]
    fn callback_metrics_tracks_worst_duration_and_overruns() {
        let metrics = CallbackMetrics::default();
        metrics.record_duration(450, 2_666);
        assert_eq!(metrics.worst_us(), 450);
        assert_eq!(metrics.overruns(), 0);

        metrics.record_duration(3_100, 2_666);
        assert_eq!(metrics.worst_us(), 3_100);
        assert_eq!(metrics.overruns(), 1);

        metrics.record_duration(900, 2_666);
        assert_eq!(metrics.worst_us(), 3_100);
        assert_eq!(metrics.overruns(), 1);

        metrics.record_xrun();
        metrics.record_capture_drops(64);
        assert_eq!(metrics.xrun_count(), 1);
        assert_eq!(metrics.capture_drops(), 64);
    }

    #[test]
    fn apply_realtime_scheduling_never_panics_without_privileges() {
        let report = apply_realtime_scheduling(70);
        assert!(!report.policy.is_empty());
        #[cfg(target_os = "linux")]
        if !report.active {
            assert!(report.warning.is_some());
        }
    }

    #[test]
    fn rtkit_priority_and_rttime_helpers_clamp_to_daemon_bounds() {
        assert_eq!(clamp_rtkit_priority(70, 20), Some(20));
        assert_eq!(clamp_rtkit_priority(10, 20), Some(10));
        assert_eq!(clamp_rtkit_priority(0, 20), Some(1));
        assert_eq!(clamp_rtkit_priority(20, 0), None);
        assert_eq!(clamp_rtkit_priority(20, -1), None);

        assert_eq!(compute_rtkit_rttime_limit(200_000), Some(200_000));
        assert_eq!(compute_rtkit_rttime_limit(500_000), Some(200_000));
        assert_eq!(compute_rtkit_rttime_limit(100_000), Some(100_000));
        assert_eq!(compute_rtkit_rttime_limit(0), None);
        assert_eq!(compute_rtkit_rttime_limit(-5), None);
    }
}
