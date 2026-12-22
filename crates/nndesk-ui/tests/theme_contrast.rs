//! 浅色、深色与跟随系统主题令牌 WCAG 2.1 对比度与度量一致性测试。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use chrono::Utc;
use nndesk_application::{DisplayDescriptor, ports::storage::ThemePreference};
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    ThemeTokens, UI_TRANSITION_DURATION,
    console::device_grid::device_spec_summary,
    contrast_ratio,
    gpui_kit::{WindowAppearance, px},
    motion_allowed, resolve_is_dark,
    session::{
        control_center::{CONTROL_CENTER_PANEL_WIDTH_PX, compute_control_center_panel_geometry},
        topbar::display_tab_label,
    },
};

#[test]
fn light_and_dark_palettes_meet_wcag_aa_contrast_targets() {
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, nndesk_ui::gpui_kit::px(16.0));
        let mode_label = if dark { "dark" } else { "light" };

        // 正文文字在主背景、侧栏、表面与选中态上必须达到 WCAG AA (>= 4.5)
        let body_on_bg = contrast_ratio(tokens.foreground, tokens.background);
        assert!(
            body_on_bg >= 10.0,
            "{mode_label}: foreground/background 对比度不足 ({body_on_bg:.2})"
        );

        let body_on_sidebar = contrast_ratio(tokens.foreground, tokens.sidebar);
        assert!(
            body_on_sidebar >= 10.0,
            "{mode_label}: foreground/sidebar 对比度不足 ({body_on_sidebar:.2})"
        );

        let body_on_surface = contrast_ratio(tokens.foreground, tokens.surface);
        assert!(
            body_on_surface >= 10.0,
            "{mode_label}: foreground/surface 对比度不足 ({body_on_surface:.2})"
        );

        let body_on_selected = contrast_ratio(tokens.foreground, tokens.selected);
        assert!(
            body_on_selected >= 7.0,
            "{mode_label}: foreground/selected 对比度不足 ({body_on_selected:.2})"
        );

        // 次级文字在主背景与侧栏上满足 WCAG AA (>= 4.5)
        let muted_on_bg = contrast_ratio(tokens.muted, tokens.background);
        assert!(
            muted_on_bg >= 4.5,
            "{mode_label}: muted/background 对比度不足 ({muted_on_bg:.2})"
        );

        let muted_on_sidebar = contrast_ratio(tokens.muted, tokens.sidebar);
        assert!(
            muted_on_sidebar >= 4.5,
            "{mode_label}: muted/sidebar 对比度不足 ({muted_on_sidebar:.2})"
        );

        // 主强调按钮前景白字与强调色对比度 >= 3.5（大号按钮/UI 控件标准 >= 3.0）
        let primary_btn = contrast_ratio(tokens.primary_foreground, tokens.accent);
        assert!(
            primary_btn >= 3.5,
            "{mode_label}: primary_foreground/accent 对比度不足 ({primary_btn:.2})"
        );

        // 在线状态胶囊文字在胶囊底色上高对比可读
        let (pill_bg, pill_fg) = tokens.status_pill_colors(true);
        let pill_ratio = contrast_ratio(pill_fg, pill_bg);
        assert!(
            pill_ratio >= 10.0,
            "{mode_label}: status_pill 对比度不足 ({pill_ratio:.2})"
        );

        // 危险色在浮层表面上清晰可辨 (>= 4.0)
        let danger_on_popup = contrast_ratio(tokens.danger, tokens.popup_surface);
        assert!(
            danger_on_popup >= 4.0,
            "{mode_label}: danger/popup_surface 对比度不足 ({danger_on_popup:.2})"
        );

        // 性能监控 HUD 文本在沉稳深色磨砂玻璃底上清晰可读（>= 10.0 且透明度 0.65..=0.80 兼顾浅/深远端背景）
        let hud_ratio = contrast_ratio(tokens.hud_foreground, tokens.hud_surface);
        assert!(
            hud_ratio >= 10.0,
            "{mode_label}: hud_foreground/hud_surface 对比度不足 ({hud_ratio:.2})"
        );
        assert!(
            (0.65..=0.80).contains(&tokens.hud_surface.a),
            "{mode_label}: hud_surface 透明度应为沉稳可读深色玻璃 ({:.2})",
            tokens.hud_surface.a
        );
    }
}

