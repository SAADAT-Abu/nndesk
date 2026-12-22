//! 虚拟文件单级/多级相对路径净化、Windows 保留设备名防护与进程级虚拟剪贴板自回环序号表。
//!
//! 设计约束：
//! - 单级净化 `sanitize_virtual_file_name` 严禁任何 `/` 或 `\`，供顶层文件与单文件承诺落盘使用；
//! - 目录树相对路径净化 `sanitize_virtual_relative_descriptor_path` 支持多级子目录，拒绝 `..`、`.`、盘符 `:`、
//!   前导/尾随分隔符与 Windows 保留设备名，并保证整体不超过 Win32 `FILEDESCRIPTORW` 259 UTF-16 码元上限；
//! - 维护跨平台原子写入深度与最近 16 次虚拟剪贴板挂载序列号环形表，配合私有剪贴板格式
//!   `NNDeskVirtualClipboardOrigin` 从源头阻断 C↔H 双向轮询自回环乒乓风暴。
//!
//! @author kongweiguang

use std::sync::{
    Mutex,
    atomic::{AtomicU32, AtomicUsize, Ordering},
};

use crate::platform::virtual_file_source::{VirtualFileDescriptor, VirtualFileError};

/// Windows `FILEDESCRIPTORW::cFileName` 可容纳的最大 UTF-16 码元数（固定数组 260 扣减 1 位 NUL）。
pub const MAX_VIRTUAL_FILE_NAME_UTF16_UNITS: usize = 259;

/// 标记 `VirtualFileDescriptor` 为文件夹节点（含空目录）的标准 MIME 常量，保持 4 字段结构体完全向后兼容。
pub const DIRECTORY_MIME_MARKER: &str = "inode/directory";

/// Windows `OleSetClipboard` 挂载远端虚拟文件时同步写入的私有自回环标记格式名称。
pub const WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT: &str = "NNDeskVirtualClipboardOrigin";

/// Windows 保留设备名列表（不区分大小写，即使带扩展名如 `CON.txt` 也不可直接创建）。
const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
    "LPT8", "LPT9",
];

const OWN_SEQ_RING_LEN: usize = 16;
static VIRTUAL_CLIP_WRITING_DEPTH: AtomicU32 = AtomicU32::new(0);
static OWN_VIRTUAL_CLIP_SEQS: Mutex<[u64; OWN_SEQ_RING_LEN]> = Mutex::new([0; OWN_SEQ_RING_LEN]);
static OWN_VIRTUAL_CLIP_SEQ_CURSOR: AtomicUsize = AtomicUsize::new(0);

/// 虚拟剪贴板挂载期 RAII 写入守卫：确保并发轮询线程在 `OleSetClipboard` / `NSPasteboard` 写入窗口内立即跳过。
pub struct VirtualClipboardWriteGuard {
    _priv: (),
}

impl VirtualClipboardWriteGuard {
    /// 进入虚拟剪贴板挂载临界窗口。
    pub fn enter() -> Self {
        VIRTUAL_CLIP_WRITING_DEPTH.fetch_add(1, Ordering::SeqCst);
        Self { _priv: () }
    }
}

impl Drop for VirtualClipboardWriteGuard {
    /// 离开虚拟剪贴板挂载临界窗口时递减原子深度计数。
    fn drop(&mut self) {
        VIRTUAL_CLIP_WRITING_DEPTH.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 判断当前进程是否正在向系统剪贴板挂载或撤回虚拟文件对象。
pub fn is_placing_virtual_clipboard() -> bool {
    VIRTUAL_CLIP_WRITING_DEPTH.load(Ordering::SeqCst) > 0
}

/// 记录本进程挂载或撤回虚拟文件后观测到的系统剪贴板序列号（`GetClipboardSequenceNumber` / `changeCount`）。
pub fn record_virtual_clipboard_sequence(seq: u64) {
    if seq == 0 {
        return;
    }
    let idx = OWN_VIRTUAL_CLIP_SEQ_CURSOR.fetch_add(1, Ordering::Relaxed) % OWN_SEQ_RING_LEN;
    if let Ok(mut ring) = OWN_VIRTUAL_CLIP_SEQS.lock() {
        ring[idx] = seq;
    }
}

/// 判断给定剪贴板序列号是否由本进程自身的虚拟文件挂载或撤回动作产生。
pub fn is_own_virtual_clipboard_sequence(seq: u64) -> bool {
    if seq == 0 {
        return false;
    }
    OWN_VIRTUAL_CLIP_SEQS
        .lock()
        .map(|ring| ring.contains(&seq))
        .unwrap_or(false)
}

/// 判断剪贴板格式名是否命中 `NNDeskVirtualClipboardOrigin` 私有自回环标记（忽略大小写）。
pub fn is_virtual_clipboard_origin_format(name: &str) -> bool {
    name.trim()
        .eq_ignore_ascii_case(WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT)
}

/// 净化单级远端虚拟文件名并防路径穿越：拒绝 NUL、`/`、`\`、`.`/`..` 与空名，替换跨平台非法字符、
/// 中性化 Windows 保留设备名并按 259 UTF-16 码元上限保留扩展名截断。
pub fn sanitize_virtual_file_name(raw: &str) -> Result<String, VirtualFileError> {
    if raw.contains('\0') || raw.contains('/') || raw.contains('\\') {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "File names cannot contain NUL or path separators (path traversal protection)"
                .to_string(),
        });
    }
    sanitize_single_segment(raw, raw, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS)
}

