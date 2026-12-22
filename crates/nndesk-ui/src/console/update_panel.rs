//! 主控制台右下角轻量非阻塞应用更新浮层渲染（状态机位于同目录 `update_panel_state.rs`）。
//!
//! 设计约束：
//! - 右侧 `file_drawer` 展开时主动暂避，杜绝浮层压在文件抽屉操作区上；
//! - 全部颜色、圆角与字号取自 `ThemeTokens`，动作按钮统一使用 `gpui_kit` 标准语义 `Button`；
//! - 文案面向终端用户精简克制，不暴露底层加密或安装器实现术语，统一「前往发布页」入口命名。
//!
//! @author kongweiguang

#[path = "update_panel_state.rs"]
mod state;

pub use state::UpdatePanelUiState;

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, relative,
};

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::{
        MainConsoleView,
        settings_update::{
            format_bytes, format_version_tag, run_update_action, summarize_release_notes,
        },
    },
    theme::{ThemeTokens, ui_surface::mono_meta_badge},
};

/// 渲染主控制台右下角 `360px` 轻量非阻塞应用更新浮层。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> Option<AnyElement> {
    if view.file_drawer_open || !view.update_panel.is_open() {
        return None;
    }
    let status = &view.update_status;
    let manual_checking = matches!(status.phase, UpdatePhase::Checking)
        && view.update_panel.is_manual_check_in_progress();
    if !manual_checking && !status.has_titlebar_indicator() {
        return None;
    }

    let (header_icon, header_color, title, badge_text) = match &status.phase {
        UpdatePhase::Available {
            version,
            size_bytes,
            ..
        } => (
            IconName::CircleArrowUp,
            theme.accent,
            format!("New version available: {}", format_version_tag(version)),
            Some(format_bytes(*size_bytes)),
        ),
        UpdatePhase::Checking => (
            IconName::RefreshCw,
            theme.accent,
            "Checking for updates…".to_owned(),
            None,
        ),
        UpdatePhase::Downloading { version, .. } => (
            IconName::Download,
            theme.accent,
            format!("Downloading {}", format_version_tag(version)),
            None,
        ),
        UpdatePhase::ReadyToInstall { version, .. } => (
            IconName::Shield,
            theme.success,
            format!("Update {} is ready", format_version_tag(version)),
            None,
        ),
        UpdatePhase::Installing { version } => (
            IconName::RotateCw,
            theme.accent,
            format!("Installing {}…", format_version_tag(version)),
            None,
        ),
        UpdatePhase::Error { .. } => (
            IconName::CircleAlert,
            theme.danger,
            "The app update ran into a problem".to_owned(),
            None,
        ),
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => return None,
    };

    let border_color = if status.is_error() {
        theme.danger
    } else {
        theme.popup_border
    };

    let body = render_panel_body(status, theme);
    let footer = render_panel_footer(status, cx);

    Some(
        div()
            .id("console-update-panel")
            .absolute()
            .right(px(16.0))
            .bottom(px(16.0))
            .w(px(360.0))
            .occlude()
            .p(px(14.0))
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(border_color)
            .bg(theme.popup_surface)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(header_color)
                                    .child(Icon::new(header_icon).size(px(15.0))),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(title),
                            )
                            .when_some(badge_text, |row, text| {
                                row.child(mono_meta_badge(theme, SharedString::from(text)))
                            }),
                    )
                    .child(
                        Button::new("update-panel-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip("Later (Esc)")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.dismiss_update_panel(cx);
                            })),
                    ),
            )
            .child(body)
            .child(footer)
            .into_any_element(),
    )
}

