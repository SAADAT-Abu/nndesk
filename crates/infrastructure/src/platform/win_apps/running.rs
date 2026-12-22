//! Windows 运行进程与可见窗口采集及纯函数匹配。
//!
//! 设计取舍：
//! - 匹配逻辑完全抽离为纯函数 `match_windows_running_app`，接收显式快照，可在任意平台用假数据验证；
//! - 原生采集通过 `EnumProcesses` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` +
//!   `QueryFullProcessImageNameW` 获取进程映像路径，再通过 `EnumWindows` + `IsWindowVisible` +
//!   `GetWindowTextW` + `GetWindowThreadProcessId` 采集可见窗口标题，所有句柄均由 RAII 守卫释放；
//! - 路径匹配优先完整归一化路径精确匹配（避免同 exe 名不同渠道应用误判）；仅对系统别名目录
//!   （`\system32\` / `\syswow64\` / `\windowsapps\`）或纯文件名目标允许按 `.exe` 文件名回退匹配
//!   （解决 Windows 11 `System32\notepad.exe` 实际运行 `WindowsApps\...\Notepad.exe` 的问题），
//!   同时排除 `update.exe`/`launcher.exe`/`rundll32.exe` 等通用宿主名。
//!
//! @author kongweiguang

use std::collections::HashSet;

/// 单个应用最多保留的可见窗口标题数量。
pub const MAX_WINDOW_TITLES_PER_APP: usize = 8;

/// 不允许仅凭文件名回退匹配的通用启动器/宿主进程名。
const GENERIC_HOST_EXES: [&str; 7] = [
    "update.exe",
    "squirrel.exe",
    "launcher.exe",
    "rundll32.exe",
    "msiexec.exe",
    "conhost.exe",
    "svchost.exe",
];

/// 运行中的 Windows 进程信息（PID 与完整映像路径）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WinProcessInfo {
    pub pid: u32,
    pub image_path: String,
}

/// 可见的 Windows 顶层窗口信息（所属 PID、窗口标题与进程映像路径）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WinWindowInfo {
    pub pid: u32,
    pub title: String,
    pub image_path: String,
}

/// Windows 运行态快照（运行进程 + 可见顶层窗口）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WinRunningSnapshot {
    pub processes: Vec<WinProcessInfo>,
    pub windows: Vec<WinWindowInfo>,
}

/// 归一化 Windows 路径以便大小写不敏感比较：去首尾空白、去 `\\?\` 前缀、统一 `\` 并转小写。
pub fn normalize_win_path(path: &str) -> String {
    let trimmed = path.trim().replace('/', "\\");
    let stripped = trimmed
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| trimmed.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or(trimmed);
    stripped.to_ascii_lowercase()
}

/// 提取归一化路径中的 `.exe` 文件名（小写）；非 `.exe` 返回 `None`。
pub fn win_exe_filename(normalized_path: &str) -> Option<&str> {
    let file_name = normalized_path.rsplit('\\').next()?;
    file_name.ends_with(".exe").then_some(file_name)
}

/// 判断该目标路径是否允许在完整路径未命中时按 `.exe` 文件名回退匹配（系统目录/别名或纯文件名）。
fn allows_filename_fallback(normalized_target: &str, exe_name: &str) -> bool {
    if GENERIC_HOST_EXES.contains(&exe_name) {
        return false;
    }
    !normalized_target.contains('\\')
        || normalized_target.contains("\\system32\\")
        || normalized_target.contains("\\syswow64\\")
        || normalized_target.contains("\\windowsapps\\")
}

/// 判断给定进程/窗口映像路径是否与目标 `.exe` 匹配。
fn image_matches_target(
    normalized_image: &str,
    normalized_target: &str,
    fallback_exe_name: Option<&str>,
) -> bool {
    if normalized_image.is_empty() {
        return false;
    }
    if normalized_image == normalized_target {
        return true;
    }
    if let Some(target_exe) = fallback_exe_name
        && let Some(image_exe) = win_exe_filename(normalized_image)
    {
        return image_exe == target_exe;
    }
    false
}

