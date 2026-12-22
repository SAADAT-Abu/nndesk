//! Windows 登录自启动（`HKCU\...\Run`）、线程安全防休眠抑制器与系统权限探针模块。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        SleepInhibitPort,
    },
};

use crate::{error::InfraError, platform::win_session::quote_windows_command_arg};

/// Windows 当前用户登录自启动注册表子键（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Windows 登录自启动注册表值名称。
pub const WINDOWS_AUTOSTART_VALUE_NAME: &str = "NNDesk";

/// 评估 Windows 宿主机权限状态：普通交互桌面即可采屏、键鼠注入与系统音频回环，未提权时给出 UAC/SAS 提示文案。
pub fn evaluate_windows_permissions(is_elevated: bool) -> PlatformPermissionState {
    let guidance = if is_elevated {
        None
    } else {
        Some(
            "Running as a standard user: regular remote assistance is supported. To operate UAC elevation windows, send Ctrl+Alt+Del or lock the physical keyboard and mouse, run as administrator or as the system service."
                .to_owned(),
        )
    };
    PlatformPermissionState {
        screen_capture: PermissionStatus::Granted,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: Vec::new(),
        guidance,
    }
}

/// 构造写入 Windows `HKCU\...\Run` 的启动命令行（遵循 `CommandLineToArgvW` 精确引号转义）。
pub fn build_windows_autostart_command(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input(
            "executable_path",
            "The executable path contains non-UTF-8 characters",
        )
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "The executable path cannot be empty",
        ));
    }

    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_windows_command_arg(exe_str, true)?);
    for arg in args {
        parts.push(quote_windows_command_arg(arg, false)?);
    }
    Ok(parts.join(" "))
}

/// Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 开机自启适配器。
#[derive(Clone, Debug)]
pub struct WindowsAutoStart {
    value_name: String,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl Default for WindowsAutoStart {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsAutoStart {
    /// 构造默认 Windows 登录自启适配器（注册表值名 `NNDesk`，指向当前可执行文件）。
    pub fn new() -> Self {
        Self {
            value_name: WINDOWS_AUTOSTART_VALUE_NAME.to_owned(),
            executable_path_override: None,
            args: Vec::new(),
        }
    }

    /// 构造自定义值名与启动参数的 Windows 自启适配器。
    pub fn with_config(
        value_name: impl Into<String>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            value_name: value_name.into(),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 构造拟写入注册表的启动命令行。
    pub fn resolve_command_line(&self) -> Result<String, InfraError> {
        let exe = match &self.executable_path_override {
            Some(path) => path.clone(),
            None => std::env::current_exe().map_err(|err| {
                InfraError::storage_io("Getting the current executable path", err)
            })?,
        };
        build_windows_autostart_command(&exe, &self.args)
    }
}

impl AutoStartPort for WindowsAutoStart {
    fn is_enabled(&self) -> Result<bool, AppError> {
        #[cfg(windows)]
        {
            win_reg::hkcu_run_is_enabled(&self.value_name).map_err(AppError::from)
        }
        #[cfg(not(windows))]
        {
            let _ = &self.value_name;
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason:
                    "This is not Windows, so HKCU Run registry launch at startup is not supported"
                        .to_owned(),
            }))
        }
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            if enabled {
                let command_line = self.resolve_command_line().map_err(AppError::from)?;
                win_reg::hkcu_run_set_enabled(&self.value_name, Some(&command_line))
                    .map_err(AppError::from)
            } else {
                win_reg::hkcu_run_set_enabled(&self.value_name, None).map_err(AppError::from)
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (enabled, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason:
                    "This is not Windows, so HKCU Run registry launch at startup is not supported"
                        .to_owned(),
            }))
        }
    }
}

/// 专用持锁线程维护 `SetThreadExecutionState`（因其为 per-thread 状态，必须在同一线程释放）。
#[cfg(windows)]
struct ExecutionStateHolder {
    release_tx: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ExecutionStateHolder {
    fn acquire() -> Result<Self, InfraError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), InfraError>>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("nndesk-win-sleep-inhibit".to_owned())
            .spawn(move || {
                let acquired = crate::platform::win_power_win32::set_thread_execution_state(true);
                let is_ok = acquired.is_ok();
                let _ = ready_tx.send(acquired);
                if !is_ok {
                    return;
                }
                let _ = release_rx.recv();
                let _ = crate::platform::win_power_win32::set_thread_execution_state(false);
            })
            .map_err(|err| InfraError::SystemControl {
                action: "windows_sleep_inhibit",
                reason: format!("Failed to start the Windows sleep-prevention lock thread: {err}"),
            })?;

