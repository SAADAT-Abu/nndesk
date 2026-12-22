//! 控制中心「显示」分页下半部卡片：虚拟显示器（独占虚拟屏切换/退出 + 关闭扩展虚拟屏）与窗口缩放形态。
//!
//! 拆离自 `control_center_display.rs` 以保持每个源码文件严格 `<= 500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, SharedString, assets::IconName, div, prelude::*, px};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        capture_policy::can_restore_physical_displays,
        control_center_display::{MINI_OPACITY_STEPS, is_flyout_resolution_selected},
        control_center_kit::{
            AppleSwitchRowSpec, apple_action_button, apple_group_card, apple_section_header,
            apple_segment_item, apple_segmented_trough, apple_switch_row,
        },
        display_resolution_model::{
            build_clean_resolution_candidates, format_clean_resolution_label,
            resolve_virtual_display_footer_actions,
        },
        video_canvas::ScaleMode,
    },
    theme::ThemeTokens,
};

/// 展开「指定分辨率」网格所需的只读参数包。
pub(super) struct CustomResolutionGridSpec {
    pub active_id: u16,
    pub is_virtual: bool,
    pub current_res: (u32, u32),
    pub baseline_res: (u32, u32),
    pub custom_selected: Option<(u32, u32)>,
}

/// 渲染展开后的「指定分辨率」两列可滚动 `{W} × {H}` 网格。
pub(super) fn render_custom_resolution_grid(
    view: &RemoteSessionView,
    spec: CustomResolutionGridSpec,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let CustomResolutionGridSpec {
        active_id,
        is_virtual,
        current_res,
        baseline_res,
        custom_selected,
    } = spec;
    let fallback_hz = view.snapshot.profile.target_fps.clamp(30, 240);
    let reported = view.bridge.available_display_modes(active_id);
    let candidates = build_clean_resolution_candidates(
        &reported,
        is_virtual,
        &[
            (current_res.0, current_res.1, fallback_hz),
            (baseline_res.0, baseline_res.1, fallback_hz),
        ],
    );
    let mut grid = div()
        .id("cc-disp-res-grid")
        .max_h(px(156.0))
        .overflow_y_scroll()
        .p(px(4.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(4.0));

    for pair in candidates.chunks(2) {
        let mut row = div().flex().items_center().gap(px(4.0));
        for mode in pair {
            let (w, h, hz) = (mode.width, mode.height, mode.refresh_hz);
            let selected = is_flyout_resolution_selected(
                custom_selected,
                view.adaptive_window_resolution,
                current_res,
                (w, h),
            );
            row = row.child(apple_segment_item(
                SharedString::from(format!("cc-res-{w}x{h}")),
                format_clean_resolution_label(w, h),
                selected,
                false,
                theme,
                cx.listener(move |view, _, window, cx| {
                    view.apply_remote_display_mode(active_id, w, h, hz, cx);
                    view.close_control_center_with_focus(window, cx);
                }),
            ));
        }
        if pair.len() == 1 {
            row = row.child(div().flex_1());
        }
        grid = grid.child(row);
    }
    grid.into_any_element()
}

/// 常用系统 DPI 缩放百分比档位。
const DISPLAY_SCALE_STEPS: [u16; 5] = [100, 125, 150, 175, 200];
/// 展开后的高分屏 DPI 缩放档位。
const EXTRA_SCALE_STEPS: [u16; 3] = [225, 250, 300];

/// 渲染「系统缩放 (DPI)」分段选择与高分扩展缩放卡片。
pub(super) fn render_scale_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let current_scale = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first())
        .map(|d| {
            if d.dpi_scale_percent > 0 {
                d.dpi_scale_percent
            } else {
                d.scale_percent
            }
        })
        .unwrap_or(100);
    let scale_cap = view.feature_capability(SessionFeature::DisplayScaleSwitch);
    let disabled_reason = scale_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "The remote does not support adjusting the system scaling".to_owned());

    let mut trough = apple_segmented_trough(theme);
    for pct in DISPLAY_SCALE_STEPS {
        let reason = disabled_reason.clone();
        trough = trough.child(apple_segment_item(
            SharedString::from(format!("cc-scale-{pct}")),
            format!("{pct}%"),
            current_scale == pct,
            !scale_cap.enabled,
            theme,
            cx.listener(move |view, _, window, cx| {
                if scale_cap.enabled {
                    view.apply_remote_display_scale(active_id, pct, cx);
                    view.close_control_center_with_focus(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
                }
            }),
        ));
    }

    let is_high_dpi_active = EXTRA_SCALE_STEPS.contains(&current_scale);
    let extra_expanded = is_high_dpi_active || view.control_center.show_more_scales;

    apple_group_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(apple_section_header(
                    theme,
                    "System scaling (DPI)",
                    Some(SharedString::from(format!("{current_scale}%"))),
                ))
                .when(scale_cap.enabled, |hdr| {
                    if is_high_dpi_active {
                        hdr.child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .text_size(px(10.5))
                                .text_color(theme.subtle)
                                .child("High scaling"),
                        )
                    } else {
                        hdr.child(
                            div()
                                .id("cc-scale-more-toggle")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .text_size(px(10.5))
                                .text_color(theme.accent)
                                .hover(move |s| s.bg(theme.hover))
                                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.control_center.show_more_scales =
                                        !view.control_center.show_more_scales;
                                    cx.notify();
                                }))
                                .child(if view.control_center.show_more_scales {
                                    "Collapse"
                                } else {
                                    "More"
                                }),
                        )
                    }
                }),
        )
        .child(trough)
        .when(extra_expanded && scale_cap.enabled, |card| {
            let mut extra_trough = apple_segmented_trough(theme);
            for pct in EXTRA_SCALE_STEPS {
                extra_trough = extra_trough.child(apple_segment_item(
                    SharedString::from(format!("cc-scale-extra-{pct}")),
                    format!("{pct}%"),
                    current_scale == pct,
                    false,
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        view.apply_remote_display_scale(active_id, pct, cx);
                        view.close_control_center_with_focus(window, cx);
                    }),
                ));
            }
            card.child(extra_trough)
        })
        .into_any_element()
}

