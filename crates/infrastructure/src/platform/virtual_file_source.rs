//! 跨机虚拟文件按需拉流平台无关核心：提供虚拟文件/目录元数据描述、防路径穿越净化重导出、
//! 与读取互斥锁解耦的无锁取消信号器 `VirtualFileCancelSignal`、上层拉流端口 Trait 及顺序流状态机。
//!
//! 设计约束：
//! - 本模块位于 `nndesk-infrastructure`，严禁反向依赖 `nndesk-protocol` / `transport` / `media` / `ui`；
//! - 单次向上游拉流严格按 `DEFAULT_VIRTUAL_FILE_CHUNK_BYTES`（64 KiB）分块，零临时目录落盘；
//! - 兼容消费端在首读前执行 `Seek(0, STREAM_SEEK_END)` 后紧跟 `Seek(0, STREAM_SEEK_SET)` 的流大小探测习惯；
//! - `VirtualFileCancelSignal` 仅依赖原子位，允许 `IStream::Drop`、`EndOperation(E_ABORT)` 或会话断连在不等待
//!   阻塞 `read_chunk` 锁的前提下 0ms 触发 `source.cancel(file_index)`。
//!
//! @author kongweiguang

#[path = "virtual_file_promise_cache.rs"]
pub mod promise_cache;
#[path = "virtual_file_sanitize.rs"]
mod virtual_file_sanitize;
#[path = "virtual_file_seq_stream.rs"]
mod virtual_file_seq_stream;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use thiserror::Error;
pub use virtual_file_sanitize::{
    DIRECTORY_MIME_MARKER, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS, VirtualClipboardWriteGuard,
    WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT, is_own_virtual_clipboard_sequence,
    is_placing_virtual_clipboard, is_virtual_clipboard_origin_format,
    record_virtual_clipboard_sequence, sanitize_virtual_file_name,
    sanitize_virtual_relative_descriptor_path, validate_virtual_file_descriptors,
};
pub use virtual_file_seq_stream::{
    SequentialVirtualFileStream, VirtualSeekOrigin, VirtualStreamState,
};

use crate::error::InfraError;

/// 跨机虚拟文件按需拉流的默认分块大小（64 KiB），与传输层背压窗口和原生拷贝进度粒度对齐。
pub const DEFAULT_VIRTUAL_FILE_CHUNK_BYTES: usize = 64 * 1024;

/// 虚拟文件按需拉流与本地承诺落盘的强类型错误枚举。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VirtualFileError {
    /// 文件名非法、为空或包含路径穿越成分。
    #[error("Invalid virtual file name ({raw}): {reason}")]
    InvalidFileName { raw: String, reason: String },
    /// 请求的文件索引超出当前批次范围。
    #[error("Virtual file index out of range: {file_index} (total {total_files})")]
    InvalidFileIndex {
        file_index: usize,
        total_files: usize,
    },
    /// 顺序流不支持非当前位置的随机定位或乱序偏移。
    #[error(
        "The virtual file does not support this seek request (file #{file_index}, current position {current_offset}, requested position {requested_offset})"
    )]
    UnsupportedSeek {
        file_index: usize,
        current_offset: u64,
        requested_offset: i64,
    },
    /// 传输已被本地用户（资源管理器/访达取消）或远端主动中止。
    #[error("The virtual file transfer was cancelled (file #{file_index})")]
    Cancelled { file_index: usize },
    /// 等待远端数据分块超时。
    #[error("Virtual file stream pull timed out (file #{file_index}): {reason}")]
    TimedOut { file_index: usize, reason: String },
    /// 底层拉流通道已断开，无法继续拉取后续分块。
    #[error("Virtual file stream pull channel disconnected (file #{file_index}): {reason}")]
    Disconnected { file_index: usize, reason: String },
    /// 远端文件读取失败或校验异常。
    #[error("Virtual file remote read failed (file #{file_index}): {reason}")]
    RemoteIo { file_index: usize, reason: String },
    /// 上游返回字节总量超过元数据声明的文件大小，拒绝无限写入。
    #[error(
        "Virtual file data exceeds the declared size (file #{file_index}, declared {declared} bytes, reached {actual} bytes)"
    )]
    SizeOverflow {
        file_index: usize,
        declared: u64,
        actual: u64,
    },
    /// 上游在未达到声明大小前提前返回空分块，防止静默产出截断损坏文件。
    #[error(
        "Virtual file ended early (file #{file_index}, declared {declared} bytes, only received {actual} bytes)"
    )]
    UnexpectedEof {
        file_index: usize,
        declared: u64,
        actual: u64,
    },
    /// 本地目录校验、`.part` 写入或原子重命名失败。
    #[error("Virtual file local I/O failed ({context}): {reason}")]
    LocalIo {
        context: &'static str,
        reason: String,
    },
}

impl From<VirtualFileError> for InfraError {
    /// 将虚拟文件错误统一转换为基础设施层 `InfraError`。
    fn from(error: VirtualFileError) -> Self {
        match error {
            VirtualFileError::InvalidFileName { .. }
            | VirtualFileError::InvalidFileIndex { .. } => {
                InfraError::invalid_input("virtual_file", error.to_string())
            }
            VirtualFileError::LocalIo { context, reason } => {
                InfraError::storage_io(context, std::io::Error::other(reason))
            }
            other => InfraError::Clipboard {
                reason: other.to_string(),
            },
        }
    }
}

