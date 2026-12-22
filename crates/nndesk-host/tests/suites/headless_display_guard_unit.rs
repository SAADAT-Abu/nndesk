//! 无头显示器轮询预算与友好超时文案模块级回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::ports::media::DisplayInfo;

use super::{HEADLESS_DISPLAY_POLL_ATTEMPTS, poll_headless_displays_until};

/// 验证独立无头宿主轮询预算与桌面端对齐为 30 次，且超时错误不含裸毫秒数并保留可操作提示。
#[tokio::test]
async fn headless_poll_budget_and_timeout_error_are_friendly() {
    assert_eq!(HEADLESS_DISPLAY_POLL_ATTEMPTS, 30);
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_calls = Arc::clone(&calls);
    let err = poll_headless_displays_until(3, Duration::ZERO, move || {
        probe_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    })
    .await
    .expect_err("持续枚举不到屏幕必须返回错误");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let message = err.to_string();
    assert!(
        message.contains("The virtual display was started")
            && message.contains("check the virtual display driver status and retry"),
        "等待超时文案应清晰可操作: {message}"
    );
    assert!(
        !message.contains("ms") && !message.contains("29300"),
        "不得向用户暴露裸毫秒等待时长: {message}"
    );
    let closing = nndesk_application::format_host_media_start_failure(&err);
    assert!(
        closing.contains("The virtual display was started")
            && closing.contains("check the virtual display driver status and retry"),
        "SessionClosing 必须保留可读的虚拟显示器失败原因: {closing}"
    );
}

/// 验证轮询在首次枚举到非空列表时立即成功返回，不再继续消耗剩余尝试次数。
#[tokio::test]
async fn headless_poll_stops_immediately_when_display_becomes_visible() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_calls = Arc::clone(&calls);
    let displays = poll_headless_displays_until(5, Duration::ZERO, move || {
        let call = probe_calls.fetch_add(1, Ordering::SeqCst);
        if call < 2 {
            Ok(Vec::new())
        } else {
            Ok(vec![DisplayInfo {
                id: 7,
                name: r"\\.\DISPLAY7".to_owned(),
                is_primary: true,
                ..DisplayInfo::default()
            }])
        }
    })
    .await
    .expect("枚举成功后必须返回");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(displays.len(), 1);
    assert_eq!(displays[0].id, 7);
}
