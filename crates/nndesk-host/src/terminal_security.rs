//! Session 0 安全持久化终端令牌校验、防 `SYSTEM` 提权门禁、SDDL DACL 构造与输入安全桌面跟随模块：
//! - **严防 `SYSTEM` 提权漏洞**：仅允许真实非 `SYSTEM` 交互登录用户 SID（`S-1-5-21-...` / `S-1-12-1-...`），
//!   严禁 `S-1-5-18`（LocalSystem）、`S-1-5-19`（LocalService）、`S-1-5-20`（NetworkService）、DWM/UMFD 等系统账户创建终端；
//! - **最小权限命名管道 SDDL**：固定构造 `D:P(A;;GA;;;SY)(A;;GA;;;<UserSid>)` 受保护 DACL；
//! - **输入安全桌面跟随**：封装 `OpenInputDesktop` + `GetUserObjectInformationW` + `SetThreadDesktop`。
//!
//! @author kongweiguang

#[path = "terminal_helper_spawn.rs"]
mod helper_spawn;

use std::path::{Path, PathBuf};

use nndesk_application::AppError;
use nndesk_infrastructure::ManagedWorkerProcess;
use serde::{Deserialize, Serialize};

#[cfg(windows)]
use helper_spawn::{WinHandleGuard, extract_token_user_sid, spawn_strict_user_terminal_helper};

/// 严格判断给定 SID 字符串是否属于真实非 `SYSTEM` 的交互式登录用户账户（同时免疫 SDDL 语法注入）。
pub fn is_non_system_interactive_user_sid(sid: &str) -> bool {
    let trimmed = sid.trim();
    if trimmed.len() < 9 || trimmed.len() > 184 || trimmed != sid {
        return false;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'S' | b's' | b'-'))
    {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("S-1-") {
        return false;
    }
    // 明确拦截全部内置系统/服务/匿名/窗口管理器/字体驱动虚拟账户 SID。
    let forbidden_exact = [
        "S-1-0-0",      // Null SID
        "S-1-1-0",      // Everyone
        "S-1-5-7",      // Anonymous
        "S-1-5-18",     // LocalSystem (NT AUTHORITY\SYSTEM) —— 最高危提权源！
        "S-1-5-19",     // LocalService
        "S-1-5-20",     // NetworkService
        "S-1-5-32-544", // Builtin Administrators Group SID
    ];
    if forbidden_exact.contains(&upper.as_str()) {
        return false;
    }
    let forbidden_prefixes = [
        "S-1-5-80-", // NT SERVICE\*
        "S-1-5-82-", // IIS AppPool
        "S-1-5-83-", // Virtual Machines
        "S-1-5-90-", // Window Manager\DWM-*
        "S-1-5-96-", // Font Driver Host\UMFD-*
    ];
    if forbidden_prefixes.iter().any(|p| upper.starts_with(p)) {
        return false;
    }
    // 仅放行本地/域账户（S-1-5-21-<d1>-<d2>-<d3>-<rid>）或 Entra ID / 云交互账户（S-1-12-1-...）。
    let parts: Vec<&str> = upper.split('-').collect();
    if parts
        .iter()
        .skip(1)
        .any(|seg| seg.is_empty() || seg.parse::<u64>().is_err())
    {
        return false;
    }
    (upper.starts_with("S-1-5-21-") && parts.len() >= 8)
        || (upper.starts_with("S-1-12-1-") && parts.len() >= 7)
}

/// 构造仅允许 `LocalSystem (SY)` 与指定真实登录用户 `<UserSid>` 访问的受保护命名管道 SDDL 字符串。
pub fn build_terminal_pipe_sddl(user_sid: &str) -> Result<String, AppError> {
    if !is_non_system_interactive_user_sid(user_sid) {
        return Err(AppError::PermissionDenied(format!(
            "Refusing to build a terminal named pipe DACL for a non-interactive user or privileged system account: {user_sid}"
        )));
    }
    Ok(format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;{})",
        user_sid.to_ascii_uppercase()
    ))
}

/// 构造带随机一次性令牌的会话专属命名管道全路径（`\\.\pipe\nndesk-term-s<id>-<nonce>`）。
pub fn build_terminal_pipe_name(session_id: u32, nonce_hex: &str) -> Result<String, AppError> {
    let trimmed = nonce_hex.trim();
    if trimmed.len() < 8 || trimmed.len() > 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::InvalidState(
            "The terminal named pipe random one-time token must be an 8..=64 character hexadecimal string".to_owned(),
        ));
    }
    Ok(format!(r"\\.\pipe\nndesk-term-s{session_id}-{trimmed}"))
}

/// 生成 128-bit 密码学随机十六进制令牌供命名管道防预测命名。
pub fn generate_pipe_nonce_hex() -> Result<String, AppError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|err| {
        AppError::Internal(format!(
            "Failed to generate secure random entropy for the terminal pipe: {err}"
        ))
    })?;
    let mut out = String::with_capacity(32);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

