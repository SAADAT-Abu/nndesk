//! 无人值守密码事务回归：偏好写入超时取消不得延后落盘，首次设置持久化失败必须完整回滚并透传错误。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AssistAuthMode as AppAssistAuthMode, ShutdownDeadline, ports::storage::SecretVault,
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
    ui_bridge::DesktopUiBridge,
};
use nndesk_infrastructure::{DataDirLayout, UNATTENDED_PASSWORD_HASH_KEY};
use nndesk_ui::AssistAuthMode;
use tempfile::tempdir;

/// P1 补充回归：偏好事务已经落盘但尚未固化时被取消（例如截止时间与写盘完成竞态），
/// 必须精确恢复事务前不存在的文件、内存偏好与显式标记，不能留下首次设置的 Both 半态。
#[test]
fn committed_password_preference_fence_cancel_restores_absent_file_and_flags() {
    let temp = tempdir().expect("temp dir");
    let mgr = DesktopPrefsManager::load_with_isolation(temp.path(), true);
    let prefs_path = temp.path().join("ui_preferences.json");
    assert!(!prefs_path.exists());
    assert!(!mgr.has_explicit_assist_auth_mode());

    let fence = mgr.begin_preferences_fence();
    mgr.update_ui_preferences_with_fence(&fence, |prefs| {
        prefs.assist_auth_mode = AssistAuthMode::Both;
    })
    .expect("commit fenced Both preference");
    assert!(prefs_path.exists());
    assert!(mgr.has_explicit_assist_auth_mode());
    assert_eq!(mgr.ui_preferences().assist_auth_mode, AssistAuthMode::Both);

    mgr.cancel_preferences_fence(&fence)
        .expect("cancel committed fence");
    assert!(
        !prefs_path.exists(),
        "事务前不存在的偏好文件不得在取消后残留"
    );
    assert!(!mgr.has_explicit_ui_preferences());
    assert!(!mgr.has_explicit_assist_auth_mode());
    assert_eq!(
        mgr.ui_preferences().assist_auth_mode,
        AssistAuthMode::PinOnly,
        "取消后必须恢复事务前的内存鉴权模式"
    );
}

/// P1 unwind 回归：fence mutator panic 后，RAII 守卫必须把 `Writing` 清理为失败终态，
/// 随后的取消调用要立即返回，不能永久等待 `Condvar`，也不能留下可提交的半态。
#[test]
fn preference_fence_panic_unwind_releases_cancellation_without_hanging() {
    let temp = tempdir().expect("temp dir");
    let mgr = Arc::new(DesktopPrefsManager::load_with_isolation(temp.path(), true));
    let fence = mgr.begin_preferences_fence();

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = mgr.update_ui_preferences_with_fence(&fence, |_| {
            panic!("intentional fence mutator panic");
        });
    }));
    assert!(panic_result.is_err(), "测试必须真实触发 mutator panic");

    // 在独立线程执行取消并设置硬超时：若 Writing 未被 unwind 守卫释放，这里会确定性失败而非整套测试卡死。
    let cancel_mgr = Arc::clone(&mgr);
    let cancel_fence = Arc::clone(&fence);
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
    let cancel_thread = std::thread::spawn(move || {
        let result = cancel_mgr.cancel_preferences_fence(&cancel_fence);
        cancel_tx.send(result).expect("send cancellation result");
    });
    let cancel_result = cancel_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("panic后的偏好事务取消发生死锁");
    cancel_thread.join().expect("join cancellation thread");
    cancel_result.expect("panic清理后的取消应无需回滚且成功返回");
    assert!(
        !temp.path().join("ui_preferences.json").exists(),
        "panic 的 mutator 不得落盘任何偏好"
    );
}

