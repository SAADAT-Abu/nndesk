//! 虚拟外设驱动设置卡片与会话语音控制（虚拟麦克风 / 语音对讲）专项单元测试。
//!
//! 覆盖：
//! 1. `SessionFeature::MicPassthrough` 与 `SessionFeature::VoiceIntercom` 能力矩阵独立判定及引导文案；
//! 2. `SystemControlAckTracker` 对 `VoiceIntercom` 回执、8 秒超时、会话重置及与 `MicPassthrough` 互斥联动；
//! 3. 设置页「虚拟外设与驱动」状态格式化、动作决策矩阵与 `InMemoryUiBridge` 驱动维护闭环。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{
    HostPlatformCapabilities, SystemControlKind, ports::storage::AppSettings,
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use nndesk_ui::{
    BannerTone, DriverChoiceOption, DriverReadiness, InMemoryUiBridge, PeripheralDriverSnapshot,
    SessionFeature, SystemControlAck, SystemControlAckTracker, UiAppBridge,
    VirtualAudioDriverSummary, VirtualDisplayDriverSummary,
    console::settings_drivers::{
        AudioDriverAction, DRIVER_AUTO_VALUE, DisplayDriverAction, DriverActionTarget,
        DriverBusyState, build_audio_driver_select_items, build_display_driver_select_items,
        format_virtual_audio_status, format_virtual_display_status, resolve_audio_driver_action,
        resolve_display_driver_action,
    },
    evaluate_feature_capability,
    session::topbar::{TopbarMicClickAction, resolve_topbar_mic_button_state},
};

#[test]
fn voice_capability_matrix_independently_gates_virtual_mic_and_voice_intercom() {
    // 典型场景：Windows 被控端有物理扬声器但未装虚拟声卡 -> 禁用虚拟麦克风，放行语音对讲
    let no_virtual_mic_caps = HostPlatformCapabilities {
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_virtual_display: false,
        ..Default::default()
    };

    let mic_decision = evaluate_feature_capability(
        SessionFeature::MicPassthrough,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(!mic_decision.enabled);
    assert_eq!(mic_decision.badge_or_default(), "Virtual sound card needed");
    let mic_reason = mic_decision.disabled_reason.as_deref().unwrap_or_default();
    assert!(
        mic_reason.contains("Settings → Drivers"),
        "虚拟麦克风禁用原因应引导至被控端设置页：{mic_reason}"
    );

    let intercom_decision = evaluate_feature_capability(
        SessionFeature::VoiceIntercom,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(
        intercom_decision.enabled,
        "无虚拟声卡时仍应允许扬声器语音对讲"
    );

    // 虚拟显示器禁用提示同步引导到被控端「设置 → 驱动」一键安装
    let vd_decision = evaluate_feature_capability(
        SessionFeature::VirtualDisplay,
        Some(DeviceOs::Windows),
        Some(&no_virtual_mic_caps),
    );
    assert!(!vd_decision.enabled);
    assert_eq!(
        vd_decision.badge_or_default(),
        "Virtual display driver needed"
    );
    let vd_reason = vd_decision.disabled_reason.as_deref().unwrap_or_default();
    assert!(vd_reason.contains("Settings → Drivers"));

    // 反向场景：无扬声器但具备虚拟声卡 -> 允许虚拟麦克风，禁用语音对讲
    let no_speaker_caps = HostPlatformCapabilities {
        supports_mic_passthrough: true,
        supports_voice_intercom: false,
        ..Default::default()
    };
    assert!(
        evaluate_feature_capability(
            SessionFeature::MicPassthrough,
            Some(DeviceOs::Windows),
            Some(&no_speaker_caps)
        )
        .enabled
    );
    let disabled_intercom = evaluate_feature_capability(
        SessionFeature::VoiceIntercom,
        Some(DeviceOs::Windows),
        Some(&no_speaker_caps),
    );
    assert!(!disabled_intercom.enabled);
    assert_eq!(disabled_intercom.badge_or_default(), "Not supported");
}

#[test]
fn ack_tracker_voice_intercom_mutual_exclusion_timeout_and_reset() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. 先开启虚拟麦克风并收到成功回执
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let mic_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(mic_ok.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.voice_intercom_enabled);

    // 2. 开启语音对讲：若被控端拒绝，绝不撕裂已开启的虚拟麦克风状态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    assert!(tracker.pending_voice_intercom.is_some());
    assert!(tracker.mic_passthrough_enabled);
    let intercom_err = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: false,
        detail: Some("被控端扬声器设备忙".to_owned()),
    });
    assert_eq!(intercom_err.tone, BannerTone::Error);
    assert!(!tracker.voice_intercom_enabled);
    assert!(tracker.mic_passthrough_enabled);
    assert!(tracker.pending_voice_intercom.is_none());

    // 3. 再次开启语音对讲并收到成功回执 -> 语音对讲开启且虚拟麦克风同步互斥关闭
    let _ = tracker.begin_voice_intercom_at(true, t0);
    let intercom_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert_eq!(intercom_ok.tone, BannerTone::Success);
    assert!(tracker.voice_intercom_enabled);
    assert!(!tracker.mic_passthrough_enabled);

    // 4. 再开启虚拟麦克风并收到成功回执 -> 虚拟麦克风开启且语音对讲同步互斥关闭
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let mic_again = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(mic_again.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.voice_intercom_enabled);

    // 5. 语音对讲挂起超 8 秒自动超时清理，不翻转状态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    assert!(tracker.has_any_pending());
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(
        expired[0].message.contains("voice chat"),
        "{}",
        expired[0].message
    );
    assert!(!tracker.has_any_pending());
    assert!(!tracker.voice_intercom_enabled);
    assert!(tracker.mic_passthrough_enabled);

    // 6. 新会话代次重置两个语音开关及挂起态
    let _ = tracker.begin_voice_intercom_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert!(tracker.voice_intercom_enabled);
    tracker.reset_for_new_session();
    assert!(!tracker.voice_intercom_enabled);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(!tracker.has_any_pending());
}

