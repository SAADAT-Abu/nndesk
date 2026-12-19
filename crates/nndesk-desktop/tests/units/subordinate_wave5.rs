//! 桌面被控端 Wave 5 副屏注册屏障与权威主屏份额回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, DefaultHostAuthVerifier, FileTransferService,
    HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator, RemotePowerAction,
    ShutdownDeadline,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
            PixelFormat, ScreenCapturer, VideoEncoder,
        },
        system::HostPowerControlPort,
        transport::VideoSendBackpressureToken,
    },
};
use nndesk_domain::{
    AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, StreamProfile, VideoCodecKind,
};
use nndesk_media::{
    CodecBackendKind, EffectiveVideoFormat, EncoderBackendChoice, EncoderFailureKind,
    EncoderSelectionOverride, EncoderSelectionRequest, HostEncoderFailure, HostMediaConfig,
    HostMediaRunner, plan_encoder_candidates,
};
use nndesk_transport::{
    EndpointConfig, IrohPeerTransport, IrohTransportEndpoint, PeerTransport, TransportEndpoint,
};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{
    NoopInputInjector, PendingSubordinateSync, SubordinateDisplayMap, SubordinateEntry,
    SubordinateRecoveryRuntime, SubordinateRuntimeHook, SubscribeDisplayRequest,
    SyncSubordinatesRequest, stop_entry,
};
use crate::host_service::HostRuntimeDeps;

/// 不执行任何真实系统副作用的电源端口，仅满足测试依赖装配。
struct NoopPowerControl;

impl HostPowerControlPort for NoopPowerControl {
    /// 返回空能力集，测试不会触发系统控制。
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    /// 忽略电源动作，避免测试影响真实主机。
    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略隐私屏切换，避免测试改变真实桌面。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略输入锁定，避免测试锁定真实键鼠。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略静音切换，避免测试改变真实音频设备。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }
}

/// 提供固定 BGRA 运动帧的最小采集器，避免 Wave 5 测试依赖真实显示设备。
struct Wave5Capturer {
    calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
}

impl ScreenCapturer for Wave5Capturer {
    /// 返回一个虚拟显示器，满足真实 runner 的启动拓扑查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏命令而不访问真实显示设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 计数并返回固定尺寸帧，暂停断言可直接比较采集调用是否停止增长。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (width, height) = *self.dimensions.lock().unwrap_or_else(|p| p.into_inner());
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![96; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 可控阻塞的采集器，用于把有界命令队列填满并注入临时重配失败。
struct BlockingCapturer {
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    sent_frame: bool,
    /// 旧 runner 回收时由析构置位，供替换回归确认采集线程已经退出。
    dropped: Arc<AtomicBool>,
}

/// 析构时也释放阻塞采集器，避免断言失败后测试进程挂在采集线程上。
struct ReleaseCaptureOnDrop(Arc<AtomicBool>);

impl Drop for ReleaseCaptureOnDrop {
    /// 无论测试成功或 panic 都放行采集线程，保证清理路径可完成。
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Drop for BlockingCapturer {
    /// 在采集器随旧 runner 回收而析构时置位，避免仅凭 release 标志误判线程已经退出。
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl ScreenCapturer for BlockingCapturer {
    /// 返回初始显示器，满足 runner 启动查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏而不访问真实设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 进入采集后阻塞至测试显式放行；放行后先返回真实 1280×720 帧，避免合成占位帧污染尺寸断言。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.entered.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        if self.sent_frame {
            return Ok(CaptureOutcome::Unchanged);
        }
        self.sent_frame = true;
        let width = 1_280;
        let height = 720;
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 1,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![96; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 输出完整参数集与 IDR 的测试编码器，并记录候选初始配置及每次真实热重配。
struct Wave5Encoder {
    codec: VideoCodecKind,
    hardware: bool,
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
}

/// 向测试码流追加一个 Annex-B NAL，避免各编码分支重复拼接起始码。
fn push_test_nal(out: &mut Vec<u8>, body: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(body);
}

impl VideoEncoder for Wave5Encoder {
    /// 如实返回候选要求的编码标准，通过 selection 的类型一致性检查。
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// 如实返回候选要求的软硬件属性，不虚报硬件加速。
    fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// 记录真实媒体线程收到的配置，供暂停同步与恢复断言使用。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(cfg.clone());
        Ok(())
    }

    /// 返回最近记录配置，让 selection 使用测试候选的权威色彩与分辨率。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        self.configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last()
            .cloned()
    }

    /// 将下一帧标记为 IDR，满足 runner 的恢复语义。
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    /// 输出含完整参数集的 H.264/HEVC 访问单元，满足真实 runner 的首帧验证。
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe_pending;
        self.keyframe_pending = false;
        out.clear();
        match (self.codec, is_keyframe) {
            (VideoCodecKind::H264, true) => {
                push_test_nal(out, &[0x67, 0x42]);
                push_test_nal(out, &[0x68, 0xce]);
                push_test_nal(out, &[0x65, 0x88]);
            }
            (VideoCodecKind::Hevc, true) => {
                push_test_nal(out, &[0x40, 0x01]);
                push_test_nal(out, &[0x42, 0x01]);
                push_test_nal(out, &[0x44, 0x01]);
                push_test_nal(out, &[0x26, 0x01]);
            }
            (VideoCodecKind::H264, false) => push_test_nal(out, &[0x41, 0x9a]),
            (VideoCodecKind::Hevc, false) => push_test_nal(out, &[0x02, 0x01]),
            _ => {
                return Err(AppError::Media(
                    "Wave 5 测试编码器仅支持 H.264 与 HEVC".to_owned(),
                ));
            }
        }
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 为恢复测试包装真实测试编码器，集中提供候选析构通知。
struct ControlledEncoder {
    inner: Wave5Encoder,
    drop_notify: Option<Arc<Notify>>,
}

impl VideoEncoder for ControlledEncoder {
    /// 转发真实测试编码标准。
    fn kind(&self) -> VideoCodecKind {
        self.inner.kind()
    }

    /// 转发真实软硬件属性。
    fn is_hardware(&self) -> bool {
        self.inner.is_hardware()
    }

    /// 复用真实配置记录，恢复事件改由独立 watch 通道确定性发送。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.inner.reconfigure(cfg)
    }

    /// 转发协商配置供 selection 校验。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        self.inner.negotiated_config()
    }

    /// 转发 IDR 请求。
    fn request_keyframe(&mut self) {
        self.inner.request_keyframe();
    }

    /// 转发真实测试编码输出。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        self.inner.encode(frame, out)
    }
}

impl Drop for ControlledEncoder {
    /// 候选销毁时发出确定性通知，供过期任务回归替代固定 sleep。
    fn drop(&mut self) {
        if let Some(notify) = &self.drop_notify {
            notify.notify_one();
        }
    }
}

/// 使用指定的 trait 对象采集器和编码器启动真实 runner，支持阻塞队列故障注入。
fn spawn_boxed_runner(
    capturer: Box<dyn ScreenCapturer>,
    encoder: Wave5Encoder,
    display_id: u16,
) -> HostMediaRunner {
    spawn_dynamic_runner(capturer, Box::new(encoder), display_id)
}

/// 启动任意测试编码器实现，恢复夹具可在此注入受控故障与析构通知。
fn spawn_dynamic_runner(
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    display_id: u16,
) -> HostMediaRunner {
    HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            initial_display_id: display_id,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动 Wave 5 测试媒体运行器")
}

/// 使用指定采集器和编码器启动真实 runner，供暂停同步测试注入共享观测状态。
fn spawn_test_runner(
    capturer: Wave5Capturer,
    encoder: Wave5Encoder,
    display_id: u16,
) -> HostMediaRunner {
    spawn_boxed_runner(Box::new(capturer), encoder, display_id)
}

/// 启动默认 H.264 软编 runner，保持既有注册屏障测试的简洁构造。
fn spawn_runner(display_id: u16) -> HostMediaRunner {
    spawn_test_runner(
        Wave5Capturer {
            calls: Arc::new(AtomicUsize::new(0)),
            dimensions: Arc::new(Mutex::new((64, 64))),
        },
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        display_id,
    )
}

/// 构造固定连接总量配置，主屏份额断言只关注计划算法结果。
fn test_config(bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        width: 1_920,
        height: 1_080,
        target_fps: 60,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// 构造默认 H.264 软编且不含后台任务的测试 entry；bridge 句柄仍由测试自己持有。
fn test_entry(
    runner: HostMediaRunner,
    generation: u64,
    cancel: CancellationToken,
) -> SubordinateEntry {
    test_entry_with_config(
        runner,
        generation,
        cancel,
        VideoCodecKind::H264,
        false,
        test_config(300),
    )
}

/// 按指定初始 Codec/HW/配置构造 entry，供暂停同步回归设置真实的旧参数基线。
fn test_entry_with_config(
    runner: HostMediaRunner,
    generation: u64,
    cancel: CancellationToken,
    codec: VideoCodecKind,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
) -> SubordinateEntry {
    let mut effective = EffectiveVideoFormat::baseline_for(codec, &enc_cfg);
    effective.hw_accelerated = prefer_hw;
    SubordinateEntry {
        runner,
        requested_codec: codec,
        requested_chroma: enc_cfg.chroma,
        requested_color_depth: enc_cfg.color_depth,
        codec,
        effective,
        prefer_hw,
        enc_cfg,
        pending_sync: None,
        generation,
        config_generation: 1,
        active_rebuild_owner: None,
        rebuild_retry_in_flight: false,
        next_rebuild_retry_at: None,
        rebuild_retry_attempts: 0,
        peer_caps: CodecCapabilities::default(),
        displays: Vec::new(),
        cancel,
        tasks: Vec::new(),
    }
}

/// 构造带 300 kbps 连接总量的空副屏映射。
fn test_map() -> SubordinateDisplayMap {
    SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(test_config(300))),
    )
}

