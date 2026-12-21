//! 暂停外部接入时本机协助卡的真实 GPUI 分组几何与凭证操作门禁回归测试。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::AppContext as _;
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::EndpointIdentity;
use nndesk_ui::{InMemoryUiBridge, MainConsoleView, UiAppBridge};

/// 验证暂停态用独立分组分隔可复制的离线票据与禁用的 PIN/主操作，并通过真实点击确认权限边界。
#[gpui_kit::test]
fn paused_assist_card_separates_ticket_from_disabled_access_actions(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let mut settings = AppSettings::default();
    settings.access_policy.allow_incoming = false;
    let local = EndpointIdentity::parse("local-paused-layout-issue41").expect("valid endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        Vec::new(),
        settings,
    ));
    let expected_ticket = bridge.local_share_ticket();
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge.clone(), window, cx));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let divider = window.find("assist-paused-access-divider").bounds();
        let ticket = window.find("assist-copy-ticket");
        let pin = window.find("assist-copy-pin");
        let primary = window.find("assist-copy-and-share");
        assert_ne!(ticket.disabled(), Some(true));
        assert_eq!(pin.disabled(), Some(true));
        assert_eq!(primary.disabled(), Some(true));
        assert!(
            ticket.bounds().origin.y + ticket.bounds().size.height <= divider.origin.y,
            "票据必须完整位于暂停分组上方"
        );
        assert!(
            divider.origin.y + divider.size.height <= pin.bounds().origin.y,
            "PIN 必须位于暂停分组下方"
        );
        assert!(
            divider.origin.y + divider.size.height <= primary.bounds().origin.y,
            "主分享操作必须与票据分隔在暂停分组下方"
        );

        window.click("assist-copy-pin", cx);
        window.click("assist-copy-and-share", cx);
        assert_eq!(bridge.last_copied(), None, "禁用操作不得写入剪贴板");
        window.click("assist-copy-ticket", cx);
        assert_eq!(
            bridge.last_copied().as_deref(),
            Some(expected_ticket.as_str()),
            "服务就绪时暂停态仍允许复制仅含寻址信息的最新票据"
        );
    })
    .unwrap();
}
