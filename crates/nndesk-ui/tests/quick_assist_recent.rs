//! 「最近连接」设备簿收藏状态、持久化切换与授权文案边界回归测试。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::Utc;
use gpui_kit::AppContext as _;
use nndesk_application::{
    ShareTicket,
    ports::{storage::AppSettings, transport::PeerAddress},
};
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    InMemoryUiBridge, MainConsoleView, ThemeTokens, UiAppBridge,
    console::quick_assist::{
        RECENT_ACTION_HIT_SIZE_PX, RECENT_CHIP_MIN_HEIGHT_PX, recent_action_icon_color,
        recent_favorite_change_notice, resolve_recent_target_info,
    },
    contrast_ratio,
};

/// 构造带真实设备名的最近连接票据，供收藏状态和内存桥接切换共同使用。
fn sample_ticket() -> (EndpointIdentity, String) {
    let endpoint = EndpointIdentity::parse("recent-peer-issue41").expect("valid endpoint");
    let ticket = ShareTicket {
        address: PeerAddress {
            endpoint_id: endpoint.clone(),
            relay_url: None,
            direct_addrs: vec!["192.168.1.88:51820".to_owned()],
        },
        device_name: Some("设计师-MacStudio".to_owned()),
        os: Some(DeviceOs::MacOs),
    }
    .encode()
    .expect("encode recent ticket");
    (endpoint, ticket)
}

/// 验证收藏图标状态只来自真实设备簿匹配记录，未入簿和未收藏不得显示为已收藏。
#[test]
fn recent_target_resolution_distinguishes_device_book_and_favorite() {
    let (endpoint, ticket) = sample_ticket();
    let mut device = Device::new("工作室-MacStudio", endpoint, DeviceOs::MacOs, Utc::now())
        .expect("valid device");

    let missing = resolve_recent_target_info(&ticket, &[]);
    assert_eq!(missing.matched_device_id, None);
    assert!(!missing.favorite);

    let unfavorite = resolve_recent_target_info(&ticket, &[device.clone()]);
    assert_eq!(unfavorite.matched_device_id, Some(device.id));
    assert!(!unfavorite.favorite);

    device.favorite = true;
    let favorite = resolve_recent_target_info(&ticket, &[device.clone()]);
    assert_eq!(favorite.matched_device_id, Some(device.id));
    assert!(favorite.favorite);

    for favorite in [false, true] {
        let notice = recent_favorite_change_notice(favorite);
        assert!(notice.contains("external connections still need verification"));
        assert!(!notice.contains("trusted"));
        assert!(!notice.contains("passwordless authorization"));
    }
    assert!(recent_favorite_change_notice(true).contains("Added to device list favorites"));
}

/// 验证收藏和移除图标在浅深主题的静止、悬停及选中表面上均满足非文本控件 3:1 对比度。
#[test]
fn recent_action_icons_meet_non_text_contrast_in_both_themes() {
    for dark in [false, true] {
        let theme = ThemeTokens::from_dark(dark, gpui_kit::px(16.0));
        for favorite_active in [false, true] {
            let foreground = recent_action_icon_color(theme, favorite_active);
            for (surface_name, background) in [
                ("surface_subtle", theme.surface_subtle),
                ("hover", theme.hover),
                ("selected", theme.selected),
            ] {
                let ratio = contrast_ratio(foreground, background);
                assert!(
                    ratio >= 3.0,
                    "dark={dark}, favorite={favorite_active}, surface={surface_name}: 对比度仅 {ratio:.2}"
                );
            }
        }
    }
}

