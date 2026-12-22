//! 远程会话顶栏布局、级联几何、安全状态单一真值与网络浮层模型回归测试。
//!
//! @author kongweiguang

use nndesk_domain::{ChromaSubsampling, ColorDepth, DeviceOs};

#[test]
fn control_center_panel_geometry_respects_topbar_in_short_and_narrow_viewports() {
    use nndesk_ui::session::{
        CONTROL_CENTER_PANEL_WIDTH_PX, compute_control_center_panel_geometry,
    };

    // 极扁视口（vh = 160 / 200 / 230）仍严格约束控制中心面板不得顶入 36px 顶栏
    for vh in [160.0_f32, 200.0, 230.0] {
        let geom = compute_control_center_panel_geometry(1280.0, vh, 36.0, false);
        let snapped_top = geom.top_offset_px.min(vh - 8.0 - geom.max_height_px);
        assert!(
            snapped_top >= 40.0,
            "short viewport vh={vh} overlapped 36px topbar: y={snapped_top}"
        );
    }

    // 常规 1280px 窗口与 520px 紧凑小窗宽度钳制
    let wide = compute_control_center_panel_geometry(1280.0, 720.0, 36.0, false);
    assert_eq!(wide.width_px, CONTROL_CENTER_PANEL_WIDTH_PX);
    let narrow = compute_control_center_panel_geometry(340.0, 340.0, 36.0, false);
    assert_eq!(narrow.width_px, 324.0);
    assert!(narrow.width_px + 16.0 <= 340.0);
}

/// 回归测试：顶缘 UIPI/UAC 告警横幅仅在 `SessionPhase::Streaming` 展示，绝不与终态 `Failed`/`Closed` 卡片重叠。
#[test]
fn uac_warning_bar_suppressed_outside_streaming_phase() {
    use nndesk_domain::SessionPhase;
    use nndesk_ui::session::should_show_uac_warning_bar_for_phase;

    assert!(should_show_uac_warning_bar_for_phase(
        SessionPhase::Streaming,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Streaming,
        true,
        true
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Failed,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Closed,
        true,
        false
    ));
    assert!(!should_show_uac_warning_bar_for_phase(
        SessionPhase::Reconnecting { attempt: 1 },
        true,
        false
    ));
}

/// 回归测试：520×340 紧凑小窗模式显式提供一键「还原」与右侧安全盾牌，隐藏冗余控制中心文字与计时，
/// 精确像素预算保证 Windows 520px 窗口下左侧显示器页签 + `[+][▾]` 完整可见、零裁切。
#[test]
fn mini_mode_topbar_layout_exposes_restore_and_prevents_520px_overflow() {
    use nndesk_ui::session::{compute_topbar_layout_policy, estimate_topbar_left_tabs_budget_px};

    let mini = compute_topbar_layout_policy(520.0, true);
    assert!(mini.compact_bar);
    assert!(mini.show_mini_restore_button);
    assert!(!mini.show_elapsed_timer);
    assert!(!mini.show_device_name);
    assert!(
        mini.show_security_trigger,
        "右侧安全盾牌在小窗下也应保持可访问"
    );
    assert!(
        !mini.show_control_center_label,
        "小窗下控制中心仅显示图标 + Tooltip 以保护左侧页签像素预算"
    );
    assert!(mini.show_signal_indicator);

    // Windows 520px 宽小窗（3 枚原生控制键 42px 与最坏 46px）：左侧页签槽必须至少保留 >= 140px
    // （容纳 1 个激活显示器页签 ~80px + [+] 26px + [▾] 16px + 间距与拖动区 = ~126px，零裁切！）
    let win_budget_42 =
        estimate_topbar_left_tabs_budget_px(520.0, true, DeviceOs::Windows, 42.0, 3);
    assert!(
        win_budget_42 >= 150.0,
        "520px Windows(42px×3) 左侧显示器页签槽预算不足：{win_budget_42}px"
    );
    let win_budget_46 =
        estimate_topbar_left_tabs_budget_px(520.0, true, DeviceOs::Windows, 46.0, 3);
    assert!(
        win_budget_46 >= 140.0,
        "520px Windows(46px×3) 左侧显示器页签槽预算不足：{win_budget_46}px"
    );
    // macOS 520px 迷你窗同样保持 76px 红绿灯避让区、20px 品牌拖动区与 4px 弹性拖动空白，
    // 左侧页签槽仍留有充裕空间，且非交互拖动入口稳定不被裁切。
    let mac_budget = estimate_topbar_left_tabs_budget_px(520.0, true, DeviceOs::MacOs, 46.0, 3);
    assert!(
        mac_budget >= 150.0,
        "520px macOS 左侧显示器页签槽预算不足：{mac_budget}px"
    );

    let regular = compute_topbar_layout_policy(1280.0, false);
    assert!(!regular.compact_bar);
    assert!(!regular.show_mini_restore_button);
    assert!(regular.show_elapsed_timer);
    assert!(regular.show_device_name);
    assert!(regular.show_security_trigger);
    assert!(regular.show_control_center_label);
    assert!(regular.show_signal_indicator);
}