/// 保存回环连接两端，防止测试期间 endpoint 或对端 peer 提前滴落导致桥接错误。
struct LoopbackPeers {
    host_endpoint: Arc<IrohTransportEndpoint>,
    viewer_endpoint: Arc<IrohTransportEndpoint>,
    host: Arc<IrohPeerTransport>,
    viewer: Arc<IrohPeerTransport>,
}

impl LoopbackPeers {
    /// 优雅关闭真实 peer 和 endpoint，避免注册屏障测试泄漏后台传输任务。
    async fn close(&self) {
        let _ = self
            .host
            .close("wave5 test", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer
            .close("wave5 test", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .host_endpoint
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer_endpoint
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
    }
}

/// 通过公开 transport API 建立一对真实回环 peer，不增加任何直接依赖。
async fn loopback_peers() -> LoopbackPeers {
    let host_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("绑定 Wave 5 host endpoint"),
    );
    let viewer_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("绑定 Wave 5 viewer endpoint"),
    );
    let target = host_endpoint
        .local_peer_address()
        .expect("读取 Wave 5 host 地址");
    let (host, viewer) = tokio::join!(
        host_endpoint.accept_peer(),
        viewer_endpoint.connect_peer(target, Instant::now() + Duration::from_secs(5))
    );
    LoopbackPeers {
        host_endpoint,
        viewer_endpoint,
        host: Arc::new(host.expect("接受 Wave 5 回环连接")),
        viewer: Arc::new(viewer.expect("发起 Wave 5 回环连接")),
    }
}

/// 在异步测试外执行阻塞式 runner 关闭，并明确暴露停止失败而非吞错。
async fn stop_runner(mut runner: HostMediaRunner) {
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    tokio::task::spawn_blocking(move || {
        runner
            .shutdown(deadline)
            .expect("停止 Wave 5 测试媒体运行器");
    })
    .await
    .expect("Wave 5 停止任务不应 panic");
}

/// 等待 bridge 在限定时间内干净退出，超时或 panic 都直接使回归测试失败。
async fn await_bridge(bridge: JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge 未在期限内退出")
        .expect("bridge 不应 panic");
}

/// 五屏总量 300 kbps 必须按权威 plan 得到 75 kbps，而非旧缓存或地板反推的 60 kbps。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn primary_config_uses_authoritative_plan_for_five_displays() {
    let map = test_map();
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        for display_id in 1..=4u16 {
            entries.insert(
                display_id,
                test_entry(
                    spawn_runner(display_id),
                    u64::from(display_id),
                    CancellationToken::new(),
                ),
            );
        }
    }

    let configured = map.primary_config(test_config(300));
    assert_eq!(configured.bitrate_kbps, 75);
    assert_eq!(configured.target_fps, 60);

    let entries: Vec<_> = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, entry)| entry)
        .collect();
    for entry in entries {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
}

/// bridge 在 entry 提交前必须稳定等待；延迟插入匹配 generation 并发送 true 后才允许转发。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_bridge_waits_for_delayed_registration() {
    let peers = loopback_peers().await;
    let map = test_map();
    let display_id = 7;
    let generation = 42;
    let cancel = CancellationToken::new();
    let runner = spawn_runner(display_id);
    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let bridge = map.spawn_entry_bridge(
        display_id,
        generation,
        &runner,
        Arc::clone(&peers.host),
        cancel.clone(),
        reg_rx,
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !bridge.is_finished(),
        "entry 尚未提交时 bridge 不得提前检查 generation 并退出"
    );
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(display_id, test_entry(runner, generation, cancel.clone()));
    }
    reg_tx
        .send(true)
        .expect("已提交 entry 的 bridge 应仍在等待注册结果");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !bridge.is_finished(),
        "注册成功且 generation 匹配后 bridge 应继续转发"
    );

    cancel.cancel();
    let entry = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&display_id);
    if let Some(entry) = entry {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
    await_bridge(bridge).await;
    peers.close().await;
}

/// 注册拒绝、发送端断连和取消都必须结束等待；任何一种都不得让未注册 bridge 留存。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_bridge_exits_on_rejection_disconnect_and_cancellation() {
    #[derive(Clone, Copy, Debug)]
    enum RegistrationEnd {
        Reject,
        Disconnect,
        Cancel,
    }

    let peers = loopback_peers().await;
    for end in [
        RegistrationEnd::Reject,
        RegistrationEnd::Disconnect,
        RegistrationEnd::Cancel,
    ] {
        let map = test_map();
        let cancel = CancellationToken::new();
        let runner = spawn_runner(7);
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge = map.spawn_entry_bridge(
            7,
            42,
            &runner,
            Arc::clone(&peers.host),
            cancel.clone(),
            reg_rx,
        );
        tokio::time::sleep(Duration::from_millis(75)).await;
        assert!(!bridge.is_finished(), "{end:?} 前 bridge 应仍在等待");

        match end {
            RegistrationEnd::Reject => {
                reg_tx.send(false).expect("拒绝时 bridge 应仍在等待");
            }
            RegistrationEnd::Disconnect => drop(reg_tx),
            RegistrationEnd::Cancel => cancel.cancel(),
        }
        await_bridge(bridge).await;
        cancel.cancel();
        stop_runner(runner).await;
    }
    peers.close().await;
}

/// paused bridge 必须消费并丢弃残留编码帧，恢复后才允许新 IDR 进入 WebRTC/Iroh 分流。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_bridge_drains_residual_frames_without_publishing() {
    let peers = loopback_peers().await;
    let map = test_map();
    let display_id = 7;
    let generation = 42;
    let cancel = CancellationToken::new();
    let runner = spawn_runner(display_id);
    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出启动帧");
    tokio::time::sleep(Duration::from_millis(50)).await;
    runner.set_budget_paused(true);
    assert!(
        !runner.encoded_receiver().is_empty(),
        "测试前置条件：paused 前必须积累残留编码帧"
    );

    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let bridge = map.spawn_entry_bridge(
        display_id,
        generation,
        &runner,
        Arc::clone(&peers.host),
        cancel.clone(),
        reg_rx,
    );
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(display_id, test_entry(runner, generation, cancel.clone()));
    }
    reg_tx.send(true).expect("bridge 应等待注册结果");
    wait_for_condition("paused bridge 未排空残留队列", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| entry.runner.encoded_receiver().is_empty())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        map.wire_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_none(),
        "暂停残留帧不得进入发送分流或推进 wire_seq"
    );

    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .get(&display_id)
            .expect("恢复副屏应保留")
            .runner
            .set_budget_paused(false);
    }
    wait_for_condition("恢复后 bridge 未转发新帧", || {
        map.wire_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&display_id)
    })
    .await;

    cancel.cancel();
    let entry = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&display_id);
    if let Some(entry) = entry {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
    await_bridge(bridge).await;
    peers.close().await;
}