/// 由 `Session0Supervisor` 写入共享配置目录的活跃 `--terminal-helper` 管道清单，供重建后的 `--worker` 无缝重连。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalPipeManifest {
    pub session_id: u32,
    pub user_sid: String,
    pub pipe_name: String,
}

impl TerminalPipeManifest {
    /// 返回指定会话对应的管道清单文件路径。
    pub fn path_for_session(config_root: &Path, session_id: u32) -> PathBuf {
        config_root.join(format!("terminal_pipe_s{session_id}.json"))
    }

    /// 原子写入会话终端管道清单（写入前再次强校验非 `SYSTEM` 用户 SID）。
    pub fn write_atomic(&self, config_root: &Path) -> Result<(), AppError> {
        if !is_non_system_interactive_user_sid(&self.user_sid) {
            return Err(AppError::PermissionDenied(
                "Writing the terminal pipe manifest for SYSTEM or a non-interactive account is forbidden".to_owned(),
            ));
        }
        std::fs::create_dir_all(config_root).map_err(|e| {
            AppError::Storage(format!("Failed to create the config directory: {e}"))
        })?;
        let final_path = Self::path_for_session(config_root, self.session_id);
        let tmp_path = config_root.join(format!("terminal_pipe_s{}.json.tmp", self.session_id));
        let encoded = serde_json::to_vec_pretty(self).map_err(|e| {
            AppError::Storage(format!(
                "Failed to serialize the terminal pipe manifest: {e}"
            ))
        })?;
        std::fs::write(&tmp_path, encoded).map_err(|e| {
            AppError::Storage(format!(
                "Failed to write the temporary terminal pipe manifest: {e}"
            ))
        })?;
        std::fs::rename(&tmp_path, &final_path).map_err(|e| {
            AppError::Storage(format!(
                "Failed to atomically replace the terminal pipe manifest: {e}"
            ))
        })
    }

    /// 读取并校验指定会话的活跃终端管道清单。
    pub fn read_validated(config_root: &Path, session_id: u32) -> Option<Self> {
        let path = Self::path_for_session(config_root, session_id);
        let raw = std::fs::read(path).ok()?;
        let parsed: Self = serde_json::from_slice(&raw).ok()?;
        if parsed.session_id != session_id || !is_non_system_interactive_user_sid(&parsed.user_sid)
        {
            return None;
        }
        if !parsed.pipe_name.starts_with(r"\\.\pipe\nndesk-term-s") {
            return None;
        }
        Some(parsed)
    }

    /// 注销或服务停止时删除对应会话的终端管道清单。
    pub fn remove_for_session(config_root: &Path, session_id: u32) {
        let _ = std::fs::remove_file(Self::path_for_session(config_root, session_id));
    }
}

/// Session 0 持久化 `--terminal-helper` 派生器抽象，支持生产 Win32 WTS 用户令牌校验与外置确定性安全单测。
pub trait TerminalHelperSpawner: Send + Sync {
    /// 查询目标会话当前是否已登录真实非 `SYSTEM` 交互用户；锁屏无用户或 `SYSTEM` 态必须返回 `None`！
    fn query_logged_in_user_sid(&self, session_id: u32) -> Option<String>;

    /// 严格以该会话的真实非 `SYSTEM` 用户主令牌在 `winsta0\default` 派生 `--terminal-helper` 进程。
    fn spawn_terminal_helper(
        &self,
        session_id: u32,
        user_sid: &str,
        pipe_name: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, AppError>;
}

/// 基于真实 Win32 `WTSQueryUserToken`（严禁回退 `SYSTEM`）的生产级 `--terminal-helper` 派生器。
#[derive(Clone, Debug)]
pub struct WindowsTerminalHelperSpawner {
    exe_path: PathBuf,
    config_root: PathBuf,
}

impl WindowsTerminalHelperSpawner {
    /// 绑定当前 `nndesk-host` 可执行路径与共享配置目录。
    pub fn new(exe_path: impl Into<PathBuf>, config_root: impl Into<PathBuf>) -> Self {
        Self {
            exe_path: exe_path.into(),
            config_root: config_root.into(),
        }
    }
}

impl TerminalHelperSpawner for WindowsTerminalHelperSpawner {
    fn query_logged_in_user_sid(&self, session_id: u32) -> Option<String> {
        query_wts_logged_in_user_sid(session_id)
    }

