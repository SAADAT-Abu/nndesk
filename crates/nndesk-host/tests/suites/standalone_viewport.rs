//! 验证单窗尺寸工作者在系统调用卡住时仍可撤销排队请求。
//! @author kongweiguang

use super::*;
use nndesk_application::{DiscoveredWindow, DiscoveredWindowKind, NativeWindowHandle};
use std::sync::{Arc, Mutex, mpsc};

struct FakeBackend {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    opening: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    closed: mpsc::Sender<()>,
}

/// 固定系统实例，让用例只能依靠会话绑定区分同一窗口的不同代次。
fn window(id: u64) -> DiscoveredWindow {
    DiscoveredWindow {
        window_id: id,
        parent_window_id: None,
        token: WindowInstanceToken {
            handle: NativeWindowHandle(id),
            pid: 1,
            process_create_time_100ns: 1,
            class_name: "test".into(),
        },
        app_id: "app".into(),
        title: id.to_string(),
        kind: DiscoveredWindowKind::Main,
        rect: Default::default(),
        client_rect: Default::default(),
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: false,
        z_order: 0,
    }
}

/// 从真实目录提取代次，避免测试依赖会话分配编号的次序。
fn intent(session: &WindowSession, id: u64, kind: IntentKind) -> Intent {
    let item = session.catalog().find(|item| item.window_id == id).unwrap();
    Intent {
        id,
        generation: item.generation,
        token: session.target(id, item.generation).unwrap().token.clone(),
        kind,
    }
}

/// 单窗队列用例固定使用同一绑定，避免把关闭或饱和误测为换代撤权。
fn single(kind: IntentKind) -> Intent {
    Intent {
        id: 1,
        generation: 1,
        token: window(1).token,
        kind,
    }
}

/// 首次清理排在重新附着的命令前，只有未被新命令接管的失败才有重试权。
#[test]
fn detached_retry_cannot_override_reattached_command() {
    let mut restores = DetachedRestores::default();
    let first = window(1).token;
    let sibling = window(2).token;
    restores.defer(first.clone());
    restores.defer(sibling.clone());
    let mut sent = Vec::new();
    restores.dispatch(|token| {
        sent.push(token);
        true
    });
    assert_eq!(sent, [first.clone(), sibling.clone()]);
    restores.supersede(&first);
    restores.complete(first, false);
    restores.complete(sibling.clone(), false);
    sent.clear();
    restores.dispatch(|token| {
        sent.push(token);
        true
    });
    assert_eq!(sent, [sibling]);
}

/// 两次摘除复用同一系统实例，第一条回执只能结束自己的在途请求。
#[test]
fn previous_cleanup_receipt_preserves_next_detach() {
    let mut restores = DetachedRestores::default();
    let token = window(1).token;
    restores.defer(token.clone());
    restores.dispatch(|_| true);
    restores.supersede(&token);
    restores.defer(token.clone());
    restores.dispatch(|_| panic!("同一实例已有在途清理"));
    restores.complete(token.clone(), true);
    let mut sent = Vec::new();
    restores.dispatch(|target| {
        sent.push(target);
        true
    });
    assert_eq!(sent, [token]);
}

