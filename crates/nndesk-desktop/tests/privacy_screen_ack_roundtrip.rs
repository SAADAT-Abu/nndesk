//! 防窥屏开关端到端回执闭环与并发 ACK 序号发布回归测试：
//! 1. 真实连接下 ON -> 单次权威 ACK -> 窗口泵/渲染轮询双消费不重复 -> 保持开启 -> OFF 在断线前送达被控端；
//! 2. 多线程并发写入 `SystemControlAck` 时序号连续且观察者绝不跳过任何已发布回执。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{Arc, Barrier, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService,
    HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline,
    SystemControlKind, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, PrivacyScreenMode, StreamProfile};
use nndesk_infrastructure::{InfraError, SystemControlAdapter, SystemControlBackend};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{BannerTone, SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// 隐私屏资源为进程级全局单例，两个端到端会话测试共享真实进程，串行化避免测试夹具互相接管代次。
static PRIVACY_GLOBAL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TEST_WIDTH: u32 = 640;
const TEST_HEIGHT: u32 = 360;

/// 确定性合成帧采集器，避免测试依赖真实桌面画面。
struct PatternCapturer {
    frame_index: u32,
}

impl PatternCapturer {
    fn new() -> Self {
        Self { frame_index: 0 }
    }
}

impl ScreenCapturer for PatternCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Privacy Display".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let val = ((self.frame_index * 13) & 0xFF) as u8;
        for chunk in data.as_chunks_mut::<4>().0 {
            chunk[0] = val;
            chunk[1] = 255u8.wrapping_sub(val);
            chunk[2] = 64;
            chunk[3] = 255;
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 0,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 无副作用观测型输入注入器。
struct CountingInjector;

impl InputInjector for CountingInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 轻量软编能力集合，确保多用例并行快速执行且无硬件槽位争用。
fn h264_software_caps() -> nndesk_protocol::CodecCapabilities {
    nndesk_protocol::CodecCapabilities {
        supported_codecs: vec![nndesk_domain::VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..nndesk_protocol::CodecCapabilities::default()
    }
}

/// 精确记录被控端收到的 `PrivacyScreenMode` 序列，供端到端断言区分黑幕/物理熄屏/Off。
#[derive(Default)]
struct ModeRecordingBackend {
    modes: Mutex<Vec<PrivacyScreenMode>>,
}

impl ModeRecordingBackend {
    fn snapshot(&self) -> Vec<PrivacyScreenMode> {
        self.modes.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl SystemControlBackend for ModeRecordingBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.set_privacy_mode(if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        })
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(mode);
        Ok(())
    }
}

/// 端到端测试夹具：真实环回 Iroh 端点 + 被控端 `HostRuntimeService` + 精确模式记录后端。
struct ModeHostHarness {
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_service: Arc<HostRuntimeService>,
    pin: String,
    backend: Arc<ModeRecordingBackend>,
}

impl ModeHostHarness {
    async fn start(download_dir: std::path::PathBuf) -> TestResult<Self> {
        let host_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
        let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
        let host_config = HostSessionConfig {
            host_name: "privacy-roundtrip-host".to_owned(),
            host_os: current_device_os(),
            capabilities: h264_software_caps(),
            displays: vec![DisplayDescriptor {
                id: 0,
                name: "Privacy Display".to_owned(),
                model_name: None,
                width: TEST_WIDTH,
                height: TEST_HEIGHT,
                refresh_hz: 30,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
            }],
            default_profile: StreamProfile::balanced(),
        };
        let host_orch = Arc::new(
            HostSessionOrchestrator::new(
                AccessPolicy::default(),
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                None,
            )
            .expect("host orchestrator"),
        );
        let pin = host_orch
            .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 300, false)
            .expect("rotate pin")
            .code()
            .to_owned();
        let backend = Arc::new(ModeRecordingBackend::default());
        let dl_for_resolver = download_dir.clone();
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: Arc::new(SystemControlAdapter::with_backend(backend.clone())),
            audio_endpoint: None,
            sleep_inhibitor: None,
            terminal_port: None,
            displays: vec![DisplayInfo {
                id: 0,
                name: "Privacy Display".to_owned(),
                model_name: None,
                width: TEST_WIDTH,
                height: TEST_HEIGHT,
                refresh_hz: 30,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
            }],
            download_dir,
            download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|_, _| Ok(Box::new(PatternCapturer::new()))),
            injector_builder: Arc::new(|_| Ok(Box::new(CountingInjector))),
            on_sessions_changed: None,
            encoder_override: None,
        };
        let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
        Ok(Self {
            host_ep,
            viewer_ep,
            host_service,
            pin,
            backend,
        })
    }

    async fn shutdown(self) {
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = self.host_service.shutdown(sd).await;
        let _ = self.viewer_ep.shutdown(sd.as_instant()).await;
        let _ = self.host_ep.shutdown(sd.as_instant()).await;
    }
}

