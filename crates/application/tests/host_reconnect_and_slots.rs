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

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AppError, AuthMethod, CodecCapabilities, ControlMessage,
    DisplayDescriptor, HostSessionOrchestrator, HostSessionRecord, ShutdownDeadline,
    ViewerConnectRequest,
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

/// 同一设备不是重连凭据；错误身份、跨用途以及过时代次都不能撤销正在使用的会话。
#[tokio::test]
async fn interactive_ownership_is_exclusive_in_both_directions() {
    use ConnectionPurpose::{Desktop, StandaloneApp};
    for (purpose, other) in [(Desktop, StandaloneApp), (StandaloneApp, Desktop)] {
        let host = build_host(SpyVirtualDisplayPort::new());
        let pin = host
            .rotate_temporary_pin([1; 8], Utc::now(), 600, false)
            .unwrap();
        let peer = endpoint_id("interactive_owner");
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
        for (incoming, claim) in [
            (purpose, None),
            (purpose, Some((identity, 1))),
            (purpose, Some((uuid::Uuid::new_v4(), 2))),
            (other, None),
            (other, Some((identity, 2))),
        ] {
            let result = handshake(
                &host,
                peer.clone(),
                pin.code(),
                incoming,
                AccessMode::FullControl,
                claim,
            )
            .await;
            assert!(matches!(result, Err(AppError::Conflict(_))));
            assert_eq!(host.active_sessions().len(), 1);
            assert_eq!(host.active_sessions()[0].session_id, owner.session_id);
        }
        let (next, _) = handshake(
            &host,
            peer,
            pin.code(),
            purpose,
            AccessMode::FullControl,
            Some((identity, 2)),
        )
        .await
        .unwrap();
        assert_eq!(next.session_generation, 2);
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
    let new_gen = host
        .try_commit_drifted_displays(rec_a.session_id, gen_before_drift, settled.clone())
        .expect("commit drifted displays");
    assert!(new_gen > gen_before_drift);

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
    assert_eq!(
        host.try_commit_drifted_displays(
            rec_a.session_id,
            gen_before_enum,
            stale_snapshot_with_vdisp
        ),
        None,
        "枚举期间代际已推进，过期快照绝不能写回已删除的虚拟屏"
    );
    assert!(
        !host.displays().iter().any(|d| d.id == vdisp_id),
        "拒绝过期快照后已删除的虚拟屏仍保持不存在"
    );
}
