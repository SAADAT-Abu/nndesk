//! Windows 交互式登录用户进程启动器（独立于 SYSTEM 服务身份）。
//!
//! 设计原因：
//! - Session 0 `LocalSystem` 服务进程若直接 `Command::spawn` / `ShellExecuteW`，DBX、WebView2、Electron
//!   与 Explorer 集成应用会继承 `SYSTEM` 令牌及 `systemprofile` 环境，导致应用配置、HKCU 与浏览器内核初始化失败；
//! - 本模块集中完成「活跃会话与锁屏态确认 → 登录用户令牌解析与降权 → 独立用户环境块 → 工作目录合法性裁决 →
//!   `CreateProcessAsUserW` / 普通交互进程派发」的可复用启动链路；
//! - 所有 Win32 令牌、环境块与进程线程句柄均以 RAII 托管，失败时在释放资源前捕获真实错误。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use crate::error::InfraError;

#[cfg(feature = "desktop")]
use crate::platform::win_session::SessionLockState;
// 锁屏态查询只在真实 Windows 启动链路里调用，非 Windows 构建不引入以免触发 unused import。
#[cfg(all(feature = "desktop", windows))]
use crate::platform::win_session::query_session_lock_state;

/// 交互式用户进程启动失败的结构化分类，便于组合根区分锁屏、身份漂移与创建失败。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserLaunchErrorKind {
    /// 当前没有已登录交互用户或活跃控制台会话。
    NoInteractiveUser,
    /// 启动前复核发现活动控制台会话或用户身份已经切换。
    SessionChanged,
    /// 目标会话处于锁屏或安全桌面，拒绝在错误身份下启动用户应用。
    DesktopLocked,
    /// 会话锁屏态查询失败，无法确认可安全启动（绝不把未知当作已解锁）。
    SessionLockUnknown,
    /// 无法取得登录用户令牌或令牌不属于真实交互用户。
    UserTokenUnavailable,
    /// 目标令牌身份或会话与预期不一致。
    IdentityMismatch,
    /// 提升的拆分管理员令牌缺少同用户同会话的受限关联令牌。
    ElevationRequired,
    /// 无法确认令牌提升类型，绝不以不可验证的身份启动用户应用。
    ElevationUnknown,
    /// 用户环境块创建或校验失败（例如仍指向 `systemprofile`）。
    UserEnvironmentUnavailable,
    /// 启动目标路径非法或无法解析为可执行目标。
    InvalidLaunchTarget,
    /// `CreateProcessAsUserW` / `CreateProcessW` 创建进程失败。
    ProcessCreationFailed,
}

impl UserLaunchErrorKind {
    /// 返回稳定英文语义标签，供日志与跨平台测试比对。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoInteractiveUser => "NoInteractiveUser",
            Self::SessionChanged => "SessionChanged",
            Self::DesktopLocked => "DesktopLocked",
            Self::SessionLockUnknown => "SessionLockUnknown",
            Self::UserTokenUnavailable => "UserTokenUnavailable",
            Self::IdentityMismatch => "IdentityMismatch",
            Self::ElevationRequired => "ElevationRequired",
            Self::ElevationUnknown => "ElevationUnknown",
            Self::UserEnvironmentUnavailable => "UserEnvironmentUnavailable",
            Self::InvalidLaunchTarget => "InvalidLaunchTarget",
            Self::ProcessCreationFailed => "ProcessCreationFailed",
        }
    }
}

/// 结构化用户进程启动错误（含分类与可读诊断）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserLaunchError {
    kind: UserLaunchErrorKind,
    detail: String,
}

impl UserLaunchError {
    /// 构造带分类与上下文原因的用户启动错误。
    pub fn new(kind: UserLaunchErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// 返回错误分类。
    pub const fn kind(&self) -> UserLaunchErrorKind {
        self.kind
    }

    /// 返回错误诊断文本。
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for UserLaunchError {
    /// 输出「分类标签 + 原因」统一诊断文本。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.detail)
    }
}

impl std::error::Error for UserLaunchError {}

impl From<UserLaunchError> for InfraError {
    /// 将用户启动错误映射为基础设施语义错误，保留权限/参数/系统控制边界。
    fn from(error: UserLaunchError) -> Self {
        match error.kind {
            UserLaunchErrorKind::NoInteractiveUser
            | UserLaunchErrorKind::DesktopLocked
            | UserLaunchErrorKind::SessionLockUnknown
            | UserLaunchErrorKind::UserTokenUnavailable
            | UserLaunchErrorKind::IdentityMismatch
            | UserLaunchErrorKind::ElevationRequired
            | UserLaunchErrorKind::ElevationUnknown => InfraError::PermissionDenied {
                action: "launch_user_process",
                reason: error.detail,
            },
            UserLaunchErrorKind::SessionChanged | UserLaunchErrorKind::InvalidLaunchTarget => {
                InfraError::InvalidInput {
                    field: "launch_target",
                    reason: error.detail,
                }
            }
            UserLaunchErrorKind::UserEnvironmentUnavailable
            | UserLaunchErrorKind::ProcessCreationFailed => InfraError::SystemControl {
                action: "launch_user_process",
                reason: error.detail,
            },
        }
    }
}

/// 解析出的普通用户令牌选择策略（与 Win32 解耦，便于单元测试）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserElevationType {
    Default,
    Full,
    Limited,
    Unknown,
}

/// 选择交互用户登录令牌时的安全裁决结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InteractiveTokenChoice {
    /// 当前令牌就是普通用户或受限拆分令牌，直接复制为主令牌。
    UseDirect,
    /// 当前令牌是提升的拆分管理员令牌，改用同用户同会话的受限关联令牌。
    UseLinkedLimited,
}

/// 校验会话锁屏态是否允许启动交互用户进程：仅明确 `Unlocked` 放行，未知态绝不放行。
pub fn ensure_session_unlocked_for_launch(state: SessionLockState) -> Result<(), UserLaunchError> {
    match state {
        SessionLockState::Unlocked => Ok(()),
        SessionLockState::Locked => Err(UserLaunchError::new(
            UserLaunchErrorKind::DesktopLocked,
            "The target interactive session is currently locked or on the secure desktop",
        )),
        SessionLockState::Unknown => Err(UserLaunchError::new(
            UserLaunchErrorKind::SessionLockUnknown,
            "Cannot confirm the lock state of the target interactive session (the WTS query failed or returned an abnormal result)",
        )),
    }
}

