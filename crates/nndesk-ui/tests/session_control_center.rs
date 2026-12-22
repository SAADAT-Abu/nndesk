//! 远程会话控制中心与安全回执专项回归测试：
//! 覆盖 8 秒 Ack 超时清理、连点防反转、全量 `SystemControlKind` 分支、`BitrateChoice` 自动高亮保活、
//! 自适应当前窗口分辨率防抖计算与新平台能力矩阵门控。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Barrier, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{HostPlatformCapabilities, SystemControlKind};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, DeviceOs, PrivacyScreenMode, QualityPreset, StreamProfile,
};
use nndesk_ui::{
    BannerTone, InputBridge, SessionFeature, SystemControlAck, SystemControlAckTracker,
    TrackedSystemControlAck, evaluate_feature_capability,
    session::{
        BitrateChoice,
        capabilities::{SYSTEM_CONTROL_ACK_TIMEOUT, compute_adaptive_resolution_target},
        format_privacy_mode_hint,
    },
};

/// 独占屏也使用 VirtualDisplay 回执，但没有挂载槽位，不能进入等待新增屏的阶段。
#[test]
fn exclusive_virtual_display_ack_does_not_wait_for_topology() {
    let mut tracker = SystemControlAckTracker::default();
    let start = Instant::now();
    tracker.begin_virtual_display_at(start);
    tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VirtualDisplay,
        accepted: true,
        detail: None,
    });
    assert!(!tracker.has_any_pending());
    assert!(
        tracker
            .expire_stale_pending(start + SYSTEM_CONTROL_ACK_TIMEOUT)
            .is_empty()
    );
}

#[test]
fn ack_tracker_expires_stale_pending_after_eight_seconds_without_inverting_state() {
    assert_eq!(SYSTEM_CONTROL_ACK_TIMEOUT, Duration::from_secs(8));

    let mut tracker = SystemControlAckTracker::default();
    assert!(tracker.restore_host_audio);
    assert!(tracker.hardware_codec_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.has_any_pending());

    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let _ = tracker.begin_host_mute_at(true, t0);
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let _ = tracker.begin_hardware_codec_at(false, t0);
    tracker.begin_display_mode_at(t0);
    tracker.begin_display_scale_at(t0);
    assert!(tracker.has_any_pending());

    // 7 秒内绝不提前清理，且已提交状态保持原值不被乐观翻转
    let before_timeout = tracker.expire_stale_pending(t0 + Duration::from_secs(7));
    assert!(before_timeout.is_empty());
    assert!(tracker.pending_privacy_screen.is_some());
    assert!(tracker.pending_host_mute.is_some());
    assert!(tracker.pending_mic_passthrough.is_some());
    assert!(!tracker.privacy_screen_enabled);
    assert!(!tracker.host_muted);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);

    // 到达 8 秒超时：全部挂起态自动清空并返回 Error 告警，绝不永久停留在「正在等待被控端确认…」
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 6);
    assert!(expired.iter().all(|o| o.tone == BannerTone::Error));
    assert!(expired.iter().all(|o| o.message.contains("timed out")));
    assert!(!tracker.has_any_pending());
    assert!(!tracker.privacy_screen_enabled);
    assert!(!tracker.host_muted);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);
}

#[test]
fn ack_tracker_commits_all_extended_control_kinds_and_prevents_in_flight_inversion() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 1. 隐私防窥三态（BlackoutCurtain -> MonitorPowerOff -> Off）
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    // 挂起态存在时，UI 与 actions 层据此屏蔽重复点击，确保目标态不会在等待期间被连点反转
    assert_eq!(
        tracker.pending_privacy_screen.map(|op| op.target),
        Some(PrivacyScreenMode::BlackoutCurtain)
    );
    let ok_curtain = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_curtain.tone, BannerTone::Success);
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());

    // 2. 切换至 MonitorPowerOff 失败时原状态保持不变
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let fail_power = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: false,
        detail: Some("显示器不支持 DDC/CI 关闭".to_owned()),
    });
    assert_eq!(fail_power.tone, BannerTone::Error);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());

    // 3. MicPassthrough 成功与失败回执
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let ok_mic = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_mic.tone, BannerTone::Success);
    assert!(tracker.mic_passthrough_enabled);

    // 4. HardwareCodec / DisplayMode / DisplayScale / LaunchApp 全部无遗漏处理
    let _ = tracker.begin_hardware_codec_at(false, t0);
    let ok_hw = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::HardwareCodec,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_hw.tone, BannerTone::Success);
    assert!(!tracker.hardware_codec_enabled);

    tracker.begin_display_mode_at(t0);
    let ok_mode = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DisplayMode,
        accepted: true,
        detail: Some("已切换至 1920×1080 @ 60Hz".to_owned()),
    });
    assert_eq!(ok_mode.tone, BannerTone::Success);
    assert!(tracker.pending_display_mode.is_none());

    tracker.begin_display_scale_at(t0);
    let err_scale = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DisplayScale,
        accepted: false,
        detail: Some("Wayland 暂不支持动态缩放".to_owned()),
    });
    assert_eq!(err_scale.tone, BannerTone::Error);
    assert!(tracker.pending_display_scale.is_none());

    let ok_launch = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::LaunchApp,
        accepted: true,
        detail: None,
    });
    assert_eq!(ok_launch.tone, BannerTone::Success);
}

