//! Wave 2A 跨平台桌面组合根闭环回归测试：
//! 覆盖单会话 FIFO 可靠输入保序、6 位纯数字固定无人值守密码智能鉴权、
//! `preferred_display_id` 生效、64 KiB 分块流式大文件传输 + 增量 BLAKE3 校验、
//! 按设备 ID 端口映射规则重启持久化、`SystemControlAck`（成功与失败零假成功）、
//! `HostInfo` 透传、`assist_auth_mode` 热同步以及 `DesktopPrefsManager` 错误透传。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::{TryRecvError, unbounded};
use nndesk_application::{
    AppError, AssistAuthMode as AppAssistAuthMode, AuthMethod, CodecCapabilities,
    DefaultHostAuthVerifier, FileTransferService, HostSessionConfig, HostSessionOrchestrator,
    ReliableInputEvent, RemotePowerAction, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplaySpec,
        },
        storage::DeviceRepository,
        system::{AutoStartPort, HostPowerControlPort, SleepInhibitPort},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceOs, StreamProfile, TransferState, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::{DisplayDescriptor, HostPlatformCapabilities, KeyState, ModifierFlags};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, SessionCommandBridge};
use tempfile::TempDir;

use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{
        DesktopRuntime, WindowCommand, resolve_launch_auth_strategy,
        select_auth_method_for_challenge,
    },
    session_bridge::{
        DesktopSessionBridge, hidden_cursor_owner_count, is_gui_thread, record_gui_thread,
        sync_system_cursor_visibility,
    },
    shared_peer::current_device_os,
    transfer_manager::TransferManager,
    tray::{BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE, build_brand_tray_icon, decode_tray_icon_rgba},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

const TEST_WIDTH: u32 = 320;
const TEST_HEIGHT: u32 = 180;

/// 生成用于无硬件依赖 E2E 环回测试的纯 H.264 软编解能力声明。
fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 确定性合成彩条采屏器（零 OS 桌面权限依赖）。
struct SyntheticCapturer {
    frame_idx: u64,
    display_id: u16,
}

impl SyntheticCapturer {
    /// 创建合成采屏器实例。
    fn new() -> Self {
        Self {
            frame_idx: 0,
            display_id: 0,
        }
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: self.display_id,
            name: "Wave2A Synthetic Display".to_owned(),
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

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.frame_idx = self.frame_idx.saturating_add(1);
        let mut data = vec![0u8; (TEST_WIDTH * TEST_HEIGHT * 4) as usize];
        let v = ((self.frame_idx * 17) % 240) as u8;
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = v;
            px[1] = 128;
            px[2] = 255u8.saturating_sub(v);
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride: TEST_WIDTH * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: self.frame_idx * 33_333,
            data,
            dirty_rects: Vec::new(),
            cursor: None,
        }))
    }
}

/// 记录全部收到按键序号与修饰键释放次数的观测型输入注入器，用于验证单会话 FIFO 严格保序。
struct OrderedInputRecorder {
    scancodes: Arc<Mutex<Vec<u32>>>,
    releases: Arc<AtomicU32>,
    updated_displays: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
}

impl InputInjector for OrderedInputRecorder {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                state: KeyState::Pressed,
                ..
            } => {
                self.scancodes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(*scancode);
            }
            ReliableInputEvent::ReleaseAllModifiers => {
                self.releases.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(())
    }

    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.updated_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(displays);
    }
}

/// 模拟跨平台宿主机电源控制端口（支持静音、显式拒绝隐私黑屏以验证 `SystemControlAck` 真实失败回执）。
#[derive(Default)]
struct MockCrossPlatformPowerPort {
    fail_mute_audio: AtomicBool,
}

impl HostPowerControlPort for MockCrossPlatformPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio: false,
            supports_clipboard: true,
            missing_permissions: vec!["ScreenRecording".to_owned()],
            ..HostPlatformCapabilities::default()
        }
    }

    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "当前平台不支持防窥隐私黑屏".to_owned(),
        ))
    }

    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "当前平台不支持锁定物理键鼠输入".to_owned(),
        ))
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        if self.fail_mute_audio.load(Ordering::Acquire) {
            return Err(AppError::PermissionDenied(
                "模拟音频后端拒绝切换静音状态".to_owned(),
            ));
        }
        Ok(())
    }
}