/// 判断 SID 字符串是否属于真实非 `SYSTEM` 交互式登录用户（排除服务/窗口管理器等内置账户）。
pub fn is_interactive_user_sid(sid: &str) -> bool {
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
    let forbidden_exact = [
        "S-1-0-0",
        "S-1-1-0",
        "S-1-5-7",
        "S-1-5-18",
        "S-1-5-19",
        "S-1-5-20",
        "S-1-5-32-544",
    ];
    if forbidden_exact.contains(&upper.as_str()) {
        return false;
    }
    let forbidden_prefixes = [
        "S-1-5-80-",
        "S-1-5-82-",
        "S-1-5-83-",
        "S-1-5-90-",
        "S-1-5-96-",
    ];
    if forbidden_prefixes.iter().any(|p| upper.starts_with(p)) {
        return false;
    }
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

/// 根据令牌身份、提升类型与关联令牌信息选择普通交互用户令牌。
///
/// 设计约束：
/// - `SYSTEM`/服务账户、非交互 SID 与预期 SID 不一致一律拒绝；
/// - 拆分管理员提升令牌（`Full`）必须存在同用户、同会话的受限关联令牌（`Limited`），否则拒绝启动，
///   避免远程应用继承管理员高完整性令牌；
/// - 提升类型不可读（`Unknown`）时必须 fail-closed：无法证明令牌不是高完整性身份就绝不启动。
pub fn choose_interactive_user_token(
    elevation: UserElevationType,
    token_sid: &str,
    linked_sid: Option<&str>,
    linked_session_id: Option<u32>,
    expected_session_id: u32,
    expected_sid: Option<&str>,
) -> Result<InteractiveTokenChoice, UserLaunchError> {
    if !is_interactive_user_sid(token_sid) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("Token SID ({token_sid}) is not a real non-SYSTEM interactive logon user"),
        ));
    }
    if let Some(expected) = expected_sid
        && !token_sid.eq_ignore_ascii_case(expected.trim())
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::IdentityMismatch,
            format!("Token SID ({token_sid}) does not match the expected user SID ({expected})"),
        ));
    }
    match elevation {
        UserElevationType::Full => {
            let Some(linked) = linked_sid else {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::ElevationRequired,
                    "The elevated split administrator token has no restricted linked token; refusing to launch the user app with a high-integrity identity",
                ));
            };
            if !linked.eq_ignore_ascii_case(token_sid) {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::IdentityMismatch,
                    format!(
                        "Linked token SID ({linked}) does not match the logon user ({token_sid})"
                    ),
                ));
            }
            if linked_session_id != Some(expected_session_id) {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::IdentityMismatch,
                    format!(
                        "Linked token session ({linked_session_id:?}) does not match the target session ({expected_session_id})"
                    ),
                ));
            }
            Ok(InteractiveTokenChoice::UseLinkedLimited)
        }
        UserElevationType::Unknown => Err(UserLaunchError::new(
            UserLaunchErrorKind::ElevationUnknown,
            "Cannot read the token elevation type, so a high-integrity identity cannot be ruled out; refusing to launch the user app",
        )),
        UserElevationType::Limited | UserElevationType::Default => {
            Ok(InteractiveTokenChoice::UseDirect)
        }
    }
}

/// 用户环境变量只读快照（KEY 大写/小写不敏感，值保持原样）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserEnvironmentSnapshot {
    entries: Vec<(String, String)>,
}

impl UserEnvironmentSnapshot {
    /// 由 `(KEY, VALUE)` 键值对构造快照。
    pub fn from_entries(entries: Vec<(String, String)>) -> Self {
        Self { entries }
    }

    /// 从 `CreateEnvironmentBlock` 返回的双 NUL 结尾 UTF-16 环境块解析键值快照。
    pub fn parse_unicode_block(raw: &[u16]) -> Self {
        let mut entries = Vec::new();
        let mut start = 0usize;
        while start < raw.len() {
            let mut end = start;
            while end < raw.len() && raw[end] != 0 {
                end += 1;
            }
            if end == start {
                break;
            }
            let entry = String::from_utf16_lossy(&raw[start..end]);
            if let Some((key, value)) = entry.split_once('=')
                && !key.is_empty()
            {
                entries.push((key.to_owned(), value.to_owned()));
            }
            start = end + 1;
        }
        Self { entries }
    }

    /// 返回全部环境变量条目。
    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// 按大小写不敏感键名查询环境变量值。
    pub fn get(&self, key: &str) -> Option<&str> {
        let expected = key.trim();
        self.entries
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(expected))
            .map(|(_, value)| value.as_str())
    }

    /// 返回 `USERPROFILE` 路径。
    pub fn profile_dir(&self) -> Option<&Path> {
        self.get("USERPROFILE")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Path::new)
    }

    /// 用快照展开 `%VAR%` 模板（未知变量保持原样，行为对齐 `ExpandEnvironmentStrings`）。
    pub fn expand_template(&self, template: &str) -> String {
        expand_windows_environment_template(template, |name| self.get(name).map(str::to_owned))
    }
}

/// 纯函数展开 `%VAR%` 模板；仅替换已知变量，保持未知片段原样避免误删路径。
pub fn expand_windows_environment_template(
    template: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after_start[..end];
        if name.is_empty() {
            out.push_str("%%");
        } else if let Some(value) = lookup(name) {
            out.push_str(&value);
        } else {
            out.push('%');
            out.push_str(name);
            out.push('%');
        }
        rest = &after_start[end + 1..];
    }
    out.push_str(rest);
    out
}

/// 判断路径是否落入 `systemprofile` 或 `System32`/`SysWOW64` 系统目录（大小写与分隔符归一）。
pub fn is_system_or_profile_dir(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    if normalized.contains("\\systemprofile\\") || normalized.ends_with("\\systemprofile") {
        return true;
    }
    normalized.contains("\\windows\\system32")
        || normalized.contains("\\windows\\syswow64")
        || normalized == r"\windows\system32"
        || normalized == r"\windows\syswow64"
}

/// 校验用户环境块是否确实指向真实登录用户，而不是 `SYSTEM` 的 `systemprofile`。
pub fn validate_user_environment(
    environment: &UserEnvironmentSnapshot,
) -> Result<(), UserLaunchError> {
    let profile = environment
        .get("USERPROFILE")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "The user environment block has no valid USERPROFILE",
            )
        })?;
    if is_system_or_profile_dir(Path::new(profile)) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            format!("USERPROFILE ({profile}) still points to the system service account directory"),
        ));
    }
    for key in ["APPDATA", "LOCALAPPDATA", "TEMP", "TMP"] {
        if let Some(value) = environment.get(key).map(str::trim)
            && !value.is_empty()
            && is_system_or_profile_dir(Path::new(value))
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                format!(
                    "User environment variable {key} ({value}) still points to the system service account directory"
                ),
            ));
        }
    }
    for key in ["APPDATA", "LOCALAPPDATA"] {
        if environment
            .get(key)
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                format!("The user environment block has no valid {key}"),
            ));
        }
    }
    Ok(())
}

