//! 防窥真熄屏接管释放失败保留状态与重试成功回归测试。
//!
//! 设计原因：物理接管释放失败时若提前清旗标，后续 `Off` 会误判为未接管而跳过释放，
//! 造成虚拟屏/物理黑屏永久残留；此处锁定“仅成功才清旗标、失败上抛且可重试”不变量。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicBool, Ordering};

use nndesk_infrastructure::{InfraError, release_takeover_with};

/// 释放失败必须保留活动标志并传播错误，第二次 `Off` 重试成功后才清除标志。
#[test]
fn failed_takeover_release_retains_active_flag_and_retry_off_succeeds() {
    let active = AtomicBool::new(true);

    let err = release_takeover_with(&active, || {
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "模拟 CCD 恢复失败".to_owned(),
        })
    })
    .expect_err("释放失败必须向上层传播错误");
    assert!(err.to_string().contains("模拟 CCD 恢复失败"));
    assert!(
        active.load(Ordering::SeqCst),
        "释放失败后必须保留 PRIVACY_TAKEOVER_ACTIVE == true 供下一次 Off 重试"
    );

    release_takeover_with(&active, || Ok(())).expect("重试 Off 必须能够真正重跑释放并成功");
    assert!(
        !active.load(Ordering::SeqCst),
        "释放成功后才允许清除活动标志"
    );

    // 已释放后再次调用保持幂等，不再执行底层释放动作。
    let mut called = false;
    release_takeover_with(&active, || {
        called = true;
        Ok(())
    })
    .expect("已释放状态应幂等成功");
    assert!(!called, "未激活时不得重复调用底层释放");
}

/// 未激活状态直接返回成功，绝不调用底层释放。
#[test]
fn inactive_takeover_release_is_idempotent_noop() {
    let active = AtomicBool::new(false);
    let mut called = false;
    release_takeover_with(&active, || {
        called = true;
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "不应被调用".to_owned(),
        })
    })
    .expect("未激活时直接成功");
    assert!(!called);
    assert!(!active.load(Ordering::SeqCst));
}
