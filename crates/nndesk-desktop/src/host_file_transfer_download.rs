//! 桌面内嵌被控端 Plane 3 零预读流式文件下载发送子模块（`DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack`）：
//! - 0ms 零预读立即下发 `Offer { blake3_hash: [0; 32] }`，彻底消灭几 GB 大文件下载前先全盘读一遍卡死在 0% 的严重缺陷；
//! - 真正按 `Accept.resume_offset` 或 `requested_resume_offset` 执行 `file.seek()` 断点续传；
//! - 从头发送时单遍边发 `Chunk` 边增量计算全量 BLAKE3，续传时并发补算全量摘要并写入尾包 `Complete.blake3_hash`。
//!
//! @author kongweiguang

use std::{
    io::SeekFrom,
    path::{Component, Path, PathBuf},
};

use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_domain::TransferId;
use nndesk_infrastructure::{FileAccessOperation, HostFileAccessGuard};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use tokio_util::sync::CancellationToken;

use crate::host_bulk::STREAMING_FILE_CHUNK_BYTES;

/// 尽力向对端回发 `FileTransferFrame::Reject`，避免对端长时间等待。
pub(crate) async fn send_file_reject(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    reason: String,
) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason,
        }))
        .await;
}

/// 响应主控端 `DownloadRequest`（无显式文件守卫的兼容入口）。
pub async fn send_file_for_download_request(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    remote_path: String,
    requested_resume_offset: u64,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    send_file_for_download_request_with_guard(
        stream,
        transfer_id,
        remote_path,
        requested_resume_offset,
        None,
        cancel,
    )
    .await
}

/// 响应主控端 `DownloadRequest`：经 `HostFileAccessGuard` 校验路径边界与白名单后零预读下发 `Offer`、真实 `seek()` 断点续传并在尾包 `Complete` 返回全量 BLAKE3。
pub async fn send_file_for_download_request_with_guard(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    remote_path: String,
    requested_resume_offset: u64,
    file_guard: Option<&HostFileAccessGuard>,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let (source_path, file_name, mut file, total_bytes) =
        match open_validated_download_source(&remote_path, file_guard).await {
            Ok(opened) => opened,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path: remote_path.trim().to_owned(),
            total_bytes,
            chunk_size: STREAMING_FILE_CHUNK_BYTES as u32,
            blake3_hash: [0u8; 32],
        }))
        .await?;

    let accept_offset = match tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("The download task was cancelled because the session ended".to_owned())),
        res = stream.recv_frame() => res?,
    } {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: id,
            resume_offset,
        })) if id == transfer_id => {
            if resume_offset > total_bytes {
                let reason = format!(
                    "The download resume offset exceeds the total file length: offset={resume_offset}, total={total_bytes}"
                );
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::Transport(reason));
            }
            resume_offset
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            return Err(AppError::PermissionDenied(reason));
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
            return Err(AppError::Cancelled(reason));
        }
        other => {
            return Err(AppError::Transport(format!(
                "Waiting for the download Accept failed, got {other:?}"
            )));
        }
    };

    let start_offset = if accept_offset > 0 {
        accept_offset
    } else if requested_resume_offset <= total_bytes {
        requested_resume_offset
    } else {
        0
    };

    let mut resume_full_hash_task = None;
    let mut inline_hasher = blake3::Hasher::new();
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))
            .await
            .map_err(|err| {
                AppError::Storage(format!(
                    "Failed to seek to the download resume offset: {err}"
                ))
            })?;
        let path_for_hash = source_path.clone();
        let cancel_for_hash = cancel.clone();
        resume_full_hash_task = Some(tokio::spawn(async move {
            compute_file_blake3_streaming(&path_for_hash, &cancel_for_hash).await
        }));
    }

    let mut offset = start_offset;
    let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
    while offset < total_bytes {
        if cancel.is_cancelled() {
            if let Some(h) = resume_full_hash_task {
                h.abort();
            }
            return Err(AppError::Cancelled(
                "Sending download chunks was cancelled because the session ended".to_owned(),
            ));
        }
        let read_len = match file.read(&mut buf).await {
            Ok(n) => n,
            Err(err) => {
                if let Some(h) = resume_full_hash_task {
                    h.abort();
                }
                return Err(AppError::Storage(format!(
                    "Failed to stream the file to download: {err}"
                )));
            }
        };
        if read_len == 0 {
            if let Some(h) = resume_full_hash_task {
                h.abort();
            }
            let reason = format!(
                "The file to download was truncated while sending: expected {total_bytes}, read {offset}"
            );
            send_file_reject(stream, transfer_id, reason.clone()).await;
            return Err(AppError::Storage(reason));
        }
        if resume_full_hash_task.is_none() {
            inline_hasher.update(&buf[..read_len]);
        }
        if let Err(err) = stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data: buf[..read_len].to_vec(),
            }))
            .await
        {
            if let Some(h) = resume_full_hash_task {
                h.abort();
            }
            return Err(err);
        }
        offset = offset.saturating_add(read_len as u64);
    }

    let blake3_hash = match resume_full_hash_task {
        Some(handle) => match handle.await {
            Ok(Ok(hash)) => hash,
            Ok(Err(err)) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
            Err(err) => {
                let reason =
                    format!("The task computing the full BLAKE3 of the resumed file failed: {err}");
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::Internal(reason));
            }
        },
        None => *inline_hasher.finalize().as_bytes(),
    };

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id,
            blake3_hash,
        }))
        .await?;

    tokio::select! {
        _ = cancel.cancelled() => Err(AppError::Cancelled("Waiting for the download Ack was cancelled because the session ended".to_owned())),
        res = stream.recv_frame() => match res? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id: id, ..
            })) if id == transfer_id => Ok(source_path),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::Transport(reason))
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
                Err(AppError::Cancelled(reason))
            }
            other => Err(AppError::Transport(format!(
                "Waiting for the final download Ack failed, got {other:?}"
            ))),
        },
    }
}

