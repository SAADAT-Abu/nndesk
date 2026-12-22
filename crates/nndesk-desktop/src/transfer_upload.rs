//! 64 KiB 分块流式上传引擎与合作式暂停/取消原语：
//! - 发送 `Offer` 时免全盘预读（`blake3_hash = [0u8; 32]` 延迟摘要），彻底消除 GB 级大文件启动卡在 0% 的阻塞；
//! - `resume_offset == 0` 时边发送 `Chunk` 边单遍计算增量 BLAKE3；`resume_offset > 0` 时后台并发计算完整文件
//!   BLAKE3 并立即从断点偏移发送剩余分块，尾包 `Complete` 携带全量 BLAKE3 强校验。
//!
//! @author kongweiguang

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::Utc;
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_domain::{TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Notify,
};

use super::{STREAMING_UPLOAD_CHUNK_BYTES, TransferFlowControl};

/// 64 KiB 分块流式上传本地文件（向后兼容旧签名，默认投递至远端 `/incoming/{file_name}`）。
pub async fn upload_file_streaming<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file_name: String,
    cancel_flag: &AtomicBool,
    on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    let paused = AtomicBool::new(false);
    let pause_notify = Notify::new();
    let remote_path = format!("/incoming/{file_name}");
    upload_file_streaming_inner(
        stream,
        UploadStreamOptions {
            local_path,
            file_name,
            remote_path,
            preset_id: None,
            cancel_flag,
            paused: &paused,
            pause_notify: &pause_notify,
        },
        on_task_update,
    )
    .await
}

/// 64 KiB 分块流式上传本地文件（支持自定义目标目录、预分配 `TransferId` 与合作式暂停/恢复）。
pub async fn upload_file_streaming_controlled<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file_name: String,
    remote_path: String,
    preset_id: Option<TransferId>,
    ctrl: &TransferFlowControl,
    on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    upload_file_streaming_inner(
        stream,
        UploadStreamOptions {
            local_path,
            file_name,
            remote_path,
            preset_id,
            cancel_flag: &ctrl.cancel_flag,
            paused: &ctrl.paused,
            pause_notify: &ctrl.pause_notify,
        },
        on_task_update,
    )
    .await
}

/// 流式上传内部配置参数，避免函数参数过多导致调用歧义。
struct UploadStreamOptions<'a> {
    local_path: &'a Path,
    file_name: String,
    remote_path: String,
    preset_id: Option<TransferId>,
    cancel_flag: &'a AtomicBool,
    paused: &'a AtomicBool,
    pause_notify: &'a Notify,
}

/// 内部统一流式上传实现：0ms 立即发送 `Offer`，边发送 `Chunk` 边计算增量 BLAKE3 并写入尾包 `Complete`。
async fn upload_file_streaming_inner<F>(
    stream: &dyn BulkStream,
    opts: UploadStreamOptions<'_>,
    mut on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    let mut file = tokio::fs::File::open(opts.local_path)
        .await
        .map_err(|err| AppError::Storage(format!("Failed to open the file to upload: {err}")))?;
    let total_bytes = file
        .metadata()
        .await
        .map_err(|err| {
            AppError::Storage(format!(
                "Failed to read the metadata of the file to upload: {err}"
            ))
        })?
        .len();

    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: opts.file_name,
            local_path: opts.local_path.to_string_lossy().into_owned(),
            remote_path: opts.remote_path,
            total_bytes,
            chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
            expected_blake3: None,
        },
        Utc::now(),
    )?;
    if let Some(id) = opts.preset_id {
        task.id = id;
    }
    on_task_update(task.clone());

    let mut buf = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
    let outcome = run_streaming_upload_loop(
        stream,
        opts.local_path,
        &mut file,
        &mut task,
        UploadLoopFlow {
            cancel_flag: opts.cancel_flag,
            paused: opts.paused,
            pause_notify: opts.pause_notify,
        },
        &mut buf,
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

/// 上传分块循环借用的取消与暂停控制引用集合。
struct UploadLoopFlow<'a> {
    cancel_flag: &'a AtomicBool,
    paused: &'a AtomicBool,
    pause_notify: &'a Notify,
}

/// 在分块循环间响应合作式暂停与取消：每次检查暂停/取消标志前先注册并 `enable()` `Notify` 等待者，
/// 彻底消除 `resume_transfer` / `cancel_transfer` 落在状态读取与 `.await` 之间导致的永久唤醒丢失死锁。
pub async fn wait_if_paused<F>(
    task: &mut TransferTask,
    cancel_flag: &AtomicBool,
    paused: &AtomicBool,
    pause_notify: &Notify,
    on_task_update: &mut F,
) where
    F: FnMut(TransferTask),
{
    let mut marked_paused = task.state == TransferState::Paused;
    loop {
        let notified = pause_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        if !paused.load(Ordering::Acquire) {
            break;
        }
        if !marked_paused && task.state == TransferState::InProgress {
            let _ = task.transition_to(TransferState::Paused, Utc::now());
            on_task_update(task.clone());
            marked_paused = true;
        }
        notified.await;
    }
    if !cancel_flag.load(Ordering::Acquire) && task.state == TransferState::Paused {
        let _ = task.transition_to(TransferState::InProgress, Utc::now());
        on_task_update(task.clone());
    }
}

