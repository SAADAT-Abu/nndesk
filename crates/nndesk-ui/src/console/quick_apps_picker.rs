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
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> Div {
    let viewport = window.viewport_size();
    let unit = theme.metrics.icon_size;
    let margin = unit * 3.;
    let width = (viewport.width - margin).max(px(0.)).min(unit * 31.);
    let height = (viewport.height - margin).max(px(0.)).min(unit * 37.5);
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
                        .tooltip("关闭")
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
            row.child(format!("保存失败：{error}"))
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
    let disabled = picker.saving || (!checked && picker.selected.len() >= picker.quota);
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
                    .text_color(theme.success)
                    .child("运行中"),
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
        Some("此页应用已满（24/24），请先移除应用".to_owned())
    } else if !view.apps_online(id) {
        Some("设备离线，无法获取应用目录".into())
    } else if picker.loading {
        Some("正在获取应用目录…".into())
    } else if let Some(error) = &picker.load_error {
        Some(format!("刷新失败：{error}"))
    } else if picker.catalog.is_empty() {
        Some("暂无可添加的应用".into())
    } else if picker.visible.is_empty() {
        Some("没有匹配的应用".into())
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
                            .label("重试")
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

/// 搜索投影变化只改计数与内容；手动子页保留原查询与勾选。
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
    let mut card = frame(
        format!("添加到「{}」", mode_label(picker.mode)),
        theme,
        window,
        cx,
    );
    if manual {
        card = card.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .text_size(theme.text_sm)
                .child("应用名称")
                .child(Input::new(&view.quick_app_name_input).disabled(picker.saving))
                .child("远端可执行文件路径或命令")
                .child(Input::new(&view.quick_app_path_input).disabled(picker.saving)),
        );
    } else {
        let status = if picker.quota == 0 {
            "已满 24/24".into()
        } else if !online {
            "设备离线".into()
        } else if picker.loading {
            "正在加载…".into()
        } else if picker.load_error.is_some() {
            "目录不可用".into()
        } else if count == picker.quota {
            "已达本页 24 个应用上限".into()
        } else {
            format!("可添加 {} 个应用", picker.visible.len().min(picker.quota))
        };
        card = card
            .child(
                div().flex_shrink_0().child(
                    Input::new(&view.quick_app_search)
                        .disabled(picker.saving || picker.quota == 0 || !online),
                ),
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
                    .child(format!("已选 {count} 个"))
                    .child(
                        Button::new("app-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("刷新应用目录")
                            .disabled(
                                !online || picker.loading || picker.saving || picker.quota == 0,
                            )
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
        "保存中…".into()
    } else if picker.save_error.is_some() {
        "重试".into()
    } else if manual {
        "添加".into()
    } else {
        format!("添加 ({count})")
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
                                    "返回列表"
                                } else {
                                    "手动添加…"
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
                        .label("取消")
                        .disabled(picker.saving)
                        .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                )
                .child(
                    Button::new("app-submit")
                        .primary()
                        .small()
                        .w(theme.metrics.icon_size * 5.5)
                        .label(label)
                        .disabled(disabled)
                        .on_click(cx.listener(move |view, _, _, cx| view.submit_apps(id, cx))),
                ),
        )
        .child(div().absolute().track_focus(&view.app_modal_end))
        .into_any_element()
}
