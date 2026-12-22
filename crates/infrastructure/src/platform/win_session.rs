//! Windows Session 0 交互式会话监控、UAC/锁屏安全桌面探测与 `CreateProcessAsUserW` Worker 派生。
//!
//! 关键安全机制：
//! - 通过 `WTSGetActiveConsoleSessionId` 跟踪活跃控制台会话 ID；
//! - 结合 `WTSQuerySessionInformationW(WTSSessionInfoEx)` 锁屏态与 `OpenInputDesktop`/`GetUserObjectInformationW`
//!   识别 `"Winlogon"` 安全桌面（UAC 提权框、锁屏界面、Ctrl+Alt+Del）；
//! - 优先调用 `WTSQueryUserToken`，锁屏无登录用户时安全回退为复制当前 SYSTEM 令牌并绑定目标 `TokenSessionId`，
//!   再通过 `CreateProcessAsUserW` 显式配置 `winsta0\\default` 拉起交互式 Worker 进程。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::error::InfraError;

/// Windows 交互式默认桌面名称（用于 `STARTUPINFOW::lpDesktop`）。
pub const WINDOWS_DEFAULT_DESKTOP: &str = "winsta0\\default";

/// Windows 安全桌面名称（UAC / 锁屏 / Winlogon）。
pub const WINDOWS_WINLOGON_DESKTOP: &str = "winsta0\\winlogon";

/// 当前输入桌面类型分类。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DesktopKind {
    /// 常规用户交互式桌面（`Default`）。
    InteractiveDefault,
    /// 安全桌面（`Winlogon`：锁屏界面、UAC 提权弹窗、Ctrl+Alt+Del）。
    SecureWinlogon,
    /// 屏幕保护桌面（`Screen-saver`）。
    ScreenSaver,
    /// 无活跃控制台会话或已断开。
    Disconnected,
    /// 未识别或跨会话无法直接查询桌面名称时的兜底分类。
    Unknown(String),
}

impl DesktopKind {
    /// 判断当前桌面是否处于需要提权/安全桌面感知的受保护状态。
    pub fn is_secure(&self) -> bool {
        matches!(self, Self::SecureWinlogon)
    }

    /// 根据 Win32 `GetUserObjectInformationW(UOI_NAME)` 返回的原始桌面名做标准化分类。
    pub fn from_desktop_name(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("default") {
            Self::InteractiveDefault
        } else if trimmed.eq_ignore_ascii_case("winlogon") {
            Self::SecureWinlogon
        } else if trimmed.eq_ignore_ascii_case("screen-saver") {
            Self::ScreenSaver
        } else if trimmed.is_empty() {
            Self::Disconnected
        } else {
            Self::Unknown(trimmed.to_owned())
        }
    }
}

/// 单次轮询采集到的控制台会话与桌面状态快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionSnapshot {
    pub active_console_session_id: Option<u32>,
    pub desktop: DesktopKind,
    pub session_locked: bool,
}

/// 受 Session 0 监管器托管的子 Worker 进程句柄抽象，便于测试注入模拟进程而不拉起真实子进程。
pub trait ManagedWorkerProcess: Send {
    /// 返回子进程 PID。
    fn pid(&self) -> u32;

    /// 返回该 Worker 绑定的目标 Windows 会话 ID。
    fn session_id(&self) -> u32;

    /// 返回该 Worker 启动时配置的桌面目标（典型为 `winsta0\\default`）。
    fn desktop(&self) -> &str;

    /// 查询子进程是否仍在运行。
    fn is_alive(&self) -> bool;

    /// 在有界时间内优雅或强制终止该子进程并回收句柄。
    fn terminate(&mut self, deadline: Duration) -> Result<(), InfraError>;
}

/// Session 0 监管器平台后端抽象：生产使用真实 Win32 WTS/Token/CreateProcessAsUserW，测试可注入确定性 Mock。
pub trait SessionSupervisorBackend: Send + Sync {
    /// 采集当前活跃控制台会话与安全桌面状态快照。
    fn query_session(&self) -> SessionSnapshot;

    /// 在指定 `session_id` 与目标桌面上派生一个新的交互式 `--worker` 进程。
    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError>;
}

/// 基于真实 Win32 WTS 与 `CreateProcessAsUserW` 的生产级 Session 0 监管后端。
#[derive(Clone, Debug)]
pub struct WindowsSessionSupervisorBackend {
    worker_exe: PathBuf,
    base_worker_args: Vec<String>,
}

impl WindowsSessionSupervisorBackend {
    /// 构造指定 Worker 可执行文件与基础参数的真实 Windows Session 0 后端。
    pub fn new(worker_exe: impl Into<PathBuf>, base_worker_args: Vec<String>) -> Self {
        Self {
            worker_exe: worker_exe.into(),
            base_worker_args,
        }
    }