#[test]
fn theme_preference_resolves_system_appearance_and_motion_gate() {
    assert!(!resolve_is_dark(
        ThemePreference::Light,
        WindowAppearance::Dark
    ));
    assert!(resolve_is_dark(
        ThemePreference::Dark,
        WindowAppearance::Light
    ));
    assert!(resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::Dark
    ));
    assert!(resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::VibrantDark
    ));
    assert!(!resolve_is_dark(
        ThemePreference::System,
        WindowAppearance::Light
    ));

    // 统一短过渡时长必须锁定 140ms，系统或用户任一开启减动效即禁播
    assert_eq!(UI_TRANSITION_DURATION.as_millis(), 140);
    assert!(motion_allowed(false, false));
    assert!(!motion_allowed(true, false));
    assert!(!motion_allowed(false, true));
    assert!(!motion_allowed(true, true));
}

#[test]
fn display_tab_label_hides_win32_device_paths_and_submenu_anchors_to_hovered_row() {
    let win_display_1 = DisplayDescriptor {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 144,
        scale_percent: 150,
        ..DisplayDescriptor::default()
    };
    let win_display_2 = DisplayDescriptor {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 2560,
        is_primary: false,
        ..DisplayDescriptor::default()
    };
    let virtual_display = DisplayDescriptor {
        id: 2,
        name: r"\\.\DISPLAY3".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 144,
        is_virtual: true,
        ..DisplayDescriptor::default()
    };

    assert_eq!(display_tab_label(&win_display_1), "Display 1");
    assert_eq!(display_tab_label(&win_display_2), "Display 2");
    assert_eq!(
        display_tab_label(&virtual_display),
        "Dedicated virtual display"
    );

    let theme = ThemeTokens::from_dark(true, px(16.0));
    let topbar_h = f32::from(theme.metrics.session_topbar_height);
    let regular = compute_control_center_panel_geometry(1280.0, 800.0, topbar_h, false);
    assert_eq!(regular.width_px, CONTROL_CENTER_PANEL_WIDTH_PX);
    assert!(regular.top_offset_px >= topbar_h);
    let mini = compute_control_center_panel_geometry(520.0, 340.0, topbar_h, false);
    assert!(mini.width_px <= 364.0 && mini.width_px >= 280.0);
    assert!(mini.max_height_px <= 340.0 - topbar_h);
}

#[test]
fn hero_device_spec_summary_shows_readable_os_spec_without_raw_endpoint_hash() {
    let endpoint = EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("valid endpoint");
    let now = Utc::now();
    let mut device =
        Device::new("bwy-bjb", endpoint.clone(), DeviceOs::Windows, now).expect("valid device");
    device.mark_online(vec!["192.168.1.42".to_owned()], now);

    let spec = device_spec_summary(&device);
    assert!(spec.starts_with("Windows · "), "实际 spec: {spec}");
    assert!(
        !spec.contains(&endpoint.short_label()),
        "Hero spec 不应裸露十六进制节点哈希: {spec}"
    );
}

