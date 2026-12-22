//! Receiver-side `8 MiB` sliding window virtual file reader and lock-free decoupled cancel token.
//!
//! Design constraints:
//! - `VirtualStreamCancelHandle` is fully separated from the read cursor state, so when Explorer
//!   `IStream::Drop`, an STA thread or session close calls
//!   `cancel()` it does not wait for a blocked read mutex, waking the local `.await` within 0ms and
//!   sending `FileTransferFrame::Cancel` to the peer;
//! - each `8 MiB` window completes its own BLAKE3 integrity check, continuing seamlessly across
//!   windows until `declared_size`;
//! - supports offset-aware repositioning with `seek_to` / `read_chunk_at` (a second paste of the
//!   same `offer_id` rereads from `0`, or the consumer reads across offsets),
//!   and both repositioning and reader `Drop` send `Cancel` for unfinished window substreams and
//!   close them, never letting the remote keep pushing bandwidth for nothing.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use nndesk_domain::TransferId;
use nndesk_protocol::{BulkChannelKind, BulkFrame, FileTransferFrame};
use tokio::sync::watch;

use crate::{
    error::AppError,
    ports::transport::{BulkStream, PeerTransport},
    tools::virtual_clip_tree::VIRTUAL_STREAM_WINDOW_BYTES,
};

/// Async factory closure type that opens a new Plane 3 `FileTransfer` bulk substream.
pub type VirtualStreamOpener = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn BulkStream>, AppError>> + Send>>
        + Send
        + Sync,
>;

type CancelTarget = (TransferId, Arc<dyn BulkStream>);

const CANCEL_IO_TIMEOUT: Duration = Duration::from_secs(2);

struct CancelSlot {
    target: Option<CancelTarget>,
    runtime: Option<tokio::runtime::Handle>,
}

/// Non-blocking cancel token fully decoupled from the read lock: can be fired within 0ms from
/// synchronous callbacks or session exit paths.
#[derive(Clone)]
pub struct VirtualStreamCancelHandle {
    cancel_tx: watch::Sender<bool>,
    slot: Arc<StdMutex<CancelSlot>>,
}

impl VirtualStreamCancelHandle {
    /// Reads the same cancel state as async waiters, so the atomic flag and wakeup channel never
    /// diverge.
    pub fn is_cancelled(&self) -> bool {
        *self.cancel_tx.borrow()
    }

    /// Takes the unique network cleanup right before waking readers, so neither synchronous
    /// cancellation nor the local read return is affected by transport backpressure.
    pub fn cancel(&self) {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        slot.dispatch();
        if !self.is_cancelled() {
            self.cancel_tx.send_replace(true);
        }
    }

    /// Only a complete request may be followed by a Cancel; if a synchronous cancel arrives first,
    /// the registrant is responsible for wrapping up.
    fn register(&self, target: CancelTarget) {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if slot.runtime.is_none() {
            slot.runtime = tokio::runtime::Handle::try_current().ok();
        }
        slot.target = Some(target);
        if self.is_cancelled() {
            slot.dispatch();
        }
    }

    /// Cancellation, repositioning and the protocol final frame share one slot; once taken, the
    /// other paths must not write a final frame.
    fn take_target(&self) -> Option<CancelTarget> {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .take()
    }

    /// When the handshake future is dropped externally, both the next window open and destruction
    /// can reclaim old streams whose request was already sent.
    fn abandon_window(&self) {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dispatch();
    }
}

impl CancelSlot {
    /// Keeps the read task's runtime at registration, supporting cleanup initiated from synchronous
    /// threads such as Explorer.
    fn dispatch(&mut self) {
        if let Some(runtime) = self.runtime.as_ref()
            && let Some((transfer_id, stream)) = self.target.take()
        {
            runtime.spawn(async move {
                send_best_effort_cancel(&stream, transfer_id).await;
            });
        }
    }
}

struct ActiveRangeWindow {
    stream: Arc<dyn BulkStream>,
    transfer_id: TransferId,
    window_end: u64,
    received_offset: u64,
    hasher: blake3::Hasher,
    pending: Vec<u8>,
    pending_pos: usize,
    window_done: bool,
}

/// Receiver-side `8 MiB` sliding window virtual file reader: issues `StreamRangeRequest`s segment
/// by segment on demand, verifying BLAKE3 per window.
pub struct WindowedVirtualStreamReader {
    opener: VirtualStreamOpener,
    remote_path: String,
    declared_size: u64,
    window_bytes: u64,
    current_offset: u64,
    window: Option<ActiveRangeWindow>,
    cancel_handle: VirtualStreamCancelHandle,
}

impl WindowedVirtualStreamReader {
    /// The reader and the synchronous cancel handle share the window cleanup right; the optional
    /// runtime is filled in when the first window opens.
    pub fn new(
        opener: VirtualStreamOpener,
        remote_path: String,
        declared_size: u64,
        window_bytes: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let (cancel_tx, _) = watch::channel(false);
        let cancel_handle = VirtualStreamCancelHandle {
            cancel_tx,
            slot: Arc::new(StdMutex::new(CancelSlot {
                target: None,
                runtime,
            })),
        };
        let reader = Self {
            opener,
            remote_path,
            declared_size,
            window_bytes: window_bytes.clamp(1024, VIRTUAL_STREAM_WINDOW_BYTES),
            current_offset: 0,
            window: None,
            cancel_handle: cancel_handle.clone(),
        };
        (reader, cancel_handle)
    }

