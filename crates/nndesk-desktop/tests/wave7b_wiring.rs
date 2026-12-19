//! Wave 7B 桌面端接线回归测试：
//! 1. `set_host_muted` 经 Plane 0 `ControlMessage::MuteHostAudio` 真实驱动被控端 `SystemControlAdapter`
//!    并在断链时自动恢复连接前静音态，同时验证跨窗一键唤起文件传输与端口映射抽屉命令；
//! 2. `DesktopUiBridge` 端口映射 4 项桥接方法（无会话静默停用保存、建链后启停真实 Plane 3 TCP 隧道、
//!    活跃会话新增即激活、删除先停监听再删规则）。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::unbounded;
use nndesk_application::{
    AuthMethod, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ports::{storage::DeviceRepository, transport::TransportEndpoint},
};
use nndesk_desktop::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    transfer_manager::TransferManager,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceId, DeviceOs, SessionPhase, StreamProfile,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::build_share_ticket;
use nndesk_ui::{SessionCommandBridge, SessionLaunchRequest};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::common::{h264_software_caps, setup_real_host};

#[tokio::test]
async fn host_mute_audio_end_to_end_restores_on_exit_and_drawer_commands_route_device_id() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");
    let dev_id = DeviceId::new();

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "mute-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: Some(dev_id),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "mute-viewer".to_owned(),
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
        .expect("connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    let (cmd_tx, cmd_rx) = unbounded();
    let tm = TransferManager::new(Arc::new(FileTransferService::new()));
    let bridge = DesktopSessionBridge::with_desktop_hooks(Arc::clone(&viewer), cmd_tx, tm);

    // 1. 验证 open_file_transfer 打开独立双栏文件传输窗、open_port_forward 唤起精准端口映射抽屉
    bridge.open_file_transfer().expect("open file transfer");
    bridge.open_port_forward().expect("open port forward");
    assert!(matches!(
        cmd_rx.try_recv().expect("file transfer window cmd"),
        WindowCommand::OpenFileTransferWindow { device_id } if device_id == dev_id
    ));
    assert!(matches!(
        cmd_rx.try_recv().expect("port forward drawer cmd"),
        WindowCommand::OpenConsolePortForwardDrawer { device_id: Some(id) } if id == dev_id
    ));

    // 2. 下发真实被控端静音指令，核验被控端 SystemControlBackend 收到 MuteHostAudio(true)
    bridge.set_host_muted(true).expect("mute host speaker");
    assert!(viewer.is_host_muted());
    let mute_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if evs.iter().any(|e| e == "host_audio_muted:true") {
            break;
        }
        assert!(
            Instant::now() < mute_deadline,
            "被控端未收到真实 MuteHostAudio(true) 指令：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 3. 会话断开后，被控端必须通过 restore_safe_defaults / Guard 自动恢复原始未静音状态
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("mute done", sd).await;
    let restore_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if evs.iter().any(|e| e == "host_audio_muted:false") {
            break;
        }
        assert!(
            Instant::now() < restore_deadline,
            "会话断开后被控端未自动恢复原始扬声器静音状态：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = harness.shutdown().await;
}

#[test]
fn ui_bridge_port_forward_crud_toggle_and_remove_lifecycle() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let temp = TempDir::new().expect("temp");
    let layout = DataDirLayout::from_root(temp.path().join("desktop")).expect("layout");

    let desktop_rt = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout,
            true,
        ))
        .expect("start desktop runtime");
    let peer_harness = tokio_rt.block_on(setup_real_host(
        temp.path().join("peer-dl"),
        AccessPolicy::default(),
    ));

    // 启动本地 Echo TCP 目标服务
    let (echo_port, echo_task) = tokio_rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
        let port = listener.local_addr().expect("echo addr").port();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = sock.read(&mut buf).await {
                        if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, task)
    });

    let peer_ep = peer_harness.host_ep.local_endpoint_id();
    let peer_dev = Device::new("pf-peer", peer_ep, DeviceOs::Windows, Utc::now()).expect("device");
    let dev_id = peer_dev.id;
    tokio_rt
        .block_on(desktop_rt.device_repo.save_device(&peer_dev))
        .expect("save device");

    let ui_bridge = desktop_rt.ui_bridge();
    let free_port_1 = tokio_rt.block_on(async {
        TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe port 1")
            .local_addr()
            .expect("addr 1")
            .port()
    });

    // 1. 未建立远控会话时添加规则：必须以 enabled=false 保存且 active_local_addr=None，不得伪造监听
    let saved_offline = ui_bridge
        .add_port_forward_rule(dev_id, free_port_1, "127.0.0.1".to_owned(), echo_port)
        .expect("add offline rule");
    assert!(!saved_offline.rule.enabled);
    assert!(saved_offline.active_local_addr.is_none());
    let rule1_id = saved_offline.rule.id;
    assert!(
        ui_bridge
            .toggle_port_forward_rule(dev_id, rule1_id, true)
            .is_err(),
        "未连接设备时启用端口映射必须返回可读错误"
    );

    // 2. 建立真实会话后通过 toggle 启用隧道，并真实收发 TCP 字节验证
    let peer_addr = peer_harness
        .host_ep
        .local_peer_address()
        .expect("peer addr");
    let ticket = build_share_ticket(
        peer_addr,
        Some("pf-peer".to_owned()),
        Some(DeviceOs::Windows),
    )
    .expect("ticket");
    let session = desktop_rt
        .launch_viewer_session(SessionLaunchRequest {
            device_id: Some(dev_id),
            target_input: ticket,
            credential: Some(peer_harness.pin.clone()),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch session");
    let wait_conn = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        assert!(
            snap.phase != SessionPhase::Failed && Instant::now() < wait_conn,
            "等待会话建链失败或超时：{snap:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let enabled_view = ui_bridge
        .toggle_port_forward_rule(dev_id, rule1_id, true)
        .expect("enable rule 1");
    assert!(enabled_view.rule.enabled);
    let bound_str = enabled_view
        .active_local_addr
        .clone()
        .expect("active local addr present");
    assert!(
        ui_bridge
            .port_forward_rules()
            .iter()
            .any(|v| v.rule.id == rule1_id && v.active_local_addr.as_deref() == Some(&bound_str))
    );

    tokio_rt.block_on(async {
        let mut client = TcpStream::connect(&bound_str)
            .await
            .expect("connect forwarded port");
        let payload = b"wave7b-ui-bridge-tunnel";
        client.write_all(payload).await.expect("write");
        let mut resp = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(4), client.read_exact(&mut resp))
            .await
            .expect("read timeout")
            .expect("read bytes");
        assert_eq!(resp, payload);
    });

    // 3. 停用规则 1：监听器立即停止
    let disabled_view = ui_bridge
        .toggle_port_forward_rule(dev_id, rule1_id, false)
        .expect("disable rule 1");
    assert!(!disabled_view.rule.enabled);
    assert!(disabled_view.active_local_addr.is_none());

    // 4. 在活跃会话期间直接新增规则 2：立刻监听激活，随后删除并校验规则与监听一并清除
    let free_port_2 = tokio_rt.block_on(async {
        TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe port 2")
            .local_addr()
            .expect("addr 2")
            .port()
    });
    let added_online = ui_bridge
        .add_port_forward_rule(dev_id, free_port_2, String::new(), echo_port)
        .expect("add online rule");
    assert!(added_online.rule.enabled);
    assert_eq!(added_online.rule.target_host, "127.0.0.1");
    assert!(added_online.active_local_addr.is_some());

    ui_bridge
        .remove_port_forward_rule(added_online.rule.id)
        .expect("remove rule 2");
    ui_bridge
        .remove_port_forward_rule(rule1_id)
        .expect("remove rule 1");
    assert!(ui_bridge.port_forward_rules().is_empty());

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = tokio_rt.block_on(session.disconnect_and_stop("pf crud done", sd));
    echo_task.abort();
    let _ = tokio_rt.block_on(peer_harness.shutdown());
    tokio_rt
        .block_on(desktop_rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown desktop runtime");
}

/// 验证会话守卫在关闭断连音频恢复时调用 `discard_saved_audio_state()`，
/// 并在恢复/丢弃失败及静音操作失败后保留 `host_muted_touched` 供重试。
#[test]
fn host_power_session_guard_discards_audio_when_restore_disabled_and_retains_on_failure() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nndesk_application::{
        AppError, RemotePowerAction,
        ports::system::{HostPlatformCapabilities, HostPowerControlPort},
    };
    use nndesk_desktop::host_control::HostPowerSessionGuard;

    #[derive(Default)]
    struct TrackingPower {
        restore_calls: AtomicUsize,
        discard_calls: AtomicUsize,
        fail_restore: AtomicBool,
        fail_discard: AtomicBool,
        fail_mute: AtomicBool,
        baseline_retained: AtomicBool,
    }

    impl HostPowerControlPort for TrackingPower {
        fn capabilities(&self) -> HostPlatformCapabilities {
            HostPlatformCapabilities::default()
        }

        fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
            Ok(())
        }

        fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
            Ok(())
        }

        fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
            Ok(())
        }

        fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
            if self.fail_mute.load(Ordering::SeqCst) {
                // 模拟适配器已保存恢复基线，但部分写入/回滚最终失败。
                self.baseline_retained.store(true, Ordering::SeqCst);
                return Err(AppError::InvalidState(
                    "simulated partial mute failure".to_owned(),
                ));
            }
            Ok(())
        }

        fn restore_host_audio_state(&self) -> Result<(), AppError> {
            self.restore_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_restore.load(Ordering::SeqCst) {
                Err(AppError::InvalidState(
                    "simulated restore failure".to_owned(),
                ))
            } else {
                Ok(())
            }
        }

        fn discard_saved_audio_state(&self) -> Result<(), AppError> {
            self.discard_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_discard.load(Ordering::SeqCst) {
                Err(AppError::InvalidState(
                    "simulated discard failure".to_owned(),
                ))
            } else {
                Ok(())
            }
        }
    }

    // 1. Restore disabled: disconnect discards baseline, never calls restore, clears touched on success.
    let keep_power = Arc::new(TrackingPower::default());
    let keep_guard =
        HostPowerSessionGuard::new(Arc::clone(&keep_power) as Arc<dyn HostPowerControlPort>);
    keep_guard.set_host_audio_muted_state(true);
    keep_guard.set_restore_host_audio_on_disconnect(false);
    keep_guard.restore_safe_defaults();
    assert_eq!(keep_power.restore_calls.load(Ordering::SeqCst), 0);
    assert_eq!(keep_power.discard_calls.load(Ordering::SeqCst), 1);
    assert!(!keep_guard.has_pending_restore());
    assert!(
        keep_guard.is_host_audio_muted(),
        "discard 只释放基线，不能谎报设备已经取消静音"
    );
    keep_guard.restore_safe_defaults();
    assert_eq!(keep_power.discard_calls.load(Ordering::SeqCst), 1);

    // 2. Restore failure retains touched flag for retry and clears only after subsequent success.
    let retry_power = Arc::new(TrackingPower::default());
    let retry_guard =
        HostPowerSessionGuard::new(Arc::clone(&retry_power) as Arc<dyn HostPowerControlPort>);
    retry_guard.set_host_audio_muted_state(true);
    retry_power.fail_restore.store(true, Ordering::SeqCst);
    retry_guard.restore_safe_defaults();
    assert_eq!(retry_power.restore_calls.load(Ordering::SeqCst), 1);
    assert!(retry_guard.has_pending_restore());
    retry_power.fail_restore.store(false, Ordering::SeqCst);
    retry_guard.restore_safe_defaults();
    assert_eq!(retry_power.restore_calls.load(Ordering::SeqCst), 2);
    assert!(!retry_guard.has_pending_restore());
    assert!(!retry_guard.is_host_audio_muted());

    // 3. Discard failure retains touched flag so Drop/retry can still discard before unmuting.
    let discard_power = Arc::new(TrackingPower::default());
    let discard_guard =
        HostPowerSessionGuard::new(Arc::clone(&discard_power) as Arc<dyn HostPowerControlPort>);
    discard_guard.set_host_audio_muted_state(true);
    discard_guard.set_restore_host_audio_on_disconnect(false);
    discard_power.fail_discard.store(true, Ordering::SeqCst);
    discard_guard.restore_safe_defaults();
    assert_eq!(discard_power.discard_calls.load(Ordering::SeqCst), 1);
    assert_eq!(discard_power.restore_calls.load(Ordering::SeqCst), 0);
    discard_power.fail_discard.store(false, Ordering::SeqCst);
    discard_guard.restore_safe_defaults();
    assert_eq!(discard_power.discard_calls.load(Ordering::SeqCst), 2);

    // 4. Failed mute with a retained adapter baseline must still clean up under either policy.
    for restore_enabled in [true, false] {
        let power = Arc::new(TrackingPower::default());
        power.fail_mute.store(true, Ordering::SeqCst);
        let guard = HostPowerSessionGuard::new(Arc::clone(&power) as Arc<dyn HostPowerControlPort>);
        guard.set_restore_host_audio_on_disconnect(restore_enabled);
        assert!(guard.run_host_mute_operation(true).is_err());
        assert!(power.baseline_retained.load(Ordering::SeqCst));

        guard.restore_safe_defaults();
        assert_eq!(
            power.restore_calls.load(Ordering::SeqCst),
            usize::from(restore_enabled),
            "restore-enabled cleanup must restore a retained baseline"
        );
        assert_eq!(
            power.discard_calls.load(Ordering::SeqCst),
            usize::from(!restore_enabled),
            "restore-disabled cleanup must discard a retained baseline"
        );
    }
}
