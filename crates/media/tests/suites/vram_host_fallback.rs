//! Regression tests for mid-run DXGI failure degradation in VRAM zero-copy:
//! degradable DXGI/D3D11 failures must switch to CPU GDI without sending a fatal exit reason, and
//! only an unavailable degradation or a non-degradable error notifies the session to close.
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::AppError;
use tokio::sync::watch;

use super::try_degrade_vram_capture_failure;

/// Verifies deterministic DXGI unsupported errors degrade transparently to GDI: the backend label
/// is updated and no `fatal_exit` is sent,
/// making sure the media thread continues on the GDI pipeline without triggering the host
/// `SessionClosing`.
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

/// Verifies that when the GDI degradation construction fails a friendly fatal reason is written,
/// with the raw error code going only to logs and not leaked to the controller.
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

/// Verifies non-degradable errors such as lock screen/access denied do not wrongly degrade to GDI,
/// and directly send a friendly reason that does not leak the raw error.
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