/// 构造测试显示器描述，统一提供同步请求和编排器初始拓扑使用的字段。
fn test_descriptor(id: u16, width: u32, height: u32) -> nndesk_protocol::DisplayDescriptor {
    nndesk_protocol::DisplayDescriptor {
        id,
        name: format!("display-{id}"),
        model_name: None,
        width,
        height,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: id == 0,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 构造不承担真实会话的编排器，仅满足 HostRuntimeDeps 的依赖类型要求。
fn test_orchestrator() -> Arc<HostSessionOrchestrator> {
    let config = HostSessionConfig {
        host_name: "wave6-test".to_owned(),
        host_os: DeviceOs::Windows,
        capabilities: CodecCapabilities::default(),
        displays: vec![test_descriptor(0, 1_920, 1_080)],
        default_profile: StreamProfile::balanced(),
    };
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("构造 Wave 6 测试编排器"),
    )
}

/// 返回会记录真实配置的编码器覆盖，硬件属性与候选严格一致以通过 selection 校验。
fn recording_encoder_override(
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
) -> EncoderSelectionOverride {
    Arc::new(move |candidate| {
        let hardware = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if hardware {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        let encoder: Box<dyn VideoEncoder> = Box::new(Wave5Encoder {
            codec: candidate.codec,
            hardware,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        });
        Ok((backend, encoder))
    })
}

/// 控制重建失败、编解码候选阻塞、析构通知和候选次数。
#[derive(Clone)]
struct RebuildControl {
    fail_all: Arc<AtomicBool>,
    fail_after_block: Arc<AtomicBool>,
    block_hevc: Arc<AtomicBool>,
    hevc_entered: Arc<AtomicBool>,
    hevc_release: Arc<(Mutex<bool>, Condvar)>,
    block_h264: Arc<AtomicBool>,
    h264_entered: Arc<AtomicBool>,
    h264_release: Arc<(Mutex<bool>, Condvar)>,
    hevc_dropped: Arc<Notify>,
    h264_dropped: Arc<Notify>,
    /// 仅记录真正进入构造的候选配置，不混入初始 runner 的异步重配。
    candidate_configs: Arc<Mutex<Vec<EncoderConfig>>>,
    attempts: Arc<AtomicUsize>,
}

impl RebuildControl {
    /// 所有故障开关默认关闭，测试只启用当前场景需要的注入点。
    fn new() -> Self {
        Self {
            fail_all: Arc::new(AtomicBool::new(false)),
            fail_after_block: Arc::new(AtomicBool::new(false)),
            block_hevc: Arc::new(AtomicBool::new(false)),
            hevc_entered: Arc::new(AtomicBool::new(false)),
            hevc_release: Arc::new((Mutex::new(false), Condvar::new())),
            block_h264: Arc::new(AtomicBool::new(false)),
            h264_entered: Arc::new(AtomicBool::new(false)),
            h264_release: Arc::new((Mutex::new(false), Condvar::new())),
            hevc_dropped: Arc::new(Notify::new()),
            h264_dropped: Arc::new(Notify::new()),
            candidate_configs: Arc::new(Mutex::new(Vec::new())),
            attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 放行被阻塞的 HEVC 候选；重复调用幂等。
    fn release_hevc(&self) {
        let (lock, changed) = &*self.hevc_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }

    /// 放行被阻塞的 H264 候选；重复调用幂等。
    fn release_h264(&self) {
        let (lock, changed) = &*self.h264_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }

    /// 为下一次 H264 恢复重新武装阻塞点，确保测试等待真实候选进入。
    fn arm_h264(&self) {
        let (lock, _) = &*self.h264_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = false;
        self.h264_entered.store(false, Ordering::SeqCst);
        self.block_h264.store(true, Ordering::SeqCst);
    }
}

/// 析构兜底放行所有候选，避免断言失败后滞留 spawn_blocking 任务。
struct ReleaseHevcOnDrop(RebuildControl);

impl Drop for ReleaseHevcOnDrop {
    /// 无论测试结果如何都唤醒两个编解码注入点。
    fn drop(&mut self) {
        self.0.release_hevc();
        self.0.release_h264();
    }
}

/// 在真实 selection 前注入失败或阻塞，并为候选析构提供确定性通知。
fn controlled_encoder_override(
    control: &RebuildControl,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
) -> EncoderSelectionOverride {
    let control = control.clone();
    Arc::new(move |candidate| {
        control.attempts.fetch_add(1, Ordering::SeqCst);
        if control.fail_all.load(Ordering::SeqCst) {
            return Err(AppError::Media("注入的重建资源故障".to_owned()));
        }
        if candidate.codec == VideoCodecKind::Hevc && control.block_hevc.load(Ordering::SeqCst) {
            control.hevc_entered.store(true, Ordering::SeqCst);
            let (lock, changed) = &*control.hevc_release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = changed.wait(released).unwrap_or_else(|p| p.into_inner());
            }
        }
        if candidate.codec == VideoCodecKind::H264 && control.block_h264.load(Ordering::SeqCst) {
            control.h264_entered.store(true, Ordering::SeqCst);
            let (lock, changed) = &*control.h264_release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = changed.wait(released).unwrap_or_else(|p| p.into_inner());
            }
        }
        if control.fail_after_block.load(Ordering::SeqCst) {
            return Err(AppError::Media("阻塞后注入的重建资源故障".to_owned()));
        }
        let hardware = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if hardware {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        let drop_notify = match candidate.codec {
            VideoCodecKind::Hevc => Some(Arc::clone(&control.hevc_dropped)),
            VideoCodecKind::H264 => Some(Arc::clone(&control.h264_dropped)),
            VideoCodecKind::Av1 => None,
        };
        let encoder = ControlledEncoder {
            inner: Wave5Encoder {
                codec: candidate.codec,
                hardware,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::clone(&configurations),
            },
            drop_notify,
        };
        Ok((backend, Box::new(encoder)))
    })
}

/// 装配不访问真实设备的 desktop 依赖，仅保留真实 runner、选择器和同步调用链。
fn desktop_deps(
    peers: &LoopbackPeers,
    capture_calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
    encoder_override: EncoderSelectionOverride,
) -> HostRuntimeDeps {
    let download_dir = std::env::temp_dir();
    let resolver_dir = download_dir.clone();
    HostRuntimeDeps {
        endpoint: Arc::clone(&peers.host_endpoint),
        orchestrator: test_orchestrator(),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(NoopPowerControl),
        audio_endpoint: None,
        terminal_port: None,
        sleep_inhibitor: None,
        displays: vec![DisplayInfo::default()],
        download_dir,
        download_dir_resolver: Arc::new(move || resolver_dir.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(false)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(move |_, _| {
            Ok(Box::new(Wave5Capturer {
                calls: Arc::clone(&capture_calls),
                dimensions: Arc::clone(&dimensions),
            }))
        }),
        injector_builder: Arc::new(|_| Ok(Box::new(NoopInputInjector))),
        on_sessions_changed: None,
        encoder_override: Some(encoder_override),
    }
}

/// 轮询任意异步状态直到条件成立，超时附带场景说明，避免测试只依赖固定 sleep。
async fn wait_for_condition(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < deadline, "{description}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 读取目标屏幕的下一待写 `wire_seq`；尚未转发时返回 0，供替换前后比较真实桥接进度。
fn current_wire_seq(map: &SubordinateDisplayMap, display_id: u16) -> u64 {
    map.wire_seqs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .copied()
        .unwrap_or(0)
}

/// 将原生产测试字段收口为测试侧状态，具体句柄由需要断言的用例直接持有。
#[derive(Default)]
struct TestSubordinateHook {
    recovery_claim_calls: Arc<AtomicUsize>,
    media_config_log: Arc<Mutex<Vec<HostMediaConfig>>>,
    recovery_backoff_started: Arc<Notify>,
    recovery_backoff_release: Arc<Notify>,
    recovery_backoff_manual: Arc<AtomicBool>,
}

impl TestSubordinateHook {
    /// 返回已记录的真实媒体配置，供四入口背压绑定回归检查。
    fn media_config_log(&self) -> Vec<HostMediaConfig> {
        self.media_config_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 返回恢复裁决次数，供版本递进回归排除 Busy 忙循环。
    fn recovery_claim_calls(&self) -> usize {
        self.recovery_claim_calls.load(Ordering::SeqCst)
    }
}

impl SubordinateRuntimeHook for TestSubordinateHook {
    /// 在测试侧记录配置，不在生产模块保留测试专用日志字段。
    fn on_media_config(&self, config: &HostMediaConfig) {
        self.media_config_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(config.clone());
    }

    /// 在测试侧累计裁决次数，保持原有版本消费断言不变。
    fn on_recovery_claim(&self) {
        self.recovery_claim_calls.fetch_add(1, Ordering::SeqCst);
    }

    /// 手动模式返回拥有 `Notify` 的 `'static` 等待；关闭时返回 `None` 以恢复真实退避。
    fn manual_backoff_wait(
        &self,
        _backoff: Duration,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
        if !self.recovery_backoff_manual.load(Ordering::SeqCst) {
            return None;
        }
        self.recovery_backoff_started.notify_one();
        let release = Arc::clone(&self.recovery_backoff_release);
        Some(Box::pin(async move {
            release.notified().await;
        }))
    }
}

/// 直接通过 `runtime_hook` 挂载测试实现，并返回具体句柄供断言读取，不增加生产 setter。
fn install_test_hook(map: &SubordinateDisplayMap) -> Arc<TestSubordinateHook> {
    let hook = Arc::new(TestSubordinateHook::default());
    let runtime_hook: Arc<dyn SubordinateRuntimeHook> = hook.clone();
    *map.runtime_hook.lock().unwrap_or_else(|p| p.into_inner()) = Some(runtime_hook);
    hook
}

/// 等待测试手动模式下的真实 watcher 进入退避 select，避免用固定 sleep 猜测状态。
async fn wait_for_manual_backoff(hook: &TestSubordinateHook) {
    tokio::time::timeout(
        Duration::from_secs(2),
        hook.recovery_backoff_started.notified(),
    )
    .await
    .expect("watcher 未进入手动退避等待");
}

/// 在 runner、bridge 和发送任务全部停止后，确定性验证四份配置的目标屏幕状态传播与跨屏隔离。
/// 调用方必须先清理生产方，避免真实 `report_lag()` 与这里的 token 写入形成竞态。
fn assert_media_configs_bind_backpressure(
    configs: &[HostMediaConfig],
    display_id: u16,
    target_token: &VideoSendBackpressureToken,
    other_token: &VideoSendBackpressureToken,
) {
    assert_eq!(configs.len(), 4);
    assert!(
        configs.iter().all(|config| {
            config.initial_display_id == display_id && config.backpressure_hook.is_some()
        }),
        "四类入口都必须为目标屏幕构造非空背压 hook"
    );

    target_token.clear();
    other_token.clear();
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "初始清零后四份目标屏幕配置都必须处于非背压态"
    );

    other_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(other_token.is_backpressured());
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "其他屏幕置为背压不得影响目标屏幕配置"
    );

    target_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(target_token.is_backpressured());
    assert!(
        configs.iter().all(|config| config.is_backpressured()),
        "目标屏幕 false -> true 时四份配置必须同步变化"
    );

    other_token.update_lag(Duration::ZERO, Duration::from_millis(25));
    assert!(!other_token.is_backpressured());
    assert!(
        configs.iter().all(|config| config.is_backpressured()),
        "其他屏幕解除背压不得影响仍处于背压态的目标屏幕配置"
    );

    target_token.update_lag(Duration::ZERO, Duration::from_millis(25));
    assert!(!target_token.is_backpressured());
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "目标屏幕 true -> false 时四份配置必须同步恢复"
    );

    other_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "目标屏幕恢复后，其他屏幕再次背压仍不得串屏"
    );
}

/// 轮询真实编码线程的配置记录，避免用固定 sleep 猜测异步 reconfigure 是否已经落地。
async fn wait_for_config(
    configurations: &Arc<Mutex<Vec<EncoderConfig>>>,
    predicate: impl Fn(&EncoderConfig) -> bool,
) -> EncoderConfig {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let found = configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|cfg| predicate(cfg))
            .cloned();
        if let Some(config) = found {
            return config;
        }
        assert!(Instant::now() < deadline, "等待编码器配置落地超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 在一段观察窗口内比较采集计数，证明 paused 副屏没有继续产生采集负载。
async fn assert_capture_paused(capture_calls: &AtomicUsize) {
    let before = capture_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        capture_calls.load(Ordering::SeqCst),
        before,
        "paused 副屏在同步期间不得继续采集"
    );
}

/// 未确认目标不得视为切屏成功，达到上限仍未确认时必须停止而不是发布目标白名单。
#[test]
fn display_switch_policy_waits_for_confirmation_and_caps_retries() {
    use super::aux::{DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action};

    assert_eq!(display_switch_action(0, 4, 0), DisplaySwitchAction::Send);
    assert_eq!(
        display_switch_action(0, 4, MAX_DISPLAY_SWITCH_RETRIES - 1),
        DisplaySwitchAction::Send
    );
    assert_eq!(
        display_switch_action(0, 4, MAX_DISPLAY_SWITCH_RETRIES),
        DisplaySwitchAction::Exhausted
    );
    assert_eq!(
        display_switch_action(4, 4, MAX_DISPLAY_SWITCH_RETRIES),
        DisplaySwitchAction::Confirmed
    );
}

/// 已确认 runner 的实际主屏优先于编排器目标；只有 runner 缺失时才允许惰性 fallback。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effective_primary_prefers_confirmed_runner_over_desired_topology() {
    use super::aux::effective_primary_display_id;

    let runner = spawn_runner(0);
    let runner_slot = Arc::new(Mutex::new(Some(runner)));
    let mut fallback_called = false;
    let effective = effective_primary_display_id(&runner_slot, || {
        fallback_called = true;
        Some(4)
    });
    assert_eq!(effective, 0);
    assert!(!fallback_called, "存在 runner 时不得读取编排器目标");

    let runner = runner_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(runner) = runner {
        stop_runner(runner).await;
    }
    let effective = effective_primary_display_id(&runner_slot, || Some(4));
    assert_eq!(effective, 4, "无 runner 时才允许使用编排器回退值");
}

/// 300 kbps / 5 屏时活跃副屏为 75 kbps，但暂停待命副屏必须固定为 64 kbps。
#[test]
fn paused_secondary_standby_bitrate_is_64_at_300_over_5() {
    let plan = nndesk_domain::stream::plan_display_budgets(300, 5, 60);
    assert_eq!(super::secondary_sync_bitrate(true, &plan), 75);
    assert_eq!(super::secondary_sync_bitrate(false, &plan), 64);
}

/// 新实例必须重新武装；同实例耗尽、改目标或短暂缺失都不得重置，只有更新实例才能获得新预算。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_instance_change_rearms_display_switch_budget() {
    use super::aux::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
        settle_display_switch, sync_runner_switch_state,
    };

    let old_runner = spawn_runner(0);
    let new_runner = spawn_runner(0);
    let replacement_runner = spawn_runner(0);
    let old_instance = old_runner.instance_id();
    let new_instance = new_runner.instance_id();
    let replacement_instance = replacement_runner.instance_id();
    assert!(new_instance > old_instance);
    assert!(replacement_instance > new_instance);
    let mut last_instance = None;
    let mut pending = None;
    let mut retries = 0;

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((old_instance, 0)),
        Some(4),
    );
    assert_eq!(pending, Some(4));
    pending = None;
    retries = 3;
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((old_instance, 4)),
        Some(4),
    );
    assert_eq!(
        display_switch_action(4, 4, retries),
        DisplaySwitchAction::Confirmed
    );

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(4),
    );
    assert_eq!(last_instance, Some(new_instance));
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 0, "新 runner 必须获得独立的 8 次预算");
    assert_eq!(
        display_switch_action(0, 4, retries),
        DisplaySwitchAction::Send
    );

    retries = MAX_DISPLAY_SWITCH_RETRIES;
    pending = Some(4);
    let action = display_switch_action(0, 4, retries);
    assert_eq!(action, DisplaySwitchAction::Exhausted);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(pending, None);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "耗尽决策本身不得清零重试计数"
    );

    pending = Some(0);
    let action = display_switch_action(0, 0, retries);
    assert_eq!(action, DisplaySwitchAction::Confirmed);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "已耗尽实例即使目标等于实际屏也不得借确认清零"
    );

    pending = Some(5);
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(5),
    );
    assert_eq!(pending, Some(5));
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "同实例改变目标屏不得重新武装"
    );
    let action = display_switch_action(0, 5, retries);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(pending, None);
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        None,
        Some(5),
    );
    assert_eq!(last_instance, Some(new_instance));
    assert_eq!(pending, None);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "runner 短暂缺失不得抹掉同一实例的耗尽锁存"
    );
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(5),
    );
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((replacement_instance, 0)),
        Some(4),
    );
    assert_eq!(last_instance, Some(replacement_instance));
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 0, "只有新 instance 才能重新武装预算");
    assert_eq!(
        display_switch_action(0, 4, retries),
        DisplaySwitchAction::Send
    );
    stop_runner(old_runner).await;
    stop_runner(new_runner).await;
    stop_runner(replacement_runner).await;
}

