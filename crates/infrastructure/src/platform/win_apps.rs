//! Windows 已安装常用桌面应用枚举（V1/V2）与非阻塞远程快速启动适配模块。
//!
//! 设计取舍：
//! - 通过 `profile_dirs` 统一决策登录用户开始菜单、桌面与公共目录，在 `LocalSystem` 服务 Worker
//!   上下文中通过活动控制台用户令牌/真实用户 Profile SID 与公共目录扫描，绝不落入 `systemprofile`；
//! - V1 保留 `.lnk` / `.exe` 路径并通过 `ShellExecuteW` / `Command::spawn` 在当前交互用户桌面非阻塞拉起，
//!   规避 COM `IShellLink` 线程套间冲突与崩溃风险；
//! - V2 在 `catalog_v2` / `running` / `lnk` 子模块中补齐 `.lnk` 二进制目标解析、运行进程与可见窗口标题匹配，
//!   并提供跨平台统一入口 `list_installed_apps_v2()`；
//! - 过滤卸载/帮助/自述等噪声快捷方式，按小写名称去重、稳定排序并限制上限为 500 项。
//!
//! @author kongweiguang

pub mod catalog_v2;
#[cfg(windows)]
pub mod icons;
pub mod lnk;
pub mod profile_dirs;
pub mod running;

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use nndesk_application::ports::system::InstalledAppDescriptor;

pub use catalog_v2::{
    AppCatalogEntryV2Info, build_windows_v2_entries, infer_windows_english_name,
    list_installed_apps_v2, list_windows_installed_apps_v2,
};
pub use profile_dirs::{
    AppScanDirInputs, decide_app_scan_dirs, decide_user_local_appdata, is_real_user_profile_sid,
    is_system_profile_path, resolve_app_scan_dirs,
};
pub use running::{
    MAX_WINDOW_TITLES_PER_APP, WinProcessInfo, WinRunningSnapshot, WinWindowInfo,
    collect_windows_running_snapshot, match_windows_running_app, normalize_win_path,
    try_collect_windows_running_snapshot,
};

use crate::{error::InfraError, platform::win_user_process};

/// 被控端快速启动应用列表单次返回上限，兼顾常用软件覆盖与控制端弹窗浏览体验。
pub const MAX_DISCOVERED_APPS: usize = 500;

/// 目录筛选和实际附着共用目标解析，快捷方式仍保留原入口用于稳定身份核验。
///
/// 设计原因：启动器会按交互用户环境展开 `%VAR%`，发现阶段必须用同一规则看到同一个目标，
/// 否则 `%LOCALAPPDATA%\Programs\...\app.exe` 这类快捷方式会在目录枚举后被误判为不可附着。
pub fn standalone_target_path(path: &str) -> Option<String> {
    let entry = expand_interactive_template(path);
    let image = match lnk::read_lnk(Path::new(&entry)).and_then(|parsed| parsed.target_path) {
        Some(target) => expand_interactive_template(&target),
        None => entry,
    };
    let image = normalize_win_path(&image);
    (image.ends_with(".exe") && Path::new(&image).is_absolute()).then_some(image)
}

/// 按交互登录用户环境展开 `%VAR%` 模板；无需展开时不做任何令牌解析（目录扫描不为每个条目复制令牌）。
fn expand_interactive_template(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    win_user_process::InteractiveUserContext::resolve(None, None)
        .map(|context| context.environment().expand_template(text))
        .unwrap_or_else(|_| text.to_owned())
}

/// 开始菜单子目录递归扫描最大深度，避免符号链接环或深层目录拖慢枚举。
const MAX_SCAN_DEPTH: usize = 4;

/// 过滤掉卸载器、文档、帮助与许可证等非核心启动快捷方式。
const NOISE_NAME_PATTERNS: [&str; 12] = [
    "uninstall",
    "readme",
    "manual",
    "help",
    "license",
    "website",
    "documentation",
    "卸载",
    "帮助",
    "说明",
    "自述",
    "官网",
];

/// 扫描给定开始菜单/桌面目录集合中的 `.lnk` 快捷方式并与内置应用合并、去重、排序与截断（供生产与离线单测共用）。
pub fn discover_apps_from_dirs(
    start_menu_dirs: &[PathBuf],
    builtin_apps: Vec<InstalledAppDescriptor>,
) -> Vec<InstalledAppDescriptor> {
    let mut seen_lower = HashSet::new();
    let mut results = Vec::new();

    // 优先保留常见内置系统应用（记事本、资源管理器、Edge、终端等），确保始终处于稳定可见集合内。
    for app in builtin_apps {
        let key = app.name.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_lower.insert(key) {
            results.push(app);
        }
    }

    let mut shortcuts = Vec::new();
    for root in start_menu_dirs {
        collect_lnk_shortcuts(root, 0, &mut shortcuts);
    }
    shortcuts.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.executable_path.cmp(&b.executable_path))
    });

    for app in shortcuts {
        if results.len() >= MAX_DISCOVERED_APPS {
            break;
        }
        let key = app.name.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_lower.insert(key) {
            results.push(app);
        }
    }

    results.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    results.truncate(MAX_DISCOVERED_APPS);
    results
}