/// P1 回归：清除密码回退 `PinOnly` 时，若另一个偏好写入长期持有 `prefs_mutation` 锁导致本次
/// 落盘超时，取消后的阻塞任务即使稍后获得锁也绝不能把陈旧的 `PinOnly` 写回磁盘；
/// 同时本地旧凭据与编排器状态必须已完整恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unattended_clear_timeout_cannot_land_delayed_pin_only_write() {
    let temp = tempdir().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");

    // 预置旧密码、旧挑战密钥以及 Both 鉴权状态，清除失败后这些状态必须原样保留。
    rt.password_store
        .set_password("old-password-123")
        .await
        .expect("seed old password");
    rt.vault
        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, b"old-password-123")
        .await
        .expect("seed old challenge secret");
    rt.host_orchestrator
        .set_unattended_secret(Some(b"old-password-123".to_vec()));
    rt.host_orchestrator
        .set_assist_auth_mode(AppAssistAuthMode::Both);
    rt.prefs
        .update_ui_preferences_with(|prefs| {
            prefs.assist_auth_mode = AssistAuthMode::Both;
        })
        .expect("persist initial Both mode");
    let old_hash = rt
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .expect("load old hash")
        .expect("old hash exists");

    // 另一个线程在偏好变更闭包内阻塞，故意长期持有 prefs_mutation 锁，
    // 使密码事务的 spawn_blocking 落盘任务只能排队并触发截止时间取消。
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let hold_prefs = Arc::clone(&rt.prefs);
    let hold_thread = std::thread::spawn(move || {
        hold_prefs
            .update_ui_preferences_with(|_| {
                entered_tx.send(()).expect("notify lock entered");
                release_rx
                    .recv_timeout(Duration::from_secs(15))
                    .expect("release preference lock");
            })
            .expect("hold preference mutation lock");
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("preference lock holder entered");

    let bridge = DesktopUiBridge::new(Arc::clone(&rt));
    let op_bridge = Arc::clone(&bridge);
    let err = tokio::task::spawn_blocking(move || {
        op_bridge.execute_unattended_password_op_with_budget(41, "", true, Duration::from_secs(2))
    })
    .await
    .expect("join clear operation")
    .expect_err("偏好落盘超时必须让清除操作失败");
    assert!(err.contains("timed out"), "预期超时错误，实际：{err}");

    // 超时返回前，本地凭据回滚已经完成，不能等到延后任务释放后才恢复。
    let restored_hash = rt
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .expect("load restored hash")
        .expect("restored hash exists");
    assert_eq!(restored_hash, old_hash, "密码哈希必须回滚为旧值");
    let restored_secret = rt
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .expect("load restored challenge")
        .expect("restored challenge exists");
    assert_eq!(
        restored_secret.as_slice(),
        b"old-password-123",
        "挑战密钥必须回滚为旧值"
    );
    assert!(
        rt.host_orchestrator.has_unattended_secret(),
        "失败清除不得清空编排器中的旧密码"
    );
    assert_eq!(
        rt.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::Both,
        "失败清除不得提前切换编排器鉴权模式"
    );

    // 释放偏好锁，给已取消的阻塞任务充足机会重新获得锁；它必须在提交前被栅栏拒绝。
    release_tx.send(()).expect("release preference lock");
    hold_thread.join().expect("join preference lock holder");
    tokio::time::sleep(Duration::from_millis(400)).await;

    assert_eq!(
        rt.prefs.ui_preferences().assist_auth_mode,
        AssistAuthMode::Both,
        "超时取消后的延迟任务不得把内存偏好改成 PinOnly"
    );
    let disk: serde_json::Value = serde_json::from_slice(
        &std::fs::read(temp.path().join("ui_preferences.json")).expect("read persisted prefs"),
    )
    .expect("parse persisted prefs");
    assert_eq!(
        disk.get("assist_auth_mode")
            .and_then(|value| value.as_str()),
        Some("both"),
        "超时取消后的延迟任务不得把陈旧 PinOnly 落盘"
    );

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// P1 回归：首次设置无人值守密码时，若持久化 `Both` 鉴权模式失败，必须回滚已写入的本地凭据，
/// 保持编排器与内存偏好不变，并把持久化失败真实返回给 UI，绝不静默返回成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_time_unattended_setup_pref_failure_rolls_back_and_surfaces_error() {
    let temp = tempdir().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    assert!(
        !rt.prefs.has_explicit_assist_auth_mode(),
        "首次设置场景必须没有显式鉴权模式"
    );
    let initial_prefs = rt.prefs.ui_preferences();
    let initial_mode = rt.host_orchestrator.assist_auth_mode();
    let initial_secret = rt.host_orchestrator.has_unattended_secret();

    // 将 ui_preferences.json 替换为目录，确定性让原子落盘失败。
    let prefs_path = temp.path().join("ui_preferences.json");
    if prefs_path.is_dir() {
        std::fs::remove_dir_all(&prefs_path).expect("remove old prefs dir");
    } else if prefs_path.exists() {
        std::fs::remove_file(&prefs_path).expect("remove old prefs file");
    }
    std::fs::create_dir(&prefs_path).expect("block prefs path with directory");

    let bridge = DesktopUiBridge::new(Arc::clone(&rt));
    let op_bridge = Arc::clone(&bridge);
    let err = tokio::task::spawn_blocking(move || {
        op_bridge.execute_unattended_password_op_with_budget(
            42,
            "brand-new-password",
            false,
            Duration::from_secs(5),
        )
    })
    .await
    .expect("join first-time setup")
    .expect_err("Both 偏好持久化失败必须让首次设置返回失败");
    assert!(
        err.contains("for the first time") && err.contains("ersist"),
        "错误必须明确暴露首次设置持久化失败，实际：{err}"
    );

    assert!(
        rt.vault
            .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
            .await
            .expect("load password hash")
            .is_none(),
        "持久化失败后新密码哈希必须被回滚删除"
    );
    assert!(
        rt.vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .expect("load challenge secret")
            .is_none(),
        "持久化失败后新挑战密钥必须被回滚删除"
    );
    assert_eq!(
        rt.host_orchestrator.has_unattended_secret(),
        initial_secret,
        "持久化失败不得把新密码提交到编排器"
    );
    assert_eq!(
        rt.host_orchestrator.assist_auth_mode(),
        initial_mode,
        "持久化失败不得把 Both 提交到编排器"
    );
    assert_eq!(
        rt.prefs.ui_preferences().assist_auth_mode,
        initial_prefs.assist_auth_mode,
        "持久化失败不得修改内存中的鉴权模式"
    );

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}