/// 解析用户进程工作目录：快捷方式工作目录 → 可执行文件父目录 → 用户 Profile 目录，绝不落入系统服务目录。
///
/// 设计约束：快捷方式的 `Start in` 可能已经过期（目录被删除、盘符失效或写成相对路径），
/// 直接把陈旧目录交给 `CreateProcessAsUserW` 会让一个完好的可执行文件启动失败，
/// 因此仅在“绝对路径 + 磁盘上确实存在为目录 + 非系统服务目录”三项同时成立时才采用请求目录。
pub fn resolve_user_working_directory(
    requested: Option<&Path>,
    executable: &Path,
    environment: &UserEnvironmentSnapshot,
) -> Result<PathBuf, UserLaunchError> {
    if let Some(dir) = requested
        .map(Path::new)
        .filter(|p| !p.as_os_str().is_empty())
        && dir.is_absolute()
        && dir.is_dir()
        && !is_system_or_profile_dir(dir)
    {
        return Ok(dir.to_path_buf());
    }
    if executable.is_absolute()
        && let Some(parent) = executable.parent().filter(|p| !p.as_os_str().is_empty())
        && !is_system_or_profile_dir(parent)
    {
        return Ok(parent.to_path_buf());
    }
    let profile = environment
        .get("USERPROFILE")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "Cannot resolve the user profile as the fallback working directory",
            )
        })?;
    if is_system_or_profile_dir(Path::new(profile)) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            format!(
                "The fallback user working directory ({profile}) still points to systemprofile"
            ),
        ));
    }
    Ok(PathBuf::from(profile))
}

/// 按 Microsoft CRT `argv[1..]` 规则解析 Windows 命令行参数片段。
///
/// 设计原因：跨平台启动逻辑和测试不能退化为空白分割；这里显式处理引号状态、反斜杠转义与空参数，
/// 同时作为 Windows `CommandLineToArgvW` 的纯 Rust 参照实现，便于两个平台直接比较解析结果。
pub fn parse_windows_command_line_args(command_line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = command_line.chars().peekable();
    let mut in_quotes = false;
    let mut arg_started = false;

    while let Some(ch) = chars.next() {
        if matches!(ch, ' ' | '\t') && !in_quotes {
            if arg_started {
                args.push(std::mem::take(&mut current));
                arg_started = false;
            }
            continue;
        }

        match ch {
            '\\' => {
                arg_started = true;
                let mut backslash_count = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    backslash_count += 1;
                }

                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.extend(std::iter::repeat_n('\\', backslash_count / 2));
                    if backslash_count % 2 == 1 {
                        // 奇数个反斜杠时，最后一个反斜杠转义引号，引号本身成为普通字符。
                        current.push('"');
                    } else if in_quotes && chars.peek() == Some(&'"') {
                        // Win2008+ CRT 将引号内的成对 `""` 解析为字面量引号，并结束当前引号段。
                        chars.next();
                        current.push('"');
                        in_quotes = false;
                    } else {
                        in_quotes = !in_quotes;
                    }
                } else {
                    // 不紧邻引号的反斜杠没有转义含义，必须原样保留。
                    current.extend(std::iter::repeat_n('\\', backslash_count));
                }
            }
            '"' => {
                // 仅引号也构成参数起点，从而保留 `""` 产生的空参数。
                arg_started = true;
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                    in_quotes = false;
                } else {
                    in_quotes = !in_quotes;
                }
            }
            _ => {
                arg_started = true;
                current.push(ch);
            }
        }
    }

    if arg_started {
        args.push(current);
    }
    args
}

/// 解析 Windows 命令行**参数片段**（`.lnk` 的 `COMMAND_LINE_ARGUMENTS` 或 `start` 参数）。
///
/// 设计原因：`CommandLineToArgvW` 对 `argv[0]` 采用与普通参数不同的解析规则（不剥离引号、
/// 反斜杠不参与转义），直接把参数片段当完整命令行解析会把带引号/转义的首个参数拆坏。
/// 因此先补一个占位可执行文件 token，解析后丢弃 `argv[0]`，只保留真实参数。
#[cfg(windows)]
pub fn split_windows_command_line(command_line: &str) -> Vec<String> {
    use windows::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    use windows::core::PCWSTR;

    if command_line.is_empty() {
        return Vec::new();
    }
    // 占位 argv[0] 让首个真实参数落入普通参数解析分支，避免首参数引号被当成可执行文件路径解析。
    // 不预先 trim：未闭合引号内的尾部空白以及 Unicode 空白都必须原样交给同一套 CRT 规则处理。
    const DUMMY_EXECUTABLE: &str = "nndesk.exe";
    let full = format!("{DUMMY_EXECUTABLE} {command_line}");
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut count = 0i32;
    // SAFETY: 输入为有效 NUL 结尾 UTF-16 字符串，`CommandLineToArgvW` 返回由 `LocalFree` 释放的数组。
    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
    if argv.is_null() || count <= 0 {
        return parse_windows_command_line_args(command_line);
    }
    let mut args = Vec::with_capacity(count as usize);
    // SAFETY: 返回数组包含 `count` 个有效宽字符串指针；`0` 为占位可执行文件 token。
    for idx in 1..count as usize {
        let ptr = unsafe { *argv.add(idx) };
        args.push(unsafe { ptr.to_string() }.unwrap_or_default());
    }
    // SAFETY: 释放 `CommandLineToArgvW` 分配的本地堆内存。
    unsafe {
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(argv.cast())));
    }
    args
}

/// 非 Windows 平台复用同一份 CRT 解析器，避免引号、转义和空参数语义随编译目标漂移。
#[cfg(not(windows))]
pub fn split_windows_command_line(command_line: &str) -> Vec<String> {
    parse_windows_command_line_args(command_line)
}

/// 按 Windows 而非宿主 OS 的路径规则判断绝对路径，避免 Linux/macOS 纯逻辑测试误拒驱动器及 UNC 路径。
fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc_absolute = value.strip_prefix("\\\\").is_some_and(|rest| {
        let mut parts = rest.split(['\\', '/']).filter(|part| !part.is_empty());
        parts.next().is_some() && parts.next().is_some()
    });
    drive_absolute || unc_absolute
}

/// 校验待交给 `cmd.exe` 的片段：命令解释器无法在不失真的前提下处理引号、百分号与换行，
/// 遇到这类字符一律拒绝，绝不拼接出一个“看起来对、实际指向另一个目标”的命令行。
fn validate_cmd_token(kind: &str, value: &str) -> Result<(), UserLaunchError> {
    if value
        .chars()
        .any(|ch| matches!(ch, '"' | '%' | '\0' | '\r' | '\n' | '\u{1a}'))
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!(
                "{kind} contains characters that cannot safely be passed to cmd.exe (quotes/percent signs/control characters): {value}"
            ),
        ));
    }
    Ok(())
}

/// 判断参数是否必须加引号才能保持 `cmd.exe` 语义（空白或命令解释器元字符）。
///
/// 设计取舍：不需要保护的参数（如 `cmd.exe` 的 `/c` 开关）绝不能多余地加引号，
/// 否则子进程会把 `"/c"` 当成要执行的命令字面量而不是开关。
fn cmd_arg_needs_quotes(value: &str) -> bool {
    value.is_empty()
        || value.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '&' | '|' | '<' | '>' | '^' | '(' | ')' | ';' | ',' | '=' | '!'
                )
        })
}

