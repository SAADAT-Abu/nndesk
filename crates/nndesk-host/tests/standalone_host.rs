//! @author kongweiguang

use nndesk_application::host::standalone_app::app_icons;
use nndesk_protocol::{ControlMessage, MAX_APP_ICON_BYTES, MAX_APP_ICONS};

/// 提取失败和异常大图片均不突破每个请求的工作量上限。
#[test]
fn icons_limit_work_not_only_successes() {
    let mut calls = 0;
    let reply = app_icons((0..100).map(|index| index.to_string()).collect(), |path| {
        calls += 1;
        match path {
            "0" => None,
            "1" => Some(vec![0; MAX_APP_ICON_BYTES + 1]),
            _ => Some(vec![1, 2]),
        }
    });
    assert_eq!(calls, MAX_APP_ICONS);
    let ControlMessage::AppIconsResponse { icons } = reply else {
        panic!()
    };
    assert_eq!(icons.len(), MAX_APP_ICONS - 2);
    assert_eq!(icons[0].path, "2");
}
