//! Frame buffer pool with zero per-frame heap allocation, a depth-1 latest-frame overwrite slot and
//! the cross-platform frame surface abstraction.
//!
//! @author kongweiguang

use std::{
    fmt,
    ops::{Deref, DerefMut},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_application::ports::media::PixelFormat;

/// Maximum capacity a single reclaimed buffer may keep in the default pool (64 MiB), preventing
/// resident memory bloat after extreme resolution switches.
const DEFAULT_MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// Single-buffer reclaim cap (40 MiB) of the frame buffer pool unified across production pipelines
/// for 4K BGRA8 (3840x2160x4 ~ 33.2 MiB + alignment headroom),
/// fully preventing 4K pictures on the host capture and controller decode paths from being dropped
/// every frame and reallocated repeatedly under a too small 16/32 MiB cap.
pub const DEFAULT_FRAME_POOL_MAX_BYTES: usize = 40 * 1024 * 1024;

/// Reusable frame buffer pool, recycling `Vec<u8>` through a bounded lock-free queue.
///
/// Scope notes:
/// - the host capture path (`HostMediaRunner`) and the encode side can keep reusing pooled
///   `Vec<u8>` with zero allocation during steady state streaming;
/// - on the controller decode path (`ViewerMediaRunner`), `gpui::RenderImage` privately holds a
///   `SmallVec<[image::Frame; 1]>` internally
///   and exposes no API to hand back the underlying `Vec<u8>`, so steady state picture buffers that
///   have entered the render layer belong to `RenderImage` and are released with `drop_image`;
///   the pool mainly reclaims intermediate frame buffers that are overwritten in
///   `AtomicLatestFrameSlot` or evicted by a `Flush` during frame bursts/window backgrounding.
#[derive(Clone, Debug)]
pub struct FrameBufferPool {
    inner: Arc<FrameBufferPoolInner>,
}

#[derive(Debug)]
struct FrameBufferPoolInner {
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    max_retained_bytes: usize,
    allocations: AtomicU64,
    reuses: AtomicU64,
    recycles: AtomicU64,
}

/// Buffer pool statistics snapshot, for diagnosing whether the steady state hot path has unexpected
/// heap allocations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FramePoolStats {
    pub allocations: u64,
    pub reuses: u64,
    pub recycles: u64,
    pub available: usize,
}

impl FrameBufferPool {
    /// Creates a reusable buffer pool with the given pool depth and single-buffer reclaim cap.
    pub fn new(pool_depth: usize, max_retained_bytes: usize) -> Self {
        let depth = pool_depth.max(1);
        let (tx, rx) = bounded(depth);
        Self {
            inner: Arc::new(FrameBufferPoolInner {
                tx,
                rx,
                max_retained_bytes: max_retained_bytes.max(4096),
                allocations: AtomicU64::new(0),
                reuses: AtomicU64::new(0),
                recycles: AtomicU64::new(0),
            }),
        }
    }

    /// Creates a buffer pool with the default reclaim cap (64 MiB), prewarming `prewarm_count`
    /// buffers with the given initial byte count.
    pub fn with_prewarm(pool_depth: usize, prewarm_count: usize, initial_bytes: usize) -> Self {
        let pool = Self::new(pool_depth, DEFAULT_MAX_RETAINED_BYTES);
        let count = prewarm_count.min(pool_depth.max(1));
        for _ in 0..count {
            let buf = Vec::with_capacity(initial_bytes);
            if pool.inner.tx.try_send(buf).is_ok() {
                pool.inner.allocations.fetch_add(1, Ordering::Relaxed);
            }
        }
        pool
    }

