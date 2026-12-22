//! Windows 任务栏分组标识（`System.AppUserModel.ID`）管理模块：
//! - 进程启动时通过 `SetCurrentProcessExplicitAppUserModelID` 为主控制台赋予稳定基线分组 ID；
//! - 打开的远程桌面主会话窗及单连接拆出的独立副屏窗口，在创建瞬间通过
//!   `SHGetPropertyStoreForWindow` + `PKEY_AppUserModel_ID` 写入与主控制台相同的 `AppUserModelID`，
//!   使 Windows 任务栏将主控台与全部远控会话窗合并为单一应用图标（Alt+Tab 仍保留独立窗口）；
//! - 独立远程应用窗口仍使用各自独立 `AppUserModelID`，保持独立任务栏分组语义；
//! - 窗口关闭前将 `PKEY_AppUserModel_ID` 清回 `VT_EMPTY`，防止长生命周期进程残留窗口属性表条目。
//!
//! 参考：`ref/OpenUU/apps/windows/OpenUUApp/Shared/Win32Interop.cs:467-602` 与 Win32 Shell Property Store 规范。
//!
//! @author kongweiguang

use nndesk_domain::SessionId;

use crate::win_window_ops::SessionWindowTarget;

/// Windows Shell 规定的 `AppUserModelID` 最大字符数上限（含段分隔点，不含末尾 NUL）。
pub const MAX_APP_USER_MODEL_ID_CHARS: usize = 128;

/// 主控制台与进程级默认 `AppUserModelID`（`Company.Product.SubProduct` 三段式）。
pub const CONSOLE_TASKBAR_APP_ID: &str = "NNDesk.Desktop.Console";

/// 会话和远端窗口双重隔离，避免同一应用的多个窗口被 Shell 合并。
pub fn standalone_app_taskbar_app_id(session_id: SessionId, window_id: u64) -> String {
    format!(
        "NNDesk.StandaloneApp.S{}.W{window_id}",
        session_id.0.simple()
    )
}

/// 临时代理没有本地启动命令，必须在公布应用身份之前禁止固定。
pub fn assign_standalone_app_taskbar_identity(
    target: &SessionWindowTarget,
    session_id: SessionId,
    window_id: u64,
) -> Result<String, String> {
    if target.session_id != session_id {
        return Err("The window does not match the remote app session".to_owned());
    }
    let app_id = standalone_app_taskbar_app_id(session_id, window_id);
    #[cfg(windows)]
    {
        let hwnd = crate::win_window_ops::resolve_verified_own_hwnd(target)?;
        win32_store::set_hwnd_app_user_model_id(hwnd, Some(&app_id), true)?;
    }
    Ok(app_id)
}

/// 远控桌面会话窗口（主会话窗与拆出的独立副屏窗口）统一使用主控制台 `AppUserModelID`。
///
/// 设计原因：Windows Shell 只按显式 `AppUserModelID` 分组合并任务栏按钮；曾为每个会话/副屏
/// 生成独立 ID，导致开启任务栏合并时主控台与远控窗口仍显示为两个不合并的 nnDesk 图标。
/// 统一复用进程级有效 ID 后，主控台、多个远控会话与副屏共享单一任务栏图标，窗口切换仍由 Shell 正常保留。
pub fn build_session_taskbar_app_id(
    _session_id: SessionId,
    _secondary_display_id: Option<u16>,
) -> String {
    CONSOLE_TASKBAR_APP_ID.to_owned()
}

/// 校验候选 `AppUserModelID` 是否符合 Windows Shell 约束（非空、`<= 128` ASCII 字符、2~4 段且仅含字母数字/连字符/下划线）。
pub fn is_valid_taskbar_app_id(app_id: &str) -> bool {
    if app_id.is_empty() || app_id.len() > MAX_APP_USER_MODEL_ID_CHARS {
        return false;
    }
    let mut segment_count = 0usize;
    for seg in app_id.split('.') {
        if seg.is_empty()
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return false;
        }
        segment_count += 1;
    }
    (2..=4).contains(&segment_count)
}

