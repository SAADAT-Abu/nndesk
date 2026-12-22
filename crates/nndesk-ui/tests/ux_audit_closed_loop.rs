//! 终极 UI/UX 端到端体验闭环审计专项回归测试：
//! 1. `InputBridge::on_mouse_button` 鼠标按放对称释放与原按下屏 ID 保持（含 `?` 化简无幽灵抬起）；
//! 2. macOS Wave 3/5 真实能力（`CGVirtualDisplay` 虚拟屏 + 两阶段防窥真熄屏）绝不因 `DeviceOs::MacOs` 假禁用；
//! 3. `is_remote_paste_keystroke` 与 `ModifierMappingPolicy` 单一真值对齐（覆盖 `macOS -> Windows` 互换与 `Ctrl/Cmd+Shift+V`）；
//! 4. 远端剪贴板文件供给胶囊标题按本机系统展示原生粘贴快捷键（Windows `Ctrl+V` / macOS `⌘V` / Linux 极简摘要）；
//! 5. `MonitorPowerOff` 在 Windows（虚拟屏接管真熄屏 vs 无驱动回退黑幕布）与 macOS（全黑 Gamma 真熄屏）的人性化说明；
//! 6. 右下角 HUD 非对称 `SW/HW`、`HW/SW` 与网络详情连接中 `"--"` 占位真实性。
//!
//! @author kongweiguang

use gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton};
use nndesk_application::{
    HostPlatformCapabilities, KeyState, MacKeyMapping, MouseButton as ProtocolMouseButton,
    NormalizedCoord, ReliableInputEvent,
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, DeviceOs, PrivacyScreenMode, TelemetrySnapshot,
    TransportPathKind, VideoCodecKind,
};
use nndesk_ui::{
    InputBridge, OfferedRemoteFilesSummary, SessionFeature, evaluate_feature_capability,
    session::{
        NetworkPopoverInput, NetworkPopoverModel, SecurityStatusLevel,
        format_offered_files_bar_title, format_privacy_mode_hint,
        paste_and_drag_out::is_remote_paste_keystroke, resolve_security_status,
        telemetry_hud::format_hud_resolution_summary,
    },
};

/// 验证鼠标按下与释放严格成对，中途切换活跃屏编号时仍沿用按下时的 `display_id` 释放且绝不产出幽灵抬起。
#[test]
fn mouse_button_release_uses_pressed_display_symmetrically_without_ghost_release() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let p1 = NormalizedCoord::from_unit_f32(0.3, 0.4);
    let p2 = NormalizedCoord::from_unit_f32(0.6, 0.7);

    // 未曾按下直接抬起必须返回 None（无幽灵抬起）
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            Some(p1),
            AccessMode::FullControl,
        ),
        None
    );

    // 在 display 1 按下左键，随后传入 display 2 抬起：释放事件必须保持 display_id == 1
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Pressed,
            1,
            Some(p1),
            AccessMode::FullControl,
        ),
        Some(ReliableInputEvent::MouseButton {
            button: ProtocolMouseButton::Left,
            state: KeyState::Pressed,
            display_id: 1,
            pos: Some(p1),
        })
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            2,
            Some(p2),
            AccessMode::FullControl,
        ),
        Some(ReliableInputEvent::MouseButton {
            button: ProtocolMouseButton::Left,
            state: KeyState::Released,
            display_id: 1,
            pos: Some(p2),
        })
    );
    // 重复抬起保持静默忽略
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            1,
            Some(p2),
            AccessMode::FullControl,
        ),
        None
    );
}

