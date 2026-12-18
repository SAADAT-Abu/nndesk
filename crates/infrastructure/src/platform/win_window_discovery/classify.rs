//! 窗口快照归类与单个应用会话内的稳定编号。
//! @author kongweiguang

use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowKind as Kind, DiscoveredWindowRect as Rect,
    NativeWindowHandle, WindowInstanceToken, WindowRelationFacts, WindowRelationRole,
    classify_window_relation,
};
use std::collections::HashMap;

#[derive(Clone, Copy, Default, Debug)]
pub struct WindowHints {
    pub owner: Option<NativeWindowHandle>,
    pub owner_disabled: bool,
    pub popup_style: bool,
    pub tool_or_no_activate: bool,
}

/// 系统辅助窗即使与业务窗口同进程也没有独立分享语义。
pub fn eligible(class: &str, visible: bool, cloaked: bool, rect: Rect) -> bool {
    visible
        && !cloaked
        && rect.width > 0
        && rect.height > 0
        && !class.is_empty()
        && ![
            "SysShadow",
            "SysDragImage",
            "IME",
            "MSCTFIME UI",
            "tooltips_class32",
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "DV2ControlHost",
            "CiceroUIWndFrame",
            "ApplicationManager_DesktopShellWindow",
        ]
        .iter()
        .any(|noise| class.eq_ignore_ascii_case(noise))
}

/// 强关系判定不接收视觉提示，供输入与测试直接复用。
pub fn relation_role(class_name: &str, hints: WindowHints) -> WindowRelationRole {
    relation_role_with_visual_hint(class_name, hints, false)
}

/// 发现层可附带空白小窗视觉提示，但它永远不能升级为前台或输入强归属。
pub fn relation_role_with_visual_hint(
    class_name: &str,
    hints: WindowHints,
    visual_overlay_hint: bool,
) -> WindowRelationRole {
    classify_window_relation(WindowRelationFacts {
        class_name,
        has_owner: hints.owner.is_some(),
        owner_disabled: hints.owner_disabled,
        popup_style: hints.popup_style,
        tool_or_no_activate: hints.tool_or_no_activate,
        visual_overlay_hint,
    })
}

/// 将共享关系映射为发现层事实；弱浮层只保留视觉关联语义。
pub fn classify(window: &Window, hints: WindowHints) -> Kind {
    let visual_overlay_hint = window.title.trim().is_empty()
        && window.rect.width <= 640
        && window.rect.height <= 480
        && (hints.popup_style || hints.owner.is_some() || hints.tool_or_no_activate);
    match relation_role_with_visual_hint(&window.token.class_name, hints, visual_overlay_hint) {
        WindowRelationRole::IndependentModal => Kind::ModalDialog,
        WindowRelationRole::VerifiedTransient => Kind::TransientPopup,
        WindowRelationRole::WeaklyAssociatedOverlay => Kind::WeaklyAssociatedOverlay,
        WindowRelationRole::UnrelatedSibling => Kind::Secondary,
    }
}

/// 在宽整数域求交集，负坐标副屏和极端坐标都不能翻转面积排序。
fn overlap(left: Rect, right: Rect) -> i64 {
    let span = |first: i32, size: i32, second: i32, length: i32| {
        let end = (i64::from(first) + i64::from(size)).min(i64::from(second) + i64::from(length));
        (end - i64::from(first.max(second))).max(0)
    };
    span(left.x, left.width, right.x, right.width)
        * span(left.y, left.height, right.y, right.height)
}

/// 显式所有者不可被几何猜测覆盖；无主弹窗只在同一进程实例内按最大相交面积认领。
fn anchor(child: &Window, hints: WindowHints, windows: &[(Window, WindowHints)]) -> Option<u64> {
    let candidates = windows.iter().map(|(window, _)| window).filter(|parent| {
        parent.window_id != child.window_id
            && !matches!(
                parent.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            )
            && parent.app_id == child.app_id
            && (!matches!(
                child.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            ) || (parent.token.pid == child.token.pid
                && parent.token.process_create_time_100ns == child.token.process_create_time_100ns))
    });
    if let Some(owner) = hints.owner {
        return candidates
            .into_iter()
            .find(|parent| parent.token.handle == owner)
            .map(|parent| parent.window_id);
    }
    if child.kind != Kind::WeaklyAssociatedOverlay {
        return None;
    }
    candidates
        .filter(|parent| !parent.minimized)
        .map(|parent| {
            (
                overlap(child.rect, parent.rect),
                std::cmp::Reverse(parent.z_order),
                parent.window_id,
            )
        })
        .filter(|(area, _, _)| *area > 0)
        .max()
        .map(|(_, _, id)| id)
}

/// 单次快照遗漏可能来自暂时隐藏、DWM 查询失败或重渲染，超过宽限窗口才视为新实例。
pub const WINDOW_ID_MISS_GRACE_SCANS: u32 = 8;

#[derive(Default)]
pub struct WindowIndex {
    next: u64,
    ids: HashMap<WindowInstanceToken, u64>,
    misses: HashMap<WindowInstanceToken, u32>,
    main: Option<u64>,
}

impl WindowIndex {
    /// 延续宽限期内重现的完整实例，重复遗漏超过上限后才重新分配编号，避免瞬间遗漏扰动父子索引。
    pub fn reconcile(&mut self, windows: Vec<(Window, WindowHints)>, root_pid: u32) -> Vec<Window> {
        self.reconcile_with_grace(windows, root_pid, WINDOW_ID_MISS_GRACE_SCANS)
    }

    /// 可注入宽限次数的对账入口，供确定性回归验证暂隐保留与最终换代。
    pub fn reconcile_with_grace(
        &mut self,
        mut windows: Vec<(Window, WindowHints)>,
        root_pid: u32,
        grace_scans: u32,
    ) -> Vec<Window> {
        let mut previous = std::mem::take(&mut self.ids);
        let mut previous_misses = std::mem::take(&mut self.misses);
        for (window, hints) in &mut windows {
            window.kind = classify(window, *hints);
            window.window_id = previous.remove(&window.token).unwrap_or_else(|| {
                self.next += 1;
                self.next
            });
            previous_misses.remove(&window.token);
            self.ids.insert(window.token.clone(), window.window_id);
        }
        for (token, id) in previous {
            let misses = previous_misses
                .remove(&token)
                .unwrap_or(0)
                .saturating_add(1);
            if misses <= grace_scans {
                self.ids.insert(token.clone(), id);
                self.misses.insert(token, misses);
            }
        }
        self.main = windows
            .iter()
            .map(|(window, _)| window)
            .filter(|window| window.kind == Kind::Secondary)
            .max_by_key(|window| {
                (
                    Some(window.window_id) == self.main,
                    window.token.pid == root_pid,
                    overlap(window.rect, window.rect),
                    std::cmp::Reverse(window.window_id),
                )
            })
            .map(|window| window.window_id);
        for index in 0..windows.len() {
            let (window, hints) = &windows[index];
            let parent = anchor(window, *hints, &windows);
            windows[index].0.parent_window_id = parent;
        }
        windows
            .into_iter()
            .map(|(mut window, _)| {
                if Some(window.window_id) == self.main {
                    window.kind = Kind::Main;
                }
                window
            })
            .collect()
    }
}
