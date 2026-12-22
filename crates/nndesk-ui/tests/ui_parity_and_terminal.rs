//! 桌面端 UI 交互规范与原生 GPUI 远程终端专项验证测试：
//! 覆盖 Hero 5 格动作条、端口映射冲突检测与设备隔离、EDID 显示器型号页签、
//! 控制中心二/三级菜单与自定义码率滑块松手提交、真彩/HDR 互斥联动、遥测 HUD `ms frm.` 阈值告警，
//! 以及原生 GPUI 远程终端 5 会话配额、附着回放、选区复制与主题对比度。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_application::{
    DEFAULT_SCROLLBACK_LINES, DisplayDescriptor, TerminalScreenGrid, ports::storage::AppSettings,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, CursorMode, Device, DeviceOs, EndpointIdentity, StreamProfile,
    TelemetrySnapshot, VideoCodecKind,
};
use nndesk_ui::{
    InMemoryTerminalBridge, InMemoryUiBridge, SessionFeature, TerminalSelection,
    TerminalSessionBridge, ThemeTokens, UiAppBridge, compute_terminal_grid_dimensions,
    console::{
        device_hero::HERO_ACTION_LABELS,
        port_forward_drawer::{PORT_FORWARD_TEMPLATES, evaluate_local_port_conflict},
    },
    contrast_ratio, encode_terminal_keystroke, evaluate_feature_capability,
    file_transfer::state::format_transfer_eta,
    gpui_kit::{Keystroke, Modifiers, px},
    session::{
        BitrateChoice, ControlCenterTab, DEFERRED_PRIORITY_CC_FLYOUT, DEFERRED_PRIORITY_CC_MAIN,
        DEFERRED_PRIORITY_CC_SUBMENU, DEFERRED_PRIORITY_MODAL, DEFERRED_PRIORITY_TOAST,
        DEFERRED_PRIORITY_TOPBAR_POPOVER, MINI_OPACITY_STEPS,
        capabilities::{CustomCursorGateInput, evaluate_custom_cursor_render},
        control_center::ControlCenterState,
        evaluate_bitrate_slider_event, resolve_chroma_hdr_transition,
        telemetry_hud::{
            FrameDelaySeverity, classify_frame_delay_severity, compute_frame_delay_ms,
            format_hud_resolution_summary, should_render_telemetry_hud,
        },
        topbar::{display_tab_label, format_display_tab_title},
        video_canvas::ScaleMode,
    },
    theme::ui_popup::{
        submenu_cascade_row, submenu_option_row, submenu_option_row_danger,
        submenu_option_row_disabled_with_badge,
    },
};

/// 构造两台独立设备的内存桥接夹具，用于验证按设备隔离的端口映射规则与冲突推荐。
fn make_two_device_bridge() -> (
    InMemoryUiBridge,
    nndesk_domain::DeviceId,
    nndesk_domain::DeviceId,
) {
    let now = Utc::now();
    let local = EndpointIdentity::parse("nnd1local00001").expect("local");
    let ep_a = EndpointIdentity::parse("nnd1peera00001").expect("peer a");
    let ep_b = EndpointIdentity::parse("nnd1peerb00002").expect("peer b");
    let dev_a = Device::new("主机-A", ep_a, DeviceOs::Windows, now).expect("dev a");
    let dev_b = Device::new("主机-B", ep_b, DeviceOs::Linux, now).expect("dev b");
    let id_a = dev_a.id;
    let id_b = dev_b.id;
    let bridge = InMemoryUiBridge::new(
        local,
        vec![dev_a, dev_b],
        Vec::new(),
        AppSettings::default(),
    );
    (bridge, id_a, id_b)
}

