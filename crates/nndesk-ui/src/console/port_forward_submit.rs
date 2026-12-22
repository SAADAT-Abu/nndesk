//! 端口映射居中弹框规则卡片渲染与异步新增/启停/移除提交逻辑。
//!
//! 拆离自 `port_forward_drawer.rs` 以保持单文件 `<500` 行高内聚，支持自定义规则名称与一键复制本地入口地址。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceId;
use uuid::Uuid;

use crate::{
    bridge::{PortForwardRuleView, SessionCommandBridge, UiAppBridge},
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

/// 本地监听端口可用性评估结果：若存在特权端口受限或已占用冲突，返回可读原因与推荐空闲端口。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalPortConflictAdvice {
    pub reason: String,
    pub recommended_port: u16,
}

/// 评估本地监听端口冲突与特权限制的通用纯函数（供主控台与远控会话窗弹框共享单一逻辑源）。
pub fn evaluate_port_conflict_with(
    raw_local_port: &str,
    mut is_available: impl FnMut(u16) -> bool,
    mut recommend: impl FnMut(u16) -> u16,
) -> Option<LocalPortConflictAdvice> {
    let trimmed = raw_local_port.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(port) = trimmed.parse::<u16>() else {
        return None;
    };
    if port == 0 {
        return Some(LocalPortConflictAdvice {
            reason: "Port 0 cannot be used as a fixed forwarding entry".to_owned(),
            recommended_port: recommend(18080),
        });
    }
    if port < 1024 {
        let rec = recommend(port.saturating_add(10_000));
        return Some(LocalPortConflictAdvice {
            reason: format!(
                "Local port {port} is a privileged system port (<1024) and may not be listenable without elevated rights"
            ),
            recommended_port: rec,
        });
    }
    if !is_available(port) {
        let rec = recommend(port.saturating_add(1));
        return Some(LocalPortConflictAdvice {
            reason: format!(
                "Local port {port} is in use or conflicts with an existing forwarding rule"
            ),
            recommended_port: rec,
        });
    }
    None
}

/// 评估主控台桥接下本地监听端口字符串是否存在特权受限或占用冲突，并给出智能推荐端口。
pub fn evaluate_local_port_conflict(
    raw_local_port: &str,
    bridge: &dyn UiAppBridge,
) -> Option<LocalPortConflictAdvice> {
    evaluate_port_conflict_with(
        raw_local_port,
        |p| bridge.is_local_port_available(p),
        |p| bridge.recommend_available_local_port(p),
    )
}

/// 评估远控会话桥接下本地监听端口字符串是否存在特权受限或占用冲突，并给出智能推荐端口。
pub fn evaluate_session_port_conflict(
    raw_local_port: &str,
    bridge: &dyn SessionCommandBridge,
) -> Option<LocalPortConflictAdvice> {
    evaluate_port_conflict_with(
        raw_local_port,
        |p| bridge.is_local_port_available(p),
        |p| bridge.recommend_available_local_port(p),
    )
}

