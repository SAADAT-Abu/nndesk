//! 远程协助左卡「本机协助凭证」纯展示状态模型与权限巡检摘要映射，供视图渲染与外置单测共享。
//!
//! 将入站开关、鉴权模式、无人值守密码配置态及临时凭证就绪态收敛为单一不可变展示快照，
//! 避免分支散落导致主按钮、状态标签与提示槽语义撕裂。
//!
//! @author kongweiguang

use nndesk_application::ports::system::PlatformPermissionState;
use nndesk_domain::{DeviceOs, PinRotationPolicy};

use crate::{
    bridge::{AssistAuthMode, HostServiceStatusSnapshot},
    session::{capabilities::localize_permission_label, input_bridge::current_local_os},
};

/// 已暂停外部接入时在凭证卡顶部展示的统一安全提示文案。
const PAUSED_BANNER_TEXT: &str = "External temporary PINs and the unattended password are paused; only authorized trusted devices can connect to this computer. This computer's ticket only provides the direct address and node identity, with no access authorization";

/// 暂停外部接入时复制票据的成功提示，明确票据只用于离线寻址而非授权。
pub const PAUSED_TICKET_COPY_SUCCESS_NOTICE: &str = "Copied this computer's ticket, only for addressing trusted/same-account devices; external access is currently paused";

/// 协助凭证尚未生成或仍为占位值时点击复制统一提示文案。
pub(super) const CREDENTIAL_NOT_READY_NOTICE: &str =
    "The assist credentials are not ready yet, please wait";

/// 委派模式下后台系统服务尚未收敛就绪时，点击复制/刷新动作的统一拦截提示文案。
const HOST_SERVICE_CONNECTING_NOTICE: &str = "The background system service is connecting or syncing its config; assist credentials are unavailable until it is ready";
const HOST_SERVICE_OFFLINE_NOTICE: &str =
    "The background system service is not running. Please restore the service first";
const HOST_SERVICE_DISCONNECTED_NOTICE: &str = "The background system service connection failed or endpoint verification did not pass. Wait for it to reconnect or retry in “Settings → General”";
const PAUSED_ACTION_NOTICE: &str =
    "External device access is paused, so assist credentials are unavailable";

/// 左卡标题栏状态胶囊的语义色调，严格映射 `ThemeTokens` 中的强调、警告与中性令牌。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalAssistStatusTone {
    Ready,
    Warning,
    Muted,
}

/// 后台系统服务委派就绪度：区分普通本地托管模式与委派模式下的就绪、连接/同步中、离线和断连异常态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DelegatedHostReadiness {
    /// 非委派普通模式，由桌面主进程直接承担本地被控与凭证生成。
    NotDelegated,
    /// 委派模式且服务运行中、IPC 控制通道在线并已完成配置修订收敛。
    Ready,
    /// 委派服务正在启动、建立连接或同步配置，尚未达到 `Ready` 收敛态。
    Connecting,
    /// 委派服务已停用、停用中或已卸载（待重启切回普通模式）。
    Offline,
    /// 委派服务控制通道断开或端点身份校验被拒绝（`EndpointRejected`）。
    Disconnected,
}

/// 左卡「本机协助凭证」底部全宽主按钮执行的业务动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalAssistPrimaryAction {
    CopyShareBundle,
    CopyTicketOnly,
    GoToSecuritySettings,
}

/// 左卡「本机协助凭证」完整展示投影，由入站开关、鉴权模式、无人值守密码、凭证就绪态及委派服务就绪度唯一推导。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalAssistCardPresentation {
    pub status_tag: &'static str,
    pub status_tone: LocalAssistStatusTone,
    pub host_service_ready: bool,
    pub host_service_banner_text: Option<&'static str>,
    pub show_paused_banner: bool,
    pub paused_banner_text: &'static str,
    pub show_temp_pin_block: bool,
    pub temp_pin_secondary_note: Option<&'static str>,
    pub show_unattended_only_slot: bool,
    pub unattended_only_ready: bool,
    pub show_credential_initializing_hint: bool,
    pub copy_ticket_disabled: bool,
    pub copy_pin_disabled: bool,
    pub refresh_pin_disabled: bool,
    pub primary_action: LocalAssistPrimaryAction,
    pub primary_button_label: &'static str,
    pub primary_button_disabled: bool,
}

