//! 远程协助左卡`本机协助凭证`视图：允许外部接入开关（关闭柔和降饱和并显示全局安全提示）、
//! 等宽协助票据复制、按鉴权策略动态切换 6 位临时 PIN 或无人值守专用状态槽，以及一致性底部主动作按钮。
//!
//! 纯展示语义状态模型拆离在 `console/quick_assist_local_model.rs`，保持单文件 `<480` 行高内聚。
//!
//! @author kongweiguang

#[path = "quick_assist_local_model.rs"]
mod model;

pub use model::*;

use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Focusable as _, FontWeight, Hsla, Pixels,
    SharedString, Stateful, TestSupportExt as _, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px, relative,
};

use crate::{
    console::{
        ConsoleNav, MainConsoleView, NoticeKind,
        quick_assist::{compact_ticket, format_pin},
        settings_tabs::{SettingStatusTone, setting_status_indicator},
        settings_view::SettingsTab,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

/// 告警/引导提示条构造参数，统一复用权限引导、暂停横幅与未设无人值守密码槽位的圆角边框与折行布局。
struct AlertBannerSpec {
    id: &'static str,
    min_h: Option<Pixels>,
    px_pad: f32,
    border_color: Hsla,
    icon: IconName,
    icon_color: Hsla,
    text: SharedString,
    text_color: Hsla,
    action_button: Option<AnyElement>,
}

/// 构造默认提示条规格，由调用方显式指定边框、图标与文本语义色以区分警告与中性暂停态。
fn banner_spec(
    id: &'static str,
    border_color: Hsla,
    icon: IconName,
    icon_color: Hsla,
    text: impl Into<SharedString>,
    text_color: Hsla,
) -> AlertBannerSpec {
    AlertBannerSpec {
        id,
        min_h: None,
        px_pad: 10.0,
        border_color,
        icon,
        icon_color,
        text: text.into(),
        text_color,
        action_button: None,
    }
}

/// 渲染左卡`本机协助凭证`：与右卡局域网发现 50% / 50% 并排对称，依据鉴权策略与入站开关动态呈现凭证与主操作。
pub fn render_local_device_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let allow_assist = view.settings_draft.access_policy.allow_incoming;
    let presentation = describe_local_assist_card(
        allow_assist,
        view.ui_prefs.assist_auth_mode,
        view.unattended_password_configured,
        is_valid_temporary_pin(&view.temporary_pin),
        is_valid_share_ticket(&view.share_ticket),
        &view.host_service_status,
    );
    let mut top_col = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(render_card_header(
            allow_assist,
            presentation.status_tag,
            presentation.status_tone,
            theme,
            cx,
        ));

    if let Some((summary, primary_perm)) = permission_banner_summary(&view.permission_state) {
        let btn = Button::new("assist-open-permission-settings")
            .ghost()
            .xsmall()
            .label("Grant access")
            .on_click(
                cx.listener(move |v, _, _, cx| open_permission_settings(v, &primary_perm, cx)),
            )
            .into_any_element();
        let mut spec = banner_spec(
            "assist-permission-readiness-bar",
            theme.warning,
            IconName::Shield,
            theme.warning,
            summary,
            theme.foreground,
        );
        spec.action_button = Some(btn);
        top_col = top_col.child(render_alert_banner(spec, theme));
    }
    if presentation.show_paused_banner {
        let spec = banner_spec(
            "assist-paused-banner",
            theme.border_strong,
            IconName::Shield,
            theme.muted,
            presentation.paused_banner_text,
            theme.muted,
        );
        top_col = top_col.child(render_alert_banner(spec, theme));
    } else if let Some(banner_text) = presentation.host_service_banner_text {
        let is_warning = presentation.status_tone == LocalAssistStatusTone::Warning;
        let spec = banner_spec(
            "assist-host-service-banner",
            if is_warning {
                theme.warning
            } else {
                theme.border_strong
            },
            if is_warning {
                IconName::CircleAlert
            } else {
                IconName::Shield
            },
            if is_warning {
                theme.warning
            } else {
                theme.muted
            },
            banner_text,
            if is_warning {
                theme.foreground
            } else {
                theme.muted
            },
        );
        top_col = top_col.child(render_alert_banner(spec, theme));
    }

    let credentials_active = allow_assist && presentation.host_service_ready;
    let credentials_col = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .opacity(if presentation.host_service_ready {
                    1.0
                } else {
                    0.52
                })
                .child(render_ticket_block(view, &presentation, theme, cx)),
        )
        .when(!allow_assist, |col| {
            // 暂停态用独立分组标题分隔仍可离线复制的票据与禁用的访问凭据，避免把两种权限混成同一操作区。
            col.child(
                div()
                    .id("assist-paused-access-divider")
                    .test_support()
                    .border_t_1()
                    .border_color(theme.border)
                    .pt(px(4.0))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child("The following credentials and sharing actions are paused"),
            )
        })
        .when(presentation.show_temp_pin_block, |col| {
            col.child(
                div()
                    .opacity(if credentials_active { 1.0 } else { 0.52 })
                    .child(render_temp_pin_block(view, &presentation, theme, cx)),
            )
        })
        .when(presentation.show_unattended_only_slot, |col| {
            col.child(
                div()
                    .opacity(if credentials_active { 1.0 } else { 0.52 })
                    .child(render_unattended_only_slot(
                        credentials_active,
                        presentation.unattended_only_ready,
                        theme,
                    )),
            )
        });

    panel_card(theme)
        .flex_1()
        .min_w(px(280.0))
        .justify_between()
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(top_col.child(credentials_col))
        .child(render_primary_action_button(&presentation, cx))
        .into_any_element()
}

