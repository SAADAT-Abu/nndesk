//! 设置页「安全」分页实现：同账号控制权限、允许远程协助、验证方式（原子双写与失败回滚）、无人值守密码与协助文件互传。
//!
//! 拆离自 `console/settings_view.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, SharedString, Window,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::AssistAuthMode,
    console::{
        MainConsoleView, NoticeKind,
        settings_tabs::{choice_button, setting_row},
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 渲染「安全」分页：同账号控制权限、允许远程协助、验证方式与无人值守密码、协助文件互传权限。
pub(super) fn render_security_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let auth_mode = prefs.assist_auth_mode;
    let show_unattended_input = matches!(
        auth_mode,
        AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
    );

    panel_card(theme)
        .child(section_header(
            theme,
            "访问权限与安全校验",
            Some(SharedString::from("敏感密码仅通过系统加密 Vault 保存")),
        ))
        .child(setting_row(
            "允许同账号控制本设备",
            "同一自建账号下的已信任设备可直接连接本机而无需每次输入临时验证码",
            true,
            theme,
            Switch::new("settings-allow-same-account")
                .checked(prefs.allow_same_account_control)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_same_account_control = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "允许他人远程协助",
            "关闭后将拒绝来自外部临时票据与验证码的所有入站协助请求",
            true,
            theme,
            Switch::new("settings-allow-incoming-assist")
                .checked(settings.access_policy.allow_incoming)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    if !view.commit_settings_change(
                        |draft| draft.access_policy.allow_incoming = enabled,
                        window,
                        cx,
                    ) {
                        view.settings_draft.access_policy.allow_incoming =
                            view.bridge.settings().access_policy.allow_incoming;
                        if let Some(err) = view.settings_save_error.clone() {
                            view.show_notice(NoticeKind::Error, format!("切换失败：{err}"), cx);
                        }
                    }
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "远程协助验证方式",
            "选择仅临时验证码、固定无人值守密码或两者均可验证接入",
            true,
            theme,
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-auth-pin",
                    "仅临时验证码",
                    auth_mode == AssistAuthMode::PinOnly,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        apply_assist_auth_mode(view, AssistAuthMode::PinOnly, false, window, cx);
                    }),
                ))
                .child(choice_button(
                    "settings-auth-unattended",
                    "固定无人值守密码",
                    auth_mode == AssistAuthMode::UnattendedOnly,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        apply_assist_auth_mode(
                            view,
                            AssistAuthMode::UnattendedOnly,
                            true,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-auth-both",
                    "两者均可",
                    auth_mode == AssistAuthMode::Both,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        apply_assist_auth_mode(view, AssistAuthMode::Both, true, window, cx);
                    }),
                ))
                .into_any_element(),
        ))
        .when(show_unattended_input, |card| {
            card.child(
                div()
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&view.unattended_password_input)),
                    )
                    .child(
                        Button::new("settings-save-unattended-pwd")
                            .primary()
                            .small()
                            .label("设置无人值守密码")
                            .on_click(cx.listener(|view, _, window, cx| {
                                if view.unattended_password_pending.is_some() {
                                    return;
                                }
                                let pwd =
                                    view.unattended_password_input.read(cx).value().to_string();
                                let cleared = pwd.trim().is_empty();
                                let operation_id = view.next_unattended_password_operation;
                                view.next_unattended_password_operation =
                                    operation_id.wrapping_add(1).max(1);
                                view.unattended_password_pending = Some(operation_id);
                                match view
                                    .bridge
                                    .set_unattended_password_with_operation(operation_id, &pwd)
                                {
                                    Ok(true) => view.finish_unattended_password_operation(
                                        operation_id,
                                        cleared,
                                        Ok(()),
                                        window,
                                        cx,
                                    ),
                                    Ok(false) => view.show_notice(
                                        NoticeKind::Info,
                                        if cleared {
                                            "正在清除无人值守密码…"
                                        } else {
                                            "正在保存无人值守密码…"
                                        },
                                        cx,
                                    ),
                                    Err(err) => {
                                        view.unattended_password_pending = None;
                                        view.show_notice(
                                            NoticeKind::Error,
                                            format!(
                                                "{}失败：{err}",
                                                if cleared {
                                                    "清除无人值守密码"
                                                } else {
                                                    "保存无人值守密码"
                                                }
                                            ),
                                            cx,
                                        );
                                        cx.notify();
                                    }
                                }
                            })),
                    ),
            )
        })
        .child(setting_row(
            "被远程协助时允许文件互传",
            "开启后远控协助方可通过低优先级安全通道与本机互传文件",
            false,
            theme,
            Switch::new("settings-allow-assist-files")
                .checked(prefs.allow_assist_file_transfer)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_assist_file_transfer = enabled, cx);
                }))
                .into_any_element(),
        ))
        .into_any_element()
}