/// 有界命令队列临时写满时，格式请求必须完整保留，并在恢复重配前补应用且不清旧状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_sync_survives_full_command_queue_and_applies_before_resume() {
    let peers = loopback_peers().await;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((1_280, 720)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = desktop_deps(
        &peers,
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        recording_encoder_override(Arc::clone(&configurations)),
    );
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _release_guard = ReleaseCaptureOnDrop(Arc::clone(&release));
    let mut old_cfg = test_config(100);
    old_cfg.width = 640;
    old_cfg.height = 360;
    let runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            sent_frame: false,
            dropped: Arc::new(AtomicBool::new(false)),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::Hevc,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    wait_for_condition("阻塞采集器尚未进入捕获", || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    for _ in 0..32 {
        runner
            .reconfigure(old_cfg.clone())
            .expect("填满 32 命令队列前的重配应成功");
    }
    assert!(
        runner.reconfigure(old_cfg.clone()).is_err(),
        "测试前置条件：33 条命令必须因队列满而失败"
    );

    let total = Arc::new(Mutex::new(old_cfg.clone()));
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::clone(&total),
    );
    let cancel = CancellationToken::new();
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            runner,
            1,
            cancel.child_token(),
            VideoCodecKind::Hevc,
            true,
            old_cfg.clone(),
        ),
    );
    map.bind_peer(&peers.host);
    map.rebalance();

    let mut new_cfg = old_cfg.clone();
    new_cfg.width = 1_280;
    new_cfg.height = 720;
    new_cfg.chroma = ChromaSubsampling::Yuv444;
    new_cfg.color_depth = ColorDepth::Bit10;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = new_cfg.clone();
    let peer_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    let displays = vec![test_descriptor(1, 1_280, 720)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &new_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("失败副屏应保留");
        let pending = entry.pending_sync.as_ref().expect("失败目标必须保留");
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv420);
        assert_eq!(pending.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(pending.enc_cfg.color_depth, ColorDepth::Bit10);
        assert_eq!(pending.enc_cfg.bitrate_kbps, 64);
        assert!(entry.runner.is_budget_paused());
    }

    release.store(true, Ordering::SeqCst);
    let mut resume_cfg = new_cfg.clone();
    resume_cfg.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = resume_cfg;
    wait_for_condition("pending 格式未在恢复前补应用", || {
        map.rebalance();
        let applied = configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|cfg| {
                cfg.bitrate_kbps == 250
                    && cfg.chroma == ChromaSubsampling::Yuv444
                    && cfg.color_depth == ColorDepth::Bit10
                    && (cfg.width, cfg.height) == (1_280, 720)
            });
        let cleared = map
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.pending_sync.is_none());
        applied && cleared
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert!(entry.pending_sync.is_none());
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 低预算暂停期间完整同步色彩、分辨率、Codec 和 HW 偏好，恢复时必须使用最新配置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_subordinates_sync_full_format_and_resume_with_latest_config() {
    let peers = loopback_peers().await;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((1_280, 720)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = desktop_deps(
        &peers,
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        recording_encoder_override(Arc::clone(&configurations)),
    );
    let total = Arc::new(Mutex::new(test_config(100)));
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::clone(&total),
    );
    let cancel = CancellationToken::new();
    let initial_runner = spawn_test_runner(
        Wave5Capturer {
            calls: Arc::clone(&capture_calls),
            dimensions: Arc::clone(&dimensions),
        },
        Wave5Encoder {
            codec: VideoCodecKind::Hevc,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            initial_runner,
            1,
            cancel.child_token(),
            VideoCodecKind::Hevc,
            true,
            test_config(100),
        ),
    );
    map.bind_peer(&peers.host);
    map.rebalance();
    assert!(
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.runner.is_budget_paused())
    );

    // 阶段一：同 Codec/HW 的暂停原地重配必须落地 YUV444、10-bit 和新分辨率。
    let mut hevc_cfg = test_config(100);
    hevc_cfg.width = 1_280;
    hevc_cfg.height = 720;
    hevc_cfg.chroma = ChromaSubsampling::Yuv444;
    hevc_cfg.color_depth = ColorDepth::Bit10;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = hevc_cfg.clone();
    let peer_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    let displays = vec![test_descriptor(1, 1_280, 720)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &hevc_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("暂停副屏应保留");
        assert!(entry.runner.is_budget_paused());
        assert_eq!(entry.requested_codec, VideoCodecKind::Hevc);
        assert!(entry.prefer_hw);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (1_280, 720));
    }
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS
            && cfg.chroma == ChromaSubsampling::Yuv444
            && cfg.color_depth == ColorDepth::Bit10
            && (cfg.width, cfg.height) == (1_280, 720)
    })
    .await;
    assert_capture_paused(&capture_calls).await;

    let mut hevc_resume = hevc_cfg.clone();
    hevc_resume.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = hevc_resume;
    map.rebalance();
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == 250
            && cfg.chroma == ChromaSubsampling::Yuv444
            && cfg.color_depth == ColorDepth::Bit10
            && (cfg.width, cfg.height) == (1_280, 720)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
    }

    // 阶段二：低预算下切换 Codec 和 HW 偏好， replacement 提交前必须已经 paused。
    *dimensions.lock().unwrap_or_else(|p| p.into_inner()) = (640, 360);
    let mut h264_cfg = test_config(100);
    h264_cfg.width = 640;
    h264_cfg.height = 360;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = h264_cfg.clone();
    map.rebalance();
    let displays = vec![test_descriptor(1, 640, 360)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &h264_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("重建副屏应保留");
        assert!(entry.runner.is_budget_paused());
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(!entry.prefer_hw);
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv420);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (640, 360));
    }
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS
            && cfg.chroma == ChromaSubsampling::Yuv420
            && (cfg.width, cfg.height) == (640, 360)
    })
    .await;
    assert_capture_paused(&capture_calls).await;

    let mut h264_resume = h264_cfg.clone();
    h264_resume.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = h264_resume;
    map.rebalance();
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == 250
            && cfg.chroma == ChromaSubsampling::Yuv420
            && (cfg.width, cfg.height) == (640, 360)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("二次恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert!(!entry.prefer_hw);
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (640, 360));
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 构造 Wave 8 小尺寸、高预算映射，避免大帧拖慢异步重建回归。
fn wave8_map() -> SubordinateDisplayMap {
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(test_config(500))),
    );
    map.next_generation.store(2, Ordering::SeqCst);
    map
}