#[test]
fn settings_drivers_snapshot_presentation_and_bridge_actions_closed_loop() {
    let endpoint = EndpointIdentity::parse("nnd1drvtest01").expect("valid endpoint");
    let bridge = InMemoryUiBridge::new(endpoint, Vec::new(), Vec::new(), AppSettings::default());

    // 初始快照：随包虚拟屏可安装 + 检测到本机 Steam 声卡可启用
    let initial = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: "Enables dedicated virtual displays and headless remote control".to_owned(),
            can_install_bundled: true,
            download_url: Some(
                "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest"
                    .to_owned(),
            ),
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        },
        virtual_audio: VirtualAudioDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: "Steam virtual sound card".to_owned(),
            detail: "Steam driver detected on this computer · the virtual sound card can be enabled with one click".to_owned(),
            can_enable_steam_audio: true,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
            available_drivers: Vec::new(),
        },
        busy_action: None,
        last_error: None,
    };
    bridge.set_peripheral_driver_snapshot(initial.clone());

    assert_eq!(
        format_virtual_display_status(&initial.virtual_display),
        "Not installed · Enables dedicated virtual displays and headless remote control"
    );
    assert!(
        VirtualDisplayDriverSummary::default()
            .detail
            .contains("dedicated virtual display")
    );
    assert!(
        !VirtualDisplayDriverSummary::default()
            .detail
            .contains("Super display")
    );
    assert_eq!(
        resolve_display_driver_action(&initial, None),
        DisplayDriverAction::InstallBundled
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, None),
        AudioDriverAction::EnableSteamAudio
    );

    // 按行独立 busy 态：虚拟屏安装中仅虚拟屏行 Busy，虚拟麦行保持原有动作不被串扰
    let vdd_busy = DriverBusyState::new(DriverActionTarget::VirtualDisplay, "Installing…");
    assert_eq!(
        resolve_display_driver_action(&initial, Some(&vdd_busy)),
        DisplayDriverAction::Busy("Installing…".to_owned())
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, Some(&vdd_busy)),
        AudioDriverAction::EnableSteamAudio
    );

    // 虚拟麦启用中仅虚拟麦行 Busy，虚拟屏行保持原有动作不被串扰
    let audio_busy = DriverBusyState::new(DriverActionTarget::VirtualAudio, "Enabling…");
    assert_eq!(
        resolve_display_driver_action(&initial, Some(&audio_busy)),
        DisplayDriverAction::InstallBundled
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, Some(&audio_busy)),
        AudioDriverAction::Busy("Enabling…".to_owned())
    );

    // 全局刷新时两行均展示「正在刷新…」
    let refresh_busy = DriverBusyState::new(DriverActionTarget::Refresh, "正在刷新…");
    assert_eq!(
        resolve_display_driver_action(&initial, Some(&refresh_busy)),
        DisplayDriverAction::Busy("正在刷新…".to_owned())
    );
    assert_eq!(
        resolve_audio_driver_action(&initial, Some(&refresh_busy)),
        AudioDriverAction::Busy("正在刷新…".to_owned())
    );

    // 执行一键安装虚拟显示器驱动 + 启用 Steam 虚拟声卡，验证直接读取快照即可流转至 Ready（无需二次全量刷新）
    let vdd_msg = bridge
        .install_virtual_display_driver()
        .expect("bundled vdd install succeeds");
    assert!(vdd_msg.contains("virtual display driver"));
    let audio_msg = bridge
        .enable_steam_virtual_audio()
        .expect("steam audio enable succeeds");
    assert!(audio_msg.contains("Steam virtual sound card"));

    let ready_snap = bridge.peripheral_driver_snapshot();
    assert_eq!(
        format_virtual_display_status(&ready_snap.virtual_display),
        "Ready · MttVDD"
    );
    assert_eq!(
        format_virtual_audio_status(&ready_snap.virtual_audio),
        "Ready · Steam virtual sound card"
    );
    assert_eq!(
        resolve_display_driver_action(&ready_snap, None),
        DisplayDriverAction::Refresh
    );
    assert_eq!(
        resolve_audio_driver_action(&ready_snap, None),
        AudioDriverAction::RefreshOnly
    );

    // 未装 Steam 场景：回退展示「获取 VB-Cable」且外链校验仅允许 HTTPS
    let vb_snap = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: "macOS 使用原生显示接口".to_owned(),
            can_install_bundled: false,
            download_url: None,
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        },
        virtual_audio: VirtualAudioDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: "Not configured".to_owned(),
            detail: "Speaker-only voice chat available".to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
            available_drivers: Vec::new(),
        },
        busy_action: None,
        last_error: None,
    };
    assert_eq!(
        resolve_display_driver_action(&vb_snap, None),
        DisplayDriverAction::None
    );
    assert_eq!(
        format_virtual_audio_status(&vb_snap.virtual_audio),
        "Not configured · Speaker-only voice chat available"
    );
    assert_eq!(
        resolve_audio_driver_action(&vb_snap, None),
        AudioDriverAction::OpenVbCable("https://vb-audio.com/Cable/".to_owned())
    );

    assert!(
        bridge
            .open_external_driver_url("http://insecure.example.com")
            .is_err()
    );
    bridge
        .open_external_driver_url("https://vb-audio.com/Cable/")
        .expect("https driver url allowed");
    assert_eq!(
        bridge.opened_driver_urls(),
        vec!["https://vb-audio.com/Cable/".to_owned()]
    );
}

