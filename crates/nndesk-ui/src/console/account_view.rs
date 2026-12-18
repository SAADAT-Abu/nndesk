//! 账号与设备同步视图：支持自建 `nndesk-server` 内联地址编辑、非阻塞登录/注册、设备立即同步与退出登录，
//! 未登录时明示“不登录也可纯局域网 / P2P 票据直接使用 nnDesk”，并提供本机节点 ID 快捷复制。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    console::{
        AccountBusyState, ConsoleNav, MainConsoleView, NoticeKind,
        actions::relay_policy_matches_url, settings_view::SettingsTab,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

/// 渲染「账号与同步」主内容区，根据当前登录态清晰切换未登录表单与已登录同步卡片。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let body = if account.signed_in {
        render_signed_in_card(view, theme, cx)
    } else {
        render_signed_out_card(view, theme, cx)
    };

    div()
        .id("console-pane-account")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child("账号与同步"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("登录自建 nnDesk 服务器以跨设备同步设备簿；不登录也可纯局域网 / P2P 票据直接使用。"),
                ),
        )
        .child(body)
        .child(render_local_node_identity_card(view, theme, cx))
        .into_any_element()
}

/// 渲染未登录态卡片：内联展示可编辑的自建服务器地址输入框、登录/注册表单与安静离线说明。
fn render_signed_out_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let register_mode = view.account_register_mode;
    let busy = view.account_busy.is_busy();
    let error_text = view.account_error.clone();

    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .pb(px(10.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted)
                                .child("自建服务器地址（提交登录/注册时自动保存）"),
                        )
                        .child(
                            Button::new("account-goto-network-server")
                                .ghost()
                                .xsmall()
                                .label("网络设置 →")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.settings_tab = SettingsTab::Network;
                                    view.select_nav(ConsoleNav::Settings, cx);
                                })),
                        ),
                )
                .child(Input::new(&view.server_url_input)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_body)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(if register_mode {
                            "注册新账号"
                        } else {
                            "登录自建账号"
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_username_input)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_password_input)),
                        ),
                )
                .when_some(error_text, |col, err| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .pt(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("account-submit-auth")
                                        .primary()
                                        .small()
                                        .disabled(busy)
                                        .label(if busy {
                                            if register_mode {
                                                "正在注册…"
                                            } else {
                                                "正在登录…"
                                            }
                                        } else if register_mode {
                                            "注册并登录"
                                        } else {
                                            "登录"
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            submit_account_auth(view, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("account-toggle-mode")
                                        .ghost()
                                        .small()
                                        .disabled(busy)
                                        .label(if register_mode {
                                            "已有账号？返回登录"
                                        } else {
                                            "注册新账号"
                                        })
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.account_register_mode =
                                                !view.account_register_mode;
                                            view.account_error = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.subtle)
                                .child("不登录也可纯局域网 / P2P 票据使用"),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染已登录态卡片：展示账号名、服务器地址、设备同步状态、`立即同步设备` 与危险 `退出登录`。
fn render_signed_in_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let busy = view.account_busy.is_busy();
    let syncing = view.account_busy == AccountBusyState::Syncing;
    let signing_out = view.account_busy == AccountBusyState::SigningOut;
    let relay_busy = view.relay_switch_busy;
    let username = account
        .username
        .clone()
        .unwrap_or_else(|| "已登录用户".to_owned());
    let server = account.server_url.clone();
    let sync_line = match &account.last_synced_at {
        Some(ts) => format!("{} · 最近同步 {}", account.sync_summary, ts),
        None => account.sync_summary.clone(),
    };
    let advertised_relay = account
        .advertised_relay_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let relay_quic_port = account.relay_quic_port;
    let relay_active = advertised_relay
        .as_deref()
        .is_some_and(|url| relay_policy_matches_url(&view.settings_draft.relay_policy, url));

    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .min_w_0()
                        .child(
                            div()
                                .w(px(38.0))
                                .h(px(38.0))
                                .rounded_full()
                                .bg(theme.accent_soft)
                                .text_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::User).size(px(18.0))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_heading)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(username),
                                        )
                                        .child(soft_tag(theme, "已登录")),
                                )
                                .child(
                                    div()
                                        .font_family(ThemeTokens::mono_font_family())
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(server),
                                ),
                        ),
                )
                .child(
                    Button::new("account-logout")
                        .ghost()
                        .small()
                        .disabled(busy)
                        .label(if signing_out {
                            "退出中…"
                        } else {
                            "退出登录"
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.account_busy.is_busy() {
                                return;
                            }
                            view.account_busy = AccountBusyState::SigningOut;
                            cx.notify();
                            let bridge = Arc::clone(&view.bridge);
                            cx.spawn(async move |this, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move { bridge.logout_account() })
                                    .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.account_busy = AccountBusyState::Idle;
                                    match res {
                                        Ok(()) => {
                                            view.account_snapshot = view.bridge.account_snapshot();
                                            view.account_error = None;
                                            view.show_notice(
                                                NoticeKind::Info,
                                                "已退出自建服务器账号",
                                                cx,
                                            );
                                        }
                                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .child(
            div()
                .pt(px(10.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(sync_line),
                )
                .child(
                    Button::new("account-sync-now")
                        .primary()
                        .small()
                        .disabled(busy)
                        .icon(IconName::RefreshCw)
                        .label(if syncing {
                            "同步中…"
                        } else {
                            "立即同步设备"
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.account_busy.is_busy() {
                                return;
                            }
                            view.account_busy = AccountBusyState::Syncing;
                            cx.notify();
                            let bridge = Arc::clone(&view.bridge);
                            cx.spawn(async move |this, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move { bridge.sync_account_devices() })
                                    .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.account_busy = AccountBusyState::Idle;
                                    match res {
                                        Ok(count) => {
                                            view.account_snapshot = view.bridge.account_snapshot();
                                            view.refresh_snapshots(cx);
                                            view.show_notice(
                                                NoticeKind::Success,
                                                format!("设备簿同步完成，共 {count} 台设备"),
                                                cx,
                                            );
                                        }
                                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .when_some(advertised_relay, |card, relay_url| {
            card.child(render_advertised_relay_banner(
                relay_url,
                relay_quic_port,
                relay_active,
                relay_busy,
                theme,
                cx,
            ))
        })
        .into_any_element()
}

/// 渲染已登录账号卡内的自建中继状态条：已启用时给出柔和成功确认，未启用时提供一键切换按钮。
fn render_advertised_relay_banner(
    relay_url: String,
    relay_quic_port: Option<u16>,
    relay_active: bool,
    relay_busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if relay_active {
        let message = match relay_quic_port {
            Some(port) => format!("已启用自建中继（UDP {port} P2P 打洞就绪）"),
            None => format!("已启用自建中继（{relay_url}）"),
        };
        return div()
            .mt(px(2.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(theme.radius_ctrl)
            .border_1()
            .border_color(theme.border)
            .bg(if theme.is_dark() {
                theme.surface_subtle
            } else {
                theme.background
            })
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(status_dot(theme, true))
            .child(
                div()
                    .text_size(theme.text_xs)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.success_text)
                    .child(message),
            )
            .into_any_element();
    }

    let relay_for_click = relay_url.clone();
    let detail = match relay_quic_port {
        Some(port) => format!("{relay_url}（UDP {port}）"),
        None => relay_url,
    };

    div()
        .mt(px(2.0))
        .px(px(12.0))
        .py(px(9.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.accent)
        .bg(theme.accent_soft)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("检测到服务器内置自建中继，当前尚未启用"),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(theme.muted)
                        .truncate()
                        .child(detail),
                ),
        )
        .child(
            Button::new("account-switch-custom-relay")
                .primary()
                .xsmall()
                .disabled(relay_busy)
                .label(if relay_busy {
                    "切换中…"
                } else {
                    "一键切换自建中继"
                })
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.apply_custom_relay_async(relay_for_click.clone(), window, cx);
                })),
        )
        .into_any_element()
}

/// 渲染底部本机 P2P 节点状态与 `EndpointId` 速览卡片，方便离线直连复制身份标识。
fn render_local_node_identity_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let endpoint_full = view.node_status.endpoint_id.as_str().to_owned();
    let endpoint_short = view.node_status.endpoint_id.short_label();
    let endpoint_copy = endpoint_full.clone();

    panel_card(theme)
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("本机 P2P 节点标识"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(status_dot(theme, view.node_status.ready))
                        .child(SharedString::from(view.node_status.path_summary.clone())),
                ),
        )
        .child(
            div()
                .h(px(36.0))
                .px(px(10.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .child(endpoint_full),
                )
                .child(
                    Button::new("account-copy-endpoint")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("复制")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.copy_text(
                                &endpoint_copy,
                                format!("已复制本机 EndpointId：{endpoint_short}"),
                                cx,
                            );
                        })),
                ),
        )
        .into_any_element()
}

/// 统一异步执行账号登录或注册请求（提交前自动保存服务器地址，登录后同步最新中继设置与设备簿）。
pub(crate) fn submit_account_auth(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.account_busy.is_busy() {
        return;
    }
    let input_server = view.server_url_input.read(cx).value().trim().to_owned();
    let server_url = if !input_server.is_empty() {
        input_server
    } else {
        effective_server_url(view)
    };
    if !server_url.is_empty()
        && server_url != view.ui_prefs.server_url
        && view.commit_ui_prefs_change(|prefs| prefs.server_url = server_url.clone(), cx)
    {
        view.account_snapshot.server_url = server_url.clone();
    }
    let username = view
        .account_username_input
        .read(cx)
        .value()
        .trim()
        .to_owned();
    let password = view.account_password_input.read(cx).value().to_string();
    let register_mode = view.account_register_mode;
    let bridge = Arc::clone(&view.bridge);

    view.account_busy = AccountBusyState::Submitting;
    view.account_error = None;
    cx.notify();

    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                if register_mode {
                    bridge.register_account(&server_url, &username, &password)
                } else {
                    bridge.login_account(&server_url, &username, &password)
                }
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.account_busy = AccountBusyState::Idle;
            match result {
                Ok(snapshot) => {
                    view.account_snapshot = snapshot;
                    view.account_error = None;
                    let latest_settings = view.bridge.settings();
                    view.sync_settings_from_saved(latest_settings, window, cx);
                    view.refresh_snapshots(cx);
                    view.show_notice(
                        NoticeKind::Success,
                        if register_mode {
                            "账号注册并登录成功"
                        } else {
                            "已登录自建服务器账号"
                        },
                        cx,
                    );
                }
                Err(err) => {
                    view.account_error = Some(err);
                    cx.notify();
                }
            }
        });
    })
    .detach();
}

/// 获取当前生效的自建服务器地址（优先界面偏好，其次账号快照）。
fn effective_server_url(view: &MainConsoleView) -> String {
    let from_prefs = view.ui_prefs.server_url.trim();
    if !from_prefs.is_empty() {
        from_prefs.to_owned()
    } else {
        view.account_snapshot.server_url.trim().to_owned()
    }
}
