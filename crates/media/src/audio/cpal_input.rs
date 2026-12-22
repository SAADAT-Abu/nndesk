//! Fixed-capacity recycling pool and ownership boundary for CPAL input PCM frames.
//!
//! All sample buffers are allocated when the stream is built; the real-time callback only borrows,
//! fills and returns them, dropping whole frames under backpressure without growing heap memory.
//!
//! @author kongweiguang

use std::{mem, sync::Arc};

use crossbeam_channel::{Receiver, Sender, bounded};

/// Cap of the bounded raw 10ms PCM capture block queue (6 frames x 10ms = 60ms).
pub(super) const MAX_QUEUED_RAW_PCM_CHUNKS: usize = 6;

/// Fixed recyclable PCM frame buffer pool. All Vecs are allocated when the stream is set up; the RT
/// callback only borrows/returns them and never grows heap memory.
pub(super) struct CaptureFramePool {
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl CaptureFramePool {
    /// Preallocates a fixed number of frame buffers; when the pool runs out or downstream
    /// backpressure hits, whole frames are dropped rather than allocating again in the callback.
    pub(super) fn new(frame_samples: usize) -> Arc<Self> {
        let (tx, rx) = bounded(MAX_QUEUED_RAW_PCM_CHUNKS + 1);
        for _ in 0..(MAX_QUEUED_RAW_PCM_CHUNKS + 1) {
            let _ = tx.try_send(Vec::with_capacity(frame_samples));
        }
        Arc::new(Self { tx, rx })
    }

    /// Non-blockingly borrows a preallocated buffer; returns `None` when the pool is exhausted, and
    /// the caller can only drop the frame, not allocate temporarily.
    pub(super) fn checkout(&self) -> Option<Vec<f32>> {
        self.rx.try_recv().ok()
    }
}

/// Fixed-length 10ms float PCM block delivered from the callback thread to the encoder side.
pub(crate) struct RawPcmCaptureChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
    pool: Option<Arc<CaptureFramePool>>,
}

impl RawPcmCaptureChunk {
    /// Keeps the original construction for non-pooled sources (such as native WASAPI).
    #[cfg(target_os = "windows")]
    pub(crate) fn new(samples: Vec<f32>, timestamp_us: u64) -> Self {
        Self {
            samples,
            timestamp_us,
            pool: None,
        }
    }

    /// Borrows a frame buffer from the fixed pool and returns it without allocation when the chunk
    /// is dropped, for reuse by the next RT callback.
    pub(super) fn with_pool(
        samples: Vec<f32>,
        timestamp_us: u64,
        pool: Arc<CaptureFramePool>,
    ) -> Self {
        Self {
            samples,
            timestamp_us,
            pool: Some(pool),
        }
    }
}

impl Drop for RawPcmCaptureChunk {
    /// Returns the sample buffer to the fixed pool; non-pooled WASAPI chunks keep the original Vec
    /// ownership semantics.
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut samples = mem::take(&mut self.samples);
            samples.clear();
            // The pool channel is bounded and preallocated at creation; when returning fails it
            // just goes through an ordinary Drop, without any allocation.
            let _ = pool.tx.try_send(samples);
        }
    }
}