/// 回归测试（Finding 3B）：切换小窗模式成功后必须立即关闭控制中心与全部顶栏互斥弹层
///（安全卡片、网络详情、显示器选择器、页签菜单），防止进入 `520×340` 小窗后原打开的弹层遮盖远端画布。
#[test]
fn mini_mode_toggle_clears_control_center_and_topbar_popovers() {
    use nndesk_ui::session::{
        ControlCenterTab, TopbarPopover, close_blocking_popovers_for_mini_mode,
        control_center::ControlCenterState,
    };

    for popover in [
        TopbarPopover::Security,
        TopbarPopover::DisplayPicker,
        TopbarPopover::NetworkStats,
        TopbarPopover::TabContext(1),
    ] {
        let mut control_center = ControlCenterState::default();
        control_center.open_menu();
        control_center.select_tab(ControlCenterTab::Display);
        control_center.show_more_resolutions = true;
        control_center.show_more_scales = true;
        let mut active_topbar_popover = Some(popover);

        close_blocking_popovers_for_mini_mode(&mut control_center, &mut active_topbar_popover);

        assert!(!control_center.open);
        assert!(!control_center.show_more_resolutions);
        assert!(!control_center.show_more_scales);
        assert_eq!(active_topbar_popover, None);
    }
}

/// 回归测试：安全状态单一真值模型消除顶栏与弹层状态分裂（macOS/Linux 不误报橙色「需关注」）。
#[test]
fn security_status_is_single_source_of_truth_across_platforms_and_protection_states() {
    use gpui_kit::assets::IconName;
    use nndesk_ui::session::{SecurityStatusLevel, resolve_security_status};

    // Windows 支持防窥但未开启任何防护项 -> 琥珀色 ShieldAlert「建议防护」
    let win_unprotected = resolve_security_status(false, false, false, true);
    assert_eq!(win_unprotected.level, SecurityStatusLevel::Attention);
    assert_eq!(win_unprotected.icon, IconName::ShieldAlert);
    assert_eq!(win_unprotected.badge_label, "Protection recommended");

    // macOS / Linux 原生不支持防窥且未开启自动锁屏 -> 克制中性 ShieldKeyhole「加密连接」
    let mac_standard = resolve_security_status(false, false, false, false);
    assert_eq!(mac_standard.level, SecurityStatusLevel::Standard);
    assert_eq!(mac_standard.icon, IconName::ShieldKeyhole);
    assert_eq!(mac_standard.badge_label, "Encrypted connection");

    // 任一主动防护项开启（防窥 / 断开自动锁屏 / 锁定远端键鼠）-> 翠绿 ShieldCheck「已防护」
    for (priv_on, lock_disc, lock_in) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let protected = resolve_security_status(priv_on, lock_disc, lock_in, false);
        assert_eq!(protected.level, SecurityStatusLevel::Protected);
        assert_eq!(protected.icon, IconName::ShieldCheck);
        assert_eq!(protected.badge_label, "Protected");
    }
}