/// 渲染左卡顶栏：标题、语义化状态胶囊与「允许外部接入」全局开关。
fn render_card_header(
    allow_assist: bool,
    status_tag: &'static str,
    status_tone: LocalAssistStatusTone,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let title = div()
        .text_size(theme.text_body)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child("This computer's assist credentials");
    let switch =
        Switch::new("assist-allow-incoming")
            .checked(allow_assist)
            .on_click(cx.listener(|v, checked: &bool, w, cx| {
                toggle_allow_incoming_assist(v, *checked, w, cx)
            }));
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(title)
                .child(render_status_pill(status_tag, status_tone, theme)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("Allow external access"),
                )
                .child(switch),
        )
        .into_any_element()
}

/// 按状态语义渲染卡片标题栏胶囊：就绪态使用柔蓝标签，警告态（待设密码/服务离线/服务断开）使用警告胶囊，其余使用中性灰胶囊。
fn render_status_pill(
    status_tag: &'static str,
    status_tone: LocalAssistStatusTone,
    theme: ThemeTokens,
) -> AnyElement {
    if status_tone == LocalAssistStatusTone::Ready {
        return soft_tag(theme, status_tag).into_any_element();
    }
    let dark = theme.is_dark();
    let (border, bg, fg) = if status_tone == LocalAssistStatusTone::Warning {
        (
            theme.warning.opacity(if dark { 0.42 } else { 0.32 }),
            theme.warning.opacity(if dark { 0.18 } else { 0.12 }),
            theme.warning_text,
        )
    } else {
        (theme.border, theme.background, theme.muted)
    };
    div()
        .px(px(6.0))
        .py(px(1.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(status_tag)
        .into_any_element()
}

/// 构造统一圆角描边槽位容器，供告警条与无人值守状态槽共用，避免重复边框样式定义。
fn slot_container(
    id: &'static str,
    px_pad: f32,
    border_color: Hsla,
    theme: ThemeTokens,
) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(px_pad))
        .py(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(border_color)
        .bg(theme.background)
}

/// 渲染通用提示条与告警槽位容器，确保窄窗下不截断多行文本。
fn render_alert_banner(spec: AlertBannerSpec, theme: ThemeTokens) -> AnyElement {
    let icon_box = div()
        .flex_shrink_0()
        .mt(px(1.5))
        .text_color(spec.icon_color)
        .child(Icon::new(spec.icon).size(px(14.0)));
    // 禁止单行 `.truncate()` 截断权限名称或状态说明，允许多行完整展示。
    let text_box = div()
        .flex_1()
        .min_w_0()
        .text_size(theme.text_xs)
        .line_height(relative(1.4))
        .text_color(spec.text_color)
        .child(spec.text);
    slot_container(spec.id, spec.px_pad, spec.border_color, theme)
        .when_some(spec.min_h, |box_el, h| box_el.min_h(h))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_start()
                .gap(px(7.0))
                .child(icon_box)
                .child(text_box),
        )
        .when_some(spec.action_button, |row, btn| {
            row.child(div().flex_shrink_0().child(btn))
        })
        .into_any_element()
}