#[test]
fn bitrate_choice_auto_highlight_survives_fps_and_chroma_changes_and_custom_clamps() {
    let mut choice = BitrateChoice::default();
    assert!(choice.is_auto());
    assert_eq!(choice.max_bitrate_kbps(), 45_000);

    // 模拟在自动码率下调整帧率与开启真彩 4:4:4 / 10-bit HDR：显式 BitrateChoice 保持 Auto 高亮不变
    let mut profile = StreamProfile::balanced();
    choice.apply_to_profile(&mut profile);
    assert_eq!(profile.quality_preset, QualityPreset::Balanced);

    profile.target_fps = 144;
    profile.chroma = ChromaSubsampling::Yuv444;
    profile.color_depth = ColorDepth::Bit10;
    profile.quality_preset = QualityPreset::Custom;
    assert!(
        choice.is_auto(),
        "切换帧率或 4:4:4 绝不能破坏「自动」码率高亮"
    );

    // 预设档位：原画 30M / 超清 14M / 高清 8M
    let preset_30m = BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS);
    preset_30m.apply_to_profile(&mut profile);
    assert_eq!(profile.max_bitrate_kbps, 30_000);
    assert!(!preset_30m.is_auto());

    // 自定义码率步进与 1M..=500M 钳制
    choice = BitrateChoice::Custom(1_000).step_custom(-10);
    assert_eq!(choice, BitrateChoice::Custom(1_000));
    choice = BitrateChoice::Custom(496_000).step_custom(10);
    assert_eq!(choice, BitrateChoice::Custom(500_000));
    assert_eq!(choice.display_mbps(), 500);
}

#[test]
fn adaptive_window_resolution_target_clamps_even_min_size_and_hysteresis() {
    // 1.5x DPI 换算并向下取偶数，最小保底 640×480
    assert_eq!(
        compute_adaptive_resolution_target(1281.0, 721.0, 1.5, None),
        Some((1922, 1082))
    );
    assert_eq!(
        compute_adaptive_resolution_target(300.0, 200.0, 1.0, None),
        Some((640, 480))
    );
    // 宽高变化均小于 16px 时忽略抖动
    assert_eq!(
        compute_adaptive_resolution_target(1285.0, 725.0, 1.0, Some((1280, 720))),
        None
    );
    // 变化 >= 16px 时触发新分辨率同步
    assert_eq!(
        compute_adaptive_resolution_target(1300.0, 720.0, 1.0, Some((1280, 720))),
        Some((1300, 720))
    );
    // 非法输入安全返回 None
    assert_eq!(
        compute_adaptive_resolution_target(f32::NAN, 720.0, 1.0, None),
        None
    );
}

#[test]
fn new_platform_capabilities_and_input_capture_forwarding_work() {
    let caps = HostPlatformCapabilities {
        supports_privacy_screen: true,
        supports_lock_input: true,
        supports_host_mute: true,
        supports_virtual_display: true,
        supports_ctrl_alt_del: true,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: false,
        supports_remote_terminal: false,
        missing_permissions: Vec::new(),
    };

    assert!(
        !evaluate_feature_capability(
            SessionFeature::MicPassthrough,
            Some(DeviceOs::Windows),
            Some(&caps)
        )
        .enabled
    );
    assert!(
        !evaluate_feature_capability(
            SessionFeature::DisplayModeSwitch,
            Some(DeviceOs::Linux),
            Some(&caps)
        )
        .enabled
    );
    assert!(
        !evaluate_feature_capability(
            SessionFeature::DisplayScaleSwitch,
            Some(DeviceOs::MacOs),
            Some(&caps)
        )
        .enabled
    );

    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    assert!(!bridge.should_forward_system_shortcuts());
    bridge.set_capturing(true);
    assert!(bridge.should_forward_system_shortcuts());
}

#[test]
fn ack_tracker_reset_for_new_session_clears_committed_and_pending_states() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    // 先将全部主机作用域开关提交为非默认值，并挂起多个在途请求
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_host_mute_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MuteHostAudio,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_mic_passthrough_at(true, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::MicPassthrough,
        accepted: true,
        detail: None,
    });
    let _ = tracker.begin_hardware_codec_at(false, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::HardwareCodec,
        accepted: true,
        detail: None,
    });
    tracker.restore_host_audio = false;

    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0);
    let _ = tracker.begin_host_mute_at(false, t0);
    tracker.begin_virtual_display_at(t0);
    tracker.begin_restore_displays_at(t0);
    tracker.begin_display_mode_at(t0);
    tracker.begin_display_scale_at(t0);
    assert!(tracker.has_any_pending());
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);
    assert!(tracker.host_muted);
    assert!(tracker.remote_input_locked);
    assert!(tracker.mic_passthrough_enabled);
    assert!(!tracker.hardware_codec_enabled);
    assert!(!tracker.restore_host_audio);

    // 模拟重连新会话代次：所有主机作用域已提交开关与全部挂起操作必须归位
    tracker.reset_for_new_session();

    assert!(!tracker.has_any_pending());
    assert!(!tracker.privacy_screen_enabled);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.host_muted);
    assert!(!tracker.remote_input_locked);
    assert!(!tracker.mic_passthrough_enabled);
    assert!(tracker.hardware_codec_enabled);
    assert!(tracker.restore_host_audio);
}

