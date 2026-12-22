//! Path, reading and atomic persistence of the GPU driver circuit breaker record.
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

/// Computes the GPU driver fault circuit breaker file path under the given data directory.
pub fn driver_fault_guard_path(state_dir: &Path) -> PathBuf {
    state_dir.join(HW_CODEC_GUARD_FILENAME)
}

/// Reads the GPU driver fault circuit breaker record from the data directory; returns `None` safely
/// when the file does not exist or fails to parse.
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

/// Atomically replaces the target path with new content already written to a temp file, keeping the
/// original valid file on any failure.
///
/// Windows uses `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`,
/// non-Windows uses a same-directory `fs::rename` + parent directory `sync_all`; failure paths
/// never delete the original file first.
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
        // SAFETY: both wide strings are null-terminated and stay alive during the call; the flags
        // are a legal combination.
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

/// Persists the circuit breaker record by atomically replacing it with a same-directory temp file,
/// keeping the original record byte for byte when the replacement fails.
pub fn save_driver_fault_record(
    state_dir: &Path,
    record: &HardwareCodecFaultRecord,
) -> Result<(), String> {
    // Same-target replacement on Windows is itself mutually exclusive; it is serialized in process
    // first, and across processes isolation still relies on pid+seq temp names and atomic
    // replacement.
    static SAVE_LOCK: Mutex<()> = Mutex::new(());
    let _save_guard = SAVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = driver_fault_guard_path(state_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!("Failed to create the driver circuit breaker directory: {err}")
        })?;
    }
    let json = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("Failed to serialize the driver circuit breaker record: {err}"))?;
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
        return Err(format!(
            "Failed to write the driver circuit breaker temporary file: {err}"
        ));
    }
    if let Err(err) = atomic_replace_file(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Failed to atomically replace the driver circuit breaker file (the original record was kept): {err}"
        ));
    }
    Ok(())
}

/// Clears the GPU driver fault circuit breaker record persisted in the data directory (silently
/// treated as success when the file does not exist).
pub fn clear_driver_fault_record(state_dir: &Path) {
    let path = driver_fault_guard_path(state_dir);
    let _ = fs::remove_file(path);
}