/// 始终失败的开机自启与防休眠测试桩，用于验证 `DesktopPrefsManager` 不吞错误。
struct FailingAutoStartAndSleep;

impl AutoStartPort for FailingAutoStartAndSleep {
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(false)
    }

    fn set_enabled(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "无法写入 LaunchAgent plist".to_owned(),
        ))
    }
}

impl SleepInhibitPort for FailingAutoStartAndSleep {
    fn set_inhibited(&self, _inhibited: bool, _reason: &str) -> Result<(), AppError> {
        Err(AppError::Internal("D-Bus Inhibit 不可用".to_owned()))
    }

    fn is_inhibited(&self) -> bool {
        false
    }
}

/// 回归测试 1：单会话 FIFO 可靠输入泵在高频并发提交 60 个按键 + 修饰键释放时 100% 保持严格顺序。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifo_reliable_input_pump_preserves_strict_order() {
    let temp = TempDir::new().expect("temp dir");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );

    let host_config = HostSessionConfig {
        host_name: "fifo-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Primary".to_owned(),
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
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let scancodes = Arc::new(Mutex::new(Vec::new()));
    let releases = Arc::new(AtomicU32::new(0));
    let updated_displays = Arc::new(Mutex::new(Vec::new()));
    let sc_for_inj = Arc::clone(&scancodes);
    let rel_for_inj = Arc::clone(&releases);
    let disp_for_inj = Arc::clone(&updated_displays);

    let dl_dir = temp.path().join("dl");
    let dl_resolver_dir = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(MockCrossPlatformPowerPort::default()),
        audio_endpoint: None,
        sleep_inhibitor: None,
        terminal_port: None,
        displays: vec![DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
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
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_resolver_dir.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(SyntheticCapturer::new()))),
        injector_builder: Arc::new(move |_| {
            Ok(Box::new(OrderedInputRecorder {
                scancodes: Arc::clone(&sc_for_inj),
                releases: Arc::clone(&rel_for_inj),
                updated_displays: Arc::clone(&disp_for_inj),
            }))
        }),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "fifo-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("host addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "fifo-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");

    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("connect");

    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    const TOTAL_KEYS: u32 = 60;
    for code in 1..=TOTAL_KEYS {
        bridge
            .send_reliable_input(ReliableInputEvent::Key {
                scancode: code,
                hid_usage: None,
                state: KeyState::Pressed,
                modifiers: ModifierFlags::default(),
            })
            .expect("enqueue key");
    }
    bridge.release_all_modifiers().expect("enqueue release");

    let wait_until = Instant::now() + Duration::from_secs(5);
    loop {
        let len = scancodes.lock().unwrap_or_else(|p| p.into_inner()).len();
        if len == TOTAL_KEYS as usize && releases.load(Ordering::SeqCst) >= 1 {
            break;
        }
        assert!(
            Instant::now() < wait_until,
            "FIFO 输入事件未在 5s 内全部送达：received={len}, releases={}",
            releases.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let expected: Vec<u32> = (1..=TOTAL_KEYS).collect();
    let actual = scancodes.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(actual, expected, "单会话 FIFO 泵必须 100% 保持按键严格顺序");

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", stop).await;
    let _ = host_svc.shutdown(stop).await;
    let _ = viewer_ep.shutdown(stop.as_instant()).await;
    let _ = host_ep.shutdown(stop.as_instant()).await;
}

#[path = "suites/wave2a_auth_and_display.rs"]
mod wave2a_auth_and_display;
#[path = "suites/wave2a_prefs_and_cursor.rs"]
mod wave2a_prefs_and_cursor;
#[path = "suites/wave2a_streaming_and_acks.rs"]
mod wave2a_streaming_and_acks;