/// 回归测试：顶栏信号格语义色与网络详情浮层模型如实反映延迟、丢包、中继、带宽单位、IP、编解码与采集方式。
#[test]
fn network_popover_signal_quality_and_model_format_truthfully() {
    use nndesk_application::StreamNegotiation;
    use nndesk_domain::{TelemetrySnapshot, TransportPathKind, VideoCodecKind};
    use nndesk_ui::session::{
        MetricSeverity, NetworkPopoverInput, NetworkPopoverModel, SignalQualityTone,
        evaluate_signal_quality, format_bandwidth_label, telemetry_hud::FrameDelaySeverity,
    };

    // 1. 连接中态：0 格灰态，动态性能数值一律诚实占位 `--`（绝不误显 `0 ms`/`0 fps`/`0.0%`）
    let connecting = TelemetrySnapshot::default();
    let q_conn = evaluate_signal_quality(&connecting);
    assert_eq!(q_conn.bars, 0);
    assert_eq!(q_conn.tone, SignalQualityTone::Connecting);
    assert_eq!(format_bandwidth_label(0), "0 Kbps");
    assert_eq!(format_bandwidth_label(342), "342 Kbps");
    assert_eq!(format_bandwidth_label(20_900), "20.9 Mbps");
    let conn_model = NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry: &connecting,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert_eq!(conn_model.rtt_label, "--");
    assert_eq!(conn_model.frame_delay_label, "--");
    assert_eq!(conn_model.frame_delay_severity, FrameDelaySeverity::Normal);
    assert_eq!(conn_model.fps_label, "--");
    assert_eq!(conn_model.bandwidth_label, "--");
    assert_eq!(conn_model.loss_label, "--");
    assert_eq!(conn_model.loss_severity, MetricSeverity::Normal);
    assert_eq!(conn_model.channel_label, "Connecting…");
    assert_eq!(conn_model.remote_addr_row_label, "Host IP: ");

    // 2. 直连高延迟/高丢包必须降级为 1 格 Poor（红），绝不能继续亮绿格
    let poor_direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 145,
        packet_loss_pct: 4.2,
        ..TelemetrySnapshot::default()
    };
    let q_poor = evaluate_signal_quality(&poor_direct);
    assert_eq!(q_poor.bars, 1);
    assert_eq!(q_poor.tone, SignalQualityTone::Poor);

    // 3. 中继路径即使低延迟也诚实降级为 2 格 Fair（琥珀色），且对端地址行诚实标注「中继节点：」
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 22,
        packet_loss_pct: 0.0,
        remote_addr: Some("relay.nndesk.example".to_owned()),
        ..TelemetrySnapshot::default()
    };
    let q_relay = evaluate_signal_quality(&relay);
    assert_eq!(q_relay.bars, 2);
    assert_eq!(q_relay.tone, SignalQualityTone::Fair);
    let relay_model = NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry: &relay,
        negotiated: None,
        effective_res: (1920, 1080),
        remote_os: Some(DeviceOs::Windows),
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert!(relay_model.channel_is_relay);
    assert_eq!(relay_model.remote_addr_row_label, "Relay node: ");
    assert_eq!(relay_model.remote_ip_label, "relay.nndesk.example");

    // 4. 完整详情模型校验（macOS 被控端 SCK + H.265 4:4:4 HDR10 + 双端真实 IP）
    let snap = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 18,
        encode_ms: 14.5,
        decode_ms: 12.5,
        e2e_est_ms: 36,
        fps: 60.0,
        bitrate_kbps: 343,
        packet_loss_pct: 0.0,
        width: 2560,
        height: 1440,
        codec: Some(VideoCodecKind::Hevc),
        hw_accelerated: true,
        chroma: Some(ChromaSubsampling::Yuv444),
        remote_addr: Some("42.228.230.99".to_owned()),
        local_addr: Some("61.183.115.202".to_owned()),
        ..TelemetrySnapshot::default()
    };
    let negotiated = StreamNegotiation {
        selected_codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv444,
        color_depth: ColorDepth::Bit10,
        width: 2560,
        height: 1440,
        target_fps: 60,
        initial_bitrate_kbps: 16_000,
        display_id: 0,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: Vec::new(),
    };
    let model = NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry: &snap,
        negotiated: Some(&negotiated),
        effective_res: (2560, 1440),
        remote_os: Some(DeviceOs::MacOs),
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.9",
    });
    assert_eq!(model.signal.bars, 3);
    assert_eq!(model.signal.tone, SignalQualityTone::Good);
    assert_eq!(model.rtt_label, "18 ms");
    assert_eq!(model.frame_delay_label, "27.0 ms");
    assert_eq!(model.frame_delay_severity, FrameDelaySeverity::Warning);
    assert_eq!(model.fps_label, "60 fps");
    assert_eq!(model.bandwidth_label, "343 Kbps");
    assert_eq!(model.loss_label, "0.0%");
    assert_eq!(model.loss_severity, MetricSeverity::Normal);
    assert_eq!(model.channel_label, "UDP P2P");
    assert!(!model.channel_is_relay);
    assert_eq!(model.remote_addr_row_label, "Host IP: ");
    assert_eq!(model.remote_ip_label, "42.228.230.99");
    assert_eq!(model.local_ip_label, "61.183.115.202");
    assert_eq!(model.client_version_label, "v0.1.9");
    assert_eq!(model.local_os_label, "Windows 64-bit");
    assert_eq!(model.remote_os_label, "macOS");
    assert_eq!(model.resolution_label, "2560×1440 (2K)");
    assert_eq!(model.codec_accel_label, "HW encode / HW decode");
    assert_eq!(model.codec_mode_label, "H.265 (HEVC) · 4:4:4 · HDR10");
    assert_eq!(model.capture_method_label, "SCK");

    let summary = model.format_copy_summary();
    for expected in [
        "Network latency: 18 ms",
        "Frame latency: 27.0 ms",
        "Frame rate: 60 fps",
        "Bandwidth: 343 Kbps",
        "Packet loss: 0.0%",
        "Encrypted channel: UDP P2P",
        "Host IP: 42.228.230.99",
        "Controller IP: 61.183.115.202",
        "Client version: v0.1.9",
        "Controller OS: Windows 64-bit",
        "Host OS: macOS",
        "Video resolution: 2560×1440 (2K)",
        "Codec: HW encode / HW decode",
        "Encoding mode: H.265 (HEVC) · 4:4:4 · HDR10",
        "Capture method: SCK",
    ] {
        assert!(
            summary.contains(expected),
            "copy summary missing `{expected}`: {summary}"
        );
    }

    // 5. 软编软解与 Windows DXGI 场景验证
    let sw_snap = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 2,
        codec: Some(VideoCodecKind::H264),
        hw_accelerated: false,
        packet_loss_pct: 5.5,
        ..TelemetrySnapshot::default()
    };
    let sw_model = NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry: &sw_snap,
        negotiated: None,
        effective_res: (1920, 1080),
        remote_os: Some(DeviceOs::Windows),
        hardware_codec_enabled: false,
        local_os: DeviceOs::MacOs,
        local_arch: "aarch64",
        client_version: "0.1.9",
    });
    assert_eq!(sw_model.codec_accel_label, "SW encode / SW decode");
    assert_eq!(sw_model.capture_method_label, "DXGI");
    assert_eq!(sw_model.local_os_label, "macOS Apple Silicon");
    assert_eq!(sw_model.loss_severity, MetricSeverity::Critical);
    assert_eq!(sw_model.remote_ip_label, "--");
    assert_eq!(sw_model.local_ip_label, "--");
}