/// 渲染带左侧标题与右侧状态副文案的凭证区块骨架，统一票据、临时 PIN 与无人值守槽位的纵向间距。
fn render_field_section(
    label: &'static str,
    right_header: AnyElement,
    body: AnyElement,
    theme: ThemeTokens,
) -> Div {
    let header = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(right_header);
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(header)
        .child(body)
}

/// 渲染等宽凭证展示槽（供 Iroh 票据与 6 位临时验证码复用统一圆角边框与操作区对齐）。
fn render_credential_box(
    height_px: f32,
    text: String,
    text_size_px: f32,
    font_weight: FontWeight,
    truncate_text: bool,
    trailing: AnyElement,
    theme: ThemeTokens,
) -> AnyElement {
    let mut text_el = div()
        .font_family(ThemeTokens::mono_font_family())
        .text_size(px(text_size_px))
        .font_weight(font_weight)
        .text_color(theme.foreground);
    if truncate_text {
        text_el = text_el.min_w_0().truncate();
    }
    div()
        .h(px(height_px))
        .px(px(12.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(text_el.child(text))
        .child(trailing)
        .into_any_element()
}

/// 构造凭证槽右侧轻量图标按钮（统一样式规格与禁用状态语义）。
fn small_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .disabled(disabled)
        .icon(icon)
        .tooltip(tooltip)
        .on_click(on_click)
}

/// 渲染「本机协助票据 (Iroh P2P)」及中继在线状态与单键复制按钮，复制前二次校验委派服务与票据有效性。
fn render_ticket_block(
    view: &MainConsoleView,
    presentation: &LocalAssistCardPresentation,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let relay_ready = presentation.host_service_ready && view.node_status.ready;
    let status_summary = if !presentation.host_service_ready && view.node_status.ready {
        presentation.status_tag.to_owned()
    } else {
        view.node_status.path_summary.clone()
    };
    let ticket_display = if view.share_ticket.trim().is_empty() {
        "Generating assist ticket…".to_owned()
    } else {
        compact_ticket(&view.share_ticket)
    };
    let header_status = div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(theme.text_xs)
        .text_color(if relay_ready {
            theme.muted
        } else {
            theme.warning_text
        })
        .child(status_dot(theme, relay_ready))
        .child(status_summary)
        .into_any_element();
    let copy_btn = small_icon_button(
        "assist-copy-ticket",
        IconName::Copy,
        "Copy full assist ticket",
        presentation.copy_ticket_disabled,
        cx.listener(|v, _, _, cx| {
            copy_verified_ticket(v, "Copied this computer's latest Iroh assist ticket", cx)
        }),
    )
    .into_any_element();
    let body = render_credential_box(
        40.0,
        ticket_display,
        13.5,
        FontWeight::SEMIBOLD,
        true,
        copy_btn,
        theme,
    );
    render_field_section(
        "This computer's assist ticket (Iroh P2P)",
        header_status,
        body,
        theme,
    )
    .into_any_element()
}

/// 渲染 6 位临时验证码槽位及轮换策略/混合模式副说明、复制、显隐、刷新按钮与初始化轻提示。
fn render_temp_pin_block(
    view: &MainConsoleView,
    presentation: &LocalAssistCardPresentation,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let pin_display = if view.pin_visible {
        format_pin(&view.temporary_pin)
    } else {
        "••• •••".to_owned()
    };
    let note = temp_pin_header_note(
        view.settings_draft.access_policy.pin_rotation,
        presentation.temp_pin_secondary_note,
    );
    let header_note = div()
        .text_size(theme.text_xs)
        .text_color(theme.subtle)
        .child(note)
        .into_any_element();
    let copy_btn = small_icon_button(
        "assist-copy-pin",
        IconName::Copy,
        "Copy 6-digit temporary PIN",
        presentation.copy_pin_disabled,
        cx.listener(|v, _, _, cx| copy_verified_pin(v, cx)),
    );
    let eye_btn = small_icon_button(
        "assist-toggle-pin-visibility",
        if view.pin_visible {
            IconName::EyeOff
        } else {
            IconName::Eye
        },
        if view.pin_visible {
            "Hide PIN"
        } else {
            "Show PIN"
        },
        false,
        cx.listener(|v, _, _, cx| {
            v.pin_visible = !v.pin_visible;
            cx.notify();
        }),
    );
    let refresh_btn = small_icon_button(
        "assist-refresh-pin",
        IconName::RefreshCw,
        "Refresh temporary PIN",
        presentation.refresh_pin_disabled || view.pin_refresh_busy,
        cx.listener(|v, _, _, cx| refresh_temporary_pin_async(v, cx)),
    );
    let actions = div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .child(copy_btn)
        .child(eye_btn)
        .child(refresh_btn)
        .into_any_element();
    let body = render_credential_box(
        44.0,
        pin_display,
        17.0,
        FontWeight::BOLD,
        false,
        actions,
        theme,
    );
    render_field_section("Temporary PIN", header_note, body, theme)
        .when(presentation.show_credential_initializing_hint, |col| {
            col.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child("The temporary PIN is initializing and can be copied once ready"),
            )
        })
        .into_any_element()
}

