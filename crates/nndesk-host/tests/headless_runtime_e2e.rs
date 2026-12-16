//! 无头被控端组合根（`HeadlessHostRuntime`）端到端回归测试：
//! 验证隔离数据目录持久化身份、真实双 Iroh 1.5 环回握手推流、超级屏激活/停机 `restore_all` 还原及安全文件名防逃逸。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ClipboardPayload, RemotePowerAction, ShutdownDeadline, StreamNegotiation,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, StreamProfile, VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    bulk_handler::sanitize_safe_file_name,
    session_pumps::{
        CapturerFactoryFn, InjectorFactoryFn, build_negotiated_abr_controller,
        build_negotiated_stream_profile,
    },
};
use nndesk_infrastructure::{
    ClipboardBackend, DataDirLayout, InfraError, MemoryClipboardBackend, MemoryMasterKeyProvider,
    SystemClipboardPort, SystemControlAdapter, SystemControlBackend,
};
use nndesk_protocol::{CodecCapabilities, ControlMessage, ReliableInputEvent};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII 临时隔离目录守卫，测试结束自动清理，不依赖额外 dev-dependency 且绝不触碰用户真实目录。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("nndesk-host-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 零副作用合成帧采集器，用于无头 E2E 测试持续输出标准 320x240 BGRA 画面而不依赖真实物理显示器。
struct SyntheticCapturer {
    display_id: u16,
    frame_idx: u64,
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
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
        }])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.frame_idx += 1;
        let width = 320u32;
        let height = 240u32;
        let stride = width * 4;
        let mut data = vec![0u8; (stride * height) as usize];
        let shade = (self.frame_idx % 200) as u8 + 30;
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = shade;
            px[1] = 120;
            px[2] = 200;
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: self.frame_idx * 16_000,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 零副作用观测型输入注入器，验证修饰键释放被安全调用而不注入宿主机真实键鼠。
#[derive(Default)]
struct RecordingInjector;