/// 回归测试：本机系统架构标签准确区分 macOS Intel 与 Apple Silicon，同时保持 Windows/Linux 为 64-bit。
#[test]
fn local_os_label_distinguishes_macos_intel_and_preserves_64bit_labels() {
    use nndesk_ui::session::format_local_os_label_for;

    assert_eq!(
        format_local_os_label_for(DeviceOs::MacOs, "x86_64"),
        "macOS Intel"
    );
    assert_eq!(
        format_local_os_label_for(DeviceOs::MacOs, "aarch64"),
        "macOS Apple Silicon"
    );
    assert_eq!(
        format_local_os_label_for(DeviceOs::Windows, "x86_64"),
        "Windows 64-bit"
    );
    assert_eq!(
        format_local_os_label_for(DeviceOs::Linux, "x86_64"),
        "Linux 64-bit"
    );
}

/// 回归测试（Finding 2B）：等待首帧过渡卡片明确提示锁屏/息屏解锁后自动出画，
/// 且仅在 Windows + FullControl 时展示「启用高权限控制」快捷按钮；
/// 请求在途时按钮保留为禁用加载态而非消失。
#[test]
fn waiting_first_frame_card_shows_elevation_button_only_for_eligible_windows_sessions() {
    use nndesk_domain::AccessMode;
    use nndesk_ui::session::{
        WAITING_FIRST_FRAME_COPY, should_show_waiting_frame_elevation_button,
    };

    assert!(
        WAITING_FIRST_FRAME_COPY.contains("lock screen"),
        "{}",
        WAITING_FIRST_FRAME_COPY
    );
    assert!(WAITING_FIRST_FRAME_COPY.contains("video appears automatically after unlocking"));

    assert!(should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::FullControl,
        false,
    ));
    assert!(should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::FullControl,
        true,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        AccessMode::ViewOnly,
        false,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::MacOs),
        AccessMode::FullControl,
        false,
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        None,
        AccessMode::FullControl,
        false,
    ));
}