#[test]
fn settings_drivers_no_bundled_vdd_offers_download_page_and_ready_audio_keeps_device_name() {
    let vdd_url =
        "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest".to_owned();

    // 1. 无随包 VDD + NeedsInstall：必须提供 OpenDownloadPage，彻底消除死胡同
    let no_bundled_snap = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: "Enables dedicated virtual displays and headless remote control".to_owned(),
            can_install_bundled: false,
            download_url: Some(vdd_url.clone()),
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        },
        virtual_audio: VirtualAudioDriverSummary {
            readiness: DriverReadiness::Ready,
            driver_label: "VB-Cable".to_owned(),
            detail: "已就绪 · VB-Cable（CABLE Output (VB-Audio Virtual Cable)）".to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: None,
            available_drivers: Vec::new(),
        },
        busy_action: None,
        last_error: None,
    };
    assert_eq!(
        resolve_display_driver_action(&no_bundled_snap, None),
        DisplayDriverAction::OpenDownloadPage(vdd_url.clone())
    );
    // Ready 虚拟麦保留括号内的完整采集设备名
    assert_eq!(
        format_virtual_audio_status(&no_bundled_snap.virtual_audio),
        "已就绪 · VB-Cable（CABLE Output (VB-Audio Virtual Cable)）"
    );

    // 2. PermissionRestricted (ActionAvailable) 且无随包时同样给出官方下载出口；有随包时给出「一键修复驱动」
    let restricted_no_bundled = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: "MttVDD".to_owned(),
            detail: "驱动管道权限受限，请修复或重新安装".to_owned(),
            can_install_bundled: false,
            download_url: Some(vdd_url.clone()),
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        },
        ..PeripheralDriverSnapshot::default()
    };
    assert_eq!(
        resolve_display_driver_action(&restricted_no_bundled, None),
        DisplayDriverAction::OpenDownloadPage(vdd_url)
    );

    let restricted_with_bundled = PeripheralDriverSnapshot {
        virtual_display: VirtualDisplayDriverSummary {
            can_install_bundled: true,
            ..restricted_no_bundled.virtual_display.clone()
        },
        ..PeripheralDriverSnapshot::default()
    };
    assert_eq!(
        resolve_display_driver_action(&restricted_with_bundled, None),
        DisplayDriverAction::RepairBundled
    );
}