/// 构造连接环回被控端的真实主控会话。
async fn connect_viewer(
    harness: &ModeHostHarness,
) -> Result<Arc<LiveViewerSession>, Box<dyn Error>> {
    let temp_dir = std::env::temp_dir();
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "privacy-roundtrip-viewer".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: harness.host_ep.local_peer_address()?,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "privacy-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp_dir,
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })?;
    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await?;
    Ok(viewer)
}

/// 单次事件循环模拟窗口泵与渲染轮询共享同一桥游标，返回本轮新交付的回执。
fn poll_like_window_pump_and_render(bridge: &DesktopSessionBridge) -> Vec<SystemControlAck> {
    let pump_acks = bridge.poll_system_control_acks();
    let render_acks = bridge.poll_system_control_acks();
    assert!(
        render_acks.is_empty(),
        "窗口泵与渲染轮询共享同一桥游标，同一轮不得重复交付 ACK：{render_acks:?}"
    );
    pump_acks
}

/// 端到端闭环：ON 只提交一次并保持开启，OFF 在断线前准确送达被控端。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn privacy_screen_ack_roundtrip_keeps_enabled_then_sends_off_before_disconnect() -> TestResult
{
    let _serial = PRIVACY_GLOBAL_TEST_LOCK.lock().await;
    let temp = TempDir::new()?;
    let harness = ModeHostHarness::start(temp.path().join("downloads")).await?;
    let viewer = connect_viewer(&harness).await?;
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    let shared = bridge
        .shared_control_ack_tracker()
        .expect("桌面桥必须暴露会话级共享安全状态机");

    // 1. 发送 ON 并等待会话唯一消费后发布的权威反馈；窗口队列不得再承载安全回执。
    {
        let mut tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        let _ = tracker.begin_privacy_mode(PrivacyScreenMode::BlackoutCurtain);
    }
    bridge.set_privacy_mode(PrivacyScreenMode::BlackoutCurtain)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut on_feedback = 0usize;
    while Instant::now() < deadline {
        for outcome in bridge.poll_security_control_feedback() {
            assert_eq!(outcome.tone, BannerTone::Success);
            on_feedback += 1;
        }
        let done = {
            let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
            tracker.privacy_mode == PrivacyScreenMode::BlackoutCurtain
                && tracker.pending_privacy_screen.is_none()
        };
        if done && on_feedback > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(on_feedback, 1, "会话级安全反馈必须只消费一次");
    assert!(
        poll_like_window_pump_and_render(&bridge).is_empty(),
        "旧版安全回执不得混入窗口共享队列"
    );
    {
        let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        assert!(tracker.privacy_screen_enabled);
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    }

    // 即使同一成功回执再次到达（防御性重复投递）也不得把状态翻回 Off。
    let duplicate_outcome =
        shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_ack(&SystemControlAck {
                action: SystemControlKind::PrivacyScreen,
                accepted: true,
                detail: None,
            });
    assert!(duplicate_outcome.message.is_empty());
    {
        let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        assert!(tracker.privacy_screen_enabled);
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::BlackoutCurtain);
    }

    // 2. 发送 OFF 并在断线前等待被控端真实收到 Off 与 UI 确认。
    {
        let mut tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        let _ = tracker.begin_privacy_mode(PrivacyScreenMode::Off);
    }
    bridge.set_privacy_mode(PrivacyScreenMode::Off)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut off_feedback = 0usize;
    while Instant::now() < deadline {
        for outcome in bridge.poll_security_control_feedback() {
            assert_eq!(outcome.tone, BannerTone::Success);
            off_feedback += 1;
        }
        let done = {
            let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
            tracker.privacy_mode == PrivacyScreenMode::Off
                && tracker.pending_privacy_screen.is_none()
        };
        if done && off_feedback > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(off_feedback, 1, "OFF 权威反馈必须只消费一次");
    {
        let tracker = shared.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!tracker.privacy_screen_enabled);
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    }

    // 3. 必须在断线前被控端恰好收到 [BlackoutCurtain, Off]，且无重复/遗漏。
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let modes = harness.backend.snapshot();
        if modes.len() >= 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let modes = harness.backend.snapshot();
    assert_eq!(
        modes,
        vec![PrivacyScreenMode::BlackoutCurtain, PrivacyScreenMode::Off],
        "断线前被控端必须恰好收到一次开启与一次关闭"
    );

    // 让宿主控制任务完成本轮 ACK 收尾后，按真实回执链路确认没有清理逻辑额外发送第三条模式指令。
    tokio::task::yield_now().await;
    assert_eq!(
        harness.backend.snapshot(),
        vec![PrivacyScreenMode::BlackoutCurtain, PrivacyScreenMode::Off]
    );

    let _ = viewer
        .disconnect_and_stop(
            "privacy roundtrip done",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await;
    harness.shutdown().await;
    Ok(())
}

/// 新协议闭环：带序号请求与真实生效模式回执、同会话多窗口共享确认状态且各自独立消费。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_requests_report_actual_state_and_share_session_tracker_across_windows()
-> TestResult {
    let _serial = PRIVACY_GLOBAL_TEST_LOCK.lock().await;
    let temp = TempDir::new()?;
    let harness = ModeHostHarness::start(temp.path().join("downloads")).await?;
    let viewer = connect_viewer(&harness).await?;
    let bridge_main = DesktopSessionBridge::new(Arc::clone(&viewer));
    let bridge_secondary = DesktopSessionBridge::new(Arc::clone(&viewer));
    let shared_main = bridge_main
        .shared_control_ack_tracker()
        .expect("桌面桥必须暴露会话级共享安全状态机");
    let shared_secondary = bridge_secondary
        .shared_control_ack_tracker()
        .expect("副屏桥必须共享同一安全状态机");
    assert!(
        Arc::ptr_eq(&shared_main, &shared_secondary),
        "同一 LiveViewerSession 拆出的多窗口必须共享同一份权威安全状态"
    );

    let cap_deadline = Instant::now() + Duration::from_secs(3);
    while !bridge_main.supports_tracked_system_control() {
        assert!(
            Instant::now() < cap_deadline,
            "被控端握手必须声明 FEAT_SYSTEM_CONTROL_TRACKED_ACK"
        );
        tokio::task::yield_now().await;
    }

    let privacy_seq = {
        let mut tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        tracker.set_tracked_protocol(true);
        let _ = tracker.begin_privacy_mode(PrivacyScreenMode::MonitorPowerOff);
        tracker
            .pending_privacy_request_seq()
            .expect("隐私请求必须分配序号")
    };
    bridge_main.set_privacy_mode_request(PrivacyScreenMode::MonitorPowerOff, Some(privacy_seq))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut privacy_feedback = 0usize;
    while Instant::now() < deadline {
        for outcome in bridge_main.poll_security_control_feedback() {
            assert_eq!(outcome.tone, BannerTone::Success);
            privacy_feedback += 1;
        }
        let done = {
            let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
            tracker.privacy_mode == PrivacyScreenMode::MonitorPowerOff
                && tracker.pending_privacy_screen.is_none()
                && !tracker.privacy_recovery_pending
                && !tracker.remote_input_locked
        };
        if done && privacy_feedback > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(privacy_feedback, 1, "带序号隐私回执只能被会话消费一次");
    {
        let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::MonitorPowerOff);
        assert!(tracker.pending_privacy_screen.is_none());
        assert!(!tracker.privacy_recovery_pending);
        assert!(!tracker.remote_input_locked);
    }
    assert!(
        bridge_main.poll_tracked_system_control_acks().is_empty()
            && bridge_main.poll_system_control_acks().is_empty(),
        "权威带序号安全回执不得落入多窗游标队列被二次提交"
    );
    // 副屏窗口独立读取同一不可变反馈结果，但共享状态机只提交一次。
    let secondary_outcomes = bridge_secondary.poll_security_control_feedback();
    assert_eq!(secondary_outcomes.len(), 1);
    assert_eq!(secondary_outcomes[0].tone, BannerTone::Success);
    assert!(bridge_secondary.poll_security_control_feedback().is_empty());

    let lock_seq = {
        let mut tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        let _ = tracker.begin_lock_remote_input(true);
        tracker
            .pending_input_lock_request_seq()
            .expect("锁定请求必须分配序号")
    };
    bridge_main.set_lock_remote_input_request(true, Some(lock_seq))?;
    let lock_deadline = Instant::now() + Duration::from_secs(5);
    let mut lock_feedback = 0usize;
    while Instant::now() < lock_deadline {
        for outcome in bridge_main.poll_security_control_feedback() {
            assert_eq!(outcome.tone, BannerTone::Success);
            lock_feedback += 1;
        }
        let done = {
            let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
            tracker.remote_input_locked
                && tracker.pending_remote_input_lock.is_none()
                && !tracker.input_lock_recovery_pending
        };
        if done && lock_feedback > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(lock_feedback, 1, "带序号输入锁回执只能被会话消费一次");
    {
        let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            tracker.remote_input_locked,
            "必须提交账本真实持有的输入锁状态"
        );
        assert!(tracker.pending_remote_input_lock.is_none());
        assert!(!tracker.input_lock_recovery_pending);
    }
    assert_eq!(
        harness.backend.snapshot(),
        vec![PrivacyScreenMode::MonitorPowerOff]
    );

    let off_seq = {
        let mut tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        let _ = tracker.begin_privacy_mode(PrivacyScreenMode::Off);
        tracker
            .pending_privacy_request_seq()
            .expect("Off 请求必须分配序号")
    };
    bridge_main.set_privacy_mode_request(PrivacyScreenMode::Off, Some(off_seq))?;
    let off_deadline = Instant::now() + Duration::from_secs(5);
    let mut off_feedback = 0usize;
    while Instant::now() < off_deadline {
        for outcome in bridge_main.poll_security_control_feedback() {
            assert_eq!(outcome.tone, BannerTone::Success);
            off_feedback += 1;
        }
        let done = {
            let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
            tracker.privacy_mode == PrivacyScreenMode::Off
                && tracker.pending_privacy_screen.is_none()
        };
        if done && off_feedback > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(off_feedback, 1);
    {
        let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
        assert!(tracker.pending_privacy_screen.is_none());
    }

    // 本地发送失败必须按原 request_seq 立即撤销挂起，不等 8 秒超时。
    let fail_seq = {
        let mut tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        let _ = tracker.begin_privacy_mode(PrivacyScreenMode::BlackoutCurtain);
        tracker
            .pending_privacy_request_seq()
            .expect("失败路径请求必须分配序号")
    };
    viewer.push_local_tracked_send_failure(
        SystemControlKind::PrivacyScreen,
        fail_seq,
        "模拟指令发送失败",
    );
    let fail_outcomes = bridge_main.poll_security_control_feedback();
    assert!(
        fail_outcomes
            .iter()
            .any(|o| o.tone == BannerTone::Error && o.message.contains("模拟指令发送失败")),
        "发送失败必须立即产生可读错误反馈"
    );
    {
        let tracker = shared_main.lock().unwrap_or_else(|p| p.into_inner());
        assert!(tracker.pending_privacy_screen.is_none());
        assert_eq!(tracker.privacy_mode, PrivacyScreenMode::Off);
    }
    let _ = viewer
        .disconnect_and_stop(
            "tracked privacy roundtrip done",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await;
    harness.shutdown().await;
    Ok(())
}

/// 并发 ACK 生产者测试：任一时刻观察到最新序号时，对应队列必须包含连续无缺口的全部回执。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_ack_producers_publish_contiguous_sequences_without_skips() -> TestResult {
    const PRODUCERS: usize = 4;
    const PER_PRODUCER: usize = 12;
    const TOTAL: usize = PRODUCERS * PER_PRODUCER;

    let endpoint = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "ack-seq-viewer".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&endpoint) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: endpoint.local_peer_address()?,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: b"unused".to_vec(),
            capabilities: h264_software_caps(),
            client_name: "ack-seq".to_owned(),
            client_os: DeviceOs::Windows,
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: std::env::temp_dir(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })?;
    let barrier = Arc::new(Barrier::new(PRODUCERS + 1));
    let mut producers = Vec::new();
    for producer in 0..PRODUCERS {
        let session = Arc::clone(&viewer);
        let barrier = Arc::clone(&barrier);
        producers.push(std::thread::spawn(move || {
            barrier.wait();
            for index in 0..PER_PRODUCER {
                session.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::MuteHostAudio,
                    accepted: true,
                    detail: Some(format!("{producer}-{index}")),
                });
            }
        }));
    }
    let reader_session = Arc::clone(&viewer);
    let reader_barrier = Arc::clone(&barrier);
    let reader = std::thread::spawn(move || {
        reader_barrier.wait();
        let mut cursor = 0u64;
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.len() < TOTAL {
            let latest = reader_session.latest_system_control_ack_seq();
            if latest > cursor {
                let (newest, acks) = reader_session.system_control_acks_since(cursor);
                if newest > cursor {
                    let expected = (newest - cursor) as usize;
                    assert_eq!(
                        acks.len(),
                        expected,
                        "观察到最新序号 {newest} 但队列缺失回执（游标 {cursor}，实收 {}）",
                        acks.len()
                    );
                    for ack in acks {
                        seen.push(ack.detail.unwrap_or_default());
                    }
                    cursor = newest;
                }
            }
            assert!(
                Instant::now() < deadline,
                "并发 ACK 读取超时：已观察 {}/{TOTAL}",
                seen.len()
            );
            std::thread::yield_now();
        }
        (cursor, seen)
    });
    for producer in producers {
        producer.join().expect("producer thread");
    }
    let (cursor, seen) = reader.join().expect("reader thread");
    assert_eq!(cursor, TOTAL as u64);
    assert_eq!(seen.len(), TOTAL);
    let mut unique = seen;
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), TOTAL, "所有并发回执必须完整且不重复");
    let (newest, remaining) = viewer.system_control_acks_since(cursor);
    assert_eq!(newest, cursor);
    assert!(remaining.is_empty());
    assert_eq!(viewer.latest_system_control_ack_seq(), TOTAL as u64);
    let _ = endpoint
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)).as_instant())
        .await;
    Ok(())
}
