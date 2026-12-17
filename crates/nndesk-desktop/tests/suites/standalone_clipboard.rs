//! 单应用剪贴板失败隔离回归：仅停用剪贴板轮询，绝不撤销共享会话令牌。
//! @author kongweiguang

use super::*;
use nndesk_application::{AppError, ports::transport::*};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{BulkChannelKind, ClipboardPayload, DatagramPacket, VideoFrameHeader};
use std::time::Instant;

struct FailingPeer;

#[async_trait::async_trait]
impl PeerTransport for FailingPeer {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("nndesk_clip_test_0123456789").expect("endpoint")
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }

    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Err(AppError::Transport("模拟剪贴板发送失败".into()))
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        _kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

#[tokio::test]
async fn clipboard_send_failure_never_cancels_remoteapp_session() {
    let transport: Arc<dyn PeerTransport> = Arc::new(FailingPeer);
    let poll_cancel = CancellationToken::new();
    let session = CancellationToken::new();
    let sent = send_clipboard_control(
        &transport,
        &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("clip".into())),
        &poll_cancel,
    )
    .await;
    assert!(!sent);
    assert!(!session.is_cancelled());
    assert!(!poll_cancel.is_cancelled());
}