#[test]
fn brand_logo_asset_and_assist_pin_formatting_meet_visual_contracts() {
    // 2B 陶瓷白·苹果蓝内嵌 PNG 资产必须为合法 256×256 透明底图像，且全局 Arc 缓存指针复用
    let png_bytes = nndesk_ui::theme::ui_surface::brand_logo_png_bytes();
    assert!(
        png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "品牌图标内嵌字节必须以 PNG 魔数开头"
    );
    let decoded = image::load_from_memory(png_bytes)
        .expect("品牌图标 PNG 应可无损解码")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (256, 256));
    assert_eq!(
        decoded.get_pixel(0, 0).0[3],
        0,
        "品牌图标四角应保持完全透明"
    );
    assert_eq!(
        decoded.get_pixel(255, 255).0[3],
        0,
        "品牌图标右下角应保持完全透明"
    );
    let img_a = nndesk_ui::theme::ui_surface::brand_logo_image();
    let img_b = nndesk_ui::theme::ui_surface::brand_logo_image();
    assert!(
        std::sync::Arc::ptr_eq(&img_a, &img_b),
        "brand_logo_image 应复用同一全局 Arc<Image> 缓存实例"
    );

    assert_eq!(
        nndesk_ui::console::quick_assist::format_pin("847291"),
        "847 291"
    );
    assert_eq!(
        nndesk_ui::console::quick_assist::format_pin(" 847 291 "),
        "847 291"
    );
    // 多字节 UTF-8 / 中文输入按字符边界切分，绝不因字节索引越界 panic
    assert_eq!(nndesk_ui::console::quick_assist::format_pin("中文"), "中文");
    assert_eq!(
        nndesk_ui::console::quick_assist::format_pin("远程协助验证"),
        "远程协 助验证"
    );
    assert_eq!(
        nndesk_ui::console::quick_assist::compact_ticket("中文设备测试连接票据共十二字"),
        "中文设备测试连接票据共十二字"
    );
    assert_eq!(
        nndesk_ui::console::quick_assist::compact_ticket(
            "这是一段超过二十四个汉字的远程协助多字节测试目标字符串末尾标识"
        ),
        "这是一段超过二十四个汉字…符串末尾标识"
    );
    assert_eq!(
        nndesk_ui::console::quick_assist::compact_ticket("nnd1:0123456789abcdef0123456789abcdef"),
        "nnd1:0123456…abcdef"
    );

    // 分享口令智能解析：支持微信/飞书多行口令、单行空格拼接、EndpointId + PIN 及纯多字节中文无 panic
    let (ticket, pin) = nndesk_ui::console::quick_assist::parse_assist_share_input(
        "NNDesk 远程协助\n票据：nnd1:0123456789abcdef\n验证码：847 291",
    );
    assert_eq!(ticket, "nnd1:0123456789abcdef");
    assert_eq!(pin.as_deref(), Some("847291"));

    let (ticket_inline, pin_inline) =
        nndesk_ui::console::quick_assist::parse_assist_share_input("nnd1:abc-def_123456 902314");
    assert_eq!(ticket_inline, "nnd1:abc-def_123456");
    assert_eq!(pin_inline.as_deref(), Some("902314"));

    // 局域网发现卡片优先展示 RFC1918 私网 IP，过滤外部公网 QAD 反射地址
    assert_eq!(
        nndesk_ui::console::quick_assist::preferred_lan_address_label(&[
            "61.183.115.202:51820".to_owned(),
            "192.168.1.42:51820".to_owned(),
        ]),
        "192.168.1.42"
    );
    assert_eq!(
        nndesk_ui::console::quick_assist::preferred_lan_address_label(&[
            "61.183.115.202:51820".to_owned(),
        ]),
        "Same-subnet direct connection"
    );

    // 标准高度窗口下控制中心主动为右下角性能 HUD 预留垂直净空，HUD 稳固留在右下角且零重叠
    let cc_no_hud =
        nndesk_ui::session::control_center::compute_control_center_panel_geometry_with_hud(
            1280.0, 760.0, 36.0, false, false,
        );
    let cc_with_hud =
        nndesk_ui::session::control_center::compute_control_center_panel_geometry_with_hud(
            1280.0, 760.0, 36.0, false, true,
        );
    assert!(cc_with_hud.max_height_px < cc_no_hud.max_height_px);
    assert!(
        cc_with_hud.top_offset_px + cc_with_hud.max_height_px <= 760.0 - 120.0,
        "控制中心底缘应停留在右下角 HUD 之上"
    );

    let (ep_target, ep_pin) = nndesk_ui::console::quick_assist::parse_assist_share_input(
        "EndpointId：b87e34129900aabbccddfaae\nPIN: 314 159",
    );
    assert_eq!(ep_target, "b87e34129900aabbccddfaae");
    assert_eq!(ep_pin.as_deref(), Some("314159"));

    let (cjk_target, cjk_pin) =
        nndesk_ui::console::quick_assist::parse_assist_share_input("中文设备备注测试");
    assert_eq!(cjk_target, "中文设备备注测试");
    assert_eq!(cjk_pin, None);

    assert_eq!(nndesk_ui::application_title(), "nnDesk");
}

