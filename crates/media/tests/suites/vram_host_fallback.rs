//! VRAM 零拷贝运行期中段 DXGI 失败降级回归测试：
//! 可降级 DXGI/D3D11 失败必须切 CPU GDI 且不发送致命退出原因，仅降级不可用或不可降级错误才通知会话关闭。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::AppError;
use tokio::sync::watch;

use super::try_degrade_vram_capture_failure;

/// 验证确定性 DXGI 不支持错误可透明降级 GDI：更新后端标签且不发送 `fatal_exit`，
/// 确保媒体线程继续 GDI 管线而不会触发宿主 `SessionClosing`。
#[test]
fn vram_unsupported_dxgi_error_degrades_without_fatal_exit() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        7,
        &label,
        &fatal_tx,
        |display_id| {
            assert_eq!(display_id, 7);
            builder_called = true;
            Ok(42u32)
        },
    );

    assert_eq!(degraded, Some(42), "可降级 DXGI 失败必须构造 GDI 采集器");
    assert!(builder_called);
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("GDI")
    );
    assert!(
        fatal_rx.borrow().is_none(),
        "成功降级 GDI 时严禁写入 fatal_exit 触发 SessionClosing"
    );
}

/// 验证 GDI 降级构造失败时写入友好致命原因，原始错误码只进入日志，不泄漏给主控端。
#[test]
fn vram_gdi_fallback_failure_emits_friendly_fatal_reason_without_raw_error() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        3,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> { Err(AppError::Media("模拟 GDI 不可用".to_owned())) },
    );

    assert!(degraded.is_none());
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("DXGI")
    );
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("GDI 降级失败必须通知 fatal_exit");
    assert!(
        reason.contains("重新连接"),
        "致命原因应提供面向用户的下一步: {reason}"
    );
    assert!(
        !reason.contains("0x887A0004") && !reason.contains("模拟 GDI 不可用"),
        "原始错误必须只进入 tracing，不得泄漏到 SessionClosing: {reason}"
    );
}

/// 验证锁屏/访问拒绝等不可降级错误不会误降级 GDI，且直接发送不泄漏原始错误的友好原因。
#[test]
fn vram_non_degradable_error_skips_gdi_fallback_and_notifies_safely() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned()),
        0,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> {
            builder_called = true;
            Ok(1)
        },
    );

    assert!(degraded.is_none());
    assert!(!builder_called, "不可降级错误不得尝试 GDI 降级");
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("不可降级错误仍必须通知 fatal_exit");
    assert!(
        !reason.contains("0x80070005") && !reason.contains("ACCESS_DENIED"),
        "原始错误必须只进入 tracing: {reason}"
    );
}
