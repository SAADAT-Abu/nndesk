//! 应用编辑等待必须与真实写入结果保持一致。
//! @author kongweiguang

#[path = "../src/ui_bridge_app_edit_wait.rs"]
mod app_edit_wait;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

/// 锁被占用直到界面超时后，迟到的编辑不能再修改持久化状态。
#[test]
fn timeout_before_lock_never_writes_later() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let guard = lock.try_lock().unwrap();
    let wrote = Arc::new(AtomicBool::new(false));
    let (done_sender, done_receiver) = mpsc::channel();
    let task_lock = Arc::clone(&lock);
    let task_wrote = Arc::clone(&wrote);
    let result = app_edit_wait::wait_for_edit(
        runtime.handle(),
        Duration::from_millis(30),
        move |state| async move {
            let _guard = task_lock.lock().await;
            if !app_edit_wait::begin_edit(&state) {
                return Err("Cancelled".into());
            }
            task_wrote.store(true, Ordering::SeqCst);
            let _ = done_sender.send(());
            Ok(())
        },
    );
    assert!(result.is_err());
    drop(guard);
    let _ = done_receiver.recv_timeout(Duration::from_secs(1));
    assert!(!wrote.load(Ordering::SeqCst), "界面报错后后台仍然写入");
}

/// 写入已越过取消边界后即使超过等待预算也返回真实结果。
#[test]
fn started_edit_returns_actual_result_after_timeout() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let handle = runtime.handle().clone();
    let (started_sender, started_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
    let (result_sender, result_receiver) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let result = app_edit_wait::wait_for_edit(
            &handle,
            Duration::from_millis(30),
            move |state| async move {
                assert!(app_edit_wait::begin_edit(&state));
                started_sender.send(()).unwrap();
                release_receiver.await.unwrap();
                Ok(42)
            },
        );
        result_sender.send(result).unwrap();
    });
    started_receiver
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(
        result_receiver.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release_sender.send(()).unwrap();
    assert_eq!(
        result_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        Ok(42)
    );
    waiter.join().unwrap();
}
