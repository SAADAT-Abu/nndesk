//! 远程会话 `36px` 顶栏多屏浏览器式页签簇：真实 EDID 型号解析、独占虚拟屏/扩展虚拟屏区分、
//! 虚拟屏 `×` 一键单独销毁、多屏右键/快捷图标「拆分为独立副屏窗口 / 合并回主窗口」与 `[+]` 一键新建扩展虚拟屏。
//!
//! @author kongweiguang

use crate::{
    session::{
        DEFERRED_PRIORITY_TOPBAR_POPOVER, RemoteSessionView, TopbarPopover,
        capabilities::SessionFeature, topbar_popovers::render_display_picker_popover,
    },
    theme::ThemeTokens,
    window_drag::TitlebarInteractiveExt,
};
use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, Window, anchored,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};

#[path = "display_labels.rs"]
mod labels;
#[path = "topbar_tab_menu.rs"]
mod tab_menu;
pub use labels::{
    ResolvedDisplayLabel, display_tab_label, effective_display_tabs,
    find_next_available_virtual_slot, format_display_tab_title, is_exclusive_virtual_display,
    reconcile_virtual_display_slots, resolve_display_labels,
};
pub(super) use labels::{
    is_exclusive_in_topology, reconcile_session_slots, reconcile_snapshot_slots,
};
use tab_menu::render_tab_context_menu;

