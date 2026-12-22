//! 应用编辑等待边界，避免后台任务与界面结果脱节。
//! @author kongweiguang

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::Duration,
};

/// 排队锁获取后才占用写入资格；超时取消和开始写入只能有一个成功。
pub(super) fn begin_edit(state: &AtomicU8) -> bool {
    state
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// 等待阶段可取消，写入已开始时必须等待确切结果，避免向用户谎报失败。
pub(super) fn wait_for_edit<T, F, Fut>(
    runtime_handle: &tokio::runtime::Handle,
    timeout: Duration,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicU8>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    let state = Arc::new(AtomicU8::new(0));
    let task_state = Arc::clone(&state);
    let (sender, receiver) = mpsc::sync_channel(1);
    let task = runtime_handle.spawn(async move {
        let _ = sender.send(work(task_state).await);
    });
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if state
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                task.abort();
                Err("Timed out waiting for the background async operation response".into())
            } else {
                receiver
                    .recv()
                    .unwrap_or_else(|_| Err("The background async runtime is closed".into()))
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("The background async runtime is closed".into())
        }
    }
}
