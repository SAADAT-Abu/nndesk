//! 非推流阶段使用固定画布遮罩，安全暂停不展示旧画面或提供越权恢复。
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, FontWeight, Role, TestSupportExt, div, prelude::*};

use super::{
    AppWindowInputBlock, AppWindowPauseReason as Pause, StandaloneAppWindowStatus as Status,
    StandaloneAppWindowView, menu::Action,
};
use crate::{ThemeTokens, contrasting_foreground};

#[cfg(test)]
#[path = "../../tests/suites/app_window_overlays.rs"]
mod tests;

/// 软阻塞紧凑胶囊对应的键盘与鼠标恢复动作，与胶囊按钮共用同一文案定义。
pub(super) fn soft_actions(block: AppWindowInputBlock) -> Vec<(Action, String)> {
    let (_, label) = soft_recovery_copy(block);
    vec![(Action::Focus, label.into())]
}

/// 软恢复胶囊文案与按钮标签，保持与 `design.md` §2.3 一致；所有恢复入口只读取此单一真值。
pub(super) fn soft_recovery_copy(block: AppWindowInputBlock) -> (&'static str, &'static str) {
    match block {
        AppWindowInputBlock::FocusLost => ("Remote window is not active", "Continue control"),
        AppWindowInputBlock::Occluded => ("Remote window is covered", "Continue control"),
        AppWindowInputBlock::ObstructionPersistent => {
            ("Move the covering window away on the remote side", "Retry")
        }
    }
}

/// 软恢复胶囊的双主题配色，由单一入口集中派生以在浅/深主题都能核验 WCAG 对比度。
#[derive(Clone, Copy, Debug)]
pub(super) struct SoftRecoveryStyle {
    pub surface: gpui_kit::Hsla,
    pub border: gpui_kit::Hsla,
    pub copy: gpui_kit::Hsla,
    pub button_bg: gpui_kit::Hsla,
    pub button_hover: gpui_kit::Hsla,
    pub button_fg: gpui_kit::Hsla,
    pub focus_ring: gpui_kit::Hsla,
}

/// 从当前语义令牌解析软恢复胶囊样式：按钮前景自动选择对比度更高的深浅文字。
pub(super) fn soft_recovery_style(theme: ThemeTokens) -> SoftRecoveryStyle {
    let surface = theme.popup_surface;
    let button_bg = theme.accent;
    SoftRecoveryStyle {
        surface,
        border: theme.border_strong,
        copy: theme.muted,
        button_bg,
        button_hover: theme.accent_hover,
        button_fg: contrasting_foreground(
            surface,
            button_bg,
            theme.dark_foreground,
            theme.primary_foreground,
        ),
        focus_ring: contrasting_foreground(
            surface,
            surface,
            theme.dark_foreground,
            theme.primary_foreground,
        ),
    }
}

/// 选中时同时提供外环和按钮内边框，未选中时双层均透明且保留相同布局。
pub(super) fn soft_action_focus_colors(
    style: SoftRecoveryStyle,
    selected: bool,
) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    if selected {
        (style.focus_ring, style.button_fg)
    } else {
        (style.surface.opacity(0.0), style.button_bg)
    }
}

/// 胶囊文案与可执行按钮标签；激活中只显示短提示，其余沿用软阻塞文案。
pub(super) fn soft_pill_copy(
    state: Option<AppWindowInputBlock>,
) -> (&'static str, Option<&'static str>) {
    match state {
        None => ("Activating…", None),
        Some(block) => {
            let (message, label) = soft_recovery_copy(block);
            (message, Some(label))
        }
    }
}

/// 软恢复胶囊按钮外圈焦点环内边距：基于 `theme.metrics.gap_sm` 按比例派生，消除孤立裸像素。
pub(super) fn soft_action_focus_ring_padding(theme: ThemeTokens) -> gpui_kit::Pixels {
    theme.metrics.gap_sm / 3.0
}