/// 渲染顶栏左侧贴底显示器页签栏及右侧紧跟的 `[+]` 一键新建扩展虚拟屏按钮。
/// 外层页签与 `[+]`/`[▾]`、副屏合并按钮在自身精确边界上 `.titlebar_occlude()`，使外层整条顶栏
/// 拖动区在页签间隙与空白处保持可拖且不抢按钮/页签点击；行内分窗/关闭小图标不再嵌套
/// `BlockMouse`，依靠父页签的命中遮挡排除外层拖动区并保留右键菜单冒泡（仅阻断左键冒泡）。
///
/// 设计约束：`compact_bar`（`520×340` 小窗或 `< 760px` 窄窗）下，非激活页签隐藏内联「分窗 / 关闭」次级小图标
/// （仍可通过点击激活或右键上下文菜单操作），避免多虚拟屏并存时 `min_w` 内图标互相挤压越界。
pub fn render_display_tabs_cluster(
    view: &RemoteSessionView,
    compact_bar: bool,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let displays = effective_display_tabs(&view.snapshot.displays);
    let resolved_labels = resolve_display_labels(&displays);
    let active_display_id = view.snapshot.active_display_id.unwrap_or(0);
    let is_secondary_win = view.bridge.is_secondary_display_window();
    let detached_ids = view.bridge.detached_display_ids();
    let multi_display = displays.len() > 1;
    let picker_open = view.active_topbar_popover == Some(TopbarPopover::DisplayPicker);

    let mut tabs_row = div()
        .id("session-topbar-tabs-row")
        .flex()
        .items_end()
        .h_full()
        .min_w_0()
        .flex_shrink(1.0)
        .overflow_hidden()
        .gap(px(4.0))
        .pt(px(5.0));

    for (display, resolved) in displays.iter().zip(resolved_labels) {
        let is_super_screen = resolved.is_exclusive_virtual;
        let is_active = display.id == active_display_id;
        let display_id = display.id;
        let is_detached = detached_ids.contains(&display_id);
        let context_open =
            view.active_topbar_popover == Some(TopbarPopover::TabContext(display_id));
        let label = resolved.title;
        let scale_pct = if display.dpi_scale_percent > 0 {
            display.dpi_scale_percent
        } else {
            display.scale_percent
        };
        let tip = SharedString::from(format!(
            "{} ({}×{} @ {}Hz · scaling {}%)",
            label, display.width, display.height, display.refresh_hz, scale_pct
        ));
        let stable_id = SharedString::from(format!("session-display-tab-{display_id}"));
        let tab_icon = if is_super_screen {
            IconName::Sparkles
        } else if display.is_virtual {
            IconName::MonitorPlay
        } else {
            IconName::Monitor
        };
        let is_virtual = display.is_virtual;
        let show_inline_actions = !is_secondary_win && (!compact_bar || is_active);
        let tab_min_w = if show_inline_actions && multi_display && is_virtual {
            82.0
        } else if show_inline_actions && (multi_display || is_virtual) {
            64.0
        } else if compact_bar {
            36.0
        } else {
            52.0
        };
        let split_btn_id = SharedString::from(format!("session-display-tab-split-{display_id}"));
        let close_btn_id = SharedString::from(format!("session-display-tab-close-{display_id}"));

        tabs_row = tabs_row.child(
            div()
                .relative()
                .h(px(30.0))
                .min_w(px(tab_min_w))
                .flex_shrink(1.0)
                .child(
                    div()
                        .id(stable_id)
                        .titlebar_occlude()
                        .min_w(px(tab_min_w))
                        .max_w(px(216.0))
                        .h_full()
                        .px(px(if compact_bar && !is_active { 7.0 } else { 9.0 }))
                        .rounded_t(px(7.0))
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .cursor_pointer()
                        .text_size(theme.text_xs)
                        .when(is_active, |tab| {
                            tab.border_1()
                                .border_b_0()
                                .border_color(theme.border)
                                .bg(theme.background)
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_active, |tab| {
                            tab.text_color(theme.muted).hover(move |style| {
                                style.bg(theme.hover).text_color(theme.foreground)
                            })
                        })
                        .when(!context_open, |tab| {
                            tab.tooltip(move |window, cx| {
                                Tooltip::new(tip.clone()).build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |view, _, window, cx| {
                                view.open_tab_context_menu(display_id, window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.close_topbar_popovers();
                            view.select_display(display_id, cx);
                            view.dismiss_menus_restoring_capture(window, cx);
                        }))
                        .child(div().flex_shrink_0().child(
                            Icon::new(tab_icon).size(px(13.0)).text_color(if is_active {
                                theme.accent
                            } else {
                                theme.muted
                            }),
                        ))
                        .child(div().min_w_0().truncate().child(label))
                        .when(multi_display && show_inline_actions, |tab| {
                            let split_tip = if is_detached {
                                "Merge back into main window"
                            } else {
                                "Split into a separate secondary display window"
                            };
                            tab.child(
                                div()
                                    .id(split_btn_id)
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if is_detached {
                                        theme.accent
                                    } else {
                                        theme.muted
                                    })
                                    .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(split_tip).build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.close_topbar_popovers();
                                        if is_detached {
                                            view.merge_display_to_main_window(display_id, cx);
                                        } else {
                                            view.detach_display_to_window(display_id, cx);
                                        }
                                        view.dismiss_menus_restoring_capture(window, cx);
                                        cx.stop_propagation();
                                    }))
                                    .child(
                                        Icon::new(if is_detached {
                                            IconName::Columns2
                                        } else {
                                            IconName::SquareArrowOutUpRight
                                        })
                                        .size(px(11.0)),
                                    ),
                            )
                        })
                        .when(is_virtual && show_inline_actions, |tab| {
                            tab.child(
                                div()
                                    .id(close_btn_id)
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(theme.muted)
                                    .hover(move |s| s.bg(theme.hover).text_color(theme.danger))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(if is_super_screen {
                                            "Exit dedicated virtual display"
                                        } else {
                                            "Remove this virtual display"
                                        })
                                        .build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.dismiss_menus_restoring_capture(window, cx);
                                        if is_super_screen {
                                            view.restore_physical_displays(window, cx);
                                        } else {
                                            view.detach_single_virtual_display(
                                                display_id, window, cx,
                                            );
                                        }
                                        cx.stop_propagation();
                                    }))
                                    .child(Icon::new(IconName::X).size(px(11.0))),
                            )
                        }),
                )
                .when(context_open, |host| {
                    host.child(
                        div().absolute().top_full().left_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopLeft)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_tab_context_menu(
                                        display_id,
                                        multi_display,
                                        is_detached,
                                        is_virtual,
                                        is_super_screen,
                                        theme,
                                        cx,
                                    )),
                            )
                            .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                        ),
                    )
                }),
        );
    }

    // 将 `[合并回主窗口]` 与 `[+][v]` 置于 `overflow_hidden()` 页签条外部作为 `flex_shrink_0()` 尾随兄弟节点，
    // 保证在 `520×340` 小窗或多屏窄窗下永不被裁切，始终可点开多显示器菜单。
    let mut wrapper = div()
        .id("session-topbar-tabs-wrapper")
        .flex()
        .items_end()
        .h_full()
        .min_w_0()
        .flex_shrink(1.0)
        .gap(px(4.0))
        .child(tabs_row);

    if is_secondary_win {
        wrapper = wrapper.child(
            div()
                .id("session-secondary-merge-btn")
                .titlebar_occlude()
                .mb(px(3.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .cursor_pointer()
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .hover(move |s| s.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.merge_display_to_main_window(active_display_id, cx);
                    view.dismiss_menus_restoring_capture(window, cx);
                    cx.stop_propagation();
                }))
                .child(Icon::new(IconName::Columns2).size(px(12.0)))
                .child("Merge back into main window"),
        );
    } else if view
        .feature_capability(SessionFeature::VirtualDisplay)
        .enabled
        || displays.iter().any(|d| d.is_virtual)
    {
        wrapper = wrapper.child(
            div()
                .relative()
                .mb(px(2.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(1.0))
                .child(
                    div()
                        .id("session-display-add-trigger")
                        .titlebar_occlude()
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .when(!picker_open, |btn| {
                            btn.tooltip(|window, cx| {
                                Tooltip::new("Create an extended virtual display in one click (right click to choose the spec)").build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|view, _, window, cx| {
                                view.toggle_display_picker_popover(window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.create_next_virtual_display(window, cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::Plus).size(px(14.0))),
                )
                .child(
                    div()
                        .id("session-display-picker-trigger")
                        .titlebar_occlude()
                        .w(px(16.0))
                        .h(px(26.0))
                        .rounded(theme.radius_sm)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(if picker_open {
                            theme.accent
                        } else {
                            theme.subtle
                        })
                        .when(picker_open, |btn| btn.bg(theme.selected))
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .when(!picker_open, |btn| {
                            btn.tooltip(|window, cx| {
                                Tooltip::new("Expand the dedicated virtual display and multi-display menu").build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_display_picker_popover(window, cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::ChevronDown).size(px(11.0))),
                )
                .when(picker_open, |anchor_host| {
                    anchor_host.child(
                        div().absolute().top_full().left_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopLeft)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_display_picker_popover(view, theme, window, cx)),
                            )
                            .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                        ),
                    )
                }),
        );
    }

    wrapper.into_any_element()
}
