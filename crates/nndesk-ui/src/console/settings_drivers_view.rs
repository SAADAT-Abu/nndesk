//! 设置页独立「驱动」分页的纯视图渲染子模块：两张扁平同级面板卡（虚拟显示器驱动 + 虚拟麦克风驱动），
//! 承载原生 `Select` 下拉选择、状态摘要与安装/官方获取动作组。
//!
//! 拆离自 `settings_drivers.rs` 以保持单文件 `<500` 行且与纯状态决策逻辑解耦。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        select::Select,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{
        DriverReadiness, PeripheralDriverSnapshot, VirtualAudioDriverSummary,
        VirtualDisplayDriverSummary,
    },
    console::{
        MainConsoleView,
        settings_drivers::{
            AudioDriverAction, DisplayDriverAction, DriverBusyState, format_virtual_audio_status,
            format_virtual_display_status, non_empty_url, resolve_audio_driver_action,
            resolve_display_driver_action,
        },
        settings_drivers_actions::{
            trigger_enable_steam_virtual_audio, trigger_install_virtual_display_driver,
            trigger_open_driver_url, trigger_refresh_peripheral_drivers,
        },
        settings_tabs::setting_row,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, status_dot},
    },
};

/// 渲染独立「驱动」分页：两张扁平同级面板卡（虚拟显示器驱动 + 虚拟麦克风驱动），
/// 每张卡片均包含状态摘要、原生 `Select` 下拉选择与安装/官方获取出口。
pub(crate) fn render_drivers_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let snapshot = &view.peripheral_drivers;
    let local_busy = view.peripheral_driver_busy.as_ref();
    let refresh_busy = local_busy.is_some();
    let last_error = snapshot
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    let display_card = render_display_driver_card(view, snapshot, local_busy, theme, cx);
    let audio_card = render_audio_driver_card(view, snapshot, local_busy, theme, cx);
    let top_toolbar = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("Detects this computer's virtual display and audio drivers automatically; changing the preferred driver takes effect immediately"),
        )
        .child(
            Button::new("settings-driver-refresh-all")
                .ghost()
                .xsmall()
                .disabled(refresh_busy)
                .icon(IconName::RefreshCw)
                .label(if refresh_busy {
                    "Detecting…"
                } else {
                    "Detect again"
                })
                .on_click(cx.listener(|view, _, window, cx| {
                    trigger_refresh_peripheral_drivers(view, window, cx);
                })),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(top_toolbar)
        .child(display_card)
        .child(audio_card)
        .when_some(last_error, |col, err| {
            col.child(render_driver_error_bar(err, theme))
        })
        .into_any_element()
}

/// 渲染「虚拟显示器驱动」卡片：标题与健康状态、首选驱动下拉框、以及内置安装/修复与官方下载入口。
fn render_display_driver_card(
    view: &MainConsoleView,
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let display = &snapshot.virtual_display;
    let ready_count = display
        .available_drivers
        .iter()
        .filter(|item| item.ready)
        .count();
    let display_status = format_virtual_display_status(display);
    let display_action = resolve_display_driver_action(snapshot, local_busy);
    let is_unsupported = display.readiness == DriverReadiness::Unsupported;
    let select_disabled = is_unsupported
        || ready_count == 0
        || matches!(display_action, DisplayDriverAction::Busy(_));
    let placeholder = match display.readiness {
        DriverReadiness::Unsupported => "Not supported on this platform",
        DriverReadiness::ActionAvailable => "Driver permissions are limited. Please repair first",
        _ => "No usable virtual display driver detected",
    };

    let header_status = match display.readiness {
        DriverReadiness::Ready => (
            true,
            if ready_count > 1 {
                format!("Ready · {ready_count} available")
            } else {
                "Ready".to_owned()
            },
        ),
        DriverReadiness::ActionAvailable => (false, "Permission limited".to_owned()),
        DriverReadiness::NeedsInstall => (false, "Not installed".to_owned()),
        DriverReadiness::Unsupported => (false, "Not supported".to_owned()),
    };

    let select_control = div()
        .w(px(240.0))
        .max_w_full()
        .child(
            Select::new(&view.display_driver_select)
                .id("settings-driver-display-select")
                .small()
                .disabled(select_disabled)
                .placeholder(placeholder)
                .accessibility_label("Preferred virtual display driver"),
        )
        .into_any_element();

    let mut card = panel_card(theme)
        .child(render_card_title_with_status(
            "Virtual display driver",
            header_status.0,
            header_status.1,
            theme,
        ))
        .child(setting_row(
            "Preferred driver",
            display_status,
            !is_unsupported,
            theme,
            select_control,
        ));

    if !is_unsupported {
        let keep_switch = Switch::new("settings-keep-virtual-displays-on-disconnect")
            .checked(view.ui_prefs.keep_virtual_displays_on_disconnect)
            .on_click(cx.listener(|view, checked: &bool, _window, cx| {
                let enabled = *checked;
                view.commit_ui_prefs_change(
                    |p| p.keep_virtual_displays_on_disconnect = enabled,
                    cx,
                );
            }))
            .into_any_element();
        let install_hint = if display.managed_vdd_installed {
            "Built-in MttVDD managed · compatible with standard Windows IddCx virtual display drivers"
        } else {
            "Supports the built-in MttVDD and standard Windows IddCx virtual display drivers for dedicated virtual displays and headless remote control"
        };
        card = card
            .child(setting_row(
                "Keep virtual displays after remote control disconnects",
                "When enabled, virtual displays are not removed when remote control disconnects and are managed again on the next reconnect (good for servers with a persistent high resolution desktop)",
                true,
                theme,
                keep_switch,
            ))
            .child(render_install_action_row(
                "Install & get",
                install_hint,
                render_display_install_actions(display, display_action, cx),
                theme,
            ));
    }

    card.into_any_element()
}

