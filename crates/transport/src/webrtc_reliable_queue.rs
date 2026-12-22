//! `webrtc-host` lossless async backpressure send queue for ordered reliable DataChannels
//! (`nndesk-ctrl` / `nndesk-bulk`) based on `ChannelBufferedAmountLow`,
//! and a lossless inbound event buffer.
//!
//! Design and key invariants:
//! - **Reliable fragments must never be dropped silently**: when the `str0m` 4 MiB SCTP send window
//!   is full (`ch.write() -> Ok(false)`),
//!   unwritten fragments must stay in place at the queue head and continue in strict FIFO order
//!   once `Event::ChannelBufferedAmountLow` or an inbound SCTP SACK frees space;
//! - **End-to-end async backpressure flow control**: when a single channel's
//!   `buffered_amount > WEBRTC_RELIABLE_HIGH_WATER_BYTES (1 MiB)` or fragments are still pending,
//!   the `oneshot` completion token of `send_bulk_frame().await` / `send_control().await` pends
//!   until the watermark drops below the low threshold and wakes it,
//!   so even transferring tens of GiB of large files keeps memory strictly around ~1 MiB;
//! - **Zero `try_send` drops of inbound reliable events**: `Control` / `Bulk` / `FallbackToRelay`
//!   and Plane 0 signalling automatically enter an ordered pending queue
//!   when the downstream `mpsc::Sender` is momentarily full, draining losslessly when the event
//!   loop's `reserve()` is ready.
//!
//! @author kongweiguang

use std::{collections::VecDeque, time::Duration};

use nndesk_application::AppError;
use str0m::{Rtc, channel::ChannelId};
use tokio::sync::{mpsc, oneshot};