/// 在工作者已进入后端时摘除首窗，同时让排队窗口换代或消失，兄弟窗与清理仍须执行。
#[test]
fn binding_revocation_reaches_queued_work_and_final_gate() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = FakeBackend {
        entered: entered_tx,
        release: release_rx,
        calls: Arc::clone(&calls),
        opening: None,
        closed: closed_tx,
    };
    let mut queue =
        ViewportQueue::with_backend(backend, CancellationToken::new(), 10, None).unwrap();
    let timeout = std::time::Duration::from_secs(2);
    let mut session = WindowSession::default();
    session.reconcile((1..=4).map(window));
    assert!(queue.command(intent(&session, 1, IntentKind::Resize(100, 100))));
    entered_rx.recv_timeout(timeout).unwrap();
    for id in 1..=3 {
        assert!(queue.command(intent(&session, id, IntentKind::Restore)));
        assert!(queue.command(intent(&session, id, IntentKind::Resize(200, 200))));
    }
    assert!(queue.command(intent(&session, 4, IntentKind::Restore)));
    queue.revoke(1);
    session.detach(1);
    session.surface_changed(2, 300, 300);
    session.reconcile([window(1), window(2), window(4)]);
    queue.reconcile(&session);
    assert!(queue.command(intent(&session, 2, IntentKind::Resize(300, 300))));
    assert!(queue.restore_detached(window(1).token));
    release_tx.send(()).unwrap();
    entered_rx.recv_timeout(timeout).unwrap();
    assert_eq!(*calls.lock().unwrap(), ["revoked", "restore"]);
    release_tx.send(()).unwrap();
    assert_eq!(
        queue.results.recv_timeout(timeout).unwrap(),
        (window(1).token, true)
    );
    queue.finish(true);
    closed_rx.recv_timeout(timeout).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        ["revoked", "restore", "resize", "restore", "close"]
    );
}

/// 旧工作者未退出时不创建第二个线程，释放许可后新会话可恢复。
#[test]
fn worker_lease_is_bounded_and_reusable() {
    let first = WorkerLease::acquire().expect("首个工作者获得许可");
    assert!(WorkerLease::acquire().is_none());
    drop(first);
    assert!(WorkerLease::acquire().is_some());
}

/// 工作者一直忙时也要按最新目录回收旧意图，避免无关窗口和新绑定被满队列挤掉。
#[test]
fn pending_reconciliation_frees_capacity_before_worker_is_available() {
    let mut session = WindowSession::default();
    session.reconcile((1..=4).map(window));
    let mut pending = PendingIntents::default();
    assert!(pending.push(intent(&session, 4, IntentKind::Restore)));
    for _ in 0..21 {
        for id in 1..=3 {
            assert!(pending.push(intent(&session, id, IntentKind::Resize(100, 100))));
        }
    }
    session.detach(1);
    session.surface_changed(2, 300, 300);
    session.reconcile([window(1), window(2), window(4)]);
    pending.reconcile(&session);
    assert!(pending.push(intent(&session, 2, IntentKind::Resize(300, 300))));
    assert_eq!(pending.pop().unwrap().id, 4);
    assert_eq!(pending.pop().unwrap().id, 2);
    assert!(pending.pop().is_none());
}

/// 租约繁忙时完整保留操作次序并对无限积压失败关闭。
#[test]
fn pending_intents_preserve_order_and_bound() {
    let mut pending = PendingIntents::default();
    for id in 0..64 {
        assert!(pending.push(Intent {
            id,
            generation: 1,
            token: WindowInstanceToken {
                handle: NativeWindowHandle(id + 1),
                pid: 1,
                process_create_time_100ns: 1,
                class_name: "test".into()
            },
            kind: IntentKind::Restore,
        }));
    }
    assert!(!pending.push(Intent {
        id: 64,
        generation: 1,
        token: WindowInstanceToken {
            handle: NativeWindowHandle(65),
            pid: 1,
            process_create_time_100ns: 1,
            class_name: "test".into()
        },
        kind: IntentKind::Restore,
    }));
    for id in 0..64 {
        assert_eq!(pending.pop().unwrap().id, id);
    }
    assert!(pending.pop().is_none());
}

/// 手动还原的完成不得伪装为摘除还原回执，顺序也不能被去重。
#[test]
fn manual_restore_resize_and_detach_restore_are_ordered() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = FakeBackend {
        entered: entered_tx,
        release: release_rx,
        calls: Arc::clone(&calls),
        opening: None,
        closed: closed_tx,
    };
    let mut queue =
        ViewportQueue::with_backend(backend, CancellationToken::new(), 4, None).unwrap();
    let token = window(1).token;
    assert!(queue.command(single(IntentKind::Restore)));
    assert!(queue.command(single(IntentKind::Resize(100, 100))));
    entered_rx.recv().unwrap();
    assert!(queue.take_results().is_empty());
    assert!(queue.restore_detached(token.clone()));
    release_tx.send(()).unwrap();
    let result = queue
        .results
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(result, (token, true));
    queue.finish(true);
    closed_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        ["restore", "resize", "restore", "close"]
    );
}

