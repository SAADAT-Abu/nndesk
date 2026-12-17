//! 最小 `.lnk`（MS-SHLLINK）目标路径解析：从 `LinkInfo` 读取本地基路径与公共后缀。
//!
//! 设计取舍：不引入 COM `IShellLink`（规避线程套间与崩溃风险），只解析最常见的 `LinkInfo.LocalBasePath`；
//! 目标信息缺失（如 UWP/环境变量型快捷方式）时返回 `None`，由调用方降级而非猜测。
//!
//! @author kongweiguang

use std::{fs, path::Path};

/// `.lnk` 文件头固定长度。
const LNK_HEADER_LEN: usize = 0x4C;

/// 允许读取的 `.lnk` 文件大小上限。
pub const MAX_LNK_BYTES: u64 = 1024 * 1024;

/// 解析后的 `.lnk` 启动语义：目标路径、命令行参数与工作目录（环境变量仍保留待用户环境展开）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedLnk {
    pub target_path: Option<String>,
    pub arguments: Option<String>,
    pub working_directory: Option<String>,
}

/// 读取磁盘 `.lnk` 文件并解析目标、参数与工作目录；超过上限、非 `.lnk` 或缺少有效结构返回 `None`。
pub fn read_lnk(path: &Path) -> Option<ParsedLnk> {
    let is_lnk = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
    if !is_lnk {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_LNK_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    parse_lnk(&bytes)
}

/// 读取磁盘 `.lnk` 文件并解析其目标本地路径；超过上限、非 `.lnk` 或缺少 `LinkInfo` 返回 `None`。
pub fn read_lnk_target_path(path: &Path) -> Option<String> {
    read_lnk(path)?.target_path
}

/// 解析 `.lnk` 字节中的目标路径并保持旧纯函数出口兼容。
pub fn parse_lnk_target_path(bytes: &[u8]) -> Option<String> {
    parse_lnk(bytes)?.target_path
}

/// 解析 `.lnk` 字节中的目标路径、StringData 参数与工作目录（优先 Unicode，其次 ANSI）。
pub fn parse_lnk(bytes: &[u8]) -> Option<ParsedLnk> {
    if bytes.len() < LNK_HEADER_LEN + 4 || read_u32(bytes, 0)? != LNK_HEADER_LEN as u32 {
        return None;
    }
    let flags = read_u32(bytes, 0x14)?;
    let has_id_list = flags & 0x1 != 0;
    let has_link_info = flags & 0x2 != 0;
    let is_unicode = flags & 0x80 != 0;
    let mut cursor = LNK_HEADER_LEN;
    if has_id_list {
        let id_list_size = usize::from(read_u16(bytes, cursor)?);
        cursor = cursor.checked_add(2)?.checked_add(id_list_size)?;
    }

    let mut parsed = ParsedLnk::default();
    if has_link_info {
        let info = bytes.get(cursor..)?;
        let info_size = read_u32(info, 0)? as usize;
        let info = info.get(..info_size)?;
        let header_size = read_u32(info, 4)? as usize;
        let info_flags = read_u32(info, 8)?;
        if info_flags & 0x1 != 0 {
            let local_base = read_u32(info, 16)? as usize;
            let suffix = read_u32(info, 24)? as usize;
            let (unicode_base, unicode_suffix) = if header_size >= 0x24 {
                (read_u32(info, 28)? as usize, read_u32(info, 32)? as usize)
            } else {
                (0, 0)
            };
            let base = (unicode_base != 0)
                .then(|| read_utf16_cstr(info, unicode_base))
                .flatten()
                .or_else(|| read_ansi_cstr(info, local_base));
            if let Some(base) = base {
                let tail = (unicode_suffix != 0)
                    .then(|| read_utf16_cstr(info, unicode_suffix))
                    .flatten()
                    .or_else(|| {
                        (suffix != 0)
                            .then(|| read_ansi_cstr(info, suffix))
                            .flatten()
                    })
                    .unwrap_or_default();
                let full = format!("{base}{tail}");
                let trimmed = full.trim();
                if !trimmed.is_empty() {
                    parsed.target_path = Some(trimmed.to_owned());
                }
            }
        }
        cursor = cursor.checked_add(info_size)?;
    }

    // StringData 顺序固定：名称、相对路径、工作目录、命令行参数、图标路径；由头标志决定存在性。
    let string_order = [
        (0x04u32, false, false), // HasName
        (0x08u32, false, false), // HasRelativePath
        (0x10u32, true, false),  // HasWorkingDir
        (0x20u32, false, true),  // HasArguments
        (0x40u32, false, false), // HasIconLocation
    ];
    for (bit, is_working_dir, is_arguments) in string_order {
        if flags & bit == 0 {
            continue;
        }
        let value = if is_unicode {
            read_counted_utf16(bytes, &mut cursor)?
        } else {
            read_counted_ansi(bytes, &mut cursor)?
        };
        let trimmed = value.trim();
        if is_working_dir && !trimmed.is_empty() {
            parsed.working_directory = Some(trimmed.to_owned());
        }
        if is_arguments && !trimmed.is_empty() {
            parsed.arguments = Some(trimmed.to_owned());
        }
    }

    if parsed.target_path.is_none()
        && parsed.arguments.is_none()
        && parsed.working_directory.is_none()
    {
        None
    } else {
        Some(parsed)
    }
}

/// 读取 StringData 的 Unicode 计数字符串（计数为 UTF-16 code unit 数量）。
fn read_counted_utf16(bytes: &[u8], cursor: &mut usize) -> Option<String> {
    let count = usize::from(read_u16(bytes, *cursor)?);
    *cursor = cursor.checked_add(2)?;
    let byte_len = count.checked_mul(2)?;
    let raw = bytes.get(*cursor..cursor.checked_add(byte_len)?)?;
    *cursor = cursor.checked_add(byte_len)?;
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// 读取 StringData 的 ANSI 计数字符串（计数为字节数，无结尾 NUL）。
fn read_counted_ansi(bytes: &[u8], cursor: &mut usize) -> Option<String> {
    let count = usize::from(read_u16(bytes, *cursor)?);
    *cursor = cursor.checked_add(2)?;
    let raw = bytes.get(*cursor..cursor.checked_add(count)?)?;
    *cursor = cursor.checked_add(count)?;
    decode_ansi_bytes(raw)
}

/// 按系统 ANSI 代码页解码非 Windows 平台仅接受有效 UTF-8。
fn decode_ansi_bytes(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return Some(String::new());
    }
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{CP_ACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};
        let mut units = vec![0u16; raw.len()];
        let count =
            unsafe { MultiByteToWideChar(CP_ACP, MB_ERR_INVALID_CHARS, raw, Some(&mut units)) };
        if count <= 0 {
            return None;
        }
        String::from_utf16(&units[..count as usize]).ok()
    }
    #[cfg(not(windows))]
    {
        std::str::from_utf8(raw).ok().map(str::to_owned)
    }
}

/// 读取小端 `u16`。
fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let raw = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

/// 读取小端 `u32`。
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// ANSI 字段按本机代码页解释；非 Windows 离线解析仅接受有效 UTF-8，不拼出错误路径。
fn read_ansi_cstr(bytes: &[u8], offset: usize) -> Option<String> {
    let tail = bytes.get(offset..)?;
    let end = tail.iter().position(|&b| b == 0)?;
    #[cfg(windows)]
    {
        if end == 0 {
            return Some(String::new());
        }
        decode_ansi_bytes(&tail[..end])
    }
    #[cfg(not(windows))]
    std::str::from_utf8(&tail[..end]).ok().map(str::to_owned)
}

/// 读取以 NUL 结尾的 UTF-16LE 字符串。
fn read_utf16_cstr(bytes: &[u8], offset: usize) -> Option<String> {
    let tail = bytes.get(offset..)?;
    let units: Vec<u16> = tail
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|unit| *unit != 0)
        .collect();
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
}