/// 回归测试（Wave 7 P1-3）：会话内未运行主动 1.5s 探测前，即使走 Relay 也必须呈现诚实中性未测态，
/// 隐藏未探测的「对端：」行，绝不拿全空 `PeerNetEnvSnapshot::default()` 伪造「运营商大内网」黄灯结论。
#[test]
fn passive_session_link_diag_model_never_fabricates_remote_peer_or_cgnat_warning() {
    use nndesk_domain::{PeerNetEnvSnapshot, TelemetrySnapshot, TransportPathKind};
    use nndesk_ui::link_diagnostics_panel::{
        DiagVisualTone, LinkDiagPanelModel, synthesize_passive_link_report,
    };

    let relay_telemetry = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 42,
        bitrate_kbps: 8000,
        ..TelemetrySnapshot::default()
    };
    let passive =
        synthesize_passive_link_report(Some(&relay_telemetry), PeerNetEnvSnapshot::default());
    let model = LinkDiagPanelModel::build_passive_session(&passive, false, None);
    assert_eq!(model.tone, DiagVisualTone::Neutral);
    assert_eq!(model.remote_env_line, None);
    assert!(model.headline.contains("ncrypted relay"));
    assert!(!model.headline.contains("Carrier-grade NAT"));
}

/// 回归测试：终态阶段（`Failed` / `Closed`）严禁通过顶栏角标或门禁入口打开端口映射管理模态框。
#[test]
fn topbar_popovers_and_port_forward_modal_block_terminal_phases() {
    use nndesk_domain::SessionPhase;
    use nndesk_ui::session::capture_policy::can_open_session_topbar_popovers;

    assert!(can_open_session_topbar_popovers(SessionPhase::Streaming));
    assert!(can_open_session_topbar_popovers(
        SessionPhase::ConnectingTransport
    ));
    for phase in [SessionPhase::Failed, SessionPhase::Closed] {
        assert!(
            !can_open_session_topbar_popovers(phase),
            "terminal phase {phase:?} must not allow opening topbar popovers or port-forward modal"
        );
    }
}