/// 回归测试：`VideoFrameStore::push_decoded_frame_owned` 直接接管紧致 BGRA 帧零拷贝构造 `RenderImage`，
/// 并保留完整像素数据供按需截屏通过 `as_bytes(0)` 读取。
#[test]
fn video_frame_store_push_owned_zero_copy_preserves_bgra_pixels_for_screenshot() {
    use nndesk_application::ports::media::{DecodedFrame, PixelFormat};
    use nndesk_ui::VideoFrameStore;

    let mut store = VideoFrameStore::default();
    let pixels = vec![
        10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let frame = DecodedFrame {
        frame_seq: 7,
        capture_timestamp_us: 100_000,
        decode_time_us: 500,
        width: 2,
        height: 2,
        stride: 8,
        pixel_format: PixelFormat::Bgra8,
        data: pixels.clone(),
    };
    let rendered = store
        .push_decoded_frame_owned(frame)
        .expect("owned push must succeed");
    assert_eq!(store.resolution(), (2, 2));
    assert_eq!(store.last_frame_seq(), 7);
    assert_eq!(rendered.as_bytes(0), Some(pixels.as_slice()));
}

/// 回归测试：现代分段控制中心面板宽度与高度随视口严格钳制（364px 标准宽、小窗自适应、矮视口不顶入 36px 顶栏），
/// 并验证 5 项分段标签页循环切换与静音滑块自动解静音策略。
#[test]
fn control_center_panel_geometry_tab_state_and_volume_auto_unmute_work() {
    use nndesk_ui::session::{
        CONTROL_CENTER_PANEL_MIN_WIDTH_PX, CONTROL_CENTER_PANEL_WIDTH_PX, ControlCenterTab,
        capture_policy::should_auto_unmute_on_volume_change, compute_control_center_panel_geometry,
        control_center::ControlCenterState,
    };

    // 1. 标准大窗与紧凑小窗宽度/高度几何验证
    let regular = compute_control_center_panel_geometry(1280.0, 800.0, 36.0, false);
    assert_eq!(regular.width_px, CONTROL_CENTER_PANEL_WIDTH_PX);
    assert_eq!(regular.top_offset_px, 40.0);
    assert_eq!(regular.max_height_px, 740.0);

    let mini = compute_control_center_panel_geometry(520.0, 340.0, 36.0, false);
    assert_eq!(mini.width_px, CONTROL_CENTER_PANEL_WIDTH_PX);
    assert_eq!(mini.max_height_px, 280.0);

    let ultra_narrow = compute_control_center_panel_geometry(320.0, 160.0, 36.0, false);
    assert!(
        ultra_narrow.width_px >= CONTROL_CENTER_PANEL_MIN_WIDTH_PX
            && ultra_narrow.width_px <= 304.0
    );
    let snapped_top = ultra_narrow
        .top_offset_px
        .min(160.0 - 8.0 - ultra_narrow.max_height_px);
    assert!(
        snapped_top >= 40.0,
        "矮视口控制中心绝不能顶入 36px 顶栏：y={snapped_top}"
    );

    // 2. 5 项分段标签页循环切换并自动收起内联展开区
    let mut cc = ControlCenterState::default();
    cc.open_menu();
    assert!(cc.open);
    assert_eq!(cc.active_tab, ControlCenterTab::Quality);
    assert!(cc.select_tab(ControlCenterTab::Display));
    cc.show_more_resolutions = true;
    cc.show_more_scales = true;
    assert!(cc.step_tab(1));
    assert_eq!(cc.active_tab, ControlCenterTab::Audio);
    assert!(!cc.show_more_resolutions && !cc.show_more_scales);
    assert!(cc.step_tab(-1));
    assert_eq!(cc.active_tab, ControlCenterTab::Display);
    assert!(cc.step_tab(-2));
    assert_eq!(cc.active_tab, ControlCenterTab::Tools);

    // 3. 本地静音态下拖动音量滑块 > 0 自动解除静音；0 音量或远端不支持音频时不误开
    assert!(should_auto_unmute_on_volume_change(false, 0.35, true));
    assert!(!should_auto_unmute_on_volume_change(false, 0.0, true));
    assert!(!should_auto_unmute_on_volume_change(true, 0.5, true));
    assert!(!should_auto_unmute_on_volume_change(false, 0.5, false));
}

/// 回归测试（B3）：
/// 二级子菜单 4 种模式勾选保持严格互斥，同时三级「其他分辨率」列表在 `!adaptive_window_resolution` 时
/// 对当前生效分辨率（含 `FollowRemote` / `FollowLocalDisplay` 态）单选高亮 `✓`。
#[test]
fn other_resolutions_flyout_marks_active_resolution_while_keeping_level2_modes_exclusive() {
    use nndesk_ui::session::{
        DisplayResolutionMode, is_flyout_resolution_selected, resolve_resolution_menu_selection,
    };

    let follow_remote_sel = resolve_resolution_menu_selection(DisplayResolutionMode::FollowRemote);
    assert!(follow_remote_sel.follow_remote_checked);
    assert!(!follow_remote_sel.follow_local_checked);
    assert!(!follow_remote_sel.adaptive_window_checked);
    assert_eq!(follow_remote_sel.custom_selected, None);

    // 跟随被控端 4K 时：二级级联行不标 Custom 摘要，但三级飞出列表内的 3840×2160 高亮 `✓`
    assert!(is_flyout_resolution_selected(
        follow_remote_sel.custom_selected,
        false,
        (3840, 2160),
        (3840, 2160),
    ));
    assert!(!is_flyout_resolution_selected(
        follow_remote_sel.custom_selected,
        false,
        (3840, 2160),
        (1920, 1080),
    ));

    // 显式切往 1920×1080 在途（快照仍为 3840×2160）时：仅目标 1920×1080 单选高亮，绝不出现双 `✓`
    assert!(is_flyout_resolution_selected(
        Some((1920, 1080)),
        false,
        (3840, 2160),
        (1920, 1080),
    ));
    assert!(!is_flyout_resolution_selected(
        Some((1920, 1080)),
        false,
        (3840, 2160),
        (3840, 2160),
    ));

    // 自适应当前窗口开启时：三级飞出列表内不勾选固定档位
    assert!(!is_flyout_resolution_selected(
        None,
        true,
        (1920, 1080),
        (1920, 1080),
    ));
}

/// 回归锁死 `DetachVirtualDisplay` 与 `VirtualDisplay` 回执文案隔离：
/// 关闭虚拟屏失败时必须提示「销毁虚拟显示器失败」而非「启用虚拟屏失败」，且挂载回执保持不变。
#[test]
fn detach_virtual_display_ack_formats_destroy_message_without_affecting_attach_ack() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();

    tracker.begin_virtual_display_at(t0);
    let detach_err = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DetachVirtualDisplay,
        accepted: false,
        detail: Some("未找到已激活的虚拟显示器 #1".to_owned()),
    });
    assert_eq!(detach_err.tone, BannerTone::Error);
    assert!(
        detach_err
            .message
            .contains("Failed to remove the virtual display")
    );
    assert!(
        !detach_err
            .message
            .contains("Failed to enable the virtual display")
    );
    assert!(!tracker.has_any_pending());

    tracker.begin_virtual_display_at(t0);
    let detach_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::DetachVirtualDisplay,
        accepted: true,
        detail: None,
    });
    assert_eq!(detach_ok.tone, BannerTone::Success);
    assert_eq!(detach_ok.message, "Removed the selected virtual display");
    assert!(!detach_ok.virtual_display_accepted);

    tracker.begin_virtual_display_at(t0);
    let attach_ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::VirtualDisplay,
        accepted: true,
        detail: None,
    });
    assert_eq!(attach_ok.tone, BannerTone::Success);
    assert_eq!(attach_ok.message, "Virtual display enabled");
    assert!(attach_ok.virtual_display_accepted);
}

