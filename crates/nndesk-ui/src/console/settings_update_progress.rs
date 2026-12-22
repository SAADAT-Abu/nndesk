//! 设置页「关于」应用更新卡片的下载进度、待安装、安装中与可恢复错误态视图子模块。
//!
//! 拆离自 `console/settings_update.rs` 以保持单文件 `<500` 行高内聚，统一「前往发布页」文案。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use super::{RELEASE_PAGE_BUTTON_LABEL, format_version_tag, run_update_action};
use crate::{
    console::MainConsoleView,
    theme::{ThemeTokens, ui_surface::mono_meta_badge},
};

/// 渲染流式下载进度状态：嵌套百分比宽度进度条、已下载/总大小与百分比文案以及 `取消下载` 按钮。
pub(super) fn render_downloading_body(
    version: &str,
    received_bytes: u64,
    total_bytes: u64,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(version);
    let ratio = if total_bytes > 0 {
        (received_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let progress_text = if total_bytes > 0 {
        let pct = (ratio * 100.0).round() as u32;
        format!(
            "{} / {} · {}%",
            format_bytes(received_bytes),
            format_bytes(total_bytes),
            pct
        )
    } else {
        format!("Downloaded {}", format_bytes(received_bytes))
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(format!("Downloading update {version_tag}")),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(progress_text),
                ),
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
                        .w(gpui_kit::relative(ratio))
                        .rounded_full()
                        .bg(theme.accent),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(if total_bytes > 0 && received_bytes >= total_bytes {
                            "Download finished, verifying SHA-256 integrity and installer safety limits…"
                        } else {
                            "SHA-256 integrity and installer format safety limits are verified automatically after download"
                        }),
                )
                .child(
                    Button::new("settings-update-cancel-download")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .label("Cancel download")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.cancel_update_download();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染更新包验签就绪态：明示 Ed25519 验签与 SHA-256 校验通过，并提供 `重启并安装` 主按钮。
pub(super) fn render_ready_to_install_body(
    version: &str,
    release_tag: &str,
    notes: &str,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(version);
    let tag_trimmed = release_tag.trim();
    let show_tag = !tag_trimmed.is_empty() && tag_trimmed != version_tag;
    let note_lines = summarize_release_notes(notes);

    let mut summary_box = div()
        .px(px(12.0))
        .py(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.success)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(6.0))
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
                                .text_color(theme.success)
                                .child(Icon::new(IconName::Shield).size(px(14.0))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(format!("{version_tag} passed Ed25519 signature and SHA-256 verification")),
                        ),
                )
                .when(show_tag, |row| {
                    row.child(mono_meta_badge(
                        theme,
                        SharedString::from(tag_trimmed.to_owned()),
                    ))
                }),
        );

    if !note_lines.is_empty() {
        let mut notes_col = div().flex().flex_col().gap(px(2.0));
        for line in note_lines {
            notes_col = notes_col.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(line),
            );
        }
        summary_box = summary_box.child(notes_col);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(summary_box)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    Button::new("settings-update-install")
                        .primary()
                        .small()
                        .icon(IconName::RotateCw)
                        .label("Restart and install")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.install_update_and_restart();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("The current instance exits gracefully during installation and the new version restarts automatically"),
                ),
        )
        .into_any_element()
}

/// 渲染正在应用更新并重启的过渡禁用态。
pub(super) fn render_installing_body(version: &str, theme: ThemeTokens) -> AnyElement {
    let version_tag = format_version_tag(version);
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(format!(
                    "Applying the {version_tag} update payload and preparing to restart the app…"
                )),
        )
        .child(
            Button::new("settings-update-installing")
                .primary()
                .small()
                .disabled(true)
                .icon(IconName::RotateCw)
                .label("Installing and restarting…"),
        )
        .into_any_element()
}

/// 渲染更新流程可恢复错误态：红色告警说明 + `重试检查` 与统一命名的 `前往发布页` 恢复动作。
pub(super) fn render_error_body(
    message: &str,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = if message.trim().is_empty() {
        "Failed to check or download updates. Please retry later or download manually from the releases page".to_owned()
    } else {
        message.trim().to_owned()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.danger)
                .bg(theme.background)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.danger)
                        .child(error_text),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("settings-update-retry")
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("Check again")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.check_for_updates();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-manual-download")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowRight)
                        .label(RELEASE_PAGE_BUTTON_LABEL)
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 将更新包字节数格式化为紧凑的 MB / KB / B 展示文案。
pub(crate) fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let val = bytes as f64;
    if val >= MIB {
        format!("{:.1} MB", val / MIB)
    } else if val >= KIB {
        format!("{:.0} KB", val / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 提炼最多 3 行更新说明摘要，按字符边界安全截断以防超长 Release Notes 撑破设置卡片或更新浮层。
pub(crate) fn summarize_release_notes(notes: &str) -> Vec<String> {
    const MAX_LINES: usize = 3;
    const MAX_CHARS_PER_LINE: usize = 120;

    let mut non_empty = notes.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut result = Vec::new();
    for line in non_empty.by_ref().take(MAX_LINES) {
        let mut chars = line.chars();
        let taken: String = chars.by_ref().take(MAX_CHARS_PER_LINE).collect();
        if chars.next().is_some() {
            result.push(format!("{taken}…"));
        } else {
            result.push(taken);
        }
    }
    if non_empty.next().is_some()
        && let Some(last) = result.last_mut()
        && !last.ends_with('…')
    {
        last.push('…');
    }
    result
}
