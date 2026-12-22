//! Wave-3B 回归测试：覆盖本机双栏文件浏览与目录创建安全校验、`TransferManager` 暂停/恢复/取消/清空状态机、
//! `DesktopUiBridge` 快速启动应用持久化与窗口指令派发，以及 `LiveViewerSession` 协商档位同步/音量/锁屏/退出关窗闭环。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::unbounded;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DisplayModeDescriptor, FileTransferService, InstalledAppDescriptor, StreamNegotiation,
    ViewerConnectRequest,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
        TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceId, DeviceOs, EndpointIdentity,
    QuickLaunchApp, StreamProfile, TransferDirection, TransferState, TransferTask,
    TransferTaskSpec, TransportPathKind, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::{
    BulkFrame, DatagramPacket, FileBrowserFrame, FileTransferFrame, RemoteFsEntryKind,
    VideoFrameHeader,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

use nndesk_desktop::{
    file_browser_client::{
        create_local_dir, join_remote_path, list_local_dir, list_local_roots, remote_path_basename,
    },
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    transfer_manager::{TransferManager, wait_if_paused},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

/// 校验本机盘符/快捷目录枚举、子目录排序（文件夹优先于文件）以及安全新建目录与非法名拦截。
#[test]
fn local_fs_listing_sorting_and_mkdir_validation() {
    let roots = list_local_roots().expect("list_local_roots should succeed");
    assert!(
        !roots.entries.is_empty(),
        "本机根目录列表应至少包含一个盘符或根目录"
    );

    let tmp = TempDir::new().expect("temp dir");
    let root_str = tmp.path().to_string_lossy().into_owned();

    // 故意乱序创建文件与文件夹，验证目录优先且按字母排序。
    std::fs::write(tmp.path().join("zeta.txt"), b"hello").expect("write zeta");
    std::fs::write(tmp.path().join("alpha.txt"), b"world").expect("write alpha");
    let created_b = create_local_dir(&root_str, "beta_dir").expect("create beta_dir");
    let created_a = create_local_dir(&root_str, "Alpha_Dir").expect("create Alpha_Dir");
    assert!(std::path::Path::new(&created_a).is_dir());
    assert!(std::path::Path::new(&created_b).is_dir());

    let listing = list_local_dir(&root_str).expect("list temp dir");
    assert_eq!(listing.entries.len(), 4);
    assert_eq!(listing.entries[0].kind, RemoteFsEntryKind::Directory);
    assert_eq!(listing.entries[0].name, "Alpha_Dir");
    assert_eq!(listing.entries[1].kind, RemoteFsEntryKind::Directory);
    assert_eq!(listing.entries[1].name, "beta_dir");
    assert_eq!(listing.entries[2].kind, RemoteFsEntryKind::File);
    assert_eq!(listing.entries[2].name, "alpha.txt");
    assert_eq!(listing.entries[3].kind, RemoteFsEntryKind::File);
    assert_eq!(listing.entries[3].name, "zeta.txt");

    // 校验非法路径穿越、路径分隔符与 Windows 保留名均被严格拦截。
    assert!(create_local_dir(&root_str, "..").is_err());
    assert!(create_local_dir(&root_str, "bad/name").is_err());
    assert!(create_local_dir(&root_str, "bad\\name").is_err());
    assert!(create_local_dir(&root_str, "CON").is_err());

    // 校验跨平台远端路径拼接与基名提取。
    assert_eq!(
        join_remote_path(r"C:\Users\Demo", "docs"),
        r"C:\Users\Demo\docs"
    );
    assert_eq!(join_remote_path("/home/demo", "docs"), "/home/demo/docs");
    assert_eq!(
        remote_path_basename(r"D:\Work\report.pdf").as_deref(),
        Some("report.pdf")
    );
    assert_eq!(
        remote_path_basename("/var/log/app.log").as_deref(),
        Some("app.log")
    );
}

/// 校验 `TransferManager` 的单任务与批量暂停、恢复、取消、重试目标查询及清空终态记录闭环。
#[test]
fn transfer_manager_pause_resume_cancel_and_clear_transitions() {
    let service = Arc::new(FileTransferService::new());
    let mgr = TransferManager::new(service);

    let mut t1 = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "a.bin".to_owned(),
            local_path: "/tmp/a.bin".to_owned(),
            remote_path: "/remote/a.bin".to_owned(),
            total_bytes: 1024,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("task 1");
    t1.transition_to(TransferState::InProgress, Utc::now())
        .expect("t1 in progress");
    let id1 = t1.id;
    let ctrl1 = mgr.register_tracked_task(
        t1,
        None,
        "peer-ep-1".to_owned(),
        Some("/remote".to_owned()),
        TransportPathKind::DirectLan,
    );

    let mut t2 = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Download,
            file_name: "b.bin".to_owned(),
            local_path: "/tmp/b.bin".to_owned(),
            remote_path: "/remote/b.bin".to_owned(),
            total_bytes: 2048,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("task 2");
    t2.transition_to(TransferState::InProgress, Utc::now())
        .expect("t2 in progress");
    let id2 = t2.id;
    let ctrl2 = mgr.register_tracked_task(
        t2,
        None,
        "peer-ep-1".to_owned(),
        Some("/tmp".to_owned()),
        TransportPathKind::Relay,
    );

    // 单任务暂停与恢复。
    mgr.pause_transfer(id1).expect("pause t1");
    assert!(ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        mgr.list_progress_items()
            .into_iter()
            .find(|i| i.task.id == id1)
            .expect("t1 present")
            .task
            .state,
        TransferState::Paused
    );

    mgr.resume_transfer(id1).expect("resume t1");
    assert!(!ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        mgr.list_progress_items()
            .into_iter()
            .find(|i| i.task.id == id1)
            .expect("t1 present")
            .task
            .state,
        TransferState::InProgress
    );

    // 批量暂停与批量恢复。
    mgr.pause_all().expect("pause all");
    assert!(ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert!(ctrl2.paused.load(std::sync::atomic::Ordering::Acquire));
    mgr.resume_all().expect("resume all");
    assert!(!ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert!(!ctrl2.paused.load(std::sync::atomic::Ordering::Acquire));

    // 取消单任务并核验重试元数据。
    mgr.cancel_transfer(id2).expect("cancel t2");
    assert!(ctrl2.cancel_flag.load(std::sync::atomic::Ordering::Acquire));
    let retry = mgr
        .retry_meta(id2)
        .expect("retry meta for cancelled download");
    assert_eq!(retry.direction, TransferDirection::Download);
    assert_eq!(retry.remote_path, "/remote/b.bin");

    // 清理终态仅移除已取消的 t2，保留进行中的 t1。
    mgr.clear_finished().expect("clear finished");
    let remaining = mgr.list_progress_items();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].task.id, id1);

    // 批量取消并再次清空全部终态记录。
    mgr.cancel_all().expect("cancel all");
    mgr.clear_finished().expect("clear all finished");
    assert!(mgr.list_progress_items().is_empty());
}

/// 先核对文件传输命令，再发起异步建链，避免后续状态通知干扰不同窗口的断言。
#[test]
fn desktop_ui_bridge_persists_quick_apps_and_opens_file_transfer_window() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let tmp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf()).expect("layout");
    let desktop = rt
        .block_on(DesktopRuntime::start(rt.handle().clone(), layout, true))
        .expect("start desktop runtime");
    let cmd_rx = desktop
        .take_window_command_receiver()
        .expect("window command rx");

    let target_ep = EndpointIdentity::parse("wave3b_quick_app_peer_0123456789abcdef").expect("ep");
    let device = rt
        .block_on(
            desktop
                .directory
                .add_device("办公主力机", target_ep, DeviceOs::Windows),
        )
        .expect("add device");

    let bridge = desktop.ui_bridge();
    let app_id = Uuid::new_v4();
    let quick_app = QuickLaunchApp {
        launch_mode: Default::default(),
        app_id: None,
        id: app_id,
        name: "记事本".to_owned(),
        executable_path: r"C:\Windows\System32\notepad.exe".to_owned(),
        args: vec!["notes.txt".to_owned()],
        icon_key: Some("editor".to_owned()),
    };

    let updated = bridge
        .upsert_quick_app(device.id, quick_app.clone())
        .expect("upsert quick app");
    assert_eq!(updated.quick_apps.len(), 1);
    assert_eq!(updated.quick_apps[0].name, "记事本");

    // 重新查询设备列表确认已真正落盘 SQLite。
    let reloaded = bridge
        .devices()
        .into_iter()
        .find(|d| d.id == device.id)
        .expect("device reloaded");
    assert_eq!(reloaded.quick_apps.len(), 1);
    assert_eq!(reloaded.quick_apps[0].id, app_id);

    let standalone = nndesk_domain::QuickAppLaunchMode::StandaloneApp;
    let first = QuickLaunchApp {
        id: Uuid::new_v4(),
        launch_mode: standalone,
        app_id: Some("notepad".into()),
        ..quick_app.clone()
    };
    let second = QuickLaunchApp {
        id: Uuid::new_v4(),
        name: "编辑器".into(),
        executable_path: "editor.exe".into(),
        app_id: Some("editor".into()),
        ..first.clone()
    };
    bridge
        .batch_add_quick_apps(device.id, standalone, vec![first.clone(), second.clone()])
        .unwrap();
    bridge
        .set_device_last_app_tab(device.id, standalone)
        .unwrap();
    assert!(
        bridge
            .reorder_quick_apps(device.id, standalone, vec![first.id])
            .is_err()
    );
    let sorted = bridge
        .reorder_quick_apps(device.id, standalone, vec![second.id, first.id])
        .unwrap();
    assert_eq!(sorted.last_app_tab, standalone);
    assert_eq!(
        sorted.quick_apps_for_mode(standalone).next().unwrap().id,
        second.id
    );
    bridge.remove_quick_app(device.id, first.id).unwrap();
    let remaining = bridge.remove_quick_app(device.id, second.id).unwrap();
    assert_eq!(remaining.quick_apps, vec![quick_app.clone()]);
    bridge
        .set_device_last_app_tab(device.id, Default::default())
        .unwrap();

    // 删除快速启动应用并验证持久化同步移除。
    let after_remove = bridge
        .remove_quick_app(device.id, app_id)
        .expect("remove quick app");
    assert!(after_remove.quick_apps.is_empty());
    assert!(bridge.remove_quick_app(device.id, app_id).is_err());
    let mut lan = nndesk_domain::Device::new(
        "临时电脑",
        EndpointIdentity::parse("test-lan-12345").unwrap(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .unwrap();
    lan.discovery_source = nndesk_domain::DeviceDiscoverySource::LanMdns;
    desktop.set_cached_devices(vec![device.clone(), lan.clone()]);
    let saved = bridge
        .upsert_quick_app(lan.id, quick_app)
        .expect("persist mDNS device");
    assert_eq!(saved.id, lan.id);
    assert_eq!(
        saved.discovery_source,
        nndesk_domain::DeviceDiscoverySource::Saved
    );
    assert!(
        bridge
            .devices()
            .iter()
            .any(|item| item.id == lan.id && item.quick_apps.len() == 1)
    );

    // 校验打开独立双栏文件传输窗口指令已投递到 GPUI 窗口编排通道。
    bridge
        .open_file_transfer_window(device.id)
        .expect("open file transfer window");
    let cmd = cmd_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive window command");
    assert!(matches!(
        cmd,
        WindowCommand::OpenFileTransferWindow { device_id } if device_id == device.id
    ));

    let mut missing_id = first.clone();
    missing_id.app_id = None;
    assert!(
        bridge
            .launch_standalone_app(device.id, missing_id)
            .unwrap_err()
            .contains("stable identifier")
    );
    assert!(cmd_rx.is_empty());
    bridge
        .launch_standalone_app(device.id, first.clone())
        .expect("受理独立应用请求");
    let WindowCommand::Standalone(command) = cmd_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("派发单应用窗口命令")
    else {
        panic!("单独打开不能派发桌面窗口命令");
    };
    let nndesk_desktop::windowing::StandaloneCommand::Upsert {
        snapshot,
        bridge,
        frames,
        ..
    } = *command
    else {
        panic!("首次启动应创建独立应用窗口");
    };
    assert_eq!(snapshot.app_name, first.name);
    assert!(matches!(
        snapshot.status,
        nndesk_ui::StandaloneAppWindowStatus::Connecting { .. }
    ));
    assert!(snapshot.stream_slot.is_none());
    assert!(frames.is_none());
    bridge.detach_and_close();

    rt.block_on(
        desktop.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
            Duration::from_secs(4),
        )),
    )
    .expect("shutdown desktop runtime");
}

