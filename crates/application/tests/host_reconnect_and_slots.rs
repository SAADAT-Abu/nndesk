//! 被控端切网重连顶替（QUIC 20s idle timeout 前）与跨会话虚拟显示器槽位归属保护回归测试。
//!
//! 覆盖核心不变量：
//! 1. 同一 `peer_endpoint` 因 Wi-Fi↔5G 切网在旧会话超时前重连时，鉴权通过后立即还原旧会话虚拟屏、
//!    净化缓存拓扑并以 200ms 有界预算关闭黑洞旧连接，随后旧会话滞后 20s 的 `disconnect_session` 或控制请求
//!    绝不误拆新会话已挂载的虚拟屏；
//! 2. 同对端伪造/错误凭据握手失败时，绝不干扰或驱逐既有活跃会话及其虚拟屏；
//! 3. 同对端并发建立免视频 Plane 0+3 轻量工具连接（`supported_codecs = []`）时，与活跃视频远控会话互不误杀；
//! 4. 不同对端禁止抢占交互桌面，原会话主动退出后允许安全复用虚拟屏槽位。
//!
//! @author kongweiguang

#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[path = "support/mod.rs"]
mod support;

/// 注入器的请求只能消费一次，冷却命中和枚举失败后即使不再移动鼠标也必须继续重试。
#[test]
fn topology_resync_survives_cooldown_and_failed_probe() {
    let mut sync = nndesk_application::SessionTopologySyncState::new(1);
    let start = Instant::now();
    let cooldown = Duration::from_secs(1);
    sync.mark_probed(start);
    assert!(!sync.should_probe_drift(start, cooldown, true, false));
    assert!(sync.should_probe_drift(start + cooldown, cooldown, false, false));
    sync.mark_probed(start + cooldown);
    assert!(!sync.should_probe_drift(start + cooldown, cooldown, false, false));
    assert!(sync.should_probe_drift(start + cooldown * 2, cooldown, false, false));
}

/// 已移除设备的最后一帧不能永久阻止输入重同步，同一设备仍需通过采集尺寸校验。
#[test]
fn pending_input_resync_is_not_vetoed_by_a_removed_displays_last_frame() {
    let mut sync = nndesk_application::SessionTopologySyncState::new(1);
    let mut displays = build_host(SpyVirtualDisplayPort::new()).displays();
    let previous = displays[0].clone();
    let mut remaining = previous.clone();
    remaining.id = 1;
    remaining.name = "remaining".into();
    let other = [remaining];
    assert!(!sync.accepts_drift_probe(&previous, &other, |_| false));
    assert!(sync.should_probe_drift(Instant::now(), Duration::from_secs(1), true, true));
    assert!(!sync.accepts_drift_probe(&previous, &[], |_| false));
    assert!(!sync.accepts_drift_probe(&previous, &displays, |_| false));
    assert!(sync.accepts_drift_probe(&previous, &displays, |_| true));
    assert!(sync.accepts_drift_probe(&previous, &other, |_| false));
    displays[0].name = "replacement".into();
    assert!(sync.accepts_drift_probe(&previous, &displays, |_| false));
}

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AppError, AuthMethod, CodecCapabilities, ControlMessage,
    DisplayDescriptor, HostSessionOrchestrator, HostSessionRecord, ShutdownDeadline,
    ViewerConnectRequest,
    host::host_orchestrator::PendingDisplayAttach,
    ports::transport::{ConnectionPurpose, PeerAddress, PeerTransport, TransportEndpoint},
    viewer::handshake::execute_viewer_auth,
};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, StreamProfile, VirtualDisplayMode};

use crate::{
    reconnect_harness::{
        NoopInjector, SlowClosePeerTransport, SpyVirtualDisplayPort, build_host,
        connect_pair_with_host_transport, endpoint_id,
    },
    support::MemoryPeerTransport,
};

/// 旧端点未实现独立拨号时，默认方法必须在调用桌面 connect 之前拒绝。
#[tokio::test]
async fn legacy_endpoint_does_not_downgrade_app_dials() {
    let target = endpoint_id("legacy_target");
    let (client, _server) = support::MemoryEndpoint::pair(endpoint_id("viewer"), target.clone());
    let result = client
        .connect_with_purpose(
            PeerAddress::from_endpoint(target),
            ConnectionPurpose::StandaloneApp,
            Instant::now() + Duration::from_secs(1),
        )
        .await;
    assert!(matches!(result, Err(AppError::Transport(_))));
}

/// 直接驱动鉴权后窗口，既能模拟不发送声明的旧端点，也能检查真实拓扑发送行为。
async fn handshake(
    host: &HostSessionOrchestrator,
    peer: EndpointIdentity,
    pin: &str,
    purpose: ConnectionPurpose,
    mode: AccessMode,
    claim: Option<(uuid::Uuid, u64)>,
) -> Result<(HostSessionRecord, Vec<DisplayDescriptor>), AppError> {
    let target = endpoint_id("host_target");
    let (client, mut server) = MemoryPeerTransport::pair(peer, target.clone());
    server.purpose = purpose;
    let client: Arc<dyn PeerTransport> = Arc::new(client);
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let request = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(target),
        device_id: None,
        access_mode: mode,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.as_bytes().to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "test".into(),
        client_os: DeviceOs::Windows,
    };
    let (client_result, record) = tokio::join!(
        async {
            execute_viewer_auth(&client, &request, deadline).await?;
            if let Some((logical_session_id, session_generation)) = claim {
                client
                    .send_control(&ControlMessage::SessionReconnectClaim {
                        logical_session_id,
                        session_generation,
                    })
                    .await?;
            }
            client
                .send_control(&ControlMessage::UpdateProfile(request.profile))
                .await?;
            let mut displays = Vec::new();
            loop {
                match nndesk_application::viewer::handshake::recv_control_with_deadline(
                    &client, deadline,
                )
                .await?
                {
                    ControlMessage::DisplayTopology(list) => {
                        assert_eq!(purpose, ConnectionPurpose::Desktop);
                        displays = list;
                    }
                    ControlMessage::NegotiateStream(_) => break Ok::<_, AppError>(displays),
                    ControlMessage::AuthResult {
                        accepted: false,
                        reason,
                        ..
                    } => {
                        let reason = reason.unwrap();
                        if reason.contains("SessionConflict") {
                            break Err(AppError::Conflict(reason));
                        }
                        assert!(reason.contains("撤权"));
                        break Err(AppError::PermissionDenied(reason));
                    }
                    _ => {}
                }
            }
        },
        host.handle_incoming_peer(Box::new(server), Utc::now(), deadline)
    );
    Ok((record?, client_result?))
}