        ready_rx.recv().map_err(|_| InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason:
                "The Windows sleep-prevention lock thread exited abnormally before initialization"
                    .to_owned(),
        })??;

        Ok(Self {
            release_tx: Some(release_tx),
            thread: Some(thread),
        })
    }

    fn release(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 基于 Win32 `SetThreadExecutionState` 的 Windows 防息屏/防休眠抑制器。
#[derive(Default)]
pub struct WindowsSleepInhibitor {
    #[cfg(windows)]
    holder: Mutex<Option<ExecutionStateHolder>>,
    #[cfg(not(windows))]
    inhibited: Mutex<bool>,
}

impl WindowsSleepInhibitor {
    /// 构造默认 Windows 防休眠抑制器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl SleepInhibitPort for WindowsSleepInhibitor {
    fn set_inhibited(&self, inhibited: bool, _reason: &str) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            let mut guard = self.holder.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "windows_sleep_inhibit",
                    reason: "The Windows sleep-prevention state lock is poisoned".to_owned(),
                })
            })?;
            if inhibited {
                if guard.is_some() {
                    return Ok(());
                }
                *guard = Some(ExecutionStateHolder::acquire().map_err(AppError::from)?);
            } else if let Some(mut holder) = guard.take() {
                holder.release();
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.inhibited, inhibited);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_sleep_inhibit",
                reason: "This is not Windows, so SetThreadExecutionState sleep prevention is not supported".to_owned(),
            }))
        }
    }

    fn is_inhibited(&self) -> bool {
        #[cfg(windows)]
        {
            self.holder
                .lock()
                .map(|guard| guard.is_some())
                .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            self.inhibited.lock().map(|guard| *guard).unwrap_or(false)
        }
    }
}

impl Drop for WindowsSleepInhibitor {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if let Ok(mut guard) = self.holder.lock()
                && let Some(mut holder) = guard.take()
            {
                holder.release();
            }
        }
    }
}

/// Windows 平台权限探针适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPermissionChecker;

impl WindowsPermissionChecker {
    /// 构造默认 Windows 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for WindowsPermissionChecker {
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(windows)]
        {
            let elevated =
                crate::platform::win_power_win32::is_current_process_elevated().unwrap_or(false);
            evaluate_windows_permissions(elevated)
        }
        #[cfg(not(windows))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some(
                    "This is not Windows, so the Windows permission probe does not apply"
                        .to_owned(),
                ),
            }
        }
    }

    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

#[cfg(windows)]
mod win_reg {
    use std::{ffi::c_void, mem::size_of, ptr};

    use super::WINDOWS_RUN_SUBKEY;
    use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const ERROR_FILE_NOT_FOUND_CODE: u32 = 2;
    const ERROR_MORE_DATA_CODE: u32 = 234;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegCreateKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut Hkey,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(h_key: Hkey, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(h_key: Hkey) -> i32;
    }

    struct OwnedHkey(Hkey);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if self.0 != 0 {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// 从注册表自启命令行中提取可执行文件路径（剥离首尾引号与后续参数），用于核验自启目标是否合法有效。
    fn extract_autostart_executable_path(cmd_line: &str) -> Option<&str> {
        let trimmed = cmd_line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let raw_exe = if let Some(rest) = trimmed.strip_prefix('"') {
            match rest.find('"') {
                Some(end) => &rest[..end],
                None => rest,
            }
        } else {
            // 兼容未加引号且路径中含空格的 `.exe` 启动串（截取至首个边界 `.exe` 结尾）。
            let lower = trimmed.to_ascii_lowercase();
            let exe_boundary = lower.match_indices(".exe").find_map(|(idx, _)| {
                let end = idx + 4;
                let next = trimmed.as_bytes().get(end).copied();
                (next.is_none() || next.is_some_and(|b| b.is_ascii_whitespace())).then_some(end)
            });
            match exe_boundary {
                Some(end) => &trimmed[..end],
                None => trimmed.split_whitespace().next().unwrap_or(""),
            }
        };
        let exe = raw_exe.trim().trim_matches('"').trim();
        (!exe.is_empty()).then_some(exe)
    }

    /// 校验自启命令行解析出的可执行路径是否指向 nnDesk / 当前宿主程序或本机真实存在的可执行文件。
    fn is_valid_autostart_command_line(cmd_line: &str) -> bool {
        let Some(exe_path) = extract_autostart_executable_path(cmd_line) else {
            return false;
        };
        let path = std::path::Path::new(exe_path);
        let current_exe = std::env::current_exe().ok();
        let current_name = current_exe
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let current_stem = current_exe
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str());

