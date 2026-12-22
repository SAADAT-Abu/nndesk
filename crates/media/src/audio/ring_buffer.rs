//! Single-producer single-consumer (SPSC) lock-free `f32` ring buffer dedicated to real-time audio
//! threads:
//! the internal capacity is rounded up to a power of 2, and synchronized through `Acquire/Release`
//! atomic read/write cursors.
//! Ring buffer ownership is split once at creation into the non-cloneable `SpscProducer` /
//! `SpscConsumer`:
//! the write cursor, read cursor and non-atomic sample slots can each only be accessed by the
//! thread holding the corresponding exclusive handle, so safe Rust
//! cannot construct two producers or two consumers; the read-only statistics handle exposes no
//! mutation entry.
//!
//! @author kongweiguang

use std::{
    cell::UnsafeCell,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

/// SPSC shared storage. This type is private; the public entries can only reach it through the
/// exclusive endpoints below or the read-only statistics handle.
struct RingInner {
    storage: UnsafeCell<Box<[f32]>>,
    mask: usize,
    capacity: usize,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    dropped_samples: AtomicU64,
}

// SAFETY: `RingInner` is not exposed directly. `SpscProducer` is the only entry writing `write_pos`
// and free slots,
// and `SpscConsumer` is the only entry writing `read_pos` and published slots; both mutate state
// through `&mut self`
// and are not cloneable. The Acquire/Release publishing order guarantees cross-thread sample
// visibility, and the statistics atomics can be read concurrently safely.
unsafe impl Send for RingInner {}
unsafe impl Sync for RingInner {}

/// Ring buffer constructor/owner. After `split`, ownership moves to the single producer and
/// consumer.
pub struct LockFreeAudioRingBuffer {
    inner: Box<RingInner>,
}

/// Read-only ring statistics snapshot entry; it can be cloned, but has no push, pop or cursor
/// mutation methods.
#[derive(Clone)]
pub struct RingStats {
    inner: Arc<RingInner>,
}

/// The single SPSC producer handle (not cloneable; write methods require `&mut self`).
pub struct SpscProducer {
    inner: Arc<RingInner>,
}

/// The single SPSC consumer handle (not cloneable; read methods require `&mut self`).
pub struct SpscConsumer {
    inner: Arc<RingInner>,
}

impl LockFreeAudioRingBuffer {
    /// Creates a lock-free ring buffer with a power-of-2 capacity of at least `min_samples` (floor
    /// 1024 samples).
    pub fn with_min_capacity(min_samples: usize) -> Self {
        let capacity = min_samples.max(1024).next_power_of_two();
        Self {
            inner: Box::new(RingInner {
                storage: UnsafeCell::new(vec![0.0_f32; capacity].into_boxed_slice()),
                mask: capacity - 1,
                capacity,
                write_pos: AtomicUsize::new(0),
                read_pos: AtomicUsize::new(0),
                dropped_samples: AtomicU64::new(0),
            }),
        }
    }

    /// Splits the single producer and consumer once; the constructor itself is then consumed and
    /// cannot split or clone endpoints again.
    pub fn split(self) -> (SpscProducer, SpscConsumer) {
        let inner: Arc<RingInner> = Arc::from(self.inner);
        (
            SpscProducer {
                inner: Arc::clone(&inner),
            },
            SpscConsumer { inner },
        )
    }

    /// Returns the maximum number of samples the ring buffer can hold (read-only query at
    /// construction).
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }
}

impl RingStats {
    /// Returns the maximum number of samples the ring buffer can hold.
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Returns a snapshot of the current readable sample count.
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// Returns a snapshot of the current free writable sample count.
    pub fn available_write(&self) -> usize {
        available_write(&self.inner)
    }

    /// Returns the total samples dropped because the ring buffer was full since creation.
    pub fn dropped_samples(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }
}