/// 渲染「虚拟显示器」卡片（独占虚拟屏切换/退出 + 关闭扩展虚拟屏，支持降级兜底恢复物理屏）。
pub(super) fn render_virtual_display_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let footer = resolve_virtual_display_footer_actions(&view.snapshot.displays);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let local_spec = view.local_display_spec;
    let can_restore = can_restore_physical_displays(vd_cap.enabled, has_virtual);
    let disabled_reason = vd_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "The remote has no virtual display driver installed. Install it with one click in “Settings → Drivers” on the host".to_owned());

    let mut card = apple_group_card(theme).child(apple_section_header(
        theme,
        "Virtual display",
        (!vd_cap.enabled).then(|| SharedString::from(vd_cap.badge_or_default())),
    ));

    let mut actions = div().flex().items_center().gap(px(6.0));
    if footer.in_super_screen {
        let reason = disabled_reason.clone();
        actions = actions.child(div().flex_1().child(apple_action_button(
            "cc-vd-exit-exclusive",
            Some(IconName::Monitor),
            "Exit dedicated virtual display",
            false,
            !can_restore,
            theme,
            cx.listener(move |view, _, window, cx| {
                if can_restore {
                    view.restore_physical_displays(window, cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
                }
            }),
        )));
    } else {
        let vd_spec = VirtualDisplaySpec::super_screen(
            local_spec.width,
            local_spec.height,
            local_spec.refresh_hz,
        );
        let reason = disabled_reason;
        actions = actions.child(div().flex_1().child(apple_action_button(
            "cc-vd-enter-exclusive",
            Some(IconName::Sparkles),
            "Switch to dedicated virtual display",
            false,
            !vd_cap.enabled,
            theme,
            cx.listener(move |view, _, window, cx| {
                if vd_cap.enabled {
                    view.request_virtual_display(vd_spec, None, Some(window), cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
                }
            }),
        )));
        if footer.show_close_extend_virtual {
            actions = actions.child(div().flex_1().child(apple_action_button(
                "cc-vd-close-extend",
                Some(IconName::X),
                "Close extended virtual display",
                false,
                !can_restore,
                theme,
                cx.listener(move |view, _, window, cx| {
                    if can_restore {
                        view.restore_physical_displays(window, cx);
                    }
                }),
            )));
        }
    }

    card = card.child(actions);
    card.into_any_element()
}

/// 渲染「窗口与缩放」卡片（适应窗口 / 1:1 原始像素 + 窗口置顶 + 紧凑小窗 + 小窗不透明度）。
pub(super) fn render_window_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let current_opacity_pct = (view.window_opacity * 100.0).round() as u8;
    let mut opacity_trough = apple_segmented_trough(theme);
    for pct in MINI_OPACITY_STEPS {
        let target = f32::from(pct) / 100.0;
        opacity_trough = opacity_trough.child(apple_segment_item(
            SharedString::from(format!("cc-win-op-{pct}")),
            format!("{pct}%"),
            current_opacity_pct == pct,
            false,
            theme,
            cx.listener(move |view, _, _, cx| {
                view.set_window_opacity(target, cx);
            }),
        ));
    }

    apple_group_card(theme)
        .child(apple_section_header(theme, "Window & scaling", None))
        .child(
            apple_segmented_trough(theme)
                .child(apple_segment_item(
                    "cc-win-fit",
                    "Fit window",
                    view.scale_mode == ScaleMode::Fit,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.set_scale_mode(ScaleMode::Fit, Some(window), cx);
                    }),
                ))
                .child(apple_segment_item(
                    "cc-win-native",
                    "1:1 original pixels",
                    view.scale_mode == ScaleMode::NativeOneToOne,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.set_scale_mode(ScaleMode::NativeOneToOne, Some(window), cx);
                    }),
                )),
        )
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-win-top",
                label: SharedString::from("Always on top"),
                subtitle: None,
                checked: view.always_on_top,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_always_on_top(cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-win-mini",
                label: SharedString::from("Compact mini window"),
                subtitle: Some(SharedString::from(
                    "Floating mini window mode for watching and operating side by side",
                )),
                checked: view.mini_window_mode,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_mini_window_mode(window, cx);
            }),
            None,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .pt(px(2.0))
                .child(apple_section_header(
                    theme,
                    "Mini window opacity",
                    Some(SharedString::from(format!("{current_opacity_pct}%"))),
                ))
                .child(opacity_trough),
        )
        .into_any_element()
}
