//! 无头被控端 Plane 3 双向 64 KiB 流式文件传输引擎（分流入口与流式上传接收）：
//! - 上传（主控端 → 被控端）：尊重 `Offer.remote_path` 目标目录，支持 `.{transfer_id}.nndesk.part`
//!   真实断点续传与增量 BLAKE3 校验，校验通过后原子重命名落盘并回发 `Ack`；
//! - 下载（被控端 → 主控端）：委派 `file_transfer_download` 执行零预读断点续传与尾包 BLAKE3。
//!
//! @author kongweiguang

#[path = "file_transfer_download.rs"]
mod download;

use std::{
    io::SeekFrom,
    path::{Component, Path, PathBuf},
};

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::{FileAccessOperation, HostFileAccessGuard};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};
use tokio_util::sync::CancellationToken;

pub(crate) use download::send_file_for_download_request_with_guard;

use crate::{
    bulk_handler::{STREAMING_FILE_CHUNK_BYTES, sanitize_safe_file_name},
    streaming_blake3::StreamingBlake3Hasher,
};

/// 上传 `Offer` 帧提取出的关键元数据。
pub(crate) struct IncomingFileOffer {
    pub(crate) transfer_id: TransferId,
    pub(crate) file_name: String,
    pub(crate) remote_path: String,
    pub(crate) total_bytes: u64,
    pub(crate) blake3_hash: [u8; 32],
}

/// 根据 `Offer.remote_path`、清洗后文件名与默认下载目录解析目标落盘目录与最终文件路径；
/// 拦截任何含 `..` 的路径穿越，传统 `/incoming/` 占位路径自动回落至默认 `download_dir`。
pub fn resolve_upload_target_path(
    remote_path: &str,
    safe_name: &str,
    download_dir: &Path,
) -> Result<(PathBuf, PathBuf), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
        || trimmed == "/incoming"
        || trimmed.starts_with("/@drop/")
    {
        let mut dest_dir = download_dir.to_path_buf();
        if let Some((_, raw_rel)) = trimmed.split_once("/@rel/") {
            for seg in raw_rel.split('/') {
                if seg.is_empty() {
                    continue;
                }
                let safe_seg = sanitize_safe_file_name(seg)?;
                dest_dir.push(safe_seg);
            }
        }
        let dest_path = dest_dir.join(safe_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "The target file path escapes the receive directory: {safe_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(AppError::PermissionDenied(format!(
            "The upload target path contains an illegal relative parent component: {trimmed}"
        )));
    }

    if candidate.is_dir() {
        let dest_dir = candidate.to_path_buf();
        let dest_path = dest_dir.join(safe_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "The target file path escapes the given directory: {safe_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    if candidate.is_absolute()
        && let Some(parent) = candidate.parent()
        && parent.is_dir()
    {
        let leaf_name = candidate
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|raw| sanitize_safe_file_name(raw).ok())
            .unwrap_or_else(|| safe_name.to_owned());
        let dest_dir = parent.to_path_buf();
        let dest_path = dest_dir.join(&leaf_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "The target file path escapes the parent directory: {leaf_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    Ok((download_dir.to_path_buf(), download_dir.join(safe_name)))
}

/// 分流单条 `BulkChannelKind::FileTransfer` 子流（无显式文件守卫兼容入口）。
pub(crate) async fn dispatch_file_transfer_stream(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_with_shelf(stream, download_dir, None, None, cancel).await
}

/// 分流单条 `BulkChannelKind::FileTransfer` 子流：支持上传 `Offer`、旧版下载 `DownloadRequest` 与双向虚拟剪贴板 `StreamRangeRequest`。
pub(crate) async fn dispatch_file_transfer_stream_with_shelf(
    stream: &dyn BulkStream,
    download_dir: &Path,
    file_guard: Option<&HostFileAccessGuard>,
    shelf_ctx: Option<(&FileTransferService, &VirtualClipboardShelf)>,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let first_frame = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("Session cancelled".to_owned())),
        res = stream.recv_frame() => res?,
    };

    match first_frame {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path,
            total_bytes,
            blake3_hash,
            ..
        })) => {
            receive_file_from_offer(
                stream,
                download_dir,
                file_guard,
                IncomingFileOffer {
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    blake3_hash,
                },
                cancel,
            )
            .await
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest {
            transfer_id,
            remote_path,
            resume_offset,
        })) => {
            send_file_for_download_request_with_guard(
                stream,
                transfer_id,
                remote_path,
                resume_offset,
                file_guard,
                cancel,
            )
            .await
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
            transfer_id,
            remote_path,
            offset,
            max_bytes,
        })) => {
            let Some((file_transfer, shelf)) = shelf_ctx else {
                let reason = "The bidirectional virtual file clipboard window pull service is not enabled for this session".to_owned();
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::PermissionDenied(reason));
            };
            crate::session_vclip_bridge::serve_stream_range_request_with_cancel(
                file_transfer,
                shelf,
                stream,
                transfer_id,
                remote_path,
                (offset, max_bytes),
                cancel,
            )
            .await
        }
        other => Err(AppError::Transport(format!(
            "Expected FileTransferFrame::Offer, DownloadRequest or StreamRangeRequest, got {other:?}"
        ))),
    }
}

