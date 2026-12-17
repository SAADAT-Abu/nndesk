//! 主控端被控剪贴板写入器的粘贴前屏障回归：
//! 1. 会话取消必须立即返回 `Cancelled`，不得再等 300ms 超时；
//! 2. 写入失败/超时必须以 `Failed` 如实上报，绝不冒充已应用；
//! 3. 成功落盘才返回 `Applied`。
//!
//! @author kongweiguang

use super::*;
use async_trait::async_trait;
use nndesk_application::{AppError, ports::system::ClipboardPayload};
use nndesk_infrastructure::ClipboardBackend;
use std::sync::atomic::AtomicUsize;

/// 可配置写入行为（成功/失败/极慢）的剪贴板桩。
struct ScriptedClipboard {
    fail: bool,
    delay: Duration,
    writes: Arc<AtomicUsize>,
}

#[async_trait]
impl ClipboardPort for ScriptedClipboard {
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        Ok(None)
    }

    async fn write(&self, _payload: &ClipboardPayload) -> Result<(), AppError> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(AppError::Media("模拟写入失败".into()));
        }
        Ok(())
    }
}

/// 构造带脚本化剪贴板与独立取消令牌的写入器。
fn writer(
    fail: bool,
    delay: Duration,
    writes: Arc<AtomicUsize>,
) -> (LatestClipboardWriter, CancellationToken) {
    let writer = LatestClipboardWriter::default();
    let cancel = CancellationToken::new();
    let clip: Arc<dyn ClipboardPort> = Arc::new(ScriptedClipboard {
        fail,
        delay,
        writes,
    });
    let _handle = writer.spawn_worker(clip, cancel.clone());
    std::mem::forget(_handle);
    (writer, cancel)
}

/// 取消必须立刻返回，不得让已断开的会话继续等待并注入迟到按键。
#[tokio::test]
async fn cancelled_barrier_returns_immediately() {
    let writes = Arc::new(AtomicUsize::new(0));
    let (writer, cancel) = writer(false, Duration::from_secs(5), Arc::clone(&writes));
    writer.submit(ClipboardPayload::Text("pending".into()));
    cancel.cancel();
    let started = std::time::Instant::now();
    let outcome = writer.wait_idle(&cancel).await;
    assert_eq!(outcome, ClipboardWriteOutcome::Cancelled);
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "取消后的屏障必须立即退出，实际耗时 {:?}",
        started.elapsed()
    );
}

/// 写入失败必须以 `Failed` 上报，绝不因为“已排空”就当作已应用。
#[tokio::test]
async fn failed_write_reports_failed() {
    let writes = Arc::new(AtomicUsize::new(0));
    let (writer, cancel) = writer(true, Duration::ZERO, Arc::clone(&writes));
    writer.submit(ClipboardPayload::Text("boom".into()));
    let outcome = writer.wait_idle(&cancel).await;
    assert_eq!(outcome, ClipboardWriteOutcome::Failed);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

/// 成功落盘后才允许返回 `Applied`。
#[tokio::test]
async fn applied_write_reports_applied() {
    let writes = Arc::new(AtomicUsize::new(0));
    let (writer, cancel) = writer(false, Duration::from_millis(5), Arc::clone(&writes));
    assert_eq!(
        writer.wait_idle(&cancel).await,
        ClipboardWriteOutcome::Applied
    );
    writer.submit(ClipboardPayload::Text("ok".into()));
    assert_eq!(
        writer.wait_idle(&cancel).await,
        ClipboardWriteOutcome::Applied
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

/// 已退役令牌的迟到阻塞写必须被栅栏拦下，不会覆盖新会话剪贴板。
#[tokio::test]
async fn retired_write_token_is_fenced_out() {
    let writes = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(nndesk_infrastructure::MemoryClipboardBackend::new());
    let port = nndesk_infrastructure::SystemClipboardPort::with_backend(backend.clone());
    let token = nndesk_infrastructure::acquire_clipboard_write_token();
    assert!(
        port.write_fenced(&ClipboardPayload::Text("live".into()), token)
            .await
            .expect("write")
    );
    nndesk_infrastructure::retire_clipboard_write_token(token);
    assert!(
        !port
            .write_fenced(&ClipboardPayload::Text("late".into()), token)
            .await
            .expect("write fenced")
    );
    assert_eq!(
        backend.read_raw().expect("read"),
        Some(ClipboardPayload::Text("live".into())),
        "已退役会话的迟到写入不得覆盖剪贴板"
    );
    let _ = writes;
}