impl Backend for FakeBackend {
    /// 模拟账本已就绪，使测试只控制尺寸操作的阻塞时刻。
    fn open(&mut self) -> bool {
        if let Some((entered, release)) = self.opening.take() {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        true
    }
    /// 测试控制权限，使阻塞仅发生在指定的尺寸调用。
    fn allowed(&self, _: &WindowInstanceToken) -> bool {
        true
    }

    /// 模拟等到账本锁后才检查绑定，区分工作者跳过与最终门禁撤权。
    fn resize(&mut self, work: &Work, _: u32, _: u32) {
        self.entered.send(()).unwrap();
        self.release.recv().unwrap();
        self.calls
            .lock()
            .unwrap()
            .push(if work.current() { "resize" } else { "revoked" });
    }

    /// 记录还原请求以检查取消是否丢弃未执行的任务。
    fn restore(&mut self, _: &Work) -> bool {
        self.calls.lock().unwrap().push("restore");
        true
    }

    /// 记录最终清理，验证它排在进行中的调用之后。
    fn close(&mut self, _: bool) {
        self.calls.lock().unwrap().push("close");
        let _ = self.closed.send(());
    }
}

/// 阻塞一个调用后，关闭必须立即返回，并在解除阻塞后跳过队列并执行清理。
#[test]
fn stalled_resize_does_not_block_close_or_execute_queued_work() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = FakeBackend {
        entered: entered_tx,
        release: release_rx,
        calls: Arc::clone(&calls),
        opening: None,
        closed: closed_tx,
    };
    let cancel = CancellationToken::new();
    let mut queue = ViewportQueue::with_backend(backend, cancel.clone(), 2, None).unwrap();
    assert!(queue.command(single(IntentKind::Resize(100, 100))));
    entered_rx.recv().unwrap();
    assert!(queue.restore_detached(window(1).token));
    queue.finish(true);
    release_tx.send(()).unwrap();
    closed_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), ["resize", "close"]);
}

/// 饱和时撤销权限，防止丢失可靠窗口操作后继续处理输入。
#[test]
fn full_queue_cancels_session() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = FakeBackend {
        entered: entered_tx,
        release: release_rx,
        calls: Arc::clone(&calls),
        opening: None,
        closed: closed_tx,
    };
    let cancel = CancellationToken::new();
    let mut queue = ViewportQueue::with_backend(backend, cancel.clone(), 1, None).unwrap();
    assert!(queue.command(single(IntentKind::Resize(100, 100))));
    entered_rx.recv().unwrap();
    assert!(queue.restore_detached(window(1).token));
    assert!(!queue.restore_detached(window(1).token));
    assert!(cancel.is_cancelled());
    queue.finish(false);
    release_tx.send(()).unwrap();
    closed_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), ["resize", "close"]);
}

/// 打开账本期间断线，晚到的尺寸请求不能在打开完成后执行。
#[test]
fn cancellation_during_open_discards_resize_and_closes() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (resize_tx, _resize_rx) = mpsc::channel();
    let (_resize_release_tx, resize_release_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = FakeBackend {
        entered: resize_tx,
        release: resize_release_rx,
        calls: Arc::clone(&calls),
        opening: Some((entered_tx, release_rx)),
        closed: closed_tx,
    };
    let cancel = CancellationToken::new();
    let mut queue = ViewportQueue::with_backend(backend, cancel, 1, None).unwrap();
    entered_rx.recv().unwrap();
    assert!(queue.command(single(IntentKind::Resize(100, 100))));
    queue.finish(true);
    release_tx.send(()).unwrap();
    closed_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), ["close"]);
}
