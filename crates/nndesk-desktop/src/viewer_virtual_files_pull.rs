//! Plane 3 虚拟文件按需分块拉流游标、BLAKE3 在线完整性校验与无锁解耦取消注册表子模块。
//!
//! 设计原因与约束：
//! - **取消发送权与读游标彻底解耦**：`ActiveFilePullCursor` 仅负责维护顺序分块缓冲区与在线 `BLAKE3` 哈希状态，
//!   底层双向流升级为 `Arc<dyn BulkStream>` 并同步登记至 `FileCancelSlot`。即便工作线程已 `.take()` 读游标并阻塞在
//!   `stream.recv_frame().await`，并发调用 `cancel(file_index)` 仍能 `0ms` 从 `FileCancelSlot` 取得流句柄，
//!   在独立写半部发出唯一一条 `FileTransferFrame::Cancel` 并关闭子流；
//! - **全阶段无死角覆盖**：从 `open_bulk_stream` 发出 `DownloadRequest` 等待 `Offer` 握手期，到 `Accept` 后分块传输期，
//!   再到读间空闲驻留期，任意时刻触发取消均保证幂等送达。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    BulkChannelKind,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::platform::virtual_file_source::VirtualFileError;
use nndesk_protocol::{BulkFrame, FileTransferFrame};

/// 与顺序读游标解耦的活跃 Plane 3 子流取消句柄。
#[derive(Clone)]
pub(super) struct ActiveStreamCancelHandle {
    pub(super) stream_epoch: u64,
    pub(super) stream: Arc<dyn BulkStream>,
    pub(super) transfer_id: TransferId,
}

#[derive(Default)]
struct FileCancelSlotInner {
    cancelled: bool,
    next_epoch: u64,
    active: Option<ActiveStreamCancelHandle>,
    dispatched_cancel_epoch: Option<u64>,
}

/// 单个虚拟文件槽位的子流取消注册表（锁内仅执行 O(1) 指针拷贝与状态翻转，绝不跨 `.await` 持锁）。
#[derive(Default)]
pub(super) struct FileCancelSlot {
    inner: Mutex<FileCancelSlotInner>,
}

impl FileCancelSlot {
    /// 创建初始未取消的槽位注册表。
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 在打开 Plane 3 子流后立即登记初始请求 `transfer_id`；若此前已取消则返回 `None` 供调用方立即关流中止。
    pub(super) fn register_opened_stream(
        &self,
        stream: Arc<dyn BulkStream>,
        initial_transfer_id: TransferId,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.cancelled {
            return None;
        }
        guard.next_epoch = guard.next_epoch.saturating_add(1);
        let epoch = guard.next_epoch;
        guard.active = Some(ActiveStreamCancelHandle {
            stream_epoch: epoch,
            stream,
            transfer_id: initial_transfer_id,
        });
        Some(epoch)
    }

    /// 收到对端 `Offer` 后将注册槽内的 `transfer_id` 升级为对端分配的权威 `offer_id`；若中途已取消则返回 `false`。
    pub(super) fn bind_offer_transfer_id(&self, epoch: u64, offer_id: TransferId) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.cancelled {
            return false;
        }
        if let Some(ref mut active) = guard.active
            && active.stream_epoch == epoch
        {
            active.transfer_id = offer_id;
        }
        true
    }

    /// 原子置位取消标志并幂等取出尚未派发过 `Cancel` 帧的活跃流句柄（重复调用严格返回 `None`）。
    pub(super) fn mark_cancelled_and_take(&self) -> Option<ActiveStreamCancelHandle> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.cancelled = true;
        let handle = guard.active.take()?;
        if guard.dispatched_cancel_epoch == Some(handle.stream_epoch) {
            return None;
        }
        guard.dispatched_cancel_epoch = Some(handle.stream_epoch);
        Some(handle)
    }

    /// 当拉流超时需中止当前代数子流（但不永久锁死文件取消态）时，取出当前活跃句柄以便回收对端读盘任务。
    pub(super) fn take_active_for_abort(&self) -> Option<ActiveStreamCancelHandle> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let handle = guard.active.take()?;
        if guard.dispatched_cancel_epoch == Some(handle.stream_epoch) {
            return None;
        }
        guard.dispatched_cancel_epoch = Some(handle.stream_epoch);
        Some(handle)
    }

    /// 在子流正常读至 `EOF`、完整性校验拒绝或因 `Seek` 重建关闭后，按代数清理注册槽防止句柄滞留。
    pub(super) fn retire_stream_epoch(&self, epoch: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .active
            .as_ref()
            .is_some_and(|active| active.stream_epoch == epoch)
        {
            guard.active = None;
        }
    }
}

