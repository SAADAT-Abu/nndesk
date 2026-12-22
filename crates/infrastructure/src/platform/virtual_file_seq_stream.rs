//! 平台无关的顺序只读虚拟文件流状态机（`SequentialVirtualFileStream`）。
//!
//! 设计约束：
//! - 严格按 `DEFAULT_VIRTUAL_FILE_CHUNK_BYTES`（64 KiB）分块向上游拉流；
//! - 兼容消费端在首读前执行 `Seek(0, STREAM_SEEK_END)` 后紧跟 `Seek(0, STREAM_SEEK_SET)` 的流大小探测序列；
//! - 通过独立无锁 `VirtualFileCancelSignal` 保证提前释放或取消时 0ms 幂等通知上游停止发送。
//!
//! @author kongweiguang

use std::{fmt, sync::Arc};

use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileCancelSignal, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualFileError,
};

/// 顺序只读流定位基准（对应 COM `STREAM_SEEK` 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualSeekOrigin {
    Start,
    Current,
    End,
}

/// 顺序只读虚拟文件流的显式生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualStreamState {
    Open,
    Eof,
    Cancelled,
    Failed,
}

/// 平台无关的顺序只读虚拟文件流状态机（含首读前 `Seek(0, END) -> Seek(0, SET)` 大小探测兼容）。
pub struct SequentialVirtualFileStream {
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_signal: Arc<VirtualFileCancelSignal>,
    chunk_size: usize,
    delivered_offset: u64,
    upstream_offset: u64,
    at_end_size_probe: bool,
    stash: Vec<u8>,
    stash_pos: usize,
    state: VirtualStreamState,
}

impl fmt::Debug for SequentialVirtualFileStream {
    /// 输出虚拟文件顺序流的关键诊断摘要（不含分块暂存字节内容）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SequentialVirtualFileStream")
            .field("file_index", &self.file_index)
            .field("name", &self.descriptor.name)
            .field("declared_size", &self.descriptor.size)
            .field("delivered_offset", &self.delivered_offset)
            .field("state", &self.state)
            .finish()
    }
}