impl SpscProducer {
    /// Returns a read-only statistics handle, so another thread can query occupancy without taking
    /// production rights.
    pub fn stats(&self) -> RingStats {
        RingStats {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Returns a snapshot of the current free writable sample count.
    pub fn available_write(&self) -> usize {
        available_write(&self.inner)
    }

    /// Returns a snapshot of the current readable sample count (read-only, not changing the
    /// producer cursor).
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// Returns the total samples dropped because the ring buffer was full since creation.
    pub fn dropped_samples(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }

    /// Producer-side lock-free write of a sample slice; when space runs out only the prefix that
    /// fits is written and the dropped samples counted.
    pub fn push_slice(&mut self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write < samples.len() {
            inner
                .dropped_samples
                .fetch_add((samples.len() - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        let start = w & inner.mask;
        let first = to_write.min(inner.capacity - start);
        let second = to_write - first;
        // SAFETY: the current exclusive producer only writes the free range the consumer has not
        // read yet; the consumer does not write these slots at the same time.
        unsafe {
            let buf = &mut *inner.storage.get();
            buf[start..start + first].copy_from_slice(&samples[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&samples[first..to_write]);
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Writes interleaved samples at whole-frame granularity, never committing half frames; returns
    /// the sample count (always a multiple of `channels`).
    pub fn push_slice_frames(&mut self, samples: &[f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let complete_samples = (samples.len() / ch) * ch;
        if complete_samples == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = (free / ch * ch).min(complete_samples);
        if to_write < samples.len() {
            inner
                .dropped_samples
                .fetch_add((samples.len() - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        let start = w & inner.mask;
        let first = to_write.min(inner.capacity - start);
        let second = to_write - first;
        // SAFETY: same as `push_slice`; the exclusive producer only writes free whole-frame ranges.
        unsafe {
            let buf = &mut *inner.storage.get();
            buf[start..start + first].copy_from_slice(&samples[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&samples[first..to_write]);
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Downmixes multichannel interleaved samples into mono by per-frame averaging and writes them,
    /// without allocating temporary heap memory in the real-time callback.
    pub fn push_downmixed_mono(&mut self, interleaved: &[f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let frames = interleaved.len() / ch;
        if frames == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = frames.min(free);
        if to_write < frames {
            inner
                .dropped_samples
                .fetch_add((frames - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        // SAFETY: the exclusive producer only writes free slots, finally publishing the write
        // cursor once with Release.
        unsafe {
            let buf = &mut *inner.storage.get();
            for i in 0..to_write {
                let base = i * ch;
                let mono =
                    crate::audio::resampler::downmix_frame_to_mono(&interleaved[base..base + ch]);
                buf[(w.wrapping_add(i)) & inner.mask] = mono;
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }
}

impl SpscConsumer {
    /// Returns the read-only statistics handle.
    pub fn stats(&self) -> RingStats {
        RingStats {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Returns a snapshot of the current readable sample count.
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// Reads and clears the overflow dropped sample count (only the consumer may do this, avoiding
    /// a statistics reset race).
    pub fn take_dropped_samples(&mut self) -> u64 {
        self.inner.dropped_samples.swap(0, Ordering::AcqRel)
    }

    /// Lock-free read of up to `out.len()` samples directly into the caller's slice, without
    /// allocating heap memory.
    pub fn pop_into_slice(&mut self, out: &mut [f32]) -> usize {
        pop_into_slice_inner(&self.inner, out)
    }

    /// Reads interleaved samples in whole frames; output space short of a full frame at the tail is
    /// left unchanged, avoiding channel rotation.
    pub fn pop_into_slice_frames(&mut self, out: &mut [f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let aligned = (out.len() / ch) * ch;
        pop_into_slice_inner(&self.inner, &mut out[..aligned])
    }

    /// Lock-free read of up to `max_samples` samples appended to `out` (for non-real-time
    /// consumers).
    pub fn pop_into(&mut self, out: &mut Vec<f32>, max_samples: usize) -> usize {
        if max_samples == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let r = inner.read_pos.load(Ordering::Relaxed);
        let w = inner.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(inner.capacity);
        let to_read = avail.min(max_samples);
        if to_read == 0 {
            return 0;
        }

        let start = r & inner.mask;
        let first = to_read.min(inner.capacity - start);
        let second = to_read - first;
        out.reserve(to_read);
        // SAFETY: the exclusive consumer only reads ranges the producer has published with Release
        // and that have not been overwritten yet.
        unsafe {
            let buf = &*inner.storage.get();
            out.extend_from_slice(&buf[start..start + first]);
            if second > 0 {
                out.extend_from_slice(&buf[..second]);
            }
        }
        inner
            .read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }
}

fn available_read(inner: &RingInner) -> usize {
    let w = inner.write_pos.load(Ordering::Acquire);
    let r = inner.read_pos.load(Ordering::Relaxed);
    w.wrapping_sub(r).min(inner.capacity)
}

fn available_write(inner: &RingInner) -> usize {
    let w = inner.write_pos.load(Ordering::Relaxed);
    let r = inner.read_pos.load(Ordering::Acquire);
    let used = w.wrapping_sub(r).min(inner.capacity);
    inner.capacity - used
}

fn pop_into_slice_inner(inner: &RingInner, out: &mut [f32]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let r = inner.read_pos.load(Ordering::Relaxed);
    let w = inner.write_pos.load(Ordering::Acquire);
    let avail = w.wrapping_sub(r).min(inner.capacity);
    let to_read = avail.min(out.len());
    if to_read == 0 {
        return 0;
    }

    let start = r & inner.mask;
    let first = to_read.min(inner.capacity - start);
    let second = to_read - first;
    // SAFETY: the exclusive consumer only reads published ranges; the producer does not overwrite
    // these slots before read_pos advances.
    unsafe {
        let buf = &*inner.storage.get();
        out[..first].copy_from_slice(&buf[start..start + first]);
        if second > 0 {
            out[first..to_read].copy_from_slice(&buf[..second]);
        }
    }
    inner
        .read_pos
        .store(r.wrapping_add(to_read), Ordering::Release);
    to_read
}
