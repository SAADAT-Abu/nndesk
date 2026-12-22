//! 64 KiB 分块流式下载引擎：
//! - 发送 `DownloadRequest` 前主动探测已有 `.{transfer_id}.nndesk.part` 长度填入 `resume_offset`；
//! - 兼容被控端 0ms 延迟摘要（`Offer.blake3_hash == [0u8; 32]`），在收到 `Complete` 时用尾包全量
//!   `blake3_hash` 与本地增量 BLAKE3 强校验通过后才原子重命名落盘并回发 `Ack`。
//!
//! @author kongweiguang

use std::{io::SeekFrom, path::Path, sync::atomic::Ordering};

use chrono::Utc;
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_domain::{TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};

use super::{STREAMING_UPLOAD_CHUNK_BYTES, TransferFlowControl, upload::wait_if_paused};
use crate::host_bulk::sanitize_safe_file_name;

/// 64 KiB 分块流式下载远端文件：发送携带真实断点偏移的 `DownloadRequest`、支持合作式暂停/取消、增量 BLAKE3 校验与原子落盘。
pub async fn download_file_streaming_controlled<F>(
    stream: &dyn BulkStream,
    remote_path: &str,
    local_dir: &Path,
    preset_id: Option<TransferId>,
    ctrl: &TransferFlowControl,
    mut on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    tokio::fs::create_dir_all(local_dir).await.map_err(|err| {
        AppError::Storage(format!(
            "Failed to create the local download directory: {err}"
        ))
    })?;

    let transfer_id = preset_id.unwrap_or_default();
    let probe_part_path = local_dir.join(format!(".{}.nndesk.part", transfer_id.0));
    let requested_resume_offset = tokio::fs::metadata(&probe_part_path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);

    stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id,
                remote_path: remote_path.to_owned(),
                resume_offset: requested_resume_offset,
            },
        ))
        .await?;

    let (offer_id, file_name, total_bytes, chunk_size, offer_hash) =
        match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: id,
                file_name,
                total_bytes,
                chunk_size,
                blake3_hash,
                ..
            })) => (id, file_name, total_bytes, chunk_size, blake3_hash),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                return Err(AppError::PermissionDenied(format!(
                    "The peer refused the file download: {reason}"
                )));
            }
            other => {
                return Err(AppError::Transport(format!(
                    "The download handshake expected an Offer, got {other:?}"
                )));
            }
        };

    let safe_name = sanitize_safe_file_name(&file_name)?;
    let final_path = local_dir.join(&safe_name);
    let part_path = local_dir.join(format!(".{}.nndesk.part", offer_id.0));
    let initial_expected = (offer_hash != [0u8; 32]).then_some(offer_hash);

    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Download,
            file_name: safe_name,
            local_path: final_path.to_string_lossy().into_owned(),
            remote_path: remote_path.to_owned(),
            total_bytes,
            chunk_size: chunk_size.max(1),
            expected_blake3: initial_expected,
        },
        Utc::now(),
    )?;
    task.id = offer_id;
    on_task_update(task.clone());

    let outcome = run_streaming_download_loop(
        stream,
        &part_path,
        &final_path,
        &mut task,
        offer_hash,
        ctrl,
        &mut on_task_update,
    )
    .await;

    if let Err(err) = outcome {
        if matches!(err, AppError::Cancelled(_)) {
            let _ = task.transition_to(TransferState::Cancelled, Utc::now());
        } else {
            let _ = task.mark_failed(err.to_string(), Utc::now());
        }
        on_task_update(task);
        return Err(err);
    }

    Ok(task)
}