#[test]
fn hero_tool_grid_and_port_forward_templates_conflict_advice_work() {
    assert_eq!(
        HERO_ACTION_LABELS,
        [
            "File transfer",
            "Remote terminal",
            "Port forwarding",
            "Power & maintenance"
        ]
    );
    let tpl_labels: Vec<&str> = PORT_FORWARD_TEMPLATES.iter().map(|t| t.label).collect();
    assert_eq!(
        tpl_labels,
        [
            "SSH 22",
            "RDP 3389",
            "MySQL 3306",
            "Redis 6379",
            "Web 5173",
            "Web 8080"
        ]
    );

    let (bridge, id_a, id_b) = make_two_device_bridge();
    // 系统特权端口 (<1024) 自动给出冲突说明与推荐高位端口
    let low_port_advice =
        evaluate_local_port_conflict("22", &bridge).expect("privileged port advice");
    assert!(low_port_advice.reason.contains("1024"));
    assert!(low_port_advice.recommended_port >= 1024);

    // 主机 A 占用 13306 后，主机 B 列表互不串扰，但本机端口冲突检测仍能精准拦截并推荐下一空闲端口
    let rule_a = bridge
        .add_port_forward_rule(id_a, 13306, "192.168.10.25".to_owned(), 3306)
        .expect("add jump-host rule");
    assert_eq!(rule_a.rule.target_host, "192.168.10.25");
    assert_eq!(bridge.port_forward_rules_for(id_a).len(), 1);
    assert!(bridge.port_forward_rules_for(id_b).is_empty());

    let occupied_advice =
        evaluate_local_port_conflict("13306", &bridge).expect("occupied port advice");
    assert_ne!(occupied_advice.recommended_port, 13306);
    assert!(bridge.is_local_port_available(occupied_advice.recommended_port));

    // 大文件流式 ETA 估算格式化
    assert_eq!(
        format_transfer_eta(100 * 1024 * 1024, 10 * 1024 * 1024),
        Some("10s left".to_owned())
    );
    assert_eq!(format_transfer_eta(0, 1024), None);
}

#[test]
fn display_tabs_format_edid_model_super_screen_and_virtual_ordinals() {
    let physical_with_edid = DisplayDescriptor {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        model_name: Some("Q27G2G3R4B".to_owned()),
        width: 2560,
        height: 1440,
        refresh_hz: 144,
        ..DisplayDescriptor::default()
    };
    assert_eq!(
        display_tab_label(&physical_with_edid),
        "Display 1 (Q27G2G3R4B)"
    );
    assert_eq!(
        format_display_tab_title(&physical_with_edid, 0, 0, false),
        "Display 1 (Q27G2G3R4B)"
    );

    let generic_pnp = DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        model_name: Some("Generic PnP Monitor".to_owned()),
        ..DisplayDescriptor::default()
    };
    assert_eq!(display_tab_label(&generic_pnp), "Display 2");

    // 回归校验：DXGI / 跨平台上报通用名 `"显示器"` / `"显示器 N"` / `"显示屏 N"` / `"Display N"`
    // 无型号时归一化为 `"显示屏 <N>"`（绝不拼出 `"显示屏 1 (显示器 1)"`），有 EDID 型号时保留 `"显示屏 <N> (<型号>)"`
    for (id, raw_name, expected_plain, expected_with_model) in [
        (0, "Monitor", "Display 1", "Display 1 (Q27G2G3R4B)"),
        (0, "Display 1", "Display 1", "Display 1 (Q27G2G3R4B)"),
        (1, "显示屏 2", "Display 2", "Display 2 (Q27G2G3R4B)"),
        (1, "Display 2", "Display 2", "Display 2 (Q27G2G3R4B)"),
    ] {
        let plain = DisplayDescriptor {
            id,
            name: raw_name.to_owned(),
            model_name: None,
            ..DisplayDescriptor::default()
        };
        assert_eq!(display_tab_label(&plain), expected_plain);
        assert_eq!(
            format_display_tab_title(&plain, usize::from(id), 0, false),
            expected_plain
        );

        let with_edid = DisplayDescriptor {
            id,
            name: raw_name.to_owned(),
            model_name: Some("Q27G2G3R4B".to_owned()),
            ..DisplayDescriptor::default()
        };
        assert_eq!(display_tab_label(&with_edid), expected_with_model);
        assert_eq!(
            format_display_tab_title(&with_edid, usize::from(id), 0, false),
            expected_with_model
        );
    }

    let ext_vd = DisplayDescriptor {
        id: 100,
        name: "虚拟屏 1".to_owned(),
        is_virtual: true,
        ..DisplayDescriptor::default()
    };
    assert_eq!(
        format_display_tab_title(&ext_vd, 1, 1, false),
        "Virtual display 1"
    );
    assert_eq!(
        format_display_tab_title(&ext_vd, 0, 1, true),
        "Dedicated virtual display"
    );
}