/// 校验并净化目录树多级相对路径（如 `project/empty_dir` 或 `project\src\main.rs`），返回以 `sep` 连接的安全相对路径。
///
/// 安全保证：严禁前导/尾随分隔符、空段、`.`、`..`、NUL、控制字符或 Windows 盘符前缀（如 `C:\`）。
pub fn sanitize_virtual_relative_descriptor_path(
    raw: &str,
    sep: char,
) -> Result<String, VirtualFileError> {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.ends_with('/')
        || raw.ends_with('\\')
    {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "Directory tree relative paths cannot be empty, contain NUL, or start/end with a separator".to_string(),
        });
    }

    let raw_segments: Vec<&str> = raw.split(['/', '\\']).collect();
    if let Some(first) = raw_segments.first()
        && first.contains(':')
        && raw_segments.len() > 1
    {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "Directory tree relative paths must not carry a drive letter prefix"
                .to_string(),
        });
    }

    let mut clean_segments = Vec::with_capacity(raw_segments.len());
    for seg in raw_segments {
        if seg.is_empty() || seg.trim() == "." || seg.trim() == ".." {
            return Err(VirtualFileError::InvalidFileName {
                raw: raw.to_string(),
                reason: "Directory tree relative paths cannot contain empty segments or relative traversal segments (. / ..)".to_string(),
            });
        }
        clean_segments.push(sanitize_single_segment(
            seg,
            raw,
            MAX_VIRTUAL_FILE_NAME_UTF16_UNITS,
        )?);
    }

    let mut sep_buf = [0u8; 4];
    let joined = clean_segments.join(sep.encode_utf8(&mut sep_buf));
    if joined.encode_utf16().count() > MAX_VIRTUAL_FILE_NAME_UTF16_UNITS {
        return Err(VirtualFileError::InvalidFileName {
            raw: raw.to_string(),
            reason: "The total directory tree relative path length exceeds the Win32 FILEDESCRIPTORW limit of 259 UTF-16 code units"
                .to_string(),
        });
    }
    Ok(joined)
}

/// 校验并统一净化一批虚拟文件/目录描述符，支持顶层单文件与多级子目录树条目。
pub fn validate_virtual_file_descriptors(
    descriptors: &[VirtualFileDescriptor],
) -> Result<Vec<VirtualFileDescriptor>, VirtualFileError> {
    if descriptors.is_empty() {
        return Err(VirtualFileError::InvalidFileName {
            raw: String::new(),
            reason: "The virtual file list cannot be empty".to_string(),
        });
    }

    descriptors
        .iter()
        .map(|desc| {
            let clean_name = if desc.name.contains('/') || desc.name.contains('\\') {
                sanitize_virtual_relative_descriptor_path(&desc.name, '\\')?
            } else {
                sanitize_virtual_file_name(&desc.name)?
            };
            Ok(VirtualFileDescriptor {
                name: clean_name,
                size: if desc.is_directory() { 0 } else { desc.size },
                modified_unix_secs: desc.modified_unix_secs,
                mime_type: desc.mime_type.clone(),
            })
        })
        .collect()
}

/// 净化单级名称段：替换跨平台非法字符、中性化 Windows 保留设备名并按 UTF-16 上限保扩展名截断。
fn sanitize_single_segment(
    segment: &str,
    full_raw: &str,
    max_units: usize,
) -> Result<String, VirtualFileError> {
    let trimmed = segment.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: full_raw.to_string(),
            reason: "File names cannot be empty or relative directory references (. / ..)"
                .to_string(),
        });
    }

    let replaced: String = trimmed
        .chars()
        .map(|ch| {
            let illegal = (ch as u32) < 0x20
                || ch == '\x7f'
                || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*');
            if illegal { '_' } else { ch }
        })
        .collect();

    let stripped = replaced.trim_end_matches([' ', '.']).trim_start();
    if stripped.is_empty() || stripped == "." || stripped == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: full_raw.to_string(),
            reason: "The sanitized file name is empty or only dots".to_string(),
        });
    }

    let neutralized = if is_windows_reserved_device_name(stripped) {
        format!("_{stripped}")
    } else {
        stripped.to_string()
    };

    let truncated = truncate_utf16_preserving_extension(&neutralized, max_units);
    let candidate = truncated.trim_end_matches([' ', '.']).to_string();
    if candidate.is_empty() || candidate == "." || candidate == ".." {
        return Err(VirtualFileError::InvalidFileName {
            raw: full_raw.to_string(),
            reason: "The truncated file name is empty or invalid".to_string(),
        });
    }
    Ok(candidate)
}

/// 判断单级名称（去扩展名后）是否命中 Windows 保留设备名。
fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// 按 UTF-16 码元上限截断名称，优先保留原始扩展名且绝不截断代理对字符边界。
fn truncate_utf16_preserving_extension(name: &str, max_units: usize) -> String {
    if name.encode_utf16().count() <= max_units {
        return name.to_string();
    }
    if let Some(dot_idx) = name.rfind('.')
        && dot_idx > 0
        && dot_idx < name.len() - 1
    {
        let ext = &name[dot_idx..];
        let ext_units = ext.encode_utf16().count();
        if ext_units < max_units {
            let stem = truncate_utf16_prefix(&name[..dot_idx], max_units - ext_units);
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    truncate_utf16_prefix(name, max_units)
}

/// 返回不超过 `max_units` 个 UTF-16 码元的最长合法字符前缀。
fn truncate_utf16_prefix(input: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in input.chars() {
        let len = ch.len_utf16();
        if used + len > max_units {
            break;
        }
        out.push(ch);
        used += len;
    }
    out
}
