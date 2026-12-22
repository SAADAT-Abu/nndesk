//! LAN 连接凭据请求构造、隐藏票据完整性、真实窗口交互与启动故障恢复回归测试。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::Utc;
use gpui_kit::AppContext as _;
use nndesk_application::ports::{storage::AppSettings, transport::DiscoveredLanPeer};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_ui::{
    InMemoryUiBridge, MainConsoleView, UiAppBridge,
    console::quick_assist::{
        LAN_CONNECT_CREDENTIAL_HELP, build_lan_connect_session_request,
        build_lan_peer_target_ticket, preferred_lan_address_label,
    },
};

#[path = "support/lan_fault_bridge.rs"]
mod lan_fault_bridge;
use lan_fault_bridge::{INJECTED_OPEN_SESSION_ERROR, OpenSessionFaultBridge};

/// 构造含公网和私网地址的 mDNS 发现快照，验证展示地址与隐藏票据使用同一真实目标。
fn sample_peer() -> DiscoveredLanPeer {
    DiscoveredLanPeer {
        endpoint_id: EndpointIdentity::parse("lan-peer-issue41").expect("valid endpoint"),
        device_name: "研发工作站".to_owned(),
        os: DeviceOs::Windows,
        addresses: vec![
            "61.183.115.202:51820".to_owned(),
            "192.168.1.42:51820".to_owned(),
        ],
        discovered_at: Utc::now(),
    }
}

/// 验证空凭据、6 位验证码、普通无人值守密码及首尾空白都映射为正确的启动请求。
#[test]
fn lan_connect_request_trims_credentials_and_preserves_target_and_profile() {
    let ticket = "nnd1:issue41-target";
    let profile = StreamProfile::high_refresh_game();
    let cases = [
        ("", None),
        ("   ", None),
        ("123456", Some("123456")),
        ("  847291  ", Some("847291")),
        ("correct horse", Some("correct horse")),
        ("  无人值守密码  ", Some("无人值守密码")),
    ];

    for (raw, expected) in cases {
        let request = build_lan_connect_session_request(ticket, raw, profile.clone());
        assert_eq!(request.device_id, None);
        assert_eq!(request.target_input, ticket);
        assert_eq!(request.credential.as_deref(), expected, "raw={raw:?}");
        assert_eq!(request.access_mode, AccessMode::FullControl);
        assert_eq!(request.profile, profile);
        assert_eq!(request.preferred_display_id, None);
    }
}

/// 验证 mDNS 行生成的隐藏票据完整保留节点、直连地址、设备名和 OS，展示地址仍优先私网 IP。
#[test]
fn lan_peer_ticket_preserves_discovery_address_and_identity() {
    let peer = sample_peer();
    let encoded = build_lan_peer_target_ticket(&peer);
    assert!(encoded.starts_with("nnd1:"));
    let ticket = nndesk_application::ShareTicket::decode(&encoded).expect("decode LAN ticket");
    assert_eq!(ticket.address.endpoint_id, peer.endpoint_id);
    assert_eq!(ticket.address.direct_addrs, peer.addresses);
    assert_eq!(ticket.address.relay_url, None);
    assert_eq!(ticket.device_name.as_deref(), Some("研发工作站"));
    assert_eq!(ticket.os, Some(DeviceOs::Windows));
    assert_eq!(
        preferred_lan_address_label(&peer.addresses),
        "192.168.1.42",
        "弹层展示地址不得被公网反射地址替换"
    );
}

/// 验证 Enter 订阅确实携带 IME 组字守卫，且凭据分流文案与真实鉴权策略一致。
#[test]
fn lan_enter_subscription_has_ime_guard_and_accurate_credential_help() {
    let connect_source = include_str!("../src/console/quick_assist_lan_connect.rs");
    assert!(connect_source.contains("InputEvent::PressEnter"));
    assert!(connect_source.contains("!crate::is_ime_composing(input, window, cx)"));
    assert!(LAN_CONNECT_CREDENTIAL_HELP.contains("6 digits are verified as a temporary PIN"));
    assert!(
        LAN_CONNECT_CREDENTIAL_HELP.contains("other text is verified as the unattended password")
    );
}