    /// 针对指定会话和桌面拼装完整的 `--worker` 参数列表。
    pub fn build_worker_args(&self, session_id: u32, desktop: &str) -> Vec<String> {
        let mut args = vec![
            "--worker".to_owned(),
            "--session-id".to_owned(),
            session_id.to_string(),
            "--desktop".to_owned(),
            desktop.to_owned(),
        ];
        args.extend(self.base_worker_args.iter().cloned());
        args
    }
}

impl SessionSupervisorBackend for WindowsSessionSupervisorBackend {
    fn query_session(&self) -> SessionSnapshot {
        query_host_session_snapshot()
    }

    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError> {
        let args = self.build_worker_args(session_id, desktop);
        let handle = spawn_worker_in_session(session_id, &self.worker_exe, &args, desktop)?;
        Ok(Box::new(handle))
    }
}

/// 采集当前宿主控制台会话 ID、锁屏标记与输入桌面类型（完全只读，绝不改动会话状态）。
pub fn query_host_session_snapshot() -> SessionSnapshot {
    let active_console_session_id = active_console_session_id();
    let Some(session_id) = active_console_session_id else {
        return SessionSnapshot {
            active_console_session_id: None,
            desktop: DesktopKind::Disconnected,
            session_locked: false,
        };
    };
    let session_locked = is_session_locked(session_id);
    let detected = detect_input_desktop();
    let desktop = if session_locked && !matches!(detected, DesktopKind::SecureWinlogon) {
        DesktopKind::SecureWinlogon
    } else {
        detected
    };
    SessionSnapshot {
        active_console_session_id: Some(session_id),
        desktop,
        session_locked,
    }
}

/// 查询 Windows 当前活跃物理控制台会话 ID；无活跃会话时返回 `None`。
#[cfg(windows)]
pub fn active_console_session_id() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

    // SAFETY: `WTSGetActiveConsoleSessionId` 无参数、线程安全且无内存所有权转移。
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != u32::MAX).then_some(id)
}

/// 非 Windows 平台默认返回单一活跃控制台会话 `Some(0)`。
#[cfg(not(windows))]
pub fn active_console_session_id() -> Option<u32> {
    Some(0)
}

/// 显式 Windows 会话锁屏状态：WTS 查询失败或返回异常字段时必须是 `Unknown`，
/// 绝不静默视为已解锁；身份敏感的进程启动/附着/注入必须取得明确的 `Unlocked` 确认。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionLockState {
    Unlocked,
    Locked,
    Unknown,
}

/// Windows SDK `WtsApi32.h` 的会话锁屏标志：`WTS_SESSIONSTATE_LOCK = 0x00000000` 表示**已锁定**，
/// `WTS_SESSIONSTATE_UNLOCK = 0x00000001` 表示**已解锁**（两者语义与数值方向相反，极易写反）。
/// Windows 构建直接引用 `windows` crate 的 SDK 常量，非 Windows 构建使用同一镜像值保证纯逻辑可测。
#[cfg(windows)]
use windows::Win32::System::RemoteDesktop::{WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK};
#[cfg(not(windows))]
const WTS_SESSIONSTATE_LOCK: u32 = 0x0000_0000;
#[cfg(not(windows))]
const WTS_SESSIONSTATE_UNLOCK: u32 = 0x0000_0001;

/// 将 WTS `WTSSessionInfoEx` 的 Level 与 SessionFlags 纯函数归类为显式锁屏态。
/// 仅识别 `Level == 1` 且 `SessionFlags` 恰为 `WTS_SESSIONSTATE_LOCK`（锁定）或
/// `WTS_SESSIONSTATE_UNLOCK`（解锁），其余（含 `WTS_SESSIONSTATE_UNKNOWN`）一律 `Unknown`。
pub const fn parse_session_lock_state(level: u32, session_flags: i32) -> SessionLockState {
    if level != 1 {
        return SessionLockState::Unknown;
    }
    match session_flags as u32 {
        WTS_SESSIONSTATE_LOCK => SessionLockState::Locked,
        WTS_SESSIONSTATE_UNLOCK => SessionLockState::Unlocked,
        _ => SessionLockState::Unknown,
    }
}