/// 从 `HostServiceStatusSnapshot` 纯函数推导当前委派模式就绪度。
///
/// 设计原因：委派激活期间（`delegated_active == true`），`ServiceHostClient` 缓存快照仍可能保留
/// 上一周期的旧票据或旧 PIN；必须先确认 SCM 未停用/停止、IPC 已达到收敛在线且配置修订已同步，
/// 方可放行「可被接入」展示与复制动作，避免在离线、断线、重启或端点被拒时分发陈旧凭证。
pub fn classify_delegated_host_readiness(
    host_service: &HostServiceStatusSnapshot,
) -> DelegatedHostReadiness {
    if !host_service.delegated_active {
        return DelegatedHostReadiness::NotDelegated;
    }
    if host_service.stopping
        || (host_service.supported && !host_service.installed)
        || (!host_service.running && !host_service.starting)
    {
        return DelegatedHostReadiness::Offline;
    }
    if host_service.starting {
        return DelegatedHostReadiness::Connecting;
    }
    if !host_service.ipc_online {
        return if host_service.ipc_connection_failed {
            DelegatedHostReadiness::Disconnected
        } else {
            DelegatedHostReadiness::Connecting
        };
    }
    if host_service.desired_config_revision > host_service.synced_config_revision {
        return DelegatedHostReadiness::Connecting;
    }
    DelegatedHostReadiness::Ready
}

/// 校验点击复制或刷新凭证时是否允许放行，阻断时返回诚实提示文案。
///
/// 约束：点击回调必须用实时桥接状态再次调用本门禁，防止 UI 按钮状态与底层快照存在瞬时窗口差时
/// 将委派服务离线或端点拒绝前的旧票据/旧 PIN 写入剪贴板。
pub fn copy_guard_rejection_notice(
    allow_incoming: bool,
    host_service: &HostServiceStatusSnapshot,
) -> Option<&'static str> {
    if !allow_incoming {
        return Some(PAUSED_ACTION_NOTICE);
    }
    ticket_copy_guard_rejection_notice(host_service)
}

/// 仅校验委派服务就绪度的票据复制门禁，不把「暂停外部接入」误判为票据不可离线寻址。
///
/// PIN、刷新和完整分享口令仍经过 `copy_guard_rejection_notice`；此处独立拆分是为了让票据复制
/// 在暂停态可用，同时继续阻止服务离线或配置未收敛时泄露陈旧缓存票据。
pub fn ticket_copy_guard_rejection_notice(
    host_service: &HostServiceStatusSnapshot,
) -> Option<&'static str> {
    match classify_delegated_host_readiness(host_service) {
        DelegatedHostReadiness::NotDelegated | DelegatedHostReadiness::Ready => None,
        DelegatedHostReadiness::Connecting => Some(HOST_SERVICE_CONNECTING_NOTICE),
        DelegatedHostReadiness::Offline => Some(HOST_SERVICE_OFFLINE_NOTICE),
        DelegatedHostReadiness::Disconnected => Some(HOST_SERVICE_DISCONNECTED_NOTICE),
    }
}

/// 校验 6 位临时验证码是否已就绪，拒绝 `"------"`、空串或非纯数字占位文本写入剪贴板。
pub fn is_valid_temporary_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|b| b.is_ascii_digit())
}

/// 校验本机协助票据是否已生成有效负载，避免初始化占位串或空白字符串被误复制。
pub fn is_valid_share_ticket(ticket: &str) -> bool {
    let t = ticket.trim();
    !t.is_empty()
        && !t.contains("...")
        && !t.contains('…')
        && !t.chars().all(|c| c == '-')
        && (t.contains("nnd") || t.len() >= 8)
}