/// 验证最近目标可通过既有桥接加入设备簿并取消收藏，解析状态随持久化记录同步变化。
#[test]
fn recent_target_favorite_toggle_updates_real_bridge_state() {
    let (endpoint, ticket) = sample_ticket();
    let local = EndpointIdentity::parse("local-peer-issue41").expect("valid local endpoint");
    let bridge = InMemoryUiBridge::new(local, Vec::new(), Vec::new(), AppSettings::default());

    let created = bridge
        .toggle_recent_target_favorite(&ticket)
        .expect("add recent target")
        .expect("created device");
    assert!(created.favorite);
    assert_eq!(created.endpoint_id, endpoint);
    assert!(resolve_recent_target_info(&ticket, &bridge.devices()).favorite);

    let unfavorited = bridge
        .toggle_recent_target_favorite(&ticket)
        .expect("toggle recent target")
        .expect("existing device");
    assert!(!unfavorited.favorite);
    assert!(!resolve_recent_target_info(&ticket, &bridge.devices()).favorite);
}

/// 在真实 GPUI 窗口验证胶囊高度、24px 热区和中心对齐，并证明收藏/移除不会回填或提交连接。
#[gpui_kit::test]
fn recent_chip_actions_are_aligned_and_do_not_pass_through_to_connect(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (_, ticket) = sample_ticket();
    let local = EndpointIdentity::parse("local-recent-layout-issue41").expect("valid endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge
        .save_recent_assist_targets(vec![ticket.clone()])
        .expect("seed recent target");
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge.clone(), window, cx));
    let chip_id = format!("assist-recent-chip-{ticket}");
    let fill_id = format!("assist-recent-fill-{ticket}");
    let favorite_id = format!("assist-recent-favorite-{ticket}");
    let remove_id = format!("assist-recent-rm-{ticket}");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let chip = window.find(chip_id.clone()).bounds();
        let fill = window.find(fill_id.clone()).bounds();
        let favorite = window.find(favorite_id.clone()).bounds();
        let remove = window.find(remove_id.clone()).bounds();
        assert!(
            (f32::from(chip.size.height) - RECENT_CHIP_MIN_HEIGHT_PX).abs() < 0.01,
            "胶囊高度应为 {:.1}px，实际 {:?}",
            RECENT_CHIP_MIN_HEIGHT_PX,
            chip.size
        );
        for (name, bounds) in [("favorite", favorite), ("remove", remove)] {
            assert!(
                (f32::from(bounds.size.width) - RECENT_ACTION_HIT_SIZE_PX).abs() < 0.01
                    && (f32::from(bounds.size.height) - RECENT_ACTION_HIT_SIZE_PX).abs() < 0.01,
                "{name} 热区必须为 {:.1}×{:.1}px，实际 {:?}",
                RECENT_ACTION_HIT_SIZE_PX,
                RECENT_ACTION_HIT_SIZE_PX,
                bounds.size
            );
            assert!(
                f32::from(bounds.center().y - chip.center().y).abs() < 0.01,
                "{name} 必须与胶囊垂直居中"
            );
        }
        assert!(f32::from(fill.center().y - chip.center().y).abs() < 0.01);
        assert!(fill.origin.x < favorite.origin.x);
        assert!(favorite.origin.x + favorite.size.width <= remove.origin.x);

        window.click(favorite_id, cx);
        assert_eq!(window.find("assist-target-input").value(), Some(""));
        assert!(bridge.launched_sessions().is_empty());
        assert_eq!(bridge.recent_assist_targets(), vec![ticket.clone()]);
        assert_eq!(bridge.devices().len(), 1);
        assert!(bridge.devices()[0].favorite);

        window.click(fill_id, cx);
        assert_eq!(
            window.find("assist-target-input").value(),
            Some(ticket.as_str()),
            "胶囊正文仍必须正常回填"
        );
        window.click(remove_id, cx);
        assert!(bridge.recent_assist_targets().is_empty());
        assert_eq!(
            window.find("assist-target-input").value(),
            Some(ticket.as_str()),
            "移除操作不得触发正文回填或改变已有输入"
        );
        assert!(bridge.launched_sessions().is_empty());
        assert!(window.try_find(chip_id).is_none());
    })
    .unwrap();
}