/// 回归：重复投递的 ON / MonitorPowerOff / OFF 回执与未经请求的成功回执必须严格幂等，
/// 绝不能再靠“当前状态取反”把已提交的防窥模式翻回 Off。
#[test]
fn privacy_screen_duplicate_and_unsolicited_acks_never_flip_committed_mode() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();
    let privacy_ack = |accepted: bool, detail: Option<&str>| SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted,
        detail: detail.map(str::to_owned),
    };

    // 1. 初始 Off 态收到无 pending 的成功回执：不翻转状态、不弹横幅。
    let unsolicited = tracker.apply_ack(&privacy_ack(true, None));
    assert_eq!(unsolicited.tone, BannerTone::Info);
    assert!(unsolicited.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.privacy_screen_enabled);

    // 2. 正常开启黑幕后重复投递成功回执：状态保持 BlackoutCurtain，空消息静默忽略。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let on = tracker.apply_ack(&privacy_ack(true, None));
    assert_eq!(on.tone, BannerTone::Success);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(tracker.next_privacy_toggle_target(), PrivacyScreenMode::Off);

    let duplicate_on = tracker.apply_ack(&privacy_ack(true, Some("迟到重复回执")));
    assert_eq!(duplicate_on.tone, BannerTone::Info);
    assert!(duplicate_on.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_screen_enabled);

    // 3. 切换 MonitorPowerOff 后重复回执同样不得翻转为 Off。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let power_on = tracker.apply_ack(&privacy_ack(true, None));
    assert_eq!(power_on.tone, BannerTone::Success);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);
    assert!(tracker.privacy_screen_enabled);
    let duplicate_power = tracker.apply_ack(&privacy_ack(true, None));
    assert!(duplicate_power.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);
    assert!(tracker.privacy_screen_enabled);

    // 4. 关闭后重复 OFF 回执保持 Off，不产生假状态。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0);
    let off = tracker.apply_ack(&privacy_ack(true, None));
    assert_eq!(off.tone, BannerTone::Success);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.privacy_screen_enabled);
    assert_eq!(
        tracker.next_privacy_toggle_target(),
        PrivacyScreenMode::BlackoutCurtain
    );
    let duplicate_off = tracker.apply_ack(&privacy_ack(true, None));
    assert!(duplicate_off.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.privacy_screen_enabled);

    // 5. 已提交黑幕后收到无 pending 的成功回执不得翻转。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let _ = tracker.apply_ack(&privacy_ack(true, None));
    let unsolicited_after_on = tracker.apply_ack(&privacy_ack(true, None));
    assert!(unsolicited_after_on.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_screen_enabled);
}