/// 当发生断点续传（`resume_offset > 0`）时，在后台并发计算完整本地文件的 BLAKE3 摘要。
async fn compute_full_file_blake3(path: PathBuf) -> Result<[u8; 32], AppError> {
    let mut reader = tokio::fs::File::open(&path).await.map_err(|err| {
        AppError::Storage(format!(
            "Failed to open the resume source file to compute the checksum: {err}"
        ))
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut scratch = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
    loop {
        let n = reader.read(&mut scratch).await.map_err(|err| {
            AppError::Storage(format!(
                "Failed to read the resume source file to compute the checksum: {err}"
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&scratch[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// 执行流式上传协议状态机（0ms `Offer` → `Accept` → 64 KiB `Chunk` 边发边算 BLAKE3 → `Complete` → `Ack`）。
async fn run_streaming_upload_loop<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file: &mut tokio::fs::File,
    task: &mut TransferTask,
    flow: UploadLoopFlow<'_>,
    buf: &mut [u8],
    on_task_update: &mut F,
) -> Result<(), AppError>
where
    F: FnMut(TransferTask),
{
    let task_id = task.id;
    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: task_id,
            file_name: task.file_name.clone(),
            remote_path: task.remote_path.clone(),
            total_bytes: task.total_bytes,
            chunk_size: task.chunk_size,
            blake3_hash: [0u8; 32],
        }))
        .await?;

    let resume_offset = match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        })) if transfer_id == task_id => resume_offset.min(task.total_bytes),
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
    on_task_update(task.clone());

    file.seek(SeekFrom::Start(resume_offset))
        .await
        .map_err(|err| {
            AppError::Storage(format!("Failed to seek to the file resume offset: {err}"))
        })?;

    let bg_hash_task = if resume_offset > 0 {
        Some(tokio::spawn(compute_full_file_blake3(
            local_path.to_path_buf(),
        )))
    } else {
        None
    };
    let mut inline_hasher = (resume_offset == 0).then(blake3::Hasher::new);

    let mut offset = resume_offset;
    while offset < task.total_bytes {
        wait_if_paused(
            task,
            flow.cancel_flag,
            flow.paused,
            flow.pause_notify,
            on_task_update,
        )
        .await;
        if flow.cancel_flag.load(Ordering::Acquire) {
            if let Some(handle) = bg_hash_task {
                handle.abort();
            }
            let reason = "The user cancelled the file transfer".to_owned();
            let _ = stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id: task_id,
                    reason: reason.clone(),
                }))
                .await;
            return Err(AppError::Cancelled(reason));
        }
        let remaining = (task.total_bytes - offset).min(buf.len() as u64) as usize;
        let read_n = file.read(&mut buf[..remaining]).await.map_err(|err| {
            AppError::Storage(format!(
                "Failed to read a chunk of the file to upload: {err}"
            ))
        })?;
        if read_n == 0 {
            if let Some(handle) = bg_hash_task {
                handle.abort();
            }
            return Err(AppError::Storage(
                "The file to upload was truncated during sending; the transfer was aborted"
                    .to_owned(),
            ));
        }
        if let Some(hasher) = inline_hasher.as_mut() {
            hasher.update(&buf[..read_n]);
        }
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: task_id,
                offset,
                data: buf[..read_n].to_vec(),
            }))
            .await?;
        offset = offset.saturating_add(read_n as u64);
        task.record_progress(offset, Utc::now())?;
        on_task_update(task.clone());
    }

    let blake3_hash = match (inline_hasher, bg_hash_task) {
        (Some(hasher), _) => *hasher.finalize().as_bytes(),
        (None, Some(handle)) => handle.await.map_err(|err| {
            AppError::Internal(format!(
                "The background BLAKE3 computation task terminated abnormally: {err}"
            ))
        })??,
        (None, None) => *blake3::Hasher::new().finalize().as_bytes(),
    };

    task.expected_blake3 = Some(blake3_hash);
    task.transition_to(TransferState::Verifying, Utc::now())?;
    on_task_update(task.clone());

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: task_id,
            blake3_hash,
        }))
        .await?;

    match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset,
        })) if transfer_id == task_id && next_offset >= task.total_bytes => {
            task.finish_verification(blake3_hash, Utc::now())?;
            on_task_update(task.clone());
            Ok(())
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            Err(AppError::Transport(format!(
                "The peer BLAKE3 check failed and the file was rejected: {reason}"
            )))
        }
        other => Err(AppError::Transport(format!(
            "Waiting for the file completion confirmation received an unexpected frame: {other:?}"
        ))),
    }
}
