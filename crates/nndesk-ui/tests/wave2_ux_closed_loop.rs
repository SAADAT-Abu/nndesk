//! Wave 2 UI/UX 交互闭环专项回归测试：
//! 1. 端口映射规则新增与开关切换的诚实反馈（仅在 `enabled && active_local_addr.is_some()` 时报告成功监听，离线未建链时报告 `Info` 提示）；
//! 2. 软编解码模式（关闭「使用硬件编解码」）下拦截 `HEVC`、`AV1`、`真彩 4:4:4` 与 `HDR` 的乐观假切换并给出明确中文指引；
//! 3. `Esc` 键在控制中心三级飞出 → 二级子菜单 → 一级主菜单的逐层剥离语义，以及终端重命名/新建下拉展开时拦截 `Esc` 不误发远端 `\x1b`。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::{
    ChromaSubsampling, Device, DeviceOs, EndpointIdentity, SessionPhase, VideoCodecKind,
};
use nndesk_ui::{
    InMemoryUiBridge, PortForwardRuleView, UiAppBridge,
    console::{
        NoticeKind,
        port_forward_drawer::{
            resolve_port_forward_add_feedback, resolve_port_forward_toggle_feedback,
        },
    },
    encode_terminal_keystroke,
    gpui_kit::{Keystroke, Modifiers},
    session::{
        ControlCenterTab, SOFTWARE_CODEC_LIMIT_NOTE, control_center::ControlCenterState,
        guard_software_codec_profile_change, resolve_escape_disconnect_reason,
    },
    should_consume_terminal_escape,
};

/// 构造包含单台远端设备的内存桥接夹具，供端口映射反馈测试生成合法的 `PortForwardRuleView`。
fn make_sample_port_forward_rule_view() -> PortForwardRuleView {
    let now = Utc::now();
    let local = EndpointIdentity::parse("nnd1local00010").expect("valid local endpoint");
    let peer = EndpointIdentity::parse("nnd1peera00010").expect("valid peer endpoint");
    let dev = Device::new("办公开发机", peer, DeviceOs::Windows, now).expect("valid device");
    let dev_id = dev.id;
    let bridge = InMemoryUiBridge::new(local, vec![dev], Vec::new(), AppSettings::default());
    bridge
        .add_port_forward_rule(dev_id, 15432, "127.0.0.1".to_owned(), 5432)
        .expect("create port forward rule")
}

/// 验证端口映射新增与启停反馈严格依据 `rule.enabled` 与 `active_local_addr` 真实监听状态返回诚实等级与文案。
#[test]
fn port_forward_feedback_is_honest_for_disconnected_vs_listening_rules() {
    let mut view = make_sample_port_forward_rule_view();
    view.rule.enabled = true;
    view.active_local_addr = Some("127.0.0.1:15432".to_owned());

    let (add_ok_kind, add_ok_msg) = resolve_port_forward_add_feedback(&view);
    assert_eq!(add_ok_kind, NoticeKind::Success);
    assert!(
        add_ok_msg.contains("Port forwarding started: 127.0.0.1:15432 → 127.0.0.1:5432"),
        "真实监听建立后应报告具体绑定地址，实际：{add_ok_msg}"
    );

    // 未建链离线创建：规则持久化为停止态且无活跃监听地址，严禁伪造绿色“已启动”提示
    let mut offline_saved = view.clone();
    offline_saved.rule.enabled = false;
    offline_saved.active_local_addr = None;
    let (offline_kind, offline_msg) = resolve_port_forward_add_feedback(&offline_saved);
    assert_eq!(offline_kind, NoticeKind::Info);
    assert!(
        offline_msg.contains("Port forwarding rule saved") && !offline_msg.contains("started"),
        "离线未建链时应诚实告知仅保存规则，实际：{offline_msg}"
    );

    // 即使 rule.enabled 为 true 但尚未拿到实际本地监听地址，也必须按未启动处理
    let mut enabled_without_socket = view.clone();
    enabled_without_socket.rule.enabled = true;
    enabled_without_socket.active_local_addr = None;
    let (no_addr_kind, _) = resolve_port_forward_add_feedback(&enabled_without_socket);
    assert_eq!(no_addr_kind, NoticeKind::Info);

    // 开关切换反馈校验：关闭 -> Info；离线开启失败 -> Info；在线开启成功 -> Success
    let (off_kind, off_msg) = resolve_port_forward_toggle_feedback(&offline_saved, false);
    assert_eq!(off_kind, NoticeKind::Info);
    assert_eq!(off_msg, "Port forwarding tunnel stopped");

    let (unavail_kind, unavail_msg) =
        resolve_port_forward_toggle_feedback(&enabled_without_socket, true);
    assert_eq!(unavail_kind, NoticeKind::Info);
    assert!(unavail_msg.contains("The device is not connected"));

    let (on_kind, on_msg) = resolve_port_forward_toggle_feedback(&view, true);
    assert_eq!(on_kind, NoticeKind::Success);
    assert!(on_msg.contains("Port forwarding started: 127.0.0.1:15432"));
}

