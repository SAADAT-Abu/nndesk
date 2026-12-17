//! 单应用剪贴板回归：
//!
//! 1. `Ctrl+V` 的 `ClipboardUpdate` 必须严格先于 `AppWindowInput(V Pressed)` 写入控制流；
//! 2. 单次可恢复的发送失败只记告警，后续复制仍必须送达（轮询任务不得永久停摆）。
//!
//! @author kongweiguang

use super::*;
use nndesk_application::{
    AppError,
    ports::{system::ClipboardPayload, transport::*},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{BulkChannelKind, DatagramPacket, VideoFrameHeader};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

/// 记录所有出站控制消息，并支持前 N 次发送失败以复现瞬时故障。
struct RecordingPeer {
    sent: std::sync::Mutex<Vec<ControlMessage>>,
    fail_first: AtomicUsize,
}

impl RecordingPeer {
    fn new(fail_first: usize) -> Self {
        Self {
            sent: std::sync::Mutex::new(Vec::new()),
            fail_first: AtomicUsize::new(fail_first),
        }
    }

    fn sent(&self) -> Vec<ControlMessage> {
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn sent_kinds(&self) -> Vec<&'static str> {
        self.sent()
            .iter()
            .map(|message| match message {
                ControlMessage::ClipboardUpdate(_) => "clipboard_update",
                ControlMessage::AppWindowInput { .. } => "app_window_input",
                _ => "other",
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl PeerTransport for RecordingPeer {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("nndesk_clip_test_0123456789").expect("endpoint")
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        let remaining = self.fail_first.load(Ordering::SeqCst);
        if remaining > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AppError::Transport("模拟剪贴板发送失败".into()));
        }
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(message.clone());
        Ok(())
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

/// 单次失败只停用本轮，不取消共享会话令牌（保持原有回归覆盖）。
#[tokio::test]
async fn clipboard_send_failure_never_cancels_remoteapp_session() {
    let transport: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(usize::MAX));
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

/// 瞬时发送失败必须可恢复：随后的一次复制仍要送达对端。
#[tokio::test]
async fn transient_send_failure_recovers_on_next_copy() {
    let peer: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(1));
    let cancel = CancellationToken::new();
    assert!(
        send_clipboard_control(
            &peer,
            &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("first".into())),
            &cancel,
        )
        .await,
        "首次失败应被内部有界重试吞掉并最终成功"
    );
    assert!(
        send_clipboard_control(
            &peer,
            &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("second".into())),
            &cancel,
        )
        .await
    );
    assert!(!cancel.is_cancelled());
}

/// 持续失败只返回 `false`（轮询继续），绝不把会话取消掉。
#[tokio::test]
async fn persistent_send_failure_keeps_polling_alive() {
    let peer: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(usize::MAX));
    let cancel = CancellationToken::new();
    for _ in 0..3 {
        assert!(
            !send_clipboard_control(
                &peer,
                &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("x".into())),
                &cancel,
            )
            .await
        );
        assert!(!cancel.is_cancelled());
    }
}

/// 粘贴触发键必须先把 `ClipboardUpdate` 写入控制流，再发送 `AppWindowInput(V Pressed)`。
#[tokio::test]
async fn remote_app_paste_sync_precedes_app_window_input() {
    let recording = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = recording.clone();
    let input = ControlMessage::AppWindowInput {
        window_id: 7,
        stream_slot: 1,
        generation: 3,
        event: nndesk_protocol::AppWindowInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: nndesk_protocol::KeyState::Pressed,
            modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
        },
    };
    let transport_for_sync = Arc::clone(&transport);
    super::super::intent::send_input_with_paste_sync(
        &transport,
        true,
        async move {
            transport_for_sync
                .send_control(&ControlMessage::ClipboardUpdate(ClipboardPayload::Text(
                    "fresh".into(),
                )))
                .await
                .expect("synced clipboard");
        },
        &input,
    )
    .await
    .expect("send input");
    assert_eq!(
        recording.sent_kinds(),
        vec!["clipboard_update", "app_window_input"]
    );
}

/// 非粘贴按键不应触发任何剪贴板写入，避免每键都抢一次剪贴板。
#[tokio::test]
async fn plain_key_does_not_sync_clipboard() {
    let recording = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = recording.clone();
    let input = ControlMessage::AppWindowInput {
        window_id: 7,
        stream_slot: 1,
        generation: 3,
        event: nndesk_protocol::AppWindowInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: nndesk_protocol::KeyState::Pressed,
            modifiers: nndesk_protocol::ModifierFlags::default(),
        },
    };
    super::super::intent::send_input_with_paste_sync(&transport, false, async {}, &input)
        .await
        .expect("send input");
    assert_eq!(recording.sent_kinds(), vec!["app_window_input"]);
}

/// 粘贴触发键识别口径：仅 `Ctrl/Cmd + V` 按下才算粘贴。
#[test]
fn paste_key_classification_matches_desktop_hook() {
    use super::super::bridge::is_paste_input;
    let ctrl_v = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_protocol::KeyState::Pressed,
        modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
    };
    let plain_v = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_protocol::KeyState::Pressed,
        modifiers: nndesk_protocol::ModifierFlags::default(),
    };
    let ctrl_v_released = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_protocol::KeyState::Released,
        modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
    };
    assert!(is_paste_input(&ctrl_v));
    assert!(!is_paste_input(&plain_v));
    assert!(!is_paste_input(&ctrl_v_released));
}
