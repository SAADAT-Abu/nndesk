//! Windows 电源动作、提权特权、防休眠与默认扬声器静音底层 Win32 FFI 实现。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{ffi::c_void, mem::size_of, ptr};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError,
            HANDLE, LUID, RPC_E_CHANGED_MODE,
        },
        Media::Audio::{
            ERole, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator,
            eConsole, eMultimedia, eRender,
        },
        Security::{
            AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
            TOKEN_QUERY, TokenElevation,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::{
    error::InfraError,
    platform::win_power_backend::{
        SOFTWARE_SAS_GENERATION_VALUE, WINDOWS_POLICIES_SYSTEM_SUBKEY,
        plan_software_sas_generation_update,
    },
};

type Hkey = isize;
const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002_u32 as i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_WOW64_64KEY: u32 = 0x0100;
const REG_DWORD: u32 = 4;
const ERROR_FILE_NOT_FOUND_CODE: i32 = 2;
const ERROR_MORE_DATA_CODE: i32 = 234;

const EWX_LOGOFF: u32 = 0x0000_0000;
const SHTDN_REASON_MAJOR_OTHER: u32 = 0x0000_0000;
const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
const ES_CONTINUOUS: u32 = 0x8000_0000;

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
    fn ExitWindowsEx(u_flags: u32, dw_reason: u32) -> i32;
    fn BlockInput(f_block_it: i32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn InitiateSystemShutdownExW(
        machine_name: *const u16,
        message: *const u16,
        timeout: u32,
        force_apps_closed: i32,
        reboot_after_shutdown: i32,
        reason: u32,
    ) -> i32;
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

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn SetLastError(dw_err_code: u32);
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedLibrary(*mut c_void);
impl Drop for OwnedLibrary {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

/// 调用 Win32 `LockWorkStation()` 锁定当前交互式桌面。
pub(crate) fn lock_workstation() -> Result<(), InfraError> {
    // SAFETY: 无参 Win32 调用，立即检查返回值与 OS 错误码。
    unsafe { SetLastError(0) };
    if unsafe { LockWorkStation() } != 0 {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "lock_screen",
        reason: format!("Win32 LockWorkStation 执行失败（OS 错误码 {code}）"),
    })
}

/// 调用 Win32 `ExitWindowsEx(EWX_LOGOFF)` 注销当前交互式用户会话。
pub(crate) fn sign_out_session() -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe {
        ExitWindowsEx(
            EWX_LOGOFF,
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "sign_out",
        reason: format!("Win32 ExitWindowsEx(EWX_LOGOFF) 执行失败（OS 错误码 {code}）"),
    })
}

/// 读取 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration` 当前 DWORD 值。
/// 固定四字节缓冲区只接受完整 DWORD；缺失、错误类型或超长数据视为未配置以触发覆盖修复，
/// 真实访问错误仍向上传递，避免把损坏的 REG_SZ 误报为权限不足。
fn read_software_sas_generation() -> Result<Option<u32>, i32> {
    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let open_rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if open_rc == ERROR_FILE_NOT_FOUND_CODE {
        return Ok(None);
    }
    if open_rc != 0 {
        return Err(open_rc);
    }
    let _guard = OwnedHkey(hkey);
    let mut reg_type = 0u32;
    let mut raw = [0u8; 4];
    let mut cb_data = raw.len() as u32;
    let query_rc = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            raw.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if query_rc == ERROR_FILE_NOT_FOUND_CODE || query_rc == ERROR_MORE_DATA_CODE {
        return Ok(None);
    }
    if query_rc != 0 {
        return Err(query_rc);
    }
    if reg_type != REG_DWORD || cb_data != 4 {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes(raw)))
}

