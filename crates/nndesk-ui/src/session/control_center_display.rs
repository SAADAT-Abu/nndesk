//! 控制中心「显示」分页：统一序号多屏列表、四态互斥分辨率适配与内联 `{W} × {H}` 网格、
//! 系统 DPI 缩放，以及子模块 `control_center_display_window.rs` 中的虚拟显示器与窗口形态卡片。
//!
//! @author kongweiguang

#[path = "control_center_display_window.rs"]
mod window_cards;

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{apple_group_card, apple_option_row, apple_section_header},
        display_resolution_model::{
            DisplayResolutionMode, derive_effective_display_resolution_mode,
            format_clean_resolution_label, resolve_baseline_resolution,
            resolve_resolution_menu_selection,
        },
        topbar::{effective_display_tabs, resolve_display_labels},
    },
    theme::ThemeTokens,
};
use window_cards::{
    CustomResolutionGridSpec, render_custom_resolution_grid, render_scale_card,
    render_virtual_display_card, render_window_card,
};

/// 小窗不透明度快捷档位（百分比：`100% / 80% / 60% / 40%`）。
pub const MINI_OPACITY_STEPS: [u8; 4] = [100, 80, 60, 40];

/// 判断「指定分辨率」网格内某项候选分辨率是否处于当前选中态。
pub const fn is_flyout_resolution_selected(
    custom_selected: Option<(u32, u32)>,
    adaptive_window_resolution: bool,
    current_res: (u32, u32),
    candidate_res: (u32, u32),
) -> bool {
    if adaptive_window_resolution {
        return false;
    }
    match custom_selected {
        Some((cw, ch)) => cw == candidate_res.0 && ch == candidate_res.1,
        None => current_res.0 == candidate_res.0 && current_res.1 == candidate_res.1,
    }
}

/// 解析指定显示器当前生效的分辨率模式。
fn active_resolution_mode_for(view: &RemoteSessionView, display_id: u16) -> DisplayResolutionMode {
    let target_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| view.snapshot.displays.first());
    let is_virtual = target_display.is_some_and(|d| d.is_virtual);
    let current_res = target_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        display_id,
        current_res,
    );
    let local_res = (
        view.local_display_spec.width,
        view.local_display_spec.height,
    );
    derive_effective_display_resolution_mode(
        view.display_resolution_modes.get(&display_id).copied(),
        view.adaptive_window_resolution,
        is_virtual,
        current_res,
        baseline_res,
        local_res,
    )
}

/// 渲染控制中心「显示」分页。
pub(crate) fn render_display_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(render_screens_card(view, theme, cx))
        .child(render_resolution_card(view, theme, cx))
        .child(render_scale_card(view, theme, cx))
        .child(render_virtual_display_card(view, theme, cx))
        .child(render_window_card(view, theme, cx))
        .into_any_element()
}