        let matches_target = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("nnDesk.exe")
                    || current_name.is_some_and(|cur| name.eq_ignore_ascii_case(cur))
            })
            || path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| {
                    stem.eq_ignore_ascii_case("nnDesk")
                        || current_stem.is_some_and(|cur| stem.eq_ignore_ascii_case(cur))
                });
        matches_target || path.is_file()
    }

    /// 检查 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下是否存在有效的开机自启条目。
    ///
    /// 设计约束：除检查键存在性外，必须核验值类型为 `REG_SZ`/`REG_EXPAND_SZ` 且解码后命令行指向非空
    /// `nnDesk.exe`（或当前可执行文件名/stem）或实际存在的可执行文件，防止空串/非字符串/残缺值误判为已启用。
    pub(super) fn hkcu_run_is_enabled(value_name: &str) -> Result<bool, InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(false);
        }
        if open_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("Failed to open HKCU\\{WINDOWS_RUN_SUBKEY} (error code {open_rc})"),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        let mut value_type = 0u32;
        let mut data_len = 0u32;
        let query_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut data_len,
            )
        };
        if query_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(false);
        }
        if query_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!(
                    "Failed to query registry value {value_name} (error code {query_rc})"
                ),
            });
        }
        if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) || data_len < size_of::<u16>() as u32 {
            return Ok(false);
        }

        let mut buf: Vec<u16> = Vec::new();
        let mut read_rc = ERROR_MORE_DATA_CODE as i32;
        for _ in 0..2 {
            let word_len = (data_len as usize).div_ceil(size_of::<u16>()).max(1);
            buf.resize(word_len, 0);
            let mut cap_bytes = u32::try_from(buf.len() * size_of::<u16>()).map_err(|_| {
                InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("Registry value {value_name} exceeds the length limit"),
                }
            })?;
            // SAFETY: `hkey` 有效且 `buf` 已按字节容量对齐分配。
            read_rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_w.as_ptr(),
                    ptr::null_mut(),
                    &mut value_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut cap_bytes,
                )
            };
            data_len = cap_bytes;
            if read_rc != ERROR_MORE_DATA_CODE as i32 {
                break;
            }
        }
        if read_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(false);
        }
        if read_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!(
                    "Failed to read the contents of registry value {value_name} (error code {read_rc})"
                ),
            });
        }
        if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) {
            return Ok(false);
        }

        let word_count = (data_len as usize / size_of::<u16>()).min(buf.len());
        let raw_units = &buf[..word_count];
        let nul_pos = raw_units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(raw_units.len());
        let cmd_line = String::from_utf16_lossy(&raw_units[..nul_pos]);
        Ok(is_valid_autostart_command_line(&cmd_line))
    }

    /// 在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 写入或幂等删除开机自启条目。
    ///
    /// 设计原因：全新 Windows 用户账号可能尚未生成 `Run` 子键，开启自启写入路径改用 `RegCreateKeyExW`
    /// 自动创建并打开子键；关闭自启删除路径仍沿用 `RegOpenKeyExW`，避免无谓创建空 `Run` 子键。
    pub(super) fn hkcu_run_set_enabled(
        value_name: &str,
        command_line: Option<&str>,
    ) -> Result<(), InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        if let Some(cmd) = command_line {
            let mut disposition = 0u32;
            // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 与 `disposition` 为栈上有效可写指针，返回句柄立即交由 `OwnedHkey` 释放。
            let create_rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    ptr::null(),
                    0,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut hkey,
                    &mut disposition,
                )
            };
            if create_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "Failed to create or open HKCU\\{WINDOWS_RUN_SUBKEY} (error code {create_rc})"
                    ),
                });
            }
            let _key_guard = OwnedHkey(hkey);
            let cmd_w = to_wide_null(cmd);
            let byte_len = u32::try_from(cmd_w.len() * size_of::<u16>()).map_err(|_| {
                InfraError::invalid_input(
                    "command_line",
                    "The launch-at-startup command line exceeds the length limit",
                )
            })?;
            // SAFETY: `hkey` 为有效注册表键句柄，`value_w` 与 `cmd_w` 均以 NUL 结尾且 `byte_len` 已校验不溢出 `u32`。
            let set_rc = unsafe {
                RegSetValueExW(
                    hkey,
                    value_w.as_ptr(),
                    0,
                    REG_SZ,
                    cmd_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "Failed to write registry value {value_name} (error code {set_rc})"
                    ),
                });
            }
        } else {
            // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 为栈上有效可写指针；删除分支仅在键已存在时打开。
            let open_rc = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            };
            if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Ok(());
            }
            if open_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "Failed to open HKCU\\{WINDOWS_RUN_SUBKEY} (error code {open_rc})"
                    ),
                });
            }
            let _key_guard = OwnedHkey(hkey);
            // SAFETY: `hkey` 有效且具备 `KEY_SET_VALUE`，`value_w` 以 NUL 结尾。
            let del_rc = unsafe { RegDeleteValueW(hkey, value_w.as_ptr()) };
            if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "Failed to delete registry value {value_name} (error code {del_rc})"
                    ),
                });
            }
        }
        Ok(())
    }
}