/// 渲染轻量更新浮层的中部摘要、下载进度条或错误提示。
fn render_panel_body(status: &UpdateStatusSnapshot, theme: ThemeTokens) -> AnyElement {
    match &status.phase {
        UpdatePhase::Available { notes, .. } => {
            let lines = summarize_release_notes(notes);
            let mut col = div().flex().flex_col().gap(px(3.0));
            if lines.is_empty() {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("The new version passed the security signature check and can be downloaded with one click and installed after restart."),
                );
            } else {
                for line in lines {
                    col = col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(line),
                    );
                }
            }
            if !status.can_self_install {
                let reason = status
                    .manual_update_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("This installation type must be downloaded and installed manually from the releases page.");
                col = col.child(
                    div()
                        .mt(px(2.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(reason.to_owned()),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Checking => div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child("Connecting to the update server to check for the latest version…")
            .into_any_element(),
        UpdatePhase::Downloading {
            received_bytes,
            total_bytes,
            ..
        } => {
            let ratio = if *total_bytes > 0 {
                (*received_bytes as f32 / *total_bytes as f32).clamp(0.04, 1.0)
            } else {
                // 总大小未知时保持柔和的最小可见进度条，避免呈现看似卡死的 0% 空白槽。
                0.22
            };
            let progress_label = if *total_bytes > 0 {
                let pct = ((*received_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0) * 100.0)
                    .round() as u32;
                format!(
                    "{} / {} · {}%",
                    format_bytes(*received_bytes),
                    format_bytes(*total_bytes),
                    pct
                )
            } else {
                format!("Downloaded {}", format_bytes(*received_bytes))
            };
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(progress_label),
                )
                .child(
                    div()
                        .h(px(6.0))
                        .w_full()
                        .rounded_full()
                        .bg(theme.hover)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio))
                                .rounded_full()
                                .bg(theme.accent),
                        ),
                )
                .into_any_element()
        }
        UpdatePhase::ReadyToInstall { notes, .. } => {
            let mut col = div().flex().flex_col().gap(px(3.0)).child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.foreground)
                    .child("The update package passed the integrity check; restart the app to finish upgrading."),
            );
            for line in summarize_release_notes(notes).into_iter().take(2) {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(line),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Installing { .. } => div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child("Applying the update and preparing to restart the app…")
            .into_any_element(),
        UpdatePhase::Error { message } => {
            let text = if message.trim().is_empty() {
                "Failed to check or download updates. Please retry later or download manually from the releases page."
            } else {
                message.trim()
            };
            div()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(text.to_owned())
                .into_any_element()
        }
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => div().into_any_element(),
    }
}

/// 渲染轻量更新浮层底部操作栏：左侧安静直达「更新详情」，右侧呈现当前阶段主次动作。
fn render_panel_footer(
    status: &UpdateStatusSnapshot,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let detail_btn = Button::new("update-panel-open-about")
        .ghost()
        .small()
        .label("Update details")
        .on_click(cx.listener(|view, _, _, cx| {
            view.open_about_settings_tab(cx);
        }));

    let right_actions = match &status.phase {
        UpdatePhase::Available { .. } if status.can_self_install => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later")
                    .ghost()
                    .small()
                    .label("Later")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-download")
                    .primary()
                    .small()
                    .icon(IconName::Download)
                    .label("Download update")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.download_update();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Available { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-manual")
                    .ghost()
                    .small()
                    .label("Later")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-open-releases")
                    .primary()
                    .small()
                    .icon(IconName::ArrowRight)
                    .label("Go to releases page")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Checking => div().flex().items_center().child(
            Button::new("update-panel-checking")
                .small()
                .disabled(true)
                .icon(IconName::RefreshCw)
                .label("Checking…"),
        ),
        UpdatePhase::Downloading { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-background")
                    .ghost()
                    .small()
                    .label("Download in background")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-cancel")
                    .small()
                    .icon(IconName::X)
                    .label("Cancel download")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.cancel_update_download();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::ReadyToInstall { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-ready")
                    .ghost()
                    .small()
                    .label("Later")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-install")
                    .primary()
                    .small()
                    .icon(IconName::RotateCw)
                    .label("Restart and install")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.install_update_and_restart();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Installing { .. } => div().flex().items_center().child(
            Button::new("update-panel-installing")
                .primary()
                .small()
                .disabled(true)
                .icon(IconName::RotateCw)
                .label("Installing and restarting…"),
        ),
        UpdatePhase::Error { .. } => div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-manual-dl")
                    .ghost()
                    .small()
                    .label("Go to releases page")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            )
            .child(
                Button::new("update-panel-retry")
                    .small()
                    .icon(IconName::RefreshCw)
                    .label("Check again")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.update_panel.begin_manual_check_from_panel();
                        let res = view.bridge.check_for_updates();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => div(),
    };

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(detail_btn)
        .child(right_actions)
        .into_any_element()
}