/// 渲染「仅无人值守密码」模式下的专用状态槽；入站暂停或委派服务未就绪时降级为中性说明，避免双告警或误导性绿点。
fn render_unattended_only_slot(
    credentials_active: bool,
    ready: bool,
    theme: ThemeTokens,
) -> AnyElement {
    let header_note = div()
        .text_size(theme.text_xs)
        .text_color(theme.subtle)
        .child("Unattended password · end-to-end encrypted")
        .into_any_element();
    let body = if !ready && credentials_active {
        let mut spec = banner_spec(
            "assist-unattended-only-slot",
            theme.warning,
            IconName::CircleAlert,
            theme.warning,
            "No unattended password set yet; external devices cannot verify connections for now",
            theme.foreground,
        );
        spec.min_h = Some(px(44.0));
        spec.px_pad = 12.0;
        render_alert_banner(spec, theme)
    } else {
        let slot = slot_container("assist-unattended-only-slot", 12.0, theme.border, theme)
            .min_h(px(44.0))
            .flex()
            .flex_col()
            .justify_center();
        if ready {
            let desc = div()
                .text_size(theme.text_xs)
                .line_height(relative(1.35))
                .text_color(theme.muted)
                .child("The temporary PIN is disabled; the other side connects with this computer's ticket and the unattended password");
            slot.gap(px(4.0))
                .child(setting_status_indicator(
                    "Unattended password access only",
                    if credentials_active {
                        SettingStatusTone::Success
                    } else {
                        SettingStatusTone::Muted
                    },
                    theme,
                ))
                .child(desc)
                .into_any_element()
        } else {
            slot.text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("No unattended password set yet")
                .into_any_element()
        }
    };
    render_field_section("Verification method", header_note, body, theme).into_any_element()
}

