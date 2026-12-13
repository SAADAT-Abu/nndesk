//! 覆盖 Rust 线程函数返回后系统线程尚未结束的关闭边界。
//! @author kongweiguang

use std::{cell::RefCell, sync::mpsc, thread, time::Duration};

use nndesk_application::{AppError, ShutdownDeadline};

use super::join_with_deadline;

struct BlockThreadExit {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Drop for BlockThreadExit {
    /// 用握手固定线程析构阶段，避免依赖调度时序或休眠。
    fn drop(&mut self) {
        self.entered.send(()).unwrap();
        self.release.recv().unwrap();
    }
}

thread_local! {
    static EXIT_BLOCKER: RefCell<Option<BlockThreadExit>> = const { RefCell::new(None) };
}

#[test]
/// Rust 线程体已返回时仍须等待系统线程退出，并保留句柄供重试。
fn deadline_covers_thread_local_destructors() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        EXIT_BLOCKER.with(|slot| {
            *slot.borrow_mut() = Some(BlockThreadExit {
                entered: entered_tx,
                release: release_rx,
            });
        });
    });
    entered_rx.recv().unwrap();
    let mut handle = Some(handle);
    let result = join_with_deadline(
        &mut handle,
        ShutdownDeadline::from_timeout(Duration::from_millis(10)),
        "tls-test",
    );
    assert!(matches!(result, Err(AppError::Timeout(_))));
    assert!(handle.is_some());
    release_tx.send(()).unwrap();
    join_with_deadline(
        &mut handle,
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        "tls-test",
    )
    .unwrap();
    assert!(handle.is_none());
}