/// 查询指定 Windows 会话当前锁屏状态（WTS 查询失败返回 `SessionLockState::Unknown`）。
#[cfg(windows)]
pub fn query_session_lock_state(session_id: u32) -> SessionLockState {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    };
    use windows::core::PWSTR;

    let mut buffer = PWSTR::null();
    let mut bytes_returned = 0u32;
    // SAFETY: 传入有效输出指针并在成功后保证调用 `WTSFreeMemory` 释放由 WTS 分配的缓冲区。
    let ok = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            session_id,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes_returned,
        )
    };
    if ok.is_err() || buffer.is_null() {
        return SessionLockState::Unknown;
    }
    let state = if usize::try_from(bytes_returned).unwrap_or(0) >= std::mem::size_of::<WTSINFOEXW>()
    {
        // SAFETY: `bytes_returned` 已验证不小于 `WTSINFOEXW` 大小且 `buffer` 非空。
        let info = unsafe { &*(buffer.0 as *const WTSINFOEXW) };
        let level = info.Level;
        if level == 1 {
            // SAFETY: `Level == 1` 时 `Data.WTSInfoExLevel1` 联合体分支有效。
            let flags = unsafe { info.Data.WTSInfoExLevel1.SessionFlags };
            parse_session_lock_state(level, flags)
        } else {
            SessionLockState::Unknown
        }
    } else {
        SessionLockState::Unknown
    };
    // SAFETY: `buffer` 由 `WTSQuerySessionInformationW` 分配且仅释放一次。
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    state
}

/// 非 Windows 平台无 Windows WTS 锁屏态语义，返回 `Unknown` 避免误判为已解锁。
#[cfg(not(windows))]
pub fn query_session_lock_state(_session_id: u32) -> SessionLockState {
    SessionLockState::Unknown
}

/// 查询指定 Windows 会话当前是否处于锁屏状态（`WTS_SESSIONSTATE_LOCK`）；
/// 向后兼容布尔接口：仅明确 `Locked` 返回 `true`，`Unknown` 不再被当作已解锁的授权依据。
#[cfg(windows)]
pub fn is_session_locked(session_id: u32) -> bool {
    query_session_lock_state(session_id) == SessionLockState::Locked
}

/// 非 Windows 平台无法查询 Windows WTS 锁屏态，返回 `false`。
#[cfg(not(windows))]
pub fn is_session_locked(_session_id: u32) -> bool {
    false
}

/// 探测当前活动输入桌面类型（如 `"Default"`、`"Winlogon"` UAC/锁屏安全桌面）。
#[cfg(windows)]
pub fn detect_input_desktop() -> DesktopKind {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(h_desktop: isize) -> i32;
    }

    // SAFETY: 仅请求只读 `DESKTOP_READOBJECTS` 打开当前输入桌面句柄，退出前立即关闭。
    let hdesk = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if hdesk == 0 {
        return DesktopKind::Unknown("inaccessible-from-current-session".to_owned());
    }

    let mut name_buf = [0u16; 128];
    let mut needed = 0u32;
    let byte_len = u32::try_from(std::mem::size_of_val(&name_buf)).unwrap_or(256);
    // SAFETY: `name_buf` 栈上有效，`byte_len` 为其字节容量。
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            byte_len,
            &mut needed,
        )
    };
    // SAFETY: `hdesk` 非空且仅关闭一次。
    unsafe {
        let _ = CloseDesktop(hdesk);
    }

    if ok == 0 {
        return DesktopKind::Unknown("query-failed".to_owned());
    }
    let end = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..end]);
    DesktopKind::from_desktop_name(&name)
}

/// 非 Windows 平台默认视作常规交互式桌面。
#[cfg(not(windows))]
pub fn detect_input_desktop() -> DesktopKind {
    DesktopKind::InteractiveDefault
}

// Windows 桌面句柄相关的原始 Win32 定义，供线程桌面守卫与附着同步共用。
#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
    fn SetThreadDesktop(h_desktop: isize) -> i32;
    fn CloseDesktop(h_desktop: isize) -> i32;
    fn GetThreadDesktop(thread_id: u32) -> isize;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// 当前 OS 线程持有的唯一 `HDESK` 所有权记录。
///
/// Windows 规定：`CloseDesktop` 仅在该桌面不再被任何线程附着时才能成功；若线程仍附着于
/// `owned`，`CloseDesktop` 会返回 `ERROR_BUSY (170)` 并导致句柄泄漏。因此这里保留原始桌面
/// 句柄 `original`（由系统拥有，绝不关闭）与当前自打开句柄 `owned`，仅在 `SetThreadDesktop`
/// 切换到新桌面成功后关闭旧句柄，并在线程退出 `Drop` 时先切回 `original` 再关闭 `owned`。
#[cfg(windows)]
struct ThreadInputDesktopGuard {
    original: isize,
    owned: isize,
}