/// 渲染底部全宽主动作按钮，保持稳定 ID `assist-copy-and-share` 并统一收口前往安全设置与凭证复制动作。
fn render_primary_action_button(
    presentation: &LocalAssistCardPresentation,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let action = presentation.primary_action;
    let icon = match action {
        LocalAssistPrimaryAction::CopyShareBundle => IconName::Share2,
        LocalAssistPrimaryAction::CopyTicketOnly => IconName::Copy,
        LocalAssistPrimaryAction::GoToSecuritySettings => IconName::Settings,
    };
    let btn = Button::new("assist-copy-and-share")
        .w_full()
        .small()
        .disabled(presentation.primary_button_disabled)
        .icon(icon)
        .label(presentation.primary_button_label);
    let btn = if action == LocalAssistPrimaryAction::GoToSecuritySettings {
        btn.primary()
    } else {
        btn
    };

    btn.on_click(cx.listener(move |v, _, w, cx| match action {
        LocalAssistPrimaryAction::CopyShareBundle => copy_verified_share_bundle(v, cx),
        LocalAssistPrimaryAction::CopyTicketOnly => {
            copy_verified_ticket(v, "Copied this computer's latest assist ticket; the other side can connect with the unattended password", cx)
        }
        LocalAssistPrimaryAction::GoToSecuritySettings => {
            open_security_settings_tab(v, true, w, cx)
        }
    }))
    .into_any_element()
}

/// 在点击复制或刷新凭证前从桥接读取最新系统服务状态并执行门禁，阻止委派离线/断开/同步期分发陈旧缓存。
fn guard_copy_ready(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) -> bool {
    let latest_host_service = view.bridge.host_service_status();
    view.host_service_status = latest_host_service.clone();
    let allow_incoming = view.settings_draft.access_policy.allow_incoming;
    if let Some(reason) = copy_guard_rejection_notice(allow_incoming, &latest_host_service) {
        view.show_notice(NoticeKind::Info, reason, cx);
        return false;
    }
    true
}

/// 仅用实时委派服务状态守卫票据复制，避免暂停外部接入时误拦离线寻址，同时拒绝陈旧缓存。
fn guard_ticket_copy_ready(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) -> bool {
    let latest_host_service = view.bridge.host_service_status();
    view.host_service_status = latest_host_service.clone();
    if let Some(reason) = ticket_copy_guard_rejection_notice(&latest_host_service) {
        view.show_notice(NoticeKind::Info, reason, cx);
        return false;
    }
    true
}

/// 校验委派服务与本机协助票据有效性后写入剪贴板，避免未就绪或陈旧缓存文本误复制。
fn copy_verified_ticket(
    view: &mut MainConsoleView,
    success_message: &'static str,
    cx: &mut Context<MainConsoleView>,
) {
    if !guard_ticket_copy_ready(view, cx) {
        return;
    }
    let latest = view.bridge.local_share_ticket();
    view.share_ticket = latest.clone();
    if !is_valid_share_ticket(&latest) {
        view.show_notice(NoticeKind::Info, CREDENTIAL_NOT_READY_NOTICE, cx);
        return;
    }
    let success_message = if view.settings_draft.access_policy.allow_incoming {
        success_message
    } else {
        PAUSED_TICKET_COPY_SUCCESS_NOTICE
    };
    view.copy_text(&latest, success_message, cx);
}

/// 校验委派服务与 6 位临时验证码有效性后写入剪贴板，防止服务离线或端点拒绝时复制旧验证码。
fn copy_verified_pin(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if !guard_copy_ready(view, cx) {
        return;
    }
    let latest_pin = view.bridge.local_temporary_pin();
    view.temporary_pin = latest_pin.clone();
    if !is_valid_temporary_pin(&latest_pin) {
        view.show_notice(NoticeKind::Info, CREDENTIAL_NOT_READY_NOTICE, cx);
        return;
    }
    view.copy_text(&latest_pin, "Copied the latest 6-digit temporary PIN", cx);
}

