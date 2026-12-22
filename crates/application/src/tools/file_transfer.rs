//! File transfer use case service: resumable chunked transfer over the Plane 3 low-priority stream,
//! marked complete only after the receiver confirms a measured BLAKE3 receipt.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::Utc;
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, TransferDirection, TransferId, TransferState, TransferTask,
    TransferTaskSpec,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, bulk::compute_blake3};
use tokio::sync::watch;

use crate::{
    error::AppError,
    ports::transport::BulkStream,
    tools::{
        virtual_clip_stream::{StreamRangeServeParams, serve_virtual_stream_range},
        virtual_clip_tree::VirtualClipboardShelf,
    },
};

/// Parameter set for an interruptible chunked file upload, avoiding ambiguity from a long parameter
/// list.
pub struct SendBytesOptions {
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub chunk_size: Option<u32>,
    pub cancel_flag: Arc<AtomicBool>,
}

/// File transfer orchestration service: manages the task list, chunked sending, receive reassembly
/// and the two-way BLAKE3 integrity check loop.
#[derive(Default)]
pub struct FileTransferService {
    tasks: Mutex<BTreeMap<TransferId, TransferTask>>,
}

impl FileTransferService {
    /// Creates an empty file transfer orchestration service.
    pub fn new() -> Self {
        Self::default()
    }

    /// Lists snapshots of every file transfer task, for the file transfer drawer on the right of
    /// the main console.
    pub fn list_tasks(&self) -> Vec<TransferTask> {
        let guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.values().cloned().collect()
    }

    /// Queries the status of a single transfer task.
    pub fn get_task(&self, id: TransferId) -> Option<TransferTask> {
        let guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.get(&id).cloned()
    }