    /// Convenience constructor for `PeerTransport`.
    pub fn for_transport(
        transport: Arc<dyn PeerTransport>,
        remote_path: String,
        declared_size: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let opener: VirtualStreamOpener = Arc::new(move || {
            let peer = Arc::clone(&transport);
            Box::pin(async move {
                let boxed = peer.open_bulk_stream(BulkChannelKind::FileTransfer).await?;
                Ok(Arc::from(boxed))
            })
        });
        Self::new(
            opener,
            remote_path,
            declared_size,
            VIRTUAL_STREAM_WINDOW_BYTES,
            runtime,
        )
    }

    /// Returns the byte offset already delivered to the consumer.
    pub fn position(&self) -> u64 {
        self.current_offset
    }

    /// Repositions the read cursor to `offset` (equal to `declared_size` is allowed and means EOF).
    ///
    /// Design: a second `Ctrl+V` of the same `offer_id` rereads from `0`, and consumers may read
    /// across offsets; when the offset changes, any unfinished
    /// active window is wrapped up independently in the background, so reads at the new position
    /// need not wait for the old substream's backpressure to clear; the current window is kept when
    /// the offset is unchanged.
    pub async fn seek_to(&mut self, offset: u64) -> Result<(), AppError> {
        if self.cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled(
                "The virtual file stream was cancelled".to_owned(),
            ));
        }
        if offset > self.declared_size {
            return Err(AppError::InvalidState(format!(
                "Virtual file seek out of range (requested {offset}, file length {})",
                self.declared_size
            )));
        }
        if offset == self.current_offset {
            return Ok(());
        }
        self.window = None;
        self.cancel_handle.abandon_window();
        self.current_offset = offset;
        Ok(())
    }

    /// Offset-aware read: lets the composition root bridge
    /// `VirtualFileChunkSource::read_chunk(file_index, offset, max_len)` directly;
    /// when `offset` differs from the current cursor, it calls `seek_to` automatically to cancel
    /// the old window and opens one at the new offset.
    pub async fn read_chunk_at(
        &mut self,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, AppError> {
        self.seek_to(offset).await?;
        self.read_chunk(max_len).await
    }

    /// Waits for cancellation around the whole read, covering request writing, handshake and chunk
    /// reads, while never appending a Cancel after a half-written request.
    pub async fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, AppError> {
        let mut cancelled = self.cancel_handle.cancel_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_watch_true(&mut cancelled) => {
                self.window = None;
                if let Some((transfer_id, stream)) = self.cancel_handle.take_target() {
                    send_best_effort_cancel(&stream, transfer_id).await;
                }
                Err(AppError::Cancelled("The virtual file stream was cancelled".to_owned()))
            }
            result = self.read_window_chunk(max_len) => result,
        }
    }

    /// Advances the cursor only when this read successfully delivered data, so a failed integrity
    /// check or confirmation can retry from the original offset.
    async fn read_window_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, AppError> {
        if max_len == 0 || self.current_offset >= self.declared_size {
            return Ok(Vec::new());
        }

        loop {
            if self.window.is_none() {
                if self.current_offset >= self.declared_size {
                    return Ok(Vec::new());
                }
                self.cancel_handle.abandon_window();
                match self.open_next_window().await {
                    Ok(window) => self.window = Some(window),
                    Err(error) => {
                        self.clear_active_window();
                        return Err(error);
                    }
                }
            }

            let win = self.window.as_mut().expect("active window");
            if win.pending_pos >= win.pending.len()
                && !win.window_done
                && let Err(err) = Self::pull_window_frame(win, &self.cancel_handle).await
            {
                self.clear_active_window();
                return Err(err);
            }

            let win = self.window.as_mut().expect("active window");
            let avail = win.pending.len().saturating_sub(win.pending_pos);
            if avail > 0 {
                let take = avail.min(max_len);
                let out = win.pending[win.pending_pos..win.pending_pos + take].to_vec();
                win.pending_pos += take;
                let next_offset = self.current_offset + take as u64;

                if next_offset == win.window_end
                    && !win.window_done
                    && let Err(err) = Self::pull_window_frame(win, &self.cancel_handle).await
                {
                    self.clear_active_window();
                    return Err(err);
                }
                if self
                    .window
                    .as_ref()
                    .is_some_and(|w| w.window_done && w.pending_pos >= w.pending.len())
                {
                    self.clear_active_window();
                }
                self.current_offset = next_offset;
                return Ok(out);
            }

            self.clear_active_window();
            if self.current_offset >= self.declared_size {
                return Ok(Vec::new());
            }
        }
    }

    /// Releases both stream references after the window ends; a substream already taken over by the
    /// cancel handle is not wrapped up twice.
    fn clear_active_window(&mut self) {
        self.cancel_handle.take_target();
        self.window = None;
    }

    /// The cancel target is registered only after the request is fully written, so a cancel frame
    /// can never precede the request or be inserted into a half frame.
    async fn open_next_window(&mut self) -> Result<ActiveRangeWindow, AppError> {
        let req_bytes = (self.declared_size - self.current_offset).min(self.window_bytes);
        let stream = (self.opener)().await?;
        let transfer_id = TransferId::new();

        stream
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path: self.remote_path.clone(),
                    offset: self.current_offset,
                    max_bytes: req_bytes,
                },
            ))
            .await?;

        self.cancel_handle
            .register((transfer_id, Arc::clone(&stream)));
        let frame = stream.recv_frame().await?;

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: id,
                total_bytes,
                ..
            })) if id == transfer_id => {
                if total_bytes != self.declared_size {
                    if let Some((id, target)) = self.cancel_handle.take_target() {
                        send_best_effort_cancel(&target, id).await;
                    }
                    return Err(AppError::Transport(format!(
                        "The remote virtual file length changed (expected {}, current {})",
                        self.declared_size, total_bytes
                    )));
                }
                Ok(ActiveRangeWindow {
                    stream,
                    transfer_id,
                    window_end: self.current_offset + req_bytes,
                    received_offset: self.current_offset,
                    hasher: blake3::Hasher::new(),
                    pending: Vec::new(),
                    pending_pos: 0,
                    window_done: false,
                })
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::PermissionDenied(reason))
            }
            other => Err(AppError::Transport(format!(
                "The window handshake expected an Offer, got {other:?}"
            ))),
        }
    }

    /// Validates the offset and BLAKE3; takes the cleanup right before writing the final frame, so
    /// it cannot interleave with a concurrent cancel.
    async fn pull_window_frame(
        win: &mut ActiveRangeWindow,
        cancel_handle: &VirtualStreamCancelHandle,
    ) -> Result<(), AppError> {
        win.pending.clear();
        win.pending_pos = 0;
        let frame = win.stream.recv_frame().await?;
        if cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled(
                "Virtual file stream cancelled".to_owned(),
            ));
        }

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) if transfer_id == win.transfer_id => {
                let end = offset.checked_add(data.len() as u64);
                if offset != win.received_offset || end.is_none_or(|e| e > win.window_end) {
                    if let Some((id, target)) = cancel_handle.take_target() {
                        send_best_effort_cancel(&target, id).await;
                    }
                    return Err(AppError::Transport(
                        "Received an out-of-range or out-of-order window data chunk".to_owned(),
                    ));
                }
                win.hasher.update(&data);
                win.received_offset = end.expect("checked");
                win.pending = data;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) if transfer_id == win.transfer_id => {
                if cancel_handle.take_target().is_none() {
                    return Err(AppError::Cancelled(
                        "The virtual file stream was cancelled".to_owned(),
                    ));
                }
                if win.received_offset != win.window_end
                    || *win.hasher.finalize().as_bytes() != blake3_hash
                {
                    let _ = win
                        .stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: "The window length or BLAKE3 integrity check failed".to_owned(),
                        }))
                        .await;
                    let _ = win.stream.close().await;
                    return Err(AppError::Transport(
                        "The window length or BLAKE3 integrity check did not match".to_owned(),
                    ));
                }
                win.stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                        transfer_id,
                        next_offset: win.window_end,
                    }))
                    .await?;
                win.stream.close().await?;
                win.window_done = true;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(
                FileTransferFrame::Cancel { reason, .. } | FileTransferFrame::Reject { reason, .. },
            )) => Err(AppError::Cancelled(reason)),
            other => Err(AppError::Transport(format!(
                "The window pull received an unexpected frame: {other:?}"
            ))),
        }
    }
}

