//! Wave 1 `nndesk-host` 专项回归测试：
//! 1. Plane 3 `FileBrowser`（`ListRoots`、`ListDir` 排序与盘符上级、`CreateDir` 含路径穿越拦截）；
//! 2. Plane 3 上传尊重 `Offer.remote_path` 目标目录与 `.nndesk.part` 真实断点续传；
//! 3. Plane 3 下载（`DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack` + BLAKE3 核验 + 目录拒绝）；
//! 4. Plane 0 非阻塞控制循环（慢 OS 调用 1200ms 不阻塞 `Ping`/`InputReliable`）、新控制指令闭环与断线按脏标记精准恢复。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, RemotePowerAction, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        system::{DisplayModeDescriptor, HostPowerControlPort, InstalledAppDescriptor},
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, DeviceOs, PrivacyScreenMode, StreamProfile, TransferId, VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    fs_browser::list_directory_blocking,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{
    DataDirLayout, MemoryClipboardBackend, MemoryMasterKeyProvider, SystemClipboardPort,
};
use nndesk_protocol::{
    BulkFrame, CodecCapabilities, ControlMessage, FileBrowserFrame, FileTransferFrame,
    HostPlatformCapabilities, ReliableInputEvent, RemoteFsEntryKind, SystemControlKind,
    bulk::compute_blake3,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII 隔离临时目录，测试结束自动清理。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    /// 创建带随机后缀的隔离临时目录。
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("nndesk-w1-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    /// 返回临时目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    /// 销毁临时目录，不留测试垃圾文件。
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 合成帧屏幕采集器（零物理显示器依赖）。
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
            width: 1920,
            height: 1080,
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
        let data = vec![0x40u8; (stride * height) as usize];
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

/// 记录可靠输入注入次数的零副作用输入注入器，用于验证慢 OS 调用期间输入通道不卡死。
struct CountingInjector {
    reliable_count: Arc<AtomicUsize>,
}

impl InputInjector for CountingInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        self.reliable_count.fetch_add(1, Ordering::SeqCst);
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

/// 零副作用虚拟屏桩实现。
struct NoopVirtualDisplay;

impl VirtualDisplayPort for NoopVirtualDisplay {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            slot: 0,
            mode: nndesk_domain::VirtualDisplayMode::Extend,
            token: "noop-vdd".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟慢速阻塞 OS 调用的观测型 `HostPowerControlPort`：
/// `execute_power_action` 故意阻塞 1200ms，用于证明 Plane 0 异步派发绝不冻结 `Ping` / `InputReliable`，
/// 并精确记录所有调用以便断言断线按脏标记恢复。
struct SlowMockPowerControl {
    power_delay: Duration,
    fail_mutations: bool,
    events: Mutex<Vec<String>>,
    privacy_off_called: AtomicBool,
    audio_restore_called: AtomicBool,
    audio_discard_called: AtomicBool,
    audio_baseline_retained: AtomicBool,
    input_unlock_called: AtomicBool,
    display_restore_called: AtomicBool,
    display_restore_count: AtomicUsize,
}

impl SlowMockPowerControl {
    /// 创建带指定阻塞延迟的观测型电源/系统控制替身。
    fn new(power_delay: Duration) -> Self {
        Self {
            power_delay,
            fail_mutations: false,
            events: Mutex::new(Vec::new()),
            privacy_off_called: AtomicBool::new(false),
            audio_restore_called: AtomicBool::new(false),
            audio_discard_called: AtomicBool::new(false),
            audio_baseline_retained: AtomicBool::new(false),
            input_unlock_called: AtomicBool::new(false),
            display_restore_called: AtomicBool::new(false),
            display_restore_count: AtomicUsize::new(0),
        }
    }

    /// 创建令全部状态变更型 OS 控制调用返回错误的替身；静音失败仍模拟适配器保留恢复基线。
    fn failing() -> Self {
        Self {
            fail_mutations: true,
            ..Self::new(Duration::ZERO)
        }
    }

    /// 记录一次系统控制调用轨迹。
    fn log(&self, entry: impl Into<String>) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(entry.into());
        }
    }

    /// 返回迄今全部调用轨迹快照。
    fn snapshot(&self) -> Vec<String> {
        self.events.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl HostPowerControlPort for SlowMockPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_privacy_screen: true,
            supports_lock_input: true,
            supports_host_mute: true,
            supports_virtual_display: true,
            supports_ctrl_alt_del: true,
            supports_system_audio: false,
            supports_clipboard: true,
            supports_mic_passthrough: false,
            supports_voice_intercom: false,
            supports_display_mode_switch: true,
            supports_display_scale_switch: true,
            supports_quick_launch: true,
            supports_remote_terminal: false,
            missing_permissions: Vec::new(),
        }
    }

    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        std::thread::sleep(self.power_delay);
        self.log(format!("power:{action:?}"));
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        if self.fail_mutations && enabled {
            return Err(AppError::Internal("模拟隐私屏开启失败".to_owned()));
        }
        self.log(format!("privacy_screen:{enabled}"));
        if !enabled {
            self.privacy_off_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        if self.fail_mutations && mode != PrivacyScreenMode::Off {
            return Err(AppError::Internal("模拟防窥模式开启失败".to_owned()));
        }
        self.log(format!("privacy_mode:{mode:?}"));
        if mode == PrivacyScreenMode::Off {
            self.privacy_off_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        if self.fail_mutations && locked {
            return Err(AppError::Internal("模拟键鼠锁定失败".to_owned()));
        }
        self.log(format!("input_locked:{locked}"));
        if !locked {
            self.input_unlock_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        if self.fail_mutations {
            self.audio_baseline_retained.store(true, Ordering::SeqCst);
            return Err(AppError::Internal("模拟宿主静音失败".to_owned()));
        }
        self.log(format!("audio_muted:{muted}"));
        Ok(())
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.log("restore_host_audio_state");
        self.audio_restore_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.log("discard_saved_audio_state");
        self.audio_discard_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(vec![
            DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
        ])
    }

    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        if self.fail_mutations {
            return Err(AppError::Internal("模拟分辨率切换失败".to_owned()));
        }
        self.log(format!(
            "set_display_mode:{display_id}:{width}x{height}@{refresh_hz}"
        ));
        Ok(())
    }

    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        if self.fail_mutations {
            return Err(AppError::Internal("模拟 DPI 缩放切换失败".to_owned()));
        }
        self.log(format!("set_display_scale:{display_id}:{scale_percent}"));
        Ok(())
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        self.log("restore_display_settings");
        self.display_restore_called.store(true, Ordering::SeqCst);
        self.display_restore_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(vec![InstalledAppDescriptor {
            name: "Notepad".to_owned(),
            executable_path: "C:\\Windows\\notepad.exe".to_owned(),
            icon_key: None,
        }])
    }

    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        self.log(format!(
            "launch:{name}:{executable_path}:{}",
            args.join(",")
        ));
        Ok(())
    }
}

