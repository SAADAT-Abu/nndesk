//! 自建服务器注册策略、邀请码草稿与代次保护的只读探测。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, Window};

use crate::{
    bridge::{RegistrationError, RegistrationErrorKind, RegistrationMode},
    console::MainConsoleView,
};

/// 未知/旧版服务器的可选邀请码占位提示。
pub const UNKNOWN_INVITE_PLACEHOLDER: &str = "Invite code (optional, only for invite registration)";
/// 邀请制服务器的必填邀请码占位提示。
pub const INVITE_REQUIRED_PLACEHOLDER: &str = "Please enter an invite code";

/// 一次账号异步请求的作用域；URL 规范化与表单修订号必须同时匹配才允许回写 UI。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountRequestScope {
    pub normalized_url: String,
    pub form_revision: u64,
}

/// 与后端 `normalize_base_url` 保持一致的轻量规范化，避免 UI 层引入基础设施依赖。
pub fn normalize_account_server_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

/// 纯函数化的作用域比较，供异步回调与外置回归测试共同使用。
pub fn account_request_scope_matches(
    scope: &AccountRequestScope,
    normalized_url: &str,
    form_revision: u64,
) -> bool {
    scope.form_revision == form_revision
        && scope.normalized_url == normalize_account_server_url(normalized_url)
}

/// 只有 Invite/Unknown 可携带邀请码；Open/Closed 即使存在旧草稿也必须返回 None。
pub fn registration_invite_code(mode: RegistrationMode, draft: &str) -> Option<String> {
    let trimmed = draft.trim();
    match mode {
        RegistrationMode::Open | RegistrationMode::Closed => None,
        RegistrationMode::Invite | RegistrationMode::Unknown if trimmed.is_empty() => None,
        RegistrationMode::Invite | RegistrationMode::Unknown => Some(trimmed.to_owned()),
    }
}

/// 进入不展示邀请码输入框的策略时，必须同步清除敏感草稿。
pub const fn registration_mode_clears_invite(mode: RegistrationMode) -> bool {
    matches!(mode, RegistrationMode::Open | RegistrationMode::Closed)
}

/// 注册策略对应的卡片展示模型（纯函数，渲染与回归测试共用）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegistrationPolicyPresentation {
    pub show_invite_code: bool,
    pub invite_code_required: bool,
    pub submit_blocked: bool,
    pub status_badge: Option<&'static str>,
    pub invite_placeholder: &'static str,
    pub invite_caption: Option<&'static str>,
    pub notice: Option<&'static str>,
}

/// 将已探测的注册策略映射为邀请码输入显隐、必填校验、状态徽章与友好提示。
///
/// 设计约束：`Unknown` 必须展示可选邀请码输入而非阻断提交，确保旧版服务器或探测超时不会让用户无法注册。
pub fn registration_policy_presentation(mode: RegistrationMode) -> RegistrationPolicyPresentation {
    match mode {
        RegistrationMode::Open => RegistrationPolicyPresentation {
            show_invite_code: false,
            invite_code_required: false,
            submit_blocked: false,
            status_badge: Some("This server has open registration"),
            invite_placeholder: UNKNOWN_INVITE_PLACEHOLDER,
            invite_caption: None,
            notice: None,
        },
        RegistrationMode::Invite => RegistrationPolicyPresentation {
            show_invite_code: true,
            invite_code_required: true,
            submit_blocked: false,
            status_badge: Some("Invite registration"),
            invite_placeholder: INVITE_REQUIRED_PLACEHOLDER,
            invite_caption: Some(
                "This server requires an invite code. Please contact the administrator",
            ),
            notice: None,
        },
        RegistrationMode::Closed => RegistrationPolicyPresentation {
            show_invite_code: false,
            invite_code_required: false,
            submit_blocked: true,
            status_badge: Some("Registration closed"),
            invite_placeholder: UNKNOWN_INVITE_PLACEHOLDER,
            invite_caption: None,
            notice: Some(
                "This server has closed new account registration. Existing accounts can sign in directly",
            ),
        },
        RegistrationMode::Unknown => RegistrationPolicyPresentation {
            show_invite_code: true,
            invite_code_required: false,
            submit_blocked: false,
            status_badge: None,
            invite_placeholder: UNKNOWN_INVITE_PLACEHOLDER,
            invite_caption: Some("Leave empty for older servers; fill in for invite registration"),
            notice: None,
        },
    }
}