/// 枚举当前 Windows 主机已安装的常用桌面应用列表（登录用户与公共开始菜单/桌面 `.lnk` + 常见内置应用）。
pub fn list_windows_installed_apps() -> Result<Vec<InstalledAppDescriptor>, InfraError> {
    #[cfg(windows)]
    {
        let inputs = profile_dirs::collect_app_scan_dir_inputs();
        let dirs = decide_app_scan_dirs(&inputs);
        let local_app_data = decide_user_local_appdata(&inputs);
        let builtins = collect_windows_builtin_apps(local_app_data.as_deref());
        Ok(discover_apps_from_dirs(&dirs, builtins))
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// 在 Windows 当前交互用户桌面非阻塞启动指定应用（支持 `.exe`、`.lnk` 与应用别名）。
pub fn launch_windows_remote_app(
    name: &str,
    executable_path: &str,
    args: &[String],
) -> Result<(), InfraError> {
    let trimmed = validate_launch_path(executable_path)?;
    #[cfg(windows)]
    {
        win_launch_impl::spawn_detached(name, trimmed, args)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, trimmed, args);
        Err(InfraError::Unsupported {
            feature: "quick_launch",
            reason: "This is not Windows, so Windows quick launch apps are not supported"
                .to_owned(),
        })
    }
}

/// 校验远程启动应用路径非空、不含 NUL 字节且长度在合理范围内。
pub fn validate_launch_path(executable_path: &str) -> Result<&str, InfraError> {
    let trimmed = executable_path.trim();
    if trimmed.is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "The quick launch app path cannot be empty",
        ));
    }
    if trimmed.contains('\0') {
        return Err(InfraError::invalid_input(
            "executable_path",
            "The quick launch app path contains an illegal NUL character",
        ));
    }
    Ok(trimmed)
}

/// 根据应用名称与路径推断前端可展示的轻量语义图标键。
pub fn infer_app_icon_key(name: &str, path: &str) -> Option<String> {
    let lower = format!(
        "{} {}",
        name.to_ascii_lowercase(),
        path.to_ascii_lowercase()
    );
    let key = if lower.contains("edge")
        || lower.contains("chrome")
        || lower.contains("firefox")
        || lower.contains("browser")
        || lower.contains("safari")
    {
        "browser"
    } else if lower.contains("terminal")
        || lower.contains("powershell")
        || lower.contains("pwsh")
        || lower.contains("wt.exe")
        || lower.contains("cmd")
        || lower.contains("终端")
    {
        "terminal"
    } else if lower.contains("code")
        || lower.contains("notepad")
        || lower.contains("记事本")
        || lower.contains("idea")
        || lower.contains("studio")
    {
        "editor"
    } else if lower.contains("explorer") || lower.contains("资源管理器") || lower.contains("finder")
    {
        "folder"
    } else if lower.contains("calc") || lower.contains("计算器") {
        "calculator"
    } else if lower.contains("taskmgr") || lower.contains("任务管理器") {
        "system"
    } else {
        "app"
    };
    Some(key.to_owned())
}