/// 验证当 macOS 宿主机下发 Wave 3/5 真实能力（`supports_virtual_display = true`、`supports_privacy_screen = true`）时，
/// UI 能力矩阵与安全状态模型完全以能力真值为准，绝不按 `DeviceOs::MacOs` 硬编码假禁用。
#[test]
fn macos_real_capabilities_never_falsely_disabled_for_virtual_display_or_privacy_screen() {
    let mac_wave5_caps = HostPlatformCapabilities {
        supports_privacy_screen: true,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: true,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: true,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions: Vec::new(),
    };

    let vd = evaluate_feature_capability(
        SessionFeature::VirtualDisplay,
        Some(DeviceOs::MacOs),
        Some(&mac_wave5_caps),
    );
    assert!(vd.enabled);
    assert_eq!(vd.disabled_reason, None);

    let privacy = evaluate_feature_capability(
        SessionFeature::PrivacyScreen,
        Some(DeviceOs::MacOs),
        Some(&mac_wave5_caps),
    );
    assert!(privacy.enabled);
    assert_eq!(privacy.disabled_reason, None);

    // 未开启任何防护项且宿主机支持防窥 -> Attention（建议防护），开启后 -> Protected（已防护）
    assert_eq!(
        resolve_security_status(false, false, false, privacy.enabled).level,
        SecurityStatusLevel::Attention
    );
    assert_eq!(
        resolve_security_status(true, false, false, privacy.enabled).level,
        SecurityStatusLevel::Protected
    );
}

