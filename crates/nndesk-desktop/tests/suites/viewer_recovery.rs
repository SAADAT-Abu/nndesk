//! 主控端参考链恢复、首帧 IDR 周期自愈与视频流意外终止上报回归测试。
//!
//! @author kongweiguang

use super::*;
use nndesk_application::{
    ControlMessage, StreamNegotiation,
    ports::{
        media::{DecodedFrame, PixelFormat, VideoDecoder},
        transport::*,
    },
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, SessionGeneration, StreamProfile, VideoCodecKind,
};

/// 副屏重置必须保留另两条序列及解码门禁，未知来源则全部失效。
#[test]
fn only_unknown_resets_invalidate_all_displays() {
    let mut primary = ViewerFrameRecoveryGate::new();
    let mut secondary = HashMap::from([(2, ViewerFrameRecoveryGate::new())]);
    let mut sequences = DisplayWireSeqTracker::new();
    for display in 0..3 {
        sequences.observe(display, 42);
    }
    let now = Instant::now();
    assert!(recover_stream(
        Some(1),
        0,
        &mut primary,
        &mut secondary,
        &mut sequences,
        1,
        now
    ));
    assert!(!primary.is_awaiting_idr());
    assert!(secondary[&1].is_awaiting_idr());
    assert!(!secondary[&2].is_awaiting_idr());
    assert_eq!(sequences.last_seq(0), Some(42));
    assert_eq!(sequences.last_seq(1), None);
    assert_eq!(sequences.last_seq(2), Some(42));
    assert!(recover_stream(
        None,
        0,
        &mut primary,
        &mut secondary,
        &mut sequences,
        1,
        now
    ));
    assert!(primary.is_awaiting_idr());
    assert!(secondary[&2].is_awaiting_idr());
    assert_eq!(sequences.last_seq(0), None);
    assert_eq!(sequences.last_seq(2), None);
}

/// 首帧未解码前按 1s→2s→…→5s 递增封顶补发 IDR 的退避表校验。
#[test]
fn first_frame_idr_retry_delay_grows_linearly_and_caps() {
    assert_eq!(first_frame_idr_retry_delay(0), Duration::from_secs(1));
    assert_eq!(first_frame_idr_retry_delay(1), Duration::from_secs(1));
    assert_eq!(first_frame_idr_retry_delay(2), Duration::from_secs(2));
    assert_eq!(first_frame_idr_retry_delay(3), Duration::from_secs(3));
    assert_eq!(first_frame_idr_retry_delay(5), Duration::from_secs(5));
    assert_eq!(first_frame_idr_retry_delay(99), FIRST_FRAME_IDR_RETRY_CAP);
}

/// 模拟解码器：任意输入包都立即产出一帧 2x2 BGRA 图像以推进 `decoded_frames`。
struct ImmediateFrameDecoder;