    /// Gets a writable buffer of exactly `len` bytes; it prefers reusing existing memory from the
    /// pool, only growing capacity when short.
    pub fn acquire_sized(&self, len: usize) -> PooledBuffer {
        let mut data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                reused.clear();
                if reused.capacity() < len {
                    reused.reserve(len - reused.capacity());
                }
                reused
            }
            Err(_) => {
                self.inner.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::with_capacity(len)
            }
        };
        data.resize(len, 0);
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// Gets a cleared writable buffer with at least `min_capacity` capacity, suitable for encoders
    /// reusing output slices.
    pub fn acquire_with_capacity(&self, min_capacity: usize) -> PooledBuffer {
        let data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                reused.clear();
                if reused.capacity() < min_capacity {
                    reused.reserve(min_capacity - reused.capacity());
                }
                reused
            }
            Err(_) => {
                self.inner.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::with_capacity(min_capacity)
            }
        };
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// Gets an overwritable buffer that keeps its already initialized length (without clearing the
    /// old `len`), reused by color conversion and decoder whole-frame overwrite paths:
    /// when the target frame size is unchanged, `dst.len() == target_len` makes the later `resize`
    /// an O(1) no-op, avoiding an 8~33 MiB zeroing write-through every frame.
    pub fn acquire_reusable_len(&self, min_capacity: usize) -> PooledBuffer {
        let data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                if reused.capacity() < min_capacity {
                    reused.reserve(min_capacity - reused.capacity());
                }
                reused
            }
            Err(_) => {
                self.inner.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::with_capacity(min_capacity)
            }
        };
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// Explicitly returns an externally owned `Vec<u8>` to the buffer pool, for bridging
    /// `CapturedFrame`/`DecodedFrame` memory reuse.
    /// Keeps the initialized length (cleared on demand by `acquire_sized` /
    /// `acquire_with_capacity`), so `acquire_reusable_len` can reuse it without zeroing.
    pub fn recycle(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > self.inner.max_retained_bytes {
            return;
        }
        if self.inner.tx.try_send(buf).is_ok() {
            self.inner.recycles.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns a snapshot of the current pool allocation, reuse and idle counts.
    pub fn stats(&self) -> FramePoolStats {
        FramePoolStats {
            allocations: self.inner.allocations.load(Ordering::Relaxed),
            reuses: self.inner.reuses.load(Ordering::Relaxed),
            recycles: self.inner.recycles.load(Ordering::Relaxed),
            available: self.inner.rx.len(),
        }
    }
}

/// Pool-managed RAII byte buffer handle: returned to `FrameBufferPool` automatically on `Drop`,
/// avoiding frequent allocation and release on the hot path.
#[derive(Debug)]
pub struct PooledBuffer {
    data: Option<Vec<u8>>,
    pool: Arc<FrameBufferPoolInner>,
}

impl PooledBuffer {
    /// Returns the underlying byte slice.
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_deref().unwrap_or(&[])
    }

    /// Returns a reference to the underlying mutable `Vec<u8>`.
    pub fn as_vec_mut(&mut self) -> &mut Vec<u8> {
        self.data.get_or_insert_with(Vec::new)
    }

    /// Returns the currently allocated capacity, letting tests verify there is no repeated growth.
    pub fn capacity(&self) -> usize {
        self.data.as_ref().map_or(0, Vec::capacity)
    }

    /// Leaves pool management and hands over ownership of the underlying `Vec<u8>` (for delivery to
    /// port layer DTOs).
    pub fn into_vec(mut self) -> Vec<u8> {
        self.data.take().unwrap_or_default()
    }
}

impl Deref for PooledBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for PooledBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data.as_deref_mut().unwrap_or(&mut [])
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        if let Some(buf) = self.data.take()
            && buf.capacity() > 0
            && buf.capacity() <= self.pool.max_retained_bytes
            && self.pool.tx.try_send(buf).is_ok()
        {
            self.pool.recycles.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Cross-platform GPU surface backend identifier, reserving a stable contract for the M3
/// D3D11/CVPixelBuffer/DMA-BUF zero-copy pipelines.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum GpuSurfaceBackend {
    D3D11Texture2D,
    CvPixelBuffer,
    DmaBuf,
}

/// Cross-platform video frame surface abstraction: currently carries pooled CPU BGRA/NV12/I420
/// frames, keeping a branch for future GPU zero-copy handles.
#[derive(Debug)]
pub enum FrameSurface {
    Cpu {
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: PixelFormat,
        buffer: PooledBuffer,
    },
    GpuHandle {
        backend: GpuSurfaceBackend,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        shared_handle: u64,
    },
}

impl FrameSurface {
    /// Returns the surface pixel width.
    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu { width, .. } | Self::GpuHandle { width, .. } => *width,
        }
    }

    /// Returns the surface pixel height.
    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu { height, .. } | Self::GpuHandle { height, .. } => *height,
        }
    }

    /// Returns the surface pixel format.
    pub fn pixel_format(&self) -> PixelFormat {
        match self {
            Self::Cpu { pixel_format, .. } | Self::GpuHandle { pixel_format, .. } => *pixel_format,
        }
    }

    /// Returns whether the current surface is on the GPU VRAM zero-copy path.
    pub fn is_gpu_surface(&self) -> bool {
        matches!(self, Self::GpuHandle { .. })
    }
}