/// 启动隔离测试无头被控端并建立环回 `FullControl` 主控端连接。
async fn start_host_and_connect_viewer(
    layout: DataDirLayout,
    power_control: Arc<dyn HostPowerControlPort>,
    reliable_input_count: Arc<AtomicUsize>,
    allow_file_transfer: bool,
) -> Result<
    (
        Arc<HeadlessHostRuntime>,
        Arc<IrohTransportEndpoint>,
        Arc<dyn PeerTransport>,
    ),
    Box<dyn Error>,
> {
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x55u8; 32]));
    let capturer_factory: CapturerFactoryFn = Arc::new(|display_id, _pool| {
        Ok(Box::new(SyntheticCapturer {
            display_id,
            frame_idx: 0,
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(move |_displays| {
        Ok(Box::new(CountingInjector {
            reliable_count: Arc::clone(&reliable_input_count),
        }))
    });

    let cfg = HeadlessHostConfig {
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        allow_file_transfer,
        displays_override: Some(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display".to_owned(),
            model_name: None,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }]),
        master_key_provider: Some(master_key),
        virtual_display: Some(Arc::new(NoopVirtualDisplay)),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        )))),
        power_control_override: Some(power_control),
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
        ..HeadlessHostConfig::production(layout, true)
    };

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Wave1-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;
    Ok((host, viewer_ep, transport))
}

#[path = "suites/wave1_control_cases.rs"]
mod wave1_control_cases;
#[path = "suites/wave1_files_cases.rs"]
mod wave1_files_cases;
