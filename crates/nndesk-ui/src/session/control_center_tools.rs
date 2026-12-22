//! 控制中心「工具」分页：2×2 常用工具快捷磁贴（文件传输 / 远程终端 / 端口映射 / 截取画面）、
//! 操控与外设（观看模式 / 游戏锁鼠 / 双向剪贴板 / 透传系统快捷键 / 光标模式三段直选 / 快捷键设置）、
//! 调试诊断与独立危险电源维护区（重启远端 / 关闭远端）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, assets::IconName, component::Icon, div,
    prelude::*, px,
};
use nndesk_application::{IdrReason, RemotePowerAction};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{
            AppleSwitchRowSpec, AppleToolTileSpec, apple_action_button, apple_group_card,
            apple_section_header, apple_segment_item, apple_segmented_trough, apple_switch_row,
            apple_tool_tile,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::ThemeTokens,
};

/// 渲染控制中心「工具」分页。
pub(crate) fn render_tools_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(render_quick_tools_grid(view, theme, cx))
        .child(render_peripherals_card(view, theme, cx))
        .child(render_debug_and_power_card(view, theme, cx))
        .into_any_element()
}

/// 渲染 2×2 常用工具快捷磁贴网格（文件传输 / 远程终端 / 端口映射 / 截取画面）。
fn render_quick_tools_grid(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let term_cap = view.feature_capability(SessionFeature::RemoteTerminal);
    let term_reason = term_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "The host does not support the remote terminal yet".to_owned());
    let term_tip = SharedString::from(term_reason.clone());
    let term_sc = format_local_shortcut(LocalShortcutAction::OpenRemoteTerminal);

    apple_group_card(theme)
        .child(apple_section_header(theme, "Common tools", None))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-files",
                        icon: IconName::FolderOpen,
                        label: "File transfer",
                        shortcut: None,
                        active: false,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(
                        |view, _, window, cx| match view.bridge.open_file_transfer() {
                            Ok(()) => {
                                view.close_control_center(cx);
                                view.reset_os_input_hooks();
                                view.show_banner_note("Opened the file transfer window", cx);
                            }
                            Err(err) => {
                                view.close_control_center_with_focus(window, cx);
                                view.show_error_banner(err, cx);
                            }
                        },
                    ),
                ))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-terminal",
                        icon: IconName::SquareTerminal,
                        label: "Remote terminal",
                        shortcut: Some(term_sc),
                        active: false,
                        disabled: !term_cap.enabled,
                        disabled_tip: Some(term_tip),
                    },
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        if term_cap.enabled {
                            view.open_remote_terminal_window(Some(window), cx);
                        } else {
                            view.show_banner_with_tone(BannerTone::Info, term_reason.clone(), cx);
                        }
                    }),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-port-forward",
                        icon: IconName::Network,
                        label: "Port forwarding",
                        shortcut: None,
                        active: view.port_forward_modal_open,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_session_port_forward_modal(window, cx);
                    }),
                ))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-screenshot",
                        icon: IconName::Image,
                        label: "Capture screenshot",
                        shortcut: None,
                        active: false,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.capture_screenshot() {
                            Ok(msg) => view.show_banner_note(msg, cx),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                )),
        )
        .into_any_element()
}