impl InputInjector for RecordingInjector {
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

/// 观测型模拟虚拟显示器端口，记录创建与 `restore_all` 还原次数。
#[derive(Default)]
struct RecordingVirtualDisplay {
    created_calls: AtomicUsize,
    restore_all_calls: AtomicUsize,
}

impl VirtualDisplayPort for RecordingVirtualDisplay {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.created_calls.fetch_add(1, Ordering::SeqCst) as u16 + 1;
        Ok(VirtualDisplayHandle {
            display_id: id,
            slot: 0,
            mode: nndesk_domain::VirtualDisplayMode::Extend,
            token: format!("mock-vdd-{id}"),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restore_all_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 零副作用系统控制记录桩，确保 E2E 测试绝不触发宿主机真实锁屏/关机/键鼠锁定/熄屏。
#[derive(Default)]
struct RecordingSystemControlBackend {
    events: Mutex<Vec<String>>,
}

impl RecordingSystemControlBackend {
    fn record(&self, label: impl Into<String>) -> Result<(), InfraError> {
        let mut guard = self.events.lock().map_err(|_| InfraError::SystemControl {
            action: "mock_lock",
            reason: "锁已中毒".to_owned(),
        })?;
        guard.push(label.into());
        Ok(())
    }

    fn snapshot(&self) -> Vec<String> {
        self.events
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl SystemControlBackend for RecordingSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        self.record("lock_screen")
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        self.record("sign_out")
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        self.record("send_ctrl_alt_del")
    }

    fn restart(&self) -> Result<(), InfraError> {
        self.record("restart")
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        self.record("shutdown")
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.record(format!("input_locked:{locked}"))
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.record(format!("privacy_screen:{enabled}"))
    }
}

/// 构造隔离的无头测试配置（可替换任意剪贴板后端与输入注入器，便于验证剪贴板与输入顺序）。
fn isolated_host_config_with_clipboard_and_injector(
    layout: DataDirLayout,
    master_key: Arc<MemoryMasterKeyProvider>,
    virtual_display: Arc<RecordingVirtualDisplay>,
    clipboard_backend: Arc<dyn ClipboardBackend>,
    system_control: SystemControlAdapter,
    injector_factory: InjectorFactoryFn,
) -> HeadlessHostConfig {
    let capturer_factory: CapturerFactoryFn = Arc::new(|display_id, _pool| {
        Ok(Box::new(SyntheticCapturer {
            display_id,
            frame_idx: 0,
        }))
    });

    HeadlessHostConfig {
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        allow_file_transfer: true,
        displays_override: Some(vec![DisplayInfo {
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
        }]),
        master_key_provider: Some(master_key),
        virtual_display: Some(virtual_display),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(
            clipboard_backend,
        ))),
        system_control: Some(system_control),
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
        ..HeadlessHostConfig::production(layout, true)
    }
}

/// 构造隔离的无头测试配置（内存主密钥、可注入内存剪贴板、模拟系统控制、合成采集器与零副作用输入注入器）。
fn isolated_host_config_with_io(
    layout: DataDirLayout,
    master_key: Arc<MemoryMasterKeyProvider>,
    virtual_display: Arc<RecordingVirtualDisplay>,
    clipboard_backend: Arc<MemoryClipboardBackend>,
    system_control: SystemControlAdapter,
) -> HeadlessHostConfig {
    let injector_factory: InjectorFactoryFn = Arc::new(|_displays| Ok(Box::new(RecordingInjector)));
    isolated_host_config_with_clipboard_and_injector(
        layout,
        master_key,
        virtual_display,
        clipboard_backend,
        system_control,
        injector_factory,
    )
}

/// 构造默认零副作用隔离测试配置。
fn isolated_host_config(
    layout: DataDirLayout,
    master_key: Arc<MemoryMasterKeyProvider>,
    virtual_display: Arc<RecordingVirtualDisplay>,
) -> HeadlessHostConfig {
    isolated_host_config_with_io(
        layout,
        master_key,
        virtual_display,
        Arc::new(MemoryClipboardBackend::new()),
        SystemControlAdapter::with_backend(Arc::new(RecordingSystemControlBackend::default())),
    )
}

/// 验证无头宿主重启保持同一持久化 Ed25519 节点标识，且真实双 Iroh 环回握手推流与停机 `restore_all` 完整闭环。
#[tokio::test]
async fn headless_host_persists_identity_serves_loopback_session_and_restores_virtual_display()
-> TestResult {
    let tmp = TempDirGuard::new("e2e")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x77u8; 32]));
    let vdisp = Arc::new(RecordingVirtualDisplay::default());

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        isolated_host_config(layout.clone(), Arc::clone(&master_key), Arc::clone(&vdisp)),
    )
    .await?;
    let first_endpoint_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_peer_addr = host.endpoint().local_peer_address()?;

    // 拉起独立环回主控端并通过真实 Iroh 1.5 连接与 PIN 鉴权。
    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = nndesk_domain::VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![nndesk_domain::VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        first_endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let request = ViewerConnectRequest {
        target: host_peer_addr,
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile,
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.into_bytes(),
        capabilities: caps,
        client_name: "Test-Viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let _snapshot = viewer_orch
        .connect(
            request,
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后主控端必须持有活跃传输句柄")?;

    // 在活跃会话上请求超级屏并接收至少 1 帧真实编码视频，验证四平面与虚拟显示器控制链路贯通。
    transport
        .send_control(&ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
        })
        .await?;

    let frame =
        tokio::time::timeout(Duration::from_secs(5), transport.recv_video_frame()).await??;
    assert!(frame.is_some());

    // 等待控制泵处理虚拟屏请求。
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && vdisp.created_calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(vdisp.created_calls.load(Ordering::SeqCst), 1);

    // 停机时按 `ShutdownDeadline` 回收所有会话并无条件调用 `virtual_display.restore_all()`。
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    assert_eq!(host.active_session_count().await, 0);
    assert!(vdisp.restore_all_calls.load(Ordering::SeqCst) >= 1);

    let _ = transport
        .close("test done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;

    // 重启无头宿主：使用同一隔离根目录与主密钥必须恢复完全相同的 Ed25519 `EndpointIdentity`。
    let vdisp2 = Arc::new(RecordingVirtualDisplay::default());
    let restarted = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        isolated_host_config(layout, master_key, Arc::clone(&vdisp2)),
    )
    .await?;
    assert_eq!(restarted.local_endpoint_id(), first_endpoint_id);
    restarted
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    assert!(vdisp2.restore_all_calls.load(Ordering::SeqCst) >= 1);
    Ok(())
}

/// 验证无头宿主 Plane 3 安全文件名过滤器阻断目录穿越、盘符/ADS 与系统保留设备名。
#[test]
fn bulk_filename_sanitizer_blocks_escape_and_accepts_normal_names() -> TestResult {
    assert_eq!(sanitize_safe_file_name("报告-2026.pdf")?, "报告-2026.pdf");
    assert!(sanitize_safe_file_name("../escape.txt").is_err());
    assert!(sanitize_safe_file_name("C:drive.txt").is_err());
    assert!(sanitize_safe_file_name("file.txt:ads").is_err());
    assert!(sanitize_safe_file_name("CON.txt").is_err());
    assert!(sanitize_safe_file_name("NUL").is_err());
    assert!(sanitize_safe_file_name("trailing.").is_err());
    Ok(())
}

/// 验证无头被控端 ABR 控制器使用真实协商后的 `StreamProfile` 与初始码率（而非硬编码 `balanced()`），并支持运行期热重配。
#[test]
fn negotiated_abr_uses_real_stream_profile_instead_of_balanced_default() {
    let base = StreamProfile::high_refresh_game();
    let negotiated = StreamNegotiation {
        selected_codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 2560,
        height: 1440,
        target_fps: 144,
        initial_bitrate_kbps: 65_000,
        display_id: 0,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: Vec::new(),
    };

    let effective = build_negotiated_stream_profile(&base, &negotiated);
    assert_eq!(effective.target_fps, 144);
    assert_eq!(effective.min_bitrate_kbps, 8_000);
    assert_eq!(effective.max_bitrate_kbps, 120_000);

    let mut abr = build_negotiated_abr_controller(&base, &negotiated);
    assert_eq!(abr.current_fps(), 144);
    assert_eq!(abr.current_bitrate_kbps(), 65_000);

    // 模拟控制中心热切换为 balanced（60fps / 2..=45 Mbps）：ABR 立即收紧至新区间边界。
    abr.reconfigure_from_profile(&StreamProfile::balanced());
    assert_eq!(abr.current_fps(), 60);
    assert_eq!(abr.current_bitrate_kbps(), 45_000);
}

#[path = "suites/headless_clipboard_and_cleanup.rs"]
mod headless_clipboard_and_cleanup;