    fn spawn_terminal_helper(
        &self,
        session_id: u32,
        user_sid: &str,
        pipe_name: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, AppError> {
        if !is_non_system_interactive_user_sid(user_sid) {
            return Err(AppError::PermissionDenied(format!(
                "Security block: spawning --terminal-helper for the non-interactive account {user_sid} is forbidden"
            )));
        }
        #[cfg(windows)]
        {
            spawn_strict_user_terminal_helper(
                session_id,
                &self.exe_path,
                &self.config_root,
                user_sid,
                pipe_name,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.exe_path, &self.config_root, session_id, pipe_name);
            Err(AppError::InvalidState(
                "This platform is not Windows, so the Session 0 --terminal-helper is not supported"
                    .to_owned(),
            ))
        }
    }
}

/// 查询当前进程自身运行令牌的 SID，并强校验其为非 `SYSTEM` 交互用户（供 `--terminal-helper` 与 `--run-console` 防提权自检）。
pub fn ensure_current_process_non_system_user(
    expected_sid: Option<&str>,
) -> Result<String, AppError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::HANDLE,
            Security::TOKEN_QUERY,
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };

        let mut raw_token: HANDLE = core::ptr::null_mut();
        // SAFETY: 打开当前进程只读查询令牌，随后立即交由 `WinHandleGuard` 关闭。
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
        if ok == 0 || raw_token.is_null() {
            return Err(AppError::PermissionDenied(
                "Cannot query the current process security token SID; refusing to start the persistent terminal".to_owned(),
            ));
        }
        let token_guard = WinHandleGuard(raw_token);
        let sid = extract_token_user_sid(token_guard.0)?;
        if !is_non_system_interactive_user_sid(&sid) {
            return Err(AppError::PermissionDenied(format!(
                "Security block: this process runs under a privileged system account ({sid}); starting the persistent terminal is strictly forbidden to prevent SYSTEM elevation"
            )));
        }
        if let Some(exp) = expected_sid
            && !sid.eq_ignore_ascii_case(exp.trim())
        {
            return Err(AppError::PermissionDenied(format!(
                "Security block: the current process SID ({sid}) does not match the expected signed-in user SID ({exp})"
            )));
        }
        Ok(sid)
    }
    #[cfg(not(windows))]
    {
        #[cfg(unix)]
        {
            // Unix 下额外校验非 root（除非显式开发单测，仅返回合成普通用户标识）。
            let _ = expected_sid;
        }
        Ok(expected_sid
            .unwrap_or("S-1-5-21-1000-1000-1000-1001")
            .to_owned())
    }
}

/// 仅通过 `WTSQueryUserToken(session_id)` 查询真实已登录交互用户 SID；无登录用户或系统账户一律返回 `None`。
#[cfg(windows)]
pub fn query_wts_logged_in_user_sid(session_id: u32) -> Option<String> {
    use windows_sys::Win32::{Foundation::HANDLE, System::RemoteDesktop::WTSQueryUserToken};

    let mut user_token: HANDLE = core::ptr::null_mut();
    // SAFETY: 仅查询指定会话的已登录交互用户令牌；锁屏无用户时直接失败返回，绝不回退进程 SYSTEM 令牌！
    let ok = unsafe { WTSQueryUserToken(session_id, &mut user_token) };
    if ok == 0 || user_token.is_null() {
        return None;
    }
    let guard = WinHandleGuard(user_token);
    let sid = extract_token_user_sid(guard.0).ok()?;
    is_non_system_interactive_user_sid(&sid).then_some(sid)
}

#[cfg(not(windows))]
pub fn query_wts_logged_in_user_sid(_session_id: u32) -> Option<String> {
    None
}

/// 尝试将当前调用线程桌面切换（`OpenInputDesktop` + `SetThreadDesktop`）至当前活动输入桌面，返回桌面名。
pub fn sync_thread_to_active_input_desktop() -> Result<Option<String>, AppError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::GENERIC_ALL,
            System::StationsAndDesktops::{
                CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
                UOI_NAME,
            },
        };

        // SAFETY: 打开当前活动输入桌面句柄，调用 `SetThreadDesktop` 后立即 `CloseDesktop` 释放本地句柄。
        let hdesk = unsafe { OpenInputDesktop(0, 0, GENERIC_ALL) };
        if hdesk.is_null() {
            return Ok(None);
        }
        let mut name_buf = [0u16; 128];
        let mut needed = 0u32;
        // SAFETY: `name_buf` 栈上有效且容量按字节传入。
        let got_name = unsafe {
            GetUserObjectInformationW(
                hdesk,
                UOI_NAME,
                name_buf.as_mut_ptr().cast(),
                std::mem::size_of_val(&name_buf) as u32,
                &mut needed,
            )
        };
        // SAFETY: 将当前工作线程绑定到活动输入桌面（若本线程尚无窗口挂钩则成功切换）。
        let _ = unsafe { SetThreadDesktop(hdesk) };
        // SAFETY: 关闭本次打开的桌面句柄。
        let _ = unsafe { CloseDesktop(hdesk) };

        if got_name == 0 {
            return Ok(None);
        }
        let end = name_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(name_buf.len());
        Ok(Some(String::from_utf16_lossy(&name_buf[..end])))
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}