/// 渲染「操控与外设」卡片（观看模式 / 相对锁鼠 / 高刷游戏模式 / 双向剪贴板 / 透传系统快捷键 / 光标模式三段 / 快捷键设置）。
fn render_peripherals_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let profile = &view.snapshot.profile;
    let is_view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
    let game_locked = profile.cursor_mode == CursorMode::GameRelativeLocked;
    let clip_cap = view.feature_capability(SessionFeature::Clipboard);
    let clip_reason = clip_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "The remote has not enabled clipboard sync".to_owned());
    let syskeys_supported = cfg!(windows);
    let active_mouse_mode = if game_locked {
        view.preferred_desktop_cursor_mode
    } else {
        profile.cursor_mode
    };

    // 当用户请求本地光标但被控端仅支持画面内嵌光标时，表面简洁的非侵入式中文状态提示。
    let cursor_fallback_note = crate::session::cursor_presentation::format_cursor_fallback_note(
        active_mouse_mode,
        view.cursor_snapshot.fallback_reason,
        view.cursor_snapshot.capture_mode,
    );

    let mouse_trough = apple_segmented_trough(theme)
        .child(apple_segment_item(
            "cc-mouse-auto",
            "Auto",
            active_mouse_mode == CursorMode::Smart,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::Smart, Some(window), cx);
            }),
        ))
        .child(apple_segment_item(
            "cc-mouse-remote",
            "Remote cursor",
            active_mouse_mode == CursorMode::RemoteRendered,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::RemoteRendered, Some(window), cx);
            }),
        ))
        .child(apple_segment_item(
            "cc-mouse-local",
            "Local cursor",
            matches!(
                active_mouse_mode,
                CursorMode::DesktopLocal | CursorMode::GameRelativeLocked
            ),
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::DesktopLocal, Some(window), cx);
            }),
        ));

    apple_group_card(theme)
        .child(apple_section_header(theme, "Control & peripherals", None))
        .when_some(cursor_fallback_note, |card, note| {
            card.child(
                div()
                    .px(px(12.0))
                    .pb(px(6.0))
                    .text_size(px(11.0))
                    .text_color(theme.muted)
                    .child(SharedString::from(note)),
            )
        })
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-viewonly",
                label: SharedString::from("Read-only view mode"),
                subtitle: Some(SharedString::from(format!(
                    "Blocks remote keyboard and mouse input · {}",
                    format_local_shortcut(LocalShortcutAction::ToggleViewOnly)
                ))),
                checked: is_view_only,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_view_only_mode(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-game-lock",
                label: SharedString::from("Relative mouse lock for games"),
                subtitle: Some(SharedString::from(format!(
                    "Relative movement for first-person views · {}",
                    format_local_shortcut(LocalShortcutAction::ToggleCursorMode)
                ))),
                checked: game_locked,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_game_pointer_lock(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-game-mode",
                label: SharedString::from("High refresh game mode"),
                subtitle: Some(SharedString::from("Switch to 144 fps with low-latency mouse lock in one click")),
                checked: view.game_mode_active,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_game_mode(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-clipboard",
                label: SharedString::from("Two-way clipboard"),
                subtitle: None,
                checked: profile.clipboard_sync,
                disabled: !clip_cap.enabled,
                disabled_badge: (!clip_cap.enabled).then(|| clip_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.clipboard_sync = *checked;
                view.apply_profile_with_note(
                    next,
                    if *checked {
                        "Two-way clipboard on"
                    } else {
                        "Two-way clipboard off"
                    },
                    cx,
                );
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, clip_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-syskeys",
                label: SharedString::from("Pass through system shortcuts"),
                subtitle: Some(SharedString::from(if syskeys_supported {
                    "Sends combinations such as Win / Alt+Tab directly to the remote"
                } else {
                    "Only Windows controllers support low-level capture of system shortcuts"
                })),
                checked: syskeys_supported && view.capture_system_combos,
                disabled: !syskeys_supported,
                disabled_badge: (!syskeys_supported).then_some("Windows only"),
            },
            theme,
            cx.listener(|view, _, window, cx| {
                if cfg!(windows) {
                    view.toggle_capture_system_combos(Some(window), cx);
                }
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    "This controller operating system does not support capturing global system key combinations yet",
                    cx,
                );
            }))),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .pt(px(2.0))
                .child(apple_section_header(theme, "Mouse rendering mode", None))
                .child(mouse_trough),
        )
        .child(
            div()
                .id("cc-tool-shortcut-settings")
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(theme.foreground)
                .hover(move |s| s.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_shortcut_settings_from_menu(window, cx);
                }))
                .child("Shortcut settings…")
                .child(
                    Icon::new(IconName::ChevronRight)
                        .size(px(13.0))
                        .text_color(theme.subtle),
                ),
        )
        .into_any_element()
}

/// 渲染「调试与电源」卡片（性能监控浮窗 / 隐藏全屏顶部提示条 / 刷新画面 / 导出诊断日志 + 独立分隔危险电源操作）。
fn render_debug_and_power_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let hud_sc = format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud);
    let strip_sc = format_local_shortcut(LocalShortcutAction::ToggleHideFullscreenStrip);
    let strip_hidden = view.fullscreen_hud.is_trigger_strip_hidden();

    apple_group_card(theme)
        .child(apple_section_header(theme, "Debugging & power", None))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-debug-hud",
                label: SharedString::from("Performance overlay"),
                subtitle: Some(SharedString::from(format!("Shortcut {hud_sc}"))),
                checked: view.hud_visible,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_telemetry_hud(cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-debug-hide-fs-strip",
                label: SharedString::from("Hide the full-screen top bar"),
                subtitle: Some(SharedString::from(format!("Shortcut {strip_sc}"))),
                checked: strip_hidden,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_hide_fullscreen_strip(cx);
            }),
            None,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .pt(px(2.0))
                .child(div().flex_1().child(apple_action_button(
                    "cc-debug-refresh-idr",
                    Some(IconName::RefreshCw),
                    "Refresh view",
                    false,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.request_idr(IdrReason::ManualRefresh) {
                            Ok(()) => view.show_banner_note(
                                "Requested a refreshed key frame from the remote",
                                cx,
                            ),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                )))
                .child(div().flex_1().child(apple_action_button(
                    "cc-debug-export-diag",
                    Some(IconName::FileText),
                    "Export diagnostic logs",
                    false,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.export_diagnostics() {
                            Ok(msg) => view.show_banner_note(msg, cx),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                ))),
        )
        .child(
            div()
                .pt(px(8.0))
                .mt(px(2.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(div().flex_1().child(apple_action_button(
                    "cc-power-restart",
                    Some(IconName::RotateCw),
                    "Restart remote…",
                    true,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_power_confirm(RemotePowerAction::Restart, window, cx);
                    }),
                )))
                .child(div().flex_1().child(apple_action_button(
                    "cc-power-shutdown",
                    Some(IconName::Power),
                    "Shut down remote…",
                    true,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_power_confirm(RemotePowerAction::Shutdown, window, cx);
                    }),
                ))),
        )
        .into_any_element()
}