impl SequentialVirtualFileStream {
    /// 使用默认 64 KiB 拉流分块上限构造顺序只读流状态机。
    pub fn new(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Self {
        Self::with_chunk_size(
            file_index,
            descriptor,
            source,
            DEFAULT_VIRTUAL_FILE_CHUNK_BYTES,
        )
    }

    /// 使用自定义分块上限构造顺序只读流；0 字节文件直接进入 `Eof` 避免释放误报取消。
    pub fn with_chunk_size(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
        chunk_size: usize,
    ) -> Self {
        let is_empty = descriptor.size == 0;
        let cancel_signal = VirtualFileCancelSignal::new(file_index, is_empty, Arc::clone(&source));
        Self {
            file_index,
            descriptor,
            source,
            cancel_signal,
            chunk_size: chunk_size.max(1),
            delivered_offset: 0,
            upstream_offset: 0,
            at_end_size_probe: false,
            stash: Vec::new(),
            stash_pos: 0,
            state: if is_empty {
                VirtualStreamState::Eof
            } else {
                VirtualStreamState::Open
            },
        }
    }

    /// 返回与当前流绑定的无锁解耦取消信号器句柄。
    pub fn cancel_signal(&self) -> Arc<VirtualFileCancelSignal> {
        Arc::clone(&self.cancel_signal)
    }

    /// 返回当前流对应的文件索引。
    pub fn file_index(&self) -> usize {
        self.file_index
    }

    /// 返回虚拟文件元数据引用。
    pub fn descriptor(&self) -> &VirtualFileDescriptor {
        &self.descriptor
    }

    /// 返回元数据声明的文件总字节数。
    pub fn declared_size(&self) -> u64 {
        self.descriptor.size
    }

    /// 返回当前逻辑字节位置（首读前处于 `Seek(0, END)` 大小探测态时返回声明长度）。
    pub fn position(&self) -> u64 {
        if self.at_end_size_probe {
            self.descriptor.size
        } else {
            self.delivered_offset
        }
    }

    /// 返回流当前所处生命周期状态。
    pub fn state(&self) -> VirtualStreamState {
        if self.cancel_signal.is_cancelled() && self.state != VirtualStreamState::Eof {
            VirtualStreamState::Cancelled
        } else {
            self.state
        }
    }

    /// 顺序读取数据填充 `dst`，返回实际写入字节数（`0` 表示正常 EOF 或处于首读前末尾探测位置）。
    pub fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, VirtualFileError> {
        if self.cancel_signal.is_cancelled() && self.state != VirtualStreamState::Eof {
            self.state = VirtualStreamState::Cancelled;
        }
        match self.state {
            VirtualStreamState::Cancelled => {
                return Err(VirtualFileError::Cancelled {
                    file_index: self.file_index,
                });
            }
            VirtualStreamState::Failed => {
                return Err(VirtualFileError::RemoteIo {
                    file_index: self.file_index,
                    reason: "The virtual file stream entered a failed terminal state due to an earlier error".to_string(),
                });
            }
            VirtualStreamState::Eof => return Ok(0),
            VirtualStreamState::Open => {}
        }
        if dst.is_empty() || self.at_end_size_probe {
            return Ok(0);
        }

        let mut written = 0usize;
        while written < dst.len() {
            if self.cancel_signal.is_cancelled() {
                self.state = VirtualStreamState::Cancelled;
                return Err(VirtualFileError::Cancelled {
                    file_index: self.file_index,
                });
            }
            if self.stash_pos < self.stash.len() {
                let to_copy = (self.stash.len() - self.stash_pos).min(dst.len() - written);
                dst[written..written + to_copy]
                    .copy_from_slice(&self.stash[self.stash_pos..self.stash_pos + to_copy]);
                self.stash_pos += to_copy;
                written += to_copy;
                self.delivered_offset = self.delivered_offset.saturating_add(to_copy as u64);
                if self.stash_pos == self.stash.len() {
                    self.stash.clear();
                    self.stash_pos = 0;
                }
                if self.delivered_offset >= self.descriptor.size {
                    self.state = VirtualStreamState::Eof;
                    self.cancel_signal.mark_eof();
                    break;
                }
                continue;
            }
            if self.upstream_offset >= self.descriptor.size {
                self.state = VirtualStreamState::Eof;
                self.cancel_signal.mark_eof();
                break;
            }

            let request_len =
                (self.descriptor.size - self.upstream_offset).min(self.chunk_size as u64) as usize;
            let chunk =
                match self
                    .source
                    .read_chunk(self.file_index, self.upstream_offset, request_len)
                {
                    Ok(bytes) => bytes,
                    Err(err @ VirtualFileError::Cancelled { .. }) => {
                        self.state = VirtualStreamState::Cancelled;
                        self.cancel_signal.trigger();
                        return Err(err);
                    }
                    Err(err) => {
                        self.state = VirtualStreamState::Failed;
                        return Err(err);
                    }
                };

            if chunk.is_empty() {
                self.state = VirtualStreamState::Failed;
                return Err(VirtualFileError::UnexpectedEof {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: self.upstream_offset,
                });
            }
            let next_upstream = self.upstream_offset.saturating_add(chunk.len() as u64);
            if next_upstream > self.descriptor.size {
                self.state = VirtualStreamState::Failed;
                return Err(VirtualFileError::SizeOverflow {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: next_upstream,
                });
            }
            self.upstream_offset = next_upstream;
            self.stash = chunk;
            self.stash_pos = 0;
        }

        if self.delivered_offset >= self.descriptor.size {
            self.state = VirtualStreamState::Eof;
            self.cancel_signal.mark_eof();
        }
        Ok(written)
    }

    /// 只读查询当前位置（保持既有不可变接口向后兼容）。
    pub fn seek_query(
        &self,
        origin: VirtualSeekOrigin,
        offset: i64,
    ) -> Result<u64, VirtualFileError> {
        let current = self.position();
        let allowed = match origin {
            VirtualSeekOrigin::Current => offset == 0,
            VirtualSeekOrigin::Start => offset >= 0 && (offset as u64) == current,
            VirtualSeekOrigin::End => offset == 0 && current == self.descriptor.size,
        };
        if allowed {
            Ok(current)
        } else {
            Err(VirtualFileError::UnsupportedSeek {
                file_index: self.file_index,
                current_offset: current,
                requested_offset: offset,
            })
        }
    }

    /// 处理流定位请求：除查询当前位置外，兼容消费端在首读前（`delivered_offset == 0`）执行
    /// `Seek(0, STREAM_SEEK_END)` 探测总大小后再 `Seek(0, STREAM_SEEK_SET)` 回到起点顺序读取。
    pub fn seek(
        &mut self,
        origin: VirtualSeekOrigin,
        offset: i64,
    ) -> Result<u64, VirtualFileError> {
        if self.delivered_offset == 0 && self.upstream_offset == 0 {
            match (origin, offset) {
                (VirtualSeekOrigin::End, 0) => {
                    self.at_end_size_probe = true;
                    return Ok(self.descriptor.size);
                }
                (VirtualSeekOrigin::Start, 0) => {
                    self.at_end_size_probe = false;
                    return Ok(0);
                }
                (VirtualSeekOrigin::Current, 0) => {
                    return Ok(self.position());
                }
                _ => {}
            }
        }
        self.seek_query(origin, offset)
    }

    /// 显式取消当前虚拟文件流并无锁幂等通知上游数据源停止传输。
    pub fn cancel(&mut self) {
        if self.state == VirtualStreamState::Eof {
            return;
        }
        self.state = VirtualStreamState::Cancelled;
        self.stash.clear();
        self.stash_pos = 0;
        self.cancel_signal.trigger();
    }
}

impl Drop for SequentialVirtualFileStream {
    /// 流尚未到达 EOF 即释放时，自动触发无锁幂等 `cancel`。
    fn drop(&mut self) {
        if self.state == VirtualStreamState::Open {
            self.cancel_signal.trigger();
        }
    }
}