/// 换网只有携带显式新代次才可回收黑洞连接，旧泵滞后清理不能误拆新屏。
#[tokio::test]
async fn same_peer_reconnect_before_idle_timeout_restores_leaked_vdd_and_shields_new_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let mobile_id = endpoint_id("mobile_wifi_5g");
    let host_id = endpoint_id("pc_host_main");

    // 1. Wi-Fi 阶段建立旧会话 S1（其底层 close 模拟 1.5s 网络黑洞挂起），并挂载独占自适应超级屏。
    let (v_t1, h_t1_raw) = MemoryPeerTransport::pair(mobile_id.clone(), host_id.clone());
    let h_t1_blackhole = Box::new(SlowClosePeerTransport {
        inner: h_t1_raw,
        close_delay: Duration::from_millis(1500),
    });
    let (_v1, res1) = connect_pair_with_host_transport(
        &host,
        mobile_id.clone(),
        host_id.clone(),
        Box::new(v_t1),
        h_t1_blackhole,
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec1 = res1.expect("s1 connected");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1080,
            height: 2400,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut inj,
    )
    .expect("s1 attach super screen");
    let s1_vdd_id = host.session_virtual_displays(rec1.session_id)[0].display_id;
    host.update_displays(vec![DisplayDescriptor {
        id: s1_vdd_id,
        name: "Virtual-Super".to_owned(),
        model_name: None,
        width: 1080,
        height: 2400,
        refresh_hz: 120,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    assert_eq!(vdd.active_specs().len(), 1);

    vdd.fail_restore
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let failed = handshake(
        &host,
        mobile_id.clone(),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        Some((rec1.logical_session_id, rec1.session_generation + 1)),
    )
    .await;
    assert!(matches!(failed, Err(AppError::InvalidState(_))));
    assert_eq!(host.active_sessions()[0].session_id, rec1.session_id);
    assert_eq!(vdd.active_specs().len(), 1);
    vdd.fail_restore
        .store(false, std::sync::atomic::Ordering::Relaxed);

    // 2. 切 5G 在 QUIC 20s 超时前用同一 peer_endpoint 重连 S2：
    //    必须有界（~200ms，远小于 1.5s 黑洞）完成顶替、立即还原 S1 虚拟屏并恢复物理主屏 0 协商！
    let reconnect_started = Instant::now();
    let (rec2, displays) = handshake(
        &host,
        mobile_id,
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        Some((rec1.logical_session_id, rec1.session_generation + 1)),
    )
    .await
    .expect("s2 connected");
    assert_eq!(rec1.logical_session_id, rec2.logical_session_id);
    assert_ne!(rec1.session_id, rec2.session_id);
    assert!(
        reconnect_started.elapsed() < Duration::from_millis(900),
        "黑洞旧连接绝不能阻塞新连接握手超过有界预算"
    );
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec2.session_id);
    assert!(
        vdd.active_specs().is_empty(),
        "被顶替旧会话 S1 的虚拟屏必须在新会话协商前即刻还原，严禁泄漏"
    );
    assert_eq!(
        rec2.negotiated.display_id, 0,
        "新会话 S2 必须回落协商到已恢复的物理主屏 0，不得命中已销毁虚拟屏"
    );
    assert_eq!(displays.len(), 1);
    assert!(!displays[0].is_virtual);

    // 3. S2 重新挂载槽位 0 虚拟屏；随后模拟 20s 后 S1 超时触发滞后清理与控制残留，绝不能误拆 S2 的屏幕！
    host.handle_control_message(
        rec2.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("s2 attach slot 0");
    let s2_handles = host.session_virtual_displays(rec2.session_id);
    assert_eq!(s2_handles.len(), 1);

    let stale_ctrl_res =
        host.handle_control_message(rec1.session_id, &ControlMessage::RestoreDisplays, &mut inj);
    assert!(matches!(stale_ctrl_res, Err(AppError::NotFound(_))));

    let stale_disc = host
        .disconnect_session(
            rec1.session_id,
            "quic 20s idle timeout",
            ShutdownDeadline::from_timeout(Duration::from_secs(1)),
        )
        .await
        .expect("stale disconnect is noop");
    assert!(!stale_disc);
    assert_eq!(
        vdd.active_specs().len(),
        1,
        "S1 的滞后超时清理严禁误还原 S2 正在使用的槽位 0 虚拟屏"
    );
    assert!(vdd.active_specs().contains_key(&s2_handles[0].display_id));
}

#[tokio::test]
async fn failed_auth_and_video_free_tool_sessions_preserve_active_video_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let peer_id = endpoint_id("peer_dual_mode");
    let host_id = endpoint_id("host_dual_mode");

    let (v_t1, h_t1) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v1, res1) = connect_pair_with_host_transport(
        &host,
        peer_id.clone(),
        host_id.clone(),
        Box::new(v_t1),
        Box::new(h_t1),
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec_video = res1.expect("video session");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec_video.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("attach vdd");

    // 1. 同对端提交错误 PIN 鉴权失败：既有活跃会话与虚拟屏必须完好无损。
    let (v_bad, h_bad) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v_bad_orch, bad_res) = connect_pair_with_host_transport(
        &host,
        peer_id.clone(),
        host_id.clone(),
        Box::new(v_bad),
        Box::new(h_bad),
        "000000",
        CodecCapabilities::baseline(),
    )
    .await;
    assert!(matches!(bad_res, Err(AppError::AuthFailed(_))));
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);

    // 2. 同对端并发建立免视频 Plane 0+3 工具连接（supported_codecs = []）：与视频远控会话和谐并存。
    let mut tool_caps = CodecCapabilities::baseline();
    tool_caps.supported_codecs.clear();
    let (v_tool, h_tool) = MemoryPeerTransport::pair(peer_id.clone(), host_id.clone());
    let (_v_tool_orch, tool_res) = connect_pair_with_host_transport(
        &host,
        peer_id,
        host_id,
        Box::new(v_tool),
        Box::new(h_tool),
        pin.code(),
        tool_caps,
    )
    .await;
    let rec_tool = tool_res.expect("video-free tool session");
    assert_eq!(host.active_sessions().len(), 2);
    assert_eq!(vdd.active_specs().len(), 1);

    host.disconnect_session(
        rec_tool.session_id,
        "tool closed",
        ShutdownDeadline::from_timeout(Duration::from_secs(1)),
    )
    .await
    .expect("close tool");
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);
}