/// 校验 `LiveViewerSession` 与 `DesktopSessionBridge` 的锁屏开关、音量夹紧、显示模式/应用列表缓存与退出关窗指令。
#[tokio::test]
async fn viewer_session_bridge_wiring_volume_lock_apps_and_close_window() {
    let tmp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback endpoint"),
    );
    let target_ep = EndpointIdentity::parse("wave3b_viewer_peer_0123456789abcdef").expect("ep");
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(target_ep),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: b"123456".to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "wave3b-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let endpoint_port: Arc<dyn TransportEndpoint> = endpoint.clone();
    let ft = Arc::new(FileTransferService::new());
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "测试被控机".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: endpoint_port,
        request: req,
        file_transfer: Arc::clone(&ft),
        clipboard: None,
        diagnostics_dir: tmp.path().to_path_buf(),
        prefer_hardware_decoder: true,
        enable_audio_playback: false,
    })
    .expect("create viewer session");

    let (win_tx, win_rx) = unbounded();
    let mgr = TransferManager::new(ft);
    let bridge = DesktopSessionBridge::with_desktop_hooks(Arc::clone(&session), win_tx, mgr);

    // 1. 音量夹紧与实时读取。
    bridge.set_audio_volume(0.35).expect("set volume");
    assert!((bridge.audio_volume() - 0.35).abs() < 1e-4);
    bridge.set_audio_volume(1.8).expect("clamp high volume");
    assert!((bridge.audio_volume() - 1.0).abs() < 1e-4);

    // 2. 自动锁屏标记原子消费语义（防止原生关闭与菜单退出双路径重复下发）。
    bridge.set_lock_on_disconnect(true);
    assert!(session.lock_on_disconnect());
    assert!(session.take_lock_on_disconnect());
    assert!(!session.lock_on_disconnect());

    // 3. 远端显示器可选模式与已安装应用等待器。
    session.update_display_modes(
        0,
        vec![DisplayModeDescriptor {
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        }],
    );
    let modes = bridge.available_display_modes(0);
    assert_eq!(modes.len(), 1);
    assert_eq!(modes[0].refresh_hz, 144);

    let apps_rx = session.register_installed_apps_waiter();
    session.update_installed_apps(vec![InstalledAppDescriptor {
        name: "VS Code".to_owned(),
        executable_path: r"C:\Program Files\Microsoft VS Code\Code.exe".to_owned(),
        icon_key: None,
    }]);
    let apps = apps_rx.await.expect("installed apps waiter notified");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "VS Code");
    session.update_apps_catalog_v2(vec![nndesk_application::AppCatalogEntryV2 {
        name: "记事本".into(),
        english_name: Some("Notepad".into()),
        executable_path: "notepad.exe".into(),
        is_running: true,
        window_titles: vec!["笔记".into()],
        icon_key: None,
    }]);
    let enhanced = session.cached_apps_catalog_v2();
    assert_eq!(enhanced[0].english_name.as_deref(), Some("Notepad"));
    assert!(enhanced[0].is_running);
    assert_eq!(enhanced[0].window_titles, ["笔记"]);
    assert_eq!(session.cached_installed_apps()[0].name, "记事本");

    // 4. 协商降级同步回会话配置，避免重启或快照失真。
    session.sync_profile_from_negotiated(&StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 8000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    });

    // 5. 主动断开应向 GPUI 窗口线程派发 `CloseSessionWindow` 避免窗口冻结停留。
    let sid = session.session_id();
    bridge.disconnect("test exit").expect("disconnect");
    let cmd = tokio::task::spawn_blocking(move || win_rx.recv_timeout(Duration::from_secs(3)))
        .await
        .expect("join")
        .expect("receive close window command");
    assert!(matches!(
        cmd,
        WindowCommand::CloseSessionWindow { session_id } if session_id == sid
    ));

    let _ = endpoint
        .shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await;
}

/// 构造用于暂停/恢复/取消竞态回归测试的进行中上传任务。
fn make_in_progress_upload_task() -> TransferTask {
    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "race.bin".to_owned(),
            local_path: "/tmp/race.bin".to_owned(),
            remote_path: "/remote/race.bin".to_owned(),
            total_bytes: 1024 * 1024,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("create task");
    task.transition_to(TransferState::InProgress, Utc::now())
        .expect("transition to in progress");
    task
}

#[path = "suites/wave3b_pause_and_dir_upload.rs"]
mod wave3b_pause_and_dir_upload;
#[path = "suites/wave3b_reject_and_active_state.rs"]
mod wave3b_reject_and_active_state;
