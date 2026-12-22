//! 鼠标与键盘共用操作集合，遮罩期间不允许触及下层画布。
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, MouseButton, ScrollHandle, Window, anchored, assets::IconName,
    deferred, div, point, prelude::*, px,
};

use super::{AppWindowQualityPreset as Quality, StandaloneAppWindowView, overlays};
use crate::{
    ThemeTokens, current_local_os, session_topbar_budget,
    theme::{
        ui_popup::{
            PopupSwitchRowSpec, menu_item_row, popup_surface, popup_switch_row,
            submenu_group_title, submenu_option_row,
        },
        ui_surface::visible_window_control_count,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Quality(Quality),
    Clipboard,
    Bounds,
    Reconnect,
    Cancel,
    Select(u64),
    Restore,
    Focus,
    Relaunch,
    Close,
}

/// 显式恢复动作是否需要重新武装首次推流自动激活；后台普通重绑不在此列。
pub(super) fn action_arms_auto_activation(
    action: Action,
    status: &super::StandaloneAppWindowStatus,
) -> bool {
    match action {
        Action::Restore | Action::Relaunch | Action::Reconnect => true,
        Action::Focus => !matches!(status, super::StandaloneAppWindowStatus::Streaming),
        _ => false,
    }
}

/// 首帧超时前不暴露无效操作，超时后只请求本窗口恢复画面。
pub(super) fn first_frame_actions(timed_out: bool) -> Vec<(Action, String)> {
    if timed_out {
        vec![(Action::Focus, "Retry".into())]
    } else {
        Vec::new()
    }
}

impl StandaloneAppWindowView {
    /// 通过同一个入口收放菜单，保证鼠标和快捷键都先释放远端按键。
    pub(super) fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.interaction.menu_open;
        self.interaction.set_menu_open(open);
        self.reset_input();
        self.selection = 0;
        self.scroll = ScrollHandle::new();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// 仅列出当前可执行的操作，避免键盘绕过恢复权限或选中已失效的候选项。
    pub(super) fn actions(&self) -> Vec<(Action, String)> {
        if self.waiting_for_frame() {
            return first_frame_actions(self.first_frame_timed_out);
        }
        if !self.interaction.menu_open {
            if let Some(block) = self.soft_recovery_blocked() {
                return overlays::soft_actions(block);
            }
            return overlays::actions(&self.interaction.snapshot.status);
        }
        let mut rows = vec![
            (Action::Quality(Quality::Auto), "Auto".into()),
            (Action::Quality(Quality::Smooth), "Smooth".into()),
            (Action::Quality(Quality::Balanced), "Balanced".into()),
            (Action::Quality(Quality::High), "High quality".into()),
            (Action::Clipboard, "Two-way clipboard".into()),
        ];
        if self.interaction.streaming() && self.interaction.snapshot.can_restore_original_bounds {
            rows.push((Action::Bounds, "Restore remote original size".into()));
        }
        rows.push((Action::Reconnect, "Reconnect".into()));
        rows
    }

    /// 在点击提交时重新校验当前快照，禁止旧菜单跨状态触发重启或抢占。
    pub(super) fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.actions().iter().any(|row| row.0 == action) {
            return;
        }
        if self.interaction.menu_open {
            self.toggle_menu(window, cx);
        }
        let bridge = self.interaction.bridge.clone();
        match action {
            Action::Quality(preset) => bridge.set_quality_preset(preset),
            Action::Clipboard => {
                bridge.set_clipboard_enabled(!self.interaction.snapshot.clipboard_enabled)
            }
            Action::Bounds => {
                self.cancel_resize();
                bridge.request_restore_original_bounds();
            }
            Action::Reconnect => {
                self.interaction.arm_auto_activation();
                bridge.reconnect();
            }
            Action::Cancel => bridge.cancel_launch(),
            Action::Select(id) => bridge.select_candidate(id),
            Action::Restore => {
                self.interaction.arm_auto_activation();
                bridge.request_restore_window();
            }
            Action::Focus => {
                if self.waiting_for_frame() {
                    bridge.request_keyframe();
                    self.start_first_frame_timer(cx);
                    cx.notify();
                } else if self.interaction.begin_activation() {
                    self.sync_activation_hint(cx);
                    cx.notify();
                } else if !self.interaction.activating() {
                    if action_arms_auto_activation(Action::Focus, &self.interaction.snapshot.status)
                    {
                        self.interaction.arm_auto_activation();
                    }
                    bridge.request_focus();
                }
            }
            Action::Relaunch => {
                self.interaction.arm_auto_activation();
                bridge.relaunch();
            }
            Action::Close => {
                self.close(window);
                window.remove_window();
            }
        }
    }
}