/// 渲染「屏幕切换」分组卡片（与顶栏页签 100% 共享 `resolve_display_labels` 统一序号）。
fn render_screens_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let displays = effective_display_tabs(&view.snapshot.displays);
    let resolved = resolve_display_labels(&displays);
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let multi = displays.len() > 1;
    let is_secondary = view.bridge.is_secondary_display_window();
    let detached_ids = view.bridge.detached_display_ids();

    let mut card = apple_group_card(theme).child(apple_section_header(
        theme,
        "Switch screen",
        Some(SharedString::from(format!("{} displays", displays.len()))),
    ));

    for (info, disp) in resolved.into_iter().zip(displays.iter()) {
        let display_id = info.display_id;
        let is_active = display_id == active_id;
        let is_detached = detached_ids.contains(&display_id);
        let is_virtual = info.is_virtual;
        let is_exclusive = info.is_exclusive_virtual;
        let dim_meta = SharedString::from(format!("{}×{}", disp.width, disp.height));

        let row = div()
            .id(SharedString::from(format!("cc-disp-screen-{display_id}")))
            .h(px(30.0))
            .flex_shrink_0()
            .w_full()
            .px(px(8.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .cursor_pointer()
            .when(is_active, |r| r.bg(theme.selected))
            .hover(move |s| if is_active { s } else { s.bg(theme.hover) })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.select_display(display_id, cx);
                view.close_control_center_with_focus(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Icon::new(if is_exclusive {
                            IconName::Sparkles
                        } else if is_virtual {
                            IconName::MonitorPlay
                        } else {
                            IconName::Monitor
                        })
                        .size(px(13.0))
                        .text_color(if is_active {
                            theme.accent
                        } else {
                            theme.muted
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .font_weight(if is_active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(theme.foreground)
                            .child(info.title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(10.5))
                            .text_color(theme.subtle)
                            .child(dim_meta),
                    ),
            )
            .child(render_screen_row_actions(
                ScreenRowActionSpec {
                    display_id,
                    is_active,
                    show_split: multi && !is_secondary,
                    is_detached,
                    show_close_virtual: is_virtual && !is_secondary,
                    is_exclusive,
                },
                theme,
                cx,
            ));
        card = card.child(row);
    }

    card.into_any_element()
}

/// 屏幕列表单行右侧快捷动作所需的只读参数。
struct ScreenRowActionSpec {
    display_id: u16,
    is_active: bool,
    show_split: bool,
    is_detached: bool,
    show_close_virtual: bool,
    is_exclusive: bool,
}

/// 渲染屏幕列表单行右侧的独立分窗、虚拟屏关闭与勾选指示符。
fn render_screen_row_actions(
    spec: ScreenRowActionSpec,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let ScreenRowActionSpec {
        display_id,
        is_active,
        show_split,
        is_detached,
        show_close_virtual,
        is_exclusive,
    } = spec;
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(4.0))
        .when(show_split, |actions| {
            let split_tip = if is_detached {
                "Merge back into main window"
            } else {
                "Split into a separate secondary display window"
            };
            actions.child(
                div()
                    .id(SharedString::from(format!("cc-disp-split-{display_id}")))
                    .w(px(20.0))
                    .h(px(20.0))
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
                    .tooltip(move |w, cx| Tooltip::new(split_tip).build(w, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if is_detached {
                            view.merge_display_to_main_window(display_id, cx);
                        } else {
                            view.detach_display_to_window(display_id, cx);
                        }
                        view.close_control_center_with_focus(window, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        Icon::new(if is_detached {
                            IconName::Columns2
                        } else {
                            IconName::SquareArrowOutUpRight
                        })
                        .size(px(11.5)),
                    ),
            )
        })
        .when(show_close_virtual, |actions| {
            actions.child(
                div()
                    .id(SharedString::from(format!("cc-disp-close-{display_id}")))
                    .w(px(20.0))
                    .h(px(20.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme.muted)
                    .hover(move |s| s.bg(theme.hover).text_color(theme.danger))
                    .tooltip(move |w, cx| {
                        Tooltip::new(if is_exclusive {
                            "Exit dedicated virtual display"
                        } else {
                            "Close this extended virtual display"
                        })
                        .build(w, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if is_exclusive {
                            view.restore_physical_displays(window, cx);
                        } else {
                            view.detach_single_virtual_display(display_id, window, cx);
                        }
                        cx.stop_propagation();
                    }))
                    .child(Icon::new(IconName::X).size(px(11.5))),
            )
        })
        .when(is_active, |actions| {
            actions.child(
                div()
                    .text_color(theme.accent)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(12.0))
                    .child("✓"),
            )
        })
        .into_any_element()
}

/// 渲染「分辨率适配」四态互斥分组卡片及内联可滚动 `{W} × {H}` 网格。
fn render_resolution_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let is_virtual = active_display.is_some_and(|d| d.is_virtual);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let baseline_res = resolve_baseline_resolution(
        &view.baseline_display_resolutions,
        &view.snapshot.displays,
        active_id,
        current_res,
    );
    let local_spec = view.local_display_spec;
    let selection = resolve_resolution_menu_selection(active_resolution_mode_for(view, active_id));
    let mode_cap = view.feature_capability(SessionFeature::DisplayModeSwitch);
    let mode_reason = mode_cap.disabled_reason.clone().unwrap_or_else(|| {
        "The remote does not support changing the resolution dynamically".to_owned()
    });

    let custom_meta = selection
        .custom_selected
        .map(|(w, h)| SharedString::from(format_clean_resolution_label(w, h)));

    let mut card = apple_group_card(theme).child(apple_section_header(
        theme,
        "Resolution fit",
        Some(SharedString::from(format_clean_resolution_label(
            current_res.0,
            current_res.1,
        ))),
    ));

    let (r_local, r_remote, r_adapt, r_custom) = (
        mode_reason.clone(),
        mode_reason.clone(),
        mode_reason.clone(),
        mode_reason,
    );

    card = card
        .child(
            apple_option_row(
                "cc-disp-res-local",
                theme,
                "Match local screen",
                Some(SharedString::from(format_clean_resolution_label(
                    local_spec.width,
                    local_spec.height,
                ))),
                selection.follow_local_checked,
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled {
                    view.follow_local_display_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_local.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-remote",
                theme,
                "Remote native",
                Some(SharedString::from(format_clean_resolution_label(
                    baseline_res.0,
                    baseline_res.1,
                ))),
                selection.follow_remote_checked,
            )
            .when(!mode_cap.enabled && !is_virtual, |r| {
                r.opacity(0.48).cursor_not_allowed()
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled || is_virtual {
                    view.follow_remote_native_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_remote.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-adaptive",
                theme,
                "Adapt to window",
                None,
                selection.adaptive_window_checked,
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                if mode_cap.enabled {
                    view.enable_adaptive_window_resolution(cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_adapt.clone(), cx);
                }
            })),
        )
        .child(
            apple_option_row(
                "cc-disp-res-custom-toggle",
                theme,
                if view.control_center.show_more_resolutions {
                    "Custom resolution ▾"
                } else {
                    "Custom resolution ▸"
                },
                custom_meta,
                selection.custom_selected.is_some(),
            )
            .when(!mode_cap.enabled, |r| r.opacity(0.48).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, _, cx| {
                if mode_cap.enabled {
                    view.control_center.show_more_resolutions =
                        !view.control_center.show_more_resolutions;
                    if view.control_center.show_more_resolutions {
                        view.request_display_modes_if_needed();
                    }
                    cx.notify();
                } else {
                    view.show_banner_with_tone(BannerTone::Info, r_custom.clone(), cx);
                }
            })),
        );

    if view.control_center.show_more_resolutions && mode_cap.enabled {
        card = card.child(render_custom_resolution_grid(
            view,
            CustomResolutionGridSpec {
                active_id,
                is_virtual,
                current_res,
                baseline_res,
                custom_selected: selection.custom_selected,
            },
            theme,
            cx,
        ));
    }

    card.into_any_element()
}