/// 依据外部接入开关、鉴权模式、无人值守密码配置、凭证就绪态及委派服务就绪度，推导左卡完整展示语义。
///
/// 权衡：当 `allow_incoming == false` 时保留「已暂停」安全态并禁用 PIN、刷新及完整分享，
/// 但服务就绪且票据有效时允许复制仅含寻址信息的票据；当 `allow_incoming == true`
/// 但委派后台服务未就绪（离线、断开/端点校验拒绝、启动/连接/同步中）时，状态胶囊如实降级为服务状态、
/// 展示横幅说明并禁用所有凭证复制与刷新动作，同时保留「前往安全设置」导航入口不被阻塞。
pub fn describe_local_assist_card(
    allow_incoming: bool,
    auth_mode: AssistAuthMode,
    unattended_configured: bool,
    pin_ready: bool,
    ticket_ready: bool,
    host_service: &HostServiceStatusSnapshot,
) -> LocalAssistCardPresentation {
    let readiness = classify_delegated_host_readiness(host_service);
    let host_service_ready = matches!(
        readiness,
        DelegatedHostReadiness::NotDelegated | DelegatedHostReadiness::Ready
    );

    let (
        ready_status_tag,
        ready_status_tone,
        show_temp_pin_block,
        temp_pin_secondary_note,
        show_unattended_only_slot,
        unattended_only_ready,
        primary_action,
        primary_button_label,
    ) = match auth_mode {
        AssistAuthMode::PinOnly => (
            "Accepting connections",
            LocalAssistStatusTone::Ready,
            true,
            None,
            false,
            false,
            LocalAssistPrimaryAction::CopyShareBundle,
            "Copy share invite",
        ),
        AssistAuthMode::Both => (
            "Accepting connections",
            LocalAssistStatusTone::Ready,
            true,
            Some(if unattended_configured {
                "Unattended password also supported"
            } else {
                "No unattended password set"
            }),
            false,
            false,
            LocalAssistPrimaryAction::CopyShareBundle,
            "Copy share invite",
        ),
        AssistAuthMode::UnattendedOnly => {
            if unattended_configured {
                (
                    "Accepting connections",
                    LocalAssistStatusTone::Ready,
                    false,
                    None,
                    true,
                    true,
                    LocalAssistPrimaryAction::CopyTicketOnly,
                    "Copy assist ticket",
                )
            } else {
                (
                    "Password needed",
                    LocalAssistStatusTone::Warning,
                    false,
                    None,
                    true,
                    false,
                    LocalAssistPrimaryAction::GoToSecuritySettings,
                    "Go to security settings",
                )
            }
        }
    };

    let (status_tag, status_tone, host_service_banner_text) = if !allow_incoming {
        ("Paused", LocalAssistStatusTone::Muted, None)
    } else if !host_service_ready {
        match readiness {
            DelegatedHostReadiness::Connecting => {
                let banner = if host_service.starting {
                    "The background system service is starting; assist credentials cannot be copied or used until it is ready"
                } else if host_service.ipc_online
                    && host_service.desired_config_revision > host_service.synced_config_revision
                {
                    "The background system service is syncing the latest config; assist credentials cannot be copied or used until it is ready"
                } else {
                    "The background system service is establishing its control connection; assist credentials cannot be copied or used until it is ready"
                };
                (
                    "Connecting to service",
                    LocalAssistStatusTone::Muted,
                    Some(banner),
                )
            }
            DelegatedHostReadiness::Offline => {
                let banner = if host_service.stopping {
                    "The background system service is being disabled; external access and copying valid assist credentials are unavailable until it finishes"
                } else if host_service.supported && !host_service.installed {
                    "The background system service has been uninstalled. Restart nnDesk to switch back to normal mode before sharing assist credentials"
                } else {
                    "The background system service is not running. Start the service in “Settings → General” before sharing assist credentials"
                };
                (
                    "Service offline",
                    LocalAssistStatusTone::Warning,
                    Some(banner),
                )
            }
            DelegatedHostReadiness::Disconnected => (
                "Service disconnected",
                LocalAssistStatusTone::Warning,
                Some(
                    "The background system service connection failed or endpoint verification did not pass. Wait for it to reconnect or retry the connection in “Settings → General”",
                ),
            ),
            DelegatedHostReadiness::NotDelegated | DelegatedHostReadiness::Ready => {
                unreachable!(
                    "host_service_ready == false only covers the not-ready delegated state"
                )
            }
        }
    } else {
        (ready_status_tag, ready_status_tone, None)
    };

    let (
        copy_ticket_disabled,
        copy_pin_disabled,
        refresh_pin_disabled,
        show_credential_initializing_hint,
        primary_button_disabled,
    ) = if !allow_incoming {
        (
            !host_service_ready || !ticket_ready,
            true,
            true,
            false,
            true,
        )
    } else if !host_service_ready {
        let primary_disabled = !matches!(
            primary_action,
            LocalAssistPrimaryAction::GoToSecuritySettings
        );
        (true, true, true, false, primary_disabled)
    } else {
        let needs_pin = show_temp_pin_block;
        let primary_disabled = match primary_action {
            LocalAssistPrimaryAction::CopyShareBundle => !ticket_ready || !pin_ready,
            LocalAssistPrimaryAction::CopyTicketOnly => !ticket_ready,
            LocalAssistPrimaryAction::GoToSecuritySettings => false,
        };
        (
            !ticket_ready,
            !needs_pin || !pin_ready,
            !needs_pin,
            needs_pin && !pin_ready,
            primary_disabled,
        )
    };

    LocalAssistCardPresentation {
        status_tag,
        status_tone,
        host_service_ready,
        host_service_banner_text,
        show_paused_banner: !allow_incoming,
        paused_banner_text: if allow_incoming {
            ""
        } else {
            PAUSED_BANNER_TEXT
        },
        show_temp_pin_block,
        temp_pin_secondary_note,
        show_unattended_only_slot,
        unattended_only_ready,
        show_credential_initializing_hint,
        copy_ticket_disabled,
        copy_pin_disabled,
        refresh_pin_disabled,
        primary_action,
        primary_button_label,
        primary_button_disabled,
    }
}

