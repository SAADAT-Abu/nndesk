//! MttVDD cross-process file lock: a single-writer active lease + an operation gate, released
//! automatically by the kernel when the process crashes.
//!
//! Lock protocol:
//! - `offset 0` is the exclusive active owner lease, allowing only one process at a time to hold it
//!   and operate the global
//!   XML/PnP display count, fully avoiding several active processes breaking or deadlocking each
//!   other through global PnP restarts;
//! - `offset 1` is the operation gate, serializing lock probes, transaction entry and reuse
//!   activation;
//! - the read-only occupancy probe uses `open` without creating the file + `try_lock_shared`,
//!   removing the `exists() -> open` TOCTOU,
//!   and when this pool holds the lease itself it is judged that no other process occupies it.
//!
//! @author kongweiguang

use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::platform::{win_idd_mtt::MttVddOpError, win_mtt_settings::is_mtt_path_reparse_point};

/// Internal result of a failed lock attempt, explicitly distinguishing conflicts from I/O errors.
pub(super) enum LockAttemptError {
    WouldBlock,
    Io(MttVddOpError),
}

/// Converts an internal lock attempt failure into a structured error; `WouldBlock` is always
/// `Busy`, never turned into `Ok`.
pub(super) fn lock_attempt_to_error(err: LockAttemptError) -> MttVddOpError {
    match err {
        LockAttemptError::WouldBlock => MttVddOpError::Busy(
            "Another process holds an active MttVDD display lease or is running a config transaction. Try again later".to_owned(),
        ),
        LockAttemptError::Io(err) => err,
    }
}

/// Maps lock file I/O errors into structured errors, keeping the elevation semantics for permission
/// denials.
fn map_lock_io_error(context: &str, err: std::io::Error) -> MttVddOpError {
    if err.kind() == ErrorKind::PermissionDenied || err.raw_os_error() == Some(5) {
        MttVddOpError::ElevationRequired(format!(
            "{context} was denied access (ERROR_ACCESS_DENIED): {err}"
        ))
    } else {
        MttVddOpError::IoFailure(format!("{context} failed: {err}"))
    }
}

/// File lock guard: Windows uses two byte ranges of a single file (0=active lease, 1=gate); other
/// platforms use separate file locks.
pub(super) struct LockGuard {
    file: File,
    #[cfg(windows)]
    offset: u64,
}

impl Drop for LockGuard {
    /// On Windows the matching byte range is unlocked explicitly, so the lock state of multiple
    /// pool instances in the same process is released promptly.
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
    // SAFETY: the `file` handle is valid during the call, and the `overlapped` lifetime covers the
    // synchronous lock call.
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
            "Failed to lock the MttVDD cross-process lock file (Win32 error code {raw}): {err}"
        ))));
    }
    Ok(())
}

#[cfg(windows)]
fn unlock_file_range(file: &File, offset: u64) {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::UnlockFileEx};

    let mut overlapped = file_range_overlapped(offset);
    // SAFETY: unlocks the same byte range in a pair with a successful `LockFileEx`; the handle and
    // overlapped struct are valid.
    let _ = unsafe { UnlockFileEx(HANDLE(file.as_raw_handle()), Some(0), 1, 0, &mut overlapped) };
}

/// Opens and validates the lock file (refusing symlinks/reparse points); with `create_file=false` a
/// missing file returns `Ok(None)` for probing without creating.
fn open_lock_file(
    path: &Path,
    create_parent: bool,
    create_file: bool,
) -> Result<Option<File>, LockAttemptError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if create_parent {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|err| {
                    LockAttemptError::Io(map_lock_io_error(
                        "Creating the MttVDD lock directory",
                        err,
                    ))
                })?;
            }
            let meta = fs::symlink_metadata(parent).map_err(|err| {
                LockAttemptError::Io(map_lock_io_error("Checking the MttVDD lock directory", err))
            })?;
            if !meta.is_dir() || is_mtt_path_reparse_point(&meta) {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                    "The MttVDD lock directory {} is a symbolic link or reparse point; access refused",
                    parent.display()
                ))));
            }
        } else {
            match fs::symlink_metadata(parent) {
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err) => {
                    return Err(LockAttemptError::Io(map_lock_io_error(
                        "Checking the MttVDD lock directory",
                        err,
                    )));
                }
                Ok(meta) if !meta.is_dir() || is_mtt_path_reparse_point(&meta) => {
                    return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                        "The MttVDD lock directory {} is a symbolic link or reparse point; access refused",
                        parent.display()
                    ))));
                }
                Ok(_) => {}
            }
        }
    }
    // The lock file itself is opened directly and then validated by handle metadata, with Windows
    // using OPEN_REPARSE_POINT so it cannot be replaced after validation.
    #[cfg(not(windows))]
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !create_file {
                return Ok(None);
            }
        }
        Err(err) => {
            return Err(LockAttemptError::Io(map_lock_io_error(
                "Checking the MttVDD lock file",
                err,
            )));
        }
        Ok(meta) if is_mtt_path_reparse_point(&meta) || !meta.is_file() => {
            return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                "The MttVDD lock file {} is a symbolic link, reparse point or irregular file; access refused",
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
                LockAttemptError::Io(map_lock_io_error(
                    "Checking the MttVDD lock file handle",
                    err,
                ))
            })?;
            if is_mtt_path_reparse_point(&meta) || !meta.is_file() {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(format!(
                    "The MttVDD lock file {} is a symbolic link, reparse point or irregular file; access refused",
                    path.display()
                ))));
            }
            Ok(Some(file))
        }
        Err(err) if err.kind() == ErrorKind::NotFound && !create_file => Ok(None),
        Err(err) => Err(LockAttemptError::Io(map_lock_io_error(
            "Opening the MttVDD cross-process lock file",
            err,
        ))),
    }
}

/// Tries to lock the given file and produces a guard that unlocks on Drop.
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
                    "Locking the MttVDD cross-process lock file",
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

/// Set of separate lock paths: Windows shares two ranges of a single file; on other platforms the
/// gate uses a separate `.gate` file.
pub(super) struct MttVddLock {
    path: PathBuf,
}

impl MttVddLock {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Takes the operation gate exclusive lock (byte 1 on Windows; a separate `.gate` file on
    /// non-Windows).
    pub(super) fn try_lock_gate_exclusive(&self) -> Result<LockGuard, LockAttemptError> {
        #[cfg(windows)]
        {
            let Some(file) = open_lock_file(&self.path, true, true)? else {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                    "Cannot create the MttVDD cross-process lock file".to_owned(),
                )));
            };
            lock_file_guard(file, 1, true)
        }
        #[cfg(not(windows))]
        {
            let path = self.path.with_extension("lock.gate");
            let Some(file) = open_lock_file(&path, true, true)? else {
                return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                    "Cannot create the MttVDD gate lock file".to_owned(),
                )));
            };
            lock_file_guard(file, true)
        }
    }

    /// Takes the exclusive active lease (byte 0 on Windows; a whole-file exclusive lock on
    /// non-Windows).
    pub(super) fn try_lock_owner_exclusive(&self) -> Result<LockGuard, LockAttemptError> {
        let Some(file) = open_lock_file(&self.path, true, true)? else {
            return Err(LockAttemptError::Io(MttVddOpError::IoFailure(
                "Cannot create the MttVDD cross-process lock file".to_owned(),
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

    /// Probes without creating whether another process holds the active lease or an exclusive
    /// transaction is in progress;
    /// also uses a shared gate lock to rule out the transition window of "gate taken but lease not
    /// yet taken".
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
