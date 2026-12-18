#![cfg(windows)]
//! 物理输入锁执行线程契约与自动恢复后主动状态推送回归测试。
//!
//! 设计原因：`BlockInput` 必须与 `SendInput` 同处 `nndesk-win-input` 线程；解除失败后由专用线程
//! 自动重试确认清除恢复责任时，必须立即通知生命周期主动推送权威状态，避免主控端长期显示过期告警。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::ThreadId,
    time::Duration,
};

use nndesk_application::{AppError, ports::system::PlatformInputLockExecutor};
use nndesk_infrastructure::{
    InfraError, PhysicalInputLockService, PhysicalInputOs, PrivacyStatePushRegistration,
    install_global_physical_input_executor,
};
use nndesk_media::{InputInjectorFactory, WinSendInputWorker, shared_win_sendinput_worker};

type TestResult = Result<(), Box<dyn Error>>;

struct RecordingOs {
    calls: Arc<Mutex<Vec<(bool, ThreadId)>>>,
    fail_unlock: Arc<AtomicBool>,
}

impl PhysicalInputOs for RecordingOs {
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError> {
        self.calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((locked, std::thread::current().id()));
        if !locked && self.fail_unlock.load(Ordering::Acquire) {
            return Err(InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "模拟 BlockInput 解除失败".to_owned(),
            });
        }
        Ok(())
    }
}

/// 进程共享 `WinSendInputWorker` 必须同时服务桌面注入器、单应用窗口输入与 BlockInput 物理锁。
#[test]
fn global_executor_install_is_idempotent_and_worker_thread_matches_block_input() -> TestResult {
    let shared = shared_win_sendinput_worker();
    let injector = InputInjectorFactory::create_windows_sendinput_injector(Vec::new())?;
    assert!(
        std::ptr::eq(shared.as_ref(), injector.worker()),
        "桌面 SendInput 注入器必须使用进程级共享输入线程"
    );
    let window_engine = nndesk_media::input::win_window_input::WindowInputEngine::default();
    assert!(
        std::ptr::eq(shared.as_ref(), window_engine.worker()),
        "单应用窗口输入引擎必须使用同一进程级共享输入线程"
    );

    install_global_physical_input_executor(shared.clone())?;
    install_global_physical_input_executor(shared.clone())?;
    let other = Arc::new(WinSendInputWorker::new());
    assert!(
        install_global_physical_input_executor(other).is_err(),
        "重复安装不同执行器必须明确冲突拒绝覆盖"
    );

    let probe = shared.probe_worker_thread()?;
    assert_eq!(probe.thread_name.as_deref(), Some("nndesk-win-input"));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let os = RecordingOs {
        calls: Arc::clone(&calls),
        fail_unlock: Arc::new(AtomicBool::new(false)),
    };
    let service = PhysicalInputLockService::with_os_and_executor(os, Some(shared));
    service.lock("desktop-session")?;
    service.unlock_owner("desktop-session")?;
    let recorded = calls.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[0].0 && !recorded[1].0);
    assert!(
        recorded.iter().all(|(_, tid)| *tid == probe.thread_id),
        "BlockInput 调用线程必须与 WinSendInputWorker 线程 ID 一致：{recorded:?}，probe={:?}",
        probe.thread_id
    );
    Ok(())
}

/// 解除失败后专用线程自动重试确认成功，必须触发安全状态主动推送并清除恢复责任。
#[test]
fn automatic_input_lock_recovery_notifies_security_push_callbacks() -> TestResult {
    let (tx, rx) = mpsc::channel();
    let _registration = PrivacyStatePushRegistration::new(Arc::new(move || {
        let _ = tx.send(());
    }));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fail_unlock = Arc::new(AtomicBool::new(true));
    let service = PhysicalInputLockService::with_os(RecordingOs {
        calls,
        fail_unlock: Arc::clone(&fail_unlock),
    });
    service.lock("recovery-session")?;
    service
        .unlock_owner("recovery-session")
        .expect_err("首次解除失败必须报错并保留恢复责任");
    assert!(service.ledger().recovery_pending());
    fail_unlock.store(false, Ordering::Release);

    rx.recv_timeout(Duration::from_secs(2))
        .map_err(|err| AppError::Timeout(format!("等待自动恢复推送超时：{err}")))?;
    let ledger = service.ledger();
    assert!(!ledger.held && !ledger.recovery_pending());
    Ok(())
}

#[test]
fn duplicate_installed_worker_type_remains_platform_executor() {
    fn assert_executor<T: PlatformInputLockExecutor>() {}
    assert_executor::<WinSendInputWorker>();
}
