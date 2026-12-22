//! Two-way virtual file clipboard `8 MiB` sliding window streaming sender (`tokio::select!`
//! responds to cancellation within 0ms and releases the local file handle).
//!
//! Root-cause design:
//! - the peer's reverse `stream.recv_frame()` is pinned outside the chunk loop, and during every
//!   disk read and every `stream.send_frame(Chunk)`
//!   blocked on the flow control window, `tokio::select! { biased; ... }` concurrently watches
//!   `FileTransferFrame::Cancel`,
//!   stream close/reset and the local cancel channel;
//! - once cancellation fires, **`drop(file)` runs within 0ms to release the OS file handle**, never
//!   holding a file lock on a full socket buffer.
//!
//! @author kongweiguang

use std::{io::SeekFrom, path::Path};

use nndesk_domain::TransferId;
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::watch,
};

pub use crate::tools::virtual_clip_reader::{
    VirtualStreamCancelHandle, VirtualStreamOpener, WindowedVirtualStreamReader,
};
use crate::{
    error::AppError,
    ports::transport::BulkStream,
    tools::virtual_clip_tree::{VIRTUAL_STREAM_CHUNK_BYTES, VIRTUAL_STREAM_WINDOW_BYTES},
};

/// Parameter set for sending a single `StreamRangeRequest` window.
pub struct StreamRangeServeParams<'a> {
    pub transfer_id: TransferId,
    pub authorized_local_path: &'a Path,
    pub remote_path_label: String,
    pub offset: u64,
    pub max_bytes: u64,
}