/// 构造 `cmd.exe /d /s /c start` 壳层激活的**完整命令行**（含 `cmd.exe` 本体路径）。
///
/// 设计原因：`cmd.exe` 只按命令解释器规则解释 `/c` 之后的尾部，绝不经过 CRT
/// `CommandLineToArgvW` 转义。若先把目标与工作目录手工加引号再交给 `build_worker_command_line`，
/// 双引号会被转义成 `\"`，`start` 最终收到的是非法路径（带空格的目录或 `.lnk` 必失败）。
/// 因此这里直接拼接原始尾部，并用最外层一对引号配合 `/s` 让解释器精确剥掉这对引号，
/// 从而完整保留路径中的空格与 Unicode。
pub fn build_shell_activation_command_line(
    comspec: &str,
    target: &str,
    args: &[String],
    working_directory: Option<&Path>,
) -> Result<String, UserLaunchError> {
    let comspec = comspec.trim();
    if comspec.is_empty() || !is_windows_absolute_path(comspec) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("ComSpec must be an absolute path: {comspec}"),
        ));
    }
    validate_cmd_token("ComSpec", comspec)?;

    let target = target.trim();
    if target.is_empty() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            "The shell activation target cannot be empty",
        ));
    }
    validate_cmd_token("shell activation target", target)?;

    // `start` 的第一个参数是窗口标题，必须显式给空标题，否则带引号的目标会被当成标题吞掉。
    let mut tail = String::from("start \"\"");
    if let Some(dir) = working_directory.filter(|p| !p.as_os_str().is_empty()) {
        let dir = dir.to_string_lossy();
        validate_cmd_token("working directory", &dir)?;
        tail.push_str(" /D \"");
        tail.push_str(&dir);
        tail.push('"');
    }
    tail.push_str(" \"");
    tail.push_str(target);
    tail.push('"');
    for arg in args {
        validate_cmd_token("shell activation arguments", arg)?;
        tail.push(' ');
        if cmd_arg_needs_quotes(arg) {
            tail.push('"');
            tail.push_str(arg);
            tail.push('"');
        } else {
            tail.push_str(arg);
        }
    }

    // 仅 `cmd.exe` 自身路径使用 CRT 引号规则；`/c` 尾部保持原始文本，由解释器按 `/s` 语义剥掉最外层引号。
    let mut command_line = crate::platform::win_session::quote_windows_command_arg(comspec, true)
        .map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("Failed to build the cmd.exe command line: {err}"),
        )
    })?;
    command_line.push_str(" /d /s /c \"");
    command_line.push_str(&tail);
    command_line.push('"');
    Ok(command_line)
}

/// 已启动交互用户进程的 RAII 句柄集合；未显式 `into_raw_handles` 时析构自动关闭内核句柄。
pub struct LaunchedUserProcess {
    pid: u32,
    #[cfg(windows)]
    process: OwnedRawHandle,
    #[cfg(windows)]
    thread: OwnedRawHandle,
}

impl LaunchedUserProcess {
    /// 返回新进程 PID。
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// 显式转交底层进程/线程原始句柄所有权（供终端 Helper 等需要长期托管进程句柄的调用方使用）。
    #[cfg(windows)]
    pub fn into_raw_handles(self) -> (u32, *mut core::ffi::c_void, *mut core::ffi::c_void) {
        let pid = self.pid;
        let process = self.process.into_raw();
        let thread = self.thread.into_raw();
        (pid, process, thread)
    }
}

/// 请求启动一个交互式用户进程。
pub struct InteractiveUserProcessRequest<'a> {
    /// 目标可执行文件绝对路径（或壳层激活目标）。
    pub executable: &'a Path,
    /// 命令行参数（已由调用方完成 `.lnk` 参数拆分与环境变量展开）。
    pub args: &'a [String],
    /// 首选工作目录（快捷方式工作目录等，必须非系统服务目录）。
    pub working_dir: Option<&'a Path>,
    /// 期望启动的 Windows 会话 ID；`None` 时服务分支使用当前活动控制台会话。
    pub session_id: Option<u32>,
    /// 可选预期用户 SID（终端 Helper 等严格身份校验调用方传入）。
    pub expected_user_sid: Option<&'a str>,
    /// 是否以 `CREATE_NO_WINDOW` 派生无窗口后台进程。
    pub create_no_window: bool,
    /// 是否创建独立进程组，确保远端应用生命周期与宿主解耦。
    pub new_process_group: bool,
}

/// 已解析并固定下来的交互用户执行上下文（持有主令牌与用户环境块）。
pub struct InteractiveUserContext {
    #[cfg(windows)]
    primary_token: OwnedRawHandle,
    user_sid: String,
    session_id: u32,
    environment: UserEnvironmentSnapshot,
    #[cfg(windows)]
    environment_block: OwnedEnvironmentBlock,
}

impl InteractiveUserContext {
    /// 解析当前执行环境下的真实交互式登录用户上下文（自动区分 SYSTEM 服务与普通桌面用户）。
    pub fn resolve(
        session_id: Option<u32>,
        expected_user_sid: Option<&str>,
    ) -> Result<Self, UserLaunchError> {
        #[cfg(windows)]
        {
            win_impl::resolve_context(session_id, expected_user_sid)
        }
        #[cfg(not(windows))]
        {
            let _ = (session_id, expected_user_sid);
            Err(UserLaunchError::new(
                UserLaunchErrorKind::NoInteractiveUser,
                "This is not Windows, so resolving the interactive Windows user context is not supported",
            ))
        }
    }

    /// 返回已验证的用户 SID 字符串。
    pub fn user_sid(&self) -> &str {
        &self.user_sid
    }

    /// 返回绑定的 Windows 交互会话 ID。
    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    /// 返回用户环境变量快照（用于 `.lnk` 参数与目标路径的 `%VAR%` 展开）。
    pub fn environment(&self) -> &UserEnvironmentSnapshot {
        &self.environment
    }

    /// 以已解析的用户令牌、环境块和合法工作目录启动新进程。
    pub fn launch(
        &self,
        executable: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        create_no_window: bool,
        new_process_group: bool,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        #[cfg(windows)]
        {
            win_impl::launch_with_context(
                self,
                executable,
                args,
                working_dir,
                create_no_window,
                new_process_group,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (
                executable,
                args,
                working_dir,
                create_no_window,
                new_process_group,
            );
            Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                "This is not Windows, so CreateProcessAsUserW is not supported",
            ))
        }
    }

    /// 通过 `cmd.exe /d /s /c start` 在用户令牌与环境上下文中执行壳层激活（替代 SYSTEM 下直接 `ShellExecuteW`）。
    ///
    /// 设计约束：
    /// - `/c` 尾部按命令解释器语义直接拼接，绝不再经 CRT 转义，否则带空格的目录或 `.lnk` 会收到非法路径；
    /// - 壳层激活就是一个中转控制台，固定 `CREATE_NO_WINDOW` + 独立进程组，既不闪现黑窗也不与宿主生命周期耦合。
    pub fn launch_shell_activation(
        &self,
        target: &str,
        args: &[String],
        working_dir: Option<&Path>,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        let trimmed = target.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                "The shell activation target cannot be empty or contain NUL characters",
            ));
        }
        let resolved_dir =
            resolve_user_working_directory(working_dir, Path::new(trimmed), &self.environment)?;
        let comspec = self
            .environment
            .get("ComSpec")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(r"C:\Windows\System32\cmd.exe");
        let command_line =
            build_shell_activation_command_line(comspec, trimmed, args, Some(&resolved_dir))?;
        #[cfg(windows)]
        {
            win_impl::launch_command_line_with_context(
                self,
                Path::new(comspec),
                &command_line,
                Some(&resolved_dir),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (&command_line, resolved_dir);
            Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                "This is not Windows, so cmd.exe shell activation is not supported",
            ))
        }
    }
}

