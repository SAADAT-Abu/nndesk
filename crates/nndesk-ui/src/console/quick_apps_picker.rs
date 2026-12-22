//! 固定搜索和提交区，只虚拟化可滚动的目录行。@author kongweiguang

use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Role, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px, uniform_list,
};
use nndesk_domain::{DeviceId, QuickAppLaunchMode};

use super::{MainConsoleView, quick_apps::mode_label};
use crate::theme::{ThemeTokens, ui_popup::popup_surface};

/// 两种弹窗共享同一布局预算，短窗口仅收缩中间区域。
pub(super) fn frame(
    title: String,
    compact: bool,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> Div {
    let viewport = window.viewport_size();
    let unit = theme.metrics.icon_size;
    let margin = unit * 3.;
    let width = (viewport.width - margin).max(px(0.)).min(unit * 31.);
    let preferred_height = unit * if compact { 16.0 } else { 37.5 };
    let height = (viewport.height - margin).max(px(0.)).min(preferred_height);
    popup_surface(theme, width)
        .h(height)
        .p(theme.metrics.panel_padding)
        .gap(theme.metrics.gap)
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    Button::new("app-close")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .tooltip("Close")
                        .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                ),
        )
}

/// 错误提示预留固定行，避免提交失败导致鼠标下方按钮移动。
pub(super) fn feedback(view: &MainConsoleView, theme: ThemeTokens) -> Div {
    div()
        .flex_shrink_0()
        .h(theme.metrics.icon_size * 1.25)
        .text_size(theme.text_xs)
        .text_color(theme.danger)
        .truncate()
        .when_some(view.picker.save_error.clone(), |row, error| {
            row.child(format!("Save failed: {error}"))
        })
}

/// 用相同的行高和边框预算展示选中、悬停、键盘高亮和满额状态。
fn row(
    view: &MainConsoleView,
    id: DeviceId,
    index: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let picker = &view.picker;
    let app = &picker.catalog[picker.visible[index]];
    let checked = picker.selected.contains(&app.app_id);
    let disabled = picker.saving || (!checked && picker.remaining() == 0);
    let size = theme.metrics.icon_size;
    let alias = app
        .english_name
        .clone()
        .filter(|alias| !alias.is_empty() && alias != &app.name);
    div()
        .id(("app-row", index))
        .role(Role::ListBoxOption)
        .aria_label(app.name.clone())
        .aria_selected(checked)
        .h(size * 3.25)
        .w_full()
        .flex()
        .items_center()
        .px(theme.metrics.gap)
        .gap(theme.metrics.gap)
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if index == picker.cursor {
            theme.accent
        } else {
            theme.popup_surface
        })
        .when(checked, |row| row.bg(theme.selected))
        .when(disabled, |row| row.opacity(0.55).cursor_not_allowed())
        .when(!disabled, |row| {
            row.cursor_pointer()
                .hover(move |style| {
                    style.bg(if checked {
                        theme.accent_soft
                    } else {
                        theme.hover
                    })
                })
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.picker.toggle(index);
                    cx.notify();
                }))
        })
        .child(view.app_icons.slot(
            id,
            &app.executable_path,
            &app.name,
            app.icon_key.as_deref(),
            size * 2.,
            theme,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .text_size(theme.text_body)
                        .child(app.name.clone()),
                )
                .when_some(alias, |label, alias| {
                    label.child(
                        div()
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(alias),
                    )
                }),
        )
        .when(app.is_running, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .text_size(theme.text_xs)
                    .text_color(theme.success_text)
                    .child("Running"),
            )
        })
        .child(
            div()
                .size(size)
                .flex_shrink_0()
                .rounded(theme.radius_sm)
                .border_1()
                .border_color(if checked {
                    theme.accent
                } else {
                    theme.border_strong
                })
                .flex()
                .items_center()
                .justify_center()
                .when(checked, |check| {
                    check.bg(theme.accent).child(
                        Icon::new(IconName::Check)
                            .size(theme.metrics.icon_size_sm)
                            .text_color(theme.primary_foreground),
                    )
                }),
        )
        .into_any_element()
}

