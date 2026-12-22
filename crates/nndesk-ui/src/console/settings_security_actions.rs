//! 设置页「安全」无人值守密码提交、清除事务与异步回执协调逻辑。
//!
//! 拆离自 `console/settings_security_tab.rs` 以保持单文件 `<450` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};

use crate::{
    bridge::AssistAuthMode,
    console::{
        MainConsoleView, NoticeKind, PendingUnattendedPasswordOp,
        settings_view::security_tab::sync_unattended_password_placeholder,
    },
};

/// 判断回执是否属于当前挂起操作，防止迟到旧结果清空新输入。
pub fn should_apply_unattended_password_result(
    pending_operation: Option<u64>,
    operation_id: u64,
) -> bool {
    pending_operation == Some(operation_id)
}

/// 生成最终成功/失败提示；写入失败提示保留输入供重试，清除失败不附带输入提示。
pub fn unattended_password_result_notice(
    cleared: bool,
    result: &Result<(), String>,
) -> (NoticeKind, String) {
    match result {
        Ok(()) => (
            NoticeKind::Success,
            if cleared {
                "Unattended password cleared".to_owned()
            } else {
                "Unattended password saved".to_owned()
            },
        ),
        Err(err) => (
            NoticeKind::Error,
            if cleared {
                format!("Failed to clear the unattended password: {err}")
            } else {
                format!("Failed to save the unattended password: {err}. Keep your input and retry")
            },
        ),
    }
}

/// 应用指定操作的最终回执；回读权威配置快照并据实提示写入、清除或验证方式回退结果。
pub(crate) fn finish_unattended_password_operation(
    view: &mut MainConsoleView,
    operation_id: u64,
    cleared: bool,
    result: Result<(), String>,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let Some(pending) = view.unattended_password_pending else {
        return;
    };
    if !should_apply_unattended_password_result(Some(pending.operation_id), operation_id) {
        return;
    }
    view.unattended_password_pending = None;
    let prev_auth_mode = view.ui_prefs.assist_auth_mode;
    let (mut kind, mut text) = unattended_password_result_notice(cleared, &result);
    if result.is_ok() {
        view.ui_prefs = view.bridge.ui_preferences();
        view.unattended_password_configured = view.bridge.unattended_password_configured();
        if !cleared {
            view.unattended_password_input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        sync_unattended_password_placeholder(view, window, cx);
        if cleared {
            let need_fallback =
                pending.fallback_to_pin_only || prev_auth_mode == AssistAuthMode::UnattendedOnly;
            if need_fallback && view.ui_prefs.assist_auth_mode == AssistAuthMode::PinOnly {
                kind = NoticeKind::Success;
                text = "Unattended password cleared; switched to temporary PIN only automatically"
                    .to_owned();
            } else if view.ui_prefs.assist_auth_mode == AssistAuthMode::UnattendedOnly {
                if view.commit_ui_prefs_change(|p| p.assist_auth_mode = AssistAuthMode::PinOnly, cx)
                {
                    kind = NoticeKind::Success;
                    text =
                        "Unattended password cleared; switched to temporary PIN only automatically"
                            .to_owned();
                } else {
                    kind = NoticeKind::Info;
                    text =
                        "Unattended password cleared, but the external verification method did not switch back to “Temporary PIN only” automatically. Please switch it manually"
                            .to_owned();
                }
            }
        }
    }
    view.show_notice(kind, text, cx);
    cx.notify();
}

/// 主控制台无人值守密码操作入口，供回车提交、保存按钮、清除确认弹窗与 `WindowCommand` 回执调用。
impl MainConsoleView {
    /// 校验当前密码输入框并在合法时提交写入请求，空输入或不足 6 位时给出明确提示。
    pub(crate) fn submit_unattended_password_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unattended_password_pending.is_some() {
            return;
        }
        let pwd = self.unattended_password_input.read(cx).value().to_string();
        let trimmed = pwd.trim();
        if trimmed.is_empty() {
            self.show_notice(
                NoticeKind::Info,
                "Please enter an unattended password of at least 6 characters",
                cx,
            );
            return;
        }
        if trimmed.chars().count() < 6 {
            self.show_notice(
                NoticeKind::Error,
                "The unattended password must be at least 6 characters",
                cx,
            );
            return;
        }
        self.submit_unattended_password_operation(pwd, false, window, cx);
    }

    /// 分配操作 ID 并提交无人值守密码写入请求（空串改走统一清除事务路径）。
    pub(crate) fn submit_unattended_password_operation(
        &mut self,
        password: String,
        fallback_to_pin_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if password.trim().is_empty() {
            self.clear_unattended_password_operation(fallback_to_pin_only, window, cx);
            return;
        }
        self.dispatch_unattended_password_op(false, false, window, cx, |bridge, op_id| {
            bridge.set_unattended_password_with_operation(op_id, &password)
        });
    }

    /// 在单一后端事务中清除固定无人值守密码，并按需将外部验证方式回退为仅临时验证码。
    pub(crate) fn clear_unattended_password_operation(
        &mut self,
        fallback_to_pin_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_unattended_password_op(
            true,
            fallback_to_pin_only,
            window,
            cx,
            |bridge, op_id| {
                bridge.clear_unattended_password_with_operation(op_id, fallback_to_pin_only)
            },
        );
    }

    /// 统一分配操作 ID、登记挂起态并处理同步/异步或失败结果，避免保存与清除路径重复实现。
    fn dispatch_unattended_password_op(
        &mut self,
        clearing: bool,
        fallback_to_pin_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl FnOnce(&dyn crate::bridge::UiAppBridge, u64) -> Result<bool, String>,
    ) {
        if self.unattended_password_pending.is_some() {
            return;
        }
        let operation_id = self.next_unattended_password_operation;
        self.next_unattended_password_operation = operation_id.wrapping_add(1).max(1);
        self.unattended_password_pending = Some(PendingUnattendedPasswordOp {
            operation_id,
            clearing,
            fallback_to_pin_only,
        });
        match call(self.bridge.as_ref(), operation_id) {
            Ok(true) => self.finish_unattended_password_operation(
                operation_id,
                clearing,
                Ok(()),
                window,
                cx,
            ),
            Ok(false) => {
                let msg = if clearing {
                    "Clearing the unattended password…"
                } else {
                    "Saving the unattended password…"
                };
                self.show_notice(NoticeKind::Info, msg, cx);
                cx.notify();
            }
            Err(err) => {
                self.unattended_password_pending = None;
                let (kind, text) = unattended_password_result_notice(clearing, &Err(err));
                self.show_notice(kind, text, cx);
                cx.notify();
            }
        }
    }

    /// 供 `WindowCommand` 在拿到窗口上下文后回填无人值守密码异步结果。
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