/// 单文件顺序分块拉流游标（仅在无在途 `read_chunk` 时缓存在互斥槽中，与 `FileCancelSlot` 物理分离）。
pub(super) struct ActiveFilePullCursor {
    pub(super) stream_epoch: u64,
    pub(super) stream: Arc<dyn BulkStream>,
    pub(super) transfer_id: TransferId,
    pub(super) declared_total_bytes: u64,
    pub(super) received_end_offset: u64,
    pub(super) inline_hasher: Option<blake3::Hasher>,
    pub(super) next_offset: u64,
    pub(super) pending_buf: Vec<u8>,
    pub(super) pending_pos: usize,
    pub(super) eof_reached: bool,
}

/// 在指定字节偏移处打开新的 Plane 3 `FileTransfer` 下载子流并完成 `DownloadRequest -> Offer -> Accept` 握手。
pub(super) async fn open_pull_cursor_at(
    transport: Arc<dyn PeerTransport>,
    cancel_slot: &FileCancelSlot,
    file_index: usize,
    remote_path: String,
    expected_size_bytes: u64,
    offset: u64,
) -> Result<ActiveFilePullCursor, VirtualFileError> {
    let raw_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })?;
    let stream: Arc<dyn BulkStream> = Arc::from(raw_stream);
    let req_id = TransferId::default();
    let Some(stream_epoch) = cancel_slot.register_opened_stream(Arc::clone(&stream), req_id) else {
        let _ = stream.close().await;
        return Err(VirtualFileError::Cancelled { file_index });
    };

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: req_id,
                remote_path,
                resume_offset: offset,
            },
        ))
        .await
    {
        cancel_slot.retire_stream_epoch(stream_epoch);
        return Err(VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        });
    }

    let first_reply = match stream.recv_frame().await {
        Ok(reply) => reply,
        Err(err) => {
            cancel_slot.retire_stream_epoch(stream_epoch);
            return Err(VirtualFileError::Disconnected {
                file_index,
                reason: err.to_string(),
            });
        }
    };

    let (offer_id, declared_total_bytes) = match first_reply {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            total_bytes,
            ..
        })) => (transfer_id, total_bytes),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            cancel_slot.retire_stream_epoch(stream_epoch);
            return Err(VirtualFileError::RemoteIo { file_index, reason });
        }
        other => {
            cancel_slot.retire_stream_epoch(stream_epoch);
            return Err(VirtualFileError::RemoteIo {
                file_index,
                reason: format!("The download handshake expected an Offer, got {other:?}"),
            });
        }
    };

    if !cancel_slot.bind_offer_transfer_id(stream_epoch, offer_id) {
        return Err(VirtualFileError::Cancelled { file_index });
    }

    if expected_size_bytes > 0 && declared_total_bytes != expected_size_bytes {
        cancel_slot.retire_stream_epoch(stream_epoch);
        let _ = stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                transfer_id: offer_id,
                reason: "The remote file size changed after copying".to_owned(),
            }))
            .await;
        let _ = stream.close().await;
        return Err(VirtualFileError::RemoteIo {
            file_index,
            reason: format!(
                "The remote file size changed after copying (declared {expected_size_bytes} bytes, now {declared_total_bytes} bytes); aborted to keep the integrity check valid"
            ),
        });
    }

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: offer_id,
            resume_offset: offset,
        }))
        .await
    {
        cancel_slot.retire_stream_epoch(stream_epoch);
        return Err(VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        });
    }

    Ok(ActiveFilePullCursor {
        stream_epoch,
        stream,
        transfer_id: offer_id,
        declared_total_bytes,
        received_end_offset: offset,
        inline_hasher: (offset == 0).then(blake3::Hasher::new),
        next_offset: offset,
        pending_buf: Vec::new(),
        pending_pos: 0,
        eof_reached: false,
    })
}

