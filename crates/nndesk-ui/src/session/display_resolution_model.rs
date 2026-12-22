//! 控制中心显示屏分辨率模式互斥状态机、独占虚拟屏模式推导、失败/超时回滚与极简候选分辨率列表构建纯函数。
//!
//! 设计原因与架构约束：
//! - 将显示分辨率的基线锁定、4 种模式勾选互斥、独占虚拟屏新 `display_id` 模式推导、Ack 拒绝/8s 超时回滚
//!   及物理/虚拟屏模式过滤全部沉淀为无 GPUI 依赖的纯函数与状态结构，供 `tests/` 外置确定性回归测试；
//! - 物理屏（`is_virtual_display == false`）严格只保留被控端真实上报的 EDID 模式，杜绝混入必败的假 4K/带鱼屏预设；
//! - 虚拟屏/独占虚拟屏（`is_virtual_display == true`）融合真实上报与标准 16:9 / 16:10 / 21:9 预设，统一按宽度降序排列。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use gpui_kit::Context;
use nndesk_application::{DisplayDescriptor, DisplayModeDescriptor};

use crate::session::{
    RemoteSessionView, capabilities::SYSTEM_CONTROL_ACK_TIMEOUT, topbar::resolve_display_labels,
    topbar_tabs::is_exclusive_in_topology,
};

/// 「其他分辨率 ›」三级飞出面板紧凑宽度（适配纯净 `{W} × {H}` + 右侧勾选符 `✓`）。
pub const OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX: f32 = 196.0;

/// 控制中心分辨率档位选择状态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResolutionPreset {
    #[default]
    Auto,
    Native,
    P1080,
    P1440,
    P2160,
}

/// 仅面向独占虚拟屏 / 扩展虚拟屏合并补充的标准 16:9、16:10 与 21:9 常用分辨率预设（默认 60Hz）。
pub const VIRTUAL_DISPLAY_PRESET_MODES: [(u32, u32, u16); 13] = [
    (3840, 2160, 60),
    (3440, 1440, 60),
    (2560, 1600, 60),
    (2560, 1440, 60),
    (2560, 1080, 60),
    (1920, 1200, 60),
    (1920, 1080, 60),
    (1680, 1050, 60),
    (1600, 900, 60),
    (1440, 900, 60),
    (1366, 768, 60),
    (1280, 800, 60),
    (1280, 720, 60),
];

/// 控制中心「显示屏 → 分辨率」的四态严格互斥选择模型。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DisplayResolutionMode {
    /// 保持或恢复被控端该物理屏最初的原始基线分辨率。
    #[default]
    FollowRemote,
    /// 跟随主控端当前会话窗所在物理显示屏的分辨率。
    FollowLocal,
    /// 随远控会话窗口画布尺寸动态防抖同步远端分辨率。
    AdaptiveWindow,
    /// 用户在「其他分辨率 ›」三级飞出面板中显式选定的分辨率 `(width, height)`。
    Custom { width: u32, height: u32 },
}

/// 控制中心「分辨率」二级菜单 4 项入口的勾选互斥投影快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolutionMenuSelectionState {
    pub follow_local_checked: bool,
    pub follow_remote_checked: bool,
    pub adaptive_window_checked: bool,
    pub custom_selected: Option<(u32, u32)>,
}

/// 挂起中的分辨率/独占虚拟屏模式切换回滚快照，用于在被控端回执 `accepted: false` 或 8 秒超时后精确还原真实勾选态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingResolutionTransition {
    pub origin_display_id: u16,
    pub target_mode: DisplayResolutionMode,
    pub previous_adaptive: bool,
    pub previous_last_adaptive_target: Option<(u32, u32)>,
    pub previous_explicit_mode: Option<DisplayResolutionMode>,
    pub sent_at: Instant,
}