/// Answers the peer's `FileTransferFrame::StreamRangeRequest`: streams reads and writes chunks up
/// to the `8 MiB` window cap,
/// using `tokio::select!` throughout to watch for peer `Cancel` / stream reset, closing the local
/// file handle within 0ms on cancellation.
pub async fn serve_virtual_stream_range(
    stream: &dyn BulkStream,
    params: StreamRangeServeParams<'_>,
    mut local_cancel: Option<watch::Receiver<bool>>,
) -> Result<u64, AppError> {
    let StreamRangeServeParams {
        transfer_id,
        authorized_local_path,
        remote_path_label,
        offset,
        max_bytes,
    } = params;

    let meta = match tokio::fs::symlink_metadata(authorized_local_path).await {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => m,
        Ok(_) => {
            send_reject(
                stream,
                transfer_id,
                "The target path is not a regular file or is a symlink",
            )
            .await;
            return Err(AppError::PermissionDenied(
                "Refusing to stream a non-regular file or symlink".to_owned(),
            ));
        }
        Err(err) => {
            let reason = format!("Cannot read the virtual file to send: {err}");
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::NotFound(reason));
        }
    };

    let total_file_bytes = meta.len();
    if offset > total_file_bytes {
        let reason = format!(
            "Streaming request offset out of range: offset={offset}, total={total_file_bytes}"
        );
        send_reject(stream, transfer_id, &reason).await;
        return Err(AppError::Transport(reason));
    }

    let capped_max = max_bytes.min(VIRTUAL_STREAM_WINDOW_BYTES);
    let window_bytes = total_file_bytes.saturating_sub(offset).min(capped_max);
    let file_name = authorized_local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("virtual.bin")
        .to_owned();

    let mut file = match File::open(authorized_local_path).await {
        Ok(f) => f,
        Err(err) => {
            let reason = format!("Failed to open the virtual clipboard source file: {err}");
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::Storage(reason));
        }
    };
    if offset > 0
        && window_bytes > 0
        && let Err(err) = file.seek(SeekFrom::Start(offset)).await
    {
        drop(file);
        let reason = format!("Failed to seek in the virtual clipboard source file: {err}");
        send_reject(stream, transfer_id, &reason).await;
        return Err(AppError::Storage(reason));
    }

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path: remote_path_label,
            total_bytes: total_file_bytes,
            chunk_size: VIRTUAL_STREAM_CHUNK_BYTES as u32,
            blake3_hash: [0u8; 32],
        }))
        .await
    {
        drop(file);
        return Err(err);
    }

    let peer_watch = stream.recv_frame();
    tokio::pin!(peer_watch);

    let mut hasher = blake3::Hasher::new();
    let mut sent_in_window = 0u64;
    let mut buf = vec![0u8; VIRTUAL_STREAM_CHUNK_BYTES];

    while sent_in_window < window_bytes {
        let want = ((window_bytes - sent_in_window) as usize).min(VIRTUAL_STREAM_CHUNK_BYTES);
        let read_len = tokio::select! {
            biased;
            _ = wait_optional_watch(&mut local_cancel) => {
                drop(file);
                return Err(AppError::Cancelled("The local session aborted sending the virtual file window".to_owned()));
            }
            peer_msg = &mut peer_watch => {
                drop(file);
                return Err(map_peer_interrupt(peer_msg));
            }
            rd = file.read(&mut buf[..want]) => match rd {
                Ok(n) => n,
                Err(err) => {
                    drop(file);
                    let reason = format!("Failed to stream the local virtual file: {err}");
                    send_reject(stream, transfer_id, &reason).await;
                    return Err(AppError::Storage(reason));
                }
            }
        };

        if read_len == 0 {
            drop(file);
            let reason = "The local virtual file was truncated midway through streaming".to_owned();
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::Storage(reason));
        }

        hasher.update(&buf[..read_len]);
        let chunk_frame = BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id,
            offset: offset + sent_in_window,
            data: buf[..read_len].to_vec(),
        });

        tokio::select! {
            biased;
            _ = wait_optional_watch(&mut local_cancel) => {
                drop(file);
                return Err(AppError::Cancelled("The local session cancelled the virtual file send while writing chunks".to_owned()));
            }
            peer_msg = &mut peer_watch => {
                drop(file);
                return Err(map_peer_interrupt(peer_msg));
            }
            send_res = stream.send_frame(&chunk_frame) => {
                if let Err(err) = send_res {
                    drop(file);
                    return Err(err);
                }
            }
        }

        sent_in_window = sent_in_window.saturating_add(read_len as u64);
    }

    // The OS file handle is released as soon as the window's chunks are read, without waiting for
    // the tail packet's network round trip.
    drop(file);

    let window_hash = *hasher.finalize().as_bytes();
    let complete_frame = BulkFrame::FileTransfer(FileTransferFrame::Complete {
        transfer_id,
        blake3_hash: window_hash,
    });
    tokio::select! {
        biased;
        _ = wait_optional_watch(&mut local_cancel) => {
            return Err(AppError::Cancelled("The session was cancelled while sending the window Complete".to_owned()));
        }
        peer_msg = &mut peer_watch => {
            return Err(map_peer_interrupt(peer_msg));
        }
        send_res = stream.send_frame(&complete_frame) => {
            send_res?;
        }
    }

    let ack_res = tokio::select! {
        biased;
        _ = wait_optional_watch(&mut local_cancel) => {
            Err(AppError::Cancelled("The session was cancelled while waiting for the window Ack".to_owned()))
        }
        peer_msg = &mut peer_watch => match peer_msg? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id: id,
                next_offset,
            })) if id == transfer_id && next_offset == offset + window_bytes => Ok(window_bytes),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
                Err(AppError::Cancelled(reason))
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::Transport(reason))
            }
            other => Err(AppError::Transport(format!(
                "Waiting for the window Ack received an unexpected frame: {other:?}"
            ))),
        }
    };
    let _ = stream.close().await;
    ack_res
}

/// Maps reverse control frames from the peer seen during the send loop (`Cancel` / `Reject` /
/// stream close) to application-layer errors.
fn map_peer_interrupt(peer_msg: Result<Option<BulkFrame>, AppError>) -> AppError {
    match peer_msg {
        Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }))) => {
            AppError::Cancelled(reason)
        }
        Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. }))) => {
            AppError::Transport(reason)
        }
        Ok(None) => AppError::Cancelled(
            "The peer closed or reset the virtual file pull substream".to_owned(),
        ),
        Err(err) => AppError::Cancelled(format!(
            "The virtual file pull substream was interrupted: {err}"
        )),
        Ok(Some(other)) => AppError::Transport(format!(
            "Received an unexpected reverse frame while sending: {other:?}"
        )),
    }
}

/// Sends the peer a window-level `FileTransferFrame::Reject` and gracefully closes the send half.
async fn send_reject(stream: &dyn BulkStream, transfer_id: TransferId, reason: &str) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason: reason.to_owned(),
        }))
        .await;
    let _ = stream.close().await;
}

/// Waits for the optional local cancel signal channel to become `true`; with no channel it pends
/// forever, yielding to the other `tokio::select!` branches.
pub(crate) async fn wait_optional_watch(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(inner) => crate::tools::virtual_clip_reader::wait_watch_true(inner).await,
        None => std::future::pending::<()>().await,
    }
}