/// 底部居中紧凑恢复胶囊：保持实时画面完整可见，仅胶囊本身命中点击。
pub(super) fn render_soft_pill(
    view: &StandaloneAppWindowView,
    theme: ThemeTokens,
    cx: &mut Context<StandaloneAppWindowView>,
) -> AnyElement {
    let Some(state) = view.soft_recovery_state() else {
        return div().into_any_element();
    };
    let metrics = theme.metrics;
    let style = soft_recovery_style(theme);
    let (message, action_label) = soft_pill_copy(state);
    let mut pill = div()
        .id("app-soft-recovery")
        .occlude()
        .flex()
        .items_center()
        .gap(metrics.gap_sm)
        .max_w(metrics.cc_menu_width * 2.0)
        .px(metrics.panel_padding)
        .py(metrics.gap_sm)
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(style.border)
        .bg(style.surface)
        .shadow_lg()
        .text_size(theme.text_sm)
        .text_color(style.copy)
        .child(div().min_w_0().truncate().child(message));
    if let Some(label) = action_label {
        let selected = !view.interaction.menu_open && view.selection == 0;
        let (focus_ring, focus_border) = soft_action_focus_colors(style, selected);
        pill = pill.child(
            div()
                .p(soft_action_focus_ring_padding(theme))
                .rounded(theme.radius_ctrl)
                .bg(focus_ring)
                .child(
                    div()
                        .id("app-soft-recovery-action")
                        .test_support()
                        .role(Role::Button)
                        // P1-06 根因修复：移除 .tab_index(0)，避免胶囊按钮成为独立 GPUI 焦点目标。
                        // 旧实现鼠标按下瞬间 GPUI 焦点从根视图切到按钮，触发根视图 on_blur →
                        // set_focused(false) + reset_input() → 胶囊依赖 self.focused 直接消失导致点击失效。
                        // 键盘操作已由根视图 key_down 中的 selection模型统一处理（Tab/Enter/Space/Esc），
                        // 按钮无需独立 tab stop，视觉焦点环与真实焦点不再分裂。
                        .aria_label(label)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .rounded(theme.radius_ctrl)
                        .border_2()
                        .border_color(focus_border)
                        .px(metrics.gap)
                        .py(metrics.gap_sm)
                        .bg(style.button_bg)
                        .text_color(style.button_fg)
                        .hover(move |hovered| hovered.bg(style.button_hover))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.selection = 0;
                            view.activate(Action::Focus, window, cx);
                            cx.stop_propagation();
                        }))
                        .child(label),
                ),
        );
    }
    div()
        .id("app-soft-recovery-anchor")
        .absolute()
        .bottom(metrics.gap)
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(pill)
        .into_any_element()
}

/// 只提供用户可以主动执行的恢复路径，冲突不抢占，远端关闭不自动启动。
pub(super) fn actions(status: &Status) -> Vec<(Action, String)> {
    let (action, label) = match status {
        Status::Connecting { .. }
        | Status::Reconnecting { .. }
        | Status::Launching {
            can_cancel: true, ..
        } => (Action::Cancel, "Cancel"),
        Status::SelectCandidate { candidates, .. } => {
            let mut rows: Vec<_> = candidates
                .iter()
                .map(|candidate| {
                    let title = if candidate.title.trim().is_empty() {
                        format!("Window {}", candidate.window_id)
                    } else {
                        format!("{} · Window {}", candidate.title, candidate.window_id)
                    };
                    (Action::Select(candidate.window_id), title)
                })
                .collect();
            rows.push((Action::Cancel, "Cancel".into()));
            return rows;
        }
        Status::Paused {
            reason: Pause::Minimized,
            can_restore: true,
        } => (Action::Restore, "Restore window"),
        Status::Paused {
            reason: Pause::Occluded | Pause::FocusLost,
            ..
        } => (Action::Focus, "Continue control"),
        Status::Paused {
            reason: Pause::BudgetSuspended,
            ..
        } => (Action::Focus, "Activate view"),
        Status::Paused {
            reason: Pause::CaptureError,
            ..
        }
        | Status::Failed { .. } => (Action::Reconnect, "Reconnect"),
        Status::RemoteClosed { .. } => (Action::Relaunch, "Reopen"),
        Status::LaunchFailed { .. } => (Action::Relaunch, "Retry"),
        Status::Conflict { .. } | Status::UpgradeRequired { .. } | Status::SessionEnded { .. } => {
            (Action::Close, "Close this window")
        }
        _ => return Vec::new(),
    };
    vec![(action, label.into())]
}

