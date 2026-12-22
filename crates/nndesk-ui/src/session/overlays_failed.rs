//! 远程会话连接失败 / 异常中断覆盖层（`overlays` 子模块）：
//! 提供面向用户的分层可读中文主因提炼、针对性排障建议、等宽技术详情折叠展示、
//! 一键复制诊断文本以及克制的 Apple HIG 原生卡片视觉呈现。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::{
    is_graphics_capture_unsupported_reason, is_windows_access_denied_reason,
    strip_redundant_media_error_prefix,
};

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 连接失败卡片的分层展示数据模型（零 GPUI 渲染依赖，便于独立单测校验文案与归类）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailedCardPresentation {
    /// 面向用户的简明中文主因，剥离嵌套错误前缀与裸英文 COM 异常。
    pub summary: String,
    /// 可选的针对性排查建议，以柔和次级提示块展示。
    pub guidance: Option<&'static str>,
    /// 当原始错误包含底层技术细节（如 Win32 HRESULT / 英文 API 报错）时保留精简等宽诊断行。
    pub technical_detail: Option<String>,
}

/// 根据失败/中断原因区分锁屏安全桌面（`0x80070005`）、图形采集不支持（`0x887A0004`）、
/// 无活跃显示器、UIPI 高权限窗口与鉴权错误，返回聚焦“下一步怎么做”的简明排障建议（不复述主因）。
pub fn classify_failed_card_guidance(reason: &str) -> Option<&'static str> {
    let lower = reason.to_ascii_lowercase();
    if is_windows_access_denied_reason(reason)
        || reason.contains("锁屏")
        || lower.contains("lock screen")
    {
        return Some(
            "Suggestion: enable the “Background system service” in “Settings → General” on the host to control the lock screen and secure desktop directly, or unlock the remote first and retry.",
        );
    }
    if is_graphics_capture_unsupported_reason(reason) {
        return Some(
            "Suggestion: update both sides to the latest version (automatic capture downgrade is supported), or check the host graphics driver and avoid running inside a restricted nested remote desktop (RDP).",
        );
    }
    if reason.contains("未检测到任何活跃的桌面")
        || reason.contains("无可用活跃 DXGI 显示输出")
        || reason.contains("未检测到可用显示输出")
        || lower.contains("no active desktop detected")
        || lower.contains("no active dxgi display output")
        || lower.contains("no usable display output")
    {
        return Some(
            "Suggestion: wake the remote display, or enable a virtual display on the host and retry the connection.",
        );
    }
    if lower.contains("uipi")
        || lower.contains("sendinput")
        || reason.contains("高权限窗口")
        || reason.contains("管理员")
        || lower.contains("elevated window")
        || lower.contains("administrator")
    {
        return Some(
            "Suggestion: the remote foreground is an elevated administrator process (UIPI isolation). Enable the “Background system service” on the host or switch focus back to a normal window and retry.",
        );
    }
    if reason.contains("受信任设备免密接入")
        || reason.contains("TrustedPeerKey")
        || lower.contains("trusted device passwordless access")
    {
        return Some(
            "Suggestion: the peer has not added this computer as a trusted device, or both sides are not signed in to the same account. Exit to the console, enter the temporary PIN or unattended password, and reconnect.",
        );
    }
    if reason.contains("未启用所选鉴权方式")
        || lower.contains("not enabled the selected authentication method")
    {
        return Some(
            "Suggestion: confirm whether the peer enabled the temporary PIN or the unattended password, choose the matching verification method, and reconnect.",
        );
    }
    if reason.contains("鉴权")
        || reason.contains("PIN")
        || reason.contains("密码")
        || reason.contains("验证码")
        || lower.contains("authentication")
        || lower.contains("password")
    {
        return Some(
            "Tip: to use a different temporary PIN or unattended password, click Exit and start the connection again from the console.",
        );
    }
    None
}

/// 判断清理后的错误文本是否包含真正的底层技术异常（如 Win32 API 名或英文 COM 描述），
/// 仅在确实携带技术线索时才展示等宽诊断行，避免将新版被控端已润色的中文引导再重复展示一遍。
fn contains_raw_technical_detail(clean: &str) -> bool {
    let lower = clean.to_ascii_lowercase();
    lower.contains("d3d11createdevice")
        || lower.contains("duplicateoutput")
        || lower.contains("acquirenextframe")
        || lower.contains("createdxgifactory")
        || lower.contains("feature level")
        || lower.contains("not supported")
        || lower.contains("access is denied")
        || lower.contains("e_accessdenied")
        || lower.contains("dxgi_error_")
        || lower.contains("hresult")
}

/// 规范化旧版错误中的 Rust 鉴权枚举名，保证失败卡片主文案只展示稳定的中文业务术语。
///
/// 保留原始诊断复制文本不变，仅净化直接呈现给用户的 `summary`，避免旧被控端也导致界面泄漏。
fn localize_auth_method_enum_names(text: &str) -> String {
    text.replace("TrustedPeerKey", "Trusted device passwordless access")
        .replace("TemporaryPin", "Temporary PIN")
        .replace("UnattendedPassword", "Unattended password")
}