/// 将结构化注册错误映射为可操作的中文提示，已知分类不依赖服务端自然语言；
/// 未知分类仅保留可读自然语言，原始标识符与单 token 服务端文本统一收敛。
pub fn registration_error_guidance(error: &RegistrationError) -> String {
    let retry = error
        .retry_after_secs
        .map(|secs| format!(", please retry in {secs} s"))
        .unwrap_or_default();
    match error.kind {
        RegistrationErrorKind::InviteCodeInvalid => {
            format!(
                "The invite code is invalid or expired. Please contact the administrator and retry{retry}"
            )
        }
        RegistrationErrorKind::RegistrationClosed => {
            format!(
                "This server has closed registration. Please sign in with an existing account{retry}"
            )
        }
        RegistrationErrorKind::Other => sanitize_account_error_message(&error.message),
    }
}

/// 将未知服务器错误收敛为简短中文；原始 technical token、密钥状单 token 和 `(forbidden)` 不得进入 UI。
fn sanitize_account_error_message(message: &str) -> String {
    let trimmed = message.trim();
    let lower = trimmed.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    let has_raw_identifier = trimmed
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .any(|token| token.contains('_') && token.chars().any(|ch| ch.is_ascii_alphabetic()));
    let is_raw_single_token =
        !trimmed.is_empty() && trimmed.is_ascii() && !trimmed.chars().any(char::is_whitespace);
    if compact.contains("forbidden")
        || compact.contains("inputinjection")
        || compact.contains("invitecode")
        || compact.contains("registrationclosed")
        || compact.contains("password")
        || compact.contains("passwd")
        || trimmed.contains(".env")
        || has_raw_identifier
        || is_raw_single_token
    {
        "The operation did not complete. Please check the server and account info and retry"
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 提交注册前的客户端策略校验：关闭注册直接阻断，邀请制要求非空邀请码，避免无意义消耗服务端限流。
pub fn validate_registration_submission(
    mode: RegistrationMode,
    invite_code: Option<&str>,
) -> Result<(), String> {
    let presentation = registration_policy_presentation(mode);
    if presentation.submit_blocked {
        return Err("This server has closed new account registration. Existing accounts can sign in directly".to_owned());
    }
    if presentation.invite_code_required
        && invite_code.map(str::trim).unwrap_or_default().is_empty()
    {
        return Err(
            "This server uses invite registration. Please enter an invite code first".to_owned(),
        );
    }
    Ok(())
}

/// 同步当前注册策略到视图状态，并按模式切换邀请码输入框占位文案。
pub(crate) fn apply_registration_mode(
    view: &mut MainConsoleView,
    mode: RegistrationMode,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    view.account_registration_mode = mode;
    if registration_mode_clears_invite(mode) {
        // 隐藏邀请码输入时同步清除草稿，避免 Open/Closed 下仍把旧邀请码提交到服务端。
        clear_invite_draft(view, window, cx);
    }
    let placeholder = registration_policy_presentation(mode).invite_placeholder;
    view.account_invite_code_input.update(cx, |input, cx| {
        input.set_placeholder(placeholder, window, cx)
    });
    cx.notify();
}

/// 清空邀请码草稿与高亮错误态，防止切换服务器/离开注册模式/成功后残留敏感邀请码。
fn clear_invite_draft(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    view.account_invite_code_input
        .update(cx, |input, cx| input.set_value(String::new(), window, cx));
    view.account_invite_error = false;
}

/// 读取当前表单的作用域；空输入回退到已保存的有效服务器地址，且与提交使用同一规范化规则。
pub(crate) fn current_account_request_scope(
    view: &MainConsoleView,
    cx: &Context<MainConsoleView>,
) -> AccountRequestScope {
    let input = view.server_url_input.read(cx).value();
    let effective = if input.trim().is_empty() {
        effective_server_url(view)
    } else {
        input.to_string()
    };
    AccountRequestScope {
        normalized_url: normalize_account_server_url(&effective),
        form_revision: view.account_form_revision,
    }
}

/// 任意表单编辑都推进修订号并使旧健康探测失效；提交作用域另在回调中比较，避免旧结果覆盖新表单。
pub(crate) fn bump_account_form_revision(view: &mut MainConsoleView) {
    view.account_form_revision = view.account_form_revision.wrapping_add(1);
    view.account_policy_probe_generation = view.account_policy_probe_generation.wrapping_add(1);
}

/// 拉起带请求代次保护的注册策略只读探测；旧代次响应绝不会覆盖新服务器结果。
pub(crate) fn trigger_registration_policy_probe(
    view: &mut MainConsoleView,
    debounce_ms: u64,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.account_busy.is_busy() {
        return;
    }
    view.account_policy_probe_generation = view.account_policy_probe_generation.wrapping_add(1);
    let generation = view.account_policy_probe_generation;
    if !view.account_register_mode {
        return;
    }
    let scope = current_account_request_scope(view, cx);
    let server_url = scope.normalized_url.clone();
    apply_registration_mode(view, RegistrationMode::Unknown, window, cx);
    if server_url.is_empty() {
        return;
    }
    let bridge = Arc::clone(&view.bridge);
    let url = server_url;
    cx.spawn(async move |this, cx| {
        if debounce_ms > 0 {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(debounce_ms))
                .await;
        }
        let still_current = this
            .update(cx, |view, cx| {
                view.account_policy_probe_generation == generation
                    && view.account_register_mode
                    && !view.account_busy.is_busy()
                    && current_account_request_scope(view, cx) == scope
            })
            .unwrap_or(false);
        if !still_current {
            return;
        }
        let result = cx
            .background_executor()
            .spawn(async move { bridge.probe_server_registration_policy(&url) })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            if view.account_policy_probe_generation != generation
                || !view.account_register_mode
                || view.account_busy.is_busy()
                || current_account_request_scope(view, cx) != scope
            {
                return;
            }
            let mode = result
                .as_ref()
                .map(|probe| probe.registration_mode)
                .unwrap_or(RegistrationMode::Unknown);
            apply_registration_mode(view, mode, window, cx);
        });
    })
    .detach();
}