#[cfg(windows)]
impl Drop for ThreadInputDesktopGuard {
    /// 线程退出时先脱离 `owned` 再关闭，避免 `CloseDesktop` 因线程仍附着而 `ERROR_BUSY` 泄漏。
    fn drop(&mut self) {
        // SAFETY: `original` 为 `GetThreadDesktop` 返回的系统拥有句柄（仅用于切换，绝不关闭）；
        // `owned` 为本线程独占打开且已不再附着后释放一次。
        unsafe {
            if self.original != 0 {
                let _ = SetThreadDesktop(self.original);
            }
            if self.owned != 0 {
                let _ = CloseDesktop(self.owned);
            }
        }
    }
}

#[cfg(windows)]
thread_local! {
    static THREAD_INPUT_DESKTOP: std::cell::RefCell<Option<ThreadInputDesktopGuard>> =
        const { std::cell::RefCell::new(None) };
}

/// 将当前调用 OS 线程动态附着至最新活动输入桌面（`OpenInputDesktop` + `SetThreadDesktop`），
/// 供剪贴板工作线程、隐私幕布线程等长期存活线程在 `Winlogon` ↔ `Default` 切换后实时跟随当前桌面。
///
/// 通过线程局部守卫延迟关闭此前打开的 `HDESK`：新桌面附着成功后才关闭旧句柄（此时旧句柄已
/// 脱离线程，`CloseDesktop` 才能成功），线程退出时先切回原始桌面再关闭最后持有的句柄。
#[cfg(windows)]
pub fn sync_current_thread_to_active_input_desktop() -> bool {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;

    // SAFETY: 打开当前活动输入桌面句柄；所有权随后转移至线程局部守卫或失败时立即关闭。
    let hdesk = unsafe { OpenInputDesktop(0, 0, GENERIC_ALL_ACCESS) };
    if hdesk == 0 {
        return false;
    }

    THREAD_INPUT_DESKTOP.with(|slot| {
        let mut guard = slot.borrow_mut();
        let original = match guard.as_ref() {
            Some(existing) => existing.original,
            // SAFETY: `GetThreadDesktop` 返回系统拥有的桌面句柄，仅记录用于线程退出时切回。
            None => unsafe { GetThreadDesktop(GetCurrentThreadId()) },
        };
        // SAFETY: 新线程桌面无窗口/钩子，附着失败时由下方立即关闭 `hdesk`。
        let attached = unsafe { SetThreadDesktop(hdesk) } != 0;
        if !attached {
            // SAFETY: `hdesk` 未被附着，立即关闭不泄漏，且不触碰已有 `owned`。
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return false;
        }

        let previous_owned = match guard.as_mut() {
            Some(existing) => {
                let old = existing.owned;
                existing.owned = hdesk;
                old
            }
            None => {
                *guard = Some(ThreadInputDesktopGuard {
                    original,
                    owned: hdesk,
                });
                0
            }
        };
        if previous_owned != 0 {
            // SAFETY: 线程已切换到 `hdesk`，`previous_owned` 已脱离，`CloseDesktop` 可干净关闭。
            unsafe {
                let _ = CloseDesktop(previous_owned);
            }
        }
        true
    })
}

/// 非 Windows 平台空操作返回 `false`。
#[cfg(not(windows))]
pub fn sync_current_thread_to_active_input_desktop() -> bool {
    false
}

/// 当前物理控制台已登录交互式用户的标准目录集合（供 `LocalSystem` 服务定位真实用户目录）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveConsoleUserDirs {
    /// 解析该快照时的活动物理控制台会话 ID，用于后续活体身份核验。
    pub session_id: Option<u32>,
    /// 活动控制台登录用户的真实 SID（用于限制 ProfileList 兜底，禁止跨用户漂移）。
    pub user_sid: Option<String>,
    pub profile: Option<PathBuf>,
    pub desktop: Option<PathBuf>,
    pub downloads: Option<PathBuf>,
    pub documents: Option<PathBuf>,
    pub pictures: Option<PathBuf>,
    pub videos: Option<PathBuf>,
    pub music: Option<PathBuf>,
}

/// 同一次 WTS 查询得到的已验证交互用户上下文；令牌仅在当前内部调用链中持有并自动关闭。
#[cfg(windows)]
struct ActiveConsoleUserContext {
    session_id: u32,
    token: OwnedWinHandle,
    user_sid: String,
}