/// 递归收集单个开始菜单/桌面目录下的 `.lnk` 快捷方式，自动跳过噪声条目与超过深度上限的子目录。
fn collect_lnk_shortcuts(dir: &Path, depth: usize, out: &mut Vec<InstalledAppDescriptor>) {
    if depth > MAX_SCAN_DEPTH || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_lnk_shortcuts(&path, depth + 1, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let is_lnk = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
        if !is_lnk {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let display_name = stem.trim();
        if display_name.is_empty() || is_noise_shortcut_name(display_name) {
            continue;
        }
        let Some(path_str) = path.to_str() else {
            continue;
        };
        out.push(InstalledAppDescriptor {
            name: display_name.to_owned(),
            executable_path: path_str.to_owned(),
            icon_key: infer_app_icon_key(display_name, path_str),
        });
    }
}

/// 判断快捷方式名称是否属于卸载、文档或帮助等噪声项。
fn is_noise_shortcut_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    NOISE_NAME_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 检测本机磁盘上存在的常见 Windows 内置应用，确保新装机器与 `LocalSystem` 服务模式都有开箱可用的启动项。
#[cfg(windows)]
fn collect_windows_builtin_apps(local_app_data: Option<&Path>) -> Vec<InstalledAppDescriptor> {
    let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());

    let mut candidates: Vec<(&str, Vec<PathBuf>, &str)> = vec![
        (
            "Microsoft Edge",
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            ],
            "browser",
        ),
        (
            "Notepad",
            vec![
                PathBuf::from(&sys_root)
                    .join("System32")
                    .join("notepad.exe"),
            ],
            "editor",
        ),
        (
            "File Explorer",
            vec![PathBuf::from(&sys_root).join("explorer.exe")],
            "folder",
        ),
        (
            "PowerShell",
            vec![
                PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                PathBuf::from(&sys_root)
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe"),
            ],
            "terminal",
        ),
        (
            "Task Manager",
            vec![
                PathBuf::from(&sys_root)
                    .join("System32")
                    .join("taskmgr.exe"),
            ],
            "system",
        ),
        (
            "Calculator",
            vec![PathBuf::from(&sys_root).join("System32").join("calc.exe")],
            "calculator",
        ),
    ];

    if let Some(local_root) = local_app_data
        && !is_system_profile_path(local_root)
    {
        candidates.insert(
            3,
            (
                "Windows Terminal",
                vec![
                    local_root
                        .join("Microsoft")
                        .join("WindowsApps")
                        .join("wt.exe"),
                ],
                "terminal",
            ),
        );
    }

    let mut builtins = Vec::new();
    for (name, paths, icon) in candidates {
        if let Some(found) = paths.into_iter().find(|p| p.is_file())
            && let Some(path_str) = found.to_str()
        {
            builtins.push(InstalledAppDescriptor {
                name: name.to_owned(),
                executable_path: path_str.to_owned(),
                icon_key: Some(icon.to_owned()),
            });
        }
    }
    builtins
}

#[cfg(windows)]
mod win_launch_impl {
    use std::path::Path;

    use super::lnk;
    use crate::{error::InfraError, platform::win_user_process};

    /// 以真实交互式登录用户身份启动远端应用：解析 `.lnk` 目标/参数/工作目录并用用户环境块展开，
    /// 普通可执行文件直接 `CreateProcessAsUserW`，需要壳层关联的非 exe 目标在用户上下文用 `cmd start` 激活，
    /// 绝不在 SYSTEM 身份下直接 `ShellExecuteW`。
    pub(super) fn spawn_detached(
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), InfraError> {
        let context = win_user_process::InteractiveUserContext::resolve(None, None)
            .map_err(InfraError::from)?;
        let environment = context.environment();
        let expanded_path = environment.expand_template(executable_path);
        let path = Path::new(&expanded_path);
        let is_lnk = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
        if is_lnk {
            if let Some(parsed) = lnk::read_lnk(path) {
                let working_dir = parsed
                    .working_directory
                    .as_deref()
                    .map(|v| environment.expand_template(v))
                    .filter(|v| !v.trim().is_empty())
                    .map(std::path::PathBuf::from);
                let lnk_args = parsed
                    .arguments
                    .as_deref()
                    .map(|v| environment.expand_template(v))
                    .map(|v| win_user_process::split_windows_command_line(&v))
                    .unwrap_or_default();
                if let Some(target_raw) = parsed.target_path {
                    let target = environment.expand_template(&target_raw);
                    let target_path = Path::new(&target);
                    let is_exe = target_path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
                    let mut combined_args = lnk_args;
                    combined_args.extend(args.iter().cloned());
                    if is_exe {
                        return context
                            .launch(
                                target_path,
                                &combined_args,
                                working_dir.as_deref(),
                                false,
                                true,
                            )
                            .map(|_| ())
                            .map_err(|err| map_launch_error(name, &target, err));
                    }
                    return context
                        .launch_shell_activation(&target, &combined_args, working_dir.as_deref())
                        .map(|_| ())
                        .map_err(|err| map_launch_error(name, &target, err));
                }
            }
            // 无法离线解析的 UWP/环境变量型快捷方式交由用户上下文的 cmd start 打开，绝不以 SYSTEM 执行。
            return context
                .launch_shell_activation(&expanded_path, args, None)
                .map(|_| ())
                .map_err(|err| map_launch_error(name, &expanded_path, err));
        }

        let is_exe = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        if is_exe {
            return context
                .launch(path, args, None, false, true)
                .map(|_| ())
                .map_err(|err| map_launch_error(name, &expanded_path, err));
        }
        context
            .launch_shell_activation(&expanded_path, args, None)
            .map(|_| ())
            .map_err(|err| map_launch_error(name, &expanded_path, err))
    }

    /// 将结构化用户启动错误统一映射为远端快速启动可读错误。
    fn map_launch_error(
        name: &str,
        target: &str,
        error: win_user_process::UserLaunchError,
    ) -> InfraError {
        InfraError::SystemControl {
            action: "launch_remote_app",
            reason: format!("Failed to launch remote app {name} ({target}): {error}"),
        }
    }
}