#[test]
fn slider_release_only_commit_chroma_hdr_exclusivity_and_flyout_state_invariants() {
    assert_eq!(MINI_OPACITY_STEPS, [100, 80, 60, 40]);

    // 1. 自定义码率滑块：拖动中 (is_release=false) 绝不下发信令，松手 (is_release=true) 才提交 1..=500M
    assert_eq!(
        evaluate_bitrate_slider_event(true, false, 128.4),
        (128, None)
    );
    assert_eq!(
        evaluate_bitrate_slider_event(true, true, 128.4),
        (128, Some(BitrateChoice::Custom(128_000)))
    );
    assert_eq!(
        evaluate_bitrate_slider_event(true, true, 999.0),
        (500, Some(BitrateChoice::Custom(500_000)))
    );
    assert_eq!(evaluate_bitrate_slider_event(false, true, 60.0), (60, None));

    // 2. 真彩 4:4:4 与 10-bit HDR 硬件互斥联动：拒绝静默闪回，显式联动切换并返回清晰中文原因
    let mut hdr_profile = StreamProfile::ultra_hdr();
    assert_eq!(hdr_profile.color_depth, ColorDepth::Bit10);
    let (after_444, note_444) =
        resolve_chroma_hdr_transition(&hdr_profile, Some(ChromaSubsampling::Yuv444), None, true);
    assert_eq!(after_444.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(after_444.color_depth, ColorDepth::Bit8);
    assert!(note_444.contains("mutually exclusive") && note_444.contains("HDR was turned off"));

    let (after_hdr, note_hdr) = resolve_chroma_hdr_transition(&after_444, None, Some(true), true);
    assert_eq!(after_hdr.color_depth, ColorDepth::Bit10);
    assert_eq!(after_hdr.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(after_hdr.preferred_codec, VideoCodecKind::Hevc);
    assert!(note_hdr.contains("mutually exclusive") && note_hdr.contains("Standard 4:2:0"));
    hdr_profile = after_hdr;
    assert!(hdr_profile.validate().is_ok());

    // 3. 现代分段面板式控制中心状态机：5 个分段标签页切换幂等，切页或关闭时自动重置内联展开态
    let mut cc = ControlCenterState::default();
    cc.open_menu();
    assert_eq!(cc.active_tab, ControlCenterTab::Quality);
    assert!(!cc.select_tab(ControlCenterTab::Quality));
    assert!(cc.select_tab(ControlCenterTab::Display));
    cc.show_more_resolutions = true;
    cc.show_more_scales = true;
    for tab in [
        ControlCenterTab::Audio,
        ControlCenterTab::Security,
        ControlCenterTab::Tools,
    ] {
        assert!(cc.select_tab(tab));
        assert_eq!(cc.active_tab, tab);
        assert!(!cc.show_more_resolutions && !cc.show_more_scales);
    }
    cc.close_menu();
    assert!(!cc.open && !cc.show_more_resolutions && !cc.show_more_scales);

    // 4. 三态鼠标模式门控：Smart 与 DesktopLocal 允许 0ms 叠加，RemoteRendered 与 GameRelativeLocked 关闭叠加
    let base_gate = CustomCursorGateInput {
        supports_local_cursor_hiding: true,
        is_streaming: true,
        cursor_mode: CursorMode::Smart,
        cursor_overlay_active: true,
        has_blocking_overlay: false,
        canvas_size: Some((1280.0, 720.0)),
        pointer_canvas: Some((640.0, 360.0)),
        remote_resolution: (1920, 1080),
        scale_mode: ScaleMode::Fit,
        window_scale_factor: 1.0,
        native_scroll: (0.0, 0.0),
    };
    assert!(evaluate_custom_cursor_render(base_gate));
    assert!(!evaluate_custom_cursor_render(CustomCursorGateInput {
        cursor_mode: CursorMode::RemoteRendered,
        ..base_gate
    }));
}

#[test]
fn telemetry_hud_frame_delay_severity_and_resolution_summary_are_accurate() {
    let mut snap = TelemetrySnapshot {
        encode_ms: 4.2,
        decode_ms: 3.3,
        codec: Some(VideoCodecKind::Hevc),
        hw_accelerated: true,
        chroma: Some(ChromaSubsampling::Yuv444),
        ..TelemetrySnapshot::default()
    };
    let delay_normal = compute_frame_delay_ms(&snap);
    assert!((delay_normal - 7.5).abs() < 0.01);
    assert_eq!(
        classify_frame_delay_severity(delay_normal),
        FrameDelaySeverity::Normal
    );
    assert_eq!(
        classify_frame_delay_severity(24.5),
        FrameDelaySeverity::Normal
    );
    assert_eq!(
        classify_frame_delay_severity(32.0),
        FrameDelaySeverity::Warning
    );
    assert_eq!(
        classify_frame_delay_severity(55.5),
        FrameDelaySeverity::Critical
    );

    assert_eq!(
        format_hud_resolution_summary((3840, 2160), &snap),
        "3840×2160 (4K) · HEVC HW 4:4:4"
    );
    snap.chroma = Some(ChromaSubsampling::Yuv420);
    assert_eq!(
        format_hud_resolution_summary((2560, 1440), &snap),
        "2560×1440 (2K) · HEVC HW"
    );
}

#[test]
fn remote_terminal_bridge_quota_replay_selection_copy_and_theme_contrast_work() {
    let bridge = InMemoryTerminalBridge::new();

    // 1. 最多同时开启 5 个持久化终端会话，第 6 个被明确拒绝，关闭 1 个后可继续开启
    let mut ids = Vec::new();
    for i in 1..=5 {
        let sid = format!("s-{i}");
        let info = bridge
            .open_session(
                sid.clone(),
                format!("PowerShell {i}"),
                Some("pwsh".to_owned()),
                28,
                100,
            )
            .expect("open within 5 quota");
        assert_eq!(info.name, format!("PowerShell {i}"));
        ids.push(sid);
    }
    assert!(
        bridge
            .open_session("s-6".to_owned(), "Overflow".to_owned(), None, 28, 100)
            .is_err()
    );

    // 重命名、写入 stdin、注入输出并通过 attach_session 回放进 TerminalScreenGrid
    bridge
        .rename_session(&ids[0], "后端构建".to_owned())
        .expect("rename");
    bridge.inject_stdout(
        &ids[0],
        b"\r\ncargo test --workspace\r\ntest result: ok.\r\n",
    );
    let (attached, replay) = bridge.attach_session(&ids[0], 24, 80).expect("attach");
    assert_eq!(attached.name, "后端构建");
    assert_eq!((attached.rows, attached.cols), (24, 80));

    let mut grid = TerminalScreenGrid::new(24, 80, DEFAULT_SCROLLBACK_LINES);
    grid.feed_bytes(&replay);
    let sel = TerminalSelection {
        start: (2, 0),
        end: (2, 21),
    };
    assert!(sel.is_non_empty() && sel.contains(2, 5));
    let copied = grid.extract_selection_text(sel.start.0, sel.start.1, sel.end.0, sel.end.1);
    assert_eq!(copied, "cargo test --workspace");

    // 关闭第 5 个会话后配额释放
    bridge.kill_session(&ids[4]).expect("kill 5th");
    assert!(
        bridge
            .open_session(
                "s-6".to_owned(),
                "CMD 1".to_owned(),
                Some("cmd".to_owned()),
                24,
                80
            )
            .is_ok()
    );

    // 键盘 VT 序列编码与自适应行列计算
    let enter_ks = Keystroke {
        modifiers: Modifiers::none(),
        key: "enter".to_owned(),
        key_char: None,
    };
    assert_eq!(
        encode_terminal_keystroke(&enter_ks).as_deref(),
        Some(b"\r".as_slice())
    );
    let ctrl_c = Keystroke {
        modifiers: Modifiers {
            control: true,
            ..Modifiers::none()
        },
        key: "c".to_owned(),
        key_char: None,
    };
    assert_eq!(
        encode_terminal_keystroke(&ctrl_c).as_deref(),
        Some([0x03].as_slice())
    );
    let (rows, cols) = compute_terminal_grid_dimensions(900.0, 560.0, 7.8, 19.0);
    assert!(rows >= 25 && cols >= 100);

    // 终端平台能力门控与深浅双主题 WCAG AA 对比度校验
    let caps = nndesk_application::HostPlatformCapabilities {
        supports_remote_terminal: false,
        ..Default::default()
    };
    assert!(
        !evaluate_feature_capability(
            SessionFeature::RemoteTerminal,
            Some(DeviceOs::Windows),
            Some(&caps)
        )
        .enabled
    );
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        assert!(contrast_ratio(tokens.term_fg, tokens.term_bg) >= 10.0);
        // 回归校验：子菜单普通行、级联行与危险操作行均原生单次设置 `.hover(...)`，绝不触发 GPUI `hover style already set`
        let _ = submenu_option_row("test-opt", tokens, "Export diagnostic logs", false, false);
        let _ = submenu_cascade_row("test-cas", tokens, "Custom", None, true);
        let _ = submenu_option_row_danger("test-danger-restart", tokens, "重启被控端…");
        let _ = submenu_option_row_danger("test-danger-shutdown", tokens, "关闭被控端…");
    }
}

#[test]
fn overlay_z_priority_opaque_popups_and_virtual_display_driver_badge_work() {
    // 1. 严格递增的 `deferred` 绘序优先级：顶栏浮层 < 控制中心一级 < 二级 < 三级 < 模态确认 < 置顶 Toast
    let priorities = [
        DEFERRED_PRIORITY_TOPBAR_POPOVER,
        DEFERRED_PRIORITY_CC_MAIN,
        DEFERRED_PRIORITY_CC_SUBMENU,
        DEFERRED_PRIORITY_CC_FLYOUT,
        DEFERRED_PRIORITY_MODAL,
        DEFERRED_PRIORITY_TOAST,
    ];
    assert!(priorities[0] > 0 && priorities.windows(2).all(|pair| pair[0] < pair[1]));

    // 2. 紧凑小窗（如 520×340）无菜单时保留 HUD，展开菜单时自动避让；标准大窗展开菜单时 HUD 共存
    assert!(should_render_telemetry_hud(true, false, 520.0, 340.0));
    assert!(!should_render_telemetry_hud(true, true, 520.0, 340.0));
    assert!(should_render_telemetry_hud(true, true, 1280.0, 720.0));
    assert!(!should_render_telemetry_hud(false, false, 1280.0, 720.0));

    // 3. 浅/深双主题浮层表面与边框必须 100% 不透明，保证窄窗折叠重叠与暗底白字上方零透底
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        assert_eq!(tokens.popup_surface.a, 1.0);
        assert_eq!(tokens.popup_border.a, 1.0);
        let _ = submenu_option_row_disabled_with_badge(
            "test-vd-driver-badge",
            tokens,
            "Switch to dedicated virtual display",
            "Virtual display driver needed",
            "Windows 被控端尚未安装签名 IddCx 虚拟屏驱动",
            |_, _, _| {},
        );
    }

    // 4. 虚拟屏置灰文案：Windows 缺少 IddCx 驱动显示 `"需虚拟屏驱动"`，非 Windows 平台显示 `"不支持"`
    let no_vd_caps = nndesk_application::HostPlatformCapabilities {
        supports_virtual_display: false,
        ..Default::default()
    };
    let win_vd = evaluate_feature_capability(
        SessionFeature::VirtualDisplay,
        Some(DeviceOs::Windows),
        Some(&no_vd_caps),
    );
    assert!(!win_vd.enabled);
    assert_eq!(win_vd.badge_or_default(), "Virtual display driver needed");
    assert!(
        win_vd
            .disabled_reason
            .as_deref()
            .is_some_and(|r| r.contains("IddCx"))
    );

    for os in [DeviceOs::MacOs, DeviceOs::Linux] {
        let other_vd = evaluate_feature_capability(
            SessionFeature::VirtualDisplay,
            Some(os),
            Some(&no_vd_caps),
        );
        assert!(!other_vd.enabled);
        assert_eq!(other_vd.badge_or_default(), "Not supported");
    }
}