/// 登记一次待被控端 Ack 确认的分辨率模式切换，若已有未决挂起项则保留最初已确认的 `previous_*` 回滚锚点。
///
/// 设计原因：严格遵守 `design.md` §1.4 状态真实性铁律，当 `SetDisplayMode` 或 `RequestVirtualDisplay`
/// 被拒绝或 8 秒超时未响应时，依靠此快照精确撤回乐观写入的模式，绝不残留假成功勾选。
pub fn begin_resolution_transition(
    explicit_modes: &mut HashMap<u16, DisplayResolutionMode>,
    adaptive_window_resolution: &mut bool,
    last_adaptive_target: &mut Option<(u32, u32)>,
    pending: &mut Option<PendingResolutionTransition>,
    display_id: u16,
    target_mode: DisplayResolutionMode,
    now: Instant,
) {
    let (previous_adaptive, previous_last_adaptive_target, previous_explicit_mode) = match *pending
    {
        Some(existing) if existing.origin_display_id == display_id => (
            existing.previous_adaptive,
            existing.previous_last_adaptive_target,
            existing.previous_explicit_mode,
        ),
        Some(existing) => {
            // 跨屏发起新切换前先还原上一块屏的未确认乐观项
            restore_single_explicit_mode(
                explicit_modes,
                existing.origin_display_id,
                existing.previous_explicit_mode,
            );
            (
                existing.previous_adaptive,
                existing.previous_last_adaptive_target,
                explicit_modes.get(&display_id).copied(),
            )
        }
        None => (
            *adaptive_window_resolution,
            *last_adaptive_target,
            explicit_modes.get(&display_id).copied(),
        ),
    };

    *adaptive_window_resolution = target_mode == DisplayResolutionMode::AdaptiveWindow;
    if target_mode != DisplayResolutionMode::AdaptiveWindow {
        *last_adaptive_target = None;
    }
    explicit_modes.insert(display_id, target_mode);
    *pending = Some(PendingResolutionTransition {
        origin_display_id: display_id,
        target_mode,
        previous_adaptive,
        previous_last_adaptive_target,
        previous_explicit_mode,
        sent_at: now,
    });
}

/// 在收到 `DisplayMode` 或 `VirtualDisplay` 成功回执时提交挂起模式，并同步绑定到最新 `active_display_id`（覆盖自动挂载独占虚拟屏导致 `display_id` 迁移的场景）。
pub fn commit_resolution_transition(
    explicit_modes: &mut HashMap<u16, DisplayResolutionMode>,
    pending: &mut Option<PendingResolutionTransition>,
    current_active_display_id: u16,
) {
    if let Some(done) = pending.take() {
        if current_active_display_id != done.origin_display_id {
            restore_single_explicit_mode(
                explicit_modes,
                done.origin_display_id,
                done.previous_explicit_mode,
            );
        }
        explicit_modes.insert(current_active_display_id, done.target_mode);
    }
}

/// 在收到拒绝回执（`accepted: false`）时立即回滚挂起的分辨率模式快照，彻底消除残留假勾选。
pub fn rollback_resolution_transition(
    explicit_modes: &mut HashMap<u16, DisplayResolutionMode>,
    adaptive_window_resolution: &mut bool,
    last_adaptive_target: &mut Option<(u32, u32)>,
    pending: &mut Option<PendingResolutionTransition>,
) -> bool {
    let Some(aborted) = pending.take() else {
        return false;
    };
    *adaptive_window_resolution = aborted.previous_adaptive;
    *last_adaptive_target = aborted.previous_last_adaptive_target;
    restore_single_explicit_mode(
        explicit_modes,
        aborted.origin_display_id,
        aborted.previous_explicit_mode,
    );
    true
}

/// 当挂起的分辨率切换已超过 `timeout`（8 秒）仍未收到回执时执行超时回滚。
pub fn rollback_resolution_transition_if_expired(
    explicit_modes: &mut HashMap<u16, DisplayResolutionMode>,
    adaptive_window_resolution: &mut bool,
    last_adaptive_target: &mut Option<(u32, u32)>,
    pending: &mut Option<PendingResolutionTransition>,
    now: Instant,
    timeout: Duration,
) -> bool {
    if pending.is_some_and(|p| now.saturating_duration_since(p.sent_at) >= timeout) {
        rollback_resolution_transition(
            explicit_modes,
            adaptive_window_resolution,
            last_adaptive_target,
            pending,
        )
    } else {
        false
    }
}

/// 将单个 `display_id` 在显式模式表中的记录还原至切换前快照。
fn restore_single_explicit_mode(
    explicit_modes: &mut HashMap<u16, DisplayResolutionMode>,
    display_id: u16,
    previous: Option<DisplayResolutionMode>,
) {
    match previous {
        Some(mode) => {
            explicit_modes.insert(display_id, mode);
        }
        None => {
            explicit_modes.remove(&display_id);
        }
    }
}