/// 幂等确保 `HKLM\...\Policies\System\SoftwareSASGeneration` 已置位服务权限（位 0），
/// 防止 Windows Server 静默丢弃 `sas.dll!SendSAS(FALSE)` 导致锁屏无法弹出密码框。
pub(crate) fn ensure_software_sas_generation_enabled() -> Result<(), InfraError> {
    let current = match read_software_sas_generation() {
        Ok(val) => val,
        Err(rc) => {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: format!(
                    "读取 Windows 软件安全注意序列策略 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE} 失败（Win32 错误码 {rc}）"
                ),
            });
        }
    };
    let Some(desired) = plan_software_sas_generation_update(current) else {
        return Ok(());
    };

    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let mut disposition = 0u32;
    let create_rc = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            ptr::null(),
            &mut hkey,
            &mut disposition,
        )
    };
    if create_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），自动写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {create_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    let _guard = OwnedHkey(hkey);
    let bytes = desired.to_le_bytes();
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            value_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if set_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {set_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    Ok(())
}

/// 校验提权上下文与 `SoftwareSASGeneration` 策略后，动态加载 `sas.dll` 并调用 `SendSAS(FALSE)`。
pub(crate) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
    if !is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: "发送 Ctrl+Alt+Del（SendSAS）需要以系统服务或管理员权限运行".to_owned(),
        });
    }
    ensure_software_sas_generation_enabled()?;
    let dll_wide = to_wide_null("sas.dll");
    unsafe { SetLastError(0) };
    let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
    if module.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("动态加载 sas.dll 失败（OS 错误码 {code}）"),
        });
    }
    let _lib_guard = OwnedLibrary(module);
    let symbol = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast::<u8>()) };
    if symbol.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("未在 sas.dll 中找到 SendSAS 导出函数（OS 错误码 {code}）"),
        });
    }
    // SAFETY: `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`。
    let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(symbol) };
    unsafe { send_sas(0) };
    Ok(())
}

/// 启用 `SeShutdownPrivilege` 后执行重启或关机。
pub(crate) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
    let action = if reboot { "restart" } else { "shutdown" };
    enable_shutdown_privilege(action)?;
    unsafe { SetLastError(0) };
    if unsafe {
        InitiateSystemShutdownExW(
            ptr::null(),
            ptr::null(),
            0,
            1,
            i32::from(reboot),
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前账户缺少关机/重启权限（ERROR_ACCESS_DENIED）".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action,
        reason: format!("Win32 InitiateSystemShutdownExW 执行失败（OS 错误码 {code}）"),
    })
}

thread_local! {
    static CURRENT_THREAD_BLOCK_INPUT_HELD: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// 在当前 OS 线程上调用 Win32 `BlockInput`（仅供物理输入锁专用线程调用）。
///
/// `BlockInput(FALSE)` 返回 0 且 `GetLastError()==0` 时不能盲目当作成功：必须结合本线程
/// 是否确实持有锁定核验；仅当本线程未持有锁定（目标态已为解除）时才视为成功。
pub(crate) fn call_block_input_on_current_thread(locked: bool) -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe { BlockInput(i32::from(locked)) } != 0 {
        CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(locked));
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if !locked && code == ERROR_SUCCESS.0 {
        let was_held = CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.get());
        if !was_held {
            CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(false));
            return Ok(());
        }
        return Err(InfraError::SystemControl {
            action: "lock_remote_input",
            reason: "Win32 BlockInput(FALSE) 返回失败且 GetLastError=0，线程仍持有锁定，保留恢复责任重试"
                .to_owned(),
        });
    }
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action: "lock_remote_input",
            reason: "锁定/解锁远端物理键鼠（BlockInput）需要管理员或系统服务权限".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action: "lock_remote_input",
        reason: format!("Win32 BlockInput({locked}) 执行失败（OS 错误码 {code}）"),
    })
}

/// 查询当前进程令牌是否已提权。
pub(crate) fn is_current_process_elevated() -> Result<bool, InfraError> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|err| {
        InfraError::SystemControl {
            action: "token_elevation",
            reason: format!("打开进程令牌失败：{err}"),
        }
    })?;
    let _token_guard = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .map_err(|err| InfraError::SystemControl {
        action: "token_elevation",
        reason: format!("查询进程提权状态失败：{err}"),
    })?;
    Ok(elevation.TokenIsElevated != 0)
}

