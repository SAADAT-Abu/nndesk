//! 独立应用前台归属的共享纯策略：目标自身或其已验证的瞬态菜单浮层位于前台时视为有效前台。
//! @author kongweiguang

/// 目标窗口或其瞬态浮层的前台观测事实，由各平台适配层填充，避免不同模块各自解释窗口样式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundFacts<'a> {
    /// 当前系统前台窗口句柄。
    pub handle: u64,
    /// 前台窗口的原生 owner 句柄（无归属时为空）。
    pub owner: Option<u64>,
    /// 前台窗口所属进程号。
    pub pid: u32,
    /// 前台窗口是否可见。
    pub visible: bool,
    /// 前台窗口是否最小化。
    pub minimized: bool,
    /// 前台窗口类别名，用于识别 `#32768` 菜单与排除 `#32770` 模态。
    pub class_name: &'a str,
    /// 是否具有 `WS_POPUP` 样式。
    pub popup_style: bool,
    /// 是否具有 `WS_EX_TOOLWINDOW` 或 `WS_EX_NOACTIVATE` 扩展样式。
    pub tool_or_no_activate: bool,
}

/// 仅把 `#32768` 系统菜单或带工具窗/不激活扩展样式的 `WS_POPUP` 视为瞬态浮层，模态对话框不在此列。
pub fn is_transient_popup(class_name: &str, popup_style: bool, tool_or_no_activate: bool) -> bool {
    class_name != "#32770" && (class_name == "#32768" || (popup_style && tool_or_no_activate))
}

/// 判断目标窗口是否拥有有效前台：自身命中，或同进程、可见未最小化的归属瞬态浮层命中。
///
/// 共享此判据可确保发现/目录发布、输入授权与激活确认不会对同一种菜单浮层得出不同结论；
/// 普通模态对话框、无归属窗口或跨进程浮层都不能借由 owner 关系冒充目标前台。
pub fn is_owned_effective_foreground(
    target_handle: u64,
    target_pid: u32,
    foreground: &ForegroundFacts<'_>,
) -> bool {
    if target_handle == 0 {
        return false;
    }
    if foreground.handle == target_handle {
        return true;
    }
    target_pid != 0
        && foreground.pid == target_pid
        && foreground.owner == Some(target_handle)
        && foreground.visible
        && !foreground.minimized
        && is_transient_popup(
            foreground.class_name,
            foreground.popup_style,
            foreground.tool_or_no_activate,
        )
}