/// 校验下载源路径通过 `HostFileAccessGuard` 安全边界（黑名单、符号链接与协助权限）、无相对穿越且为普通可读文件。
async fn open_validated_download_source(
    remote_path: &str,
    file_guard: Option<&HostFileAccessGuard>,
) -> Result<(PathBuf, String, File, u64), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty() {
        return Err(AppError::PermissionDenied(
            "The download file path cannot be empty".to_owned(),
        ));
    }
    let raw_source = PathBuf::from(trimmed);
    if raw_source
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(AppError::PermissionDenied(format!(
            "The download path contains an illegal relative parent component: {trimmed}"
        )));
    }
    let source_path = match file_guard {
        Some(guard) => guard
            .authorize(&raw_source, FileAccessOperation::ReadDownload)
            .map_err(AppError::from)?,
        None => raw_source,
    };
    let meta = match tokio::fs::metadata(&source_path).await {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            return Err(AppError::PermissionDenied(format!(
                "The target path is not a regular file and cannot be downloaded directly: {trimmed}"
            )));
        }
        Err(err) => {
            return Err(AppError::NotFound(format!(
                "Cannot access the file to download {trimmed}: {err}"
            )));
        }
    };
    let file_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            AppError::PermissionDenied(format!(
                "Cannot extract the name of the file to download: {trimmed}"
            ))
        })?;
    let file = File::open(&source_path)
        .await
        .map_err(|err| AppError::Storage(format!("Failed to open the file to download: {err}")))?;
    Ok((source_path, file_name, file, meta.len()))
}

/// 以恒定 64 KiB 缓冲流式计算本地文件完整 BLAKE3 摘要（仅在非零偏移续传时并发补算全量哈希）。
async fn compute_file_blake3_streaming(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AppError> {
    let mut file = File::open(path).await.map_err(|err| {
        AppError::Storage(format!("Failed to open the file to compute BLAKE3: {err}"))
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
    loop {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled(
                "Computing the file BLAKE3 digest was cancelled".to_owned(),
            ));
        }
        let n = file.read(&mut buf).await.map_err(|err| {
            AppError::Storage(format!("Failed to read the file to compute BLAKE3: {err}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}