    /// After authorization is checked against the local `VirtualClipboardShelf`, answers the peer's
    /// `StreamRangeRequest` with an `8 MiB` sliding window
    /// (with built-in `tokio::select!` concurrently watching for peer `Cancel` / stream reset,
    /// closing the local file handle within 0ms on cancellation).
    pub async fn serve_shelf_stream_range_request(
        &self,
        shelf: &VirtualClipboardShelf,
        stream: &dyn BulkStream,
        transfer_id: TransferId,
        remote_path: String,
        range: (u64, u64),
        local_cancel: Option<watch::Receiver<bool>>,
    ) -> Result<u64, AppError> {
        let authorized_path = match shelf.authorize_stream_source(&remote_path) {
            Ok(path) => path,
            Err(err) => {
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                        transfer_id,
                        reason: err.to_string(),
                    }))
                    .await;
                let _ = stream.close().await;
                return Err(err);
            }
        };
        self.serve_authorized_stream_range(
            stream,
            StreamRangeServeParams {
                transfer_id,
                authorized_local_path: &authorized_path,
                remote_path_label: remote_path,
                offset: range.0,
                max_bytes: range.1,
            },
            local_cancel,
        )
        .await
    }

    /// Answers an `8 MiB` window `StreamRangeRequest` for a local file that already passed the
    /// upper-layer security guard authorization.
    pub async fn serve_authorized_stream_range(
        &self,
        stream: &dyn BulkStream,
        params: StreamRangeServeParams<'_>,
        local_cancel: Option<watch::Receiver<bool>>,
    ) -> Result<u64, AppError> {
        serve_virtual_stream_range(stream, params, local_cancel).await
    }

    /// Sends the payload in chunks through `BulkStream` and waits for the peer's final `Ack` after
    /// its BLAKE3 check; any failure ends in the `Failed` terminal state.
    pub async fn send_bytes(
        &self,
        stream: &dyn BulkStream,
        file_name: String,
        local_path: String,
        remote_path: String,
        data: &[u8],
        chunk_size: Option<u32>,
    ) -> Result<TransferTask, AppError> {
        self.send_bytes_with_cancel(
            stream,
            SendBytesOptions {
                file_name,
                local_path,
                remote_path,
                chunk_size,
                cancel_flag: Arc::new(AtomicBool::new(false)),
            },
            data,
            None,
        )
        .await
    }

    /// Interruptible chunked sending with a cooperative cancel token and pre-registered callback:
    /// `cancel_flag` is checked before each chunk,
    /// and when cancelled by the user a `FileTransferFrame::Cancel` is sent to the peer and the
    /// task state becomes `Cancelled`.
    pub async fn send_bytes_with_cancel(
        &self,
        stream: &dyn BulkStream,
        options: SendBytesOptions,
        data: &[u8],
        on_started: Option<Box<dyn FnOnce(TransferId) + Send>>,
    ) -> Result<TransferTask, AppError> {
        let chunk_size = options.chunk_size.unwrap_or(DEFAULT_TRANSFER_CHUNK_SIZE);
        let blake3_hash = compute_blake3(data);
        let now = Utc::now();
        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Upload,
                file_name: options.file_name,
                local_path: options.local_path,
                remote_path: options.remote_path,
                total_bytes: data.len() as u64,
                chunk_size,
                expected_blake3: Some(blake3_hash),
            },
            now,
        )?;
        self.store_task(task.clone());
        if let Some(cb) = on_started {
            cb(task.id);
        }

        let result = self
            .run_send_loop(stream, &mut task, data, &options.cancel_flag)
            .await;

        if let Err(err) = result {
            if matches!(err, AppError::Cancelled(_)) {
                let _ = task.transition_to(TransferState::Cancelled, Utc::now());
                self.store_task(task.clone());
            } else {
                self.fail_and_persist(&mut task, err.to_string());
            }
            return Err(err);
        }
        Ok(task)
    }

    /// Externally marks the given non-terminal task as cancelled, so the drawer and task table show
    /// the cancelled state immediately.
    pub fn mark_cancelled(&self, id: TransferId) -> Result<TransferTask, AppError> {
        let mut guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        let task = guard
            .get_mut(&id)
            .ok_or_else(|| AppError::NotFound(format!("File transfer task {id} not found")))?;
        if matches!(
            task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        ) {
            return Err(AppError::InvalidState(
                "The transfer task is already in a final state and cannot be cancelled".to_owned(),
            ));
        }
        task.transition_to(TransferState::Cancelled, Utc::now())?;
        Ok(task.clone())
    }

    /// Receiver handling of a single file transfer stream: validates offset and length bounds
    /// before writing to the buffer, independently recomputes BLAKE3 and replies with the final
    /// `Ack`/`Reject`.
    pub async fn receive_bytes(
        &self,
        stream: &dyn BulkStream,
        local_save_path: String,
    ) -> Result<(TransferTask, Vec<u8>), AppError> {
        let (transfer_id, file_name, remote_path, total_bytes, chunk_size, expected_hash) =
            match stream.recv_frame().await? {
                Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    chunk_size,
                    blake3_hash,
                })) => (
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    chunk_size,
                    blake3_hash,
                ),
                other => {
                    return Err(AppError::Transport(format!(
                        "Expected FileTransferFrame::Offer, got {other:?}"
                    )));
                }
            };

        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Download,
                file_name,
                local_path: local_save_path,
                remote_path,
                total_bytes,
                chunk_size,
                expected_blake3: Some(expected_hash),
            },
            Utc::now(),
        )?;
        task.id = transfer_id;
        task.transition_to(TransferState::InProgress, Utc::now())?;
        self.store_task(task.clone());

        let result = self
            .run_receive_loop(stream, &mut task, transfer_id, total_bytes)
            .await;

        match result {
            Ok(buffer) => Ok((task, buffer)),
            Err(err) => {
                self.fail_and_persist(&mut task, err.to_string());
                Err(err)
            }
        }
    }

    /// Internal loop for the sender handshake, chunked transfer and waiting for the receiver's
    /// verification receipt (detects cancellation between chunks).
    async fn run_send_loop(
        &self,
        stream: &dyn BulkStream,
        task: &mut TransferTask,
        data: &[u8],
        cancel_flag: &AtomicBool,
    ) -> Result<(), AppError> {
        let task_id = task.id;
        let blake3_hash = task.expected_blake3.ok_or_else(|| {
            AppError::Internal("The upload task is missing the expected BLAKE3 digest".to_owned())
        })?;
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: task_id,
                file_name: task.file_name.clone(),
                remote_path: task.remote_path.clone(),
                total_bytes: data.len() as u64,
                chunk_size: task.chunk_size,
                blake3_hash,
            }))
            .await?;

        let resume_offset = match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset,
            })) if transfer_id == task_id => resume_offset.min(data.len() as u64),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                return Err(AppError::PermissionDenied(format!(
                    "The peer refused to receive the file: {reason}"
                )));
            }
            other => {
                return Err(AppError::Transport(format!(
                    "The file transfer handshake received an unexpected response: {other:?}"
                )));
            }
        };

        task.transition_to(TransferState::InProgress, Utc::now())?;
        if resume_offset > 0 {
            task.record_progress(resume_offset, Utc::now())?;
        }
        self.store_task(task.clone());

        let mut offset = resume_offset as usize;
        let step = task.chunk_size as usize;
        while offset < data.len() {
            if cancel_flag.load(Ordering::Acquire) {
                let reason = "The user cancelled the file transfer".to_owned();
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                        transfer_id: task_id,
                        reason: reason.clone(),
                    }))
                    .await;
                return Err(AppError::Cancelled(reason));
            }
            let end = (offset + step).min(data.len());
            stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                    transfer_id: task_id,
                    offset: offset as u64,
                    data: data[offset..end].to_vec(),
                }))
                .await?;
            offset = end;
            task.record_progress(offset as u64, Utc::now())?;
            self.store_task(task.clone());
        }

        task.transition_to(TransferState::Verifying, Utc::now())?;
        self.store_task(task.clone());

        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: task_id,
                blake3_hash,
            }))
            .await?;

        // Strictly waits for the receiver to independently complete its BLAKE3 check and reply with
        // the final Ack, never faking a sender success state.
        match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id,
                next_offset,
            })) if transfer_id == task_id && next_offset == data.len() as u64 => {
                task.finish_verification(blake3_hash, Utc::now())?;
                self.store_task(task.clone());
                Ok(())
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject {
                transfer_id,
                reason,
            })) if transfer_id == task_id => Err(AppError::Transport(format!(
                "The receiver verification failed: {reason}"
            ))),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                transfer_id,
                reason,
            })) if transfer_id == task_id => {
                let _ = task.transition_to(TransferState::Cancelled, Utc::now());
                self.store_task(task.clone());
                Err(AppError::Cancelled(reason))
            }
            other => Err(AppError::Transport(format!(
                "Waiting for the receiver's final verification confirmation received an unexpected frame: {other:?}"
            ))),
        }
    }

    /// Internal loop for the receiver response, bound prechecks, chunk assembly and final BLAKE3
    /// verification receipt.
    async fn run_receive_loop(
        &self,
        stream: &dyn BulkStream,
        task: &mut TransferTask,
        transfer_id: TransferId,
        total_bytes: u64,
    ) -> Result<Vec<u8>, AppError> {
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset: 0,
            }))
            .await?;

        let mut buffer = Vec::with_capacity(total_bytes.min(16 * 1024 * 1024) as usize);
        while let Some(frame) = stream.recv_frame().await? {
            match frame {
                BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                    transfer_id: id,
                    offset,
                    data,
                }) if id == transfer_id => {
                    let expected_offset = buffer.len() as u64;
                    let end_offset = offset.checked_add(data.len() as u64);
                    if offset != expected_offset || end_offset.is_none_or(|end| end > total_bytes) {
                        let reason = "Received an out-of-order file chunk or one beyond the declared total length".to_owned();
                        let _ = stream
                            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                                transfer_id,
                                reason: reason.clone(),
                            }))
                            .await;
                        return Err(AppError::Transport(reason));
                    }
                    // Data is copied only after strictly passing the offset and total length
                    // checks, so a malicious oversized chunk cannot exhaust memory.
                    buffer.extend_from_slice(&data);
                    task.record_progress(buffer.len() as u64, Utc::now())?;
                    self.store_task(task.clone());
                }
                BulkFrame::FileTransfer(FileTransferFrame::Complete {
                    transfer_id: id, ..
                }) if id == transfer_id => {
                    task.transition_to(TransferState::Verifying, Utc::now())?;
                    let actual_hash = compute_blake3(&buffer);
                    if let Err(err) = task.finish_verification(actual_hash, Utc::now()) {
                        self.store_task(task.clone());
                        let _ = stream
                            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                                transfer_id,
                                reason: err.to_string(),
                            }))
                            .await;
                        return Err(AppError::Domain(err));
                    }
                    stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                            transfer_id,
                            next_offset: total_bytes,
                        }))
                        .await?;
                    self.store_task(task.clone());
                    return Ok(buffer);
                }
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                    let _ = task.transition_to(TransferState::Cancelled, Utc::now());
                    self.store_task(task.clone());
                    return Err(AppError::Cancelled(reason));
                }
                other => {
                    return Err(AppError::Transport(format!(
                        "Received an unexpected transfer frame: {other:?}"
                    )));
                }
            }
        }

        Err(AppError::Transport(
            "The file transfer stream was interrupted unexpectedly before completing".to_owned(),
        ))
    }

    /// Uniformly records failed tasks not yet terminal as `Failed`, so error paths never leave
    /// zombie tasks.
    fn fail_and_persist(&self, task: &mut TransferTask, reason: String) {
        if !matches!(
            task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        ) {
            let _ = task.mark_failed(reason, Utc::now());
        }
        self.store_task(task.clone());
    }

    /// Overwrites the task table snapshot.
    fn store_task(&self, task: TransferTask) {
        let mut guard = self.tasks.lock().expect("transfer tasks mutex poisoned");
        guard.insert(task.id, task);
    }
}