/// 综合显式选择记录、窗口自适应标志、当前屏幕虚拟属性与原始基线推导当前生效的分辨率模式。
///
/// 设计原因与约束：
/// - 虚拟屏 / 独占虚拟屏（`is_virtual_display == true`）即使因新挂载尚未写入 `explicit_mode`（如点击「切换至独占虚拟屏」
///   或「匹配本地屏幕」超物理上限自动回退独占虚拟屏产生新 `display_id`），也**绝不默认勾选物理基线 `FollowRemote`**，
///   而是按当前宽高是否匹配 `local_res` 精确推导为 `FollowLocal` 或 `Custom { width, height }`；
/// - 物理屏无显式记录时，仅在当前宽高与 `baseline_res` 一致时默认 `FollowRemote`，偏离基线时如实推导为 `Custom`。
pub fn derive_effective_display_resolution_mode(
    explicit_mode: Option<DisplayResolutionMode>,
    adaptive_window_resolution: bool,
    is_virtual_display: bool,
    current_res: (u32, u32),
    baseline_res: (u32, u32),
    local_res: (u32, u32),
) -> DisplayResolutionMode {
    if adaptive_window_resolution {
        return DisplayResolutionMode::AdaptiveWindow;
    }
    if let Some(mode) = explicit_mode
        && !(is_virtual_display && mode == DisplayResolutionMode::FollowRemote)
    {
        return mode;
    }
    if is_virtual_display {
        if current_res == local_res && local_res.0 > 0 && local_res.1 > 0 {
            DisplayResolutionMode::FollowLocal
        } else {
            DisplayResolutionMode::Custom {
                width: current_res.0,
                height: current_res.1,
            }
        }
    } else if current_res.0 > 0
        && current_res.1 > 0
        && baseline_res.0 > 0
        && baseline_res.1 > 0
        && current_res != baseline_res
    {
        DisplayResolutionMode::Custom {
            width: current_res.0,
            height: current_res.1,
        }
    } else {
        DisplayResolutionMode::FollowRemote
    }
}

/// 将显式 `DisplayResolutionMode` 投影为二级菜单 4 项严格互斥的勾选状态。
pub const fn resolve_resolution_menu_selection(
    mode: DisplayResolutionMode,
) -> ResolutionMenuSelectionState {
    match mode {
        DisplayResolutionMode::FollowLocal => ResolutionMenuSelectionState {
            follow_local_checked: true,
            follow_remote_checked: false,
            adaptive_window_checked: false,
            custom_selected: None,
        },
        DisplayResolutionMode::FollowRemote => ResolutionMenuSelectionState {
            follow_local_checked: false,
            follow_remote_checked: true,
            adaptive_window_checked: false,
            custom_selected: None,
        },
        DisplayResolutionMode::AdaptiveWindow => ResolutionMenuSelectionState {
            follow_local_checked: false,
            follow_remote_checked: false,
            adaptive_window_checked: true,
            custom_selected: None,
        },
        DisplayResolutionMode::Custom { width, height } => ResolutionMenuSelectionState {
            follow_local_checked: false,
            follow_remote_checked: false,
            adaptive_window_checked: false,
            custom_selected: Some((width, height)),
        },
    }
}

/// 根据最新显示器快照同步或按需刷新各非虚拟物理屏的原始基线分辨率 `(width, height)`；
/// 观测到有效物理屏时同步清理已热拔除的陈旧物理 `display_id`，避免切换独占虚拟屏后回退到过时基线。
pub fn sync_baseline_display_resolutions(
    baselines: &mut HashMap<u16, (u32, u32)>,
    displays: &[DisplayDescriptor],
    force_refresh_physical: bool,
) -> bool {
    let mut saw_valid_physical = false;
    let mut active_physical_ids = Vec::new();
    for display in displays {
        if display.is_virtual || display.width == 0 || display.height == 0 {
            continue;
        }
        saw_valid_physical = true;
        active_physical_ids.push(display.id);
        if force_refresh_physical || !baselines.contains_key(&display.id) {
            baselines.insert(display.id, (display.width, display.height));
        }
    }
    if saw_valid_physical {
        baselines.retain(|id, _| active_physical_ids.contains(id));
    }
    saw_valid_physical
}

/// 解析「跟随被控端 (W × H)」菜单项应稳定展示的原始物理基线分辨率。
pub fn resolve_baseline_resolution(
    baselines: &HashMap<u16, (u32, u32)>,
    displays: &[DisplayDescriptor],
    active_display_id: u16,
    fallback_res: (u32, u32),
) -> (u32, u32) {
    if let Some(&res) = baselines.get(&active_display_id) {
        return res;
    }
    if let Some(primary_phys) = displays
        .iter()
        .find(|d| !d.is_virtual && d.is_primary)
        .and_then(|d| baselines.get(&d.id).copied())
    {
        return primary_phys;
    }
    if let Some((_id, &res)) = baselines.iter().min_by_key(|(id, _)| **id) {
        return res;
    }
    displays
        .iter()
        .find(|d| !d.is_virtual && d.width > 0 && d.height > 0)
        .map(|d| (d.width, d.height))
        .unwrap_or(fallback_res)
}

/// 将分辨率宽高统一格式化为极简无后缀噪音的 `"{width} × {height}"` 菜单文案。
pub fn format_clean_resolution_label(width: u32, height: u32) -> String {
    format!("{width} × {height}")
}