/// 回归：被控端拒绝 Off 时必须保留当前已提交防窥模式与开关，并清理挂起态。
#[test]
fn rejected_privacy_off_preserves_active_committed_mode() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);

    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0);
    let rejected = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: false,
        detail: Some("恢复失败".to_owned()),
    });
    assert_eq!(rejected.tone, BannerTone::Error);
    assert!(
        rejected.message.contains("恢复失败"),
        "{}",
        rejected.message
    );
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_screen_enabled);
    assert!(tracker.pending_privacy_screen.is_none());
}

/// 回归：显式 Off 即使 tracker 当前已是 Off 也必须放行作为恢复路径，
/// 仅抑制与当前已确认模式重复的非 Off 请求。
#[test]
fn explicit_privacy_off_is_always_allowed_even_when_tracker_reads_off() {
    let mut tracker = SystemControlAckTracker::default();
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(
        tracker.should_send_privacy_mode(PrivacyScreenMode::Off),
        "远端状态漂移/超时后，显式 Off 必须始终作为安全恢复请求放行"
    );
    assert!(tracker.should_send_privacy_mode(PrivacyScreenMode::BlackoutCurtain));
    assert!(tracker.should_send_privacy_mode(PrivacyScreenMode::MonitorPowerOff));

    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let _ = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    assert!(
        tracker.should_send_privacy_mode(PrivacyScreenMode::Off),
        "已开启态切 Off 必须放行"
    );
    assert!(
        !tracker.should_send_privacy_mode(PrivacyScreenMode::BlackoutCurtain),
        "与已确认模式重复的非 Off 请求必须抑制"
    );
    assert!(tracker.should_send_privacy_mode(PrivacyScreenMode::MonitorPowerOff));
}

/// 回归：其他无 pending 安全开关的成功回执同样不得按当前态取反，保持严格幂等。
#[test]
fn unsolicited_success_acks_for_other_switches_never_invert_state() {
    let mut tracker = SystemControlAckTracker::default();
    for action in [
        SystemControlKind::LockRemoteInput,
        SystemControlKind::MuteHostAudio,
        SystemControlKind::HardwareCodec,
    ] {
        let outcome = tracker.apply_ack(&SystemControlAck {
            action,
            accepted: true,
            detail: None,
        });
        assert_eq!(outcome.tone, BannerTone::Info);
        assert!(outcome.message.is_empty());
    }
    assert!(!tracker.remote_input_locked);
    assert!(!tracker.host_muted);
    assert!(tracker.hardware_codec_enabled);
}

/// 回归：macOS 物理 `⌃⌥P` 仅解除防窥屏而不执行远端锁屏，说明文案不得虚假承诺「并锁屏」。
#[test]
fn macos_blackout_hint_never_promises_workstation_locking() {
    let hint = format_privacy_mode_hint(
        PrivacyScreenMode::BlackoutCurtain,
        Some(DeviceOs::MacOs),
        true,
        true,
        false,
        None,
    );
    assert!(hint.contains("⌃⌥P"), "必须保留 macOS 物理紧急退出键提示");
    assert!(
        hint.contains("exit privacy mode in an emergency"),
        "应准确描述仅紧急退出防窥状态"
    );
    assert!(
        !hint.contains("Lock screen"),
        "macOS ⌃⌥P 不锁定远端桌面，文案不得虚假承诺锁屏"
    );
}

/// 新协议带序号回执：只接受匹配序号的请求，并按被控端真实生效模式和恢复责任提交 UI。
#[test]
fn tracked_ack_matches_request_sequence_and_commits_actual_effective_mode() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let seq = tracker
        .pending_privacy_request_seq()
        .expect("必须分配请求序号");
    assert!(tracker.pending_privacy_screen.is_some_and(|op| op.tracked));

    // 旧版无序号 ACK 不得提交已按新协议发出的请求。
    let legacy = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: Some("旧端迟到回执".to_owned()),
    });
    assert_eq!(legacy.tone, BannerTone::Info);
    assert!(legacy.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(tracker.pending_privacy_screen.is_some());

    // 序号不匹配的迟到回执不得清除或提交当前请求。
    let wrong = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: seq + 99,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::MonitorPowerOff,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert!(wrong.message.is_empty());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(tracker.pending_privacy_screen.is_some());

    // 请求目标为关物理屏，但被控端降级为黑幕：必须展示实际生效模式而非请求目标。
    let applied = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert_eq!(applied.tone, BannerTone::Success);
    assert!(
        applied.message.contains("Privacy black screen"),
        "成功文案必须写明真实生效模式：{}",
        applied.message
    );
    assert!(!applied.message.contains("Turn off remote physical screen"));
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_screen_enabled);
    assert!(!tracker.privacy_recovery_pending);

    // 被控端回传仍持恢复责任时，UI 必须保留恢复告警而不能显示假成功。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0);
    let off_seq = tracker
        .pending_privacy_request_seq()
        .expect("Off 必须分配序号");
    let pending_recovery = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: off_seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        recovery_pending: true,
        detail: None,
    });
    assert_eq!(pending_recovery.tone, BannerTone::Error);
    assert!(pending_recovery.message.contains("restore responsibility"));
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.privacy_recovery_pending);
}