impl nndesk_application::ports::media::VideoDecoder for ImmediateFrameDecoder {
    fn kind(&self) -> nndesk_domain::VideoCodecKind {
        nndesk_domain::VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn decode(
        &mut self,
        frame: &EncodedFrame,
    ) -> Result<Option<nndesk_application::ports::media::DecodedFrame>, AppError> {
        Ok(Some(nndesk_application::ports::media::DecodedFrame {
            frame_seq: frame.header.frame_seq,
            capture_timestamp_us: 0,
            decode_time_us: 0,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: nndesk_application::ports::media::PixelFormat::Bgra8,
            data: vec![0; 16],
        }))
    }

    fn flush(&mut self) {}
}

/// 构造一条最小合法编码帧供主控端解码线程消费。
fn test_encoded_frame(frame_seq: u64) -> EncodedFrame {
    let flags = FrameFlags::empty()
        .with(FrameFlags::KEY_FRAME)
        .with(FrameFlags::END_OF_ACCESS_UNIT);
    let header = nndesk_protocol::VideoFrameHeader::new(
        frame_seq,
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

/// 回归测试：首帧未解码前周期补发 `RequestIdr`；首帧解码落槽后收到停止信号必须立即退出且不再补发。
#[tokio::test]
async fn first_frame_idr_retry_is_periodic_and_stops_on_first_decoded_frame() {
    let runner = ViewerMediaRunner::spawn(Box::new(ImmediateFrameDecoder), 8, None)
        .expect("spawn viewer media runner");
    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    let cancel = CancellationToken::new();
    let first_frame_stop = CancellationToken::new();
    let (request_tx, mut request_rx) = tokio::sync::mpsc::channel::<()>(32);
    let retry_task = tokio::spawn(run_first_frame_idr_retry_loop(
        Arc::clone(&runner_arc),
        cancel.clone(),
        first_frame_stop.clone(),
        |_| Duration::from_millis(15),
        move || {
            let _ = request_tx.try_send(());
        },
    ));

    // 零入站帧阶段：必须周期补发至少两次 RequestIdr。
    tokio::time::timeout(Duration::from_secs(1), request_rx.recv())
        .await
        .expect("首次首帧 IDR 请求超时")
        .expect("请求计数通道关闭");
    tokio::time::timeout(Duration::from_secs(1), request_rx.recv())
        .await
        .expect("周期首帧 IDR 重试超时")
        .expect("请求计数通道关闭");

    // 投递一帧并等待真实解码计数落槽。
    {
        let guard = runner_arc.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard.as_ref().expect("runner still active");
        assert!(runner.try_submit_encoded(test_encoded_frame(1)));
    }
    let decode_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let decoded = runner_arc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, |runner| runner.stats().decoded_frames);
        if decoded > 0 {
            break;
        }
        assert!(Instant::now() < decode_deadline, "mock 解码器应已产出首帧");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    first_frame_stop.cancel();
    tokio::time::timeout(Duration::from_millis(300), retry_task)
        .await
        .expect("首帧到达后重试任务必须立即退出")
        .expect("重试任务异常结束");

    // 排空旧请求后确认停止信号生效，不再产生新的 RequestIdr。
    while request_rx.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        request_rx.try_recv().is_err(),
        "首帧已解码并停止后不得继续补发 RequestIdr"
    );

    let runner_to_stop = runner_arc.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(mut runner) = runner_to_stop {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ));
        })
        .await;
    }
}

/// 记录遥测任务与解码器控制面发出的出站控制消息，用于核实有界回退与无冗余重建。
#[derive(Default)]
struct RecordingTelemetryPeer {
    sent_control: Mutex<Vec<ControlMessage>>,
}