/// 构造与夹具一致的 64×64 请求，默认码率 500 kbps、YUV420/8-bit。
fn wave8_config() -> EncoderConfig {
    let mut cfg = test_config(500);
    cfg.width = 64;
    cfg.height = 64;
    cfg
}

/// 构造允许 H.264/HEVC 和 YUV444 的测试能力集。
fn wave8_peer_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    }
}

/// Wave 8 共享观测夹具，插入的初始副屏为 H.264/software、250 kbps、64×64。
struct Wave8Fixture {
    capture_calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
    keyframe_requests: Arc<AtomicUsize>,
}

impl Wave8Fixture {
    /// 插入 H264/software 初始副屏。
    fn insert_h264(map: &SubordinateDisplayMap, cancel: &CancellationToken) -> Self {
        Self::insert_with_hardware(map, cancel, false)
    }

    /// 插入 H264/hardware 初始副屏，确保恢复链仍存在 H264/software 下一候选。
    fn insert_h264_hardware(map: &SubordinateDisplayMap, cancel: &CancellationToken) -> Self {
        Self::insert_with_hardware(map, cancel, true)
    }

    /// 插入真实初始 runner，并返回采集、配置与 IDR 请求观测句柄。
    fn insert_with_hardware(
        map: &SubordinateDisplayMap,
        cancel: &CancellationToken,
        hardware: bool,
    ) -> Self {
        let capture_calls = Arc::new(AtomicUsize::new(0));
        let dimensions = Arc::new(Mutex::new((64, 64)));
        let configurations = Arc::new(Mutex::new(Vec::new()));
        let keyframe_requests = Arc::new(AtomicUsize::new(0));
        let mut initial_cfg = wave8_config();
        initial_cfg.bitrate_kbps = 250;
        let runner = spawn_dynamic_runner(
            Box::new(Wave5Capturer {
                calls: Arc::clone(&capture_calls),
                dimensions: Arc::clone(&dimensions),
            }),
            Box::new(ControlledEncoder {
                inner: Wave5Encoder {
                    codec: VideoCodecKind::H264,
                    hardware,
                    keyframe_pending: false,
                    keyframe_requests: Arc::clone(&keyframe_requests),
                    configurations: Arc::clone(&configurations),
                },
                drop_notify: None,
            }),
            1,
        );
        map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
            1,
            test_entry_with_config(
                runner,
                1,
                cancel.child_token(),
                VideoCodecKind::H264,
                hardware,
                initial_cfg,
            ),
        );
        Self {
            capture_calls,
            dimensions,
            configurations,
            keyframe_requests,
        }
    }
}

/// 启动屏幕 1 的真实恢复 watcher，保留既有回归的调用方式。
fn start_controlled_recovery_watcher(
    map: &SubordinateDisplayMap,
    deps: &HostRuntimeDeps,
    peer: &Arc<IrohPeerTransport>,
    cancel: &CancellationToken,
) -> (u64, watch::Sender<Option<HostEncoderFailure>>) {
    start_controlled_recovery_watcher_on_display(map, 1, deps, peer, cancel)
}

/// 在指定屏幕启动真实恢复 watcher 和独立受控 watch 通道，避免测试夹具把屏幕 ID 写死为 1。
fn start_controlled_recovery_watcher_on_display(
    map: &SubordinateDisplayMap,
    display_id: u16,
    deps: &HostRuntimeDeps,
    peer: &Arc<IrohPeerTransport>,
    cancel: &CancellationToken,
) -> (u64, watch::Sender<Option<HostEncoderFailure>>) {
    let (sender, receiver) = watch::channel(None);
    let (generation, entry_cancel) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&display_id).expect("恢复副屏应已注册");
        (entry.generation, entry.cancel.clone())
    };
    map.spawn_subordinate_recovery_watcher(
        display_id,
        generation,
        entry_cancel,
        SubordinateRecoveryRuntime {
            deps: deps.clone(),
            peer: Arc::clone(peer),
            session_cancel: cancel.clone(),
        },
        receiver,
    );
    (generation, sender)
}

/// 构造可区分 watch 版本的真实恢复故障值，绕开生产节流器但不绕过 watcher。
fn recovery_failure(sequence: u32) -> HostEncoderFailure {
    HostEncoderFailure {
        codec: VideoCodecKind::H264,
        consecutive_failures: sequence,
        kind: EncoderFailureKind::EncodeFailed,
    }
}