/// 新协议物理输入锁回执按真实锁定状态与恢复责任提交，绝不用请求目标伪造成功。
#[test]
fn tracked_input_lock_ack_reports_actual_lock_and_recovery_state() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let seq = tracker
        .pending_input_lock_request_seq()
        .expect("必须分配序号");

    let mismatch = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        request_seq: seq + 1,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: true,
        recovery_pending: false,
        detail: None,
    });
    assert!(mismatch.message.is_empty());
    assert!(!tracker.remote_input_locked);
    assert!(tracker.pending_remote_input_lock.is_some());

    let ack = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        request_seq: seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        recovery_pending: true,
        detail: Some("解锁失败已保留责任".to_owned()),
    });
    assert_eq!(ack.tone, BannerTone::Error);
    assert!(!tracker.remote_input_locked, "必须提交回传的真实锁定状态");
    assert!(tracker.input_lock_recovery_pending);
    assert!(tracker.pending_remote_input_lock.is_none());
}

/// 旧版对端无序号回执超时后进入不确定状态，迟到旧 ACK 绝不能误提交后续新请求。
#[test]
fn legacy_peer_timeout_marks_uncertain_and_late_ack_never_commits_new_request() {
    let mut tracker = SystemControlAckTracker::default();
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(tracker.legacy_privacy_uncertain);
    assert!(tracker.privacy_reconcile_required());
    assert!(tracker.pending_privacy_screen.is_none());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);

    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let late = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: Some("迟到旧回执".to_owned()),
    });
    assert_eq!(late.tone, BannerTone::Error);
    assert!(
        late.message.contains("uncertain"),
        "迟到旧 ACK 必须提示需要对账，而不是提交新请求"
    );
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(!tracker.privacy_screen_enabled);

    // 清理后重新建连可恢复可操作状态。
    tracker.reset_for_new_session();
    assert!(!tracker.legacy_privacy_uncertain);
    assert!(!tracker.privacy_reconcile_required());
}

/// R6 回归：带序号请求超时进入待对账后，仍允许显式 Off/false 安全恢复，迟到权威回执可精确清除未知态。
#[test]
fn tracked_timeout_allows_explicit_safe_recovery_and_late_ack_reconciles() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let stale_seq = tracker
        .pending_privacy_request_seq()
        .expect("应分配防窥请求序号");
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(tracker.privacy_outcome_unknown);
    assert!(tracker.privacy_reconcile_required());
    assert!(tracker.pending_privacy_screen.is_none());
    assert!(tracker.should_send_privacy_mode(PrivacyScreenMode::Off));

    // 迟到但匹配超时序号的权威回执可完成对账并清除未知态。
    let late = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: stale_seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::MonitorPowerOff,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert_eq!(late.tone, BannerTone::Info);
    assert!(late.message.contains("reconciled"), "{}", late.message);
    assert!(!tracker.privacy_outcome_unknown);
    assert!(!tracker.privacy_reconcile_required());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);

    // 输入锁超时后显式解锁 false 仍可发送，回执清除未知态。
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let lock_seq = tracker
        .pending_input_lock_request_seq()
        .expect("应分配输入锁序号");
    let expired_lock = tracker.expire_stale_pending(t0 + Duration::from_secs(16));
    assert_eq!(expired_lock.len(), 1);
    assert!(tracker.input_lock_outcome_unknown);
    assert!(tracker.input_lock_reconcile_required());
    let _ = tracker.begin_lock_remote_input_at(false, t0 + Duration::from_secs(17));
    let unlock_seq = tracker
        .pending_input_lock_request_seq()
        .expect("显式解锁必须分配新序号");
    assert_ne!(unlock_seq, lock_seq);
    let unlock = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        request_seq: unlock_seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::MonitorPowerOff,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert_eq!(unlock.tone, BannerTone::Success);
    assert!(!tracker.input_lock_outcome_unknown);
    assert!(!tracker.input_lock_reconcile_required());
    assert!(!tracker.remote_input_locked);
}

