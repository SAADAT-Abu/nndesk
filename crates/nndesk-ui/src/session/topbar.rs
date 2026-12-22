//! 远程桌面会话窗口 `36px` 超薄多 Tab 顶栏：
//! - 左侧纯粹聚焦「设备与屏幕」：`[2B 图标]` → `[设备名]` → `[多屏页签簇 + [+][▾]]` → 拖动区；
//! - 右侧统一编排「遥测与状态 → 快捷操作 → 安全防护 → 控制中心 → 窗口控制」：
//!   `[信号格 + 计时器]` `[🔗 N / 观看模式]` `[还原(小窗)]` `[🎙]` `[🔊]` `[🛡 安全防护]` `[控制中心]` + 窗口三键；
//! - 520×340 紧凑小窗自动收紧右侧宽度预算（隐藏控制中心文字与冗余计时、紧凑排列图标），确保左侧页签与 `[+][▾]` 零裁切。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, SharedString, Window,
    anchored,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, DeviceOs};

use crate::{
    session::{
        DEFERRED_PRIORITY_TOPBAR_POPOVER, RemoteSessionView, TopbarPopover,
        capabilities::SessionFeature,
        capture_policy::can_open_session_topbar_popovers,
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
        network_popover::{render_network_stats_popover, render_signal_indicator_trigger},
        security_popover::{render_security_popover, render_security_status_trigger},
        topbar_tabs::render_display_tabs_cluster,
    },
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, native_window_controls, session_topbar_budget, soft_tag,
            titlebar_separator, visible_window_control_count,
        },
    },
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

pub use crate::session::{
    topbar_popovers::{
        TopbarMicButtonState, TopbarMicClickAction, render_audio_toggle_button,
        render_display_picker_popover, render_mic_toggle_button, resolve_topbar_mic_button_state,
    },
    topbar_tabs::{
        ResolvedDisplayLabel, display_tab_label, effective_display_tabs,
        find_next_available_virtual_slot, format_display_tab_title, is_exclusive_virtual_display,
        reconcile_virtual_display_slots, resolve_display_labels,
    },
};

/// 顶栏在不同窗口宽度与紧凑小窗模式（520×340）下的自适应布局决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopbarLayoutPolicy {
    pub compact_bar: bool,
    pub show_mini_restore_button: bool,
    pub show_elapsed_timer: bool,
    pub show_device_name: bool,
    pub show_security_trigger: bool,
    pub show_control_center_label: bool,
    pub show_signal_indicator: bool,
}

/// 根据当前窗口逻辑像素宽度与 `mini_window_mode` 计算顶栏自适应可见性：
/// - 安全盾牌固定在右侧紧邻控制中心，即便在 `520×340` 小窗中也保持可见；
/// - `mini_window_mode` 下隐藏设备名、非关键计时文本与 `[控制中心]` 文字标签（保留图标 + Tooltip），
///   紧凑排列 `[还原]` `[🎙]` `[🔊]` `[🛡]` `[控制中心图标]`，保证左侧显示器页签与 `[+][▾]` 完整可见、零裁切。
pub fn compute_topbar_layout_policy(
    viewport_width_px: f32,
    mini_window_mode: bool,
) -> TopbarLayoutPolicy {
    let compact_bar = mini_window_mode || viewport_width_px < 760.0;
    TopbarLayoutPolicy {
        compact_bar,
        show_mini_restore_button: mini_window_mode,
        show_elapsed_timer: !compact_bar,
        show_device_name: !mini_window_mode && viewport_width_px >= 640.0,
        show_security_trigger: true,
        show_control_center_label: !mini_window_mode && viewport_width_px >= 680.0,
        show_signal_indicator: !mini_window_mode || viewport_width_px >= 500.0,
    }
}

