//! Issue #24 被控端运行期致命采集退出回归测试：
//! 媒体线程因不可恢复采集错误退出后，宿主必须向主控端发送可读 `SessionClosing` 并自动回收会话，
//! 而不是让主控端永久等待远端画面。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ReliableInputEvent, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{AccessMode, DeviceOs, SessionPhase, StreamProfile, VideoCodecKind};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, MemoryClipboardBackend, MemoryMasterKeyProvider,
    SystemClipboardPort, SystemControlAdapter, SystemControlBackend,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

/// RAII 临时隔离数据目录。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("nndesk-host-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 可门控的致命错误采集器：连接建立期间返回 `Unchanged`，放开门闩后下一次采集返回不可恢复错误。
struct GatedFatalCapturer {
    display_id: u16,
    fatal: Arc<AtomicBool>,
}

impl ScreenCapturer for GatedFatalCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![display_info()])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.fatal.load(Ordering::Acquire) {
            return Err(AppError::Media("模拟不可恢复采集错误".to_owned()));
        }
        let stride = 320 * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: 320,
            height: 240,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000_000,
            dirty_rects: Vec::new(),
            data: vec![64; (stride * 240) as usize],
            cursor: None,
        }))
    }
}

fn display_info() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "Synthetic-Display".to_owned(),
        model_name: None,
        width: 320,
        height: 240,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 零副作用输入注入器。
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(&mut self, _display_id: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 零副作用系统控制桩，防止测试触发宿主机锁屏/关机/隐私屏等真实状态。
struct NoopSystemControl;

impl SystemControlBackend for NoopSystemControl {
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

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 在限定时间内等待控制流返回 `SessionClosing` 并返回其可读原因。
async fn wait_for_session_closing(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    timeout: Duration,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(ControlMessage::SessionClosing { reason }))) => return Ok(reason),
            Ok(Ok(Some(_))) => continue,
            Ok(Ok(None)) => return Err("控制通道在收到 SessionClosing 前关闭".into()),
            Ok(Err(err)) => return Err(Box::new(err)),
            Err(_) => break,
        }
    }
    Err("等待被控端 SessionClosing 超时".into())
}

/// 回归测试：运行期不可恢复采集错误触发宿主发送可读 `SessionClosing` 并自动回收会话。
#[tokio::test]
async fn fatal_host_media_exit_sends_readable_session_closing_and_reclaims()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDirGuard::new("issue24-fatal")?;
    let layout = DataDirLayout::from_root(tmp.path.clone())?;
    let fatal = Arc::new(AtomicBool::new(false));
    let fatal_for_factory = Arc::clone(&fatal);
    let capturer_factory: CapturerFactoryFn = Arc::new(move |display_id, _pool| {
        Ok(Box::new(GatedFatalCapturer {
            display_id,
            fatal: Arc::clone(&fatal_for_factory),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_displays| Ok(Box::new(NoopInjector)));

    let config = HeadlessHostConfig {
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        displays_override: Some(vec![display_info()]),
        master_key_provider: Some(Arc::new(MemoryMasterKeyProvider::with_key([0x66; 32]))),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        )))),
        system_control: Some(SystemControlAdapter::with_backend(Arc::new(
            NoopSystemControl,
        ))),
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
        ..HeadlessHostConfig::production(layout, true)
    };
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config).await?;
    let pin = host.initial_pin().to_owned();
    let host_peer_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host.local_endpoint_id(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let snapshot = viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_peer_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "issue24-viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    assert_eq!(snapshot.phase, SessionPhase::Streaming);
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后主控端必须持有活跃传输句柄")?;

    let register_deadline = Instant::now() + Duration::from_secs(5);
    while host.active_session_count().await != 1 {
        assert!(Instant::now() < register_deadline, "等待被控端登记会话超时");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 放开门闩触发主媒体线程不可恢复采集错误，主控端必须收到可读 SessionClosing。
    fatal.store(true, Ordering::Release);
    let reason = wait_for_session_closing(&transport, Duration::from_secs(5)).await?;
    assert!(
        reason.contains("unrecoverable")
            && reason.contains("Please reconnect")
            && !reason.contains("模拟不可恢复采集错误"),
        "SessionClosing 必须携带面向用户的友好原因且不泄漏原始内部错误: {reason}"
    );

    let reclaim_deadline = Instant::now() + Duration::from_secs(5);
    while host.active_session_count().await != 0 {
        assert!(
            Instant::now() < reclaim_deadline,
            "致命媒体退出后宿主应自动回收会话"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _ = transport
        .close("issue24 test done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = host
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    Ok(())
}
