//! 会话功能所需系统权限的领域归类与 UI 本地化边界。
//!
//! @author kongweiguang

use nndesk_application::ports::system::HostPlatformCapabilities;

use super::SessionFeature;

/// 将权限内部键或旧版中文标签映射为面向用户的简洁中文说明。
///
/// 设计约束：未知内部键只在 tracing 日志保留原始值，UI 统一显示通用中文提示，绝不泄露 `input_injection` 等原始键名。
pub fn localize_permission_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Required system permissions".to_owned();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "input_injection" | "accessibility" | "ax" | "辅助功能" => {
            "Accessibility (input control) permission".to_owned()
        }
        "screen_recording" | "screen_capture" | "screencapture" | "screen recording"
        | "屏幕录制" => "Screen recording permission".to_owned(),
        "system_audio"
        | "audio_capture"
        | "audio"
        | "system audio"
        | "system audio recording"
        | "系统音频"
        | "系统音频录制" => "System audio recording permission".to_owned(),
        "linux_display_session" => "Linux graphical desktop session".to_owned(),
        "wayland_screencast_portal" | "wayland_remote_desktop_portal" => {
            "Wayland screen sharing permission".to_owned()
        }
        "x11_display" => "X11 display connection permission".to_owned(),
        "uinput" => "Linux input injection permission (uinput)".to_owned(),
        "microphone" | "mic" | "麦克风" => "Microphone permission".to_owned(),
        _ => {
            // 未知值一律折叠为通用中文，绝不把内部键、下划线标识或旧版原始串透传到 UI。
            tracing::debug!(raw_permission = %trimmed, "Unknown permission keys are mapped to a generic hint");
            "Required system permissions".to_owned()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PermissionDomain {
    InputInjection,
    ScreenRecording,
    SystemAudio,
    LinuxDisplay,
    Microphone,
}

/// 将权限键/旧版标签归类为领域，未知键返回 `None`。
fn canonical_permission_domain(raw: &str) -> Option<PermissionDomain> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "input_injection" | "accessibility" | "ax" | "辅助功能" => {
            Some(PermissionDomain::InputInjection)
        }
        "screen_recording" | "screen_capture" | "screencapture" | "screen recording"
        | "屏幕录制" => Some(PermissionDomain::ScreenRecording),
        "system_audio"
        | "audio_capture"
        | "audio"
        | "system audio"
        | "system audio recording"
        | "系统音频"
        | "系统音频录制" => Some(PermissionDomain::SystemAudio),
        "linux_display_session"
        | "wayland_screencast_portal"
        | "wayland_remote_desktop_portal"
        | "x11_display" => Some(PermissionDomain::LinuxDisplay),
        "microphone" | "mic" | "麦克风" => Some(PermissionDomain::Microphone),
        _ => None,
    }
}

/// 每个功能仅关联自身真正需要的权限领域；宿主扬声器静音不依赖输入注入权限。
fn required_permission_domains(feature: SessionFeature) -> &'static [PermissionDomain] {
    const NONE: &[PermissionDomain] = &[];
    const INPUT: &[PermissionDomain] = &[PermissionDomain::InputInjection];
    const SCREEN: &[PermissionDomain] = &[PermissionDomain::ScreenRecording];
    const SYSTEM_AUDIO: &[PermissionDomain] = &[
        PermissionDomain::SystemAudio,
        PermissionDomain::ScreenRecording,
    ];
    const AUDIO_MIC: &[PermissionDomain] =
        &[PermissionDomain::SystemAudio, PermissionDomain::Microphone];
    match feature {
        SessionFeature::PrivacyScreen => SCREEN,
        SessionFeature::LockRemoteInput => INPUT,
        SessionFeature::HostMute => NONE,
        SessionFeature::VirtualDisplay | SessionFeature::CtrlAltDel | SessionFeature::Clipboard => {
            NONE
        }
        SessionFeature::SystemAudio | SessionFeature::VoiceIntercom => SYSTEM_AUDIO,
        SessionFeature::MicPassthrough => AUDIO_MIC,
        SessionFeature::DisplayModeSwitch
        | SessionFeature::DisplayScaleSwitch
        | SessionFeature::QuickLaunch
        | SessionFeature::RemoteTerminal => NONE,
    }
}

/// 仅为指定功能聚合与其相关的缺失权限提示，过滤无关权限并输出中文标签。
pub(super) fn format_missing_permission_hint(
    feature: SessionFeature,
    caps: &HostPlatformCapabilities,
) -> String {
    let required = required_permission_domains(feature);
    if required.is_empty() || caps.missing_permissions.is_empty() {
        return String::new();
    }
    tracing::debug!(
        ?feature,
        raw_missing = ?caps.missing_permissions,
        "Evaluate the permission hints needed for remote features"
    );
    let mut labels: Vec<String> = Vec::new();
    for raw in &caps.missing_permissions {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match canonical_permission_domain(trimmed) {
            Some(domain) if required.contains(&domain) => {
                let label = localize_permission_label(trimmed);
                if !labels.iter().any(|existing| existing == &label) {
                    labels.push(label);
                }
            }
            Some(_) => {}
            None => {
                tracing::debug!(
                    ?feature,
                    raw_permission = %trimmed,
                    "The unknown permission key did not match a known category; using a generic hint"
                );
                let generic = "Required system permissions".to_owned();
                if !labels.iter().any(|existing| existing == &generic) {
                    labels.push(generic);
                }
            }
        }
    }
    if labels.is_empty() {
        String::new()
    } else {
        format!(" (missing {})", labels.join(", "))
    }
}