/// 首次 HEVC/HW 失败后，仅周期 rebalance 必须在资源恢复时自动重建并激活，不再依赖显式 sync。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_rebalance_retries_rebuild_after_resource_recovers() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let initial_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("初始副屏")
        .generation;
    let cfg = wave8_config();
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 64, 64)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("失败副屏应保留");
        assert_eq!(
            entry.pending_sync.as_ref().map(|pending| pending.codec),
            Some(VideoCodecKind::Hevc)
        );
        assert_eq!(entry.config_generation, 2);
        assert!(entry.next_rebuild_retry_at.is_some());
        assert!(entry.runner.is_budget_paused());
    }

    let attempts_before_recovery = control.attempts.load(Ordering::SeqCst);
    control.fail_all.store(false, Ordering::SeqCst);
    wait_for_condition("周期 rebalance 未自动恢复 HEVC 副屏", || {
        map.rebalance();
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.requested_codec == VideoCodecKind::Hevc
                    && entry.pending_sync.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("自动恢复副屏应保留");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2, "后台重试不得递增用户配置代次");
        assert!(entry.prefer_hw);
        assert_eq!(entry.rebuild_retry_attempts, 0);
        assert!(entry.next_rebuild_retry_at.is_none());
    }
    assert!(control.attempts.load(Ordering::SeqCst) > attempts_before_recovery);

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 后台 HEVC 重建迟到返回时，更新的 H.264 config_generation 必须使其无法回写已撤销目标。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latest_config_generation_rejects_stale_hevc_rebuild() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 64, 64)];
    let mut hevc_cfg = wave8_config();
    hevc_cfg.chroma = ChromaSubsampling::Yuv444;
    hevc_cfg.color_depth = ColorDepth::Bit10;
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &hevc_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let pending = entries
            .get(&1)
            .and_then(|entry| entry.pending_sync.as_ref())
            .expect("首次 HEVC 失败必须形成 pending");
        assert_eq!(pending.codec, VideoCodecKind::Hevc);
        assert_eq!(pending.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(pending.enc_cfg.color_depth, ColorDepth::Bit10);
    }

    control.fail_all.store(false, Ordering::SeqCst);
    control.block_hevc.store(true, Ordering::SeqCst);
    let _release_guard = ReleaseHevcOnDrop(control.clone());
    wait_for_condition("后台 HEVC 重建尚未进入阻塞点", || {
        map.rebalance();
        control.hevc_entered.load(Ordering::SeqCst)
    })
    .await;
    let stale_runner_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("旧副屏")
        .generation;

    let h264_cfg = wave8_config();
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &h264_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await;
    let latest = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新 H.264 副屏应保留");
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert_eq!(
            entry.generation, stale_runner_generation,
            "本场景只变化配置代次，runner 代次保持正交"
        );
        assert_eq!(entry.config_generation, 3);
        (entry.generation, entry.config_generation)
    };

    control.release_hevc();
    tokio::time::timeout(Duration::from_secs(2), control.hevc_dropped.notified())
        .await
        .expect("过期 HEVC 候选未在超时前销毁");
    wait_for_condition("过期 HEVC 候选的所有权尚未清理", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.active_rebuild_owner.is_none() && !entry.rebuild_retry_in_flight
            })
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新副屏不得被旧任务替换");
        assert_eq!((entry.generation, entry.config_generation), latest);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit8);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.effective.color_depth, ColorDepth::Bit8);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 需要 Codec/HW 重建的 pending 副屏在多轮 rebalance 中必须单调 paused，且不得额外请求 IDR。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_rebuild_stays_paused_without_idr_across_rebalances() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("待重建副屏应保留");
        entry.pending_sync = Some(PendingSubordinateSync::new(
            VideoCodecKind::Hevc,
            true,
            wave8_config(),
            wave8_peer_caps(),
            vec![test_descriptor(1, 64, 64)],
        ));
        entry.runner.set_budget_paused(true);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let requests_before = fixture.keyframe_requests.load(Ordering::SeqCst);
    for _ in 0..4 {
        map.rebalance();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            entries
                .get(&1)
                .expect("副屏应保留")
                .runner
                .is_budget_paused()
        );
        assert_eq!(
            fixture.keyframe_requests.load(Ordering::SeqCst),
            requests_before
        );
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 快速 false→true→false 后，bridge 游标必须丢弃旧序号和非 IDR，只放行新代次 IDR。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_gate_fast_toggle_drops_old_seq_and_non_idr() {
    let runner = spawn_runner(7);
    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出 seq=1 旧帧");
    let gate = runner.budget_gate();
    let mut cursor = nndesk_media::pipeline::host_runner::HostBudgetGateCursor::new(&gate);
    runner.set_budget_paused(true);
    runner.set_budget_paused(false);
    let min_active_seq = gate.min_active_seq.load(Ordering::Acquire);
    assert!(min_active_seq > 1);
    assert!(
        !cursor.should_forward(&gate, 1, true),
        "暂停前 seq=1 即使是 IDR 也必须丢弃"
    );
    assert!(
        !cursor.should_forward(&gate, min_active_seq, false),
        "恢复水位后的非 IDR 不得放行"
    );
    assert!(
        cursor.should_forward(&gate, min_active_seq, true),
        "新代次 IDR 必须放行"
    );
    assert!(cursor.should_forward(&gate, min_active_seq + 1, false));
    stop_runner(runner).await;
}

/// 同一实例短暂 Confirmed 后被真实帧纠偏，必须使用剩余预算补发且不能突破 8 次上限。
#[test]
fn same_instance_correction_uses_remaining_switch_budget() {
    use super::aux::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
        settle_display_switch, sync_runner_switch_state,
    };

    let mut last_instance = Some(9);
    let mut pending = None;
    let mut retries = 3;
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 4)),
        Some(4),
    );
    let action = display_switch_action(4, 4, retries);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(retries, 3, "短暂确认不得补满实例预算");

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 0)),
        Some(4),
    );
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 3);
    for expected in 4..=MAX_DISPLAY_SWITCH_RETRIES {
        let action = display_switch_action(0, 4, retries);
        assert_eq!(action, DisplaySwitchAction::Send);
        retries = retries.saturating_add(1);
        settle_display_switch(action, &mut pending, &mut retries);
        sync_runner_switch_state(
            &mut last_instance,
            &mut pending,
            &mut retries,
            Some((9, 0)),
            Some(4),
        );
        assert_eq!(retries, expected);
    }
    let action = display_switch_action(0, 4, retries);
    assert_eq!(action, DisplaySwitchAction::Exhausted);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);
    assert_eq!(pending, None);
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 0)),
        Some(4),
    );
    assert_eq!(pending, None, "耗尽实例不得因实际帧纠偏重新武装");
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);
}