impl RecordingTelemetryPeer {
    /// 返回已发送控制消息快照。
    fn sent(&self) -> Vec<ControlMessage> {
        self.sent_control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl PeerTransport for RecordingTelemetryPeer {
    fn remote_endpoint_id(&self) -> nndesk_domain::EndpointIdentity {
        nndesk_domain::EndpointIdentity::parse("nnd1peera00010").expect("peer endpoint")
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.sent_control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(message.clone());
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(
        &self,
        _packet: &nndesk_protocol::DatagramPacket,
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_datagram(&self) -> Result<Option<nndesk_protocol::DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &nndesk_protocol::VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Err(AppError::Transport("unused test video plane".to_owned()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        _kind: nndesk_protocol::BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        Err(AppError::Transport("unused test bulk plane".to_owned()))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(nndesk_protocol::BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造仅用于硬解偏好切换测试的最小协商真值。
fn codec_negotiation(codec: VideoCodecKind) -> StreamNegotiation {
    StreamNegotiation {
        selected_codec: codec,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1280,
        height: 720,
        target_fps: 60,
        initial_bitrate_kbps: 8_000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    }
}

/// 回归测试：H.264 回退门禁同一会话代次只允许请求一次，且强制归一化 4:2:0 8-bit。
#[test]
fn h264_fallback_gate_is_bounded_per_generation_and_normalizes_profile() {
    let mut gate = H264FallbackGate::new();
    let generation = SessionGeneration(7);
    let now = Instant::now();
    assert!(!gate.should_request(generation, None, VideoCodecKind::Hevc, now));
    assert!(!gate.should_request(
        generation,
        Some(VideoCodecKind::H264),
        VideoCodecKind::Hevc,
        now
    ));
    assert!(!gate.should_request(
        generation,
        Some(VideoCodecKind::Hevc),
        VideoCodecKind::H264,
        now
    ));
    assert!(gate.should_request(
        generation,
        Some(VideoCodecKind::Hevc),
        VideoCodecKind::Hevc,
        now
    ));
    assert!(!gate.should_request(
        generation,
        Some(VideoCodecKind::Hevc),
        VideoCodecKind::Hevc,
        now + Duration::from_secs(30)
    ));
    assert!(!gate.should_request(
        SessionGeneration(8),
        Some(VideoCodecKind::Hevc),
        VideoCodecKind::H264,
        now + Duration::from_secs(31)
    ));
    assert!(gate.should_request(
        SessionGeneration(9),
        Some(VideoCodecKind::Hevc),
        VideoCodecKind::Hevc,
        now + Duration::from_secs(32)
    ));
    let profile = build_h264_fallback_profile(StreamProfile::office_true_color());
    assert_eq!(profile.preferred_codec, VideoCodecKind::H264);
    assert_eq!(profile.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(profile.color_depth, ColorDepth::Bit8);
    assert_eq!(
        profile.target_fps,
        StreamProfile::office_true_color().target_fps
    );
}

/// 回归测试：解码器稳定阻塞 HEVC 后，遥测任务应主动发出唯一 H.264 `UpdateProfile` 而不是只循环索要 IDR。
#[tokio::test]
async fn viewer_requests_bounded_h264_fallback_after_failed_codec_switch() {
    let runner = ViewerMediaRunner::spawn_lazy_with_rebuilder(
        true,
        8,
        None,
        Box::new(|_codec, _prefer_hw| {
            Err(AppError::Media(
                "simulated unavailable HEVC decoder".to_owned(),
            ))
        }),
    )
    .expect("spawn lazy runner");
    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    {
        let guard = runner_arc.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard.as_ref().expect("runner present");
        let flags = FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT);
        let header = nndesk_protocol::VideoFrameHeader::new(
            1,
            0,
            0,
            nndesk_protocol::WireVideoCodec::Hevc,
            flags,
            6,
        );
        let bytes = header.to_bytes().expect("encode frame header");
        let frame = EncodedFrame {
            header: nndesk_protocol::VideoFrameHeader::decode(&bytes).expect("decode frame header"),
            payload: vec![0, 0, 0, 1, 0x26, 0x01],
        };
        assert!(runner.try_submit_encoded(frame));
    }
    let failed_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let failed = runner_arc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(ViewerMediaRunner::failed_codec_switch);
        if failed == Some(VideoCodecKind::Hevc) {
            break;
        }
        assert!(
            Instant::now() < failed_deadline,
            "relay runner must record blocked HEVC codec switch"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let session = make_termination_test_session();
    let transport = Arc::new(RecordingTelemetryPeer::default());
    let active_negotiated = Arc::new(Mutex::new(codec_negotiation(VideoCodecKind::Hevc)));
    let cancel = CancellationToken::new();
    let generation = session.snapshot().generation;
    let task = spawn_telemetry_and_watchdog_task(TelemetryTaskArgs {
        session: Arc::clone(&session),
        transport: Arc::clone(&transport) as Arc<dyn PeerTransport>,
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated,
        hw_decoder: Arc::new(AtomicBool::new(false)),
        rx_bytes_counter: Arc::new(AtomicU64::new(0)),
        clock_sync: Arc::new(ClockSyncFilter::new()),
        encode_timing: Arc::new(EncodeTimingTracker::new()),
        last_decoded_activity_us: Arc::new(AtomicU64::new(0)),
        idr_dispatcher: IdrRequestDispatcher::new(),
        generation,
        cancel: cancel.clone(),
        first_frame_stop: CancellationToken::new(),
    });
    let send_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let sent = transport.sent();
        if !sent.is_empty() {
            assert_eq!(sent.len(), 1, "一个会话代次只能请求一次回退协商");
            let profile = sent
                .iter()
                .find_map(|message| match message {
                    ControlMessage::UpdateProfile(profile) => Some(profile.clone()),
                    _ => None,
                })
                .expect("出站控制消息必须为 UpdateProfile");
            assert_eq!(profile.preferred_codec, VideoCodecKind::H264);
            assert_eq!(profile.chroma, ChromaSubsampling::Yuv420);
            assert_eq!(profile.color_depth, ColorDepth::Bit8);
            assert!(
                !sent
                    .iter()
                    .any(|m| matches!(m, ControlMessage::RequestIdr { .. }))
            );
            break;
        }
        assert!(
            Instant::now() < send_deadline,
            "解码阻塞后必须主动发出 H.264 回退协商请求"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        transport
            .sent()
            .iter()
            .filter(|m| matches!(m, ControlMessage::UpdateProfile(_)))
            .count(),
        1,
        "跨遥测周期不得重复发送 H.264 回退请求"
    );
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    let runner_to_stop = runner_arc.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(mut runner) = runner_to_stop {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ));
        })
        .await;
    }
}

/// 仅用于验证旧副屏解码器是否被替换的硬件 H.264 桩解码器。
struct HardwareH264StubDecoder;

impl VideoDecoder for HardwareH264StubDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        Ok(Some(DecodedFrame {
            frame_seq: frame.header.frame_seq,
            capture_timestamp_us: 0,
            decode_time_us: 0,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        }))
    }

    fn flush(&mut self) {}
}

/// 回归测试：关闭硬解偏好时，活跃副屏 H.264 硬件解码器必须被按软件偏好重建，不得继续钉在硬件路径。
#[tokio::test]
async fn disabling_hardware_decode_rebuilds_active_secondary_decoders() {
    let old_runner = ViewerMediaRunner::spawn(Box::new(HardwareH264StubDecoder), 8, None)
        .expect("spawn hardware stub runner");
    assert!(old_runner.try_submit_encoded(test_encoded_frame(1)));
    let decode_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let stats = old_runner.stats();
        if stats.decoded_frames > 0 {
            assert!(stats.decoder_hardware);
            assert!(stats.prefer_hardware);
            break;
        }
        assert!(
            Instant::now() < decode_deadline,
            "stub runner should decode"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let secondary_decoders = Arc::new(Mutex::new(HashMap::from([(1u16, old_runner)])));
    let session = make_termination_test_session();
    let transport: Arc<dyn PeerTransport> = Arc::new(RecordingTelemetryPeer::default());
    let runner_arc = Arc::new(Mutex::new(None));
    let active_negotiated = Arc::new(Mutex::new(codec_negotiation(VideoCodecKind::H264)));
    let cancel = CancellationToken::new();
    let generation = session.snapshot().generation;
    let termination = Arc::new(ViewerTerminationCoordinator::new(
        Arc::clone(&session),
        generation,
        Arc::clone(&runner_arc),
        Arc::clone(&secondary_decoders),
        cancel.clone(),
    ));
    let args = super::control::ViewerControlRxArgs {
        session,
        transport,
        runner_arc,
        active_negotiated,
        hw_decoder: Arc::new(AtomicBool::new(true)),
        last_applied_prefer_hw: Arc::new(AtomicBool::new(true)),
        secondary_decoders: Arc::clone(&secondary_decoders),
        reset_recovery_gate: Arc::new(AtomicBool::new(false)),
        clock_sync: Arc::new(ClockSyncFilter::new()),
        idr_dispatcher: IdrRequestDispatcher::new(),
        generation,
        cancel,
        termination,
    };
    super::control::rebuild_secondary_decoders(&args, false).await;
    let stats = {
        let map = secondary_decoders.lock().unwrap_or_else(|p| p.into_inner());
        map.get(&1).expect("secondary runner present").stats()
    };
    assert!(!stats.prefer_hardware, "新副屏解码器必须安装软解偏好");
    assert!(!stats.decoder_hardware, "重建后不得残留旧硬件解码加速状态");
    let runners: Vec<ViewerMediaRunner> = secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, runner)| runner)
        .collect();
    for mut runner in runners {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ));
        })
        .await;
    }
}