/// 将底层会话错误文本提炼为分层展示模型：主文一句点明原因，引导只讲下一步，底层英文/API 异常退居等宽诊断行。
///
/// 设计取舍：
/// - 连接旧版被控端（回传裸 `D3D11CreateDevice 失败 ... 0x887A0004`）时，自动提炼清晰中文主因并将底层异常下沉；
/// - 连接新版被控端（已格式化为可读中文建议）时，不重复生成冗余等宽技术块，保持卡片极简无重复语义。
pub fn build_failed_card_presentation(reason: &str) -> FailedCardPresentation {
    let trimmed = reason.trim();
    let clean = strip_redundant_media_error_prefix(trimmed);
    let guidance = classify_failed_card_guidance(trimmed);

    if is_graphics_capture_unsupported_reason(trimmed) {
        let summary =
            "The host graphics environment does not support hardware desktop capture (0x887A0004)."
                .to_owned();
        let technical_detail = contains_raw_technical_detail(clean).then(|| clean.to_owned());
        return FailedCardPresentation {
            summary,
            guidance,
            technical_detail,
        };
    }

    if is_windows_access_denied_reason(trimmed) {
        let summary =
            "The host screen capture was denied by the system (0x80070005); the remote may be on the lock screen or secure desktop.".to_owned();
        let technical_detail = contains_raw_technical_detail(clean).then(|| clean.to_owned());
        return FailedCardPresentation {
            summary,
            guidance,
            technical_detail,
        };
    }

    let localized_clean = localize_auth_method_enum_names(clean);
    let summary = if localized_clean.is_empty() {
        "The remote refused access or the connection was interrupted. Please retry later."
            .to_owned()
    } else {
        localized_clean
    };
    FailedCardPresentation {
        summary,
        guidance,
        technical_detail: None,
    }
}

/// 构造用于一键复制的结构化连接失败诊断信息（方便用户直接粘贴反馈或排障）。
pub fn build_failed_card_copy_text(title: &str, device_name: &str, raw_reason: &str) -> String {
    let clean = strip_redundant_media_error_prefix(raw_reason);
    let detail = if clean.is_empty() {
        raw_reason.trim()
    } else {
        clean
    };
    format!("Status: {title}\nTarget host: {device_name}\nDetails: {detail}")
}

/// 渲染认证失败、远端拒绝接入或媒体管线启动失败后的克制 Apple HIG 恢复卡片。
///
/// 视觉与交互设计原因：
/// - 弃用高饱和全框纯红描边，改用 `popup_border` + 柔和红色圆角图标徽章维持原生桌面克制层级；
/// - 将主因、排查建议轻底块与等宽技术详情清晰分层，内容区限高可滚确保小窗绝不裁切操作按钮；
/// - 左下角提供「复制详情」真实写入剪贴板并反馈结果，右下角提供「退出」与防连点「重试连接」。
pub(super) fn render_failed_card(
    view: &RemoteSessionView,
    title: &'static str,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let raw_reason = view
        .snapshot
        .last_error
        .clone()
        .unwrap_or_else(|| "The remote refused access or authentication failed. Please check the PIN/password and retry".to_owned());
    let model = build_failed_card_presentation(&raw_reason);
    let copy_payload = build_failed_card_copy_text(title, &view.device_name, &raw_reason);
    let retrying = view.reconnect_in_flight;
    let badge_bg = theme
        .danger
        .opacity(if theme.is_dark() { 0.16 } else { 0.10 });

    div()
        .id("session-failed-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(408.0))
                .max_w_full()
                .max_h(px(340.0))
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w(px(32.0))
                                .h(px(32.0))
                                .rounded(theme.radius_ctrl)
                                .bg(badge_bg)
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .size(px(16.0))
                                        .text_color(theme.danger),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(theme.text_heading)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(format!("Target host: {}", view.device_name)),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("session-failed-reason-scroll")
                        .max_h(px(172.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(model.summary),
                        )
                        .when_some(model.guidance, |body, hint| {
                            body.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(theme.radius_ctrl)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.surface_subtle)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(hint),
                            )
                        })
                        .when_some(model.technical_detail, |body, detail| {
                            body.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(theme.radius_sm)
                                    .bg(theme.surface_subtle)
                                    .font_family(ThemeTokens::mono_font_family())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.subtle)
                                    .child(detail),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-failed-copy")
                                .ghost()
                                .small()
                                .icon(IconName::Copy)
                                .label("Copy details")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    match view.bridge.copy_to_clipboard(&copy_payload) {
                                        Ok(()) => view.show_banner_note(
                                            "Copied connection diagnostic details",
                                            cx,
                                        ),
                                        Err(err) => view.show_error_banner(err, cx),
                                    }
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("session-failed-close")
                                        .small()
                                        .label("Exit")
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.disconnect_session("Close failed session", cx);
                                        })),
                                )
                                .child(
                                    Button::new("session-failed-retry")
                                        .primary()
                                        .small()
                                        .disabled(retrying)
                                        .label(if retrying {
                                            "Reconnecting…"
                                        } else {
                                            "Retry connection"
                                        })
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.trigger_reconnect_from_overlay(cx);
                                        })),
                                ),
                        ),
                ),
        )
        .into_any_element()
}