#[derive(Debug)]
struct LatestSlotState<T> {
    frame: Option<T>,
    closed: bool,
}

type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

/// Depth-1 latest-frame overwrite slot: writing a new frame evicts the not yet consumed old frame
/// directly, fully removing frame queue backlog latency.
/// Puts `frame` and `closed` under the same mutex, removing the `Condvar` lost-wakeup race on close
/// at the root;
/// it also supports registering a non-blocking event wakeup callback (`set_wakeup_callback`), so
/// the GPUI render layer renders the instant a decoded frame lands in the slot,
/// fully getting rid of the high refresh frame drops and latency jitter from 16ms timer polling.
pub struct AtomicLatestFrameSlot<T> {
    state: Mutex<LatestSlotState<T>>,
    ready: Condvar,
    wakeup: Mutex<Option<WakeupCallback>>,
    pushed: AtomicU64,
    dropped: AtomicU64,
}

impl<T: fmt::Debug> fmt::Debug for AtomicLatestFrameSlot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicLatestFrameSlot")
            .field("pushed", &self.pushed.load(Ordering::Relaxed))
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

/// Delivery and drop statistics of the latest-frame slot.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatestSlotStats {
    pub pushed: u64,
    pub dropped: u64,
    pub has_pending: bool,
    pub closed: bool,
}

impl<T> AtomicLatestFrameSlot<T> {
    /// Creates an empty depth=1 latest-frame slot.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LatestSlotState {
                frame: None,
                closed: false,
            }),
            ready: Condvar::new(),
            wakeup: Mutex::new(None),
            pushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Registers/replaces the event-driven wakeup callback: called after each `push()` writes a new
    /// frame or `close()` closes the slot, once the state lock is released,
    /// so the GPUI async render pump responds instantly with zero polling (the callback
    /// implementation must be non-blocking and very fast).
    pub fn set_wakeup_callback(&self, callback: Option<WakeupCallback>) {
        let mut guard = match self.wakeup.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = callback;
    }

    /// Fires the registered non-blocking external event wakeup callback.
    fn fire_wakeup(&self) {
        let cb = {
            let guard = match self.wakeup.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        };
        if let Some(callback) = cb {
            callback();
        }
    }

    /// Pushes the latest frame; if the slot is closed it returns `Some(frame)` directly without
    /// entering the slot;
    /// if the slot still holds an unconsumed old frame, it overwrites it directly and returns the
    /// evicted old frame (for the caller to reclaim memory).
    pub fn push(&self, frame: T) -> Option<T> {
        let mut guard = self.lock_state();
        if guard.closed {
            return Some(frame);
        }
        let replaced = guard.frame.replace(frame);
        self.pushed.fetch_add(1, Ordering::Relaxed);
        if replaced.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(guard);
        self.ready.notify_one();
        self.fire_wakeup();
        replaced
    }

    /// Takes the current latest frame without blocking; returns `None` when the slot is empty.
    pub fn take_latest(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// Blocks until a new frame arrives, the slot is closed or `timeout` passes; returns `None` on
    /// timeout or when closed with no leftover frame.
    pub fn wait_latest(&self, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock_state();
        loop {
            if let Some(frame) = guard.frame.take() {
                return Some(frame);
            }
            if guard.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = match self.ready.wait_timeout(guard, wait_for) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
            if wait_res.timed_out() {
                return guard.frame.take();
            }
        }
    }

    /// Clears the currently unconsumed frame and returns it, commonly used to flush old pictures on
    /// a display switch or reconnect.
    pub fn clear(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// Marks the slot closed while holding the lock, then wakes every waiting consumer, fully
    /// preventing lost condition variable wakeups.
    pub fn close(&self) {
        let mut guard = self.lock_state();
        guard.closed = true;
        drop(guard);
        self.ready.notify_all();
        self.fire_wakeup();
    }

    /// Returns whether the slot is closed.
    pub fn is_closed(&self) -> bool {
        self.lock_state().closed
    }

    /// Returns the delivery count, the count of evictions by newer frames and the current
    /// occupancy.
    pub fn stats(&self) -> LatestSlotStats {
        let guard = self.lock_state();
        LatestSlotStats {
            pushed: self.pushed.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            has_pending: guard.frame.is_some(),
            closed: guard.closed,
        }
    }

    /// Acquires the internal state mutex, recovering safely from poisoning to avoid a panic on the
    /// hot path.
    fn lock_state(&self) -> std::sync::MutexGuard<'_, LatestSlotState<T>> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl<T> Default for AtomicLatestFrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}