fn enable_shutdown_privilege(action: &'static str) -> Result<(), InfraError> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .map_err(|err| InfraError::PermissionDenied {
        action,
        reason: format!("打开进程令牌失败：{err}"),
    })?;
    let _token_guard = OwnedHandle(token);
    let priv_name = to_wide_null("SeShutdownPrivilege");
    let mut luid = LUID::default();
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
        .map_err(|err| InfraError::SystemControl {
            action,
            reason: format!("查询 SeShutdownPrivilege LUID 失败：{err}"),
        })?;
    let mut tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        ..Default::default()
    };
    tp.Privileges[0].Luid = luid;
    tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    unsafe { SetLastError(0) };
    unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.map_err(|err| {
        InfraError::PermissionDenied {
            action,
            reason: format!("启用 SeShutdownPrivilege 失败：{err}"),
        }
    })?;
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前令牌未分配 SeShutdownPrivilege，请以管理员或系统服务运行".to_owned(),
        });
    }
    Ok(())
}

struct ComInitGuard {
    should_uninit: bool,
}
impl ComInitGuard {
    fn init_mta() -> Result<Self, InfraError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("初始化 COM 失败：{hr:?}"),
            })
        }
    }
}
impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct OwnedCoTaskMem(PWSTR);
impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
        }
    }
}

fn mute_render_role(
    enumerator: &IMMDeviceEnumerator,
    role: ERole,
    muted: bool,
    skip_device_id: Option<&str>,
) -> Result<Option<(String, bool)>, InfraError> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.map_err(|err| {
        InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("获取默认音频输出设备失败：{err}"),
        }
    })?;
    let id_ptr = unsafe { device.GetId() }.map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("读取默认音频输出设备 ID 失败：{err}"),
    })?;
    let id_guard = OwnedCoTaskMem(id_ptr);
    let device_id = unsafe { id_guard.0.to_string() }.unwrap_or_default();
    if skip_device_id.is_some_and(|existing| !device_id.is_empty() && existing == device_id) {
        return Ok(None);
    }
    let volume: IAudioEndpointVolume =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("激活 IAudioEndpointVolume 失败：{err}"),
        })?;
    let previous = unsafe { volume.GetMute() }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("读取扬声器静音状态失败：{err}"),
        })?
        .as_bool();
    unsafe { volume.SetMute(muted, ptr::null()) }.map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("设置扬声器静音失败：{err}"),
    })?;
    Ok(Some((device_id, previous)))
}

/// 同时检查并设置 `eConsole` 与 `eMultimedia` 默认渲染端点的静音开关。
pub(crate) fn set_default_render_audio_muted(muted: bool) -> Result<bool, InfraError> {
    let _com_guard = ComInitGuard::init_mta()?;
    {
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("创建 IMMDeviceEnumerator 失败：{err}"),
        })?;
        let (console_id, console_prev) = match mute_render_role(&enumerator, eConsole, muted, None)
        {
            Ok(Some((id, prev))) => (Some(id), Some(prev)),
            Ok(None) => (None, None),
            Err(console_err) => {
                return match mute_render_role(&enumerator, eMultimedia, muted, None) {
                    Ok(Some((_, prev))) => Ok(prev),
                    _ => Err(console_err),
                };
            }
        };
        let _ = mute_render_role(&enumerator, eMultimedia, muted, console_id.as_deref());
        Ok(console_prev.unwrap_or(false))
    }
}

/// 只读探测当前宿主机是否存在可用或可握手的 IddCx 虚拟显示器驱动。
pub(crate) fn has_virtual_display_driver() -> bool {
    crate::platform::virtual_display_win::has_usable_windows_virtual_display()
}

/// 在当前线程调用 Win32 `SetThreadExecutionState`。
pub(crate) fn set_thread_execution_state(inhibit: bool) -> Result<(), InfraError> {
    let flags = if inhibit {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    if unsafe { SetThreadExecutionState(flags) } == 0 {
        return Err(InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason: format!("Win32 SetThreadExecutionState(0x{flags:08X}) 执行失败"),
        });
    }
    Ok(())
}

pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