/// 只读查询当前活动物理控制台的会话 ID 与已验证交互用户 SID，供目录快照和活体身份核验复用。
#[cfg(windows)]
fn query_active_console_user_context() -> Option<ActiveConsoleUserContext> {
    use core::ffi::c_void;
    use windows::Win32::Foundation::HANDLE;

    #[link(name = "wtsapi32")]
    unsafe extern "system" {
        fn WTSQueryUserToken(session_id: u32, ph_token: *mut *mut c_void) -> i32;
    }

    let Some(session_id) = active_console_session_id() else {
        tracing::debug!(stage = "active_console_session", "无活跃物理控制台会话");
        return None;
    };
    let mut raw_token: *mut c_void = core::ptr::null_mut();
    // SAFETY: 仅查询当前活动物理控制台会话的真实登录用户令牌，并立即交由 `OwnedWinHandle` 托管关闭。
    let ok = unsafe { WTSQueryUserToken(session_id, &mut raw_token) };
    if ok == 0 || raw_token.is_null() {
        let error_code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        tracing::debug!(
            stage = "wts_query_user_token",
            error_code,
            "活动控制台会话没有可查询的登录用户令牌"
        );
        return None;
    }
    let token = OwnedWinHandle(HANDLE(raw_token));
    let user_sid = crate::platform::win_user_process::token_user_sid_string_raw(raw_token);
    let Some(user_sid) =
        user_sid.filter(|sid| crate::platform::win_user_process::is_interactive_user_sid(sid))
    else {
        tracing::debug!(stage = "token_user_identity", "未取得已验证的交互用户身份");
        return None;
    };
    Some(ActiveConsoleUserContext {
        session_id,
        token,
        user_sid,
    })
}

/// 返回当前活跃物理控制台的 `(session_id, verified_interactive_user_sid)`；无已验证用户时返回 `None`。
#[cfg(windows)]
pub fn resolve_active_console_user_identity() -> Option<(u32, String)> {
    let context = query_active_console_user_context()?;
    Some((context.session_id, context.user_sid))
}

/// 非 Windows 平台无 Windows 控制台会话令牌概念，返回 `None`。
#[cfg(not(windows))]
pub fn resolve_active_console_user_identity() -> Option<(u32, String)> {
    None
}