/// 渲染「虚拟麦克风驱动」卡片：标题与健康状态、首选成对虚拟声卡下拉框、以及 Steam 一键启用与 VB-Cable 获取入口。
fn render_audio_driver_card(
    view: &MainConsoleView,
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let audio = &snapshot.virtual_audio;
    let ready_count = audio
        .available_drivers
        .iter()
        .filter(|item| item.ready)
        .count();
    let audio_status = format_virtual_audio_status(audio);
    let audio_action = resolve_audio_driver_action(snapshot, local_busy);
    let is_unsupported = audio.readiness == DriverReadiness::Unsupported;
    let select_disabled =
        is_unsupported || ready_count == 0 || matches!(audio_action, AudioDriverAction::Busy(_));
    let placeholder = match audio.readiness {
        DriverReadiness::Unsupported => "Not supported on this platform",
        DriverReadiness::ActionAvailable => "Steam driver detected. Please enable it first",
        _ => "No paired virtual sound card detected",
    };

    let header_status = match audio.readiness {
        DriverReadiness::Ready => (
            true,
            if ready_count > 1 {
                format!("Ready · {ready_count} available")
            } else {
                "Ready".to_owned()
            },
        ),
        DriverReadiness::ActionAvailable => (false, "Steam can be enabled".to_owned()),
        DriverReadiness::NeedsInstall => (false, "Not configured".to_owned()),
        DriverReadiness::Unsupported => (false, "Not supported".to_owned()),
    };

    let select_control = div()
        .w(px(240.0))
        .max_w_full()
        .child(
            Select::new(&view.audio_driver_select)
                .id("settings-driver-audio-select")
                .small()
                .disabled(select_disabled)
                .placeholder(placeholder)
                .accessibility_label("Preferred virtual microphone sound card"),
        )
        .into_any_element();

    let mut card = panel_card(theme)
        .child(render_card_title_with_status(
            "Virtual microphone driver",
            header_status.0,
            header_status.1,
            theme,
        ))
        .child(setting_row(
            "Preferred virtual sound card",
            audio_status,
            !is_unsupported,
            theme,
            select_control,
        ));

    if !is_unsupported {
        card = card.child(render_install_action_row(
            "Install & get",
            "Pairs this computer's virtual sound card driver automatically; speaker voice chat still works when not configured",
            render_audio_install_actions(audio, audio_action, cx),
            theme,
        ));
    }

    card.into_any_element()
}

/// 渲染卡片标题及右侧语义状态圆点与短标签（避免仅凭颜色传达状态）。
fn render_card_title_with_status(
    title: &'static str,
    ready: bool,
    status_text: String,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(10.0))
        .min_w_0()
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(theme.text_xs)
                .text_color(if ready {
                    theme.success_text
                } else {
                    theme.muted
                })
                .child(status_dot(theme, ready))
                .child(status_text),
        )
        .into_any_element()
}