#[test]
fn ack_tracker_forces_off_on_unsolicited_runtime_failure_and_ignores_late_success_ack() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. 先正常开启虚拟麦克风
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert!(tracker.mic_passthrough_enabled);
    assert!(tracker.pending_mic_passthrough.is_none());

    // 2. 无 pending 时收到运行期故障回执（USB 麦拔出 / 发送中断）-> 强制归位关麦，不再卡死开启态
    let runtime_drop = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: false,
        detail: Some("本地麦克风设备已断开".to_owned()),
    });
    assert_eq!(runtime_drop.tone, BannerTone::Error);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(runtime_drop.message.contains("本地麦克风设备已断开"));

    // 3. 无 pending 时收到后台关麦确认或迟到的成功回执 -> 安全忽略、绝不盲翻转且不弹出多余横幅覆盖红色告警
    let late_mic_ack = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(late_mic_ack.tone, BannerTone::Info);
    assert!(late_mic_ack.message.is_empty());
    assert!(!tracker.mic_passthrough_enabled);

    // 4. 语音对讲完全对称：先开启，再收到无 pending 故障回执 -> 强制关闭；迟到成功回执不盲翻转
    let _ = tracker.begin_voice_intercom_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert!(tracker.voice_intercom_enabled);

    let intercom_drop = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: false,
        detail: Some("音频发送链路中断".to_owned()),
    });
    assert_eq!(intercom_drop.tone, BannerTone::Error);
    assert!(!tracker.voice_intercom_enabled);

    let late_intercom_ack = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VoiceIntercom,
        accepted: true,
        detail: None,
    });
    assert_eq!(late_intercom_ack.tone, BannerTone::Info);
    assert!(late_intercom_ack.message.is_empty());
    assert!(!tracker.voice_intercom_enabled);
}

