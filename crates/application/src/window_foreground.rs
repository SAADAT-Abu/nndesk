//! 独立应用窗口关系与前台归属的共享纯策略。
//! @author kongweiguang

/// 发现、激活、合成和输入四层共用的窗口关系事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRelationRole {
    /// 自绘/显式模态及有 Owner 的独立工具窗，拥有独立推流槽位和输入归属。
    IndependentModal,
    /// 已验证强归属的瞬态菜单/弹出层，可合成并继承父窗输入授权。
    VerifiedTransient,
    /// 仅凭样式或面积重叠关联的无 Owner 浮层，只允许视觉展示，严禁输入授权。
    WeaklyAssociatedOverlay,
    /// 与父窗没有已验证关系的无关兄弟窗口。
    UnrelatedSibling,
}

/// 分类所需的原始样式事实，由各平台适配层填充，不含可以伪造的远端窗口编号。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRelationFacts<'a> {
    pub class_name: &'a str,
    pub has_owner: bool,
    pub owner_disabled: bool,
    pub popup_style: bool,
    pub tool_or_no_activate: bool,
    /// 仅发现层可提供的空白小窗视觉提示；前台与输入必须显式传 false。
    pub visual_overlay_hint: bool,
}

/// 只把 `#32768` 系统菜单或带工具窗/不激活扩展样式的 `WS_POPUP` 视为瞬态样式。
/// 该函数只描述样式，不代表 Owner 已验证或允许输入。
pub fn is_transient_popup(class_name: &str, popup_style: bool, tool_or_no_activate: bool) -> bool {
    class_name != "#32770" && (class_name == "#32768" || (popup_style && tool_or_no_activate))
}

/// 根据共享事实区分四类窗口关系；无 Owner 的瞬态样式只能降级为弱关联。
pub fn classify_window_relation(facts: WindowRelationFacts<'_>) -> WindowRelationRole {
    let transient = is_transient_popup(
        facts.class_name,
        facts.popup_style,
        facts.tool_or_no_activate,
    );
    if facts.has_owner && facts.class_name == "#32768" {
        return WindowRelationRole::VerifiedTransient;
    }
    if facts.owner_disabled || facts.class_name == "#32770" {
        return WindowRelationRole::IndependentModal;
    }
    match (facts.has_owner, transient) {
        (true, true) => WindowRelationRole::VerifiedTransient,
        (true, false) => WindowRelationRole::IndependentModal,
        (false, true) => WindowRelationRole::WeaklyAssociatedOverlay,
        (false, false) if facts.visual_overlay_hint => WindowRelationRole::WeaklyAssociatedOverlay,
        (false, false) => WindowRelationRole::UnrelatedSibling,
    }
}

/// 只有强归属已验证瞬态允许继承父窗输入，模态、弱浮层和无关兄弟窗口一律拒绝。
pub const fn relation_allows_parent_input(role: WindowRelationRole) -> bool {
    matches!(role, WindowRelationRole::VerifiedTransient)
}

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
    /// 前台窗口的 Owner 是否被当前前台模态禁用。
    pub owner_disabled: bool,
    /// 前台窗口类别名，用于识别 `#32768` 菜单与排除 `#32770` 模态。
    pub class_name: &'a str,
    /// 是否具有 `WS_POPUP` 样式。
    pub popup_style: bool,
    /// 是否具有 `WS_EX_TOOLWINDOW` 或 `WS_EX_NOACTIVATE` 扩展样式。
    pub tool_or_no_activate: bool,
}

/// 判断目标窗口是否拥有有效前台：自身命中，或同进程、可见未最小化的强归属瞬态浮层命中。
/// 自绘模态、无 Owner 弱浮层、跨进程浮层和无关兄弟窗口都不能冒充目标前台。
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
    if target_pid == 0
        || foreground.pid != target_pid
        || foreground.owner != Some(target_handle)
        || !foreground.visible
        || foreground.minimized
    {
        return false;
    }
    relation_allows_parent_input(classify_window_relation(WindowRelationFacts {
        class_name: foreground.class_name,
        has_owner: foreground.owner.is_some(),
        owner_disabled: foreground.owner_disabled,
        popup_style: foreground.popup_style,
        tool_or_no_activate: foreground.tool_or_no_activate,
        visual_overlay_hint: false,
    }))
}