/// 单个待投放虚拟文件或文件夹（含空目录）的元数据描述符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualFileDescriptor {
    /// 已经过防路径穿越净化的单级文件名或安全相对路径。
    pub name: String,
    /// 普通文件声明的精确字节长度；文件夹恒为 `0`。
    pub size: u64,
    /// 可选的最近修改时间（Unix 纪元秒），用于填充 `FILEDESCRIPTORW::ftLastWriteTime`。
    pub modified_unix_secs: Option<u64>,
    /// 可选的 MIME 类型提示（文件夹固定为 `DIRECTORY_MIME_MARKER = "inode/directory"`）。
    pub mime_type: Option<String>,
}

impl VirtualFileDescriptor {
    /// 构造顶层单级虚拟文件描述符并立即执行防路径穿越校验。
    pub fn new(raw_name: impl AsRef<str>, size: u64) -> Result<Self, VirtualFileError> {
        Ok(Self {
            name: sanitize_virtual_file_name(raw_name.as_ref())?,
            size,
            modified_unix_secs: None,
            mime_type: None,
        })
    }

    /// 构造目录树子路径下的普通虚拟文件描述符（如 `project/src/main.rs`）。
    pub fn new_relative_file(
        raw_relative_path: impl AsRef<str>,
        size: u64,
    ) -> Result<Self, VirtualFileError> {
        Ok(Self {
            name: sanitize_virtual_relative_descriptor_path(raw_relative_path.as_ref(), '\\')?,
            size,
            modified_unix_secs: None,
            mime_type: None,
        })
    }

    /// 构造虚拟文件夹描述符（支持空目录，Windows 下自动映射 `FILE_ATTRIBUTE_DIRECTORY`）。
    pub fn new_directory(raw_relative_path: impl AsRef<str>) -> Result<Self, VirtualFileError> {
        Ok(Self {
            name: sanitize_virtual_relative_descriptor_path(raw_relative_path.as_ref(), '\\')?,
            size: 0,
            modified_unix_secs: None,
            mime_type: Some(DIRECTORY_MIME_MARKER.to_owned()),
        })
    }

    /// 判断当前描述符是否表示文件夹（含空目录）。
    pub fn is_directory(&self) -> bool {
        self.mime_type
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(DIRECTORY_MIME_MARKER))
    }

    /// 附加可选的最近修改时间戳（Unix 秒）。
    pub fn with_modified_unix_secs(mut self, unix_secs: u64) -> Self {
        self.modified_unix_secs = Some(unix_secs);
        self
    }

    /// 附加可选的 MIME 类型提示。
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        let trimmed = mime_type.into().trim().to_string();
        if !trimmed.is_empty() {
            self.mime_type = Some(trimmed);
        }
        self
    }
}

/// 虚拟文件按需拉流数据源 Trait：由上层组合根实现并通过通道桥接至 Plane 3 远端文件拉取。
pub trait VirtualFileChunkSource: Send + Sync {
    /// 按需同步拉取 `file_index` 对应文件在 `offset` 处至多 `max_len` 字节数据；空切片表示 EOF。
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError>;

    /// 幂等通知上游中止指定虚拟文件的远端拉流并释放对应带宽/句柄。
    fn cancel(&self, file_index: usize);
}

/// 与 `Read` 互斥锁彻底解耦的无锁幂等取消信号器。
///
/// 设计原因：当工作线程阻塞在 `source.read_chunk` 时，外部线程（Explorer 点击取消触发 `EndOperation(E_ABORT)`、
/// `IStream::Drop` 或远控会话断开）无需抢占任何互斥锁即可 0ms 调用 `trigger()` 唤醒 `source.cancel(file_index)`。
pub struct VirtualFileCancelSignal {
    file_index: usize,
    source: Arc<dyn VirtualFileChunkSource>,
    cancelled: AtomicBool,
    notified: AtomicBool,
    reached_eof: AtomicBool,
}

impl VirtualFileCancelSignal {
    /// 创建绑定至指定文件索引与数据源的无锁取消信号器。
    pub fn new(
        file_index: usize,
        initially_eof: bool,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Arc<Self> {
        Arc::new(Self {
            file_index,
            source,
            cancelled: AtomicBool::new(false),
            notified: AtomicBool::new(false),
            reached_eof: AtomicBool::new(initially_eof),
        })
    }

    /// 返回是否已被触发取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// 标记对应文件流已正常读满 EOF，后续释放对象时不再补发取消信号。
    pub fn mark_eof(&self) {
        self.reached_eof.store(true, Ordering::Release);
    }

    /// 0ms 无锁触发幂等取消：若尚未到达 EOF，立即置位取消并仅调用一次 `source.cancel(file_index)`。
    pub fn trigger(&self) {
        if self.reached_eof.load(Ordering::Acquire) {
            return;
        }
        self.cancelled.store(true, Ordering::Release);
        if !self.notified.swap(true, Ordering::AcqRel) {
            self.source.cancel(self.file_index);
        }
    }
}