#[test]
fn topbar_mic_button_reflects_both_virtual_mic_and_voice_intercom_states() {
    // 1. 虚拟麦克风开启 -> 高亮 + 明确关闭提示 + 点击关闭虚拟麦克风
    let mic_on = resolve_topbar_mic_button_state(true, None, true, None, true, false, false);
    assert!(mic_on.active);
    assert!(mic_on.clickable);
    assert_eq!(
        mic_on.tooltip,
        "Virtual microphone (on · click to turn off)"
    );
    assert_eq!(
        mic_on.click_action,
        TopbarMicClickAction::ToggleMicPassthrough
    );

    // 2. 语音对讲开启（即便虚拟麦克风不支持）-> 同样高亮，消除隐私误导 + 点击关闭语音对讲
    let intercom_on = resolve_topbar_mic_button_state(
        false,
        Some("未装虚拟声卡"),
        true,
        None,
        false,
        true,
        false,
    );
    assert!(intercom_on.active);
    assert!(intercom_on.clickable);
    assert_eq!(intercom_on.tooltip, "Voice chat (on · click to turn off)");
    assert_eq!(
        intercom_on.click_action,
        TopbarMicClickAction::ToggleVoiceIntercom
    );

    // 3. 两路皆关且支持虚拟麦 -> 灰态，点击优先开启虚拟麦克风
    let both_off_mic_ready =
        resolve_topbar_mic_button_state(true, None, true, None, false, false, false);
    assert!(!both_off_mic_ready.active);
    assert!(both_off_mic_ready.clickable);
    assert_eq!(
        both_off_mic_ready.click_action,
        TopbarMicClickAction::ToggleMicPassthrough
    );

    // 4. 两路皆关、不支持虚拟麦但支持语音对讲 -> 灰态，点击回落开启语音对讲
    let both_off_intercom_only = resolve_topbar_mic_button_state(
        false,
        Some("未装虚拟声卡"),
        true,
        None,
        false,
        false,
        false,
    );
    assert!(!both_off_intercom_only.active);
    assert!(both_off_intercom_only.clickable);
    assert_eq!(
        both_off_intercom_only.click_action,
        TopbarMicClickAction::ToggleVoiceIntercom
    );

    // 5. 两路皆不支持 -> 置灰不可点，点击弹出清晰引导提示
    let neither_supported = resolve_topbar_mic_button_state(
        false,
        Some("被控端未配置虚拟麦克风声卡"),
        false,
        Some("无扬声器"),
        false,
        false,
        false,
    );
    assert!(!neither_supported.active);
    assert!(!neither_supported.clickable);
    assert_eq!(
        neither_supported.click_action,
        TopbarMicClickAction::ShowNotice("被控端未配置虚拟麦克风声卡".to_owned())
    );

    // 6. 语音对讲关闭确认在途 -> 禁止连点，但仍保留 active 高亮直至确认已关
    let intercom_pending_off =
        resolve_topbar_mic_button_state(false, None, true, None, false, true, true);
    assert!(intercom_pending_off.active);
    assert!(!intercom_pending_off.clickable);
    assert!(matches!(
        intercom_pending_off.click_action,
        TopbarMicClickAction::ShowNotice(_)
    ));
}