#[test]
fn in_memory_bridge_tracks_active_sessions_recent_targets_and_account_lifecycle() {
    use nndesk_application::ports::storage::AppSettings;
    use nndesk_domain::{AccessMode, StreamProfile};
    use nndesk_ui::{InMemoryUiBridge, SessionLaunchRequest, UiAppBridge};

    let local_ep = EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("valid endpoint");
    let peer_ep = EndpointIdentity::parse("c98f45238811bbccddee0011").expect("valid endpoint");
    let now = Utc::now();
    let device = Device::new("bwy-bjb", peer_ep.clone(), DeviceOs::Windows, now).expect("device");
    let device_id = device.id;

    let bridge = InMemoryUiBridge::new(local_ep, vec![device], Vec::new(), AppSettings::default());
    assert_eq!(bridge.active_session_count(&device_id), 0);
    assert!(bridge.focus_device_session(&device_id).is_err());

    bridge
        .open_session(SessionLaunchRequest {
            device_id: Some(device_id),
            target_input: peer_ep.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: None,
        })
        .expect("open session");
    assert_eq!(bridge.active_session_count(&device_id), 1);
    assert!(bridge.focus_device_session(&device_id).is_ok());
    assert!(bridge.disconnect_device_sessions(&device_id).is_ok());
    assert_eq!(bridge.active_session_count(&device_id), 0);

    // 最近连接持久化读写闭环
    bridge
        .save_recent_assist_targets(vec!["nnd1:recent-peer-01".to_owned()])
        .expect("save recent");
    assert_eq!(
        bridge.recent_assist_targets(),
        vec!["nnd1:recent-peer-01".to_owned()]
    );

    // 账号登录 / 同步 / 退出与服务器连通性探测及一键切换自建中继闭环
    assert!(!bridge.account_snapshot().signed_in);
    assert_eq!(bridge.account_snapshot().advertised_relay_url, None);
    assert_eq!(bridge.account_snapshot().relay_quic_port, None);
    let probe = bridge
        .test_server_connection("https://nndesk.example.com/")
        .expect("probe server");
    assert!(probe.latency_ms > 0);
    assert_eq!(
        probe.relay_url.as_deref(),
        Some("https://nndesk.example.com")
    );
    assert_eq!(probe.relay_quic_port, Some(7842));

    let logged = bridge
        .login_account("https://nndesk.example.com", "alice", "secret123")
        .expect("login");
    assert!(logged.signed_in);
    assert_eq!(logged.username.as_deref(), Some("alice"));
    assert_eq!(
        logged.advertised_relay_url.as_deref(),
        Some("https://nndesk.example.com")
    );
    assert_eq!(logged.relay_quic_port, Some(7842));

    // 默认策略为 DefaultN0，不应误判为已启用自建中继；一键切换后应写入 Custom 并递增 revision
    let rev_before = bridge.settings().revision;
    assert!(!nndesk_ui::console::relay_policy_matches_url(
        &bridge.settings().relay_policy,
        "https://nndesk.example.com"
    ));
    let updated = bridge
        .apply_custom_relay("https://nndesk.example.com/")
        .expect("apply custom relay");
    assert_eq!(updated.revision, rev_before + 1);
    assert!(nndesk_ui::console::relay_policy_matches_url(
        &updated.relay_policy,
        "https://nndesk.example.com"
    ));
    assert!(bridge.apply_custom_relay("   ").is_err());

    assert_eq!(bridge.sync_account_devices().expect("sync"), 1);
    bridge.logout_account().expect("logout");
    assert!(!bridge.account_snapshot().signed_in);
    assert_eq!(bridge.account_snapshot().advertised_relay_url, None);

    // 端口映射规则新增、冲突检测、实时启停与删除闭环
    assert!(bridge.port_forward_rules().is_empty());
    let created = bridge
        .add_port_forward_rule(device_id, 15432, "127.0.0.1".to_owned(), 5432)
        .expect("add port forward rule");
    assert!(created.rule.enabled);
    assert_eq!(
        created.active_local_addr.as_deref(),
        Some("127.0.0.1:15432")
    );
    assert_eq!(bridge.port_forward_rules().len(), 1);
    assert!(
        bridge
            .add_port_forward_rule(device_id, 15432, "127.0.0.1".to_owned(), 6379)
            .is_err(),
        "相同本地监听端口必须被冲突拦截"
    );
    let stopped = bridge
        .toggle_port_forward_rule(device_id, created.rule.id, false)
        .expect("stop rule");
    assert!(!stopped.rule.enabled);
    assert!(stopped.active_local_addr.is_none());
    let restarted = bridge
        .toggle_port_forward_rule(device_id, created.rule.id, true)
        .expect("restart rule");
    assert!(restarted.rule.enabled);
    assert_eq!(
        restarted.active_local_addr.as_deref(),
        Some("127.0.0.1:15432")
    );
    bridge
        .remove_port_forward_rule(created.rule.id)
        .expect("remove rule");
    assert!(bridge.port_forward_rules().is_empty());

    // 设备收藏菜单闭环（收藏 <-> 取消收藏持久化切换）
    let fav_on = bridge.toggle_favorite(device_id).expect("favorite on");
    assert!(fav_on.favorite);
    let fav_off = bridge.toggle_favorite(device_id).expect("favorite off");
    assert!(!fav_off.favorite);
}