/// 一步完成交互用户上下文解析与进程创建。
pub fn launch_process_as_interactive_user(
    request: &InteractiveUserProcessRequest<'_>,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    let context = InteractiveUserContext::resolve(request.session_id, request.expected_user_sid)?;
    context.launch(
        request.executable,
        request.args,
        request.working_dir,
        request.create_no_window,
        request.new_process_group,
    )
}

/// 在调用方已持有并完成严格 SID 校验的登录用户主令牌上，使用真实用户环境块与合法工作目录派生进程。
///
/// 供 `--terminal-helper` 等已有令牌安全校验链路复用，避免在服务环境中传入 `null` 环境与工作目录。
#[cfg(windows)]
pub fn spawn_process_with_primary_token(
    primary_token_raw: *mut core::ffi::c_void,
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    create_no_window: bool,
    new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    if primary_token_raw.is_null() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            "The supplied primary token handle is null",
        ));
    }
    let token = windows::Win32::Foundation::HANDLE(primary_token_raw);
    win_impl::launch_with_primary_token(
        token,
        executable,
        win_impl::CommandLineSource::Args(args),
        working_dir,
        create_no_window,
        new_process_group,
    )
}

/// 非 Windows 平台不提供 Windows 主令牌派生。
#[cfg(not(windows))]
pub fn spawn_process_with_primary_token(
    _primary_token_raw: *mut core::ffi::c_void,
    _executable: &Path,
    _args: &[String],
    _working_dir: Option<&Path>,
    _create_no_window: bool,
    _new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    Err(UserLaunchError::new(
        UserLaunchErrorKind::ProcessCreationFailed,
        "This is not Windows, so spawning processes with a Windows primary token is not supported",
    ))
}

/// 供 `win_session` 读取令牌 SID 字符串共享实现。
#[cfg(windows)]
pub(crate) fn token_user_sid_string_raw(raw_token: *mut core::ffi::c_void) -> Option<String> {
    if raw_token.is_null() {
        return None;
    }
    win_impl::token_sid_string(windows::Win32::Foundation::HANDLE(raw_token))
}

#[cfg(windows)]
#[derive(Debug)]
struct OwnedRawHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl OwnedRawHandle {
    fn into_raw(self) -> *mut core::ffi::c_void {
        let raw = self.0.0;
        std::mem::forget(self);
        raw
    }

    fn raw(&self) -> windows::Win32::Foundation::HANDLE {
        self.0
    }
}