/// 只在列表真正排版时收集可见路径，避免滚动或输入搜索触发全量图标抓取。
fn catalog(
    view: &MainConsoleView,
    id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let picker = &view.picker;
    let state = if picker.quota == 0 {
        Some("This page is full of apps (24/24). Please remove an app first".to_owned())
    } else if !view.apps_online(id) {
        Some("Device offline; unable to get the app directory".into())
    } else if picker.loading {
        Some("Getting the app directory…".into())
    } else if let Some(error) = &picker.load_error {
        Some(format!("Refresh failed: {error}"))
    } else if picker.catalog.is_empty() {
        Some("No apps available to add".into())
    } else if picker.visible.is_empty() {
        Some("No matching apps".into())
    } else {
        None
    };
    if let Some(message) = state {
        return div()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .items_center()
            .justify_center()
            .text_size(theme.text_sm)
            .text_color(theme.muted)
            .child(message)
            .when(
                picker.load_error.is_some() && view.apps_online(id),
                |body| {
                    body.child(
                        Button::new("app-retry")
                            .outline()
                            .small()
                            .label("Retry")
                            .on_click(
                                cx.listener(move |view, _, _, cx| view.refresh_catalog(id, cx)),
                            ),
                    )
                },
            )
            .into_any_element();
    }
    let console = cx.entity();
    uniform_list("app-catalog", picker.visible.len(), move |range, _, cx| {
        console.update(cx, |view, cx| {
            let paths = range
                .clone()
                .map(|index| {
                    view.picker.catalog[view.picker.visible[index]]
                        .executable_path
                        .clone()
                })
                .collect();
            view.request_icons(id, paths, cx);
            range
                .map(|index| row(view, id, index, theme, cx))
                .collect::<Vec<_>>()
        })
    })
    .track_scroll(&view.picker_scroll)
    .flex_1()
    .min_h_0()
    .w_full()
    .into_any_element()
}

/// 搜索结果和跨搜索勾选共享同一份配额；手动子页保留原查询与勾选。
pub(super) fn render(
    view: &MainConsoleView,
    id: DeviceId,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let picker = &view.picker;
    let manual = picker.manual;
    let online = view.apps_online(id);
    let count = picker.selected.len();
    let unavailable = !manual && (!online || picker.quota == 0);
    let mut card = frame(
        format!("Add to “{}”", mode_label(picker.mode)),
        unavailable,
        theme,
        window,
        cx,
    );
    if unavailable {
        card = card.child(catalog(view, id, theme, cx));
    } else if manual {
        card = card.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .text_size(theme.text_sm)
                .child("App name")
                .child(Input::new(&view.quick_app_name_input).disabled(picker.saving))
                .child("Remote executable path or command")
                .child(Input::new(&view.quick_app_path_input).disabled(picker.saving)),
        );
    } else {
        let status = if picker.remaining() == 0 {
            "Group limit reached".into()
        } else {
            format!("{} more can be selected", picker.remaining())
        };
        card = card
            .child(
                div()
                    .flex_shrink_0()
                    .child(Input::new(&view.quick_app_search).disabled(picker.saving)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(div().flex_1().truncate().child(status))
                    .child(format!("{count} selected"))
                    .child(
                        Button::new("app-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh app directory")
                            .disabled(picker.loading || picker.saving)
                            .on_click(
                                cx.listener(move |view, _, _, cx| view.refresh_catalog(id, cx)),
                            ),
                    ),
            )
            .child(catalog(view, id, theme, cx));
    }
    let disabled = picker.saving
        || picker.quota == 0
        || (!manual && (count == 0 || !online || picker.loading || picker.load_error.is_some()));
    let label = if picker.saving {
        "Saving…".into()
    } else if picker.save_error.is_some() {
        "Retry".into()
    } else if manual {
        "Add".into()
    } else {
        format!("Add ({count})")
    };
    card.child(feedback(view, theme))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .border_t_1()
                .border_color(theme.border)
                .pt(theme.metrics.gap)
                .when(
                    picker.mode == QuickAppLaunchMode::DesktopQuick && picker.quota > 0,
                    |bar| {
                        bar.child(
                            Button::new("app-manual")
                                .ghost()
                                .small()
                                .label(if manual {
                                    "Back to list"
                                } else {
                                    "Add manually…"
                                })
                                .disabled(picker.saving)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.set_manual(!manual, window, cx)
                                })),
                        )
                    },
                )
                .child(div().flex_1())
                .child(
                    Button::new("app-cancel")
                        .outline()
                        .small()
                        .label(if unavailable { "Close" } else { "Cancel" })
                        .disabled(picker.saving)
                        .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                )
                .when(!unavailable, |bar| {
                    bar.child(
                        Button::new("app-submit")
                            .primary()
                            .small()
                            .w(theme.metrics.icon_size * 5.5)
                            .label(label)
                            .disabled(disabled)
                            .on_click(cx.listener(move |view, _, _, cx| view.submit_apps(id, cx))),
                    )
                }),
        )
        .child(div().absolute().track_focus(&view.app_modal_end))
        .into_any_element()
}