/// 回归测试：浅色/深色模式下系统关闭按钮悬停与按压底色及语义 Toast 胶囊对比度均达到高可读性要求。
#[test]
fn close_button_active_and_semantic_toast_contrast_are_legible_in_both_themes() {
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        let mode = if dark { "dark" } else { "light" };
        // 关闭按钮悬停与按压均保持红底配高对比白字，杜绝浅色模式按压时回落灰底白字看不清。
        let close_hover_ratio =
            contrast_ratio(tokens.primary_foreground, tokens.window_close_hover);
        assert!(
            close_hover_ratio >= 4.0,
            "{mode}: 关闭按钮悬停对比度不足 ({close_hover_ratio:.2})"
        );
        // Error Toast 使用 foreground_on(danger) 确保深浅模式下均达到 WCAG AA (>= 4.5)，
        // Info Toast 浮层底配深/浅主字清晰可读。
        assert!(
            contrast_ratio(tokens.foreground_on(tokens.danger), tokens.danger) >= 4.5,
            "{mode}: Error Toast 对比度不足"
        );
        assert!(
            contrast_ratio(tokens.foreground, tokens.popup_surface) >= 10.0,
            "{mode}: Info Toast 对比度不足"
        );
    }
}

/// 回归测试：浅/深双模式下语义成功/警告/危险与次级提示文字在底色和半透明状态胶囊上均达到 WCAG AA (>= 4.5)。
#[test]
fn semantic_text_tokens_meet_wcag_aa_on_surfaces_and_tinted_pills() {
    use gpui_kit::Rgba;

    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        let mode = if dark { "dark" } else { "light" };
        for (label, fg) in [
            ("success_text", tokens.success_text),
            ("warning_text", tokens.warning_text),
            ("danger", tokens.danger),
            ("muted", tokens.muted),
        ] {
            for (bg_label, bg) in [
                ("background", tokens.background),
                ("surface", tokens.surface),
                ("surface_subtle", tokens.surface_subtle),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{mode}: {label} on {bg_label} contrast {ratio:.2} < 4.5"
                );
            }
        }
        let warn_pill_bg: gpui_kit::Hsla = Rgba::from(tokens.surface)
            .blend(Rgba::from(tokens.warning.opacity(if dark {
                0.18
            } else {
                0.12
            })))
            .into();
        let warn_pill_ratio = contrast_ratio(tokens.warning_text, warn_pill_bg);
        assert!(
            warn_pill_ratio >= 4.5,
            "{mode}: warning_text on warning pill contrast {warn_pill_ratio:.2} < 4.5"
        );
        let ok_pill_bg: gpui_kit::Hsla = Rgba::from(tokens.surface)
            .blend(Rgba::from(tokens.success.opacity(if dark {
                0.16
            } else {
                0.10
            })))
            .into();
        let ok_pill_ratio = contrast_ratio(tokens.success_text, ok_pill_bg);
        assert!(
            ok_pill_ratio >= 4.5,
            "{mode}: success_text on success pill contrast {ok_pill_ratio:.2} < 4.5"
        );
    }
}

/// 回归测试：端口转发运行态与冲突警告等语义角色实际前景/背景组合在浅/深双模式下均满足 WCAG AA (>= 4.5)。
#[test]
fn rendered_semantic_role_text_pairs_meet_wcag_aa_in_both_themes() {
    use gpui_kit::Rgba;

    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        let mode = if dark { "dark" } else { "light" };

        // 运行中的端口转发规则文字使用 success_text，落在卡片表面与次级表面之上。
        for (bg_label, bg) in [
            ("surface", tokens.surface),
            ("surface_subtle", tokens.surface_subtle),
        ] {
            let ratio = contrast_ratio(tokens.success_text, bg);
            assert!(
                ratio >= 4.5,
                "{mode}: success_text on {bg_label} contrast {ratio:.2} < 4.5"
            );
        }

        // 端口冲突建议文字使用 warning_text，覆盖弹层表面与叠加 warning 色调的提示底色。
        let warning_on_popup = contrast_ratio(tokens.warning_text, tokens.popup_surface);
        assert!(
            warning_on_popup >= 4.5,
            "{mode}: warning_text on popup_surface contrast {warning_on_popup:.2} < 4.5"
        );
        let warning_tint = if dark { 0.18 } else { 0.12 };
        let tinted_popup: gpui_kit::Hsla = Rgba::from(tokens.popup_surface)
            .blend(Rgba::from(tokens.warning.opacity(warning_tint)))
            .into();
        let warning_on_tinted = contrast_ratio(tokens.warning_text, tinted_popup);
        assert!(
            warning_on_tinted >= 4.5,
            "{mode}: warning_text on tinted warning background contrast {warning_on_tinted:.2} < 4.5"
        );
    }
}