/// 将单个应用条目（原始路径 + 可选 `.lnk` 解析后的目标 `.exe`）与运行快照匹配，
/// 返回 `(is_running, window_titles)`。
pub fn match_windows_running_app(
    entry_path: &str,
    resolved_target_exe: Option<&str>,
    snapshot: &WinRunningSnapshot,
) -> (bool, Vec<String>) {
    let candidate = resolved_target_exe
        .map(normalize_win_path)
        .filter(|path| win_exe_filename(path).is_some())
        .or_else(|| {
            let norm = normalize_win_path(entry_path);
            win_exe_filename(&norm).is_some().then_some(norm)
        });
    let Some(target_norm) = candidate else {
        return (false, Vec::new());
    };
    let Some(target_exe) = win_exe_filename(&target_norm) else {
        return (false, Vec::new());
    };
    let fallback_exe = allows_filename_fallback(&target_norm, target_exe).then_some(target_exe);

    let mut matched_pids: HashSet<u32> = HashSet::new();
    for proc_info in &snapshot.processes {
        let img = normalize_win_path(&proc_info.image_path);
        if image_matches_target(&img, &target_norm, fallback_exe) {
            matched_pids.insert(proc_info.pid);
        }
    }

    let mut titles = Vec::new();
    let mut matched_any_window = false;
    for win in &snapshot.windows {
        let img = normalize_win_path(&win.image_path);
        let matched = matched_pids.contains(&win.pid)
            || image_matches_target(&img, &target_norm, fallback_exe);
        if !matched {
            continue;
        }
        matched_any_window = true;
        matched_pids.insert(win.pid);
        let title = win.title.trim();
        if !title.is_empty()
            && titles.len() < MAX_WINDOW_TITLES_PER_APP
            && !titles.iter().any(|existing| existing == title)
        {
            titles.push(title.to_owned());
        }
    }

    let is_running = !matched_pids.is_empty() || matched_any_window;
    (is_running, titles)
}

/// 采集当前 Windows 桌面的运行进程与可见顶层窗口快照；枚举失败时返回 Err，绝不伪装成空快照。
pub fn try_collect_windows_running_snapshot() -> std::io::Result<WinRunningSnapshot> {
    #[cfg(windows)]
    {
        win32_impl::collect_snapshot()
    }
    #[cfg(not(windows))]
    {
        Ok(WinRunningSnapshot::default())
    }
}

/// 兼容既有目录扫描调用：失败记录告警并回退空快照，宿主发现路径必须使用 `try_` 版本保留旧授权。
pub fn collect_windows_running_snapshot() -> WinRunningSnapshot {
    match try_collect_windows_running_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(%error, "枚举系统进程失败，返回空运行快照");
            WinRunningSnapshot::default()
        }
    }
}

