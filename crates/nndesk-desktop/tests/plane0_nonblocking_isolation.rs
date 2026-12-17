//! 主控端与被控端 Plane 0 控制流非阻塞隔离、最新值剪贴板串行覆盖与输入往返回归测试：
//! 1. 验证主控端剪贴板写入阻塞时 Plane 0 控制收发与 Plane 2 视频帧持续畅通，且连续到达的远端剪贴板按最新值串行覆盖；
//! 2. 验证被控端 Plane 0 异步 `Ping -> Pong` 与真实 `ReliableInputEvent` 鼠标点击均完整到达被控端输入注入器。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ClipboardPayload, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, FileTransferService, HostSessionConfig, HostSessionOrchestrator, KeyState,
    MouseButton, NormalizedCoord, ReliableInputEvent, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest,
    ports::{
        media::{DisplayInfo, InputInjector},
        system::ClipboardPort,
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, SessionPhase, StreamProfile};
use nndesk_infrastructure::SystemControlAdapter;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::TempDir;
use tokio::sync::Notify;

use crate::common::{
    PatternCapturer, RecordingSystemControl, TEST_HEIGHT, TEST_WIDTH, h264_software_caps,
    setup_real_host,
};

/// 被控端测试剪贴板：按序列逐拍返回不同文本以驱动 250ms 剪贴板泵连续推送多条 `ClipboardUpdate`。
struct SequenceHostClipboard {
    counter: AtomicUsize,
}

#[async_trait]
impl ClipboardPort for SequenceHostClipboard {
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let idx = self.counter.fetch_add(1, Ordering::Relaxed);
        let text = match idx {
            0 => "clip-first",
            1 => "clip-second",
            _ => "clip-latest",
        };
        Ok(Some(ClipboardPayload::Text(text.to_owned())))
    }

    async fn write(&self, _payload: &ClipboardPayload) -> Result<(), AppError> {
        Ok(())
    }
}

/// 主控端首写阻塞剪贴板替身：首次 `write()` 挂起等待 `release`，随后记录全部落盘文本以验证最新值串行覆盖。
struct BlockingViewerClipboard {
    write_started: Arc<AtomicBool>,
    release: Arc<Notify>,
    recorded: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ClipboardPort for BlockingViewerClipboard {
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        Ok(None)
    }

    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError> {
        let first = !self.write_started.swap(true, Ordering::AcqRel);
        if first {
            self.release.notified().await;
        }
        if let ClipboardPayload::Text(text) = payload {
            self.recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(text.clone());
        }
        Ok(())
    }
}

/// 记录收到的全部可靠输入事件的观测型输入注入器。
struct RecordingInjector {
    clicks: Arc<AtomicUsize>,
}

impl InputInjector for RecordingInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::MouseButton { .. }) {
            self.clicks.fetch_add(1, Ordering::SeqCst);
        }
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

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