#[cfg(windows)]
impl Drop for OwnedRawHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由本守卫独占持有，析构只关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
struct OwnedEnvironmentBlock(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for OwnedEnvironmentBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 环境块由 `CreateEnvironmentBlock` 分配，仅由本守卫调用 `DestroyEnvironmentBlock` 释放一次。
            let _ = unsafe { windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0) };
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use core::ffi::c_void;
    use windows::Win32::{
        Foundation::{GetLastError, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, DuplicateTokenEx, GetTokenInformation,
            SecurityIdentification, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
            TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TOKEN_USER,
            TokenElevationType, TokenLinkedToken, TokenPrimary, TokenSessionId, TokenUIAccess,
            TokenUser,
        },
        System::{
            Environment::CreateEnvironmentBlock,
            RemoteDesktop::{
                ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
            },
            Threading::{
                CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_PROCESS_LOGON_FLAGS,
                CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
                CreateProcessWithTokenW, GetCurrentProcess, OpenProcessToken,
                PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    /// 立即读取线程最后 Win32 错误码，避免后续格式化或清理覆盖真实原因。
    fn capture_last_error() -> u32 {
        // SAFETY: 只在 Win32 API 返回失败后立即调用，无其他 Win32 调用插入。
        unsafe { GetLastError().0 }
    }

    #[derive(Clone, Copy)]
    struct ProcessCreateFlags {
        create_no_window: bool,
        new_process_group: bool,
    }

    /// 命令行来源：普通启动按 CRT 规则转义；壳层激活插入已按 `cmd.exe` 语义构造的原始尾部。
    ///
    /// 设计原因：`cmd.exe` 的 `/c` 尾部由命令解释器自己的规则解析，绝不能二次经过
    /// `CommandLineToArgvW` 转义，因此两条路径必须在命令行构造阶段就分开。
    #[derive(Clone, Copy)]
    pub(super) enum CommandLineSource<'a> {
        /// 可执行文件 + 参数列表。
        Args(&'a [String]),
        /// 已构造完成的原始参数尾部（例如 `cmd.exe` 的 `/d /s /c "..."`）。
        RawTail(&'a str),
    }

    /// 清除继承的 `TokenUIAccess` 并回读确认。
    ///
    /// 设计理由：`TokenUIAccess` 会赋予用户应用跨 UIPI 自动化注入权限，属于敏感令牌属性；
    /// 写入或回读任一环节失败都必须 fail-closed，绝不能在“无法证明 UIAccess 已关闭”的情况下继续启动。
    fn disable_token_ui_access(token: HANDLE) -> Result<(), UserLaunchError> {
        let disabled = 0u32;
        // SAFETY: 对主令牌写入 4 字节 `TokenUIAccess=0`。
        unsafe {
            SetTokenInformation(
                token,
                TokenUIAccess,
                (&disabled as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        }
        .map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Failed to clear TokenUIAccess on the interactive user token: {err}"),
            )
        })?;
        let mut current = u32::MAX;
        let mut returned = 0u32;
        // SAFETY: 回读 4 字节 `TokenUIAccess` 到有效输出缓冲区。
        unsafe {
            GetTokenInformation(
                token,
                TokenUIAccess,
                Some((&mut current as *mut u32).cast()),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            )
        }
        .map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Failed to read back TokenUIAccess on the interactive user token: {err}"),
            )
        })?;
        if current != 0 {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                "The interactive user token still carries TokenUIAccess; refusing to launch the app with an identity that can inject across UIPI",
            ));
        }
        Ok(())
    }

    fn process_creation_flags(flags: ProcessCreateFlags) -> PROCESS_CREATION_FLAGS {
        let mut raw = CREATE_UNICODE_ENVIRONMENT;
        if flags.create_no_window {
            raw |= CREATE_NO_WINDOW;
        }
        if flags.new_process_group {
            raw |= CREATE_NEW_PROCESS_GROUP;
        }
        raw
    }

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn token_sid_string(token: HANDLE) -> Option<String> {
        let mut needed = 0u32;
        // SAFETY: 首次空缓冲查询 `TokenUser` 所需字节数，失败信息可忽略后统一按 needed 判断。
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 || needed > 4096 {
            return None;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        // SAFETY: `buf` 按指针对齐且容量不小于 `needed` 字节。
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .ok()?;
        // SAFETY: `GetTokenInformation(TokenUser)` 成功后缓冲区起始为有效 `TOKEN_USER`。
        let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
        let mut sid_wide = PWSTR::null();
        // SAFETY: `token_user.User.Sid` 为 API 返回的有效 SID，转换字符串由 `LocalFree` 释放。
        unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide) }.ok()?;
        let result = unsafe { sid_wide.to_string() }.ok();
        if !sid_wide.0.is_null() {
            // SAFETY: 释放 `ConvertSidToStringSidW` 分配的本地内存。
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sid_wide.0.cast())));
            }
        }
        result
    }

    fn token_session_id(token: HANDLE) -> Option<u32> {
        let mut sid = 0u32;
        let mut returned = 0u32;
        // SAFETY: `sid` 为 4 字节 DWORD，输出长度固定。
        unsafe {
            GetTokenInformation(
                token,
                TokenSessionId,
                Some((&mut sid as *mut u32).cast()),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            )
        }
        .ok()?;
        Some(sid)
    }

    fn token_elevation_type(token: HANDLE) -> UserElevationType {
        let mut raw = TOKEN_ELEVATION_TYPE(0);
        let mut returned = 0u32;
        // SAFETY: `raw` 为 4 字节提升类型输出缓冲。
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevationType,
                Some((&mut raw as *mut TOKEN_ELEVATION_TYPE).cast()),
                std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
                &mut returned,
            )
        };
        if ok.is_err() {
            return UserElevationType::Unknown;
        }
        if raw == windows::Win32::Security::TokenElevationTypeFull {
            UserElevationType::Full
        } else if raw == windows::Win32::Security::TokenElevationTypeLimited {
            UserElevationType::Limited
        } else if raw == windows::Win32::Security::TokenElevationTypeDefault {
            UserElevationType::Default
        } else {
            UserElevationType::Unknown
        }
    }

    fn token_linked_token(token: HANDLE) -> Option<OwnedRawHandle> {
        let mut out = HANDLE::default();
        let mut returned = 0u32;
        // SAFETY: `TokenLinkedToken` 输出单个 HANDLE，成功后由 `OwnedRawHandle` 托管关闭。
        unsafe {
            GetTokenInformation(
                token,
                TokenLinkedToken,
                Some((&mut out as *mut HANDLE).cast()),
                std::mem::size_of::<HANDLE>() as u32,
                &mut returned,
            )
        }
        .ok()?;
        (!out.is_invalid()).then_some(OwnedRawHandle(out))
    }

    fn current_process_token() -> Result<OwnedRawHandle, UserLaunchError> {
        let mut raw = HANDLE::default();
        // SAFETY: 打开当前进程查询令牌，成功后由 `OwnedRawHandle` 关闭。
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
                &mut raw,
            )
        }
        .map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Failed to open the current process token: {err}"),
            )
        })?;
        Ok(OwnedRawHandle(raw))
    }

    fn current_process_session_id() -> Option<u32> {
        let mut session_id = 0u32;
        // SAFETY: 查询当前进程绑定会话 ID 为只读 API。
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }.ok()?;
        Some(session_id)
    }

    fn active_console_session() -> Result<u32, UserLaunchError> {
        // SAFETY: `WTSGetActiveConsoleSessionId` 无参数只读查询。
        let id = unsafe { WTSGetActiveConsoleSessionId() };
        if id == u32::MAX {
            Err(UserLaunchError::new(
                UserLaunchErrorKind::NoInteractiveUser,
                "There is no active Windows console session",
            ))
        } else {
            Ok(id)
        }
    }

    fn query_wts_user_token(session_id: u32) -> Result<OwnedRawHandle, UserLaunchError> {
        let mut raw = HANDLE::default();
        // SAFETY: 仅向 WTS 查询指定会话的登录用户令牌，成功后由 RAII 关闭。
        unsafe { WTSQueryUserToken(session_id, &mut raw) }.map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::NoInteractiveUser,
                format!("Session {session_id} has no logged-in interactive user token: {err}"),
            )
        })?;
        if raw.is_invalid() {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Session {session_id} returned an empty user token"),
            ));
        }
        Ok(OwnedRawHandle(raw))
    }

    /// `CreateProcessAsUserW` / `CreateProcessWithTokenW` 所需的最小令牌访问权限：
    /// 复制主令牌、指定会话主令牌、回读校验，并允许清除 `TokenUIAccess`（需要 `TOKEN_ADJUST_DEFAULT`）。
    ///
    /// 设计取舍：不再申请 `TOKEN_ALL_ACCESS`。普通用户非 SYSTEM 启动路径上多余的高权限申请
    /// 会被受限令牌 DACL 或加固桌面拒绝，反而在离 `CreateProcessW` 最近的一步失败。
    fn primary_token_access() -> windows::Win32::Security::TOKEN_ACCESS_MASK {
        TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT
    }

    fn duplicate_primary_token(token: HANDLE) -> Result<OwnedRawHandle, UserLaunchError> {
        let mut raw = HANDLE::default();
        // SAFETY: 复制用户令牌为主令牌，供 `CreateProcessAsUserW` 使用。
        unsafe {
            DuplicateTokenEx(
                token,
                primary_token_access(),
                None,
                SecurityIdentification,
                TokenPrimary,
                &mut raw,
            )
        }
        .map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Failed to duplicate the interactive user primary token: {err}"),
            )
        })?;
        let guard = OwnedRawHandle(raw);
        // 显式清除继承的 `TokenUIAccess` 并回读确认，确保用户应用不具备跨 UIPI 自动化注入权限。
        disable_token_ui_access(guard.raw())?;
        Ok(guard)
    }

    fn build_environment_block(
        token: HANDLE,
    ) -> Result<(OwnedEnvironmentBlock, UserEnvironmentSnapshot), UserLaunchError> {
        let mut raw: *mut c_void = core::ptr::null_mut();
        // SAFETY: 由用户令牌创建独立环境块，成功后由 `OwnedEnvironmentBlock` 析构释放。
        unsafe { CreateEnvironmentBlock(&mut raw, Some(token), false) }.map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                format!("Failed to create the logon user environment block: {err}"),
            )
        })?;
        if raw.is_null() {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "CreateEnvironmentBlock returned an empty environment block",
            ));
        }
        let block = OwnedEnvironmentBlock(raw);
        let snapshot = parse_environment_block_from_ptr(raw)?;
        validate_user_environment(&snapshot)?;
        Ok((block, snapshot))
    }

    /// 从环境块指针解析字面量快照，寻找双 NUL 结束标记前读取上限防止越界。
    fn parse_environment_block_from_ptr(
        raw: *const c_void,
    ) -> Result<UserEnvironmentSnapshot, UserLaunchError> {
        let mut units = Vec::new();
        let ptr = raw as *const u16;
        const MAX_UNITS: usize = 512 * 1024;
        loop {
            if units.len() >= MAX_UNITS {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::UserEnvironmentUnavailable,
                    "Abnormal user environment block length (exceeds the safety limit)",
                ));
            }
            // SAFETY: 环境块由 `CreateEnvironmentBlock` 返回，调用方保证指针有效直到本函数返回。
            let unit = unsafe { *ptr.add(units.len()) };
            units.push(unit);
            if unit == 0 && units.len() >= 2 && units.get(units.len().saturating_sub(2)) == Some(&0)
            {
                break;
            }
        }
        Ok(UserEnvironmentSnapshot::parse_unicode_block(&units))
    }

    /// 按来源渲染完整命令行：`Args` 走 CRT `CommandLineToArgvW` 转义，
    /// `RawTail` 只前置带引号的可执行文件路径，尾部逐字保留给命令解释器。
    fn render_command_line(
        executable: &Path,
        source: CommandLineSource<'_>,
    ) -> Result<String, UserLaunchError> {
        let exe = executable.to_str().ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                "The executable path contains non-UTF-8 characters",
            )
        })?;
        if exe.trim().is_empty() {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                "The executable path cannot be empty",
            ));
        }
        if !executable.is_absolute() {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                format!("The executable must be an absolute path: {exe}"),
            ));
        }
        let rendered = match source {
            CommandLineSource::Args(args) => {
                crate::platform::win_session::build_worker_command_line(executable, args)
            }
            CommandLineSource::RawTail(tail) => {
                crate::platform::win_session::quote_windows_command_arg(exe, true).map(
                    |mut head| {
                        head.push(' ');
                        head.push_str(tail);
                        head
                    },
                )
            }
        };
        rendered.map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                format!("Failed to build the command line: {err}"),
            )
        })
    }

    fn build_command_line(
        executable: &Path,
        source: CommandLineSource<'_>,
    ) -> Result<(Vec<u16>, Vec<u16>), UserLaunchError> {
        let cmd_line = render_command_line(executable, source)?;
        // `lpApplicationName` 已显式传入可执行文件路径，这里只需与之保持一致的 UTF-16 副本。
        Ok((
            wide_null(&executable.to_string_lossy()),
            wide_null(&cmd_line),
        ))
    }

    pub(super) fn resolve_context(
        session_id: Option<u32>,
        expected_user_sid: Option<&str>,
    ) -> Result<InteractiveUserContext, UserLaunchError> {
        let desired_session = session_id;
        let own_token = current_process_token()?;
        let own_sid = token_sid_string(own_token.raw()).ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                "Cannot read the current process token user SID",
            )
        })?;
        let own_session = token_session_id(own_token.raw())
            .or_else(current_process_session_id)
            .ok_or_else(|| {
                UserLaunchError::new(
                    UserLaunchErrorKind::UserTokenUnavailable,
                    "Cannot read the current process token session ID, so identity consistency cannot be verified",
                )
            })?;

        // 普通桌面用户进程无需 `SE_TCB_NAME`；直接复用当前普通用户上下文派生，避免 `WTSQueryUserToken` 权限失败。
        if is_interactive_user_sid(&own_sid)
            && desired_session.is_none_or(|target| target == own_session)
        {
            let elevation = token_elevation_type(own_token.raw());
            let primary_token = select_and_duplicate_service_token(
                own_token.raw(),
                &own_sid,
                own_session,
                elevation,
                expected_user_sid,
            )?;
            let (environment_block, environment) = build_environment_block(primary_token.raw())?;
            return Ok(InteractiveUserContext {
                primary_token,
                user_sid: own_sid,
                session_id: own_session,
                environment,
                environment_block,
            });
        }

        // 服务/SYSTEM 分支：解析并确认活动控制台会话与解锁态，再取得该会话真实登录用户令牌。
        let target_session = match desired_session {
            Some(id) => id,
            None => active_console_session()?,
        };
        if let Some(active) = active_console_session().ok()
            && let Some(desired) = desired_session
            && active != desired
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::SessionChanged,
                format!(
                    "Target session {desired} does not match the current active console session {active}"
                ),
            ));
        }
        ensure_session_unlocked_for_launch(query_session_lock_state(target_session))?;

        let user_token = query_wts_user_token(target_session)?;
        let token_sid = token_sid_string(user_token.raw()).ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("The user token of session {target_session} has no valid SID"),
            )
        })?;
        // 令牌会话 ID 必须可读：默认成目标会话会把“无法验证”伪装成“身份一致”。
        let token_session = token_session_id(user_token.raw()).ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                format!("Cannot read the session ID of the user token of session {target_session}, so identity consistency cannot be verified"),
            )
        })?;
        if token_session != target_session {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::IdentityMismatch,
                format!(
                    "User token session {token_session} does not match target session {target_session}"
                ),
            ));
        }
        let elevation = token_elevation_type(user_token.raw());
        let primary_token = select_and_duplicate_service_token(
            user_token.raw(),
            &token_sid,
            target_session,
            elevation,
            expected_user_sid,
        )?;
        // 复核会话状态与活动会话身份，防止在解析与创建之间发生锁屏或会话切换。
        ensure_session_unlocked_for_launch(query_session_lock_state(target_session))?;
        if let Ok(active) = active_console_session()
            && desired_session.is_none()
            && active != target_session
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::SessionChanged,
                format!("The active console session switched from {target_session} to {active}"),
            ));
        }
        let (environment_block, environment) = build_environment_block(primary_token.raw())?;
        Ok(InteractiveUserContext {
            primary_token,
            user_sid: token_sid,
            session_id: target_session,
            environment,
            environment_block,
        })
    }

    fn select_and_duplicate_service_token(
        token: HANDLE,
        token_sid: &str,
        session_id: u32,
        elevation: UserElevationType,
        expected_sid: Option<&str>,
    ) -> Result<OwnedRawHandle, UserLaunchError> {
        let linked = token_linked_token(token);
        let linked_sid = linked
            .as_ref()
            .and_then(|handle| token_sid_string(handle.raw()));
        let linked_session = linked
            .as_ref()
            .and_then(|handle| token_session_id(handle.raw()));
        let choice = choose_interactive_user_token(
            elevation,
            token_sid,
            linked_sid.as_deref(),
            linked_session,
            session_id,
            expected_sid,
        )?;
        match choice {
            InteractiveTokenChoice::UseDirect => duplicate_primary_token(token),
            InteractiveTokenChoice::UseLinkedLimited => {
                let linked = linked.ok_or_else(|| {
                    UserLaunchError::new(
                        UserLaunchErrorKind::ElevationRequired,
                        "The elevated token has no restricted linked token for the same user and session",
                    )
                })?;
                duplicate_primary_token(linked.raw())
            }
        }
    }

    pub(super) fn launch_with_primary_token(
        primary_token: HANDLE,
        executable: &Path,
        source: CommandLineSource<'_>,
        working_dir: Option<&Path>,
        create_no_window: bool,
        new_process_group: bool,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        // 锁屏/会话复核必须紧贴 `CreateProcessAsUserW`：快捷方式解析、参数展开与环境块构建期间
        // 用户可能已锁屏或切换会话，解析阶段的结论不能再当作创建阶段的授权依据。
        let token_session = token_session_id(primary_token).ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                "Cannot read the session ID of the target user's primary token; refusing to create the process",
            )
        })?;
        ensure_session_unlocked_for_launch(query_session_lock_state(token_session))?;
        let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
        let (environment_block, environment) = build_environment_block(primary_token)?;
        let resolved_dir = resolve_user_working_directory(working_dir, executable, &environment)?;
        let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
        let mut desktop_wide = wide_null(crate::platform::win_session::WINDOWS_DEFAULT_DESKTOP);

        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = PWSTR(desktop_wide.as_mut_ptr());
        let mut proc_info = PROCESS_INFORMATION::default();
        let mut flags = CREATE_UNICODE_ENVIRONMENT;
        if create_no_window {
            flags |= CREATE_NO_WINDOW;
        }
        if new_process_group {
            flags |= CREATE_NEW_PROCESS_GROUP;
        }
        // SAFETY: 所有宽字符串、环境块与 STARTUPINFOW 在调用期间保持有效；句柄不继承。
        let result = unsafe {
            CreateProcessAsUserW(
                Some(primary_token),
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                Some(environment_block.0),
                PCWSTR(dir_wide.as_mut_ptr()),
                &startup,
                &mut proc_info,
            )
        };
        if let Err(err) = result {
            let _ = err;
            let code = capture_last_error();
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                format!(
                    "CreateProcessAsUserW failed to start {} (Win32 error {code})",
                    executable.display()
                ),
            ));
        }
        Ok(LaunchedUserProcess {
            pid: proc_info.dwProcessId,
            process: OwnedRawHandle(proc_info.hProcess),
            thread: OwnedRawHandle(proc_info.hThread),
        })
    }

    pub(super) fn launch_with_context(
        context: &InteractiveUserContext,
        executable: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        create_no_window: bool,
        new_process_group: bool,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        launch_with_context_source(
            context,
            executable,
            CommandLineSource::Args(args),
            working_dir,
            create_no_window,
            new_process_group,
        )
    }

    /// 以已按 `cmd.exe` 语义构造好的原始命令行在用户上下文中启动进程（壳层激活专用）。
    pub(super) fn launch_command_line_with_context(
        context: &InteractiveUserContext,
        executable: &Path,
        command_line: &str,
        working_dir: Option<&Path>,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        launch_with_context_source(
            context,
            executable,
            CommandLineSource::RawTail(command_line),
            working_dir,
            true,
            true,
        )
    }

    fn launch_with_context_source(
        context: &InteractiveUserContext,
        executable: &Path,
        source: CommandLineSource<'_>,
        working_dir: Option<&Path>,
        create_no_window: bool,
        new_process_group: bool,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        // 若当前进程本身已是已验证的普通交互用户且令牌与上下文一致，可直接 `CreateProcessW`；
        // 否则（SYSTEM 服务上下文或降权受限令牌）统一走 `CreateProcessAsUserW`。
        let own_token = current_process_token()?;
        let own_sid = token_sid_string(own_token.raw());
        let own_elevation = token_elevation_type(own_token.raw());
        let own_session = token_session_id(own_token.raw()).or_else(current_process_session_id);
        let direct_own_user = own_sid
            .as_deref()
            .is_some_and(|sid| sid.eq_ignore_ascii_case(&context.user_sid))
            && own_session == Some(context.session_id)
            && !matches!(
                own_elevation,
                UserElevationType::Full | UserElevationType::Unknown
            );
        if direct_own_user {
            return launch_direct_process(
                executable,
                source,
                working_dir,
                &context.environment,
                &context.environment_block,
                ProcessCreateFlags {
                    create_no_window,
                    new_process_group,
                },
            );
        }
        let result = launch_with_primary_token(
            context.primary_token.raw(),
            executable,
            source,
            working_dir,
            create_no_window,
            new_process_group,
        );
        match result {
            Ok(process) => Ok(process),
            Err(err) => {
                // 普通提升桌面进程中 `CreateProcessAsUserW` 可能缺少 `SeAssignPrimaryTokenPrivilege`；
                // 对同一已校验受限主令牌尝试 `CreateProcessWithTokenW`，仍绝不以当前 SYSTEM/提升身份回退。
                if matches!(err.kind, UserLaunchErrorKind::ProcessCreationFailed)
                    && own_sid.as_deref().is_some_and(is_interactive_user_sid)
                {
                    launch_with_token_fallback(
                        context.primary_token.raw(),
                        executable,
                        source,
                        working_dir,
                        &context.environment,
                        &context.environment_block,
                        ProcessCreateFlags {
                            create_no_window,
                            new_process_group,
                        },
                    )
                } else {
                    Err(err)
                }
            }
        }
    }

    fn launch_direct_process(
        executable: &Path,
        source: CommandLineSource<'_>,
        working_dir: Option<&Path>,
        environment: &UserEnvironmentSnapshot,
        environment_block: &OwnedEnvironmentBlock,
        flags_in: ProcessCreateFlags,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
        validate_user_environment(environment)?;
        let resolved_dir = resolve_user_working_directory(working_dir, executable, environment)?;
        let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut proc_info = PROCESS_INFORMATION::default();
        let flags = process_creation_flags(flags_in);
        // SAFETY: 所有宽字符串与环境块在调用期间有效，`CreateProcessW` 在本地普通用户上下文创建进程。
        let result = unsafe {
            CreateProcessW(
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                Some(environment_block.0),
                PCWSTR(dir_wide.as_mut_ptr()),
                &startup,
                &mut proc_info,
            )
        };
        if let Err(err) = result {
            let _ = err;
            let code = capture_last_error();
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                format!(
                    "CreateProcessW failed to start {} (Win32 error {code})",
                    executable.display()
                ),
            ));
        }
        Ok(LaunchedUserProcess {
            pid: proc_info.dwProcessId,
            process: OwnedRawHandle(proc_info.hProcess),
            thread: OwnedRawHandle(proc_info.hThread),
        })
    }

    fn launch_with_token_fallback(
        primary_token: HANDLE,
        executable: &Path,
        source: CommandLineSource<'_>,
        working_dir: Option<&Path>,
        environment: &UserEnvironmentSnapshot,
        environment_block: &OwnedEnvironmentBlock,
        flags_in: ProcessCreateFlags,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
        let resolved_dir = resolve_user_working_directory(working_dir, executable, environment)?;
        let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut proc_info = PROCESS_INFORMATION::default();
        let flags = process_creation_flags(flags_in);
        // SAFETY: 以受限用户主令牌通过 `CreateProcessWithTokenW` 启动，环境块与命令行在调用期间有效。
        let result = unsafe {
            CreateProcessWithTokenW(
                primary_token,
                CREATE_PROCESS_LOGON_FLAGS(0),
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                flags,
                Some(environment_block.0),
                PCWSTR(dir_wide.as_mut_ptr()),
                &startup,
                &mut proc_info,
            )
        };
        if let Err(err) = result {
            let _ = err;
            let code = capture_last_error();
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                format!(
                    "CreateProcessWithTokenW failed to start {} (Win32 error {code})",
                    executable.display()
                ),
            ));
        }
        Ok(LaunchedUserProcess {
            pid: proc_info.dwProcessId,
            process: OwnedRawHandle(proc_info.hProcess),
            thread: OwnedRawHandle(proc_info.hThread),
        })
    }
}
