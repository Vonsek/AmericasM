//! Wait-free, lock-free Single-Producer Single-Consumer (SPSC) PCM16 audio ring buffer.
//!
//! Designed specifically for bridging real-time WASAPI capture/render threads and the
//! multiplayer network tick with **zero mutex locks**, **zero heap allocations**, and
//! **zero unsafe code**.

use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Window after the most recent producer push during which consumer shortfalls count as underruns
/// (prevents idle room silence from inflating underrun telemetry at 96,000 samples/sec).
const ACTIVE_SPEECH_UNDERRUN_WINDOW_MS: u64 = 100;

/// Wait-free SPSC ring buffer storing `i16` PCM samples with overrun & underrun counters.
pub struct SpscPcmRing {
    buf: Box<[AtomicI16]>,
    mask: usize,
    read_idx: AtomicUsize,
    write_idx: AtomicUsize,
    reset_requested: AtomicBool,
    created_at: Instant,
    /// Monotonic milliseconds (+1 sentinel, `0` = never pushed) since `created_at` of last push.
    last_push_ms: AtomicU64,
    overruns: AtomicU64,
    underruns: AtomicU64,
}

impl SpscPcmRing {
    /// Creates a ring buffer whose capacity is rounded up to the next power of two (min 64).
    pub fn new(min_capacity: usize) -> Self {
        let cap = min_capacity.max(64).next_power_of_two();
        let buf: Vec<AtomicI16> = (0..cap).map(|_| AtomicI16::new(0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            mask: cap - 1,
            read_idx: AtomicUsize::new(0),
            write_idx: AtomicUsize::new(0),
            reset_requested: AtomicBool::new(false),
            created_at: Instant::now(),
            last_push_ms: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }

    #[inline]
    fn elapsed_ms_nonzero(&self) -> u64 {
        (self.created_at.elapsed().as_millis() as u64).saturating_add(1)
    }

    /// Total sample capacity of the ring buffer (always a power of two).
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Number of samples currently available to read (clamped to `capacity()`).
    #[inline]
    pub fn available(&self) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Acquire);
        let diff = w.wrapping_sub(r);
        if diff > self.buf.len() { 0 } else { diff }
    }

    /// Number of free sample slots available for writing.
    #[inline]
    pub fn free_space(&self) -> usize {
        self.capacity().saturating_sub(self.available())
    }

    /// Total dropped samples due to producer overrun since creation.
    #[inline]
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Total zero-filled samples due to consumer underrun during active speech since creation.
    #[inline]
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Producer-side non-blocking push of `samples`.
    ///
    /// Writes as many samples as fit without blocking; any excess samples are dropped and
    /// counted in [`Self::overruns`]. Returns the number of samples written.
    pub fn push_slice(&self, samples: &[i16]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(self.buf.len());
        let free = self.buf.len().saturating_sub(used);
        let to_write = samples.len().min(free);
        let dropped = samples.len() - to_write;
        if dropped > 0 {
            self.overruns.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        for (i, &sample) in samples[..to_write].iter().enumerate() {
            let slot = w.wrapping_add(i) & self.mask;
            self.buf[slot].store(sample, Ordering::Relaxed);
        }
        if to_write > 0 {
            self.last_push_ms
                .store(self.elapsed_ms_nonzero(), Ordering::Release);
            self.write_idx
                .store(w.wrapping_add(to_write), Ordering::Release);
        }
        to_write
    }

    #[inline]
    fn service_pending_reset_consumer(&self) {
        if self.reset_requested.swap(false, Ordering::AcqRel) {
            let w = self.write_idx.load(Ordering::Acquire);
            self.read_idx.store(w, Ordering::Release);
            self.last_push_ms.store(0, Ordering::Release);
        }
    }

    /// Consumer-side exact frame pop: succeeds and fills `dst` ONLY if `dst.len()` samples are
    /// currently buffered; otherwise leaves `dst` untouched and returns `false` without
    /// counting an underrun.
    pub fn pop_exact(&self, dst: &mut [i16]) -> bool {
        self.service_pending_reset_consumer();
        if dst.is_empty() {
            return true;
        }
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(self.buf.len());
        if avail < dst.len() {
            return false;
        }
        for (i, out) in dst.iter_mut().enumerate() {
            let slot = r.wrapping_add(i) & self.mask;
            *out = self.buf[slot].load(Ordering::Relaxed);
        }
        self.read_idx
            .store(r.wrapping_add(dst.len()), Ordering::Release);
        true
    }

    /// Consumer-side real-time audio callback pop: reads up to `dst.len()` samples and fills any
    /// shortfall with `0` (silence), recording shortfalls in [`Self::underruns`] ONLY when speech
    /// was pushed within the past 100 ms (suppressing idle-silence counter inflation).
    ///
    /// Returns the number of real (non-silence-padded) samples popped.
    pub fn pop_or_silence(&self, dst: &mut [i16]) -> usize {
        self.service_pending_reset_consumer();
        if dst.is_empty() {
            return 0;
        }
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(self.buf.len());
        let to_read = dst.len().min(avail);
        for (i, out) in dst[..to_read].iter_mut().enumerate() {
            let slot = r.wrapping_add(i) & self.mask;
            *out = self.buf[slot].load(Ordering::Relaxed);
        }
        if to_read > 0 {
            self.read_idx
                .store(r.wrapping_add(to_read), Ordering::Release);
        }
        if to_read < dst.len() {
            dst[to_read..].fill(0);
            let last_push = self.last_push_ms.load(Ordering::Acquire);
            if last_push != 0 {
                let now_ms = self.elapsed_ms_nonzero();
                if now_ms.saturating_sub(last_push) <= ACTIVE_SPEECH_UNDERRUN_WINDOW_MS {
                    self.underruns
                        .fetch_add((dst.len() - to_read) as u64, Ordering::Relaxed);
                }
            }
        }
        to_read
    }

    /// Producer-safe asynchronous clear request drained exclusively by the consumer thread
    /// on its next pop (eliminates SPSC data race on `read_idx`).
    #[inline]
    pub fn request_clear(&self) {
        self.last_push_ms.store(0, Ordering::Release);
        self.reset_requested.store(true, Ordering::Release);
    }

    /// Consumer-side discard of all currently buffered samples.
    ///
    /// Must be called ONLY from the consumer thread (use [`Self::request_clear`] from the
    /// producer thread).
    pub fn clear(&self) {
        self.reset_requested.store(false, Ordering::Release);
        let w = self.write_idx.load(Ordering::Acquire);
        self.read_idx.store(w, Ordering::Release);
        self.last_push_ms.store(0, Ordering::Release);
    }
}