/// 估算在给定窗口宽度、平台与系统控制键尺寸下，左侧显示器页签槽（页签 + `[+][▾]` + 拖动区）可获得的精确逻辑像素宽度，
/// 供外置回归测试校验 `520px` 宽 Windows 小窗下左侧页签与 `[+][▾]` 零裁切预算。
pub fn estimate_topbar_left_tabs_budget_px(
    viewport_width_px: f32,
    mini_window_mode: bool,
    os: DeviceOs,
    window_control_width_px: f32,
    control_button_count: usize,
) -> f32 {
    let policy = compute_topbar_layout_policy(viewport_width_px, mini_window_mode);
    let budget = session_topbar_budget(os, window_control_width_px, control_button_count);
    let left_gap = if mini_window_mode { 4.0 } else { 6.0 };
    let mut left_fixed = budget.left_inset_px + 20.0 + left_gap;
    if policy.show_device_name {
        left_fixed += if policy.compact_bar { 76.0 } else { 120.0 } + left_gap;
    }

    let right_gap = if mini_window_mode { 2.0 } else { 4.0 };
    let icon_btn_w = if policy.compact_bar { 26.0 } else { 28.0 };
    let mut right_items_w = 0.0_f32;
    let mut item_count = 0usize;

    let mut add_item = |w: f32| {
        if item_count > 0 {
            right_items_w += right_gap;
        }
        right_items_w += w;
        item_count += 1;
    };

    if policy.show_signal_indicator {
        add_item(if policy.show_elapsed_timer {
            88.0
        } else {
            24.0
        });
    }
    if policy.show_mini_restore_button {
        add_item(52.0);
    }
    // [🎙] + [🔊]
    add_item(icon_btn_w);
    add_item(icon_btn_w);
    if policy.show_security_trigger {
        add_item(icon_btn_w);
    }
    // [控制中心]
    add_item(if policy.show_control_center_label {
        84.0
    } else {
        icon_btn_w
    });

    let win_ctrl_total = if budget.show_right_window_controls {
        budget.right_controls_width_px + 9.0
    } else {
        budget.right_edge_padding_px
    };

    (viewport_width_px - left_fixed - right_items_w - win_ctrl_total).max(0.0)
}

/// 在顶栏拖动区按下时收起互斥弹层并归还画布捕获与焦点，保证品牌区、空白、边距与控件间隙均可优雅收起弹层。
fn dismiss_topbar_popover_on_drag(
    view: &mut RemoteSessionView,
    _event: &MouseDownEvent,
    window: &mut Window,
    cx: &mut Context<RemoteSessionView>,
) {
    view.active_topbar_popover = None;
    view.restore_canvas_capture_state(window, cx);
}