/// 校验委派服务与票据/临时验证码均就绪后组合复制分享口令，杜绝陈旧凭证混入剪贴板。
fn copy_verified_share_bundle(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if !guard_copy_ready(view, cx) {
        return;
    }
    let latest = view.bridge.local_share_ticket();
    view.share_ticket = latest.clone();
    let latest_pin = view.bridge.local_temporary_pin();
    view.temporary_pin = latest_pin.clone();
    if !is_valid_share_ticket(&latest) || !is_valid_temporary_pin(&latest_pin) {
        view.show_notice(NoticeKind::Info, CREDENTIAL_NOT_READY_NOTICE, cx);
        return;
    }
    let bundle = format!(
        "nnDesk quick connect\nTicket: {latest}\nPIN: {}",
        format_pin(&latest_pin)
    );
    view.copy_text(
        &bundle,
        "Copied the latest share invite; you can send it directly via WeChat or Feishu",
        cx,
    );
}

/// 打开缺失系统权限对应的系统设置面板，并立即刷新本机权限巡检快照。
fn open_permission_settings(
    view: &mut MainConsoleView,
    primary_perm: &str,
    cx: &mut Context<MainConsoleView>,
) {
    match view.bridge.open_permission_settings(primary_perm) {
        Ok(()) => {
            view.permission_state = view.bridge.platform_permission_state();
            view.show_notice(
                NoticeKind::Info,
                "Opened the system permission settings; it becomes ready automatically once authorized",
                cx,
            );
        }
        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
    }
}

/// 从左卡「本机协助凭证」直达「设置 → 安全」分页，同步安全分页快照并在需要时聚焦无人值守密码输入框。
fn open_security_settings_tab(
    view: &mut MainConsoleView,
    focus_password_input: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    view.active_modal = None;
    view.pending_root_focus = !focus_password_input;
    view.update_status = view.bridge.update_status();
    view.settings_tab = SettingsTab::Security;
    view.select_nav(ConsoleNav::Settings, cx);
    view.sync_security_tab_snapshot();
    if focus_password_input {
        let input_focus = view.unattended_password_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
    }
}

/// 切换「允许外部接入」并落盘；保存失败时自动回滚至持久化值并反馈错误。
fn toggle_allow_incoming_assist(
    view: &mut MainConsoleView,
    next: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.commit_settings_change(
        |draft| draft.access_policy.allow_incoming = next,
        window,
        cx,
    ) {
        let msg = if next {
            "External device access enabled"
        } else {
            "External device access paused"
        };
        view.show_notice(NoticeKind::Info, msg, cx);
    } else {
        let err = view
            .last_settings_error()
            .unwrap_or("Failed to save settings")
            .to_owned();
        view.settings_draft.access_policy.allow_incoming =
            view.bridge.settings().access_policy.allow_incoming;
        view.show_notice(NoticeKind::Error, format!("Switch failed: {err}"), cx);
    }
}

/// 在后台线程刷新 6 位临时验证码，内置防重入与委派就绪度守卫避免无效请求或状态撕裂。
fn refresh_temporary_pin_async(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if view.pin_refresh_busy || !guard_copy_ready(view, cx) {
        return;
    }
    view.pin_refresh_busy = true;
    cx.notify();
    let bridge = std::sync::Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_executor()
            .spawn(async move { bridge.refresh_temporary_pin() })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.pin_refresh_busy = false;
            match res {
                Ok(pin) => {
                    view.temporary_pin = pin;
                    view.show_notice(
                        NoticeKind::Success,
                        "Refreshed the 6-digit temporary PIN",
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            }
        });
    })
    .detach();
}
