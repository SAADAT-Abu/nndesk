//! Windows 登录用户开始菜单与桌面目录决策（`LocalSystem` 服务 Worker 防落入 `systemprofile`）。
//!
//! 设计取舍：
//! - 路径决策是纯函数 `decide_app_scan_dirs`：输入为显式快照（活动控制台用户令牌目录、真实用户 Profile SID
//!   兜底列表、`ProgramData`、`Public`、当前进程 `APPDATA`/桌面），输出去重后的候选目录，可跨平台用假数据测试；
//! - `LocalSystem` 进程的 `%APPDATA%` 与默认已知目录指向 `C:\Windows\System32\config\systemprofile`，
//!   任何包含 `\systemprofile\`（或以 `\systemprofile` 结尾）的候选一律拒绝；
//! - 优先级：活动控制台登录用户令牌目录（`resolve_active_console_user_known_dirs`）> 当前非 SYSTEM 进程用户目录
//!   > 真实交互用户 Profile SID 兜底（仅在前两者皆为空或落入 `systemprofile` 时启用，且排除 `S-1-5-18/19/20`）
//!   > 机器级 `ProgramData` 开始菜单与 `%PUBLIC%\Desktop` 公共桌面。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use crate::platform::win_session::{ActiveConsoleUserDirs, resolve_active_console_user_known_dirs};

/// 开始菜单「程序」相对于 `ProgramData` / `AppData\Roaming` 的子路径段。
const START_MENU_PROGRAMS_SEGMENTS: [&str; 4] = ["Microsoft", "Windows", "Start Menu", "Programs"];

/// 应用扫描目录决策输入（全部为显式快照，纯逻辑层不直接读系统环境）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppScanDirInputs {
    /// `%ProgramData%`（机器级开始菜单父目录）。
    pub program_data: Option<PathBuf>,
    /// `%PUBLIC%`（公共桌面父目录）。
    pub public_dir: Option<PathBuf>,
    /// 活动控制台登录用户的真实目录集合（服务上下文通过用户令牌解析）。
    pub console_user: Option<ActiveConsoleUserDirs>,
    /// 当前进程 `%APPDATA%`（漫游目录）。
    pub process_appdata: Option<PathBuf>,
    /// 当前进程 `%LOCALAPPDATA%`（本地目录，用于定位 `WindowsApps\wt.exe` 等）。
    pub process_local_appdata: Option<PathBuf>,
    /// 当前进程解析到的桌面目录。
    pub process_desktop: Option<PathBuf>,
    /// 当前已核实交互用户的 SID；ProfileList 兜底仅允许命中该 SID，避免跳入其他用户目录。
    pub expected_user_sid: Option<String>,
    /// 注册表 `ProfileList` 中采集到的 `(SID, ProfileImagePath)` 候选，仅在服务上下文拿不到控制台令牌时兜底。
    pub profile_sid_entries: Vec<(String, PathBuf)>,
}

/// 判断候选路径是否位于 `systemprofile`（大小写不敏感，同时兼容 `/` 与 `\` 分隔符）。
pub fn is_system_profile_path(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    normalized.contains("\\systemprofile\\") || normalized.ends_with("\\systemprofile")
}