/// 判断回执是否属于当前挂起操作，防止迟到旧结果清空新输入。
pub fn should_apply_unattended_password_result(
    pending_operation: Option<u64>,
    operation_id: u64,
) -> bool {
    pending_operation == Some(operation_id)
}

/// 生成最终成功/失败提示；失败文案明确保留输入供重试。
pub fn unattended_password_result_notice(
    cleared: bool,
    result: &Result<(), String>,
) -> (NoticeKind, String) {
    match result {
        Ok(()) => (
            NoticeKind::Success,
            if cleared {
                "无人值守密码已清除".to_owned()
            } else {
                "无人值守密码已写入".to_owned()
            },
        ),
        Err(err) => (
            NoticeKind::Error,
            format!(
                "{}失败：{err}，请保留输入后重试",
                if cleared {
                    "清除无人值守密码"
                } else {
                    "保存无人值守密码"
                }
            ),
        ),
    }
}

/// 应用指定操作的最终回执；只有当前挂起操作匹配才更新输入框和提示，迟到旧回执直接忽略。
pub(crate) fn finish_unattended_password_operation(
    view: &mut MainConsoleView,
    operation_id: u64,
    cleared: bool,
    result: Result<(), String>,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if !should_apply_unattended_password_result(view.unattended_password_pending, operation_id) {
        return;
    }
    view.unattended_password_pending = None;
    let (kind, text) = unattended_password_result_notice(cleared, &result);
    if result.is_ok() {
        view.unattended_password_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
    }
    view.show_notice(kind, text, cx);
    cx.notify();
}

/// 主控制台方法形式，供 WindowCommand 在拿到窗口上下文后调用。
impl MainConsoleView {
    pub fn finish_unattended_password_operation(
        &mut self,
        operation_id: u64,
        cleared: bool,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        finish_unattended_password_operation(self, operation_id, cleared, result, window, cx);
    }
}

/// 原子切换远程协助验证方式：先落盘 `assist_auth_mode` 再同步 `allow_unattended`；
/// 若第二次持久化失败，立即回滚第一次修改并恢复错误提示，彻底杜绝双状态分裂。
fn apply_assist_auth_mode(
    view: &mut MainConsoleView,
    next_mode: AssistAuthMode,
    allow_unattended: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let prev_mode = view.ui_prefs.assist_auth_mode;
    let prev_unattended = view.settings_draft.access_policy.allow_unattended;
    if !view.commit_ui_prefs_change(|p| p.assist_auth_mode = next_mode, cx) {
        if let Some(err) = view.settings_save_error.clone() {
            view.show_notice(NoticeKind::Error, format!("切换验证方式失败：{err}"), cx);
        }
        return;
    }
    if !view.commit_settings_change(
        |draft| draft.access_policy.allow_unattended = allow_unattended,
        window,
        cx,
    ) {
        let err = view
            .settings_save_error
            .clone()
            .unwrap_or_else(|| "保存访问策略失败".to_owned());
        let _ = view.commit_ui_prefs_change(|p| p.assist_auth_mode = prev_mode, cx);
        view.settings_draft.access_policy.allow_unattended = prev_unattended;
        view.settings_save_error = Some(err.clone());
        view.settings_status_note = None;
        view.show_notice(NoticeKind::Error, format!("切换验证方式失败：{err}"), cx);
    }
}