/// 回归测试：手动重连在强制中继不可用等早期失败（阶段/代次尚未推进）时必须把错误透传到桥接错误槽，
/// 供 UI 清除「重新连接」加载态并展示可读错误，绝不永久停留在转圈状态。
#[tokio::test]
async fn manual_reconnect_early_failure_surfaces_error_through_bridge() {
    use nndesk_ui::SessionCommandBridge as _;

    let session = make_termination_test_session();
    session.force_relay.store(true, Ordering::Release);
    let bridge = crate::session_bridge::DesktopSessionBridge::new(Arc::clone(&session));
    bridge.reconnect().expect("manual reconnect dispatch");

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(error) = bridge.take_reconnect_error() {
            assert!(
                error.contains(crate::viewer_force_relay::FORCE_RELAY_UNAVAILABLE_REASON),
                "早期重连失败必须回传可读中继不可用原因: {error}"
            );
            assert!(
                bridge.take_reconnect_error().is_none(),
                "错误槽必须一次性消费，避免后续轮询重复弹错"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "早期重连失败必须及时唤醒 UI 并回传错误"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 回归测试：视频接收事件正常返回不触发终止，意外 EOF 与传输错误必须归类为可上报原因而非静默 None。
#[test]
fn video_stream_termination_reason_surfaces_unexpected_eof_and_transport_errors() {
    assert!(
        video_stream_termination_reason(&Ok(Some(VideoRecvEvent::StreamReset {
            display_id: Some(0),
        })))
        .is_none()
    );
    let eof_reason = video_stream_termination_reason(&Ok::<Option<VideoRecvEvent>, AppError>(None))
        .expect("EOF must not be collapsed into silent success");
    assert_eq!(
        eof_reason,
        "The remote stopped sending video; the connection was interrupted"
    );
    let err_reason = video_stream_termination_reason(&Err::<Option<VideoRecvEvent>, AppError>(
        AppError::Transport("video transport closed".to_owned()),
    ))
    .expect("transport error must surface a reason");
    assert!(err_reason.starts_with("Failed to receive the remote video: "));
    assert!(err_reason.contains("video transport closed"));
}

/// 测试用最小传输端点：本测试只构造会话状态，不真正拨号或接受连接。
struct TerminationTestEndpoint {
    local_id: nndesk_domain::EndpointIdentity,
}

#[async_trait::async_trait]
impl nndesk_application::ports::transport::TransportEndpoint for TerminationTestEndpoint {
    fn local_endpoint_id(&self) -> nndesk_domain::EndpointIdentity {
        self.local_id.clone()
    }

    async fn apply_relay_policy(
        &self,
        _policy: nndesk_application::ports::transport::RelayPolicy,
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        _target: nndesk_application::ports::transport::PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn nndesk_application::ports::transport::PeerTransport>, AppError> {
        Err(AppError::Transport("unused test endpoint".to_owned()))
    }

    async fn accept(
        &self,
    ) -> Result<Box<dyn nndesk_application::ports::transport::PeerTransport>, AppError> {
        Err(AppError::Transport("unused test endpoint".to_owned()))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造仅用于终止协调测试的空闲主控端会话（不拨号、不启动真实网络与解码线程）。
fn make_termination_test_session() -> Arc<LiveViewerSession> {
    let local_id = nndesk_domain::EndpointIdentity::parse("nnd1local00010").expect("local id");
    let target_id = nndesk_domain::EndpointIdentity::parse("nnd1peera00010").expect("peer id");
    let endpoint = Arc::new(TerminationTestEndpoint {
        local_id: local_id.clone(),
    });
    LiveViewerSession::create(crate::viewer_session::ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint,
        request: nndesk_application::ViewerConnectRequest {
            target: nndesk_application::ports::transport::PeerAddress::from_endpoint(target_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: nndesk_domain::StreamProfile::balanced(),
            auth_method: nndesk_application::AuthMethod::TemporaryPin,
            credential: Vec::new(),
            capabilities: nndesk_protocol::CodecCapabilities::baseline(),
            client_name: "issue24-test".to_owned(),
            client_os: nndesk_domain::DeviceOs::Windows,
        },
        file_transfer: Arc::new(nndesk_application::FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: std::env::temp_dir(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create idle viewer session")
}

/// 构造测试用终止协调器（空解码器句柄）。
fn make_test_termination_coordinator(
    session: &Arc<LiveViewerSession>,
    cancel: CancellationToken,
) -> Arc<ViewerTerminationCoordinator> {
    Arc::new(ViewerTerminationCoordinator::new(
        Arc::clone(session),
        session.snapshot().generation,
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        cancel,
    ))
}

/// 回归测试：视频流意外 EOF 收尾必须将会话快照切入 `Failed` 并携带首发错误原因，且后到断开原因不得覆写。
#[tokio::test]
async fn unexpected_video_eof_notifies_orchestrator_and_surfaces_failure_reason() {
    let session = make_termination_test_session();
    let initial = session.snapshot();
    let runner_arc = Arc::new(Mutex::new(None));
    let secondary_decoders = Arc::new(Mutex::new(HashMap::new()));
    let cancel = CancellationToken::new();
    let reason = video_stream_termination_reason(&Ok::<Option<VideoRecvEvent>, AppError>(None))
        .expect("EOF reason");
    let coordinator = ViewerTerminationCoordinator::new(
        Arc::clone(&session),
        initial.generation,
        Arc::clone(&runner_arc),
        Arc::clone(&secondary_decoders),
        cancel.clone(),
    );
    let closed = coordinator
        .finish_remote_termination(reason)
        .await
        .expect("EOF termination must close and report the session");
    assert_eq!(closed.phase, nndesk_domain::SessionPhase::Closed);
    assert!(cancel.is_cancelled());
    let failed = session.snapshot();
    assert_eq!(failed.phase, nndesk_domain::SessionPhase::Failed);
    assert!(
        failed.last_error.as_deref()
            == Some("The remote stopped sending video; the connection was interrupted"),
        "unexpected video EOF must surface readable last_error: {:?}",
        failed.last_error
    );

    // 同代次后到原因不得覆写首发 EOF 根因：登记函数必须明确返回 false，重复收尾仍返回终态快照。
    assert!(
        !session.record_remote_failure_once(closed.generation, "同代次后到原因".to_owned()),
        "同代次已登记首发错误后不得再次覆盖"
    );
    let duplicate_coordinator = ViewerTerminationCoordinator::new(
        Arc::clone(&session),
        closed.generation,
        Arc::clone(&runner_arc),
        Arc::clone(&secondary_decoders),
        CancellationToken::new(),
    );
    let second_closed = duplicate_coordinator
        .finish_remote_termination("后到控制流原因".to_owned())
        .await
        .expect("同代次重复收尾仍应返回当前终态快照");
    assert_eq!(second_closed.phase, nndesk_domain::SessionPhase::Closed);
    let still = session.snapshot();
    assert_eq!(still.phase, nndesk_domain::SessionPhase::Failed);
    assert!(
        still.last_error.as_deref().is_some_and(|e| e
            == "The remote stopped sending video; the connection was interrupted"
            && !e.contains("后到控制流原因")),
        "first failure reason must be preserved: {:?}",
        still.last_error
    );
}

/// 回归测试：会话取消令牌触发时必须立即退出首帧 IDR 周期重试任务，不再补发请求。
#[tokio::test]
async fn first_frame_idr_retry_stops_when_session_cancel_token_cancels() {
    let runner = ViewerMediaRunner::spawn(Box::new(ImmediateFrameDecoder), 8, None)
        .expect("spawn viewer media runner");
    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    let cancel = CancellationToken::new();
    let first_frame_stop = CancellationToken::new();
    let (request_tx, mut request_rx) = tokio::sync::mpsc::channel::<()>(16);
    let retry_task = tokio::spawn(run_first_frame_idr_retry_loop(
        Arc::clone(&runner_arc),
        cancel.clone(),
        first_frame_stop,
        |attempt| Duration::from_millis(u64::from(attempt.min(50))),
        move || {
            let _ = request_tx.try_send(());
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), request_rx.recv())
        .await
        .expect("等待首个周期请求超时")
        .expect("请求通道关闭");
    cancel.cancel();
    tokio::time::timeout(Duration::from_millis(250), retry_task)
        .await
        .expect("会话取消后重试任务必须立即退出")
        .expect("重试任务异常结束");
    while request_rx.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        request_rx.try_recv().is_err(),
        "会话取消后不得继续补发 RequestIdr"
    );
    let runner_to_stop = runner_arc.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(mut runner) = runner_to_stop {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ));
        })
        .await;
    }
}

/// 回归测试：用户主动关闭或本地取消绝不把视频 EOF 登记成远端失败卡片。
#[tokio::test]
async fn local_disconnect_never_records_video_eof_failure() {
    let session = make_termination_test_session();
    session.closed_by_user.store(true, Ordering::Release);
    let coordinator = make_test_termination_coordinator(&session, CancellationToken::new());
    assert!(
        coordinator
            .handle_video_stream_end(Ok(None))
            .await
            .is_none(),
        "closed_by_user 为真时视频 EOF 不得触发收尾"
    );
    assert!(
        session
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none(),
        "用户主动关闭不得登记 remote_failure"
    );

    let session = make_termination_test_session();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let coordinator = make_test_termination_coordinator(&session, cancel);
    assert!(
        coordinator
            .handle_video_stream_end(Err(AppError::Transport("本地取消".to_owned())))
            .await
            .is_none(),
        "会话取消后视频流错误不得触发收尾"
    );
    assert!(
        session
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none(),
        "本地取消不得登记 remote_failure"
    );
}

/// 回归测试：服务托管切换期间视频 EOF 必须进入非破坏自动重连，绝不写入全屏失败卡。
#[tokio::test]
async fn service_takeover_auto_reconnect_survives_concurrent_video_eof() {
    let session = make_termination_test_session();
    let coordinator = make_test_termination_coordinator(&session, CancellationToken::new());
    coordinator.mark_service_takeover_auto_reconnect();
    let closed = coordinator
        .handle_video_stream_end(Ok(None))
        .await
        .expect("视频 EOF 应收尾关闭旧连接");
    assert_eq!(closed.phase, nndesk_domain::SessionPhase::Closed);
    assert!(
        session
            .service_takeover_reconnecting
            .load(Ordering::Acquire),
        "服务托管切换必须进入 Reconnecting 过渡态"
    );
    assert!(
        session.auto_reconnect_in_flight.load(Ordering::Acquire),
        "服务托管切换必须启动单飞自动重连"
    );
    assert!(
        session
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none(),
        "服务托管切换不得写入 remote_failure 失败卡"
    );
    session.closed_by_user.store(true, Ordering::Release);
}

/// 回归测试：视频 EOF 与控制流显式关闭竞争时，短暂收敛窗口必须让控制流原因胜出。
#[tokio::test]
async fn control_closing_reason_takes_priority_over_concurrent_video_eof() {
    let session = make_termination_test_session();
    let coordinator = make_test_termination_coordinator(&session, CancellationToken::new());
    let video_coordinator = Arc::clone(&coordinator);
    let video_task =
        tokio::spawn(async move { video_coordinator.handle_video_stream_end(Ok(None)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let control_closed = coordinator
        .handle_control_termination("远端明确关闭原因".to_owned())
        .await;
    let video_closed = video_task.await.expect("视频终止任务应正常结束");
    assert!(
        control_closed.is_some() || video_closed.is_some(),
        "竞争终止必须且只能执行一次统一收尾"
    );
    let failed = session.snapshot();
    assert_eq!(failed.phase, nndesk_domain::SessionPhase::Failed);
    let last_error = failed.last_error.as_deref().unwrap_or_default();
    assert!(
        last_error.contains("远端明确关闭原因"),
        "控制流显式关闭原因应优先于视频 EOF: {last_error}"
    );
    assert!(
        !last_error.contains("The remote stopped sending video"),
        "控制流原因胜出时不得混入泛化视频断开原因: {last_error}"
    );
}