/// 显式重建拥有提交权时，旧编码恢复事件不得抢建、覆盖或清理新任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_event_never_supersedes_active_explicit_rebuild() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.block_hevc.store(true, Ordering::SeqCst);
    control.arm_h264();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    let task_map = map.clone();
    let task_deps = deps.clone();
    let task_peer = Arc::clone(&peers.host);
    let task_cancel = cancel.clone();
    let explicit_task = tokio::spawn(async move {
        let cfg = wave8_config();
        let peer_caps = wave8_peer_caps();
        let displays = vec![test_descriptor(1, 64, 64)];
        task_map
            .sync_all_runners(
                &task_deps,
                &task_peer,
                &task_cancel,
                SyncSubordinatesRequest {
                    codec: VideoCodecKind::Hevc,
                    base_cfg: &cfg,
                    peer_caps: &peer_caps,
                    displays: &displays,
                    prefer_hw: true,
                },
            )
            .await;
    });
    wait_for_condition("显式 HEVC 候选尚未进入构造点", || {
        control.hevc_entered.load(Ordering::SeqCst)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("显式重建副屏");
        assert_eq!(entry.config_generation, 2);
        assert!(entry.active_rebuild_owner.is_some());
        assert!(entry.rebuild_retry_in_flight);
    }

    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送第一个受控恢复版本");
    wait_for_condition("第一个 Busy 版本尚未被裁决一次", || {
        hook.recovery_claim_calls() == 1
    })
    .await;
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送第二个受控恢复版本");
    wait_for_condition("第二个 Busy 版本尚未被裁决一次", || {
        hook.recovery_claim_calls() == 2
    })
    .await;
    assert!(
        !control.h264_entered.load(Ordering::SeqCst),
        "Busy 版本不得抢占显式 HEVC 重建"
    );

    control.release_hevc();
    tokio::time::timeout(Duration::from_secs(3), explicit_task)
        .await
        .expect("显式 HEVC 同步任务未完成")
        .expect("显式 HEVC 同步任务 panic");
    wait_for_condition(
        "显式 HEVC 候选尚未完成提交与预算恢复",
        || {
            map.inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.generation > initial_generation
                        && entry.active_rebuild_owner.is_none()
                        && !entry.rebuild_retry_in_flight
                        && !entry.runner.is_budget_paused()
                })
        },
    )
    .await;
    assert!(
        !control.h264_entered.load(Ordering::SeqCst),
        "旧 H264 恢复候选不得在 HEVC 提交后启动"
    );
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        hook.recovery_claim_calls(),
        2,
        "两个 watch 版本各只能裁决一次，不得 Busy 重放或忙循环"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("显式 HEVC 副屏");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::Hevc);
        assert_eq!(entry.effective.codec, VideoCodecKind::Hevc);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 配置代次使恢复候选过期后，同一 watcher 必须继续处理后续故障并允许新候选提交。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_recovery_candidate_is_destroyed_and_watcher_accepts_next_event() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.arm_h264();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);

    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送第一个过期恢复版本");
    wait_for_condition("首次 H264 恢复候选尚未进入构造点", || {
        control.h264_entered.load(Ordering::SeqCst)
    })
    .await;
    wait_for_condition("第一个恢复版本尚未被裁决", || {
        hook.recovery_claim_calls() == 1
    })
    .await;

    let mut latest_cfg = wave8_config();
    latest_cfg.chroma = ChromaSubsampling::Yuv444;
    latest_cfg.color_depth = ColorDepth::Bit10;
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 64, 64)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新同步副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert!(entry.active_rebuild_owner.is_some());
    }

    control.release_h264();
    tokio::time::timeout(Duration::from_secs(2), control.h264_dropped.notified())
        .await
        .expect("过期 H264 恢复候选未实际销毁");
    wait_for_condition("过期 H264 候选的所有权尚未清理", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.active_rebuild_owner.is_none())
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("过期候选不得覆盖最新副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert!(entry.pending_sync.is_none());
    }
    assert_eq!(hook.recovery_claim_calls(), 1, "过期版本不得重放");
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);

    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送第二个独立恢复版本");
    wait_for_condition("第二次恢复候选尚未完成提交", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert_eq!(control.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(hook.recovery_claim_calls(), 2, "第二个版本必须恰好唤醒一次");
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("第二次恢复应提交新 runner");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 同配置恢复构造耗尽后，watcher 必须退避存活并在资源恢复后自动重试成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_exhaustion_same_config_retries_after_resource_recovers() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送首轮恢复故障");
    wait_for_condition("首轮恢复构造尚未耗尽并释放 owner", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| entry.active_rebuild_owner.is_none())
    })
    .await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("耗尽后仍监听的故障副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 1);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    control.fail_all.store(false, Ordering::SeqCst);
    wait_for_condition("同配置退避重试尚未自动恢复", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert!(control.attempts.load(Ordering::SeqCst) > failed_attempts);
    assert_eq!(hook.recovery_claim_calls(), 2);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("自动重试成功的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 构造期间配置已经变化时，耗尽只释放旧 owner，watcher 仍可接收下一个独立版本。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_exhaustion_config_change_preserves_latest_and_watcher_survives() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.arm_h264();
    control.fail_after_block.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送将在构造期间过期的故障");
    wait_for_condition("首个恢复候选尚未进入阻塞点", || {
        control.h264_entered.load(Ordering::SeqCst)
    })
    .await;

    let latest_cfg = wave8_config();
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 128, 128)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    control.release_h264();
    wait_for_condition(
        "配置变更后的旧任务尚未清理并恢复最新预算",
        || {
            control.attempts.load(Ordering::SeqCst) >= 3
                && map
                    .inner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&1)
                    .is_some_and(|entry| {
                        entry.active_rebuild_owner.is_none()
                            && !entry.rebuild_retry_in_flight
                            && !entry.runner.is_budget_paused()
                    })
        },
    )
    .await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧耗尽任务不得覆盖最新配置");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }
    assert_eq!(hook.recovery_claim_calls(), 1);

    control.fail_after_block.store(false, Ordering::SeqCst);
    control.block_h264.store(false, Ordering::SeqCst);
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送配置变更后的新恢复版本");
    wait_for_condition("配置变更后的 watcher 未能提交新候选", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert!(control.attempts.load(Ordering::SeqCst) > failed_attempts);
    assert_eq!(hook.recovery_claim_calls(), 2);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("新版本恢复成功的副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避期间并发 rebalance 不得抢占状态，退避结束后 watcher 只能提交一次有效候选。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_rebalance_preserves_pause_and_watcher_commits_once() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release_control = ReleaseHevcOnDrop(control.clone());
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((128, 128)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = desktop_deps(
        &peers,
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        controlled_encoder_override(&control, Arc::clone(&configurations)),
    );
    let entered = Arc::new(AtomicBool::new(false));
    let release_capture = Arc::new(AtomicBool::new(false));
    let old_capture_dropped = Arc::new(AtomicBool::new(false));
    let _release_capture_guard = ReleaseCaptureOnDrop(Arc::clone(&release_capture));
    let mut old_cfg = wave8_config();
    old_cfg.width = 1_280;
    old_cfg.height = 720;
    old_cfg.bitrate_kbps = 250;
    let runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release_capture),
            sent_frame: false,
            dropped: Arc::clone(&old_capture_dropped),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    wait_for_condition("阻塞采集器尚未进入捕获", || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    for _ in 0..32 {
        runner
            .reconfigure(old_cfg.clone())
            .expect("填满命令队列前的重配应成功");
    }
    assert!(
        runner.reconfigure(old_cfg.clone()).is_err(),
        "测试前置必须是 33 条命令触发队列满"
    );

    let map = wave8_map();
    let hook = install_test_hook(&map);
    hook.recovery_backoff_manual.store(true, Ordering::SeqCst);
    let session_cancel = CancellationToken::new();
    let old_entry_cancel = session_cancel.child_token();
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            runner,
            1,
            old_entry_cancel.clone(),
            VideoCodecKind::H264,
            true,
            old_cfg.clone(),
        ),
    );
    let mut pending_cfg = wave8_config();
    pending_cfg.width = 128;
    pending_cfg.height = 128;
    pending_cfg.bitrate_kbps = 250;
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 128, 128)];
    let initial_generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("队列满的故障副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                VideoCodecKind::H264,
                true,
                pending_cfg,
                peer_caps.clone(),
                displays.clone(),
            )
            .with_requires_rebuild(false),
        );
        entry.runner.set_budget_paused(true);
        entry.generation
    };
    map.bind_rebuild_runtime(&deps, &peers.host, &session_cancel);
    let (watched_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &session_cancel);
    assert_eq!(watched_generation, initial_generation);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发队列满副屏的恢复与退避");
    wait_for_condition("队列满副屏尚未进入耗尽退避", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.active_rebuild_owner.is_none()
                        && entry.rebuild_retry_in_flight
                        && entry
                            .pending_sync
                            .as_ref()
                            .is_some_and(|pending| pending.requires_rebuild)
                })
    })
    .await;
    wait_for_manual_backoff(&hook).await;

    for _ in 0..3 {
        map.rebalance();
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("退避期间不得抢占的旧 runner");
        assert_eq!(entry.generation, initial_generation);
        assert!(entry.active_rebuild_owner.is_none());
        assert!(entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild)
        );
        assert!(entry.runner.is_budget_paused());
        assert!(
            entry.runner.reconfigure(old_cfg.clone()).is_err(),
            "阻塞采集期间命令队列必须仍满，rebalance 不得清掉 pending"
        );
    }
    assert_eq!(control.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(hook.recovery_claim_calls(), 1);
    assert_eq!(hook.media_config_log().len(), 1);

    control.fail_all.store(false, Ordering::SeqCst);
    hook.recovery_backoff_release.notify_one();
    // 与 watcher 重接管同时触发后台调度，最终构造计数必须证明没有双提交。
    map.rebalance();
    wait_for_condition("退避后的 watcher 尚未完成唯一替换", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.pending_sync.is_none()
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    wait_for_condition("旧条目令牌尚未被替换路径停止", || {
        old_entry_cancel.is_cancelled()
    })
    .await;
    assert!(old_entry_cancel.is_cancelled(), "旧条目令牌必须已停止");
    assert!(
        !session_cancel.is_cancelled(),
        "停止旧条目不得取消整个测试会话"
    );
    assert_eq!(control.attempts.load(Ordering::SeqCst), 4);
    assert_eq!(hook.recovery_claim_calls(), 2);
    assert_eq!(hook.media_config_log().len(), 2);
    let (new_entry_cancel, new_generation) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("唯一有效候选替换后的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert_eq!(entry.tasks.len(), 1, "新条目必须保留真实 bridge 任务");
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "替换后新 bridge 不得提前退出"
        );
        (entry.cancel.clone(), entry.generation)
    };
    assert!(
        !new_entry_cancel.is_cancelled(),
        "新 runner、bridge 与 watcher 的条目令牌必须仍存活"
    );
    {
        let recorded = configurations.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(recorded.len(), 1, "后台调度与 watcher 不得重复构造候选");
        assert_eq!(recorded[0].width, 128);
        assert_eq!(recorded[0].bitrate_kbps, 250);
    }

    let wire_seq_before_release = current_wire_seq(&map, 1);
    release_capture.store(true, Ordering::SeqCst);
    wait_for_condition("旧采集器尚未随旧 runner 回收而析构", || {
        old_capture_dropped.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        old_capture_dropped.load(Ordering::SeqCst),
        "放行后旧采集器必须随旧 runner 回收而析构"
    );

    assert!(
        !session_cancel.is_cancelled(),
        "旧 runner 回收后测试会话仍必须存活"
    );
    assert!(
        !new_entry_cancel.is_cancelled(),
        "旧 runner 回收后新条目令牌仍必须存活"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧 runner 回收后的新副屏");
        assert_eq!(entry.generation, new_generation);
        assert_eq!(entry.tasks.len(), 1, "新条目必须仍保留真实 bridge");
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "旧 runner 回收后新 bridge 不得退出"
        );
    }

    let wire_seq_after_old_recovery = current_wire_seq(&map, 1);
    wait_for_condition(
        "旧 runner 回收后新 bridge 尚未转发目标屏幕视频帧",
        || current_wire_seq(&map, 1) > wire_seq_after_old_recovery,
    )
    .await;
    let forwarded_wire_seq = current_wire_seq(&map, 1);
    assert!(
        forwarded_wire_seq > wire_seq_after_old_recovery
            && forwarded_wire_seq > wire_seq_before_release,
        "新 bridge 必须在旧 runner 回收后真实推进目标屏幕 wire_seq"
    );

    let attempts_before_rebalance = control.attempts.load(Ordering::SeqCst);
    let candidate_configs_before_rebalance = control
        .candidate_configs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    let media_configs_before_rebalance = hook.media_config_log().len();
    map.rebalance();
    let wire_seq_after_rebalance = current_wire_seq(&map, 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("rebalance 后的新副屏");
        assert_eq!(
            entry.generation, new_generation,
            "健康新 runner 的 generation 不得因 rebalance 改变"
        );
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
    }
    wait_for_condition(
        "rebalance 后新 bridge 停止转发目标屏幕视频帧",
        || current_wire_seq(&map, 1) > wire_seq_after_rebalance,
    )
    .await;
    assert_eq!(
        control.attempts.load(Ordering::SeqCst),
        attempts_before_rebalance,
        "rebalance 不得产生重复候选构造尝试"
    );
    assert_eq!(
        control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        candidate_configs_before_rebalance,
        "rebalance 不得增加候选配置构造计数"
    );
    assert_eq!(
        hook.media_config_log().len(),
        media_configs_before_rebalance,
        "rebalance 不得再次构造媒体配置"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最终 rebalance 后的新副屏");
        assert_eq!(entry.generation, new_generation);
        assert!(!entry.cancel.is_cancelled());
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "最终 rebalance 后新 bridge 仍必须存活"
        );
    }
    assert!(!session_cancel.is_cancelled());
    assert!(!new_entry_cancel.is_cancelled());

    // 新 bridge 转发及单次提交均已验证，最后才取消整个会话并清理。
    session_cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避期间完成配置升级后，旧定时器不得构造旧代次候选，最新配置必须获胜。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_config_update_rejects_stale_timer_and_preserves_latest() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    hook.recovery_backoff_manual.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发首轮恢复并进入退避");
    wait_for_condition("首轮恢复尚未耗尽", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.active_rebuild_owner.is_none() && entry.rebuild_retry_in_flight
                })
    })
    .await;
    wait_for_manual_backoff(&hook).await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    let failed_config_logs = hook.media_config_log().len();
    let claims_before_timer = hook.recovery_claim_calls();
    *fixture.dimensions.lock().unwrap_or_else(|p| p.into_inner()) = (128, 128);

    let latest_cfg = wave8_config();
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 128, 128)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("退避期间升级的最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.active_rebuild_owner.is_none());
    }

    let recorded_before_timer = control
        .candidate_configs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    control.fail_all.store(false, Ordering::SeqCst);
    hook.recovery_backoff_release.notify_one();
    wait_for_condition("旧退避定时器尚未执行过期 claim", || {
        hook.recovery_claim_calls() > claims_before_timer
    })
    .await;
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("在最新配置下发送新恢复版本");
    wait_for_condition("最新配置恢复尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.config_generation == 2
                    && entry.enc_cfg.width == 128
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    assert_eq!(
        control.attempts.load(Ordering::SeqCst),
        failed_attempts + 1,
        "旧定时器不得构造候选，只允许最新配置构造一次"
    );
    assert_eq!(hook.recovery_claim_calls(), claims_before_timer + 2);
    assert_eq!(hook.media_config_log().len(), failed_config_logs + 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新配置获胜的副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }
    {
        let recorded = control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            recorded.len() > recorded_before_timer,
            "最新配置恢复必须产生新的候选配置"
        );
        assert!(
            recorded[recorded_before_timer..]
                .iter()
                .all(|config| config.width == 128),
            "旧定时器释放后不得留下旧代次 64×64 候选配置"
        );
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 首次订阅、显式重建、后台重建和故障恢复四入口都必须保留每屏背压绑定。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_media_config_entries_bind_backpressure() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let display_id = 2;
    let other_display_id = 1;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((64, 64)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = desktop_deps(
        &peers,
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        controlled_encoder_override(&control, Arc::clone(&configurations)),
    );
    let cfg = wave8_config();
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(display_id, 64, 64)];
    map.subscribe_display(
        &deps,
        &peers.host,
        &cancel,
        SubscribeDisplayRequest {
            display_id,
            codec: VideoCodecKind::H264,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await
    .expect("首次订阅应成功");
    let initial_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .expect("首次订阅副屏")
        .generation;
    assert_eq!(hook.media_config_log().len(), 1);

    control.fail_all.store(true, Ordering::SeqCst);
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    assert_eq!(hook.media_config_log().len(), 2);

    control.fail_all.store(false, Ordering::SeqCst);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&display_id).expect("等待后台重建的副屏");
        entry.next_rebuild_retry_at = Some(Instant::now());
    }
    map.rebalance();
    wait_for_condition("后台重建尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.pending_sync.is_none()
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
            })
    })
    .await;
    assert_eq!(hook.media_config_log().len(), 3);
    let background_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .expect("后台重建副屏")
        .generation;

    let (recovery_generation, recovery_tx) =
        start_controlled_recovery_watcher_on_display(&map, display_id, &deps, &peers.host, &cancel);
    assert_eq!(recovery_generation, background_generation);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发第四类故障恢复入口");
    wait_for_condition("故障恢复尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| {
                entry.generation > recovery_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    // 先保存四份真实配置并停止所有生产方，再修改 token，排除后台 report_lag() 竞态。
    let configs = hook.media_config_log();
    let target_token = peers.host.video_send_backpressure_token(display_id);
    let other_token = peers.host.video_send_backpressure_token(other_display_id);
    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;

    assert_media_configs_bind_backpressure(&configs, display_id, &target_token, &other_token);
}

