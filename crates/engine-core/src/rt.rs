//! Real-time audio thread utilities: frame-aligned SPSC ring-buffer transfers
//! and lock-free thread wakeup signaling.
//!
//! All functions in this module are strictly real-time safe: zero heap allocations,
//! zero blocking locks, and deterministic execution time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::thread::{self, Thread};
use std::time::Duration;

/// Round a raw sample count down to a whole number of interleaved audio frames
/// (`channels` samples per frame).
///
/// Returns `0` if `channels == 0`.
#[inline]
#[must_use]
pub const fn frame_floor(samples: usize, channels: usize) -> usize {
    match samples.checked_div(channels) {
        Some(frames) => frames * channels,
        None => 0,
    }
}

/// Write as many complete interleaved frames from `src` into `producer` as will fit.
///
/// Always writes `frame_floor(min(producer.slots(), src.len()), channels)` samples so
/// partial frames can never split channel alignment (e.g., swapping Left and Right).
/// Returns the number of samples written. Zero heap allocations.
#[inline]
pub fn push_frames(producer: &mut rtrb::Producer<f32>, src: &[f32], channels: usize) -> usize {
    let to_write = frame_floor(producer.slots().min(src.len()), channels);
    if to_write == 0 {
        return 0;
    }

    if let Ok(mut chunk) = producer.write_chunk(to_write) {
        let (s1, s2) = chunk.as_mut_slices();
        let n1 = s1.len();
        s1.copy_from_slice(&src[..n1]);
        if !s2.is_empty() {
            s2.copy_from_slice(&src[n1..n1 + s2.len()]);
        }
        chunk.commit_all();
        to_write
    } else {
        0
    }
}

/// Read as many complete interleaved frames from `consumer` into `dst` as are available,
/// zero-filling any remaining tail of `dst` on partial or complete underrun.
///
/// Always reads `frame_floor(min(consumer.slots(), dst.len()), channels)` samples so
/// channel alignment is strictly preserved across underruns.
/// Returns the number of samples read from `consumer` (excluding zero-filled tail).
/// Zero heap allocations.
#[inline]
pub fn pop_frames(consumer: &mut rtrb::Consumer<f32>, dst: &mut [f32], channels: usize) -> usize {
    let to_read = frame_floor(consumer.slots().min(dst.len()), channels);
    let mut copied = 0usize;

    if to_read > 0 {
        if let Ok(chunk) = consumer.read_chunk(to_read) {
            let (s1, s2) = chunk.as_slices();
            let n1 = s1.len();
            dst[..n1].copy_from_slice(s1);
            copied = n1;
            if !s2.is_empty() {
                dst[copied..copied + s2.len()].copy_from_slice(s2);
                copied += s2.len();
            }
            chunk.commit_all();
        }
    }

    if copied < dst.len() {
        dst[copied..].fill(0.0);
    }

    copied
}

/// Lock-free single-waiter wakeup primitive used by the capture thread to wake the
/// downstream DSP thread immediately when new audio frames arrive.
#[derive(Debug, Default)]
pub struct Wakeup {
    pending: AtomicBool,
    thread: OnceLock<Thread>,
}

