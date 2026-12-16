//! MttVDD 跨进程文件锁：单写者活动租约 + 操作闸门，内核在进程崩溃时自动释放。
//!
//! 锁协议：
//! - `offset 0` 为独占活动租约（active owner lease），同一时刻只允许一个进程持有并操作全局
//!   XML/PnP 屏数，彻底避免多进程同时活跃导致全局 PnP 重启互相破坏或互锁；
//! - `offset 1` 为操作闸门，串行化锁探测、事务进入与复用激活；
//! - 只读占用探测通过 `open` 不创建文件 + `try_lock_shared` 完成，消除 `exists() -> open` TOCTOU，
//!   且本池自身持有租约时直接判定无其它进程占用。
//!
//! @author kongweiguang

use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::platform::{win_idd_mtt::MttVddOpError, win_mtt_settings::is_mtt_path_reparse_point};

/// 锁尝试失败的内部结果，显式区分冲突与 I/O 错误。
pub(super) enum LockAttemptError {
    WouldBlock,
    Io(MttVddOpError),
}

/// 将内部锁尝试失败转为结构化错误，`WouldBlock` 永远是 `Busy` 绝不转为 `Ok`。
pub(super) fn lock_attempt_to_error(err: LockAttemptError) -> MttVddOpError {
    match err {
        LockAttemptError::WouldBlock => MttVddOpError::Busy(
            "其它进程持有 MttVDD 活跃显示租约或正在执行配置事务，请稍后重试".to_owned(),
        ),
        LockAttemptError::Io(err) => err,
    }
}

/// 将锁文件 I/O 错误映射为结构化错误，权限拒绝保留提权语义。
fn map_lock_io_error(context: &str, err: std::io::Error) -> MttVddOpError {
    if err.kind() == ErrorKind::PermissionDenied || err.raw_os_error() == Some(5) {
        MttVddOpError::ElevationRequired(format!(
            "{context}被拒绝访问（ERROR_ACCESS_DENIED）：{err}"
        ))
    } else {
        MttVddOpError::IoFailure(format!("{context}失败：{err}"))
    }
}

/// 文件锁守卫：Windows 使用单文件双字节区间（0=活动租约，1=闸门）；其他平台使用独立文件锁。
pub(super) struct LockGuard {
    file: File,
    #[cfg(windows)]
    offset: u64,
}

impl Drop for LockGuard {
    /// Windows 上显式解锁对应字节区间，保证同进程多池实例的锁状态及时释放。
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            unlock_file_range(&self.file, self.offset);
        }
        #[cfg(not(windows))]
        {
            let _ = &self.file;
        }
    }
}

#[cfg(windows)]
fn file_range_overlapped(offset: u64) -> windows::Win32::System::IO::OVERLAPPED {
    use windows::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};
    OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: offset as u32,
                OffsetHigh: (offset >> 32) as u32,
            },
        },
        ..Default::default()
    }
}

#[cfg(windows)]
fn lock_file_range(file: &File, offset: u64, exclusive: bool) -> Result<(), LockAttemptError> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::{
        Foundation::{ERROR_LOCK_VIOLATION, HANDLE},
        Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx},
    };

    let mut overlapped = file_range_overlapped(offset);
    let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    // SAFETY: `file` 句柄在调用期间有效，`overlapped` 生命周期覆盖同步锁定调用。
    let result = unsafe {
        LockFileEx(
            HANDLE(file.as_raw_handle()),
            flags,
            Some(0),
            1,
            0,
            &mut overlapped,
        )
    };
    if let Err(err) = result {
        let raw = err.code().0 as u32 & 0xFFFF;
        if raw == ERROR_LOCK_VIOLATION.0 {
            return Err(LockAttemptError::WouldBlock);
        }
        return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
            "锁定 MttVDD 跨进程锁文件失败（Win32 错误码 {raw}）：{err}"
        ))));
    }
    Ok(())
}

#[cfg(windows)]
fn unlock_file_range(file: &File, offset: u64) {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::UnlockFileEx};

    let mut overlapped = file_range_overlapped(offset);
    // SAFETY: 与成功 `LockFileEx` 配对解锁同一字节区间；句柄与重叠结构有效。
    let _ = unsafe { UnlockFileEx(HANDLE(file.as_raw_handle()), Some(0), 1, 0, &mut overlapped) };
}