/// 验证「设置 → 驱动」下拉列表构建逻辑：自动选择置顶、权限受限项禁用呈现、有效偏好精确选中、失效偏好安全回退。
#[test]
fn drivers_tab_select_items_handle_auto_multi_restricted_and_stale_prefs() {
    // 1. 虚拟显示器：Parsec 就绪 + MttVDD 权限受限 -> 首项自动选择，Parsec 可选，MttVDD 禁用并标注权限受限
    let display_summary = VirtualDisplayDriverSummary {
        readiness: DriverReadiness::Ready,
        driver_label: "Parsec Virtual Display Adapter".to_owned(),
        detail: "当前生效 · Parsec Virtual Display Adapter".to_owned(),
        can_install_bundled: true,
        download_url: Some(
            "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest".to_owned(),
        ),
        available_drivers: vec![
            DriverChoiceOption {
                id: "mtt_vdd".to_owned(),
                label: "Virtual Display Driver (MttVDD)".to_owned(),
                detail: "目录不可写".to_owned(),
                ready: false,
            },
            DriverChoiceOption {
                id: "parsec_vdd".to_owned(),
                label: "Parsec Virtual Display Adapter".to_owned(),
                detail: "Ready".to_owned(),
                ready: true,
            },
        ],
        managed_vdd_installed: false,
    };
    let (items, selected_auto) = build_display_driver_select_items(&display_summary, None);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].value, DRIVER_AUTO_VALUE);
    assert!(!items[0].disabled);
    assert_eq!(items[1].value, "mtt_vdd");
    assert!(items[1].disabled);
    assert!(items[1].label.contains("Permission limited"));
    assert_eq!(items[2].value, "parsec_vdd");
    assert!(!items[2].disabled);
    assert_eq!(selected_auto, DRIVER_AUTO_VALUE);

    // 选中已就绪的 parsec_vdd 时精确命中；若偏好指向权限受限的 mtt_vdd 或已卸载驱动，
    // 下拉框诚实回显并选中对应受限/离线占位项，避免左侧写「原选驱动不可用」而右侧假装选中「自动选择」的自相矛盾
    let (_, selected_parsec) =
        build_display_driver_select_items(&display_summary, Some("parsec_vdd"));
    assert_eq!(selected_parsec, "parsec_vdd");
    let (restricted_items, selected_restricted) =
        build_display_driver_select_items(&display_summary, Some("mtt_vdd"));
    assert_eq!(selected_restricted, "mtt_vdd");
    assert!(restricted_items[1].disabled);
    assert!(
        restricted_items[1]
            .label
            .contains("Permission limited · fell back")
    );
    let (stale_items, selected_stale) =
        build_display_driver_select_items(&display_summary, Some("removed_driver"));
    assert_eq!(selected_stale, "removed_driver");
    assert_eq!(stale_items.len(), 4);
    assert!(stale_items[3].disabled);
    assert!(stale_items[3].label.contains("offline · fell back"));

    // 第三方虚拟屏驱动离线回退展示中性技术名称，绝不暴露竞品产品名
    let (third_party_items, _) =
        build_display_driver_select_items(&display_summary, Some("gameviewer_vdd"));
    let fallback_label = third_party_items[3].label.as_ref();
    assert!(fallback_label.contains("Third-party IddCx virtual display driver"));
    assert!(!fallback_label.contains("UU") && !fallback_label.contains("GameViewer"));

    let (oray_items, _) = build_display_driver_select_items(&display_summary, Some("oray_vdd"));
    let oray_label = oray_items[3].label.as_ref();
    assert!(oray_label.contains("Third-party virtual display driver"));
    assert!(!oray_label.contains("ToDesk") && !oray_label.contains("Oray"));

    // 2. 虚拟麦克风：双成对声卡 -> 首项自动选择，支持剥离 wasapi: 前缀匹配，
    //    离线 COM GUID 回显友好中文占位（绝不暴露裸 GUID）
    let audio_summary = VirtualAudioDriverSummary {
        readiness: DriverReadiness::Ready,
        driver_label: "Steam virtual sound card".to_owned(),
        detail: "当前生效 · Steam 虚拟声卡（Steam Streaming Microphone）".to_owned(),
        can_enable_steam_audio: true,
        vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
        available_drivers: vec![
            DriverChoiceOption {
                id: "{0.0.1.00000000}.{steam-c}".to_owned(),
                label: "Steam virtual sound card · Steam Streaming Microphone".to_owned(),
                detail: "注入 扬声器 → 录音 麦克风".to_owned(),
                ready: true,
            },
            DriverChoiceOption {
                id: "{0.0.1.00000000}.{vb-c}".to_owned(),
                label: "VB-Cable · CABLE Output (VB-Audio Virtual Cable)".to_owned(),
                detail: "注入 扬声器 → 录音 麦克风".to_owned(),
                ready: true,
            },
        ],
    };
    let (audio_items, sel_vb) =
        build_audio_driver_select_items(&audio_summary, Some("wasapi:{0.0.1.00000000}.{vb-c}"));
    assert_eq!(audio_items.len(), 3);
    assert_eq!(audio_items[0].value, DRIVER_AUTO_VALUE);
    assert_eq!(sel_vb, "{0.0.1.00000000}.{vb-c}");
    let (missing_items, sel_missing) =
        build_audio_driver_select_items(&audio_summary, Some("{0.0.1.00000000}.{dead-beef-0000}"));
    assert_eq!(sel_missing, "{0.0.1.00000000}.{dead-beef-0000}");
    assert_eq!(missing_items.len(), 4);
    assert!(missing_items[3].disabled);
    assert_eq!(
        missing_items[3].label,
        "Previously selected virtual sound card (offline · fell back)"
    );
}

/// 回归锁死 UI 层「断开远控后保留虚拟显示器」默认关闭并通过桥接往返保存。
#[test]
fn ui_preferences_keep_virtual_displays_on_disconnect_defaults_false_and_roundtrips() {
    use nndesk_ui::UiExtraPreferences;

    let endpoint = nndesk_domain::EndpointIdentity::parse("b".repeat(64)).expect("endpoint");
    let bridge = InMemoryUiBridge::new(endpoint, Vec::new(), Vec::new(), AppSettings::default());
    let initial = bridge.ui_preferences();
    assert!(
        !initial.keep_virtual_displays_on_disconnect,
        "常驻虚拟屏开关必须默认关闭"
    );

    let updated = UiExtraPreferences {
        keep_virtual_displays_on_disconnect: true,
        ..initial
    };
    bridge
        .save_ui_preferences(updated)
        .expect("save keep_virtual_displays_on_disconnect = true");
    assert!(bridge.ui_preferences().keep_virtual_displays_on_disconnect);
}