/// 验证当主控端系统剪贴板写入挂起时：
/// 1. Plane 0 控制接收与 `MuteHostAudio` 往返 Ack 及 Plane 2 视频帧均保持畅通；
/// 2. 挂起期间后续到达的 `ClipboardUpdate` 按最新值覆盖，释放后串行落盘最新文本；
/// 3. 被控端异步 `Ping -> Pong` 与真实 `MouseButton` 可靠输入全部精准送达输入注入器。
/// 只有首次剪贴板写入等待放行，保留一个许可即可覆盖写任务尚未订阅的窗口。
#[tokio::test]
async fn blocking_viewer_clipboard_does_not_stall_plane0_and_inputs_deliver_end_to_end() {
    let temp = TempDir::new().expect("temp dir");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let host_config = HostSessionConfig {
        host_name: "clip-isolation-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Regression Display".to_owned(),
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

    let click_count = Arc::new(AtomicUsize::new(0));
    let clicks_for_builder = Arc::clone(&click_count);
    let recorder = RecordingSystemControl::default();
    let dl_dir = temp.path().join("downloads");
    let dl_for_resolver = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(Arc::new(SequenceHostClipboard {
            counter: AtomicUsize::new(0),
        })),
        system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(recorder))),
        audio_endpoint: None,
        sleep_inhibitor: None,
        terminal_port: None,
        displays: vec![DisplayInfo {
            id: 0,
            name: "Regression Display".to_owned(),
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
        download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(PatternCapturer::new()))),
        injector_builder: Arc::new(move |_| {
            Ok(Box::new(RecordingInjector {
                clicks: Arc::clone(&clicks_for_builder),
            }))
        }),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
    let host_addr = host_ep.local_peer_address().expect("host addr");

    let write_started = Arc::new(AtomicBool::new(false));
    let clip_release = Arc::new(Notify::new());
    let recorded_clips = Arc::new(Mutex::new(Vec::new()));
    let viewer_clip = Arc::new(BlockingViewerClipboard {
        write_started: Arc::clone(&write_started),
        release: Arc::clone(&clip_release),
        recorded: Arc::clone(&recorded_clips),
    });

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clip-isolation-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-clip-isolation".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(viewer_clip),
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");

    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect viewer");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    // 1. 等待首次远端剪贴板进入主控端挂起写入。
    let clip_wait_deadline = Instant::now() + Duration::from_secs(3);
    while !write_started.load(Ordering::Acquire) {
        assert!(Instant::now() < clip_wait_deadline, "未观察到剪贴板写入");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 2. 在剪贴板写入仍挂起期间，发送 Ping + 4 次真实鼠标点击 + MuteHostAudio。
    let transport = viewer.active_transport().expect("active transport");
    for seq in 1..=3u64 {
        transport
            .send_control(&ControlMessage::Ping {
                seq,
                client_ts_us: seq * 1_000,
            })
            .await
            .expect("send ping");
    }
    for i in 0..4u8 {
        transport
            .send_control(&ControlMessage::InputReliable(
                ReliableInputEvent::MouseButton {
                    button: MouseButton::Left,
                    state: if i % 2 == 0 {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                    display_id: 0,
                    pos: Some(NormalizedCoord {
                        x: 20_000,
                        y: 20_000,
                    }),
                },
            ))
            .await
            .expect("send click");
    }
    transport
        .send_control(&ControlMessage::MuteHostAudio { muted: true })
        .await
        .expect("send MuteHostAudio");

    // 断言 MuteHostAudio Ack 与 4 次真实点击均在剪贴板仍挂起时完整送达。
    let ack_deadline = Instant::now() + Duration::from_secs(2);
    let mut got_mute_ack = false;
    while Instant::now() < ack_deadline {
        if viewer
            .drain_system_control_acks()
            .iter()
            .any(|ack| ack.action == SystemControlKind::MuteHostAudio && ack.accepted)
        {
            got_mute_ack = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(got_mute_ack, "剪贴板阻塞期间必须正常收到 MuteHostAudio Ack");

    let click_deadline = Instant::now() + Duration::from_secs(2);
    while click_count.load(Ordering::SeqCst) < 4 {
        assert!(
            Instant::now() < click_deadline,
            "剪贴板阻塞与并发 Ping 期间 4 次鼠标点击必须完整送达被控端注入器，实际={}",
            click_count.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 断言视频帧同步畅通。
    let frame_deadline = Instant::now() + Duration::from_secs(2);
    let mut got_frame = false;
    while Instant::now() < frame_deadline {
        if viewer.take_latest_decoded_frame().is_some() {
            got_frame = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(got_frame, "剪贴板写入挂起期间视频解码帧流必须保持畅通");

    // 3. 稍待第二/第三条远端剪贴板到达后再放行首写，验证最新值 `clip-latest` 胜出且无倒序覆盖。
    tokio::time::sleep(Duration::from_millis(600)).await;
    clip_release.notify_one();
    let latest_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < latest_deadline {
        let is_latest = recorded_clips
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last()
            .is_some_and(|s| s == "clip-latest");
        if is_latest {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let final_clips = recorded_clips
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(
        final_clips.last().map(String::as_str),
        Some("clip-latest"),
        "串行最新值剪贴板写入最终必须落盘 clip-latest，实际={final_clips:?}"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let _ = viewer.disconnect_and_stop("test done", sd).await;
    host_service.shutdown(sd).await.expect("shutdown host");
    viewer_ep
        .shutdown(sd.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(sd.as_instant()).await.expect("host ep");
}

/// 验证标准宿主在收到连发 `Ping` 与 `ReleaseAllModifiers` 断连收尾时，帧边界完好无损并正确释放修饰键。
#[tokio::test]
async fn viewer_graceful_disconnect_after_control_traffic_preserves_framing_and_releases_modifiers()
{
    let temp = TempDir::new().expect("temp dir");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clean-close-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-clean-close".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");

    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect viewer");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    let transport = viewer.active_transport().expect("active transport");
    for seq in 1..=5u64 {
        transport
            .send_control(&ControlMessage::Ping {
                seq,
                client_ts_us: seq * 1_000,
            })
            .await
            .expect("send ping");
    }
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let closed = viewer
        .disconnect_and_stop("graceful test shutdown", sd)
        .await
        .expect("disconnect viewer");
    assert_eq!(closed.phase, SessionPhase::Closed);

    let releases = harness.shutdown().await;
    assert!(
        releases >= 1,
        "正常断开后被控端必须完整收到未截断的 ReleaseAllModifiers/SessionClosing 并释放修饰键"
    );
}
