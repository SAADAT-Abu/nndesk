//! 非推流阶段使用固定画布遮罩，安全暂停不展示旧画面或提供越权恢复。
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, FontWeight, Role, div, prelude::*};

use super::{
    AppWindowPauseReason as Pause, StandaloneAppWindowStatus as Status, StandaloneAppWindowView,
    menu::Action,
};
use crate::ThemeTokens;

#[cfg(test)]
#[path = "../../tests/suites/app_window_overlays.rs"]
mod tests;

/// 只提供用户可以主动执行的恢复路径，冲突不抢占，远端关闭不自动启动。
pub(super) fn actions(status: &Status) -> Vec<(Action, String)> {
    let (action, label) = match status {
        Status::Connecting { .. }
        | Status::Reconnecting { .. }
        | Status::Launching {
            can_cancel: true, ..
        } => (Action::Cancel, "取消"),
        Status::SelectCandidate { candidates, .. } => {
            let mut rows: Vec<_> = candidates
                .iter()
                .map(|candidate| {
                    let title = if candidate.title.trim().is_empty() {
                        format!("窗口 {}", candidate.window_id)
                    } else {
                        format!("{} · 窗口 {}", candidate.title, candidate.window_id)
                    };
                    (Action::Select(candidate.window_id), title)
                })
                .collect();
            rows.push((Action::Cancel, "取消".into()));
            return rows;
        }
        Status::Paused {
            reason: Pause::Minimized,
            can_restore: true,
        } => (Action::Restore, "恢复窗口"),
        Status::Paused {
            reason: Pause::Occluded | Pause::FocusLost,
            ..
        } => (Action::Focus, "继续控制"),
        Status::Paused {
            reason: Pause::BudgetSuspended,
            ..
        } => (Action::Focus, "激活画面"),
        Status::Paused {
            reason: Pause::CaptureError,
            ..
        }
        | Status::Failed { .. } => (Action::Reconnect, "重新连接"),
        Status::RemoteClosed { .. } => (Action::Relaunch, "重新打开"),
        Status::LaunchFailed { .. } => (Action::Relaunch, "重试"),
        Status::Conflict { .. } | Status::UpgradeRequired { .. } | Status::SessionEnded { .. } => {
            (Action::Close, "关闭此窗口")
        }
        _ => return Vec::new(),
    };
    vec![(action, label.into())]
}

/// 区分系统安全边界、资源暂停和可恢复遮挡，不暗示客户端可以解除远端锁定。
fn message(status: &Status) -> (&'static str, String) {
    match status {
        Status::Connecting { stage } => ("正在连接", stage.clone()),
        Status::Launching { app_name, .. } => ("正在打开应用", app_name.clone()),
        Status::SelectCandidate { app_name, .. } => ("选择要控制的窗口", app_name.clone()),
        Status::Paused { reason, .. } => (
            "画面已暂停",
            match reason {
                Pause::Minimized => "远端窗口已最小化",
                Pause::Occluded => "远端窗口被遮挡",
                Pause::FocusLost => "远端窗口已失去焦点",
                Pause::BudgetSuspended => "画面因资源限制暂停",
                Pause::UacOrSecureDesktop => "远端处于安全桌面，请在远端完成确认。",
                Pause::Locked => "远端设备已锁定，请在远端解锁。",
                Pause::CaptureError => "无法获取远端窗口画面",
            }
            .into(),
        ),
        Status::Reconnecting {
            attempt,
            max_attempts,
        } => (
            "正在重新连接",
            format!("第 {attempt} 次，共 {max_attempts} 次"),
        ),
        Status::RemoteClosed { app_name } => ("应用已关闭", app_name.clone()),
        Status::Conflict { message } => ("已有会话正在使用，未抢占连接", message.clone()),
        Status::UpgradeRequired { message } => ("请先升级远端客户端", message.clone()),
        Status::SessionEnded { message } => ("会话已结束", message.clone()),
        Status::LaunchFailed { message } => ("应用打开失败", message.clone()),
        Status::Failed { message } => ("无法连接应用", message.clone()),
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
        ("正在等待画面", String::new())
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