/// 64 KiB 分块流式接收上传文件：尊重 `Offer.remote_path`、经 `HostFileAccessGuard` 校验边界、支持断点续传与增量 BLAKE3 终验。
pub(crate) async fn receive_file_from_offer(
    stream: &dyn BulkStream,
    download_dir: &Path,
    file_guard: Option<&HostFileAccessGuard>,
    offer: IncomingFileOffer,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let transfer_id = offer.transfer_id;
    let total_bytes = offer.total_bytes;
    let expected_hash = offer.blake3_hash;

    let safe_name = match sanitize_safe_file_name(&offer.file_name) {
        Ok(name) => name,
        Err(err) => {
            send_file_reject(stream, transfer_id, err.to_string()).await;
            return Err(err);
        }
    };
    let (mut dest_dir, mut dest_path) =
        match resolve_upload_target_path(&offer.remote_path, &safe_name, download_dir) {
            Ok(resolved) => resolved,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    if let Some(guard) = file_guard {
        match guard.authorize(&dest_path, FileAccessOperation::WriteUpload) {
            Ok(canonical) => {
                if let Some(parent) = canonical.parent() {
                    dest_dir = parent.to_path_buf();
                }
                dest_path = canonical;
            }
            Err(err) => {
                let app_err = AppError::from(err);
                send_file_reject(stream, transfer_id, app_err.to_string()).await;
                return Err(app_err);
            }
        }
    }
    if let Err(err) = tokio::fs::create_dir_all(&dest_dir).await {
        let reason = format!("Failed to create the target receive directory: {err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    let part_path = dest_dir.join(format!(".{}.nndesk.part", transfer_id.0));
    if let Ok(meta) = tokio::fs::symlink_metadata(&part_path).await
        && meta.file_type().is_symlink()
    {
        let reason =
            "The temporary transfer file is a symlink; refusing to overwrite it".to_owned();
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::PermissionDenied(reason));
    }
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(&part_path, FileAccessOperation::WriteUpload)
    {
        let app_err = AppError::from(err);
        send_file_reject(stream, transfer_id, app_err.to_string()).await;
        return Err(app_err);
    }
    let (file, resume_offset, mut hasher) =
        match prepare_part_file_for_resume(&part_path, total_bytes, &cancel).await {
            Ok(prepared) => prepared,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    let mut writer = BufWriter::with_capacity(STREAMING_FILE_CHUNK_BYTES, file);

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        }))
        .await
    {
        drop(writer);
        if resume_offset == 0 {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        return Err(err);
    }

    let mut received_bytes = resume_offset;
    let mut keep_part_for_resume = false;
    let outcome: Result<(), AppError> = loop {
        let next_frame = tokio::select! {
            _ = cancel.cancelled() => {
                keep_part_for_resume = received_bytes > 0;
                break Err(AppError::Cancelled("File receiving was cancelled because the session ended".to_owned()));
            }
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    keep_part_for_resume = received_bytes > 0;
                    break Err(AppError::Transport("The file transfer stream was interrupted unexpectedly before completing".to_owned()));
                }
                Err(err) => {
                    keep_part_for_resume = received_bytes > 0;
                    break Err(err);
                }
            }
        };

        match next_frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            }) if id == transfer_id => {
                let end_offset = offset.checked_add(data.len() as u64);
                if offset != received_bytes || end_offset.is_none_or(|end| end > total_bytes) {
                    let reason = "Received an out-of-order file chunk or one beyond the declared total length".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                for piece in data.chunks(STREAMING_FILE_CHUNK_BYTES) {
                    if let Err(err) = writer.write_all(piece).await {
                        let reason = format!("Failed to stream to the temporary file: {err}");
                        send_file_reject(stream, transfer_id, reason.clone()).await;
                        drop(writer);
                        let _ = tokio::fs::remove_file(&part_path).await;
                        return Err(AppError::Storage(reason));
                    }
                    hasher.update(piece);
                }
                received_bytes = end_offset.expect("checked end offset");
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: id,
                blake3_hash: complete_hash,
            }) if id == transfer_id => {
                if received_bytes != total_bytes {
                    let reason = format!(
                        "Incomplete received file bytes: expected {total_bytes}, got {received_bytes}"
                    );
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                let actual_hash = hasher.finalize();
                let offer_matches = expected_hash == [0u8; 32] || actual_hash == expected_hash;
                if !offer_matches || actual_hash != complete_hash {
                    let reason =
                        "The incremental BLAKE3 integrity check of the received file did not match"
                            .to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                if let Err(err) = writer.flush().await {
                    let reason = format!("Failed to flush the received file buffer: {err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                if let Err(err) = writer.get_ref().sync_data().await {
                    let reason = format!("Failed to sync the received file to disk: {err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                break Ok(());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                keep_part_for_resume = received_bytes > 0;
                break Err(AppError::Cancelled(reason));
            }
            other => {
                let reason = format!("Received an unexpected file transfer frame: {other:?}");
                send_file_reject(stream, transfer_id, reason.clone()).await;
                break Err(AppError::Transport(reason));
            }
        }
    };

    if keep_part_for_resume {
        let _ = writer.flush().await;
    }
    drop(writer);

    if let Err(err) = outcome {
        if !keep_part_for_resume {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        return Err(err);
    }

    if let Err(err) = tokio::fs::rename(&part_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        let reason = format!("Failed to atomically rename the received file: {err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset: total_bytes,
        }))
        .await?;
    Ok(dest_path)
}

/// 准备 `.nndesk.part` 临时文件：存在有效前缀时按 64 KiB 流式补算前缀 BLAKE3 并定位到文件末尾续传。
async fn prepare_part_file_for_resume(
    part_path: &Path,
    total_bytes: u64,
    cancel: &CancellationToken,
) -> Result<(File, u64, StreamingBlake3Hasher), AppError> {
    let mut hasher = StreamingBlake3Hasher::new();
    if let Ok(meta) = tokio::fs::metadata(part_path).await
        && meta.is_file()
        && meta.len() > 0
        && meta.len() <= total_bytes
    {
        let existing_len = meta.len();
        let mut existing = File::open(part_path).await.map_err(|err| {
            AppError::Storage(format!("Failed to open the resume temporary file: {err}"))
        })?;
        let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
        let mut hashed = 0u64;
        while hashed < existing_len {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled(
                    "Computing the resume prefix hash was cancelled".to_owned(),
                ));
            }
            let n = existing.read(&mut buf).await.map_err(|err| {
                AppError::Storage(format!("Failed to read the resume temporary file: {err}"))
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed = hashed.saturating_add(n as u64);
        }
        drop(existing);

        if hashed == existing_len {
            let mut file = OpenOptions::new()
                .write(true)
                .open(part_path)
                .await
                .map_err(|err| {
                    AppError::Storage(format!(
                        "Failed to open the resume temporary file for writing: {err}"
                    ))
                })?;
            file.seek(SeekFrom::Start(existing_len))
                .await
                .map_err(|err| {
                    AppError::Storage(format!("Failed to seek to the resume write offset: {err}"))
                })?;
            return Ok((file, existing_len, hasher));
        }
        hasher = StreamingBlake3Hasher::new();
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|err| {
            AppError::Storage(format!(
                "Failed to create the streaming receive temporary file: {err}"
            ))
        })?;
    Ok((file, 0, hasher))
}

/// 尽力向对端回发 `FileTransferFrame::Reject`，避免对端长时间等待确认。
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