/// 依据本机权限巡检结果生成远程协助凭证卡内的权限就绪引导条文案与首选跳转权限项。
///
/// 仅当 `missing_permissions` 非空时返回 `Some((summary, primary_permission))`；
/// 展示文案一律由缺失权限重新生成本地化标签，忽略可能携带原始键的旧版 `guidance`。
/// `primary_permission` 仅供「去授权」动作内部路由，绝不能直接渲染到界面。
pub fn permission_banner_summary(state: &PlatformPermissionState) -> Option<(String, String)> {
    let primary = state
        .missing_permissions
        .iter()
        .find(|item| !item.trim().is_empty())?
        .trim()
        .to_owned();
    let mut labels: Vec<String> = Vec::new();
    for raw in &state.missing_permissions {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let label = localize_permission_label(trimmed);
        if !labels.iter().any(|existing| existing == &label) {
            labels.push(label);
        }
    }
    // 旧版 guidance 可能直接拼接 input_injection 等内部键；为保证 UI 零泄漏，这里不复用它。
    let summary = format!(
        "System permissions ({}) must be granted before this computer can be controlled",
        labels.join(", ")
    );
    Some((summary, primary))
}

/// 返回打开系统权限设置后的引导提示文案；macOS 额外提示 ad-hoc 签名升级后移除旧 TCC 条目并重启。
///
/// 设计原因：`permission_banner_summary()` 为防泄漏内部权限键刻意忽略平台原始 `guidance`，
/// 将 macOS 升级恢复指引独立收口于点击「去授权」后的即时提示，既保持安全隔离又确保用户可见。
pub fn permission_settings_opened_notice_for(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::MacOs => {
            "Opened the system permission settings. If the permission stops working after an upgrade, remove the old nnDesk entry, add and authorize the current app again, then restart nnDesk."
        }
        _ => {
            "Opened the system permission settings; it becomes ready automatically once authorized"
        }
    }
}

/// 按当前编译目标平台返回打开系统权限设置后的引导提示文案。
pub fn permission_settings_opened_notice() -> &'static str {
    permission_settings_opened_notice_for(current_local_os())
}

/// 将领域层的临时验证码轮换策略与可选副说明组合为右对齐辅助文案。
pub(super) fn temp_pin_header_note(
    policy: PinRotationPolicy,
    secondary_note: Option<&'static str>,
) -> String {
    let base = match policy {
        PinRotationPolicy::EveryMinutes(mins) => {
            format!("Rotates automatically every {mins} minutes · end-to-end encrypted")
        }
        PinRotationPolicy::PerSession => {
            "Rotates automatically after each connection · end-to-end encrypted".to_owned()
        }
        PinRotationPolicy::Disabled => "Rotated manually · end-to-end encrypted".to_owned(),
    };
    match secondary_note {
        Some(note) => format!("{base} · {note}"),
        None => base,
    }
}