/// 服务器地址输入变化：切换服务器时清理邀请码草稿；在注册模式下防抖重新探测策略。
pub(crate) fn on_server_url_changed(
    view: &mut MainConsoleView,
    new_url: String,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.account_busy.is_busy() {
        return;
    }
    bump_account_form_revision(view);
    if new_url != view.account_last_server_url {
        view.account_last_server_url = new_url;
        clear_invite_draft(view, window, cx);
        view.account_error = None;
    }
    if view.account_register_mode {
        trigger_registration_policy_probe(view, 350, window, cx);
    } else {
        view.account_policy_probe_generation = view.account_policy_probe_generation.wrapping_add(1);
        apply_registration_mode(view, RegistrationMode::Unknown, window, cx);
    }
}

/// 切换登录/注册模式：进入注册时立即探测注册策略，离开时失效在途探测并清空邀请码草稿。
pub(crate) fn toggle_register_mode(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.account_busy.is_busy() {
        return;
    }
    bump_account_form_revision(view);
    view.account_register_mode = !view.account_register_mode;
    view.account_error = None;
    view.account_invite_error = false;
    if view.account_register_mode {
        trigger_registration_policy_probe(view, 0, window, cx);
    } else {
        view.account_policy_probe_generation = view.account_policy_probe_generation.wrapping_add(1);
        clear_invite_draft(view, window, cx);
        apply_registration_mode(view, RegistrationMode::Unknown, window, cx);
    }
    cx.notify();
}

/// 获取当前生效的自建服务器地址（优先界面偏好，其次账号快照），供策略探测与登录注册共用。
pub(crate) fn effective_server_url(view: &MainConsoleView) -> String {
    let from_prefs = view.ui_prefs.server_url.trim();
    if !from_prefs.is_empty() {
        from_prefs.to_owned()
    } else {
        view.account_snapshot.server_url.trim().to_owned()
    }
}
