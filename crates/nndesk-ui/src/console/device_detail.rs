//! 设备详情页主视图（Apple HIG 原生工作台美学）：
//! - 顶部设备指挥卡 + 模块化 2×2 快捷工具网格（`device_hero.rs` / `device_hero_preview.rs`）；
//! - 紧凑水平常用应用微卡片区（`quick_apps.rs`）；
//! - 弹出菜单打开时在视口内挂载透明 `.occlude()` 拦截层，点击空白处安全关闭且绝不穿透触发主操作。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, assets::IconName, div, prelude::*, px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{DeviceId, DeviceStatus};

use crate::{
    console::{
        MainConsoleView, NoticeKind, device_hero::render_hero_card, modals::ConsoleModal,
        quick_apps::render_quick_apps_section,
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::empty_state,
    },
};

/// 渲染单台选中设备的原生工作台主内容区，并在上下文菜单展开时挂载防穿透拦截层。
pub fn render_device_detail(
    view: &mut MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if let Some(device) = view.devices.iter().find(|item| item.id == device_id) {
        let paths = device
            .quick_apps_for_mode(device.last_app_tab)
            .map(|app| app.executable_path.clone())
            .collect();
        view.request_icons(device_id, paths, cx);
    }
    let Some(device) = view.devices.iter().find(|item| item.id == device_id) else {
        return div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(theme.metrics.main_padding_x)
            .py(theme.metrics.main_padding_y)
            .bg(theme.background)
            .child(empty_state(
                theme,
                IconName::Monitor,
                "尚未选择设备",
                Some(SharedString::from(
                    "请在左侧选择一台已配对设备，或前往“快速连接”通过 P2P 票据直连",
                )),
            ))
            .into_any_element();
    };

    let online = device.status == DeviceStatus::Online;
    let active_sessions = view.bridge.active_session_count(&device.id);
    let default_profile = device.default_profile.clone();
    let any_popover_open = view.device_menu_open || view.more_actions_open;

    div()
        .id("console-pane-device-detail-host")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.background)
        .child(
            div()
                .id("console-pane-device-detail")
                .size_full()
                .overflow_y_scroll()
                .px(theme.metrics.main_padding_x)
                .py(theme.metrics.main_padding_y)
                .flex()
                .flex_col()
                .gap(px(22.0))
                .child(render_hero_card(
                    view,
                    device,
                    online,
                    active_sessions,
                    default_profile,
                    theme,
                    cx,
                ))
                .child(render_quick_apps_section(view, device, theme, cx)),
        )
        .when(any_popover_open, |host| {
            // 透明全屏拦截层位于 deferred(priority=1) 弹出菜单之下、正文工作台之上，
            // 点击空白处安全收起菜单且彻底阻断事件穿透到底层主按钮或卡片。
            host.child(
                div()
                    .id("device-detail-popover-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.device_menu_open = false;
                        view.more_actions_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    })),
            )
        })
        .into_any_element()
}

/// 渲染设备指挥卡右上角 `⋮` 按钮的干净三项上下文菜单（`刷新状态` / `重命名` / `删除设备`）。
pub(crate) fn render_device_context_menu(
    device_id: DeviceId,
    device_name: String,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let delete_disabled = active_sessions > 0;
    let rename_name = device_name.clone();

    div()
        .id("device-context-menu-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(176.0))
                .child(
                    menu_item_row(
                        "dev-menu-refresh",
                        theme,
                        IconName::RefreshCw,
                        "刷新状态",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.device_menu_open = false;
                        view.refresh_snapshots(cx);
                        view.show_notice(NoticeKind::Info, "已刷新设备与局域网状态", cx);
                    })),
                )
                .child(
                    menu_item_row(
                        "dev-menu-rename",
                        theme,
                        IconName::Pencil,
                        "重命名",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.device_menu_open = false;
                        view.open_rename_modal(device_id, &rename_name, window, cx);
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "dev-menu-remove",
                        theme,
                        IconName::Trash,
                        if delete_disabled {
                            "删除设备（远控中）"
                        } else {
                            "删除设备"
                        },
                        None,
                        false,
                        !delete_disabled,
                    )
                    .when(delete_disabled, |row| row.opacity(0.45))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.device_menu_open = false;
                        if delete_disabled {
                            view.show_notice(
                                NoticeKind::Info,
                                "该设备正在远控中，请先断开远控后再删除",
                                cx,
                            );
                        } else {
                            view.open_confirm_modal(
                                ConsoleModal::ConfirmDeleteDevice {
                                    device_id,
                                    device_name: device_name.clone(),
                                },
                                window,
                                cx,
                            );
                        }
                    })),
                ),
        )
        .into_any_element()
}

/// 渲染「电源与运维」工具卡弹出菜单：局域网唤醒 (WoL)、重启远端设备、关闭远端设备（在线时均经二次确认弹层）。
pub(crate) fn render_more_actions_popover(
    device_id: DeviceId,
    device_name: String,
    remote_reachable: bool,
    has_wol: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let restart_name = device_name.clone();

    div()
        .id("hero-more-menu-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(200.0))
                .child(
                    menu_item_row(
                        "hero-more-wol",
                        theme,
                        IconName::Wifi,
                        "局域网唤醒 (WoL)",
                        None,
                        false,
                        false,
                    )
                    .when(!has_wol, |row| row.opacity(0.45))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        if !has_wol {
                            view.show_notice(
                                NoticeKind::Info,
                                "该设备尚未配置 Wake-on-LAN MAC 地址",
                                cx,
                            );
                            return;
                        }
                        match view.bridge.wake_device(device_id) {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Success, "已发送局域网唤醒魔术包", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "hero-more-restart",
                        theme,
                        IconName::RotateCw,
                        "重启远端设备…",
                        None,
                        false,
                        remote_reachable,
                    )
                    .when(!remote_reachable, |row| row.opacity(0.45))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.more_actions_open = false;
                        if !remote_reachable {
                            view.show_notice(
                                NoticeKind::Info,
                                "设备当前离线，无法下发远程重启指令",
                                cx,
                            );
                            return;
                        }
                        view.open_confirm_modal(
                            ConsoleModal::ConfirmPowerAction {
                                device_id,
                                device_name: restart_name.clone(),
                                action: RemotePowerAction::Restart,
                            },
                            window,
                            cx,
                        );
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-shutdown",
                        theme,
                        IconName::Power,
                        "关闭远端设备…",
                        None,
                        false,
                        remote_reachable,
                    )
                    .when(!remote_reachable, |row| row.opacity(0.45))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.more_actions_open = false;
                        if !remote_reachable {
                            view.show_notice(
                                NoticeKind::Info,
                                "设备当前离线，无法下发远程关机指令",
                                cx,
                            );
                            return;
                        }
                        view.open_confirm_modal(
                            ConsoleModal::ConfirmPowerAction {
                                device_id,
                                device_name: device_name.clone(),
                                action: RemotePowerAction::Shutdown,
                            },
                            window,
                            cx,
                        );
                    })),
                ),
        )
        .into_any_element()
}
