//! 显卡驱动熔断记录的路径、读取与原子持久化。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use tracing::warn;

use super::{HW_CODEC_GUARD_FILENAME, HardwareCodecFaultRecord};

/// 计算指定数据目录下的显卡驱动异常熔断文件路径。
pub fn driver_fault_guard_path(state_dir: &Path) -> PathBuf {
    state_dir.join(HW_CODEC_GUARD_FILENAME)
}

/// 从数据目录读取显卡驱动异常熔断记录；文件不存在或解析损坏时安全返回 `None`。
pub fn load_driver_fault_record(state_dir: &Path) -> Option<HardwareCodecFaultRecord> {
    let path = driver_fault_guard_path(state_dir);
    let raw = fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<HardwareCodecFaultRecord>(&raw) {
        Ok(record) => Some(record),
        Err(err) => {
            warn!(path = %path.display(), "解析显卡驱动熔断文件失败，忽略旧记录：{err}");
            None
        }
    }
}

/// 将已写入临时文件的新内容原子替换到目标路径，任何失败都保留原有效文件。
///
/// Windows 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`，
/// 非 Windows 使用同目录 `fs::rename` + 父目录 `sync_all`；失败路径绝不先删除原文件。
fn atomic_replace_file(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        use windows::core::PCWSTR;

        let wide_from: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let wide_to: Vec<u16> = target_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: 两个宽字符串均以 null 结尾且在调用期间保持存活；flags 为合法组合。
        let result = unsafe {
            MoveFileExW(
                PCWSTR(wide_from.as_ptr()),
                PCWSTR(wide_to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result.is_ok() {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp_path, target_path)?;
        if let Some(parent) = target_path.parent()
            && let Ok(dir) = fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// 以同目录临时文件原子替换方式持久化熔断记录，替换失败时原记录逐字节保留。
pub fn save_driver_fault_record(
    state_dir: &Path,
    record: &HardwareCodecFaultRecord,
) -> Result<(), String> {
    // Windows 同目标替换本身互斥；进程内先串行化，跨进程仍靠 pid+seq 临时名与原子替换隔离。
    static SAVE_LOCK: Mutex<()> = Mutex::new(());
    let _save_guard = SAVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = driver_fault_guard_path(state_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建驱动熔断目录失败：{err}"))?;
    }
    let json = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("序列化驱动熔断记录失败：{err}"))?;
    static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(HW_CODEC_GUARD_FILENAME);
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = fs::write(&tmp, &json) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入驱动熔断临时文件失败：{err}"));
    }
    if let Err(err) = atomic_replace_file(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("原子替换驱动熔断文件失败（原记录已保留）：{err}"));
    }
    Ok(())
}

/// 清除数据目录中持久化的显卡驱动异常熔断记录（文件不存在时静默视为成功）。
pub fn clear_driver_fault_record(state_dir: &Path) {
    let path = driver_fault_guard_path(state_dir);
    let _ = fs::remove_file(path);
}