/// 另一对端只能在原持有者主动退出后取得槽位，旧连接慢速关闭不影响新屏。
#[tokio::test]
async fn cross_peer_slot_isolation_and_slow_disconnect_never_tears_down_reassigned_slot() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 600, false)
        .expect("pin");
    let peer_a = endpoint_id("peer_alpha");
    let peer_b = endpoint_id("peer_bravo");
    let host_id = endpoint_id("host_shared");

    let (va_t, ha_t_raw) = MemoryPeerTransport::pair(peer_a.clone(), host_id.clone());
    let ha_t_slow = Box::new(SlowClosePeerTransport {
        inner: ha_t_raw,
        close_delay: Duration::from_millis(250),
    });
    let (_va, res_a) = connect_pair_with_host_transport(
        &host,
        peer_a,
        host_id.clone(),
        Box::new(va_t),
        ha_t_slow,
        pin.code(),
        CodecCapabilities::baseline(),
    )
    .await;
    let rec_a = res_a.expect("peer A");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: AUTO_VIRTUAL_DISPLAY_SLOT,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("peer A auto slot");
    assert_eq!(host.session_virtual_displays(rec_a.session_id)[0].slot, 0);

    let steal = handshake(
        &host,
        peer_b.clone(),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        Some((rec_a.logical_session_id, rec_a.session_generation + 1)),
    )
    .await;
    assert!(matches!(steal, Err(AppError::Conflict(_))));
    assert_eq!(vdd.active_specs().len(), 1);
    let host_for_disc = Arc::clone(&host);
    let disc_task = tokio::spawn(async move {
        host_for_disc
            .disconnect_session(
                rec_a.session_id,
                "peer A dropped",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await
            .expect("disconnect A")
    });

    tokio::time::timeout(Duration::from_secs(1), async {
        while !vdd.active_specs().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (rec_b, _) = handshake(
        &host,
        peer_b,
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1600,
            height: 900,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut inj,
    )
    .expect("peer B claims freed slot 0 while A transport is still closing");

    assert!(disc_task.await.expect("join disc A"));
    let b_handles = host.session_virtual_displays(rec_b.session_id);
    assert_eq!(b_handles.len(), 1);
    assert_eq!(
        vdd.active_specs().len(),
        1,
        "Peer A 慢速 close 收尾后，Peer B 持有的槽位 0 必须存活"
    );
}

/// 同一已验证对端可按任一顺序同时持有桌面控制与单应用连接；关闭其一不扰动另一路，竞争对端仍被拒绝。
#[tokio::test]
async fn same_peer_desktop_and_remote_app_coexist_both_orders_and_close_independently() {
    use ConnectionPurpose::{Desktop, StandaloneApp};
    for (first_purpose, second_purpose) in [(Desktop, StandaloneApp), (StandaloneApp, Desktop)] {
        let host = build_host(SpyVirtualDisplayPort::new());
        let pin = host
            .rotate_temporary_pin([1; 8], Utc::now(), 600, false)
            .unwrap();
        let peer = endpoint_id("coexist_owner");
        let (first, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            first_purpose,
            AccessMode::FullControl,
            None,
        )
        .await
        .unwrap();
        let (second, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            second_purpose,
            AccessMode::FullControl,
            None,
        )
        .await
        .unwrap();
        let active = host.active_sessions();
        assert_eq!(active.len(), 2);
        assert!(
            active
                .iter()
                .any(|record| record.session_id == first.session_id)
        );
        assert!(
            active
                .iter()
                .any(|record| record.session_id == second.session_id)
        );

        let intruder = endpoint_id("coexist_intruder");
        for purpose in [Desktop, StandaloneApp] {
            let result = handshake(
                &host,
                intruder.clone(),
                pin.code(),
                purpose,
                AccessMode::FullControl,
                None,
            )
            .await;
            assert!(matches!(result, Err(AppError::Conflict(_))));
            assert_eq!(host.active_sessions().len(), 2);
        }

        let app_owner = if first_purpose == StandaloneApp {
            &first
        } else {
            &second
        };
        let desktop_owner = if first_purpose == Desktop {
            &first
        } else {
            &second
        };
        let (app_next, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            StandaloneApp,
            AccessMode::FullControl,
            Some((
                app_owner.logical_session_id,
                app_owner.session_generation + 1,
            )),
        )
        .await
        .unwrap();
        let active = host.active_sessions();
        assert_eq!(active.len(), 2);
        assert!(
            active
                .iter()
                .any(|record| record.session_id == app_next.session_id)
        );
        assert!(
            active
                .iter()
                .any(|record| record.session_id == desktop_owner.session_id)
        );
        assert!(
            !active
                .iter()
                .any(|record| record.session_id == app_owner.session_id)
        );

        host.set_clipboard_owner(app_next.session_id);
        assert!(host.owns_clipboard_sync(app_next.session_id));
        assert!(!host.owns_clipboard_sync(desktop_owner.session_id));

        // 关闭剪贴板同步 / 退为背景的会话必须让位，否则同对端前台会话永远无法同步。
        host.release_clipboard_owner_if(app_next.session_id);
        assert!(
            host.owns_clipboard_sync(desktop_owner.session_id),
            "释放归属后同对端的其它活跃会话必须能接管"
        );
        assert!(!host.owns_clipboard_sync(app_next.session_id));
        host.set_clipboard_owner(app_next.session_id);
        assert!(host.owns_clipboard_sync(app_next.session_id));

        host.disconnect_session(
            app_next.session_id,
            "close app only",
            ShutdownDeadline::from_timeout(Duration::from_secs(1)),
        )
        .await
        .unwrap();
        let remaining = host.active_sessions();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].session_id, desktop_owner.session_id);
        assert!(host.owns_clipboard_sync(desktop_owner.session_id));

        host.disconnect_session(
            desktop_owner.session_id,
            "close desktop only",
            ShutdownDeadline::from_timeout(Duration::from_secs(1)),
        )
        .await
        .unwrap();
        assert!(host.active_sessions().is_empty());
    }
}

/// 剪贴板归属只能在有权的完整控制会话上转移：观看模式会话不得抢占，
/// 关闭同步/让位后同对端其它会话可以重新接管。
#[tokio::test]
async fn clipboard_ownership_requires_full_control_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let peer = endpoint_id("peer_clip_owner");
    let (view_only, _) = handshake(
        &host,
        peer.clone(),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::ViewOnly,
        None,
    )
    .await
    .expect("view only session");
    assert!(
        !host.set_clipboard_owner(view_only.session_id),
        "观看模式会话绝不能成为剪贴板归属"
    );
    host.disconnect_session(
        view_only.session_id,
        "test done",
        ShutdownDeadline::from_timeout(Duration::from_secs(1)),
    )
    .await
    .expect("close view only session");
    let (full, _) = handshake(
        &host,
        peer,
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .expect("full control session");
    assert!(host.set_clipboard_owner(full.session_id));
    assert!(host.owns_clipboard_sync(full.session_id));
    host.release_clipboard_owner_if(full.session_id);
    host.disconnect_session(
        full.session_id,
        "test done",
        ShutdownDeadline::from_timeout(Duration::from_secs(1)),
    )
    .await
    .expect("close full session");
    assert!(host.active_sessions().is_empty());
}

/// 同用途仍须更高代次顶替；不同对端跨用途或抢占单应用仍拒绝，撤权不可绕过。
#[tokio::test]
async fn same_peer_same_purpose_requires_higher_generation_and_other_peer_cross_purpose_conflicts()
{
    use ConnectionPurpose::{Desktop, StandaloneApp};
    for (purpose, other) in [(Desktop, StandaloneApp), (StandaloneApp, Desktop)] {
        let host = build_host(SpyVirtualDisplayPort::new());
        let pin = host
            .rotate_temporary_pin([2; 8], Utc::now(), 600, false)
            .unwrap();
        let peer = endpoint_id("same_purpose_owner");
        let (owner, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            purpose,
            AccessMode::FullControl,
            None,
        )
        .await
        .unwrap();
        let identity = owner.logical_session_id;
        for claim in [
            None,
            Some((identity, owner.session_generation)),
            Some((uuid::Uuid::new_v4(), 2)),
        ] {
            let result = handshake(
                &host,
                peer.clone(),
                pin.code(),
                purpose,
                AccessMode::FullControl,
                claim,
            )
            .await;
            assert!(matches!(result, Err(AppError::Conflict(_))));
            assert_eq!(host.active_sessions().len(), 1);
            assert_eq!(host.active_sessions()[0].session_id, owner.session_id);
        }

        let intruder = endpoint_id("cross_purpose_intruder");
        let cross = handshake(
            &host,
            intruder.clone(),
            pin.code(),
            other,
            AccessMode::FullControl,
            None,
        )
        .await;
        assert!(matches!(cross, Err(AppError::Conflict(_))));
        if purpose == StandaloneApp {
            let competing_app = handshake(
                &host,
                intruder,
                pin.code(),
                StandaloneApp,
                AccessMode::FullControl,
                None,
            )
            .await;
            assert!(matches!(competing_app, Err(AppError::Conflict(_))));
        }
        assert_eq!(host.active_sessions().len(), 1);

        let (next, _) = handshake(
            &host,
            peer,
            pin.code(),
            purpose,
            AccessMode::FullControl,
            Some((identity, owner.session_generation + 1)),
        )
        .await
        .unwrap();
        assert_eq!(next.session_generation, owner.session_generation + 1);
        assert_ne!(owner.session_id, next.session_id);
    }
}