impl Wakeup {
    /// Create a new unregistered [`Wakeup`] with no pending signal.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            thread: OnceLock::new(),
        }
    }

    /// Register the calling thread (the DSP thread) as the target to unpark on [`Wakeup::notify`].
    pub fn register_current(&self) {
        let _ = self.thread.set(thread::current());
    }

    /// Signal pending work and unpark the registered waiter thread, if registered.
    ///
    /// Safe to call from a real-time audio capture thread (zero allocations, no mutex).
    #[inline]
    pub fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// Wait until notified or until `timeout` elapses.
    ///
    /// Returns immediately without parking if [`Wakeup::notify`] was already called;
    /// otherwise parks up to `timeout` and clears the pending flag on return.
    #[inline]
    pub fn wait(&self, timeout: Duration) {
        if self.pending.swap(false, Ordering::AcqRel) {
            return;
        }
        thread::park_timeout(timeout);
        self.pending.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn frame_floor_handles_edge_cases() {
        assert_eq!(frame_floor(0, 2), 0);
        assert_eq!(frame_floor(1, 2), 0);
        assert_eq!(frame_floor(5, 2), 4);
        assert_eq!(frame_floor(6, 2), 6);
        assert_eq!(frame_floor(7, 4), 4);
        assert_eq!(frame_floor(7, 1), 7);
        assert_eq!(frame_floor(7, 0), 0);
    }

    #[test]
    fn reads_and_writes_stay_frame_aligned_with_odd_slots() {
        // Ring capacity 5 with stereo (2 channels): odd number of free slots.
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(5);
        let src = [1.0_f32, -1.0, 2.0, -2.0, 3.0, -3.0];

        // 5 free slots -> only 4 samples (2 full stereo frames) may be written.
        let written = push_frames(&mut prod, &src, 2);
        assert_eq!(written, 4);
        assert_eq!(prod.slots(), 1);

        // 1 free slot left -> 0 samples written (never splits a stereo frame).
        let written2 = push_frames(&mut prod, &src[4..], 2);
        assert_eq!(written2, 0);

        // Drain 1 frame (2 samples): leaves 2 samples in ring, 3 free slots.
        let mut dst = [99.0_f32; 2];
        let read1 = pop_frames(&mut cons, &mut dst, 2);
        assert_eq!(read1, 2);
        assert_eq!(dst, [1.0, -1.0]);

        // 3 free slots -> pushing 4 samples writes only 2 (1 full frame).
        let written3 = push_frames(&mut prod, &src[4..], 2);
        assert_eq!(written3, 2);

        // Verify exact L/R ordering was preserved across wrap-around.
        let mut dst4 = [0.0_f32; 4];
        let read2 = pop_frames(&mut cons, &mut dst4, 2);
        assert_eq!(read2, 4);
        assert_eq!(dst4, [2.0, -2.0, 3.0, -3.0]);

        // Even if an odd number of samples were ever present in the ring (3 samples),
        // pop_frames only reads complete frames (2 samples) and zero-fills the rest.
        prod.push(10.0).unwrap();
        prod.push(-10.0).unwrap();
        prod.push(20.0).unwrap();
        let mut dst_odd = [42.0_f32; 4];
        let read_odd = pop_frames(&mut cons, &mut dst_odd, 2);
        assert_eq!(read_odd, 2);
        assert_eq!(dst_odd, [10.0, -10.0, 0.0, 0.0]);
        assert_eq!(cons.slots(), 1);
    }

    #[test]
    fn pop_frames_zero_fills_on_underrun() {
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(8);

        // Completely empty ring -> zero-fills entire destination.
        let mut dst = [7.5_f32; 6];
        let read_empty = pop_frames(&mut cons, &mut dst, 2);
        assert_eq!(read_empty, 0);
        assert_eq!(dst, [0.0; 6]);

        // Partial underrun: 1 stereo frame available for a 3-frame destination.
        assert_eq!(push_frames(&mut prod, &[0.25, -0.25], 2), 2);
        let mut dst_partial = [9.0_f32; 6];
        let read_partial = pop_frames(&mut cons, &mut dst_partial, 2);
        assert_eq!(read_partial, 2);
        assert_eq!(dst_partial, [0.25, -0.25, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn wakeup_notify_before_wait_returns_immediately() {
        let wakeup = Arc::new(Wakeup::new());
        wakeup.register_current();

        wakeup.notify();

        let start = Instant::now();
        wakeup.wait(Duration::from_secs(2));
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "notify before wait should return immediately, took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wakeup_unparks_waiting_thread() {
        let wakeup = Arc::new(Wakeup::new());
        let w_child = Arc::clone(&wakeup);
        let started = Arc::new(AtomicBool::new(false));
        let started_child = Arc::clone(&started);

        let handle = thread::spawn(move || {
            w_child.register_current();
            started_child.store(true, Ordering::Release);
            let t0 = Instant::now();
            w_child.wait(Duration::from_secs(2));
            t0.elapsed()
        });

        while !started.load(Ordering::Acquire) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(10));
        wakeup.notify();

        let elapsed = handle.join().expect("child thread joined");
        assert!(
            elapsed < Duration::from_millis(250),
            "expected fast wakeup, took {elapsed:?}"
        );
    }
}