/// 判断 Windows SID 是否为真实交互式用户 Profile（`S-1-5-21-...`，排除 SYSTEM/LocalService/NetworkService 等内置 SID）。
pub fn is_real_user_profile_sid(sid: &str) -> bool {
    let trimmed = sid.trim();
    let Some(rest) = trimmed
        .strip_prefix("S-1-5-21-")
        .or_else(|| trimmed.strip_prefix("s-1-5-21-"))
    else {
        return false;
    };
    let mut count = 0usize;
    for part in rest.split('-') {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    // 标准域/本机用户 SID 形如 `S-1-5-21-<d1>-<d2>-<d3>-<rid>`，至少包含 4 段数字。
    count >= 4
}

/// 按 Windows 反斜杠 `\` 语义拼接子路径段，确保在 macOS/Linux 上运行纯路径决策单测时也产出确定性 Windows 路径。
fn join_win_path(base: &Path, segments: &[&str]) -> PathBuf {
    let mut text = base.to_string_lossy().into_owned();
    for segment in segments {
        let trimmed = segment.trim_matches(['\\', '/']);
        if trimmed.is_empty() {
            continue;
        }
        if !text.is_empty() && !text.ends_with(['\\', '/']) {
            text.push('\\');
        }
        text.push_str(trimmed);
    }
    PathBuf::from(text)
}

/// 在根目录下拼接开始菜单「程序」子路径。
fn start_menu_programs_under(root: &Path) -> PathBuf {
    join_win_path(root, &START_MENU_PROGRAMS_SEGMENTS)
}

/// 由用户 Profile 根目录推导其漫游开始菜单目录（`<Profile>\AppData\Roaming\Microsoft\Windows\Start Menu\Programs`）。
fn user_start_menu_from_profile(profile: &Path) -> PathBuf {
    start_menu_programs_under(&join_win_path(profile, &["AppData", "Roaming"]))
}

/// 判断单个可选路径是否可用（非空且不位于 `systemprofile`）。
fn is_usable_user_path(path: &Option<PathBuf>) -> bool {
    path.as_ref()
        .is_some_and(|p| !p.as_os_str().is_empty() && !is_system_profile_path(p))
}

/// 决策应扫描的开始菜单与桌面目录：登录用户优先，其次当前非 SYSTEM 进程用户，再兜底真实用户 Profile SID，
/// 最后追加机器级 `ProgramData` 开始菜单与 `Public\Desktop`；拒绝所有 `systemprofile` 候选并大小写不敏感去重。
pub fn decide_app_scan_dirs(inputs: &AppScanDirInputs) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut has_real_user_dir = false;

    if let Some(user) = &inputs.console_user {
        if let Some(profile) = &user.profile
            && !is_system_profile_path(profile)
        {
            candidates.push(user_start_menu_from_profile(profile));
            has_real_user_dir = true;
        }
        if let Some(desktop) = &user.desktop
            && !is_system_profile_path(desktop)
        {
            candidates.push(desktop.clone());
            has_real_user_dir = true;
        }
    }

    if is_usable_user_path(&inputs.process_appdata)
        && let Some(appdata) = &inputs.process_appdata
    {
        candidates.push(start_menu_programs_under(appdata));
        has_real_user_dir = true;
    }
    if is_usable_user_path(&inputs.process_desktop)
        && let Some(desktop) = &inputs.process_desktop
    {
        candidates.push(desktop.clone());
        has_real_user_dir = true;
    }

    // 仅当既未拿到活动控制台用户令牌，又处于 `LocalSystem`（进程目录缺失或指向 `systemprofile`）时，
    // 才按预期交互用户 SID 精确兜底；未知预期 SID 或跨用户条目严禁纳入候选。
    if !has_real_user_dir && let Some(expected) = inputs.expected_user_sid.as_deref() {
        for (sid, profile_path) in &inputs.profile_sid_entries {
            if sid.eq_ignore_ascii_case(expected)
                && is_real_user_profile_sid(sid)
                && !is_system_profile_path(profile_path)
            {
                candidates.push(user_start_menu_from_profile(profile_path));
                candidates.push(join_win_path(profile_path, &["Desktop"]));
            }
        }
    }

    if let Some(program_data) = &inputs.program_data {
        candidates.push(start_menu_programs_under(program_data));
    }
    if let Some(public_dir) = &inputs.public_dir {
        candidates.push(join_win_path(public_dir, &["Desktop"]));
    }

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty() && !is_system_profile_path(path))
        .filter(|path| {
            let key = path
                .to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_ascii_lowercase();
            seen.insert(key)
        })
        .collect()
}

/// 决策真实用户的 `AppData\Local` 路径（用于定位 `WindowsApps\wt.exe`），拒绝落入 `systemprofile`。
pub fn decide_user_local_appdata(inputs: &AppScanDirInputs) -> Option<PathBuf> {
    if let Some(user) = &inputs.console_user
        && let Some(profile) = &user.profile
        && !is_system_profile_path(profile)
    {
        return Some(join_win_path(profile, &["AppData", "Local"]));
    }
    if is_usable_user_path(&inputs.process_local_appdata) {
        return inputs.process_local_appdata.clone();
    }
    let expected = inputs.expected_user_sid.as_deref()?;
    inputs
        .profile_sid_entries
        .iter()
        .find(|(sid, path)| {
            sid.eq_ignore_ascii_case(expected)
                && is_real_user_profile_sid(sid)
                && !is_system_profile_path(path)
        })
        .map(|(_, profile)| join_win_path(profile, &["AppData", "Local"]))
}