/// 打开并校验锁文件（拒绝符号链接/重解析点）；`create_file=false` 时缺失返回 `Ok(None)` 供无创建探测。
fn open_lock_file(
    path: &Path,
    create_parent: bool,
    create_file: bool,
) -> Result<Option<File>, LockAttemptError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if create_parent {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|err| {
                    LockAttemptError::Io(map_lock_io_error("创建 MttVDD 锁目录", err))
                })?;
            }
            let meta = fs::symlink_metadata(parent).map_err(|err| {
                LockAttemptError::Io(map_lock_io_error("检查 MttVDD 锁目录", err))
            })?;
            if !meta.is_dir() || is_mtt_path_reparse_point(&meta) {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                    "MttVDD 锁目录 {} 为符号链接或重解析点，已拒绝访问",
                    parent.display()
                ))));
            }
        } else {
            match fs::symlink_metadata(parent) {
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err) => {
                    return Err(LockAttemptError::Io(map_lock_io_error(
                        "检查 MttVDD 锁目录",
                        err,
                    )));
                }
                Ok(meta) if !meta.is_dir() || is_mtt_path_reparse_point(&meta) => {
                    return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                        "MttVDD 锁目录 {} 为符号链接或重解析点，已拒绝访问",
                        parent.display()
                    ))));
                }
                Ok(_) => {}
            }
        }
    }
    // 锁文件本身直接打开后再按句柄元数据校验，Windows 使用 OPEN_REPARSE_POINT 防止校验后被替换。
    #[cfg(not(windows))]
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !create_file {
                return Ok(None);
            }
        }
        Err(err) => {
            return Err(LockAttemptError::Io(map_lock_io_error(
                "检查 MttVDD 锁文件",
                err,
            )));
        }
        Ok(meta) if is_mtt_path_reparse_point(&meta) || !meta.is_file() => {
            return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                "MttVDD 锁文件 {} 为符号链接、重解析点或非常规文件，已拒绝访问",
                path.display()
            ))));
        }
        Ok(_) => {}
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create_file {
        options.create(true).truncate(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    match options.open(path) {
        Ok(file) => {
            let meta = file.metadata().map_err(|err| {
                LockAttemptError::Io(map_lock_io_error("检查 MttVDD 锁文件句柄", err))
            })?;
            if is_mtt_path_reparse_point(&meta) || !meta.is_file() {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                    "MttVDD 锁文件 {} 为符号链接、重解析点或非常规文件，已拒绝访问",
                    path.display()
                ))));
            }
            Ok(Some(file))
        }
        Err(err) if err.kind() == ErrorKind::NotFound && !create_file => Ok(None),
        Err(err) => Err(LockAttemptError::Io(map_lock_io_error(
            "打开 MttVDD 跨进程锁文件",
            err,
        ))),
    }
}

/// 在指定文件上尝试加锁并生成带解锁 Drop 的守卫。
fn lock_file_guard(
    file: File,
    #[cfg(windows)] offset: u64,
    exclusive: bool,
) -> Result<LockGuard, LockAttemptError> {
    #[cfg(windows)]
    {
        lock_file_range(&file, offset, exclusive)?;
    }
    #[cfg(not(windows))]
    {
        let result = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match result {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(LockAttemptError::WouldBlock),
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(LockAttemptError::Io(map_lock_io_error(
                    "锁定 MttVDD 跨进程锁文件",
                    err,
                )));
            }
        }
    }
    Ok(LockGuard {
        file,
        #[cfg(windows)]
        offset,
    })
}

/// 独立锁路径集合：Windows 共用单文件双区间；其他平台闸门使用独立 `.gate` 文件。
pub(super) struct MttVddLock {
    path: PathBuf,
}

impl MttVddLock {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 获取操作闸门独占锁（Windows 字节 1；非 Windows 独立 `.gate` 文件）。
    pub(super) fn try_lock_gate_exclusive(&self) -> Result<LockGuard, LockAttemptError> {
        #[cfg(windows)]
        {
            let Some(file) = open_lock_file(&self.path, true, true)? else {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                    "无法创建 MttVDD 跨进程锁文件".to_owned(),
                )));
            };
            lock_file_guard(file, 1, true)
        }
        #[cfg(not(windows))]
        {
            let path = self.path.with_extension("lock.gate");
            let Some(file) = open_lock_file(&path, true, true)? else {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                    "无法创建 MttVDD 闸门锁文件".to_owned(),
                )));
            };
            lock_file_guard(file, true)
        }
    }

    /// 获取独占活动租约（Windows 字节 0；非 Windows 整文件独占）。
    pub(super) fn try_lock_owner_exclusive(&self) -> Result<LockGuard, LockAttemptError> {
        let Some(file) = open_lock_file(&self.path, true, true)? else {
            return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                "无法创建 MttVDD 跨进程锁文件".to_owned(),
            )));
        };
        #[cfg(windows)]
        {
            lock_file_guard(file, 0, true)
        }
        #[cfg(not(windows))]
        {
            lock_file_guard(file, true)
        }
    }

    /// 无创建探测是否存在其它进程持有的活动租约或正在进行的独占事务；
    /// 同时用共享闸门锁排除“已拿闸门尚未拿租约”的转换窗口。
    pub(super) fn probe_owner_busy_existing(&self) -> Result<bool, LockAttemptError> {
        #[cfg(windows)]
        {
            let Some(gate_file) = open_lock_file(&self.path, false, false)? else {
                return Ok(false);
            };
            let gate_guard = match lock_file_guard(gate_file, 1, false) {
                Ok(guard) => guard,
                Err(LockAttemptError::WouldBlock) => return Ok(true),
                Err(err) => return Err(err),
            };
            let Some(file) = open_lock_file(&self.path, false, false)? else {
                return Ok(false);
            };
            let owner_guard = match lock_file_guard(file, 0, false) {
                Ok(guard) => guard,
                Err(LockAttemptError::WouldBlock) => return Ok(true),
                Err(err) => return Err(err),
            };
            drop(owner_guard);
            drop(gate_guard);
            Ok(false)
        }
        #[cfg(not(windows))]
        {
            let gate_path = self.path.with_extension("lock.gate");
            if let Some(gate_file) = open_lock_file(&gate_path, false, false)? {
                match lock_file_guard(gate_file, false) {
                    Ok(_guard) => {}
                    Err(LockAttemptError::WouldBlock) => return Ok(true),
                    Err(err) => return Err(err),
                }
            }
            let Some(file) = open_lock_file(&self.path, false, false)? else {
                return Ok(false);
            };
            match lock_file_guard(file, false) {
                Ok(_guard) => Ok(false),
                Err(LockAttemptError::WouldBlock) => Ok(true),
                Err(err) => Err(err),
            }
        }
    }
}