/// 区分系统安全边界、资源暂停和可恢复遮挡，不暗示客户端可以解除远端锁定。
fn message(status: &Status) -> (&'static str, String) {
    match status {
        Status::Connecting { stage } => ("Connecting", stage.clone()),
        Status::Launching { app_name, .. } => ("Opening app", app_name.clone()),
        Status::SelectCandidate { app_name, .. } => {
            ("Choose a window to control", app_name.clone())
        }
        Status::Paused { reason, .. } => (
            "View paused",
            match reason {
                Pause::Minimized => "Remote window is minimized",
                Pause::Occluded => "Remote window is covered",
                Pause::FocusLost => "Remote window lost focus",
                Pause::BudgetSuspended => "View paused due to resource limits",
                Pause::UacOrSecureDesktop => {
                    "The remote is on the secure desktop. Please confirm on the remote side."
                }
                Pause::Locked => {
                    "The remote device is locked. Please unlock it on the remote side."
                }
                Pause::CaptureError => "Unable to get the remote window view",
            }
            .into(),
        ),
        Status::Reconnecting {
            attempt,
            max_attempts,
        } => (
            "Reconnecting",
            format!("Attempt {attempt} of {max_attempts}"),
        ),
        Status::RemoteClosed { app_name } => ("App closed", app_name.clone()),
        Status::Conflict { message } => (
            "A session is already in use; the connection was not taken over",
            message.clone(),
        ),
        Status::UpgradeRequired { message } => {
            ("Please upgrade the remote client first", message.clone())
        }
        Status::SessionEnded { message } => ("Session ended", message.clone()),
        Status::LaunchFailed { message } => ("Failed to open the app", message.clone()),
        Status::Failed { message } => ("Unable to connect to the app", message.clone()),
        Status::Streaming => ("", String::new()),
    }
}

/// 标题保持固定，候选列表独立滚动，键盘选中项与点击操作一致。
pub(super) fn render(
    view: &StandaloneAppWindowView,
    theme: ThemeTokens,
    cx: &mut Context<StandaloneAppWindowView>,
) -> AnyElement {
    let waiting = view.waiting_for_frame();
    let (title, detail) = if waiting {
        ("Waiting for video", String::new())
    } else {
        message(&view.interaction.snapshot.status)
    };
    let metrics = theme.metrics;
    let mut list = div()
        .id("app-recovery")
        .flex()
        .flex_col()
        .min_h_0()
        .max_w_full()
        .overflow_y_scroll()
        .track_scroll(&view.scroll)
        .gap(metrics.gap_sm);
    let rows = if waiting {
        view.actions()
    } else {
        actions(&view.interaction.snapshot.status)
    };
    for (index, (action, label)) in rows.into_iter().enumerate() {
        let selected = index == view.selection;
        let bridge = view.interaction.bridge.clone();
        list = list.child(
            div()
                .id(("app-choice", index))
                .role(Role::Button)
                .aria_label(label.clone())
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .rounded(theme.radius_ctrl)
                .min_h(metrics.control_height)
                .py(metrics.gap_sm)
                .px(metrics.panel_padding)
                .when(matches!(action, Action::Select(_)), |row| {
                    row.w(metrics.hero_preview_height * 2.0)
                        .max_w_full()
                        .justify_start()
                })
                .bg(if selected {
                    theme.selected
                } else {
                    theme.surface_subtle
                })
                .text_color(if selected {
                    theme.accent
                } else {
                    theme.foreground
                })
                .hover(move |style| style.bg(theme.hover))
                .on_click(cx.listener(move |view, _, window, cx| {
                    if let Action::Select(window_id) = action {
                        view.interaction.select_candidate_from(&bridge, window_id);
                    } else {
                        view.activate(action, window, cx);
                    }
                }))
                .child(div().child(label)),
        );
    }
    div()
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.background)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .p(metrics.panel_padding)
        .gap(metrics.gap)
        .child(
            div()
                .text_size(theme.text_heading)
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .when(!detail.is_empty(), |body| {
            body.child(
                div()
                    .text_color(theme.muted)
                    .text_size(theme.text_sm)
                    .child(detail),
            )
        })
        .child(list)
        .into_any_element()
}
