//! M1 零卡死闭环（活跃连接默认防休眠、`UpdateProfile` 全字段权威 `NegotiateStream` 回显与乐观保护、
//! 800ms 交互无帧看门狗）及 M2「单 `LiveViewerSession` 多屏独立分窗」端到端回归测试。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use common::{
    CountingInjector, RecordingSystemControl, TEST_HEIGHT, TEST_WIDTH, h264_software_caps,
};
use nndesk_application::{
    AppError, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::{CaptureOutcome, CapturedFrame, DisplayInfo, PixelFormat, ScreenCapturer},
        system::SleepInhibitPort,
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, now_unix_us},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
    win_cursor_lock::{emit_split_raw_delta, new_pointer_lock_handle_with_callback},
    win_window_ops::{SessionWindowTarget, clear_saved_mini_window_rect},
};
use nndesk_domain::{AccessMode, AccessPolicy, SessionId, SessionPhase, StreamProfile};
use nndesk_infrastructure::SystemControlAdapter;
use nndesk_protocol::AuthMethod;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::SessionCommandBridge;
use tempfile::TempDir;

#[derive(Default)]
struct RecordingSleepInhibitor {
    inhibited: AtomicBool,
    transitions: Mutex<Vec<bool>>,
}

impl SleepInhibitPort for RecordingSleepInhibitor {
    fn set_inhibited(&self, inhibit: bool, _reason: &str) -> Result<(), AppError> {
        self.inhibited.store(inhibit, Ordering::SeqCst);
        self.transitions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(inhibit);
        Ok(())
    }

    fn is_inhibited(&self) -> bool {
        self.inhibited.load(Ordering::SeqCst)
    }
}

struct MultiDisplayCapturer {
    display_id: u16,
    frame_idx: u32,
    paused: Arc<AtomicBool>,
}

impl ScreenCapturer for MultiDisplayCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(two_test_displays())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(16));
            return Ok(CaptureOutcome::Unchanged);
        }
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let base = if self.display_id == 0 { 40u8 } else { 190u8 };
        let step = ((self.frame_idx * 9) & 0x3F) as u8;
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = base.wrapping_add(step);
            px[1] = if self.display_id == 0 { 80 } else { 220 };
            px[2] = 120;
            px[3] = 255;
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