#[cfg(windows)]
mod win32_impl {
    use std::{
        collections::{HashMap, HashSet},
        mem::size_of,
    };

    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, HWND, LPARAM},
            Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            System::{
                ProcessStatus::EnumProcesses,
                Threading::{
                    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                    QueryFullProcessImageNameW,
                },
            },
            UI::WindowsAndMessaging::{
                EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
                IsWindowVisible,
            },
        },
        core::{BOOL, PWSTR},
    };

    use super::{WinProcessInfo, WinRunningSnapshot, WinWindowInfo};

    /// Win32 内核句柄 RAII 守卫，离开作用域自动 `CloseHandle`。
    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `OpenProcess` 成功返回且仅关闭一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    #[derive(Default)]
    struct WindowScan {
        visible: Vec<(u32, String)>,
        cloaked: HashSet<u32>,
    }

    /// 仅有隐藏窗口的 PID 不计入运行态，保留有其他可见窗口或无窗口的普通进程；枚举失败必须上报调用方。
    pub(super) fn collect_snapshot() -> std::io::Result<WinRunningSnapshot> {
        let mut pid_paths: HashMap<u32, Option<String>> = HashMap::new();
        let mut processes = Vec::new();

        for pid in enumerate_pids()? {
            if pid == 0 {
                continue;
            }
            let image = resolve_pid_image(pid, &mut pid_paths);
            if let Some(image_path) = image {
                processes.push(WinProcessInfo { pid, image_path });
            }
        }

        let mut scan = WindowScan::default();
        let lparam = LPARAM((&raw mut scan) as isize);
        let _ = unsafe { EnumWindows(Some(enum_visible_windows_proc), lparam) };

        let mut windows = Vec::with_capacity(scan.visible.len());
        for (pid, title) in scan.visible {
            scan.cloaked.remove(&pid);
            if let Some(image_path) = resolve_pid_image(pid, &mut pid_paths) {
                windows.push(WinWindowInfo {
                    pid,
                    title,
                    image_path,
                });
            }
        }

        processes.retain(|proc| !scan.cloaked.contains(&proc.pid));
        Ok(WinRunningSnapshot { processes, windows })
    }

    /// 通过 `EnumProcesses` 枚举当前系统全部进程 PID，缓冲区满时自动扩容（上限 16384 项）；系统调用失败显式上报。
    fn enumerate_pids() -> std::io::Result<Vec<u32>> {
        let mut capacity = 1024usize;
        for _ in 0..5 {
            let mut pids = vec![0u32; capacity];
            let cb = (pids.len() * size_of::<u32>()) as u32;
            let mut bytes_returned = 0u32;
            // SAFETY: `pids` 可写字节长度等于 `cb`，`bytes_returned` 接收实际写入字节数。
            let ok = unsafe { EnumProcesses(pids.as_mut_ptr(), cb, &mut bytes_returned) };
            if let Err(error) = ok {
                return Err(std::io::Error::from_raw_os_error(error.code().0));
            }
            let count = (bytes_returned as usize) / size_of::<u32>();
            if count < capacity || capacity >= 16_384 {
                pids.truncate(count);
                return Ok(pids);
            }
            capacity *= 2;
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "The number of system processes exceeds the enumeration limit",
        ))
    }

    /// 带缓存查询进程完整 Win32 映像路径，避免对同一 PID 重复 `OpenProcess`。
    fn resolve_pid_image(pid: u32, cache: &mut HashMap<u32, Option<String>>) -> Option<String> {
        cache
            .entry(pid)
            .or_insert_with(|| query_process_image_path(pid))
            .clone()
    }

    /// 以只读最小权限打开进程并查询其完整 Win32 可执行映像路径。
    fn query_process_image_path(pid: u32) -> Option<String> {
        // SAFETY: 仅申请最低只读权限 `PROCESS_QUERY_LIMITED_INFORMATION`，由 `HandleGuard` 自动关闭。
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let _guard = HandleGuard(handle);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` 有效可写且长度由 `len` 准确告知。
        unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .ok()?;
        if len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    /// DWM 隐藏的窗口仍有可见样式；查询失败时保留原始可见性判断。
    unsafe extern "system" fn enum_visible_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out_ptr = lparam.0 as *mut WindowScan;
        if out_ptr.is_null() {
            return BOOL(0);
        }
        // SAFETY: `hwnd` 由 Win32 `EnumWindows` 保证为当前枚举窗口句柄。
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let mut cloaked = 0u32;
        if unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            )
        }
        .is_ok()
            && cloaked != 0
        {
            unsafe { (*out_ptr).cloaked.insert(pid) };
            return BOOL(1);
        }
        let text_len = unsafe { GetWindowTextLengthW(hwnd) };
        if text_len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (text_len as usize).min(512) + 1];
        // SAFETY: `buf` 至少可容纳 1 个 NUL 终止符，`GetWindowTextW` 返回写入字符数（不含 NUL）。
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return BOOL(1);
        }
        if pid != 0 {
            unsafe { (*out_ptr).visible.push((pid, trimmed.to_owned())) };
        }
        BOOL(1)
    }
}