/// 渲染驱动卡片底部统一对齐的「安装与获取」动作行。
fn render_install_action_row(
    title: &'static str,
    description: &'static str,
    controls: AnyElement,
    theme: ThemeTokens,
) -> AnyElement {
    setting_row(title, description, false, theme, controls)
}

/// 渲染虚拟显示器驱动的安装、修复与官方下载动作组（始终保持获取出口可达，仅未就绪主动作使用 `primary`）。
fn render_display_install_actions(
    summary: &VirtualDisplayDriverSummary,
    action: DisplayDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if let DisplayDriverAction::Busy(label) = action {
        return Button::new("settings-driver-display-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element();
    }

    let mut group = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if summary.can_install_bundled {
        let is_repair =
            summary.readiness == DriverReadiness::ActionAvailable || summary.managed_vdd_installed;
        let label = match summary.readiness {
            DriverReadiness::NeedsInstall => "Install built-in driver",
            DriverReadiness::ActionAvailable => "Repair driver permissions",
            DriverReadiness::Ready if summary.managed_vdd_installed => "Reinstall / repair",
            DriverReadiness::Ready => "Install built-in MttVDD",
            DriverReadiness::Unsupported => "",
        };
        let icon = if is_repair {
            IconName::Wrench
        } else {
            IconName::Download
        };
        let mut btn = Button::new(if is_repair {
            "settings-driver-display-repair"
        } else {
            "settings-driver-display-install"
        })
        .small()
        .icon(icon)
        .label(label)
        .on_click(cx.listener(move |view, _, window, cx| {
            trigger_install_virtual_display_driver(view, is_repair, window, cx);
        }));
        if summary.readiness != DriverReadiness::Ready {
            btn = btn.primary();
        }
        group = group.child(btn);
    }

    if let Some(url) = non_empty_url(summary.download_url.as_deref()) {
        let url_owned = url.to_owned();
        let emphasize = summary.readiness != DriverReadiness::Ready && !summary.can_install_bundled;
        let mut btn = Button::new("settings-driver-display-download")
            .small()
            .icon(IconName::SquareArrowOutUpRight)
            .label(if emphasize {
                "Get the MttVDD driver"
            } else {
                "Get the official driver"
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                trigger_open_driver_url(
                    view,
                    url_owned.clone(),
                    "Opened the official MttVDD virtual display driver page. Click Detect again after installing",
                    cx,
                );
            }));
        if !emphasize {
            btn = btn.ghost();
        }
        group = group.child(btn);
    }

    group.into_any_element()
}

/// 渲染虚拟麦克风驱动的 Steam 启用与 VB-Cable 官方获取动作组（已复用第三方声卡时仍允许随时启用/下载）。
fn render_audio_install_actions(
    summary: &VirtualAudioDriverSummary,
    action: AudioDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if let AudioDriverAction::Busy(label) = action {
        return Button::new("settings-driver-audio-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element();
    }

    let mut group = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if summary.can_enable_steam_audio {
        let mut btn = Button::new("settings-driver-audio-steam")
            .small()
            .icon(IconName::Volume2)
            .label("Enable the Steam virtual sound card")
            .on_click(cx.listener(|view, _, window, cx| {
                trigger_enable_steam_virtual_audio(view, window, cx);
            }));
        if summary.readiness != DriverReadiness::Ready {
            btn = btn.primary();
        }
        group = group.child(btn);
    }

    if let Some(url) = non_empty_url(summary.vb_cable_url.as_deref()) {
        let url_owned = url.to_owned();
        let emphasize =
            summary.readiness != DriverReadiness::Ready && !summary.can_enable_steam_audio;
        let mut btn = Button::new("settings-driver-audio-vbcable")
            .small()
            .icon(IconName::SquareArrowOutUpRight)
            .label("Get VB-Cable")
            .on_click(cx.listener(move |view, _, _, cx| {
                trigger_open_driver_url(
                    view,
                    url_owned.clone(),
                    "Opened the official VB-Cable page. Click Detect again after installing",
                    cx,
                );
            }));
        if !emphasize {
            btn = btn.ghost();
        }
        group = group.child(btn);
    }

    group.into_any_element()
}

/// 渲染低调语义错误提示条，仅使用 `ThemeTokens::danger` 语义色反馈最近一次驱动维护失败原因。
fn render_driver_error_bar(error_text: String, theme: ThemeTokens) -> AnyElement {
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
        )
        .into_any_element()
}