/// OpenH264 已是末位候选时，恢复必须回退完整链并成功替换 runner。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openh264_last_candidate_recovery_restarts_full_chain() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = desktop_deps(
        &peers,
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (effective, cfg, caps) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("OpenH264 末位副屏");
        (
            entry.effective,
            entry.enc_cfg.clone(),
            entry.peer_caps.clone(),
        )
    };
    let request = EncoderSelectionRequest::for_recovery(
        effective,
        cfg,
        false,
        caps.supported_codecs.clone(),
        nndesk_application::resolve_h264_profile_hint(&caps),
    );
    let candidates = plan_encoder_candidates(&request);
    assert!(!candidates.is_empty(), "测试前置必须存在 OpenH264 基础候选");
    let current_index = candidates.iter().position(|candidate| {
        candidate.codec == effective.codec
            && candidate.config.chroma == effective.chroma
            && candidate.config.color_depth == effective.color_depth
            && (candidate.backend == EncoderBackendChoice::Hardware) == effective.hw_accelerated
    });
    assert_eq!(
        current_index,
        Some(candidates.len() - 1),
        "测试前置必须是当前 OpenH264 位于基础链末位，恢复裁剪后为空"
    );

    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发 OpenH264 末位恢复");
    wait_for_condition("OpenH264 完整链恢复尚未提交", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(hook.recovery_claim_calls(), 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("OpenH264 恢复成功的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(!entry.effective.hw_accelerated);
        assert!(!entry.prefer_hw);
        assert!(entry.pending_sync.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避重试的配置代次过期时，claim 必须在锁内拒绝且不修改最新状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_retry_claim_rejects_stale_config_generation() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("退避重试副屏");
        let generation = entry.generation;
        entry.config_generation = 2;
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(false),
        );
        generation
    };

    let outcome = map.claim_recovery(1, generation, Some(1));
    assert!(matches!(outcome, super::RecoveryClaim::StaleConfig));
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("过期重试不得修改最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| !pending.requires_rebuild)
        );
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// claim 接管 inplace pending 后，原地重试和 rebalance 都不得提前解除故障暂停。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_recovery_pending_inplace_retry_cannot_release_in_flight() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("inplace pending 副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(false),
        );
        entry.runner.set_budget_paused(true);
        entry.generation
    };
    let task_id = match map.claim_recovery(1, generation, None) {
        super::RecoveryClaim::Acquired(_, task_id) => task_id,
        _ => panic!("inplace pending 应可被恢复 claim 接管"),
    };

    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let before = entries.get(&1).expect("待重试副屏").enc_cfg.clone();
        super::retry_pending_inplace(
            &mut entries,
            &std::collections::HashSet::from([1]),
            &nndesk_domain::stream::plan_display_budgets(500, 2, 60),
        );
        let entry = entries.get(&1).expect("原地重试不得清除重建状态");
        assert_eq!(entry.enc_cfg, before);
        assert_eq!(entry.active_rebuild_owner, Some(task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild)
        );
        assert!(entry.runner.is_budget_paused());
    }

    map.rebalance();
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("rebalance 不得提前恢复故障 runner");
        assert_eq!(entry.active_rebuild_owner, Some(task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    let config_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("耗尽重试副屏")
        .config_generation;
    let action = map.complete_recovery_exhaustion(1, generation, config_generation, task_id, 1);
    assert!(matches!(action, super::RecoveryExhaustionAction::Retry(_)));
    let retry_task_id = match map.claim_recovery(1, generation, Some(config_generation)) {
        super::RecoveryClaim::Acquired(snapshot, retry_task_id) => {
            assert_eq!(snapshot.config_generation, config_generation);
            assert!(
                snapshot
                    .pending_sync
                    .as_ref()
                    .is_some_and(|pending| pending.requires_rebuild)
            );
            retry_task_id
        }
        _ => panic!("本轮耗尽后的 pending 不得把自己误判为 Busy"),
    };
    assert_ne!(retry_task_id, task_id);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("耗尽后允许继续恢复");
        assert_eq!(entry.active_rebuild_owner, Some(retry_task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 同 Codec/HW 的重建 pending 不得被原地补偿路径清除或改写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requires_rebuild_pending_is_never_downgraded_to_inplace() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("待重建副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(true),
        );
        let before = entry.enc_cfg.clone();
        super::retry_pending_inplace(
            &mut entries,
            &std::collections::HashSet::from([1]),
            &nndesk_domain::stream::plan_display_budgets(500, 2, 60),
        );
        let entry = entries.get(&1).expect("重建 pending 副屏");
        assert_eq!(entry.enc_cfg, before);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild),
            "需要重建的 pending 不得被 Reconfigure 清除"
        );
    }
    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 旧任务在配置代次推进后失败，只释放所有权，不得覆写或暂停最新的就地配置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_rebuild_failure_preserves_latest_inplace_configuration() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let task_id = 41;
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("最新就地配置副屏");
        entry.config_generation = 2;
        entry.enc_cfg.width = 128;
        entry.enc_cfg.height = 128;
        entry.active_rebuild_owner = Some(task_id);
        entry.rebuild_retry_in_flight = true;
        entry.runner.set_budget_paused(false);
    }
    let stale = PendingSubordinateSync::new(
        VideoCodecKind::Hevc,
        true,
        wave8_config(),
        wave8_peer_caps(),
        vec![test_descriptor(1, 64, 64)],
    );
    map.fail_rebuild_owner(1, task_id, 1, stale);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧失败不得破坏最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert_eq!(entry.rebuild_retry_attempts, 0);
        assert!(entry.next_rebuild_retry_at.is_none());
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

#[path = "../../../nndesk-host/tests/shared/cursor_wave13_unit_shared.rs"]
mod wave13_contract;