/// 在真实 GPUI 测试窗口中验证行点击不直连、Tab 围栏、Enter 提交、焦点归还及成功/Escape 清密。
#[gpui_kit::test]
fn lan_modal_window_flow_submits_and_clears_credentials(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let peer = sample_peer();
    let endpoint = peer.endpoint_id.as_str().to_owned();
    let local = EndpointIdentity::parse("local-lan-issue41").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        vec![peer],
        AppSettings::default(),
    ));
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge.clone(), window, cx));
    let connect_id = format!("lan-connect-{endpoint}");

    let initial_focus = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let initial_focus = window.focused(cx);
            window.click(connect_id.clone(), cx);
            assert!(window.try_find("lan_connect_credential_input").is_some());
            // 只检查模态内实际控件，避免把祖先布局节点误当成可查询焦点叶子。
            let modal_has_focus = |window: &gpui_kit::Window| {
                [
                    "lan_connect_credential_input",
                    "modal-lan-connect-close",
                    "modal-lan-connect-cancel",
                    "modal-lan-connect-submit",
                ]
                .into_iter()
                .any(|id| window.find(id).focused() == Some(true))
            };
            assert!(modal_has_focus(window));
            let cancel = window.find("modal-lan-connect-cancel").bounds();
            let submit = window.find("modal-lan-connect-submit").bounds();
            assert!(
                cancel.origin.x < submit.origin.x,
                "次要取消按钮必须位于主提交按钮左侧"
            );
            assert!(
                f32::from(cancel.center().y - submit.center().y).abs() < 0.01,
                "底部按钮必须共用一条垂直中心线"
            );
            for _ in 0..8 {
                window.press("tab", cx);
                assert!(modal_has_focus(window), "Tab 不得逃出 LAN 模态焦点围栏");
            }
            for _ in 0..8 {
                window.press("shift-tab", cx);
                assert!(
                    modal_has_focus(window),
                    "Shift+Tab 不得逃出 LAN 模态焦点围栏"
                );
            }
            initial_focus
        })
        .unwrap();
    assert!(
        bridge.launched_sessions().is_empty(),
        "行内连接只能打开模态，不得静默提交"
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.input(" 847291 ", cx);
        window.press("enter", cx);
    })
    .unwrap();
    let launched = bridge.launched_sessions();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].credential.as_deref(), Some("847291"));
    assert!(bridge.devices().is_empty(), "凭据不得写入设备簿");

    // 成功关闭后直接再次提交，第二份请求必须为空凭据，证明旧输入已清除。
    cx.update_window(handle.into(), |_, window, cx| {
        window.click(connect_id.clone(), cx);
        window.click("modal-lan-connect-submit", cx);
    })
    .unwrap();
    let launched = bridge.launched_sessions();
    assert_eq!(launched.len(), 2);
    assert_eq!(launched[1].credential, None);

    // Escape 取消后再次打开并提交，第三份请求同样不得残留上次输入。
    cx.update_window(handle.into(), |_, window, cx| {
        window.click(connect_id.clone(), cx);
        window.input("secret-password", cx);
        window.press("escape", cx);
        assert!(window.try_find("lan_connect_credential_input").is_none());
        assert_eq!(
            window.focused(cx).as_ref(),
            initial_focus.as_ref(),
            "Escape 关闭后必须归还触发前的焦点"
        );
        window.click(connect_id.clone(), cx);
        window.click("modal-lan-connect-submit", cx);
    })
    .unwrap();
    let launched = bridge.launched_sessions();
    assert_eq!(launched.len(), 3);
    assert_eq!(launched[2].credential, None);
    assert!(
        bridge
            .recent_assist_targets()
            .iter()
            .all(|target| !target.contains("847291") && !target.contains("secret-password")),
        "最近连接只能保存目标票据，不得保存凭据"
    );
}

/// 在真实 GPUI 窗口注入 `open_session == Err`，验证失败保留弹层、凭据和错误，编辑清错后可再次重试。
#[gpui_kit::test]
fn lan_modal_open_session_failure_preserves_input_and_clears_error_on_edit(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let peer = sample_peer();
    let endpoint = peer.endpoint_id.as_str().to_owned();
    let local = EndpointIdentity::parse("local-lan-fault-issue41").expect("valid local endpoint");
    let inner = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        vec![peer],
        AppSettings::default(),
    ));
    let bridge = Arc::new(OpenSessionFaultBridge::new(inner.clone()));
    let attempts = Arc::clone(&bridge.attempts);
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge, window, cx));
    let connect_id = format!("lan-connect-{endpoint}");

    // 分帧打开弹层并键盘提交，避免测试在同帧沿用打开前的命中与焦点状态。
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(connect_id, cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("secret-password", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    {
        let attempts = attempts.lock().expect("attempts mutex poisoned");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].credential.as_deref(), Some("secret-password"));
    }

    cx.update_window(handle.into(), |_, window, _cx| {
        assert!(
            window.try_find("lan_connect_credential_input").is_some(),
            "启动失败不得关闭 LAN 凭据模态"
        );
        let error = window.find("lan_connect_error");
        assert!(error.visible(), "失败原因必须在模态内可见");
        assert_eq!(error.role(), Some(gpui_kit::Role::Alert));
        assert_eq!(error.label(), Some(INJECTED_OPEN_SESSION_ERROR));
    })
    .unwrap();

    // 输入事件单独成帧，确保 Change 在下次提交前已经派发，符合真实事件循环顺序。
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("lan_connect_credential_input", cx);
        window.input("!", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(
            window.try_find("lan_connect_error").is_none(),
            "编辑凭据必须立即清除旧错误"
        );
        window.click("modal-lan-connect-submit", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, _cx| {
        assert!(
            window.try_find("lan_connect_credential_input").is_some(),
            "重试失败仍不得丢失弹层"
        );
        assert_eq!(
            window.find("lan_connect_error").label(),
            Some(INJECTED_OPEN_SESSION_ERROR)
        );
    })
    .unwrap();

    let attempts = attempts.lock().expect("attempts mutex poisoned");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].credential.as_deref(), Some("secret-password"));
    assert!(
        attempts[1].credential.as_deref().is_some_and(|credential| {
            credential.contains("secret-password") && credential.contains('!')
        }),
        "第二次请求必须同时保留原凭据和编辑内容，实际 {:?}",
        attempts[1].credential
    );
    assert!(inner.launched_sessions().is_empty());
    assert!(
        inner.recent_assist_targets().is_empty(),
        "失败不得把目标或凭据写入最近连接"
    );
}