/// 渲染 `36px` 超薄远程会话顶栏，让 95% 以上窗口面积留给远端画面：
/// 整条顶栏作为外层 `WindowDragRegion`，所有非按钮像素（含红绿灯避让区、页签间隙与右侧按钮间隙）可拖，
/// 可交互触发器与页签各自精确 `.occlude()`，避免邻接空白形成拖动死区。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let height = theme.metrics.session_topbar_height;
    let budget = session_topbar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );
    let elapsed_text = view.formatted_elapsed();
    let active_pf_count = view.bridge.active_port_forward_count();
    let audio_enabled = view.snapshot.profile.audio_enabled && view.audio_volume > 0.0;
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let control_ack = view.control_ack_snapshot();
    let mic_enabled = control_ack.mic_passthrough_enabled;
    let voice_intercom_enabled = control_ack.voice_intercom_enabled;
    let mic_pending = control_ack.pending_mic_passthrough.is_some()
        || control_ack.pending_voice_intercom.is_some();
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let intercom_cap = view.feature_capability(SessionFeature::VoiceIntercom);
    let mic_button_state = resolve_topbar_mic_button_state(
        mic_cap.enabled,
        mic_cap.disabled_reason.as_deref(),
        intercom_cap.enabled,
        intercom_cap.disabled_reason.as_deref(),
        mic_enabled,
        voice_intercom_enabled,
        mic_pending,
    );
    let popovers_allowed = can_open_session_topbar_popovers(view.snapshot.phase);
    let cc_open = popovers_allowed && view.control_center.open;
    // 仅真正的全窗阻断层（控制中心或模态弹框）禁用拖动；顶栏互斥弹层由按下回调收起。
    let overlay_blocked = view.control_center.open || view.has_modal_dialog();
    let popover_open = view.active_topbar_popover.is_some();
    let security_open =
        popovers_allowed && view.active_topbar_popover == Some(TopbarPopover::Security);
    let network_open =
        popovers_allowed && view.active_topbar_popover == Some(TopbarPopover::NetworkStats);
    let view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
    let layout_policy = compute_topbar_layout_policy(
        f32::from(window.viewport_size().width),
        view.mini_window_mode,
    );
    let compact_bar = layout_policy.compact_bar;
    let brand_gap = if view.mini_window_mode {
        theme.metrics.gap_sm * (2.0 / 3.0)
    } else {
        theme.metrics.gap_sm
    };
    let btn_w = px(if compact_bar { 26.0 } else { 28.0 });
    let cc_shortcut = format_local_shortcut(LocalShortcutAction::ToggleControlCenter);

    WindowDragRegion::new("session-topbar")
        .overlay_blocked(overlay_blocked)
        .when(popover_open, |region| {
            region.on_press(cx.listener(dismiss_topbar_popover_on_drag))
        })
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.sidebar)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        // 左侧纯粹聚焦「设备与屏幕」：2B 图标 → 设备名 → 多屏页签簇 + [+][▾] → 窗口拖动区
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .h_full()
                .child(
                    div()
                        .id("session-topbar-brand-drag")
                        .flex()
                        .items_center()
                        .h_full()
                        .flex_shrink_0()
                        .gap(brand_gap)
                        // 将原外层间隙合并进品牌区右内边距，扩大 520px 迷你窗可拖命中区。
                        .pr(brand_gap)
                        .child(brand_mark(20.0))
                        .when(layout_policy.show_device_name, |brand_drag| {
                            brand_drag.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .max_w(px(if compact_bar { 76.0 } else { 120.0 }))
                                    .child(view.device_name.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .id("session-topbar-display-tabs-slot")
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .h_full()
                        .flex()
                        .items_center()
                        .child(render_display_tabs_cluster(
                            view,
                            compact_bar,
                            theme,
                            window,
                            cx,
                        ))
                        .child(
                            div()
                                .id("session-topbar-drag-space")
                                .flex_1()
                                .min_w(px(if compact_bar { 4.0 } else { 14.0 }))
                                .h_full(),
                        ),
                ),
        )
        // 右侧统一编排：遥测与状态 → 快捷操作 → 安全防护 → 控制面板 → 窗口控制
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(if view.mini_window_mode { 2.0 } else { 4.0 }))
                // 1. 信号格 + 计时器胶囊（点击展开 Anchor::TopRight 链路与性能详情浮层）
                .when(layout_policy.show_signal_indicator, |right| {
                    right.child(
                        div()
                            .relative()
                            .flex_shrink_0()
                            .child(render_signal_indicator_trigger(
                                &view.snapshot.telemetry,
                                elapsed_text,
                                layout_policy.show_elapsed_timer,
                                network_open,
                                !popovers_allowed,
                                theme,
                                cx,
                            ))
                            .when(network_open, |anchor_host| {
                                anchor_host.child(
                                    div().absolute().top_full().right_0().child(
                                        deferred(
                                            anchored()
                                                .anchor(Anchor::TopRight)
                                                .snap_to_window_with_margin(px(8.0))
                                                .child(render_network_stats_popover(
                                                    view, theme, window, cx,
                                                )),
                                        )
                                        .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                                    ),
                                )
                            }),
                    )
                })
                // 2. 按需呈现：端口映射活跃角标 / 只读观看模式徽章
                .when(active_pf_count > 0 && !view.mini_window_mode, |right| {
                    let pf_tip = SharedString::from(if popovers_allowed {
                        format!(
                            "{active_pf_count} active port forwarding tunnels (click to manage)"
                        )
                    } else {
                        "The session has ended, so port forwarding management cannot be opened"
                            .to_owned()
                    });
                    right.child(
                        div()
                            .id("session-topbar-pf-badge")
                            .titlebar_occlude()
                            .h(px(20.0))
                            .px(px(6.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .when(popovers_allowed, |badge| {
                                badge.cursor_pointer().hover(move |s| s.bg(theme.selected))
                            })
                            .when(!popovers_allowed, |badge| badge.opacity(0.45))
                            .tooltip(move |w, cx| Tooltip::new(pf_tip.clone()).build(w, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .when(popovers_allowed, |badge| {
                                badge.on_click(cx.listener(|view, _, window, cx| {
                                    view.open_session_port_forward_modal(window, cx);
                                    cx.stop_propagation();
                                }))
                            })
                            .child(Icon::new(IconName::Link).size(px(11.0)))
                            .child(format!("{active_pf_count}")),
                    )
                })
                .when(view_only && !view.mini_window_mode, |right| {
                    right.child(soft_tag(theme, "View only"))
                })
                // 3. 紧凑小窗一键「还原」按钮
                .when(layout_policy.show_mini_restore_button, |right| {
                    right.child(
                        div()
                            .id("session-mini-restore-btn")
                            .titlebar_occlude()
                            .h(px(24.0))
                            .px(px(6.0))
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .cursor_pointer()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.accent)
                            .hover(move |style| style.bg(theme.selected))
                            .tooltip(|w, cx| {
                                Tooltip::new(
                                    "Exit the compact mini window and restore the window size",
                                )
                                .build(w, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.toggle_mini_window_mode(window, cx);
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::Maximize2).size(px(12.0)))
                            .child("Restore"),
                    )
                })
                // 4. [🎙 麦克风] + [🔊 本地静音]
                .child(render_mic_toggle_button(
                    mic_button_state,
                    compact_bar,
                    theme,
                    cx,
                ))
                .child(render_audio_toggle_button(
                    audio_cap.enabled,
                    audio_cap.disabled_reason,
                    audio_enabled,
                    btn_w,
                    theme,
                    cx,
                ))
                // 5. [🛡 安全防护盾牌]（紧邻控制中心，Anchor::TopRight 右缘对齐）
                .when(layout_policy.show_security_trigger, |right| {
                    right.child(
                        div()
                            .relative()
                            .flex_shrink_0()
                            .child(render_security_status_trigger(
                                view,
                                security_open,
                                compact_bar,
                                theme,
                                cx,
                            ))
                            .when(security_open, |anchor_host| {
                                anchor_host.child(
                                    div().absolute().top_full().right_0().child(
                                        deferred(
                                            anchored()
                                                .anchor(Anchor::TopRight)
                                                .snap_to_window_with_margin(px(8.0))
                                                .child(render_security_popover(
                                                    view, theme, window, cx,
                                                )),
                                        )
                                        .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                                    ),
                                )
                            }),
                    )
                })
                // 6. [控制中心] 按钮（紧凑小窗下仅显示图标 + Tooltip；会话终态禁用防叠层）
                .child({
                    let show_label = layout_policy.show_control_center_label;
                    let cc_tip = SharedString::from(if popovers_allowed {
                        format!("Control center ({cc_shortcut})")
                    } else {
                        "The session has ended; reconnect to open the control center".to_owned()
                    });
                    div()
                        .id("session-control-center-trigger")
                        .titlebar_occlude()
                        .h(px(26.0))
                        .when(!show_label, |btn| btn.w(btn_w).justify_center())
                        .when(show_label, |btn| btn.px(px(9.0)).gap(px(5.0)))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if cc_open {
                            theme.border_strong
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .bg(if cc_open {
                            theme.selected
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .when(popovers_allowed, |btn| {
                            btn.cursor_pointer().hover(move |style| {
                                style.bg(theme.hover).border_color(theme.border)
                            })
                        })
                        .when(!popovers_allowed, |btn| {
                            btn.opacity(0.45).cursor_not_allowed()
                        })
                        .when(!cc_open, |btn| {
                            btn.tooltip(move |w, cx| Tooltip::new(cc_tip.clone()).build(w, cx))
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            if popovers_allowed {
                                view.toggle_control_center(Some(window), cx);
                            }
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::SlidersHorizontal).size(px(14.0)))
                        .when(show_label, |btn| btn.child("Control center"))
                })
                // 7. 细竖线 + 原生窗口三键
                .when(budget.show_right_window_controls, |right| {
                    right
                        .child(titlebar_separator(theme))
                        .child(native_window_controls(
                            "session-win-ctrl",
                            height,
                            window,
                            theme,
                        ))
                }),
        )
        .into_any_element()
}