impl Drop for WindowedVirtualStreamReader {
    /// When the reader is released early (Explorer releasing `IStream`, a second paste of the same
    /// `offer_id` replacing the old reader, etc.),
    /// if an active window is still unfinished, `Cancel` is sent and the substream closed on the
    /// background runtime, so the remote stops pushing and occupying bandwidth and file handles.
    fn drop(&mut self) {
        self.cancel_handle.abandon_window();
    }
}

/// Asynchronously waits for `watch::Receiver<bool>` to enter the `true` cancelled state; pends if
/// the channel closes without cancellation, avoiding false wakeups.
pub(crate) async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// When the peer stops reading packets the cancel frame may never become writable; the write budget
/// is limited, and closing the half is attempted independently to release the peer's handle.
async fn send_best_effort_cancel(stream: &Arc<dyn BulkStream>, transfer_id: TransferId) {
    let cancel = BulkFrame::FileTransfer(FileTransferFrame::Cancel {
        transfer_id,
        reason: "The consumer cancelled the virtual file window pull".to_owned(),
    });
    let _ = tokio::time::timeout(CANCEL_IO_TIMEOUT, stream.send_frame(&cancel)).await;
    let _ = tokio::time::timeout(CANCEL_IO_TIMEOUT, stream.close()).await;
}