/// 校验尾包 `FileTransferFrame::Complete` 的总字节数与全量 `BLAKE3` 摘要，完成后发送 `Ack` 并关闭子流。
async fn verify_complete_frame(
    cursor: &mut ActiveFilePullCursor,
    cancel_slot: &FileCancelSlot,
    file_index: usize,
    transfer_id: TransferId,
    blake3_hash: [u8; 32],
) -> Result<(), VirtualFileError> {
    cancel_slot.retire_stream_epoch(cursor.stream_epoch);
    if cursor.received_end_offset != cursor.declared_total_bytes {
        let _ = cursor.stream.close().await;
        return Err(VirtualFileError::RemoteIo {
            file_index,
            reason: format!(
                "Incomplete remote file bytes (expected {}, got {})",
                cursor.declared_total_bytes, cursor.received_end_offset
            ),
        });
    }
    if let Some(ref hasher) = cursor.inline_hasher {
        let actual_hash = *hasher.finalize().as_bytes();
        if actual_hash != blake3_hash {
            let reason = "The BLAKE3 integrity check of the remote virtual file did not match; refused to write it to disk".to_owned();
            let _ = cursor
                .stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                    transfer_id,
                    reason: reason.clone(),
                }))
                .await;
            let _ = cursor.stream.close().await;
            return Err(VirtualFileError::RemoteIo { file_index, reason });
        }
    }
    cursor.eof_reached = true;
    let _ = cursor
        .stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset: cursor.received_end_offset,
        }))
        .await;
    let _ = cursor.stream.close().await;
    Ok(())
}

/// 当分块恰好读满声明总长度时，立即消费并验证紧随其后的 `Complete` 尾包，杜绝调用方读满即停跳过哈希校验。
async fn consume_expected_complete(
    cursor: &mut ActiveFilePullCursor,
    cancel_slot: &FileCancelSlot,
    file_index: usize,
) -> Result<(), VirtualFileError> {
    match cursor
        .stream
        .recv_frame()
        .await
        .map_err(|err| VirtualFileError::Disconnected {
            file_index,
            reason: err.to_string(),
        })? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id,
            blake3_hash,
        })) if transfer_id == cursor.transfer_id => {
            verify_complete_frame(cursor, cancel_slot, file_index, transfer_id, blake3_hash).await
        }
        Some(BulkFrame::FileTransfer(
            FileTransferFrame::Reject { reason, .. } | FileTransferFrame::Cancel { reason, .. },
        )) => {
            cancel_slot.retire_stream_epoch(cursor.stream_epoch);
            let _ = cursor.stream.close().await;
            Err(VirtualFileError::RemoteIo { file_index, reason })
        }
        None => {
            cancel_slot.retire_stream_epoch(cursor.stream_epoch);
            Err(VirtualFileError::Disconnected {
                file_index,
                reason: "The remote disconnected the file transfer substream before the final chunk check".to_owned(),
            })
        }
        other => {
            cancel_slot.retire_stream_epoch(cursor.stream_epoch);
            let _ = cursor.stream.close().await;
            Err(VirtualFileError::RemoteIo {
                file_index,
                reason: format!("The final download chunk expected Complete, got {other:?}"),
            })
        }
    }
}