/// 渲染单条端口映射规则卡片：展示状态点、`rule.name`、内网跳板标记、等宽地址、`复制地址` 按钮、`Switch` 启停与删除按钮。
pub(super) fn render_rule_card(
    item: &PortForwardRuleView,
    target_device_id: Option<DeviceId>,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let rule = &item.rule;
    let rule_id = rule.id;
    let active = rule.enabled && item.active_local_addr.is_some();
    let local_display = item
        .active_local_addr
        .clone()
        .unwrap_or_else(|| format!("{}:{}", rule.bind_host, rule.bind_port));
    let local_for_copy = local_display.clone();
    let remote_display = format!("{}:{}", rule.target_host, rule.target_port);
    let is_jump =
        rule.target_host != "127.0.0.1" && !rule.target_host.eq_ignore_ascii_case("localhost");
    let status_text = if active { "Running" } else { "Stopped" };
    let display_name = if rule.name.trim().is_empty() {
        format!("TCP :{} → {}", rule.bind_port, remote_display)
    } else {
        rule.name.clone()
    };

    panel_card(theme)
        .id(SharedString::from(format!("pf-rule-card-{rule_id}")))
        .p(px(12.0))
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(status_dot(theme, active))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(display_name),
                        )
                        .when(is_jump, |left| left.child(soft_tag(theme, "Internal jump host")))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .text_color(if active {
                                    theme.success_text
                                } else {
                                    theme.muted
                                })
                                .child(status_text),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new(SharedString::from(format!("pf-rule-copy-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label("Copy address")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.copy_text(
                                        &local_for_copy,
                                        format!("Copied the local forwarding address {local_for_copy}"),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Switch::new(SharedString::from(format!("pf-rule-switch-{rule_id}")))
                                .checked(rule.enabled)
                                .disabled(busy)
                                .on_click(cx.listener(move |view, checked: &bool, _, cx| {
                                    let Some(device_id) = target_device_id else {
                                        view.show_notice(
                                            NoticeKind::Error,
                                            "Please select a target device before managing port forwarding",
                                            cx,
                                        );
                                        return;
                                    };
                                    view.toggle_port_forward_rule_async(
                                        device_id, rule_id, *checked, cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("pf-rule-delete-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .disabled(busy)
                                .icon(IconName::Trash)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.remove_port_forward_rule_async(
                                        target_device_id,
                                        rule_id,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(local_display)
                .child(
                    Icon::new(IconName::ArrowRight)
                        .size(px(12.0))
                        .text_color(theme.subtle),
                )
                .child(div().truncate().child(remote_display)),
        )
        .into_any_element()
}

/// 校验并异步提交新增命名端口映射表单，避免远端按需建链阻塞 GPUI 主线程。
pub(crate) fn submit_add_port_forward(
    view: &mut MainConsoleView,
    target_device_id: Option<DeviceId>,
    window: &mut gpui_kit::Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.port_forward_busy {
        return;
    }
    let Some(device_id) = target_device_id else {
        view.port_forward_error =
            Some("Please select a target device before adding port forwarding".to_owned());
        cx.notify();
        return;
    };
    let name_raw = view.pf_rule_name_input.read(cx).value().trim().to_owned();
    let local_raw = view.pf_local_port_input.read(cx).value().trim().to_owned();
    let host_raw = view.pf_remote_host_input.read(cx).value().trim().to_owned();
    let remote_raw = view.pf_remote_port_input.read(cx).value().trim().to_owned();

    let Ok(local_port) = local_raw.parse::<u16>() else {
        view.port_forward_error =
            Some("Please enter a valid local port number (1~65535)".to_owned());
        cx.notify();
        return;
    };
    if local_port == 0 {
        view.port_forward_error = Some("The local port cannot be 0".to_owned());
        cx.notify();
        return;
    }
    let remote_host = if host_raw.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        host_raw
    };
    let Ok(remote_port) = remote_raw.parse::<u16>() else {
        view.port_forward_error =
            Some("Please enter a valid remote port number (1~65535)".to_owned());
        cx.notify();
        return;
    };
    if remote_port == 0 {
        view.port_forward_error = Some("The remote port cannot be 0".to_owned());
        cx.notify();
        return;
    }
    let optional_name = (!name_raw.is_empty()).then_some(name_raw);

    view.port_forward_busy = true;
    view.port_forward_error = None;
    cx.notify();

    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let created = bridge.add_port_forward_rule_named(
                    device_id,
                    optional_name,
                    local_port,
                    remote_host,
                    remote_port,
                )?;
                let rules = bridge.port_forward_rules_for(device_id);
                Ok::<_, String>((created, rules))
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.port_forward_busy = false;
            match result {
                Ok((created, rules)) => {
                    view.port_forward_rules = rules;
                    view.port_forward_error = None;
                    view.pf_rule_name_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    view.pf_local_port_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    view.pf_remote_port_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    let (kind, msg) = resolve_port_forward_add_feedback(&created);
                    view.show_notice(kind, msg, cx);
                }
                Err(err) => {
                    view.port_forward_error = Some(err);
                    cx.notify();
                }
            }
        });
    })
    .detach();
}

/// 根据新建端口映射规则是否已实际绑定本地监听地址生成诚实反馈等级与文案：
/// - `active_local_addr.is_some()` 且 `rule.enabled`：`Success` 报告真实监听地址；
/// - 尚未建链保存为停止态：`Info` 明确告知规则已持久化保存、连接后可开启监听，绝不伪造成功监听提示。
pub fn resolve_port_forward_add_feedback(created: &PortForwardRuleView) -> (NoticeKind, String) {
    if created.rule.enabled
        && let Some(addr) = created.active_local_addr.as_deref()
    {
        return (
            NoticeKind::Success,
            format!(
                "Port forwarding started: {addr} → {}:{}",
                created.rule.target_host, created.rule.target_port
            ),
        );
    }
    (
        NoticeKind::Info,
        "Port forwarding rule saved (the device is not connected; listening can start once connected)".to_owned(),
    )
}

/// 根据切换端口映射规则开关后的真实运行状态生成诚实反馈等级与文案。
pub fn resolve_port_forward_toggle_feedback(
    updated: &PortForwardRuleView,
    requested_enabled: bool,
) -> (NoticeKind, String) {
    if !requested_enabled {
        return (
            NoticeKind::Info,
            "Port forwarding tunnel stopped".to_owned(),
        );
    }
    if updated.rule.enabled
        && let Some(addr) = updated.active_local_addr.as_deref()
    {
        return (
            NoticeKind::Success,
            format!(
                "Port forwarding started: {addr} → {}:{}",
                updated.rule.target_host, updated.rule.target_port
            ),
        );
    }
    (
        NoticeKind::Info,
        "The device is not connected, so port listening cannot start yet".to_owned(),
    )
}

impl MainConsoleView {
    /// 在后台线程启停指定端口映射规则，按桥接返回的真实监听态弹出诚实提示。
    pub(crate) fn toggle_port_forward_rule_async(
        &mut self,
        device_id: DeviceId,
        rule_id: Uuid,
        next_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let updated =
                        bridge.toggle_port_forward_rule(device_id, rule_id, next_enabled)?;
                    let rules = bridge.port_forward_rules_for(device_id);
                    Ok::<_, String>((updated, rules))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok((updated, rules)) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        let (kind, msg) =
                            resolve_port_forward_toggle_feedback(&updated, next_enabled);
                        view.show_notice(kind, msg, cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程移除指定端口映射规则。
    pub(crate) fn remove_port_forward_rule_async(
        &mut self,
        device_id: Option<DeviceId>,
        rule_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge.remove_port_forward_rule(rule_id)?;
                    Ok::<_, String>(match device_id {
                        Some(id) => bridge.port_forward_rules_for(id),
                        None => bridge.port_forward_rules(),
                    })
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok(rules) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.show_notice(NoticeKind::Info, "Port forwarding rule removed", cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }
}