/// 验证 `is_remote_paste_keystroke` 与 `ModifierMappingPolicy` 完全一致，
/// 杜绝 `macOS -> Windows` 互换 `Ctrl ↔ Cmd` 时将 `Win+V` 误判为粘贴，并覆盖 `Ctrl/Cmd+Shift+V` 纯文本粘贴。
#[test]
fn remote_paste_keystroke_matches_modifier_mapping_policy_across_macos_and_windows() {
    let ctrl_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    let cmd_v = Keystroke {
        modifiers: Modifiers {
            platform: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    let ctrl_shift_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    let cmd_shift_v = Keystroke {
        modifiers: Modifiers {
            platform: true,
            shift: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    let ctrl_alt_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };

    // macOS 控制 Windows 且开启 Ctrl ↔ Cmd 互换：Cmd+V 映射为远端 Ctrl+V（命中），Ctrl+V 映射为 Win+V（不命中）
    assert!(is_remote_paste_keystroke(
        &cmd_v,
        Some(DeviceOs::Windows),
        DeviceOs::MacOs,
        MacKeyMapping::ctrl_command_swap(),
    ));
    assert!(!is_remote_paste_keystroke(
        &ctrl_v,
        Some(DeviceOs::Windows),
        DeviceOs::MacOs,
        MacKeyMapping::ctrl_command_swap(),
    ));
    // 默认映射下 macOS -> Windows：Ctrl+V 命中，Cmd+V 不命中
    assert!(is_remote_paste_keystroke(
        &ctrl_v,
        Some(DeviceOs::Windows),
        DeviceOs::MacOs,
        MacKeyMapping::default(),
    ));
    assert!(!is_remote_paste_keystroke(
        &cmd_v,
        Some(DeviceOs::Windows),
        DeviceOs::MacOs,
        MacKeyMapping::default(),
    ));

    // Ctrl+Shift+V / Cmd+Shift+V 纯文本粘贴同样触发抢同步，Ctrl+Alt+V 不误触发
    assert!(is_remote_paste_keystroke(
        &ctrl_shift_v,
        Some(DeviceOs::Windows),
        DeviceOs::Windows,
        MacKeyMapping::default(),
    ));
    assert!(is_remote_paste_keystroke(
        &cmd_shift_v,
        Some(DeviceOs::MacOs),
        DeviceOs::MacOs,
        MacKeyMapping::default(),
    ));
    assert!(!is_remote_paste_keystroke(
        &ctrl_alt_v,
        Some(DeviceOs::Windows),
        DeviceOs::Windows,
        MacKeyMapping::default(),
    ));
}

/// 验证远端剪贴板文件供给胶囊标题按本机系统准确呈现原生剪贴板粘贴提示（Windows `Ctrl+V`、macOS `⌘V`、Linux 无冗余提示）。
#[test]
fn offered_files_bar_title_matches_local_os_native_clipboard_paste_shortcut() {
    let single = OfferedRemoteFilesSummary {
        offer_id: 1,
        file_count: 1,
        primary_file_name: "design-spec.pdf".to_owned(),
        total_bytes: 2 * 1024 * 1024,
    };
    let multi = OfferedRemoteFilesSummary {
        offer_id: 2,
        file_count: 3,
        primary_file_name: "a.png".to_owned(),
        total_bytes: 0,
    };

    assert_eq!(
        format_offered_files_bar_title(&single, DeviceOs::Windows),
        "The remote copied “design-spec.pdf” (2.0 MB) · paste locally with Ctrl+V"
    );
    assert_eq!(
        format_offered_files_bar_title(&single, DeviceOs::MacOs),
        "The remote copied “design-spec.pdf” (2.0 MB) · paste locally with ⌘V"
    );
    assert_eq!(
        format_offered_files_bar_title(&single, DeviceOs::Linux),
        "The remote copied “design-spec.pdf” (2.0 MB)"
    );

    assert_eq!(
        format_offered_files_bar_title(&multi, DeviceOs::Windows),
        "The remote copied 3 files · paste locally with Ctrl+V"
    );
    assert_eq!(
        format_offered_files_bar_title(&multi, DeviceOs::MacOs),
        "The remote copied 3 files · paste locally with ⌘V"
    );
    assert_eq!(
        format_offered_files_bar_title(&multi, DeviceOs::Linux),
        "The remote copied 3 files"
    );
}

/// 验证「关闭物理屏（`MonitorPowerOff`）」与防窥模式说明精准区分 Windows 虚拟屏接管真熄屏、无驱动平滑回退与 macOS Gamma 真熄屏。
#[test]
fn privacy_mode_hint_reflects_virtual_display_takeover_fallback_and_macos_gamma_poweroff() {
    let win_takeover_off = format_privacy_mode_hint(
        PrivacyScreenMode::Off,
        Some(DeviceOs::Windows),
        true,
        true,
        false,
        None,
    );
    assert!(win_takeover_off.contains("real screen-off to a virtual display"));
    assert!(win_takeover_off.contains("Ctrl+Alt+P"));

    let win_fallback_active = format_privacy_mode_hint(
        PrivacyScreenMode::MonitorPowerOff,
        Some(DeviceOs::Windows),
        false,
        true,
        false,
        None,
    );
    assert!(win_fallback_active.contains("fell back smoothly"));
    assert!(win_fallback_active.contains("plain black privacy curtain"));

    let mac_gamma_active = format_privacy_mode_hint(
        PrivacyScreenMode::MonitorPowerOff,
        Some(DeviceOs::MacOs),
        true,
        true,
        false,
        None,
    );
    assert!(mac_gamma_active.contains("Gamma real screen-off"));
    assert!(mac_gamma_active.contains("⌃⌥P"));

    let disabled_hint = format_privacy_mode_hint(
        PrivacyScreenMode::Off,
        Some(DeviceOs::Linux),
        false,
        false,
        false,
        Some("Linux 被控端暂不支持隐私防窥黑屏"),
    );
    assert_eq!(disabled_hint, "Linux 被控端暂不支持隐私防窥黑屏");
}

/// 验证 HUD 摘要对单侧软编/软解降级诚实输出 `SW/HW` 与 `HW/SW`，且连接中态网络浮层编解码器展示 `"--"` 而非虚假 `"硬编 / 软解"`。
#[test]
fn hud_and_network_popover_truthfully_surface_asymmetric_hw_sw_and_connecting_placeholder() {
    let sw_enc_hw_dec = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        width: 2560,
        height: 1440,
        codec: Some(VideoCodecKind::Hevc),
        chroma: Some(ChromaSubsampling::Yuv444),
        host_hw_encode: Some(false),
        hw_accelerated: true,
        ..TelemetrySnapshot::default()
    };
    assert_eq!(
        format_hud_resolution_summary((2560, 1440), &sw_enc_hw_dec),
        "2560×1440 (2K) · HEVC SW/HW 4:4:4"
    );

    let hw_enc_sw_dec = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        width: 1920,
        height: 1080,
        codec: Some(VideoCodecKind::H264),
        chroma: Some(ChromaSubsampling::Yuv420),
        host_hw_encode: Some(true),
        hw_accelerated: false,
        ..TelemetrySnapshot::default()
    };
    assert_eq!(
        format_hud_resolution_summary((1920, 1080), &hw_enc_sw_dec),
        "1920×1080 · H.264 HW/SW"
    );

    let connecting = TelemetrySnapshot::default();
    let conn_model = NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry: &connecting,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.11",
    });
    assert_eq!(conn_model.codec_accel_label, "--");
}