/// 在进程创建任何窗口前设置显式默认 `AppUserModelID`，为主控台与全部远控会话窗提供统一任务栏分组身份。
pub fn apply_process_taskbar_identity() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        let wide: Vec<u16> = CONSOLE_TASKBAR_APP_ID
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` 为以 NUL 结尾的只读 UTF-16 切片，生命周期覆盖本次同步系统调用。
        let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(wide.as_ptr()) };
        if hr < 0 {
            tracing::debug!(
                hr,
                "Setting the explicit process AppUserModelID returned a non-success status"
            );
        }
    }
}

/// 为指定远程会话窗口（或拆出的独立副屏窗口）写入与主控制台一致的 `AppUserModelID`，返回实际赋予的 ID。
///
/// 非 Windows 平台仍返回计算出的逻辑 ID（零副作用），保持调用点跨平台无条件简洁接线。
pub fn assign_session_window_taskbar_identity(
    target: &SessionWindowTarget,
) -> Result<String, String> {
    let app_id = build_session_taskbar_app_id(target.session_id, target.secondary_display_id);
    #[cfg(windows)]
    {
        let hwnd = crate::win_window_ops::resolve_verified_own_hwnd(target)?;
        win32_store::set_hwnd_app_user_model_id(hwnd, Some(&app_id), false)?;
    }
    #[cfg(not(windows))]
    {
        if target.win32_hwnd.is_none()
            && target.appkit_ns_view.is_none()
            && target.x11_window.is_none()
        {
            return Err(
                "The current session is not bound to a valid native window handle yet".to_owned(),
            );
        }
    }
    Ok(app_id)
}

/// 读取指定远程会话窗口当前在 Win32 Shell Property Store 中登记的 `AppUserModelID`（供诊断与集成测试回读核验）。
pub fn read_session_window_taskbar_identity(
    target: &SessionWindowTarget,
) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let hwnd = crate::win_window_ops::resolve_verified_own_hwnd(target)?;
        win32_store::get_hwnd_app_user_model_id(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = target;
        Ok(None)
    }
}

/// 销毁窗口之前清空分组与禁止固定属性，避免 Shell 持有已失效的代理身份。
pub fn clear_session_window_taskbar_identity(target: &SessionWindowTarget) {
    #[cfg(windows)]
    if let Ok(hwnd) = crate::win_window_ops::resolve_verified_own_hwnd(target)
        && let Err(error) = win32_store::set_hwnd_app_user_model_id(hwnd, None, false)
    {
        tracing::warn!(%error, "Failed to clear the window taskbar identity");
    }
    #[cfg(not(windows))]
    let _ = target;
}

#[cfg(windows)]
mod win32_store {
    use core::ffi::c_void;

    use windows_sys::{
        Win32::{
            Foundation::{HWND, PROPERTYKEY},
            System::{
                Com::{
                    CoTaskMemAlloc,
                    StructuredStorage::{PROPVARIANT, PropVariantClear},
                },
                Variant::{VT_BOOL, VT_LPWSTR},
            },
            UI::Shell::PropertiesSystem::SHGetPropertyStoreForWindow,
        },
        core::{GUID, HRESULT, IUnknown_Vtbl},
    };

    use super::is_valid_taskbar_app_id;

    /// `IPropertyStore` COM 接口 GUID：`{886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}`。
    const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);

    /// `System.AppUserModel.ID` 属性键：`fmtid = {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, pid = 5`。
    const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

    const PREVENT_PINNING: PROPERTYKEY = PROPERTYKEY {
        pid: 9,
        ..PKEY_APP_USER_MODEL_ID
    };

    /// Win32 `propsys.h` 定义的 `IPropertyStore` 虚函数表布局（严格对齐 `IUnknown` + 5 个顺序方法）。
    #[repr(C)]
    struct IPropertyStoreVtbl {
        base: IUnknown_Vtbl,
        get_count: unsafe extern "system" fn(this: *mut c_void, count: *mut u32) -> HRESULT,
        get_at: unsafe extern "system" fn(
            this: *mut c_void,
            prop_ix: u32,
            key: *mut PROPERTYKEY,
        ) -> HRESULT,
        get_value: unsafe extern "system" fn(
            this: *mut c_void,
            key: *const PROPERTYKEY,
            pv: *mut PROPVARIANT,
        ) -> HRESULT,
        set_value: unsafe extern "system" fn(
            this: *mut c_void,
            key: *const PROPERTYKEY,
            pv: *const PROPVARIANT,
        ) -> HRESULT,
        commit: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    struct RawPropertyStore {
        vtbl: *const IPropertyStoreVtbl,
    }

    /// RAII 封装：确保任何分支退出时必然调用 `IUnknown::Release` 释放窗口 `IPropertyStore`。
    struct PropertyStoreGuard(*mut RawPropertyStore);

    impl PropertyStoreGuard {
        fn open(hwnd: HWND) -> Result<Self, String> {
            let mut raw: *mut c_void = core::ptr::null_mut();
            // SAFETY: `hwnd` 已在调用方通过 `IsWindow` 与本进程 PID 校验；传入精确 `IID_IPROPERTY_STORE` 获取 COM 指针。
            let hr = unsafe { SHGetPropertyStoreForWindow(hwnd, &IID_IPROPERTY_STORE, &mut raw) };
            if hr < 0 || raw.is_null() {
                return Err(format!(
                    "Failed to get the window IPropertyStore (HRESULT=0x{hr:08X})"
                ));
            }
            Ok(Self(raw.cast::<RawPropertyStore>()))
        }

        fn vtbl(&self) -> &IPropertyStoreVtbl {
            // SAFETY: `SHGetPropertyStoreForWindow` 成功返回的 COM 对象头指针指向有效静态虚表。
            unsafe { &*(*self.0).vtbl }
        }

        fn as_void(&self) -> *mut c_void {
            self.0.cast::<c_void>()
        }
    }

    impl Drop for PropertyStoreGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 构造成功后本守卫独占一次 COM 引用计数，析构时精确释放一次。
                unsafe {
                    let release = (*(*self.0).vtbl).base.Release;
                    release(self.0.cast::<c_void>());
                }
            }
        }
    }

    /// Shell 要求先写禁止固定标志再写 ID；清理时两项都使用空变体。
    pub(super) fn set_hwnd_app_user_model_id(
        hwnd: HWND,
        app_id: Option<&str>,
        transient: bool,
    ) -> Result<(), String> {
        if let Some(id) = app_id
            && !is_valid_taskbar_app_id(id)
        {
            return Err(format!("Invalid AppUserModelID format: {id}"));
        }
        let store = PropertyStoreGuard::open(hwnd)?;
        let mut pv = PROPVARIANT::default();

        if let Some(id) = app_id {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = wide.len() * core::mem::size_of::<u16>();
            // SAFETY: 使用 COM 标准分配器申请 `VT_LPWSTR` 缓冲区，交由 `PropVariantClear` 统一 `CoTaskMemFree`。
            let buf = unsafe { CoTaskMemAlloc(byte_len) }.cast::<u16>();
            if buf.is_null() {
                return Err("Failed to allocate COM memory for the AppUserModelID".to_owned());
            }
            // SAFETY: `buf` 非空且容量恰好为 `wide.len()` 个 `u16`；完成后所有权移交 `pv`。
            unsafe {
                core::ptr::copy_nonoverlapping(wide.as_ptr(), buf, wide.len());
                pv.Anonymous.Anonymous.vt = VT_LPWSTR;
                pv.Anonymous.Anonymous.Anonymous.pwszVal = buf;
            }
        }

        // SAFETY: `store` 与 `pv` 均有效；无论 `SetValue`/`Commit` 成败，统一执行 `PropVariantClear` 释放 COM 字符串。
        let mut pin = PROPVARIANT::default();
        let (pin_hr, set_hr, commit_hr) = unsafe {
            if transient {
                pin.Anonymous.Anonymous.vt = VT_BOOL;
                pin.Anonymous.Anonymous.Anonymous.boolVal = -1;
            }
            let set = store.vtbl().set_value;
            let pin_hr = set(store.as_void(), &PREVENT_PINNING, &pin);
            let set_hr = if pin_hr >= 0 || app_id.is_none() {
                set(store.as_void(), &PKEY_APP_USER_MODEL_ID, &pv)
            } else {
                pin_hr
            };
            let commit_hr = if set_hr >= 0 {
                (store.vtbl().commit)(store.as_void())
            } else {
                0
            };
            let _ = PropVariantClear(&mut pv);
            (pin_hr, set_hr, commit_hr)
        };
        if pin_hr < 0 {
            return Err(format!(
                "Failed to write PreventPinning (HRESULT=0x{pin_hr:08X})"
            ));
        }
        if set_hr < 0 {
            return Err(format!(
                "Failed to write the window PKEY_AppUserModel_ID (HRESULT=0x{set_hr:08X})"
            ));
        }
        if commit_hr < 0 {
            return Err(format!(
                "Failed to commit the window IPropertyStore::Commit (HRESULT=0x{commit_hr:08X})"
            ));
        }
        Ok(())
    }

    /// 从窗口属性存储回读当前 `PKEY_AppUserModel_ID`（若为 `VT_EMPTY` 返回 `Ok(None)`）。
    pub(super) fn get_hwnd_app_user_model_id(hwnd: HWND) -> Result<Option<String>, String> {
        let store = PropertyStoreGuard::open(hwnd)?;
        let mut pv = PROPVARIANT::default();
        // SAFETY: `pv` 为零初始化栈上 `PROPVARIANT`，读取后无条件调用 `PropVariantClear` 释放内部缓冲区。
        let hr =
            unsafe { (store.vtbl().get_value)(store.as_void(), &PKEY_APP_USER_MODEL_ID, &mut pv) };
        if hr < 0 {
            return Err(format!(
                "Failed to read the window PKEY_AppUserModel_ID (HRESULT=0x{hr:08X})"
            ));
        }
        // SAFETY: 按 `vt` 判别式安全解包 `VT_LPWSTR` 宽字符串并在退出前清理 `pv`。
        let result = unsafe {
            let out = if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
                let ptr = pv.Anonymous.Anonymous.Anonymous.pwszVal;
                if ptr.is_null() {
                    None
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = core::slice::from_raw_parts(ptr, len);
                    let decoded = String::from_utf16_lossy(slice).trim().to_owned();
                    (!decoded.is_empty()).then_some(decoded)
                }
            } else {
                None
            };
            let _ = PropVariantClear(&mut pv);
            out
        };
        Ok(result)
    }
}