/// 执行流式下载协议状态机（`Accept` → 64 KiB `Chunk` 写 `.part` 与增量 BLAKE3 → 尾包强验签 → 原子重命名 → `Ack`）。
async fn run_streaming_download_loop<F>(
    stream: &dyn BulkStream,
    part_path: &Path,
    final_path: &Path,
    task: &mut TransferTask,
    offer_hash: [u8; 32],
    ctrl: &TransferFlowControl,
    on_task_update: &mut F,
) -> Result<(), AppError>
where
    F: FnMut(TransferTask),
{
    let transfer_id = task.id;
    let total_bytes = task.total_bytes;

    let (file, resume_offset, mut hasher) = prepare_download_part(part_path, total_bytes).await?;
    let mut writer = BufWriter::with_capacity(STREAMING_UPLOAD_CHUNK_BYTES, file);

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        }))
        .await?;

    task.transition_to(TransferState::InProgress, Utc::now())?;
    if resume_offset > 0 {
        task.record_progress(resume_offset, Utc::now())?;
    }
    on_task_update(task.clone());

    let mut received = resume_offset;
    loop {
        wait_if_paused(
            task,
            &ctrl.cancel_flag,
            &ctrl.paused,
            &ctrl.pause_notify,
            on_task_update,
        )
        .await;
        let cancelled_fut = ctrl.cancel_notify.notified();
        tokio::pin!(cancelled_fut);
        cancelled_fut.as_mut().enable();
        if ctrl.cancel_flag.load(Ordering::Acquire) {
            let reason = "The user cancelled the file download".to_owned();
            let _ = stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id,
                    reason: reason.clone(),
                }))
                .await;
            drop(writer);
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AppError::Cancelled(reason));
        }

        let maybe_frame = tokio::select! {
            _ = cancelled_fut => {
                let reason = "The user cancelled the file download".to_owned();
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                        transfer_id,
                        reason: reason.clone(),
                    }))
                    .await;
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Cancelled(reason));
            }
            res = stream.recv_frame() => res?,
        };
        let Some(frame) = maybe_frame else {
            let _ = writer.flush().await;
            return Err(AppError::Transport(
                "The file download stream was interrupted unexpectedly before completing"
                    .to_owned(),
            ));
        };

        match frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            }) if id == transfer_id => {
                let end_offset = offset.checked_add(data.len() as u64);
                if offset != received || end_offset.is_none_or(|end| end > total_bytes) {
                    let reason =
                        "Received an out-of-order download chunk or one beyond the declared length"
                            .to_owned();
                    let _ = stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: reason.clone(),
                        }))
                        .await;
                    drop(writer);
                    let _ = tokio::fs::remove_file(part_path).await;
                    return Err(AppError::Transport(reason));
                }
                writer.write_all(&data).await.map_err(|err| {
                    AppError::Storage(format!(
                        "Failed to write the temporary download file: {err}"
                    ))
                })?;
                hasher.update(&data);
                received = end_offset.expect("checked end offset");
                task.record_progress(received, Utc::now())?;
                on_task_update(task.clone());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: id,
                blake3_hash: complete_hash,
            }) if id == transfer_id => {
                writer.flush().await.map_err(|err| {
                    AppError::Storage(format!("Failed to flush the download buffer: {err}"))
                })?;
                let _ = writer.get_ref().sync_data().await;
                drop(writer);

                task.expected_blake3 = Some(complete_hash);
                task.transition_to(TransferState::Verifying, Utc::now())?;
                on_task_update(task.clone());

                let actual_hash = *hasher.finalize().as_bytes();
                let offer_mismatch = offer_hash != [0u8; 32] && offer_hash != complete_hash;
                if offer_mismatch || actual_hash != complete_hash {
                    let reason =
                        "The BLAKE3 integrity check of the downloaded file failed".to_owned();
                    let _ = stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: reason.clone(),
                        }))
                        .await;
                    let _ = tokio::fs::remove_file(part_path).await;
                    return Err(AppError::Transport(reason));
                }

                if final_path.exists() {
                    let _ = tokio::fs::remove_file(final_path).await;
                }
                tokio::fs::rename(part_path, final_path)
                    .await
                    .map_err(|err| {
                        AppError::Storage(format!(
                            "Failed to atomically rename the downloaded file: {err}"
                        ))
                    })?;

                task.finish_verification(actual_hash, Utc::now())?;
                stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                        transfer_id,
                        next_offset: total_bytes,
                    }))
                    .await?;
                on_task_update(task.clone());
                return Ok(());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Cancelled(reason));
            }
            BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. }) => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Transport(format!(
                    "The peer aborted the file download: {reason}"
                )));
            }
            other => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Transport(format!(
                    "Received an unexpected transfer frame during download: {other:?}"
                )));
            }
        }
    }
}

/// 打开或复用 `.nndesk.part` 下载临时文件，若已存在合法前缀则增量计算其 BLAKE3 供断点续传。
async fn prepare_download_part(
    part_path: &Path,
    total_bytes: u64,
) -> Result<(tokio::fs::File, u64, blake3::Hasher), AppError> {
    let mut hasher = blake3::Hasher::new();
    let existing_len = tokio::fs::metadata(part_path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);

    if existing_len > 0 && existing_len <= total_bytes {
        let mut reader = tokio::fs::File::open(part_path).await.map_err(|err| {
            AppError::Storage(format!("Failed to read the resume temporary file: {err}"))
        })?;
        let mut buf = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
        let mut hashed = 0u64;
        while hashed < existing_len {
            let n = reader.read(&mut buf).await.map_err(|err| {
                AppError::Storage(format!("Failed to verify the resume prefix: {err}"))
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed = hashed.saturating_add(n as u64);
        }
        drop(reader);
        let mut file = OpenOptions::new()
            .write(true)
            .open(part_path)
            .await
            .map_err(|err| {
                AppError::Storage(format!(
                    "Failed to open the temporary file in resume mode: {err}"
                ))
            })?;
        file.seek(SeekFrom::Start(hashed)).await.map_err(|err| {
            AppError::Storage(format!("Failed to seek to the resume write offset: {err}"))
        })?;
        return Ok((file, hashed, hasher));
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|err| {
            AppError::Storage(format!(
                "Failed to create the temporary download file: {err}"
            ))
        })?;
    Ok((file, 0, hasher))
}