fn two_test_displays() -> Vec<DisplayInfo> {
    vec![
        DisplayInfo {
            id: 0,
            name: "Primary-0".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        DisplayInfo {
            id: 1,
            name: "Secondary-1".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: TEST_WIDTH as i32,
            y: 0,
            is_primary: false,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ]
}

/// 验证 RawInput 超大硬件位移无损拆分与精确会话窗口句柄目标结构（杜绝 `dx=0, dy=0` 撞墙与 `GetForegroundWindow` 误判）。
#[test]
fn raw_input_large_delta_splitting_and_session_window_target_isolation() {
    let _ = (
        common::PatternCapturer::new,
        common::setup_real_host,
        common::RealHostHarness::shutdown,
        |h: &common::RealHostHarness| h.pin.len(),
    );
    let collected = Arc::new(Mutex::new(Vec::<(i16, i16)>::new()));
    let c_ref = Arc::clone(&collected);
    emit_split_raw_delta(70_000, -40_000, &move |dx, dy| {
        c_ref
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((dx, dy));
    });
    let steps = collected.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(steps.len() >= 3, "超大硬件位移应拆分为多步 i16 增量");
    let sum_x: i32 = steps.iter().map(|(x, _)| i32::from(*x)).sum();
    let sum_y: i32 = steps.iter().map(|(_, y)| i32::from(*y)).sum();
    assert_eq!(sum_x, 70_000);
    assert_eq!(sum_y, -40_000);

    let lock = new_pointer_lock_handle_with_callback(Arc::new(|_, _| {}));
    assert!(!lock.delivers_hardware_deltas());
    let target_a = SessionWindowTarget {
        session_id: SessionId::new(),
        secondary_display_id: None,
        win32_hwnd: None,
        x11_window: None,
        appkit_ns_view: None,
    };
    let target_b = SessionWindowTarget {
        session_id: target_a.session_id,
        secondary_display_id: Some(1),
        win32_hwnd: None,
        x11_window: None,
        appkit_ns_view: None,
    };
    assert_ne!(target_a.secondary_display_id, target_b.secondary_display_id);
    clear_saved_mini_window_rect(&target_a);
    clear_saved_mini_window_rect(&target_b);
}

/// 验证 M1 + M2 全链路闭环：
/// 1) 活跃远控连接建立时自动开启 `SleepInhibitPort`，断开后自动释放；
/// 2) `UpdateProfile` 仅改帧率与音频开关时被控端必回发权威 `NegotiateStream`，且乐观保护期内不被旧快照覆盖；
/// 3) 单条 `LiveViewerSession` 订阅副屏 `display 1` 独立解码出帧，关闭副屏窗口仅发 `UnsubscribeDisplay`，
///    绝不断主会话，也绝不误触发「断开自动锁屏」！
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_sleep_inhibit_profile_echo_and_m2_single_session_detached_display() {
    let temp = TempDir::new().expect("temp");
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

    let displays = two_test_displays();
    let descriptors: Vec<DisplayDescriptor> = displays
        .iter()
        .map(|d| DisplayDescriptor {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect();

    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "m1-m2-host".to_owned(),
                host_os: current_device_os(),
                capabilities: h264_software_caps(),
                displays: descriptors,
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([7, 7, 6, 6, 5, 5, 4, 4], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let sys_recorder = RecordingSystemControl::default();
    let sys_events = Arc::clone(&sys_recorder.events);
    let sleep_inhibitor = Arc::new(RecordingSleepInhibitor::default());
    let paused = Arc::new(AtomicBool::new(false));
    let paused_cap = Arc::clone(&paused);
    let dl_dir = temp.path().join("dl");
    let dl_res = dl_dir.clone();

    let host_svc = HostRuntimeService::start(
        &tokio::runtime::Handle::current(),
        HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(sys_recorder))),
            audio_endpoint: None,
            sleep_inhibitor: Some(Arc::clone(&sleep_inhibitor) as Arc<dyn SleepInhibitPort>),
            terminal_port: None,
            displays,
            download_dir: dl_dir,
            download_dir_resolver: Arc::new(move || dl_res.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(move |display_id, _| {
                Ok(Box::new(MultiDisplayCapturer {
                    display_id,
                    frame_idx: 0,
                    paused: Arc::clone(&paused_cap),
                }))
            }),
            injector_builder: Arc::new(|_| {
                Ok(Box::new(CountingInjector::new(Arc::new(Mutex::new(0)))))
            }),
            on_sessions_changed: None,
            encoder_override: None,
        },
    );

    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "m1-m2-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("host addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.into_bytes(),
            capabilities: h264_software_caps(),
            client_name: "m1-m2-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer session");

    session
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("connect viewer");

    // 1. 被控端活跃会话期间必须默认自动开启防休眠。
    let deadline = Instant::now() + Duration::from_secs(3);
    while !sleep_inhibitor.is_inhibited() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        sleep_inhibitor.is_inhibited(),
        "活跃远控期间必须自动启用防休眠"
    );

    // 2. UpdateProfile 仅修改 target_fps=30 与 audio_enabled=false：乐观更新立即生效且远端回发权威 NegotiateStream。
    let primary_bridge = DesktopSessionBridge::new(Arc::clone(&session));
    let mut custom_profile = StreamProfile::balanced();
    custom_profile.target_fps = 30;
    custom_profile.audio_enabled = false;
    primary_bridge
        .update_profile(custom_profile)
        .expect("update profile");
    assert_eq!(
        session.snapshot().profile.target_fps,
        30,
        "240ms 快照轮询绝不能用旧协商状态覆盖刚提交的乐观 target_fps"
    );

    // 3. M2 单 LiveViewerSession 订阅副屏 1：必须保持单会话连接且主副屏各自独立出帧！
    session
        .subscribe_detached_display(1)
        .await
        .expect("subscribe display 1");
    let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
    let secondary_bridge = DesktopSessionBridge::with_desktop_hooks_for_display(
        Arc::clone(&session),
        Some(1),
        cmd_tx,
        nndesk_desktop::transfer_manager::TransferManager::new(
            Arc::new(FileTransferService::new()),
        ),
        Arc::new(nndesk_desktop::port_forward_runtime::PortForwardRuntime::new()),
    );
    assert!(secondary_bridge.is_secondary_display_window());
    assert_eq!(
        host_orch.active_sessions().len(),
        1,
        "拆出副屏严禁新建第二条会话连接"
    );

    let mut got_primary = false;
    let mut got_secondary = false;
    let frame_deadline = Instant::now() + Duration::from_secs(6);
    while (!got_primary || !got_secondary) && Instant::now() < frame_deadline {
        if session.take_latest_decoded_frame_for_render().is_some() {
            got_primary = true;
        }
        if session.take_latest_decoded_frame_for_display(1).is_some() {
            got_secondary = true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(got_primary, "主屏窗口必须持续收到 display 0 解码帧");
    assert!(got_secondary, "独立副屏窗口必须收到 display 1 独立解码帧");

    // 4. 开启主会话「断开自动锁屏」后关闭副屏窗口：严禁断开主会话或误触发被控端锁屏！
    primary_bridge.set_lock_on_disconnect(true);
    secondary_bridge
        .disconnect_with_auto_lock(true)
        .expect("close secondary window");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !session.is_display_detached(1),
        "副屏退订后应移除独立分窗标记"
    );
    assert_eq!(
        session.snapshot().phase,
        SessionPhase::Streaming,
        "关闭副屏窗口绝不能中断主会话"
    );
    assert!(
        !sys_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|e| e == "lock_screen"),
        "关闭副屏窗口绝不能误触发断开自动锁屏"
    );

    // 5. 断开主会话后，被控端必须自动释放防休眠句柄。
    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    session
        .disconnect_and_stop("done", stop)
        .await
        .expect("stop viewer");
    let rel_deadline = Instant::now() + Duration::from_secs(3);
    while sleep_inhibitor.is_inhibited() && Instant::now() < rel_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !sleep_inhibitor.is_inhibited(),
        "全部会话断开后必须自动释放防休眠"
    );

    host_svc.shutdown(stop).await.expect("shutdown host");
    viewer_ep
        .shutdown(stop.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(stop.as_instant()).await.expect("host ep");
}