/// 从真实环境采集决策输入：环境变量 + 活动控制台用户令牌目录 + 必要时的 `ProfileList` 注册表 SID 兜底。
pub fn collect_app_scan_dir_inputs() -> AppScanDirInputs {
    let public_dir = std::env::var_os("PUBLIC").map(PathBuf::from).or_else(|| {
        std::env::var_os("SystemDrive")
            .map(|drive| PathBuf::from(format!("{}\\Users\\Public", drive.to_string_lossy())))
    });
    let console_user = resolve_active_console_user_known_dirs();
    let expected_user_sid = console_user
        .as_ref()
        .and_then(|u| u.user_sid.clone())
        .or_else(crate::platform::win_session::current_process_non_system_user_sid);
    let process_appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let process_local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let process_desktop = dirs::desktop_dir();

    let need_sid_fallback = expected_user_sid.is_some()
        && console_user
            .as_ref()
            .is_none_or(|u| !is_usable_user_path(&u.profile) && !is_usable_user_path(&u.desktop))
        && !is_usable_user_path(&process_appdata)
        && !is_usable_user_path(&process_desktop);

    let profile_sid_entries = if need_sid_fallback {
        let mut entries = read_windows_profile_list_sids();
        if let Some(expected) = expected_user_sid.as_deref() {
            entries.retain(|(sid, _)| sid.eq_ignore_ascii_case(expected));
        }
        entries
    } else {
        Vec::new()
    };

    AppScanDirInputs {
        program_data: std::env::var_os("ProgramData").map(PathBuf::from),
        public_dir,
        console_user,
        process_appdata,
        process_local_appdata,
        process_desktop,
        expected_user_sid,
        profile_sid_entries,
    }
}

/// 解析当前上下文下真实可扫描的开始菜单与桌面目录列表。
pub fn resolve_app_scan_dirs() -> Vec<PathBuf> {
    decide_app_scan_dirs(&collect_app_scan_dir_inputs())
}

/// 只读枚举 Windows 注册表 `ProfileList` 中的 `(SID, ProfileImagePath)` 对；非 Windows 平台返回空列表。
#[cfg(not(windows))]
fn read_windows_profile_list_sids() -> Vec<(String, PathBuf)> {
    Vec::new()
}

/// 只读枚举 `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList` 中真实用户的 Profile 路径。
#[cfg(windows)]
fn read_windows_profile_list_sids() -> Vec<(String, PathBuf)> {
    use windows::{
        Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
                RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
            },
        },
        core::{PCWSTR, PWSTR},
    };

    /// `HKEY` RAII 守卫，保证离开作用域必调 `RegCloseKey`。
    struct OwnedHkey(HKEY);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `RegOpenKeyExW` 成功打开且仅关闭一次。
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn to_wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey_w = to_wide_null(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList");
    let mut root_key = HKEY::default();
    // SAFETY: 只读打开 `HKLM\...\ProfileList`，成功后交由 `OwnedHkey` 托管关闭。
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root_key,
        )
    };
    if open_err != ERROR_SUCCESS {
        return Vec::new();
    }
    let root_guard = OwnedHkey(root_key);

    let value_name_w = to_wide_null("ProfileImagePath");
    let mut results = Vec::new();
    for index in 0..256u32 {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: `root_guard.0` 有效，`name_buf` 长度与 `name_len` 匹配。
        let err = unsafe {
            RegEnumKeyExW(
                root_guard.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if err != ERROR_SUCCESS {
            break;
        }
        let sid = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if !is_real_user_profile_sid(&sid) {
            continue;
        }
        let sid_w = to_wide_null(&sid);
        let mut sid_key = HKEY::default();
        // SAFETY: 只读打开子键，成功后交由 `OwnedHkey` 托管关闭。
        let sub_err = unsafe {
            RegOpenKeyExW(
                root_guard.0,
                PCWSTR(sid_w.as_ptr()),
                Some(0),
                KEY_READ,
                &mut sid_key,
            )
        };
        if sub_err != ERROR_SUCCESS {
            continue;
        }
        let sid_guard = OwnedHkey(sid_key);
        let mut data_type = REG_VALUE_TYPE::default();
        let mut data_buf = vec![0u8; 1024];
        let mut data_len = data_buf.len() as u32;
        // SAFETY: 查询 `ProfileImagePath` 字符串值，缓冲区长度显式传入并校验返回字节数。
        let q_err = unsafe {
            RegQueryValueExW(
                sid_guard.0,
                PCWSTR(value_name_w.as_ptr()),
                None,
                Some(&mut data_type),
                Some(data_buf.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if q_err != ERROR_SUCCESS || (data_type != REG_SZ && data_type != REG_EXPAND_SZ) {
            continue;
        }
        let byte_len = (data_len as usize).min(data_buf.len());
        let units: Vec<u16> = data_buf[..byte_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_le_bytes(p))
            .take_while(|&u| u != 0)
            .collect();
        let path_str = String::from_utf16_lossy(&units);
        let trimmed = path_str.trim();
        if !trimmed.is_empty() && !trimmed.contains('%') {
            results.push((sid, PathBuf::from(trimmed)));
        }
    }
    results
}
