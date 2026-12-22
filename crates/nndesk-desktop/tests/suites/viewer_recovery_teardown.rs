//! Issue #24 补充回归测试：收尾期间用户断开防误报、失败切屏期望槽位回滚判定。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, FileTransferService, ViewerConnectRequest,
    ports::{
        media::{DecodedFrame, EncodedFrame, VideoDecoder},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{AccessMode, DeviceOs, SessionPhase, StreamProfile};

use super::*;

/// 构造仅用于终止协调测试的空闲主控端会话（不拨号、不启动真实网络与解码线程）。
fn make_teardown_test_session() -> Arc<LiveViewerSession> {
    use nndesk_application::ports::transport::RelayPolicy;
    use nndesk_domain::EndpointIdentity;

    struct IdleEndpoint {
        local_id: EndpointIdentity,
    }

    #[async_trait::async_trait]
    impl TransportEndpoint for IdleEndpoint {
        fn local_endpoint_id(&self) -> EndpointIdentity {
            self.local_id.clone()
        }

        async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
            Ok(())
        }

        async fn connect(
            &self,
            _target: PeerAddress,
            _deadline: Instant,
        ) -> Result<Box<dyn nndesk_application::ports::transport::PeerTransport>, AppError>
        {
            Err(AppError::Transport("unused test endpoint".to_owned()))
        }

        async fn accept(
            &self,
        ) -> Result<Box<dyn nndesk_application::ports::transport::PeerTransport>, AppError>
        {
            Err(AppError::Transport("unused test endpoint".to_owned()))
        }

        async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
            Ok(())
        }
    }

    let local_id = EndpointIdentity::parse("nnd1local00010").expect("local id");
    let target_id = EndpointIdentity::parse("nnd1peera00010").expect("peer id");
    let endpoint = Arc::new(IdleEndpoint {
        local_id: local_id.clone(),
    });
    LiveViewerSession::create(crate::viewer_session::ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint,
        request: ViewerConnectRequest {
            target: PeerAddress::from_endpoint(target_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: Vec::new(),
            capabilities: nndesk_protocol::CodecCapabilities::baseline(),
            client_name: "issue24-teardown-test".to_owned(),
            client_os: DeviceOs::Windows,
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: std::env::temp_dir(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create idle viewer session")
}

/// 阻塞在 `decode` 的测试解码器：让收尾流程停留在有界 `runner.shutdown()` 等待窗口中。
struct BlockingDecoder {
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: std::sync::mpsc::Receiver<()>,
}

impl VideoDecoder for BlockingDecoder {
    fn kind(&self) -> nndesk_domain::VideoCodecKind {
        nndesk_domain::VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn decode(&mut self, _frame: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let _ = self.entered_tx.send(());
        let _ = self.release_rx.recv_timeout(Duration::from_secs(3));
        Ok(None)
    }

    fn flush(&mut self) {}
}

/// 构造一帧最小合法编码帧，触发阻塞解码器进入 `decode`。
fn blocking_test_encoded_frame() -> EncodedFrame {
    let flags = FrameFlags::empty()
        .with(FrameFlags::KEY_FRAME)
        .with(FrameFlags::END_OF_ACCESS_UNIT);
    let header = nndesk_protocol::VideoFrameHeader::new(
        1,
        0,
        0,
        nndesk_protocol::WireVideoCodec::H264,
        flags,
        4,
    );
    let bytes = header.to_bytes().expect("帧头编码");
    EncodedFrame {
        header: nndesk_protocol::VideoFrameHeader::decode(&bytes).expect("帧头解码"),
        payload: vec![0, 0, 0, 1, 0x65],
    }
}

/// 回归测试：统一收尾在解码线程关闭窗口内被用户点击断开时，必须在收尾完成后复检 `is_user_aborted()`，
/// 绝不得把主动断开登记成远端 Failed/EOF 失败卡片。
#[tokio::test]
async fn user_disconnect_during_teardown_skips_remote_failure_recording() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let runner = ViewerMediaRunner::spawn(
        Box::new(BlockingDecoder {
            entered_tx,
            release_rx,
        }),
        8,
        None,
    )
    .expect("spawn blocking decoder runner");
    assert!(runner.try_submit_encoded(blocking_test_encoded_frame()));
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("阻塞解码器应进入 decode 调用");

    let session = make_teardown_test_session();
    let cancel = CancellationToken::new();
    let coordinator = Arc::new(ViewerTerminationCoordinator::new(
        Arc::clone(&session),
        session.snapshot().generation,
        Arc::new(Mutex::new(Some(runner))),
        Arc::new(Mutex::new(HashMap::new())),
        cancel.clone(),
    ));
    let finish_coordinator = Arc::clone(&coordinator);
    let finish_task = tokio::spawn(async move {
        finish_coordinator
            .finish_remote_termination(
                "The remote stopped sending video; the connection was interrupted".to_owned(),
            )
            .await
    });

    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while !cancel.is_cancelled() {
        assert!(
            Instant::now() < cancel_deadline,
            "收尾应在开始时取消管线令牌"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // 此刻收尾正阻塞等待解码线程退出，模拟用户点击断开（closed_by_user 置位）。
    session.closed_by_user.store(true, Ordering::Release);
    release_tx.send(()).expect("放行阻塞解码器");

    let result = finish_task.await.expect("收尾任务不应 panic");
    assert!(
        result.is_none(),
        "收尾期间用户主动断开后不得继续登记失败或重连"
    );
    assert!(
        session
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none(),
        "主动断开不得登记 remote_failure"
    );
    assert_ne!(
        session.snapshot().phase,
        SessionPhase::Failed,
        "主动断开不得呈现远端失败卡"
    );
}

/// 回归测试：失败切屏的期望显示器槽位回滚只跳过当前活跃观察屏或已订阅拆出副屏。
#[test]
fn failed_switch_display_releases_only_unused_expected_slots() {
    use crate::viewer_session::should_release_expected_display_after_switch_failure;

    assert!(should_release_expected_display_after_switch_failure(
        3,
        Some(0),
        &[2]
    ));
    assert!(!should_release_expected_display_after_switch_failure(
        3,
        Some(3),
        &[]
    ));
    assert!(!should_release_expected_display_after_switch_failure(
        3,
        Some(0),
        &[3, 2]
    ));
}
