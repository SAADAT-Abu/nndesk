//! 桌面内嵌被控端 `.nndesk.part` 断点续传前缀校验与失败上传收尾子模块（拆离自 `host_file_transfer_io.rs`）。
//!
//! @author kongweiguang

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
};

use nndesk_application::AppError;
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};
use tokio_util::sync::CancellationToken;

use crate::host_bulk::STREAMING_FILE_CHUNK_BYTES;

/// 统一收尾失败或中断的上传流：按需冲刷保留 `.part` 供断点续传，或清理损坏临时文件。
pub(super) async fn finalize_failed_upload(
    mut writer: BufWriter<File>,
    part_path: &Path,
    keep_part: bool,
    err: AppError,
) -> Result<PathBuf, AppError> {
    if keep_part {
        let _ = writer.flush().await;
    }
    drop(writer);
    if !keep_part {
        let _ = tokio::fs::remove_file(part_path).await;
    }
    Err(err)
}

/// 准备 `.{transfer_id}.nndesk.part` 临时文件：存在有效前缀时按 64 KiB 重算前缀 BLAKE3 并定位到末尾实现断点续传。
pub(super) async fn prepare_part_file_for_resume(
    part_path: &Path,
    total_bytes: u64,
    cancel: &CancellationToken,
) -> Result<(File, u64, blake3::Hasher), AppError> {
    let mut hasher = blake3::Hasher::new();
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
        hasher = blake3::Hasher::new();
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