/// R6 回归：被控端主动推送 `request_seq: 0` 权威状态，绝不消费在途请求或伪造其完成。
#[test]
fn proactive_authoritative_status_does_not_consume_pending_requests() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let privacy_seq = tracker.pending_privacy_request_seq().expect("防窥请求序号");
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let lock_seq = tracker
        .pending_input_lock_request_seq()
        .expect("输入锁请求序号");

    let proactive = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: 0,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        recovery_pending: true,
        detail: Some("被控端紧急退出防窥".to_owned()),
    });
    assert_eq!(proactive.tone, BannerTone::Info);
    assert!(
        proactive.message.contains("紧急退出"),
        "{}",
        proactive.message
    );
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    assert!(tracker.privacy_recovery_pending);
    assert_eq!(
        tracker.pending_privacy_request_seq(),
        Some(privacy_seq),
        "主动状态推送不得清掉在途防窥请求"
    );
    assert_eq!(tracker.pending_input_lock_request_seq(), Some(lock_seq));

    let proactive_lock = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::LockRemoteInput,
        request_seq: 0,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        recovery_pending: false,
        detail: Some("被控端键鼠锁已恢复".to_owned()),
    });
    assert_eq!(proactive_lock.tone, BannerTone::Info);
    assert!(!tracker.remote_input_locked);
    assert!(!tracker.input_lock_recovery_pending);
    assert_eq!(tracker.pending_input_lock_request_seq(), Some(lock_seq));

    // 原序号回执仍可正常完成并覆盖主动推送的临时状态。
    let confirmed = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: privacy_seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert_eq!(confirmed.tone, BannerTone::Success);
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());
}

/// R6 回归：本地发送失败按原序号立即撤销 pending，保留上次权威状态并产生错误反馈。
#[test]
fn tracked_send_failure_clears_pending_immediately_without_fake_state_change() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: 0,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        recovery_pending: false,
        detail: Some("初始权威态".to_owned()),
    });
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::MonitorPowerOff, t0);
    let seq = tracker.pending_privacy_request_seq().expect("请求序号");
    let failed = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: seq,
        accepted: false,
        effective_privacy_mode: tracker.privacy_mode,
        input_locked: false,
        recovery_pending: false,
        detail: Some("指令发送失败：模拟断开".to_owned()),
    });
    assert_eq!(failed.tone, BannerTone::Error);
    assert!(failed.message.contains("模拟断开"));
    assert!(tracker.pending_privacy_screen.is_none());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
}

/// 后台 ACK 与 UI 虚拟屏刷新交错时必须同锁局部更新，不能以旧快照整份写回覆盖安全状态。
#[test]
fn concurrent_background_ack_and_ui_virtual_refresh_preserve_both_fields() {
    let shared = Arc::new(Mutex::new(SystemControlAckTracker::default()));
    let privacy_seq = {
        let mut tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        tracker.set_tracked_protocol(true);
        let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, Instant::now());
        tracker.pending_privacy_request_seq().expect("请求序号")
    };
    let barrier = Arc::new(Barrier::new(2));
    let ack_shared = Arc::clone(&shared);
    let ack_barrier = Arc::clone(&barrier);
    let background = std::thread::spawn(move || {
        ack_barrier.wait();
        let mut tracker = ack_shared.lock().unwrap_or_else(|p| p.into_inner());
        tracker.apply_tracked_ack(&TrackedSystemControlAck {
            action: SystemControlKind::PrivacyScreen,
            request_seq: privacy_seq,
            accepted: true,
            effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
            input_locked: false,
            recovery_pending: false,
            detail: None,
        });
    });
    let ui_shared = Arc::clone(&shared);
    let ui_barrier = Arc::clone(&barrier);
    let ui = std::thread::spawn(move || {
        ui_barrier.wait();
        let now = Instant::now();
        let mut tracker = ui_shared.lock().unwrap_or_else(|p| p.into_inner());
        tracker.begin_virtual_display_at(now);
        tracker.begin_display_mode_at(now);
    });
    background.join().expect("后台 ACK 线程");
    ui.join().expect("UI 刷新线程");
    let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    assert!(tracker.pending_privacy_screen.is_none());
    assert!(tracker.pending_virtual_display.is_some());
    assert!(tracker.pending_display_mode.is_some());
}

/// 本地发送失败必须按原序号撤销 pending；迟到/错配序号不得误清新请求。
#[test]
fn local_send_failure_withdraws_only_matching_request_sequence() {
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, Instant::now());
    let seq = tracker.pending_privacy_request_seq().expect("请求序号");
    assert!(!tracker.withdraw_pending_privacy_request(Some(seq.saturating_add(1))));
    assert_eq!(tracker.pending_privacy_request_seq(), Some(seq));
    let failed =
        tracker.apply_local_tracked_send_failure(SystemControlKind::PrivacyScreen, seq, "模拟断开");
    assert_eq!(failed.tone, BannerTone::Error);
    assert!(failed.message.contains("模拟断开"));
    assert!(tracker.pending_privacy_screen.is_none());
    assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
}