/// 从活跃下载游标读取最多 `cap_len` 字节，并在流尚未结束时返回更新后的游标供后续顺序 `read_chunk` 复用。
pub(super) async fn pull_from_cursor(
    mut cursor: ActiveFilePullCursor,
    cancel_slot: &FileCancelSlot,
    file_index: usize,
    cap_len: usize,
) -> Result<(Vec<u8>, Option<ActiveFilePullCursor>), VirtualFileError> {
    if cursor.pending_pos >= cursor.pending_buf.len() && !cursor.eof_reached {
        cursor.pending_buf.clear();
        cursor.pending_pos = 0;
        match cursor
            .stream
            .recv_frame()
            .await
            .map_err(|err| VirtualFileError::Disconnected {
                file_index,
                reason: err.to_string(),
            })? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) if transfer_id == cursor.transfer_id => {
                if offset != cursor.next_offset {
                    cancel_slot.retire_stream_epoch(cursor.stream_epoch);
                    let _ = cursor.stream.close().await;
                    return Err(VirtualFileError::RemoteIo {
                        file_index,
                        reason: format!(
                            "Received a non-contiguous download chunk (expected offset {}, got {})",
                            cursor.next_offset, offset
                        ),
                    });
                }
                let end = offset.checked_add(data.len() as u64).ok_or_else(|| {
                    VirtualFileError::RemoteIo {
                        file_index,
                        reason: "Download chunk byte offset overflowed".to_owned(),
                    }
                })?;
                if end > cursor.declared_total_bytes {
                    cancel_slot.retire_stream_epoch(cursor.stream_epoch);
                    let _ = cursor.stream.close().await;
                    return Err(VirtualFileError::RemoteIo {
                        file_index,
                        reason: format!(
                            "The download chunk exceeds the declared total length (declared {}, received {})",
                            cursor.declared_total_bytes, end
                        ),
                    });
                }
                if let Some(ref mut hasher) = cursor.inline_hasher {
                    hasher.update(&data);
                }
                cursor.received_end_offset = end;
                cursor.pending_buf = data;
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) if transfer_id == cursor.transfer_id => {
                verify_complete_frame(
                    &mut cursor,
                    cancel_slot,
                    file_index,
                    transfer_id,
                    blake3_hash,
                )
                .await?;
            }
            Some(BulkFrame::FileTransfer(
                FileTransferFrame::Reject { reason, .. } | FileTransferFrame::Cancel { reason, .. },
            )) => {
                cancel_slot.retire_stream_epoch(cursor.stream_epoch);
                let _ = cursor.stream.close().await;
                return Err(VirtualFileError::RemoteIo { file_index, reason });
            }
            None => {
                cancel_slot.retire_stream_epoch(cursor.stream_epoch);
                return Err(VirtualFileError::Disconnected {
                    file_index,
                    reason: "The remote closed the file transfer substream before sending Complete"
                        .to_owned(),
                });
            }
            other => {
                cancel_slot.retire_stream_epoch(cursor.stream_epoch);
                let _ = cursor.stream.close().await;
                return Err(VirtualFileError::RemoteIo {
                    file_index,
                    reason: format!(
                        "The download stream received an unexpected protocol frame: {other:?}"
                    ),
                });
            }
        }
    }

    let available = cursor.pending_buf.len().saturating_sub(cursor.pending_pos);
    if available == 0 {
        cancel_slot.retire_stream_epoch(cursor.stream_epoch);
        return Ok((Vec::new(), None));
    }
    let take = available.min(cap_len);
    let out = cursor.pending_buf[cursor.pending_pos..cursor.pending_pos + take].to_vec();
    cursor.pending_pos += take;
    cursor.next_offset = cursor.next_offset.saturating_add(take as u64);

    if cursor.next_offset >= cursor.declared_total_bytes && !cursor.eof_reached {
        consume_expected_complete(&mut cursor, cancel_slot, file_index).await?;
    }

    let keep = if cursor.eof_reached && cursor.pending_pos >= cursor.pending_buf.len() {
        cancel_slot.retire_stream_epoch(cursor.stream_epoch);
        None
    } else {
        Some(cursor)
    };
    Ok((out, keep))
}