/// 验证关闭「使用硬件编解码」处于软编解码模式时，请求 `HEVC`、`AV1`、`真彩 4:4:4` 或 `HDR` 会被明确拦截并返回引导文案，
/// 而请求 `H.264`、`常规色彩 4:2:0`、关闭 `HDR` 以及开启硬件编解码模式下的全部档位均正常放行。
#[test]
fn software_codec_guard_blocks_hevc_444_hdr_with_clear_guidance_and_allows_h264() {
    assert_eq!(
        guard_software_codec_profile_change(false, Some(VideoCodecKind::Hevc), None, None),
        Some(SOFTWARE_CODEC_LIMIT_NOTE)
    );
    assert_eq!(
        guard_software_codec_profile_change(false, Some(VideoCodecKind::Av1), None, None),
        Some(SOFTWARE_CODEC_LIMIT_NOTE)
    );
    assert_eq!(
        guard_software_codec_profile_change(false, None, Some(ChromaSubsampling::Yuv444), None),
        Some(SOFTWARE_CODEC_LIMIT_NOTE)
    );
    assert_eq!(
        guard_software_codec_profile_change(false, None, None, Some(true)),
        Some(SOFTWARE_CODEC_LIMIT_NOTE)
    );
    assert!(SOFTWARE_CODEC_LIMIT_NOTE.contains("Hardware encoding acceleration"));

    // 软编解码允许切回 H.264、YUV420 与关闭 HDR
    assert_eq!(
        guard_software_codec_profile_change(false, Some(VideoCodecKind::H264), None, None),
        None
    );
    assert_eq!(
        guard_software_codec_profile_change(false, None, Some(ChromaSubsampling::Yuv420), None),
        None
    );
    assert_eq!(
        guard_software_codec_profile_change(false, None, None, Some(false)),
        None
    );
    assert_eq!(
        guard_software_codec_profile_change(false, None, None, None),
        None
    );

    // 硬件编解码开启时全部高级色彩与编码档位均允许自由切换
    assert_eq!(
        guard_software_codec_profile_change(
            true,
            Some(VideoCodecKind::Hevc),
            Some(ChromaSubsampling::Yuv444),
            Some(true),
        ),
        None
    );
}

/// 验证控制中心 `Esc` 逐层剥离（展开指定分辨率 → 展开更多缩放 → 控制中心面板 → 空操作）及终端浮层 `Esc` 拦截语义。
#[test]
fn escape_peels_control_center_layers_one_by_one_and_terminal_popups_block_pty_esc() {
    let mut state = ControlCenterState::default();
    assert!(!state.dismiss_top_layer());

    state.open_menu();
    state.select_tab(ControlCenterTab::Display);
    state.show_more_resolutions = true;
    state.show_more_scales = true;
    assert!(state.open);

    // 第 1 次 Esc：先收起展开的指定分辨率网格
    assert!(state.dismiss_top_layer());
    assert!(state.open);
    assert!(!state.show_more_resolutions);
    assert!(state.show_more_scales);

    // 第 2 次 Esc：收起展开的高分屏缩放区
    assert!(state.dismiss_top_layer());
    assert!(state.open);
    assert!(!state.show_more_scales);

    // 第 3 次 Esc：关闭整个现代分段控制中心面板
    assert!(state.dismiss_top_layer());
    assert!(!state.open);

    // 第 4 次 Esc：控制中心已关闭，不再消费 Esc
    assert!(!state.dismiss_top_layer());

    // 终端视图：重命名或新建 Shell 下拉展开时消费本地 Esc，空闲时才把 Esc 编码为 `\x1b` 发送给远端 PTY
    assert!(should_consume_terminal_escape(true, false));
    assert!(should_consume_terminal_escape(false, true));
    assert!(should_consume_terminal_escape(true, true));
    assert!(!should_consume_terminal_escape(false, false));

    let esc_stroke = Keystroke {
        modifiers: Modifiers::default(),
        key: "escape".to_owned(),
        key_char: None,
    };
    assert_eq!(encode_terminal_keystroke(&esc_stroke), Some(vec![0x1b]));
}

/// 验证会话窗口在建链握手、`SessionPhase::Failed` 及携带错误原因的 `SessionPhase::Closed` 覆盖层下按 `Esc` 立即断开关闭，
/// 而在 `Streaming`、`Reconnecting`、无错 `Closed` 与 `Idle` 阶段绝不误断会话。
#[test]
fn escape_disconnect_covers_connecting_failed_and_error_closed_without_touching_streaming() {
    for phase in [
        SessionPhase::ResolvingPeer,
        SessionPhase::ConnectingTransport,
        SessionPhase::Authenticating,
        SessionPhase::NegotiatingStream,
    ] {
        assert_eq!(
            resolve_escape_disconnect_reason(phase, false),
            Some("User pressed Esc to cancel the connection")
        );
    }

    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Failed, false),
        Some("User pressed Esc to close the failed session")
    );
    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Failed, true),
        Some("User pressed Esc to close the failed session")
    );
    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Closed, true),
        Some("User pressed Esc to close the failed session")
    );

    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Closed, false),
        None
    );
    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Streaming, false),
        None
    );
    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Reconnecting { attempt: 2 }, true),
        None
    );
    assert_eq!(
        resolve_escape_disconnect_reason(SessionPhase::Idle, false),
        None
    );
}