/// 主动撤权在窗口仍在和移除后均拒绝旧认领，普通断线及新会话不受影响。
#[tokio::test]
async fn revoked_app_claim_cannot_reconnect_but_new_session_can() {
    let host = build_host(SpyVirtualDisplayPort::new());
    let pin = host
        .rotate_temporary_pin([7; 8], Utc::now(), 600, false)
        .unwrap();
    let peer = endpoint_id("revoked_app");
    let (owner, _) = handshake(
        &host,
        peer.clone(),
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        host.revoke_standalone_session(owner.session_id).await,
        Some(owner.session_id)
    );
    let claim = Some((owner.logical_session_id, owner.session_generation + 1));
    assert!(matches!(
        handshake(
            &host,
            peer.clone(),
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            claim
        )
        .await,
        Err(AppError::PermissionDenied(_))
    ));
    host.disconnect_session(
        owner.session_id,
        "revoked",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .unwrap();
    assert!(matches!(
        handshake(
            &host,
            peer.clone(),
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            claim
        )
        .await,
        Err(AppError::PermissionDenied(_))
    ));
    let (fresh, _) = handshake(
        &host,
        peer.clone(),
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    assert_ne!(fresh.logical_session_id, owner.logical_session_id);
    host.disconnect_session(
        fresh.session_id,
        "EOF",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .unwrap();
    assert!(
        handshake(
            &host,
            peer,
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            Some((fresh.logical_session_id, fresh.session_generation + 1))
        )
        .await
        .is_ok()
    );
}

/// 重连已替换物理连接后，旧编号踢出仍须撤销并关闭同一逻辑会话。
#[tokio::test]
async fn kicking_superseded_app_id_revokes_current_connection() {
    let host = build_host(SpyVirtualDisplayPort::new());
    let pin = host
        .rotate_temporary_pin([8; 8], Utc::now(), 600, false)
        .unwrap();
    let peer = endpoint_id("replaced_app");
    let (old, _) = handshake(
        &host,
        peer.clone(),
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    let (current, _) = handshake(
        &host,
        peer.clone(),
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        Some((old.logical_session_id, old.session_generation + 1)),
    )
    .await
    .unwrap();
    assert_ne!(old.session_id, current.session_id);
    assert_eq!(
        host.revoke_standalone_session(old.session_id).await,
        Some(current.session_id)
    );
    assert!(
        host.disconnect_session(
            current.session_id,
            "revoked",
            ShutdownDeadline::from_timeout(Duration::from_secs(2))
        )
        .await
        .unwrap()
    );
    assert!(matches!(
        handshake(
            &host,
            peer.clone(),
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            Some((old.logical_session_id, current.session_generation + 1))
        )
        .await,
        Err(AppError::PermissionDenied(_))
    ));
    let (fresh, _) = handshake(
        &host,
        peer,
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    assert_ne!(fresh.logical_session_id, old.logical_session_id);
    assert_eq!(host.revoke_standalone_session(old.session_id).await, None);
    assert!(
        host.active_sessions()
            .iter()
            .any(|record| record.session_id == fresh.session_id)
    );
}

/// 连接先结束仍保留旧编号，但只有用户踢出后才撤销逻辑会话。
#[tokio::test]
async fn kicking_app_id_after_eof_and_reconnect_revokes_current_connection() {
    for closing_message in [false, true] {
        let host = build_host(SpyVirtualDisplayPort::new());
        let pin = host
            .rotate_temporary_pin([9; 8], Utc::now(), 600, false)
            .unwrap();
        let peer = endpoint_id("eof_app");
        let (old, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            None,
        )
        .await
        .unwrap();
        if closing_message {
            host.handle_control_message(
                old.session_id,
                &ControlMessage::SessionClosing {
                    reason: "client closing".into(),
                },
                &mut NoopInjector,
            )
            .unwrap();
        } else {
            host.disconnect_session(
                old.session_id,
                "EOF",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await
            .unwrap();
        }
        let (current, _) = handshake(
            &host,
            peer.clone(),
            pin.code(),
            ConnectionPurpose::StandaloneApp,
            AccessMode::FullControl,
            Some((old.logical_session_id, old.session_generation + 1)),
        )
        .await
        .unwrap();
        assert_eq!(
            host.revoke_standalone_session(old.session_id).await,
            Some(current.session_id)
        );
        host.disconnect_session(
            current.session_id,
            "revoked",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert!(matches!(
            handshake(
                &host,
                peer,
                pin.code(),
                ConnectionPurpose::StandaloneApp,
                AccessMode::FullControl,
                Some((old.logical_session_id, current.session_generation + 1))
            )
            .await,
            Err(AppError::PermissionDenied(_))
        ));
    }
}

/// 未装配实时交互检查的无头宿主即使凭据正确也不准入应用。
#[tokio::test]
async fn noninteractive_host_refuses_standalone() {
    let host = Arc::try_unwrap(build_host(SpyVirtualDisplayPort::new()))
        .unwrap_or_else(|_| panic!("unexpected owner"))
        .with_interactive_desktop(|| false);
    let pin = host
        .rotate_temporary_pin([2; 8], Utc::now(), 600, false)
        .unwrap();
    let result = handshake(
        &host,
        endpoint_id("locked"),
        pin.code(),
        ConnectionPurpose::StandaloneApp,
        AccessMode::FullControl,
        None,
    )
    .await;
    assert!(matches!(result, Err(AppError::PermissionDenied(_))));
    assert!(host.active_sessions().is_empty());
}

/// 应用不分配桌面订阅，禁止绕过窗口绑定直接输入、挂屏或触发系统命令。
#[tokio::test]
async fn app_requires_full_control_and_never_routes_desktop_actions() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(vdd.clone());
    let pin = host
        .rotate_temporary_pin([2; 8], Utc::now(), 600, false)
        .unwrap();
    let peer = endpoint_id("app_viewer");
    let purpose = ConnectionPurpose::StandaloneApp;
    assert!(matches!(
        handshake(
            &host,
            peer.clone(),
            pin.code(),
            purpose,
            AccessMode::ViewOnly,
            None
        )
        .await,
        Err(AppError::PermissionDenied(_))
    ));
    let (record, displays) = handshake(
        &host,
        peer,
        pin.code(),
        purpose,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    assert!(displays.is_empty() && record.subscribed_displays.is_empty());
    assert!(!record.is_desktop_video_session());
    let mut injector = NoopInjector;
    for message in [
        ControlMessage::SwitchDisplay { display_id: 0 },
        ControlMessage::RestoreDisplays,
        ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 800,
            height: 600,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        ControlMessage::InputReliable(nndesk_protocol::ReliableInputEvent::ReleaseAllModifiers),
        ControlMessage::PowerAction(nndesk_protocol::RemotePowerAction::LockScreen),
        ControlMessage::PrivacyScreen { enabled: true },
        ControlMessage::RequestInputElevation,
        ControlMessage::SubscribeDisplay {
            display_id: 1,
            profile: StreamProfile::balanced(),
        },
        ControlMessage::UnsubscribeDisplay { display_id: 1 },
        ControlMessage::DetachVirtualDisplay { display_id: 1 },
    ] {
        assert!(matches!(
            host.handle_control_message(record.session_id, &message, &mut injector),
            Err(AppError::PermissionDenied(_))
        ));
    }
    host.handle_control_message(
        record.session_id,
        &ControlMessage::UpdateProfile(StreamProfile::balanced()),
        &mut injector,
    )
    .unwrap();
    assert!(host.subscribed_displays(record.session_id).is_empty());
    assert!(vdd.active_specs().is_empty());
}

/// 回归验证（Bug #1）：`AttachVirtualDisplay(3456x2234)` 后若真实 OS 拓扑回落为 `1920x1080`，
/// `HostSessionOrchestrator::update_displays` 必须同步重算活跃会话的 `negotiated` 宽高为 `1920x1080`。
#[tokio::test]
async fn update_displays_recomputes_session_negotiation_after_virtual_display_mode_fallback() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let mut hi_res_caps = CodecCapabilities::baseline();
    hi_res_caps.max_width = 4096;
    hi_res_caps.max_height = 2560;
    host.update_host_capabilities(hi_res_caps.clone());

    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let viewer_id = endpoint_id("viewer_retina_mac");
    let host_id = endpoint_id("win_server_2025");
    let (v_t, h_t) = MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let (_v, res) = connect_pair_with_host_transport(
        &host,
        viewer_id,
        host_id,
        Box::new(v_t),
        Box::new(h_t),
        pin.code(),
        hi_res_caps,
    )
    .await;
    let rec = res.expect("session connected");

    let mut injector = NoopInjector;
    host.handle_control_message(
        rec.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3456,
            height: 2234,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach virtual display");

    let before = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == rec.session_id)
        .expect("session exists");
    let active_vdisp_id = before.active_display_id;
    assert_eq!(
        (before.negotiated.width, before.negotiated.height),
        (3456, 2234)
    );

    let mut settled_displays = host.displays();
    settled_displays.push(DisplayDescriptor {
        id: active_vdisp_id,
        name: format!(r"\\.\DISPLAY{}", active_vdisp_id + 1),
        model_name: Some("Virtual Display Driver".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    });
    host.update_displays(settled_displays);

    let after = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == rec.session_id)
        .expect("session exists");
    assert_eq!(after.active_display_id, active_vdisp_id);
    assert_eq!(
        (after.negotiated.width, after.negotiated.height),
        (1920, 1080)
    );
}

/// 没有设备名的驱动只能认领唯一新增虚拟屏，相同尺寸和临时编号都不能证明归属。
#[test]
fn attachment_poll_rejects_multiple_candidates_and_missing_named_device() {
    use nndesk_application::{SessionTopologySyncState, ports::media::DisplayInfo};
    let previous = std::collections::HashSet::from(["OLD".to_owned()]);
    let screens = ["old", "first", "second"].map(|name| DisplayInfo {
        name: name.to_owned(),
        is_virtual: true,
        ..DisplayInfo::default()
    });
    let find = |name| SessionTopologySyncState::attachment_target(&screens, &previous, name);
    assert!(find(None).is_none());
    assert!(find(Some("missing")).is_none());
    assert_eq!(find(Some("SECOND")).unwrap().name, "second");
    assert_eq!(
        SessionTopologySyncState::attachment_target(&screens[..2], &previous, None)
            .unwrap()
            .name,
        "first"
    );
}

/// 切屏队列失败或本地发送失败时不能确认操作成功，过期时也不能再把旧快照交给传输层。
#[tokio::test]
async fn direct_topology_requires_switch_and_send_before_success() {
    use nndesk_application::SessionTopologySyncState;
    use std::cell::Cell;

    let failed_switch = SessionTopologySyncState::publish_control(
        || true,
        || Err(AppError::Media("切屏队列满".into())),
        async { Ok(()) },
    )
    .await;
    assert!(matches!(failed_switch, Err(AppError::Media(_))));
    let failed_send = SessionTopologySyncState::publish_control(|| true, || Ok(()), async {
        Err(AppError::Transport("发送失败".into()))
    })
    .await;
    assert!(matches!(failed_send, Err(AppError::Transport(_))));
    let current = Cell::new(true);
    let changed = SessionTopologySyncState::publish_control(
        || current.get(),
        || {
            current.set(false);
            Ok(())
        },
        async { panic!("切屏期间代际已变化") },
    )
    .await;
    assert!(changed.is_err());
    current.set(true);
    let cancelled = SessionTopologySyncState::publish_control(|| current.get(), || Ok(()), async {
        current.set(false);
        Ok(())
    })
    .await;
    assert!(cancelled.is_err());
    assert!(
        SessionTopologySyncState::publish_control(|| true, || Ok(()), async { Ok(()) })
            .await
            .is_ok()
    );
}

/// 握手和同步任务启动之间发生的更新必须补发，发送失败后的下一轮也必须保留。
#[tokio::test]
async fn startup_sync_replays_the_snapshot_that_raced_the_handshake() {
    let host = build_host(SpyVirtualDisplayPort::new());
    let pin = host
        .rotate_temporary_pin([5, 6, 7, 8, 1, 2, 3, 4], Utc::now(), 600, false)
        .unwrap();
    let (record, _) = handshake(
        &host,
        endpoint_id("startup_sync"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    let mut latest = host.displays();
    latest[0].height = 720;
    host.update_displays(latest.clone());
    let mut sync = nndesk_application::SessionTopologySyncState::for_startup();
    let generation = host.displays_with_generation().0;
    let now = Instant::now();
    assert!(sync.should_probe_drift(now, Duration::ZERO, true, false));
    for bad in [latest.clone(), {
        let mut duplicate = latest[0].clone();
        duplicate.id += 1;
        duplicate.name = duplicate.name.to_ascii_uppercase();
        vec![duplicate]
    }] {
        let mut ambiguous = latest.clone();
        ambiguous.extend(bad);
        assert_eq!(
            sync.commit_probe(&host, record.session_id, generation, ambiguous.clone()),
            None
        );
        assert_eq!(
            host.try_commit_control_displays(record.session_id, generation, ambiguous, None),
            None
        );
        assert!(sync.should_probe_drift(now, Duration::ZERO, false, false));
    }
    let (generation, refresh, displays) = sync
        .pending_delivery(&host, record.session_id)
        .expect("补发启动前推进的代际");
    assert_eq!(displays, latest);
    assert!(refresh);
    sync.mark_injector_synced(generation);
    assert!(sync.pending_delivery(&host, record.session_id).is_some());
    sync.mark_delivered(generation);
    assert!(sync.pending_delivery(&host, record.session_id).is_none());
}

/// 关闭前序虚拟屏会让剩余屏换号。即使旧号仍在线，采集也必须跟随提交后的设备身份。
#[tokio::test]
async fn detach_switch_follows_remapped_screen_even_when_old_id_is_reused() {
    let host = build_host(SpyVirtualDisplayPort::new());
    let pin = host
        .rotate_temporary_pin([5, 6, 7, 8, 1, 2, 3, 4], Utc::now(), 600, false)
        .unwrap();
    let (record, _) = handshake(
        &host,
        endpoint_id("detach_sync"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    let sid = record.session_id;
    let mut injector = NoopInjector;
    let mut screens = host.displays();
    for slot in [0, 1] {
        host.handle_control_message(
            sid,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .unwrap();
        let (_, handle) = host.active_display_attachment(sid).unwrap();
        let mut added = screens[0].clone();
        added.id = handle.display_id;
        added.name = handle.device_name().unwrap().to_owned();
        added.is_virtual = true;
        added.is_primary = false;
        screens.push(added);
        host.update_displays(screens.clone());
    }
    let removed = screens.remove(1);
    host.handle_control_message(
        sid,
        &ControlMessage::DetachVirtualDisplay {
            display_id: removed.id,
        },
        &mut injector,
    )
    .unwrap();
    let old_id = host.active_display_id(sid).unwrap();
    assert_eq!(old_id, screens[1].id);
    let base = host.displays_with_generation().0;
    let mut replacement = screens[1].clone();
    replacement.name = "replacement".into();
    screens[1].id = removed.id;
    screens.push(replacement);
    let generation = host
        .try_commit_control_displays(sid, base, screens, None)
        .unwrap();
    assert_eq!(
        host.control_switch_target(sid, generation),
        Some(removed.id)
    );
    assert_eq!(host.control_switch_target(sid, base), None);
    assert!(host.control_target_current(sid, generation, Some(removed.id)));
    host.handle_control_message(
        sid,
        &ControlMessage::SwitchDisplay { display_id: 0 },
        &mut injector,
    )
    .unwrap();
    assert!(host.session_has_topology(sid, generation));
    assert!(!host.control_target_current(sid, generation, Some(removed.id)));
    assert!(host.control_target_current(sid, generation, Some(0)));
}

/// 直接挂载的异步枚举结果只能和原会话、原句柄、原代际一起提交，拒绝时不得先改编号。
#[tokio::test]
async fn stale_attachment_cannot_rebind_before_commit_or_resurrect_a_closed_display() {
    let host = build_host(SpyVirtualDisplayPort::new());
    let pin = host
        .rotate_temporary_pin([5, 6, 7, 8, 1, 2, 3, 4], Utc::now(), 600, false)
        .unwrap();
    let (record, _) = handshake(
        &host,
        endpoint_id("attach_sync"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .unwrap();
    let sid = record.session_id;
    let mut injector = NoopInjector;
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .unwrap();
    let (base, handle) = host.active_display_attachment(sid).unwrap();
    let mut snapshot = host.displays();
    let mut added = snapshot[0].clone();
    let real_id = handle.display_id + 1;
    added.id = real_id;
    added.name = handle.device_name().unwrap_or("new-screen").to_owned();
    added.is_virtual = true;
    added.is_primary = false;
    snapshot.push(added);
    host.update_displays(host.displays());
    let latest = host.displays_with_generation();
    assert_eq!(
        host.try_commit_control_displays(sid, base, snapshot.clone(), Some((&handle, real_id))),
        None
    );
    assert_eq!(host.active_display_id(sid), Some(handle.display_id));
    assert_eq!(host.displays_with_generation(), latest);
    let mut wrong = handle.clone();
    wrong.token.push_str("-stale");
    assert_eq!(
        host.try_commit_control_displays(sid, latest.0, snapshot.clone(), Some((&wrong, real_id))),
        None
    );
    let committed = host
        .try_commit_control_displays(sid, latest.0, snapshot.clone(), Some((&handle, real_id)))
        .unwrap();
    assert_eq!(host.active_display_id(sid), Some(real_id));
    let (_, bound) = host.active_display_attachment(sid).unwrap();
    host.handle_control_message(
        sid,
        &ControlMessage::DetachVirtualDisplay {
            display_id: real_id,
        },
        &mut injector,
    )
    .unwrap();
    assert_eq!(
        host.try_commit_control_displays(sid, committed, snapshot.clone(), Some((&bound, real_id))),
        None
    );
    assert!(!host.displays().iter().any(|display| display.id == real_id));
    host.disconnect_session(
        sid,
        "断线后拒绝异步快照",
        ShutdownDeadline::from_timeout(Duration::from_secs(1)),
    )
    .await
    .unwrap();
    assert_eq!(
        host.try_commit_control_displays(sid, host.displays_with_generation().0, snapshot, None),
        None
    );
}

/// 定向回收只处理本次新增且未被系统确认的挂载：主流与订阅回到挂载前，
/// 已确认设备（含被重排编号）、后来选中的屏、其他会话与清理失败现场分别保留。
#[tokio::test]
async fn unconfirmed_attachment_rollback_restores_previous_stream_only() -> Result<(), AppError> {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([6, 3, 1, 2, 8, 5, 7, 4], Utc::now(), 600, false)
        .expect("pin");
    let (record, _) = handshake(
        &host,
        endpoint_id("rollback"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await?;
    let sid = record.session_id;
    let mut injector = NoopInjector;
    let baseline_handles = host.session_virtual_displays(sid);
    let baseline_subscribed = host.subscribed_displays(sid);
    let (baseline_generation, baseline_topology) = host.displays_with_generation();
    // 主流基线与尝试一致：同时记编号与设备身份，旧号被热插拔屏复用时不会切错屏。
    let baseline_primary = baseline_topology[0].clone();
    assert!(baseline_handles.is_empty(), "会话初始不应持有虚拟屏");
    assert_eq!(host.active_display_id(sid), Some(0));

    // 1) 未确认挂载（枚举始终只有物理屏）：回收后主流与订阅回到挂载前，
    // 对外拓扑内容不变但代际必须前进，使已发出的在途枚举快照失效。
    attach_extend(&host, sid, 0, &mut injector)?;
    let created = host.session_virtual_displays(sid);
    assert_eq!(created.len(), 1);
    assert!(vdd.active_specs().contains_key(&created[0].display_id));
    assert_eq!(host.active_display_id(sid), Some(created[0].display_id));
    host.rollback_unconfirmed_attachment(sid, &baseline_handles, Some(&baseline_primary))?;
    assert!(host.session_virtual_displays(sid).is_empty());
    assert!(vdd.active_specs().is_empty(), "驱动侧设备必须被定向卸载");
    assert_eq!(host.active_display_id(sid), Some(0));
    assert_eq!(host.subscribed_displays(sid), baseline_subscribed);
    let (rolled_back_generation, rolled_back_topology) = host.displays_with_generation();
    assert_eq!(
        rolled_back_topology, baseline_topology,
        "回滚不得改动对外拓扑内容"
    );
    assert!(
        rolled_back_generation > baseline_generation,
        "定向回收成功必须推进代际使在途快照失效"
    );
    // 在途枚举（旧代际、含刚被回收的屏）不得再被提交回来。
    let mut in_flight = baseline_topology.clone();
    let mut recycled = in_flight[0].clone();
    recycled.id = created[0].display_id;
    recycled.name = created[0].device_name().unwrap_or("recycled").to_owned();
    recycled.is_virtual = true;
    recycled.is_primary = false;
    in_flight.push(recycled);
    assert_eq!(
        host.try_commit_drifted_displays(sid, baseline_generation, in_flight.clone()),
        None,
        "旧代际的在途快照必须被拒绝"
    );
    assert_eq!(
        host.try_commit_control_displays(sid, baseline_generation, in_flight, None),
        None,
        "旧代际的在途快照不得绕过漂移入口重新广播"
    );

    // 2) 已确认屏（已进入拓扑，即“已确认但后续发送失败”的现场）不得被回收。
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, confirmed) = host
        .active_display_attachment(sid)
        .expect("confirmed attach");
    let mut live = host.displays();
    let mut added = live[0].clone();
    let real_id = confirmed.display_id + 10;
    added.id = real_id;
    added.name = confirmed.device_name().unwrap_or("confirmed").to_owned();
    added.is_virtual = true;
    added.is_primary = false;
    live.push(added);
    host.try_commit_control_displays(sid, base, live, Some((&confirmed, real_id)))
        .expect("commit confirmed screen");
    let generation_before = host.displays_with_generation().0;
    host.rollback_unconfirmed_attachment(sid, &baseline_handles, Some(&baseline_primary))?;
    assert_eq!(
        host.session_virtual_displays(sid).len(),
        1,
        "已确认设备不得被回收"
    );
    assert_eq!(host.active_display_id(sid), Some(real_id));
    assert!(!vdd.active_specs().is_empty());
    assert_eq!(
        host.displays_with_generation().0,
        generation_before,
        "已确认或无动作时不得误推进代际"
    );
    let confirmed_handles = host.session_virtual_displays(sid);
    let confirmed_descriptor = host
        .displays()
        .into_iter()
        .find(|display| display.id == real_id)
        .expect("confirmed descriptor");

    // 3) 后来选中的屏不被误拆：再挂一块未确认屏并切回已确认屏，回收只针对新屏。
    attach_extend(&host, sid, 1, &mut injector)?;
    let pending = host
        .session_virtual_displays(sid)
        .into_iter()
        .find(|handle| handle.slot == 1)
        .expect("pending screen");
    host.handle_control_message(
        sid,
        &ControlMessage::SwitchDisplay {
            display_id: real_id,
        },
        &mut injector,
    )?;
    host.rollback_unconfirmed_attachment(sid, &confirmed_handles, Some(&confirmed_descriptor))?;
    assert_eq!(
        host.active_display_id(sid),
        Some(real_id),
        "后选中的屏不得被改动"
    );
    assert_eq!(host.session_virtual_displays(sid), confirmed_handles);
    assert!(!vdd.active_specs().contains_key(&pending.display_id));

    // 4) 其他（未知）会话无法回收本会话的屏幕。
    let generation_before = host.displays_with_generation().0;
    host.rollback_unconfirmed_attachment(
        nndesk_domain::SessionId::new(),
        &baseline_handles,
        Some(&baseline_primary),
    )?;
    assert_eq!(host.session_virtual_displays(sid), confirmed_handles);
    assert!(!vdd.active_specs().is_empty());
    assert_eq!(
        host.displays_with_generation().0,
        generation_before,
        "未知会话的无动作调用不得推进代际"
    );

    // 5) 清理失败保留句柄作为重试依据，且主流仍交还原屏。
    vdd.fail_restore
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let before_failure = host.session_virtual_displays(sid);
    attach_extend(&host, sid, 2, &mut injector)?;
    let generation_before = host.displays_with_generation().0;
    let error = host
        .rollback_unconfirmed_attachment(sid, &before_failure, Some(&confirmed_descriptor))
        .expect_err("驱动卸载失败必须上报");
    assert!(matches!(error, AppError::InvalidState(_)));
    assert!(
        host.session_virtual_displays(sid)
            .iter()
            .any(|handle| handle.slot == 2),
        "清理失败必须保留句柄供还原/断线重试"
    );
    assert_eq!(host.active_display_id(sid), Some(real_id));
    assert_eq!(
        host.displays_with_generation().0,
        generation_before,
        "清理失败不得推进代际"
    );
    vdd.fail_restore
        .store(false, std::sync::atomic::Ordering::Relaxed);
    host.rollback_unconfirmed_attachment(sid, &before_failure, Some(&confirmed_descriptor))?;
    assert!(
        !host
            .session_virtual_displays(sid)
            .iter()
            .any(|handle| handle.slot == 2),
        "恢复驱动后必须能完成重试回收"
    );
    assert!(
        host.displays_with_generation().0 > generation_before,
        "重试回收成功同样必须推进代际"
    );
    Ok(())
}

/// 回归锁死：首次探测已提交确认后，即使另一会话随后提交缺屏快照、第二次探测失败，
/// 本次尝试也不得回滚已确认设备；未确认的尝试仍能被定向回收，失败也不会被包装成成功。
#[tokio::test]
async fn confirmed_attachment_survives_a_missing_screen_snapshot() -> Result<(), AppError> {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([2, 7, 1, 8, 2, 8, 1, 8], Utc::now(), 600, false)
        .expect("pin");
    let (record, _) = handshake(
        &host,
        endpoint_id("confirmed_attempt"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await?;
    let sid = record.session_id;
    let mut injector = NoopInjector;

    // 首轮：驱动建屏后拓扑提交成功（等价于“已提交但后半程送达失败”的一轮）。
    let mut attempt = PendingDisplayAttach::begin(&host, sid);
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, handle) = host
        .active_display_attachment(sid)
        .expect("unconfirmed attach");
    let mut live = host.displays();
    let mut added = live[0].clone();
    added.id = handle.display_id;
    added.name = handle.device_name().unwrap_or("virtual").to_owned();
    added.is_virtual = true;
    added.is_primary = false;
    live.push(added);
    host.try_commit_control_displays(sid, base, live, Some((&handle, handle.display_id)))
        .expect("commit confirms the screen");
    // 调用方只观察到后半程失败，但必须记住身份已确认。
    attempt.observe_commit(true);
    assert!(attempt.is_confirmed());

    // 另一会话随后提交缺该屏的快照（该屏暂时从拓扑消失）。
    let physical_only = vec![host.displays()[0].clone()];
    host.update_displays(physical_only);
    assert_eq!(
        host.session_virtual_displays(sid).len(),
        1,
        "已确认句柄必须继续保留"
    );
    let generation = host.displays_with_generation().0;

    // 第二轮探测失败后的回滚：已确认，必须完全不动（不拆屏幕、不推进代际）。
    attempt.rollback(&host, sid)?;
    assert_eq!(
        host.session_virtual_displays(sid).len(),
        1,
        "已确认设备不得因快照缺屏被误拆"
    );
    assert!(!vdd.active_specs().is_empty(), "驱动侧已确认设备不得被卸载");
    assert_eq!(
        host.displays_with_generation().0,
        generation,
        "已确认尝试的无动作回滚不得推进代际"
    );

    // 对照：未确认的尝试仍可定向回收，且只回收本次新增的屏。
    let unconfirmed = PendingDisplayAttach::begin(&host, sid);
    attach_extend(&host, sid, 1, &mut injector)?;
    let pending = host
        .session_virtual_displays(sid)
        .into_iter()
        .find(|handle| handle.slot == 1)
        .expect("new screen");
    unconfirmed.rollback(&host, sid)?;
    assert!(
        !host
            .session_virtual_displays(sid)
            .iter()
            .any(|handle| handle.slot == 1)
    );
    assert!(
        host.session_virtual_displays(sid)
            .iter()
            .any(|handle| handle.slot == 0),
        "已确认屏不得被连坐回收"
    );
    assert!(!vdd.active_specs().contains_key(&pending.display_id));
    Ok(())
}

/// 以扩展模式挂载指定槽位的虚拟屏，供未确认回收回归复用。
fn attach_extend(
    host: &HostSessionOrchestrator,
    session_id: nndesk_domain::SessionId,
    slot: u8,
    injector: &mut NoopInjector,
) -> Result<(), AppError> {
    host.handle_control_message(
        session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        injector,
    )
}

/// 同时核对一次性重同步请求的消费边界，过期探测继续重试，有效提交才结束本轮探测。
/// 回归验证（评审意见 2）：
/// 1. 双会话并发时，会话 A 触发漂移提交新代际并送达后，会话 B 仍能感知新代际并同步注入器与控制端，绝不漏更新；
/// 2. 首次发送失败时，不推进 `last_delivered_generation`，下个 tick 自动重试直至发送成功；
/// 3. 异步枚举期间用户关闭虚拟屏推进代际后，旧快照条件提交必须被原子拒绝，绝不将已删除屏幕写回。
#[tokio::test]
async fn multi_session_topology_sync_retries_failed_delivery_and_rejects_stale_snapshot_after_detach()
 {
    use nndesk_application::SessionTopologySyncState;

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([5, 6, 7, 8, 1, 2, 3, 4], Utc::now(), 600, false)
        .expect("pin");

    // 建立双会话：A（FullControl 桌面会话）与 B（ViewOnly 并发桌面会话）
    let (rec_a, _) = handshake(
        &host,
        endpoint_id("peer_sync_a"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::FullControl,
        None,
    )
    .await
    .expect("session A connected");
    let (rec_b, _) = handshake(
        &host,
        endpoint_id("peer_sync_b"),
        pin.code(),
        ConnectionPurpose::Desktop,
        AccessMode::ViewOnly,
        None,
    )
    .await
    .expect("session B connected");

    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3456,
            height: 2234,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach virtual display");
    let vdisp_handle = host
        .session_virtual_displays(rec_a.session_id)
        .pop()
        .expect("vdisp handle");
    let vdisp_id = vdisp_handle.display_id;
    let vdisp_name = vdisp_handle
        .device_name()
        .map(str::to_owned)
        .unwrap_or_else(|| format!(r"\\.\DISPLAY{}", vdisp_id + 1));
    let mut initial_with_vdisp = host.displays();
    initial_with_vdisp.push(DisplayDescriptor {
        id: vdisp_id,
        name: vdisp_name.clone(),
        model_name: Some("Virtual Display Driver".to_owned()),
        width: 3456,
        height: 2234,
        refresh_hz: 60,
        x: 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    });
    host.update_displays(initial_with_vdisp.clone());

    let (gen_before_drift, _) = host.displays_with_generation();
    let mut sync_a = SessionTopologySyncState::new(gen_before_drift);
    let mut sync_b = SessionTopologySyncState::new(gen_before_drift);

    // 1. 会话 A 检测到分辨率回落为 1920x1080 并条件提交新代际
    let mut settled = initial_with_vdisp.clone();
    settled.last_mut().expect("vdisp").width = 1920;
    settled.last_mut().expect("vdisp").height = 1080;
    let now = Instant::now();
    let cooldown = Duration::from_secs(1);
    assert!(sync_a.should_probe_drift(now, cooldown, true, false));
    sync_a.mark_probed(now);
    assert_eq!(
        sync_a.commit_probe(
            &host,
            rec_a.session_id,
            gen_before_drift,
            SessionTopologySyncState::probe_descriptors(&[])
        ),
        None
    );
    assert_eq!(host.displays_with_generation().0, gen_before_drift);
    assert!(sync_a.should_probe_drift(now + cooldown, cooldown, false, false));
    sync_a.mark_probed(now + cooldown);
    let new_gen = sync_a
        .commit_probe(&host, rec_a.session_id, gen_before_drift, settled.clone())
        .expect("commit drifted displays");
    assert!(new_gen > gen_before_drift);
    assert!(!sync_a.should_probe_drift(now + cooldown * 2, cooldown, false, false));

    // 会话 A 同步注入器并成功送达
    let (a_gen, a_need_inj, _) = sync_a
        .pending_delivery(&host, rec_a.session_id)
        .expect("A pending");
    assert_eq!(a_gen, new_gen);
    assert!(a_need_inj);
    sync_a.mark_injector_synced(a_gen);
    sync_a.mark_delivered(a_gen);
    assert!(sync_a.pending_delivery(&host, rec_a.session_id).is_none());

    // 2. 会话 B 不得因 A 已更新全局列表而跳过刷新；且首次发送失败后下次 tick 必须继续重试
    let (b_gen_1, b_need_inj_1, b_displays_1) = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B must also receive update");
    assert_eq!(b_gen_1, new_gen);
    assert!(b_need_inj_1);
    assert_eq!(b_displays_1.last().expect("vdisp").width, 1920);
    sync_b.mark_injector_synced(b_gen_1);
    // 模拟首次发送 DisplayTopology 失败：不调用 mark_delivered
    assert_eq!(sync_b.last_delivered_generation(), gen_before_drift);

    // 下个 tick 重试：注入器无需重复同步，但控制消息仍待重试送达
    let (b_gen_2, b_need_inj_2, _) = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B must retry after failed send");
    assert_eq!(b_gen_2, new_gen);
    assert!(!b_need_inj_2);
    sync_b.mark_delivered(b_gen_2);
    assert!(sync_b.pending_delivery(&host, rec_b.session_id).is_none());

    // 3. 异步枚举期间用户关闭虚拟屏：代际推进，旧枚举快照（仍含已删除虚拟屏）必须被原子拒绝
    let (gen_before_enum, stale_snapshot_with_vdisp) = host.displays_with_generation();
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::DetachVirtualDisplay {
            display_id: vdisp_id,
        },
        &mut injector,
    )
    .expect("detach virtual display during async enum");
    assert!(
        !host.displays().iter().any(|d| d.id == vdisp_id),
        "关闭后虚拟屏应已从拓扑移除"
    );
    assert!(sync_a.should_probe_drift(now + cooldown * 2, cooldown, true, false));
    sync_a.mark_probed(now + cooldown * 2);
    assert_eq!(
        sync_a.commit_probe(
            &host,
            rec_a.session_id,
            gen_before_enum,
            stale_snapshot_with_vdisp
        ),
        None,
        "枚举期间代际已推进，过期快照绝不能写回已删除的虚拟屏"
    );
    assert!(sync_a.should_probe_drift(now + cooldown * 3, cooldown, false, false));
    assert!(
        !host.displays().iter().any(|d| d.id == vdisp_id),
        "拒绝过期快照后已删除的虚拟屏仍保持不存在"
    );
}