/// 在 Windows `LocalSystem` 服务上下文中通过已验证用户令牌与 `SHGetKnownFolderPath`
/// 解析当前物理控制台登录用户的真实 Known Folder；绝不根据 ProfileList 或目录名猜测归属。
#[cfg(windows)]
pub fn resolve_active_console_user_known_dirs() -> Option<ActiveConsoleUserDirs> {
    use core::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GuidRaw {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Profile  {5E6C858F-0E22-4760-9AFE-EA3317B67173}
    const FOLDERID_PROFILE: GuidRaw = GuidRaw {
        data1: 0x5E6C_858F,
        data2: 0x0E22,
        data3: 0x4760,
        data4: [0x9A, 0xFE, 0xEA, 0x33, 0x17, 0xB6, 0x71, 0x73],
    };
    // FOLDERID_Desktop  {B4BFCC3A-DB2C-424C-B029-7FE99A87C641}
    const FOLDERID_DESKTOP: GuidRaw = GuidRaw {
        data1: 0xB4BF_CC3A,
        data2: 0xDB2C,
        data3: 0x424C,
        data4: [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41],
    };
    // FOLDERID_Downloads {374DE290-123F-4565-9164-39C4925E467B}
    const FOLDERID_DOWNLOADS: GuidRaw = GuidRaw {
        data1: 0x374D_E290,
        data2: 0x123F,
        data3: 0x4565,
        data4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };
    // FOLDERID_Documents {FDD39AD0-238F-46AF-ADB4-6C85480369C7}
    const FOLDERID_DOCUMENTS: GuidRaw = GuidRaw {
        data1: 0xFDD3_9AD0,
        data2: 0x238F,
        data3: 0x46AF,
        data4: [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7],
    };
    // FOLDERID_Pictures {33E28130-4E1E-4676-835A-98395C3BC3BB}
    const FOLDERID_PICTURES: GuidRaw = GuidRaw {
        data1: 0x33E2_8130,
        data2: 0x4E1E,
        data3: 0x4676,
        data4: [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB],
    };
    // FOLDERID_Videos {18989B1D-99B5-455B-841C-AB7C74E4DDFC}
    const FOLDERID_VIDEOS: GuidRaw = GuidRaw {
        data1: 0x1898_9B1D,
        data2: 0x99B5,
        data3: 0x455B,
        data4: [0x84, 0x1C, 0xAB, 0x7C, 0x74, 0xE4, 0xDD, 0xFC],
    };
    // FOLDERID_Music {4BD8D571-6D19-48D3-BE97-422220080E43}
    const FOLDERID_MUSIC: GuidRaw = GuidRaw {
        data1: 0x4BD8_D571,
        data2: 0x6D19,
        data3: 0x48D3,
        data4: [0xBE, 0x97, 0x42, 0x22, 0x20, 0x08, 0x0E, 0x43],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const GuidRaw,
            dw_flags: u32,
            h_token: *mut c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    unsafe fn query_folder(
        token: *mut c_void,
        guid: &GuidRaw,
        stage: &'static str,
    ) -> Option<PathBuf> {
        let mut raw_ptr: *mut u16 = core::ptr::null_mut();
        // SAFETY: `guid` 指向有效静态 GUID，`token` 为已打开的用户令牌，返回指针立即通过 `CoTaskMemFree` 释放。
        let hr = unsafe { SHGetKnownFolderPath(guid, 0, token, &mut raw_ptr) };
        if hr != 0 {
            tracing::debug!(stage, hresult = hr, "解析活动控制台用户 Known Folder 失败");
            return None;
        }
        if raw_ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while len < 32_768 && unsafe { *raw_ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { core::slice::from_raw_parts(raw_ptr, len) };
        let path_str = String::from_utf16_lossy(slice);
        // SAFETY: `raw_ptr` 由 `SHGetKnownFolderPath` 分配，此处仅释放一次。
        unsafe { CoTaskMemFree(raw_ptr.cast()) };
        let trimmed = path_str.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }

    let ActiveConsoleUserContext {
        session_id,
        token,
        user_sid,
    } = query_active_console_user_context()?;
    // `token` 在全部 Known Folder 查询期间存活，原始句柄仅用于只读查询。
    let raw_token = token.0.0;
    let dirs = ActiveConsoleUserDirs {
        session_id: Some(session_id),
        user_sid: Some(user_sid),
        profile: unsafe { query_folder(raw_token, &FOLDERID_PROFILE, "folder_profile") },
        desktop: unsafe { query_folder(raw_token, &FOLDERID_DESKTOP, "folder_desktop") },
        downloads: unsafe { query_folder(raw_token, &FOLDERID_DOWNLOADS, "folder_downloads") },
        documents: unsafe { query_folder(raw_token, &FOLDERID_DOCUMENTS, "folder_documents") },
        pictures: unsafe { query_folder(raw_token, &FOLDERID_PICTURES, "folder_pictures") },
        videos: unsafe { query_folder(raw_token, &FOLDERID_VIDEOS, "folder_videos") },
        music: unsafe { query_folder(raw_token, &FOLDERID_MUSIC, "folder_music") },
    };
    if dirs.profile.is_none()
        && dirs.desktop.is_none()
        && dirs.downloads.is_none()
        && dirs.documents.is_none()
        && dirs.pictures.is_none()
        && dirs.videos.is_none()
        && dirs.music.is_none()
    {
        None
    } else {
        Some(dirs)
    }
}

/// 非 Windows 平台无 Windows 控制台会话令牌概念，返回 `None`。
#[cfg(not(windows))]
pub fn resolve_active_console_user_known_dirs() -> Option<ActiveConsoleUserDirs> {
    None
}

/// 读取当前进程令牌所属 SID，仅当其为真实非 `SYSTEM` 交互用户时返回（用于限制 ProfileList 兜底）。
#[cfg(windows)]
pub fn current_process_non_system_user_sid() -> Option<String> {
    use windows::Win32::Security::TOKEN_QUERY;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut raw_token = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: 打开当前进程只读查询令牌，成功后立即交由 `OwnedWinHandle` 关闭。
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    if opened.is_err() || raw_token.is_invalid() {
        return None;
    }
    let guard = OwnedWinHandle(raw_token);
    let sid = crate::platform::win_user_process::token_user_sid_string_raw(guard.0.0)?;
    crate::platform::win_user_process::is_interactive_user_sid(&sid).then_some(sid)
}

/// 非 Windows 平台不存在 Windows 登录 SID。
#[cfg(not(windows))]
pub fn current_process_non_system_user_sid() -> Option<String> {
    None
}

/// 跨会话派生的真实 Windows 子进程句柄，退出作用域时自动 `CloseHandle` 绝不泄漏内核句柄。
pub struct SpawnedWorkerHandle {
    pid: u32,
    session_id: u32,
    desktop: String,
    #[cfg(windows)]
    process_handle: OwnedWinHandle,
}

impl ManagedWorkerProcess for SpawnedWorkerHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn session_id(&self) -> u32 {
        self.session_id
    }

    fn desktop(&self) -> &str {
        &self.desktop
    }

    #[cfg(windows)]
    fn is_alive(&self) -> bool {
        use windows::Win32::{Foundation::STILL_ACTIVE, System::Threading::GetExitCodeProcess};

        let mut exit_code = 0u32;
        // SAFETY: `process_handle` 由 `CreateProcessAsUserW` 返回且尚未关闭。
        let ok = unsafe { GetExitCodeProcess(self.process_handle.0, &mut exit_code) };
        ok.is_ok() && exit_code == STILL_ACTIVE.0 as u32
    }

    #[cfg(not(windows))]
    fn is_alive(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn terminate(&mut self, deadline: Duration) -> Result<(), InfraError> {
        use windows::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{TerminateProcess, WaitForSingleObject},
        };

        if !self.is_alive() {
            return Ok(());
        }
        // SAFETY: 终止本服务派生的子 Worker 进程。
        unsafe { TerminateProcess(self.process_handle.0, 0) }.map_err(|err| {
            InfraError::InvalidInput {
                field: "worker_process",
                reason: format!(
                    "Failed to terminate the Worker process (pid={}): {err}",
                    self.pid
                ),
            }
        })?;
        let wait_ms = u32::try_from(deadline.as_millis())
            .unwrap_or(5_000)
            .min(10_000);
        // SAFETY: 在有界时间内等待内核进程对象进入已信号态。
        let wait = unsafe { WaitForSingleObject(self.process_handle.0, wait_ms) };
        if wait != WAIT_OBJECT_0 {
            tracing::warn!(pid = self.pid, "等待 Worker 进程退出超时");
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn terminate(&mut self, _deadline: Duration) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 判断给定目标桌面是否为 Windows 安全桌面（`winsta0\\winlogon`），需直接使用 SYSTEM 服务令牌跳过普通用户令牌。
pub fn should_use_system_token_for_desktop(desktop: &str) -> bool {
    desktop
        .trim()
        .eq_ignore_ascii_case(WINDOWS_WINLOGON_DESKTOP)
}

/// 在 Windows Session 0 服务上下文中统一使用 `LocalSystem` 服务令牌（绑定目标 `TokenSessionId` 并开启 `TokenUIAccess = 1`），
/// 配合 `DuplicateTokenEx` + `CreateProcessAsUserW` 拉起目标会话与桌面的交互式 Worker 进程：
/// - 彻底避免普通 `WTSQueryUserToken`（Medium IL）被管理员窗口、UAC 弹窗及 Windows 系统截屏覆盖层
///   （`ScreenClippingHost.exe` 等 `uiAccess=true` 高 Z-Band 窗口）通过 UIPI 拦截 `SendInput`；
/// - 远程持久化终端仍由独立 `--terminal-helper`（严格走 `WTSQueryUserToken` 非 `SYSTEM` 令牌）隔离，安全边界不变。
#[cfg(windows)]
pub fn spawn_worker_in_session(
    session_id: u32,
    exe_path: &Path,
    args: &[String],
    desktop: &str,
) -> Result<SpawnedWorkerHandle, InfraError> {
    use windows::Win32::{
        Foundation::HANDLE,
        Security::{
            DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS,
            TokenPrimary, TokenSessionId, TokenUIAccess,
        },
        System::Threading::{
            CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
            PROCESS_INFORMATION, STARTUPINFOW,
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    let cmd_line = build_worker_command_line(exe_path, args)?;
    let target_desktop = if desktop.trim().is_empty() {
        WINDOWS_DEFAULT_DESKTOP
    } else {
        desktop.trim()
    };

    // 1. 统一打开当前 LocalSystem 服务进程令牌：无论目标为 `winsta0\default` 还是 `winsta0\winlogon`，
    //    Worker 均需具备跨 UIPI 与系统截屏/提权窗口的输入注入及采集权限。
    let mut proc_token = HANDLE::default();
    // SAFETY: 获取当前 SYSTEM 服务进程令牌并交由 RAII 守卫释放。
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut proc_token) }.map_err(
        |err| InfraError::InvalidInput {
            field: "session_token",
            reason: format!(
                "Failed to get the service token needed for session {session_id}: {err}"
            ),
        },
    )?;
    let base_token = OwnedWinHandle(proc_token);

    let mut primary_raw = HANDLE::default();
    // SAFETY: 复制为主令牌以便传入 `CreateProcessAsUserW`，交由 RAII 守卫管理。
    unsafe {
        DuplicateTokenEx(
            base_token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut primary_raw,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "primary_token",
        reason: format!("Failed to duplicate the primary token: {err}"),
    })?;
    let primary_token = OwnedWinHandle(primary_raw);

    // 2. 必须将 SYSTEM 主令牌强制绑定到目标控制台会话 ID；若失败绝不静默退回 Session 0 派生。
    let sid = session_id;
    // SAFETY: `sid` 为 4 字节 `u32`，与 `TokenSessionId` 要求的 `DWORD` 布局一致。
    unsafe {
        SetTokenInformation(
            primary_token.0,
            TokenSessionId,
            (&sid as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "token_session_id",
        reason: format!("Failed to bind the service token to target session {session_id}: {err}"),
    })?;

    // 3. 启用 `TokenUIAccess = 1`（需要 LocalSystem 的 `SE_TCB_NAME` 特权），确保对 Windows 10/11
    //    `ScreenClippingHost.exe` 等 `uiAccess=true` 系统截图/辅助覆盖层也能无障碍注入键鼠；
    //    非 SYSTEM 测试环境下若返回错误仅记录 debug 日志并放行，不阻断启动。
    let ui_access = 1u32;
    // SAFETY: `ui_access` 为 4 字节 `DWORD`，与 `TokenUIAccess` 布局一致。
    if let Err(err) = unsafe {
        SetTokenInformation(
            primary_token.0,
            TokenUIAccess,
            (&ui_access as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    } {
        tracing::debug!(
            session_id,
            desktop = target_desktop,
            "为 Worker 主令牌启用 TokenUIAccess 失败（非 SYSTEM 环境下可忽略）：{err}"
        );
    }

    let mut desktop_wide = to_wide_null(target_desktop);
    let mut cmd_wide = to_wide_null(&cmd_line);
    let startup_info = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: `desktop_wide` 与 `cmd_wide` 为可变 NUL 结尾 UTF-16 缓冲并在调用期间保持存活。
    unsafe {
        CreateProcessAsUserW(
            Some(primary_token.0),
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup_info,
            &mut proc_info,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "create_process_as_user",
        reason: format!(
            "Failed to spawn the Worker process in session {session_id} ({target_desktop}): {err}"
        ),
    })?;

    // 主线程句柄无需保留，立即通过 RAII 守卫关闭；仅保留进程句柄用于存活性检查与优雅终止。
    let _thread_guard = OwnedWinHandle(proc_info.hThread);
    Ok(SpawnedWorkerHandle {
        pid: proc_info.dwProcessId,
        session_id,
        desktop: target_desktop.to_owned(),
        process_handle: OwnedWinHandle(proc_info.hProcess),
    })
}

/// 非 Windows 平台对 Windows Session 0 跨会话派生返回明确未支持提示。
#[cfg(not(windows))]
pub fn spawn_worker_in_session(
    _session_id: u32,
    exe_path: &Path,
    args: &[String],
    _desktop: &str,
) -> Result<SpawnedWorkerHandle, InfraError> {
    let _ = build_worker_command_line(exe_path, args)?;
    Err(InfraError::invalid_input(
        "platform",
        "This is not Windows, so Session 0 CreateProcessAsUserW spawning is not supported",
    ))
}

/// 按 Win32 `CommandLineToArgvW` 标准规则引用单个命令行参数（成倍转义 `"` 前及结尾闭合 `"` 前的连续 `\`）。
pub fn quote_windows_command_arg(arg: &str, force_quote: bool) -> Result<String, InfraError> {
    if arg.contains('\0') {
        return Err(InfraError::invalid_input(
            "command_arg",
            "Windows command line arguments cannot contain NUL bytes",
        ));
    }
    let needs_quotes = force_quote
        || arg.is_empty()
        || arg
            .chars()
            .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '"'));
    if !needs_quotes {
        return Ok(arg.to_owned());
    }

    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // `"` 前的每个反斜杠都须翻倍，再额外追加 1 个反斜杠转义双引号本身。
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(other);
                backslashes = 0;
            }
        }
    }
    // 闭合引号前的连续反斜杠必须翻倍，避免 `\"` 被解析成字面量引号破坏 argv 边界。
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

/// 构造遵循 `CommandLineToArgvW` 规则的 Worker 启动命令行，拒绝含 NUL 字节或空路径。
pub fn build_worker_command_line(exe_path: &Path, args: &[String]) -> Result<String, InfraError> {
    let exe = exe_path.to_str().ok_or_else(|| {
        InfraError::invalid_input(
            "exe_path",
            "The Worker executable path contains non-UTF-8 characters",
        )
    })?;
    if exe.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "exe_path",
            "The Worker executable path cannot be empty",
        ));
    }
    let mut cmd = quote_windows_command_arg(exe, true)?;
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_command_arg(arg, false)?);
    }
    Ok(cmd)
}

#[cfg(windows)]
struct OwnedWinHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 内核进程/令牌句柄可跨线程传递并安全关闭，所有权唯一。
unsafe impl Send for OwnedWinHandle {}

#[cfg(windows)]
impl Drop for OwnedWinHandle {
    /// 离开作用域时关闭 Win32 内核句柄，防止句柄泄漏。
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄有效且由本守卫独占释放一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
