//! 单应用剪贴板授权代次回归。
//! @author kongweiguang

#[path = "../src/standalone_clipboard_bulk.rs"]
mod standalone_clipboard_bulk;

use standalone_clipboard_bulk::ClipGate;

/// 已经取得的旧读取许可必须在关闭时撤销，重新启用不能复活旧令牌。
#[test]
fn disabling_revokes_old_streams_and_reenable_creates_new_epoch() {
    let _receiver = standalone_clipboard_bulk::spawn_clipboard_bulk;
    let gate = ClipGate::new(true);
    let first = gate.token().expect("initial epoch");
    let second = gate.token().expect("same epoch");
    gate.set_enabled(false);
    assert!(first.is_cancelled());
    assert!(second.is_cancelled());
    assert!(gate.token().is_none());
    gate.set_enabled(true);
    let resumed = gate.token().expect("new epoch");
    assert!(!resumed.is_cancelled());
    assert!(first.is_cancelled());
    assert!(gate.with_epoch(&first, || 7).is_none());
    assert_eq!(gate.with_epoch(&resumed, || 9), Some(9));
    gate.set_enabled(false);
    assert!(resumed.is_cancelled());
}

/// 幂等启用不得取消进行中的读流，避免重复配置中断用户粘贴。
#[test]
fn repeated_enable_preserves_active_epoch() {
    let gate = ClipGate::new(false);
    assert!(gate.token().is_none());
    gate.set_enabled(true);
    let current = gate.token().expect("enabled epoch");
    gate.set_enabled(true);
    assert!(!current.is_cancelled());
    gate.set_enabled(false);
    gate.set_enabled(false);
    assert!(current.is_cancelled());
}

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct TestStream {
    incoming: Mutex<Option<BulkFrame>>,
    sent: Mutex<Vec<BulkFrame>>,
    wait: bool,
}

#[async_trait::async_trait]
impl BulkStream for TestStream {
    /// 测试只记录响应，确保不会启动未授权的文件发送。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent.lock().unwrap().push(frame.clone());
        Ok(())
    }
    /// 模拟单个首帧或永久等待，用于验证取消能唤醒接收。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        if self.wait {
            std::future::pending().await
        } else {
            Ok(self.incoming.lock().unwrap().take())
        }
    }
    /// 本测试不依赖连接关闭副作用。
    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 未登记在 shelf 的文件必须得到拒绝，不能返回文件内容。
#[tokio::test]
async fn standalone_stream_rejects_unoffered_path() {
    let stream = TestStream {
        incoming: Mutex::new(Some(BulkFrame::FileTransfer(
            FileTransferFrame::StreamRangeRequest {
                transfer_id: TransferId::new(),
                remote_path: "unoffered.txt".into(),
                offset: 0,
                max_bytes: 16,
            },
        ))),
        sent: Mutex::new(Vec::new()),
        wait: false,
    };
    standalone_clipboard_bulk::handle_clipboard_stream(
        &stream,
        &FileTransferService::new(),
        &VirtualClipboardShelf::new(),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        stream.sent.lock().unwrap().as_slice(),
        [BulkFrame::FileTransfer(FileTransferFrame::Reject { .. })]
    ));
}

/// 关闭同步必须解除仍在等待首帧的读取，而不是等待远端主动断开。
#[tokio::test]
async fn disabling_interrupts_pending_stream() {
    let stream = Arc::new(TestStream {
        incoming: Mutex::new(None),
        sent: Mutex::new(Vec::new()),
        wait: true,
    });
    let gate = ClipGate::new(true);
    let token = gate.token().unwrap();
    let clone = stream.clone();
    let task = tokio::spawn(async move {
        standalone_clipboard_bulk::handle_clipboard_stream(
            &*clone,
            &FileTransferService::new(),
            &VirtualClipboardShelf::new(),
            token,
            CancellationToken::new(),
        )
        .await;
    });
    gate.set_enabled(false);
    tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .expect("cancelled stream exits")
        .unwrap();
    assert!(stream.sent.lock().unwrap().is_empty());
}