/// B-06 回归：防窥或键鼠锁定处于 ACK 超时待对账 / 恢复未完成态时，
/// 盾牌必须最高优先级返回警示态（绝不误显绿色「已防护」），且弹层点击始终收敛为 Off/false 安全恢复。
#[test]
fn security_shield_and_quick_popover_honor_reconcile_and_recovery_pending_states() {
    use gpui_kit::assets::IconName;
    use nndesk_ui::session::security_popover::{
        PrivacyPopoverSubtitleInput, SecurityStatusLevel, format_input_lock_popover_subtitle,
        format_privacy_popover_subtitle, next_input_lock_toggle_target,
        resolve_privacy_popover_click_target, resolve_security_status_from_tracker,
    };

    // 1. 已开启防窥黑屏且开启断开自动锁屏时，关闭防窥超时 -> 进入待对账态：
    // 盾牌必须降为 Attention（状态待确认），绝不误显绿色「已防护」。
    let mut tracker = SystemControlAckTracker::default();
    tracker.set_tracked_protocol(true);
    let t0 = Instant::now();
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::BlackoutCurtain, t0);
    let seq = tracker.pending_privacy_request_seq().expect("应分配序号");
    let _ = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        recovery_pending: false,
        detail: None,
    });
    assert_eq!(
        resolve_security_status_from_tracker(&tracker, true, true).level,
        SecurityStatusLevel::Protected
    );

    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0 + Duration::from_secs(1));
    let expired = tracker.expire_stale_pending(t0 + Duration::from_secs(10));
    assert_eq!(expired.len(), 1);
    assert!(tracker.privacy_reconcile_required());

    let reconcile_status = resolve_security_status_from_tracker(&tracker, true, true);
    assert_eq!(reconcile_status.level, SecurityStatusLevel::Attention);
    assert_eq!(reconcile_status.icon, IconName::ShieldAlert);
    assert_eq!(reconcile_status.badge_label, "State unconfirmed");
    assert!(
        reconcile_status.tooltip.contains("unconfirmed"),
        "{}",
        reconcile_status.tooltip
    );
    assert_ne!(reconcile_status.badge_label, "Protected");

    // 待对账态下点击快捷弹层防窥开关（即使传入 checked=true），必须强制收敛为 Off 恢复。
    assert_eq!(
        resolve_privacy_popover_click_target(true, tracker.privacy_reconcile_required(), false),
        PrivacyScreenMode::Off
    );
    assert_eq!(
        resolve_privacy_popover_click_target(false, tracker.privacy_reconcile_required(), false),
        PrivacyScreenMode::Off
    );
    let reconcile_sub = format_privacy_popover_subtitle(PrivacyPopoverSubtitleInput {
        privacy_supported: true,
        privacy_pending: false,
        reconcile_required: tracker.privacy_reconcile_required(),
        recovery_pending: tracker.privacy_recovery_pending,
        privacy_mode: tracker.privacy_mode,
        remote_os: Some(DeviceOs::Windows),
        vd_supported: true,
        disabled_reason: None,
    });
    assert!(reconcile_sub.contains("State unconfirmed"));
    assert!(reconcile_sub.contains("turning off to recover"));

    // 2. 被控端声明防窥 recovery_pending（即使本地仍记录有防护项）-> 最高优先级警示「恢复未完成」。
    let _ = tracker.begin_privacy_mode_at(PrivacyScreenMode::Off, t0 + Duration::from_secs(11));
    let off_seq = tracker.pending_privacy_request_seq().expect("应分配序号");
    let _ = tracker.apply_tracked_ack(&TrackedSystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        request_seq: off_seq,
        accepted: true,
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        recovery_pending: true,
        detail: None,
    });
    assert!(tracker.privacy_recovery_pending);
    let recovery_status = resolve_security_status_from_tracker(&tracker, true, true);
    assert_eq!(recovery_status.level, SecurityStatusLevel::Attention);
    assert_eq!(recovery_status.icon, IconName::ShieldAlert);
    assert_eq!(recovery_status.badge_label, "Recovery not finished");
    assert!(recovery_status.tooltip.contains("recovery did not finish"));
    assert_eq!(
        resolve_privacy_popover_click_target(true, false, tracker.privacy_recovery_pending),
        PrivacyScreenMode::Off
    );
    let recovery_sub = format_privacy_popover_subtitle(PrivacyPopoverSubtitleInput {
        privacy_supported: true,
        privacy_pending: false,
        reconcile_required: tracker.privacy_reconcile_required(),
        recovery_pending: tracker.privacy_recovery_pending,
        privacy_mode: tracker.privacy_mode,
        remote_os: Some(DeviceOs::Windows),
        vd_supported: true,
        disabled_reason: None,
    });
    assert!(recovery_sub.contains("Recovery not finished"));

    // 3. 键鼠锁定处于待对账或恢复未完成时同样最高优先级警示，且点击始终收敛为 false 解锁。
    tracker.reset_for_new_session();
    let _ = tracker.begin_lock_remote_input_at(true, t0);
    let _ = tracker.expire_stale_pending(t0 + Duration::from_secs(8));
    let lock_reconcile = resolve_security_status_from_tracker(&tracker, true, false);
    assert_eq!(lock_reconcile.level, SecurityStatusLevel::Attention);
    assert_eq!(lock_reconcile.badge_label, "State unconfirmed");
    assert!(!next_input_lock_toggle_target(false, true, false));
    assert!(
        format_input_lock_popover_subtitle(true, false, true, false, false, None)
            .contains("State unconfirmed")
    );

    tracker.reset_for_new_session();
    tracker.input_lock_recovery_pending = true;
    let lock_recovery = resolve_security_status_from_tracker(&tracker, true, false);
    assert_eq!(lock_recovery.level, SecurityStatusLevel::Attention);
    assert_eq!(lock_recovery.badge_label, "Recovery not finished");
    assert!(!next_input_lock_toggle_target(false, false, true));
    assert!(
        format_input_lock_popover_subtitle(true, false, false, true, false, None)
            .contains("Recovery not finished")
    );
}