/// 回归测试：驱动就绪标签与文件传输队列状态文字在浅/深双模式下均满足 WCAG AA (>= 4.5)。
#[test]
fn driver_and_transfer_status_text_pairs_meet_wcag_aa_in_both_themes() {
    for dark in [false, true] {
        let tokens = ThemeTokens::from_dark(dark, px(16.0));
        let mode = if dark { "dark" } else { "light" };
        for (label, fg, bg_label, bg) in [
            (
                "driver ready success_text",
                tokens.success_text,
                "surface_subtle",
                tokens.surface_subtle,
            ),
            (
                "driver pending muted",
                tokens.muted,
                "surface_subtle",
                tokens.surface_subtle,
            ),
            (
                "transfer completed success_text",
                tokens.success_text,
                "surface",
                tokens.surface,
            ),
            (
                "transfer cancelled muted",
                tokens.muted,
                "surface",
                tokens.surface,
            ),
        ] {
            let ratio = contrast_ratio(fg, bg);
            assert!(
                ratio >= 4.5,
                "{mode}: {label} on {bg_label} contrast {ratio:.2} < 4.5"
            );
        }
    }
}

/// 递归收集目录下的 Rust 源码文件，供源码级语义前景卫生回归测试扫描。
fn collect_rs_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

/// 提取源码中的全部 `.text_color(...)` 调用文本（按括号配平，兼容 rustfmt 多行换行）。
fn text_color_calls(source: &str) -> Vec<String> {
    const PREFIX: &str = ".text_color(";
    let mut calls = Vec::new();
    let mut search_from = 0;
    while let Some(relative_start) = source[search_from..].find(PREFIX) {
        let start = search_from + relative_start;
        let mut depth = 0_usize;
        let mut end = None;
        for (offset, ch) in source[start + PREFIX.len()..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' if depth == 0 => {
                    end = Some(start + PREFIX.len() + offset + 1);
                    break;
                }
                ')' => depth -= 1,
                _ => {}
            }
        }
        let Some(end) = end else {
            break;
        };
        calls.push(source[start..end].to_owned());
        search_from = end;
    }
    calls
}

/// 判断调用是否引用裸 `theme.success` / `theme.warning` 装饰令牌（明确排除 `_text` 语义文字令牌）。
fn uses_bare_semantic_decorative_token(call: &str) -> bool {
    ["theme.success", "theme.warning"].iter().any(|token| {
        call.match_indices(token).any(|(index, _)| {
            let next = call[index + token.len()..].chars().next();
            !next.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
    })
}

/// 归一化空白，便于比较 rustfmt 换行前后的调用文本。
fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 源码卫生回归：UI 视图中的文字前景禁用裸 `theme.success` / `theme.warning`。
/// 仅放行已逐一核实为装饰图标的两处调用，其余出现即视为未迁移缺陷。
#[test]
fn semantic_decorative_tokens_are_not_used_as_text_foregrounds_in_views() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);

    // 白名单仅含已核实的装饰图标调用：
    // - settings_update_progress.rs 中 Shield 图标容器的 success 着色；
    // - overlays.rs 中 Shield Icon 自身的 warning 着色。
    let decorative_allowlist = [
        (
            "console/settings_update_progress.rs",
            ".text_color(theme.success)",
        ),
        ("session/overlays.rs", ".text_color(theme.warning)"),
    ];

    let mut violations = Vec::new();
    for file in files {
        let Ok(source) = fs::read_to_string(&file) else {
            continue;
        };
        let relative = file
            .strip_prefix(&src_root)
            .expect("source file under src root")
            .to_string_lossy()
            .replace('\\', "/");
        for call in text_color_calls(&source) {
            if !uses_bare_semantic_decorative_token(&call) {
                continue;
            }
            let normalized = normalize_whitespace(&call);
            let allowed = decorative_allowlist
                .iter()
                .any(|(path, expected)| relative == *path && normalized == *expected);
            if !allowed {
                violations.push(format!("{relative}: {normalized}"));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "存在未迁移的语义文字前景调用，应改用 success_text/warning_text:\n{}",
        violations.join("\n")
    );
}
