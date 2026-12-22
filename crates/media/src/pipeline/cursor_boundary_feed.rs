//! Synchronous lossless FIFO of cursor representation boundaries: published before encoded frames
//! are queued, so the video bridge can drain it synchronously after receiving.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

use nndesk_domain::CursorCaptureMode;
use tokio::sync::Notify;

/// The cursor representation migration boundary for a single encoded frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorCaptureBoundary {
    /// Monotonic epoch of the config the platform applied, also the fenced identifier of stale
    /// encode products.
    pub revision: u64,
    /// The mode the backend confirmed and actually applied, which may differ from the control plane
    /// request.
    pub capture_mode: CursorCaptureMode,
    /// Sequence number (starting at 1) of the first real runner encoded frame allowed to present
    /// that mode.
    pub first_runner_frame_seq: u64,
}

const BOUNDARY_QUEUE_CAP: usize = 128;

#[derive(Debug)]
struct CursorBoundaryQueue {
    fifo: VecDeque<CursorCaptureBoundary>,
    latest: CursorCaptureBoundary,
    publication_seq: u64,
}

fn lock_queue(queue: &Arc<Mutex<CursorBoundaryQueue>>) -> MutexGuard<'_, CursorBoundaryQueue> {
    queue.lock().unwrap_or_else(|p| p.into_inner())
}

/// Synchronous lossless boundary reader; clones share the same FIFO, and intermediate migrations
/// are not folded the way a watch would.
#[derive(Clone)]
pub struct CursorBoundaryFeed {
    queue: Arc<Mutex<CursorBoundaryQueue>>,
    notify: Arc<Notify>,
}

/// Boundary writer; `send_boundary` completes the FIFO push and wakeup synchronously on the
/// caller's thread.
#[derive(Clone)]
pub struct CursorBoundaryFeedSender {
    queue: Arc<Mutex<CursorBoundaryQueue>>,
    notify: Arc<Notify>,
}

impl CursorBoundaryFeed {
    /// Creates a pair of shared queue endpoints; `initial` only serves as latest and occupies no
    /// migration FIFO slot.
    pub fn new_pair(initial: CursorCaptureBoundary) -> (CursorBoundaryFeedSender, Self) {
        let queue = Arc::new(Mutex::new(CursorBoundaryQueue {
            fifo: VecDeque::new(),
            latest: initial,
            publication_seq: 0,
        }));
        let notify = Arc::new(Notify::new());
        (
            CursorBoundaryFeedSender {
                queue: Arc::clone(&queue),
                notify: Arc::clone(&notify),
            },
            Self { queue, notify },
        )
    }

    /// Synchronously pops every boundary with `first_runner_frame_seq <= runner_frame_seq`,
    /// strictly keeping publish order.
    pub fn drain_up_to(&self, runner_frame_seq: u64) -> Vec<CursorCaptureBoundary> {
        let mut queue = lock_queue(&self.queue);
        let mut drained = Vec::new();
        let mut remaining = VecDeque::with_capacity(queue.fifo.len());
        for boundary in queue.fifo.drain(..) {
            if boundary.first_runner_frame_seq <= runner_frame_seq {
                drained.push(boundary);
            } else {
                remaining.push_back(boundary);
            }
        }
        queue.fifo = remaining;
        drained
    }

    /// Non-destructively reads every boundary whose sequence does not exceed the given frame,
    /// keeping the same FIFO order as `drain_up_to`.
    pub fn peek_up_to(&self, runner_frame_seq: u64) -> Vec<CursorCaptureBoundary> {
        lock_queue(&self.queue)
            .fifo
            .iter()
            .filter(|boundary| boundary.first_runner_frame_seq <= runner_frame_seq)
            .copied()
            .collect()
    }

    /// Restores boundaries left unforwarded after a transport cancel to the queue front in original
    /// order; restored items are kept first, truncating from the tail when over the limit.
    /// This is not a new boundary publish, so `latest()` is not modified, but waiters are woken to
    /// recheck the queue.
    pub fn requeue_front(&self, boundaries: Vec<CursorCaptureBoundary>) {
        if boundaries.is_empty() {
            return;
        }
        {
            let mut queue = lock_queue(&self.queue);
            for boundary in boundaries.into_iter().rev() {
                queue.fifo.push_front(boundary);
            }
            queue.fifo.truncate(BOUNDARY_QUEUE_CAP);
            queue.publication_seq = queue.publication_seq.saturating_add(1);
        }
        self.notify.notify_waiters();
    }

    /// Returns the most recently synchronously published boundary; migrations applied by the
    /// platform but not yet encoded do not modify it early.
    pub fn latest(&self) -> CursorCaptureBoundary {
        lock_queue(&self.queue).latest
    }

    /// Waits for the next publish wakeup; wakeups may coalesce, so after returning `drain_up_to`
    /// must be used to get the lossless sequence.
    pub async fn notified(&self) {
        let observed_seq = lock_queue(&self.queue).publication_seq;
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Registers the waiter before rechecking the sequence, so notify_waiters leaves no stale
        // permit and concurrent publishes are not lost.
        notified.as_mut().enable();
        if lock_queue(&self.queue).publication_seq != observed_seq {
            return;
        }
        notified.await;
    }
}

impl CursorBoundaryFeedSender {
    /// Appends a boundary synchronously; only when a pathological backlog exceeds 128 entries is
    /// the oldest dropped, and the latest state is always kept.
    pub fn send_boundary(&self, boundary: CursorCaptureBoundary) {
        {
            let mut queue = lock_queue(&self.queue);
            if queue.fifo.len() >= BOUNDARY_QUEUE_CAP {
                queue.fifo.pop_front();
            }
            queue.fifo.push_back(boundary);
            queue.latest = boundary;
            queue.publication_seq = queue.publication_seq.saturating_add(1);
        }
        self.notify.notify_waiters();
    }

    /// Resets to the backend's real initial mode before the startup handshake, without creating a
    /// runtime migration.
    pub(crate) fn reset_latest(&self, initial: CursorCaptureBoundary) {
        let mut queue = lock_queue(&self.queue);
        queue.fifo.clear();
        queue.latest = initial;
        queue.publication_seq = 0;
    }

    /// Clones the shared reader, for `HostMediaRunner` to hand to Worker 3 after construction.
    pub(crate) fn feed(&self) -> CursorBoundaryFeed {
        CursorBoundaryFeed {
            queue: Arc::clone(&self.queue),
            notify: Arc::clone(&self.notify),
        }
    }
}