/// 控制中心「显示」分页底部的独占虚拟屏与扩展虚拟屏动作配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualDisplayFooterActions {
    /// 当前是否已处于独占虚拟屏模式（`true` 显示「退出独占虚拟屏」，`false` 始终显示「切换至独占虚拟屏」）。
    pub in_super_screen: bool,
    /// 非独占虚拟屏模式下是否同时挂载了扩展虚拟屏（`true` 时并列显示「关闭扩展虚拟屏」）。
    pub show_close_extend_virtual: bool,
}

/// 按与顶栏页签 1:1 统一的物理屏序号规则生成屏幕切换列表项 `(display_id, label)`。
///
/// 设计原因：直接复用 `resolve_display_labels` 单一真值，彻底根治物理屏前存在虚拟屏时
/// 顶栏页签与控制中心屏幕列表对同一块物理屏计算出的序号错位问题。
pub fn build_display_switcher_labels(displays: &[DisplayDescriptor]) -> Vec<(u16, String)> {
    resolve_display_labels(displays)
        .into_iter()
        .zip(displays.iter())
        .map(|(resolved, disp)| {
            (
                resolved.display_id,
                format!("{} ({} × {})", resolved.title, disp.width, disp.height),
            )
        })
        .collect()
}

/// 底部操作与页签按同一屏幕总数判断独占模式，避免无头多屏丢失关闭扩展屏入口。
///
/// 设计原因：当物理屏在线且挂载了扩展 `虚拟屏 1`（`in_super_screen == false` 但存在虚拟屏）时，
/// 底部必须保留「切换至独占虚拟屏」入口并额外提供「关闭扩展虚拟屏」，杜绝误显示为「退出独占虚拟屏」。
pub fn resolve_virtual_display_footer_actions(
    displays: &[DisplayDescriptor],
) -> VirtualDisplayFooterActions {
    let has_super_screen = displays
        .iter()
        .any(|display| is_exclusive_in_topology(display, displays));
    let has_virtual = displays.iter().any(|d| d.is_virtual);
    VirtualDisplayFooterActions {
        in_super_screen: has_super_screen,
        show_close_extend_virtual: !has_super_screen && has_virtual,
    }
}

/// 构建「其他分辨率 ›」三级飞出面板的纯净候选分辨率列表（无数量截断、严格按宽度优先降序排列）。
pub fn build_clean_resolution_candidates(
    reported: &[DisplayModeDescriptor],
    is_virtual_display: bool,
    fallback_resolutions: &[(u32, u32, u16)],
) -> Vec<DisplayModeDescriptor> {
    let mut candidates: Vec<DisplayModeDescriptor> = reported
        .iter()
        .copied()
        .filter(|m| m.width > 0 && m.height > 0)
        .collect();

    if is_virtual_display {
        for (width, height, refresh_hz) in VIRTUAL_DISPLAY_PRESET_MODES {
            candidates.push(DisplayModeDescriptor {
                width,
                height,
                refresh_hz,
            });
        }
        for &(width, height, refresh_hz) in fallback_resolutions {
            if width > 0 && height > 0 {
                candidates.push(DisplayModeDescriptor {
                    width,
                    height,
                    refresh_hz,
                });
            }
        }
    } else if candidates.is_empty() {
        for &(width, height, refresh_hz) in fallback_resolutions {
            if width > 0 && height > 0 {
                candidates.push(DisplayModeDescriptor {
                    width,
                    height,
                    refresh_hz,
                });
            }
        }
    }

    candidates.sort_by(|a, b| {
        b.width
            .cmp(&a.width)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    candidates.dedup_by(|a, b| a.width == b.width && a.height == b.height);
    candidates
}

impl RemoteSessionView {
    /// 记录分辨率或独占虚拟屏模式切换前快照，并挂载 8 秒超时自动回滚守卫，杜绝切换失败或超时后残留假勾选。
    pub(crate) fn record_pending_resolution_mode(
        &mut self,
        display_id: u16,
        target_mode: DisplayResolutionMode,
        cx: &mut Context<Self>,
    ) {
        begin_resolution_transition(
            &mut self.display_resolution_modes,
            &mut self.adaptive_window_resolution,
            &mut self.last_adaptive_target,
            &mut self.pending_resolution_transition,
            display_id,
            target_mode,
            Instant::now(),
        );
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SYSTEM_CONTROL_ACK_TIMEOUT + Duration::from_millis(60))
                .await;
            let _ = this.update(cx, |view, cx| {
                if rollback_resolution_transition_if_expired(
                    &mut view.display_resolution_modes,
                    &mut view.adaptive_window_resolution,
                    &mut view.last_adaptive_target,
                    &mut view.pending_resolution_transition,
                    Instant::now(),
                    SYSTEM_CONTROL_ACK_TIMEOUT,
                ) {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