/// 路径和遥测独立到达，未测得的数据不显示单位或占位行。
fn connection_summary(snapshot: &super::StandaloneAppWindowSnapshot) -> Option<String> {
    let path = snapshot.path_label.trim();
    let parts = [
        (!path.is_empty()).then(|| path.to_owned()),
        snapshot.rtt_ms.map(|value| format!("{value} ms")),
        snapshot.fps.map(|value| format!("{value} FPS")),
    ];
    let summary = parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    (!summary.is_empty()).then_some(summary)
}

/// 右上锚点扣除原生按钮区，小窗只滚动操作列表，无连接数据时把页脚空间留给操作。
pub(super) fn render(
    view: &StandaloneAppWindowView,
    window: &Window,
    theme: ThemeTokens,
    cx: &mut Context<StandaloneAppWindowView>,
) -> AnyElement {
    let metrics = theme.metrics;
    let viewport = window.viewport_size();
    let budget = session_topbar_budget(
        current_local_os(),
        metrics.window_control_width.into(),
        visible_window_control_count(window),
    );
    let snapshot = &view.interaction.snapshot;
    let mut list = div()
        .id("app-actions")
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&view.scroll);
    for (index, (action, label)) in view.actions().into_iter().enumerate() {
        let id = ("app-action", index);
        let selected = index == view.selection;
        let row = match action {
            Action::Quality(preset) => submenu_option_row(
                id,
                theme,
                label,
                snapshot.quality_preset == preset,
                selected,
            ),
            Action::Clipboard => {
                let switch = popup_switch_row(
                    PopupSwitchRowSpec {
                        id: "app-clipboard",
                        label: label.into(),
                        subtitle: None,
                        checked: snapshot.clipboard_enabled,
                        disabled: false,
                        border_bottom: false,
                    },
                    theme,
                    cx.listener(move |view, _, window, cx| view.activate(action, window, cx)),
                    None,
                );
                list = list.child(
                    div()
                        .flex_shrink_0()
                        .rounded(theme.radius_sm)
                        .when(selected, |row| row.bg(theme.selected))
                        .child(switch),
                );
                continue;
            }
            _ => menu_item_row(
                id,
                theme,
                if action == Action::Bounds {
                    IconName::WindowRestore
                } else {
                    IconName::RefreshCw
                },
                label,
                None,
                selected,
                false,
            ),
        };
        list = list.child(
            row.on_click(cx.listener(move |view, _, window, cx| view.activate(action, window, cx))),
        );
    }
    let mut panel = popup_surface(theme, metrics.cc_menu_width)
        .occlude()
        .max_h(viewport.height - metrics.session_topbar_height - metrics.gap * 2.0)
        .child(submenu_group_title(theme, "Quality preset"))
        .child(list)
        .when_some(connection_summary(snapshot), |panel, summary| {
            panel.child(
                div()
                    .px(metrics.gap)
                    .py(metrics.gap_sm)
                    .flex_shrink_0()
                    .truncate()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(summary),
            )
        });
    let mut backdrop = div().id("app-backdrop").absolute().inset_0().occlude();
    for button in MouseButton::all() {
        panel = panel.on_mouse_down(button, |_, _, cx| cx.stop_propagation());
        backdrop = backdrop.on_mouse_down(
            button,
            cx.listener(|view, _, window, cx| {
                view.toggle_menu(window, cx);
                cx.stop_propagation();
            }),
        );
    }
    backdrop
        .child(deferred(
            anchored()
                .anchor(Anchor::TopRight)
                .position(point(
                    viewport.width - px(budget.right_controls_width_px),
                    metrics.session_topbar_height,
                ))
                .snap_to_window_with_margin(metrics.gap_sm)
                .child(panel),
        ))
        .into_any_element()
}

#[cfg(test)]
#[path = "../../tests/suites/app_window_menu.rs"]
mod tests;