/// High watermark (1 MiB) at which reliable DataChannels (`nndesk-ctrl` / `nndesk-bulk`) trigger
/// async backpressure pending.
pub const WEBRTC_RELIABLE_HIGH_WATER_BYTES: usize = 1024 * 1024;
/// Wakeup low watermark (256 KiB) configured on
/// `str0m::Channel::set_buffered_amount_low_threshold`.
pub const WEBRTC_RELIABLE_LOW_WATER_BYTES: usize = 256 * 1024;
/// Hard cap (16 MiB) on bytes not yet flushed into SCTP that the non-blocking `try_send_*` path may
/// stage in the application layer (so callers without `.await` cannot pile up memory without
/// bound).
pub const WEBRTC_RELIABLE_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Safety cap on the inbound reliable event queue (so an extreme deadlocked consumer cannot cause
/// unbounded memory growth).
const MAX_PENDING_RELIABLE_INBOUND_ITEMS: usize = 8192;

pub(crate) type ReliableWriteAck = oneshot::Sender<Result<(), AppError>>;

struct QueuedReliableMessage {
    chunks: VecDeque<Vec<u8>>,
    remaining_bytes: usize,
    ack: Option<ReliableWriteAck>,
}

/// Lossless fragment flush and `ChannelBufferedAmountLow` backpressure wakeup queue of a single
/// ordered reliable DataChannel.
#[derive(Default)]
pub(crate) struct ReliableChannelTxQueue {
    entries: VecDeque<QueuedReliableMessage>,
    queued_bytes: usize,
    high_water_tripped: bool,
    low_water_waiters: VecDeque<ReliableWriteAck>,
}

impl ReliableChannelTxQueue {
    /// Attaches `buffered_amount_low_threshold` when `Event::ChannelOpen` arrives and immediately
    /// flushes fragments that may already have been enqueued.
    pub(crate) fn on_channel_open(&mut self, rtc: &mut Rtc, cid: ChannelId) {
        if let Some(mut ch) = rtc.channel(cid) {
            ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);
        }
        self.flush(rtc, Some(cid));
    }

    /// When `Event::ChannelBufferedAmountLow` fires, continues flushing pending fragments and wakes
    /// backpressure waiters.
    pub(crate) fn on_buffered_amount_low(&mut self, rtc: &mut Rtc, cid: Option<ChannelId>) {
        self.flush(rtc, cid);
    }

    /// Returns whether there are still pending fragments not yet written into the `str0m` SCTP
    /// buffer, or backpressure callers waiting to be woken.
    pub(crate) fn has_pending(&self) -> bool {
        !self.entries.is_empty() || !self.low_water_waiters.is_empty()
    }

    /// Queues a reliable message's fragment sequence already split into `<= 15KiB` pieces and tries
    /// to flush it into `str0m` SCTP immediately.
    pub(crate) fn enqueue(
        &mut self,
        chunks: Vec<Vec<u8>>,
        ack: Option<ReliableWriteAck>,
        rtc: &mut Rtc,
        cid: Option<ChannelId>,
    ) {
        let Some(active_cid) = cid else {
            if let Some(tx) = ack {
                let _ = tx.send(Err(AppError::Transport(
                    "The WebRTC reliable DataChannel is not ready yet or is closed".to_owned(),
                )));
            }
            return;
        };

        let msg_bytes: usize = chunks.iter().map(Vec::len).sum();
        if self.queued_bytes.saturating_add(msg_bytes) > WEBRTC_RELIABLE_QUEUE_MAX_BYTES {
            if let Some(tx) = ack {
                let _ = tx.send(Err(AppError::Transport(
                    "The WebRTC reliable DataChannel send queue exceeds the 16MiB safety limit"
                        .to_owned(),
                )));
            }
            return;
        }

        self.queued_bytes = self.queued_bytes.saturating_add(msg_bytes);
        self.entries.push_back(QueuedReliableMessage {
            chunks: VecDeque::from(chunks),
            remaining_bytes: msg_bytes,
            ack,
        });
        self.flush(rtc, Some(active_cid));
    }

    /// Writes as many head fragments as possible into `str0m` SCTP in order; as soon as SCTP is out
    /// of space (`Ok(false)`) it stops in place without dropping fragments,
    /// and wakes async senders whose fragments have been fully queued while the SCTP buffer
    /// watermark is in the safe range.
    pub(crate) fn flush(&mut self, rtc: &mut Rtc, cid: Option<ChannelId>) {
        let Some(active_cid) = cid else {
            return;
        };
        let Some(mut ch) = rtc.channel(active_cid) else {
            self.fail_all("The WebRTC reliable DataChannel disconnected");
            return;
        };
        ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);

        while let Some(front) = self.entries.front_mut() {
            while let Some(chunk) = front.chunks.front() {
                match ch.write(true, chunk) {
                    Ok(true) => {
                        let written_len = chunk.len();
                        front.chunks.pop_front();
                        front.remaining_bytes = front.remaining_bytes.saturating_sub(written_len);
                        self.queued_bytes = self.queued_bytes.saturating_sub(written_len);
                    }
                    Ok(false) => {
                        ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);
                        return;
                    }
                    Err(err) => {
                        self.fail_all(&format!(
                            "Failed to write the WebRTC reliable DataChannel: {err}"
                        ));
                        return;
                    }
                }
            }

            let completed = self.entries.pop_front().expect("front exists");
            if let Some(ack_tx) = completed.ack {
                self.low_water_waiters.push_back(ack_tx);
            }
        }

        let buffered = ch.buffered_amount();
        if buffered > WEBRTC_RELIABLE_HIGH_WATER_BYTES {
            self.high_water_tripped = true;
        } else if buffered <= WEBRTC_RELIABLE_LOW_WATER_BYTES {
            self.high_water_tripped = false;
        }

        if self.entries.is_empty() && !self.high_water_tripped {
            while let Some(waiter) = self.low_water_waiters.pop_front() {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    /// When the channel closes, ICE disconnects and falls back, or the bridge closes, every pending
    /// async sender is woken with an explicit transport error, so tasks never hang forever.
    pub(crate) fn fail_all(&mut self, reason: &str) {
        self.queued_bytes = 0;
        self.high_water_tripped = false;
        while let Some(entry) = self.entries.pop_front() {
            if let Some(tx) = entry.ack {
                let _ = tx.send(Err(AppError::Transport(reason.to_owned())));
            }
        }
        while let Some(waiter) = self.low_water_waiters.pop_front() {
            let _ = waiter.send(Err(AppError::Transport(reason.to_owned())));
        }
    }
}

/// Order-preserving lossless buffer in front of a downstream `mpsc::Sender<T>`: `try_send` directly
/// on the fast path with no backlog, staging when full and draining asynchronously in `select!`.
pub(crate) struct LosslessMpscOutbox<T> {
    tx: mpsc::Sender<T>,
    pending: VecDeque<T>,
}

impl<T> LosslessMpscOutbox<T> {
    pub(crate) fn new(tx: mpsc::Sender<T>) -> Self {
        Self {
            tx,
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Enqueues a reliable message or control signalling in order, never dropping it silently
    /// because `mpsc` is momentarily full.
    pub(crate) fn push_lossless(&mut self, item: T) -> bool {
        if self.pending.is_empty() {
            match self.tx.try_send(item) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    self.pending.push_back(returned);
                    return true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
        if self.pending.len() >= MAX_PENDING_RELIABLE_INBOUND_ITEMS {
            return false;
        }
        self.pending.push_back(item);
        true
    }

    /// Lets unreliable real-time media (video/audio datagrams) do non-blocking best-effort delivery
    /// without disturbing the reliable queue.
    pub(crate) fn try_send_best_effort(&self, item: T) -> bool {
        self.tx.try_send(item).is_ok()
    }

    /// Clears every pending item when the downstream receiver has closed, so `select!` does not
    /// keep hitting `Err` in a busy loop.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// Reserves an independently owned downstream channel slot (`'static` lifetime, designed so
    /// `tokio::select!` has no borrow conflicts).
    pub(crate) async fn reserve_owned(
        &self,
    ) -> Result<mpsc::OwnedPermit<T>, mpsc::error::SendError<()>> {
        self.tx.clone().reserve_owned().await
    }

    /// Pops and delivers the head pending item with an acquired `OwnedPermit`, non-blockingly
    /// draining further writable items along the way.
    pub(crate) fn commit_permit(&mut self, permit: mpsc::OwnedPermit<T>) {
        if let Some(first) = self.pending.pop_front() {
            permit.send(first);
        }
        while let Some(front) = self.pending.pop_front() {
            match self.tx.try_send(front) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    self.pending.push_front(returned);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.pending.clear();
                    break;
                }
            }
        }
    }

    /// Drains leftover reliable events within a bounded budget before the event loop exits (making
    /// sure `FallbackRelay` / the final `Complete` reach the upper layer).
    pub(crate) async fn drain_bounded(&mut self, budget: Duration) {
        if self.pending.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(budget, async {
            while let Some(item) = self.pending.pop_front() {
                if self.tx.send(item).await.is_err() {
                    self.pending.clear();
                    break;
                }
            }
        })
        .await;
    }
}
