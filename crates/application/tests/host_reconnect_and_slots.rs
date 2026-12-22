//! Regression tests for host network-switch reconnect replacement (before the QUIC 20s idle
//! timeout) and cross-session virtual display slot ownership protection.
//!
//! Core invariants covered:
//! 1. When the same `peer_endpoint` reconnects after a Wi-Fi<->5G switch before the old session
//!    times out, the old session's virtual displays are restored right after authentication,
//!    the cached topology cleaned and the black-holed old connection closed within a 200ms bounded
//!    budget; afterwards the old session's `disconnect_session` or control requests arriving 20s
//!    late
//!    never tear down virtual displays already attached by the new session;
//! 2. A failed handshake with forged/wrong credentials from the same peer never disturbs or evicts
//!    the existing active session and its virtual displays;
//! 3. A concurrent video-free Plane 0+3 lightweight tool connection (`supported_codecs = []`) from
//!    the same peer and the active video remote session never kill each other;
//! 4. Different peers may not take over the interactive desktop, and virtual display slots may be
//!    reused safely once the original session exits.
//!
//! @author kongweiguang

#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[path = "support/mod.rs"]
mod support;

/// The injector's request can only be consumed once; after a cooldown hit or enumeration failure it
/// must keep retrying even if the mouse no longer moves.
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

/// The last frame of a removed device cannot block input resync forever; the same device must still
/// pass the capture size check.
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

/// When an old endpoint does not implement separate dialing, the default method must refuse before
/// calling the desktop connect.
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

/// Drives the post-authentication window directly, both to simulate old endpoints that send no
/// declaration and to check real topology sending behaviour.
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
                        assert!(reason.contains("revo"));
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

/// A network switch may only reclaim the black-holed connection when it carries an explicit new
/// generation, and late cleanup by the old pump must not tear down the new display.
#[tokio::test]
async fn same_peer_reconnect_before_idle_timeout_restores_leaked_vdd_and_shields_new_session() {
    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let mobile_id = endpoint_id("mobile_wifi_5g");
    let host_id = endpoint_id("pc_host_main");

    // 1. During the Wi-Fi stage, set up old session S1 (its underlying close simulates a 1.5s
    //    network black hole hang) and attach an exclusive adaptive super display.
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

    // 2. Switch to 5G and reconnect S2 with the same peer_endpoint before the QUIC 20s timeout:
    //    the replacement must finish within bounds (~200ms, far below the 1.5s black hole), restore
    //    S1's virtual display immediately and return negotiation to physical primary display 0!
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

    // 3. S2 attaches a slot 0 virtual display again; then simulate S1 timing out 20s later with
    //    late cleanup and leftover control messages, which must never tear down S2's display!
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

    // 1. The same peer submits a wrong PIN and fails authentication: the existing active session
    //    and virtual displays must stay intact.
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

    // 2. The same peer concurrently sets up a video-free Plane 0+3 tool connection
    //    (supported_codecs = []): it coexists peacefully with the video remote session.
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

/// Another peer may only take the slot after the original holder exits, and a slow close of the old
/// connection does not affect the new display.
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

/// The same verified peer may hold desktop control and a standalone app connection in either order;
/// closing one does not disturb the other, and competing peers are still refused.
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

        // A session that turns off clipboard sync / goes to the background must yield, otherwise
        // the same peer's foreground session can never sync.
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

/// Clipboard ownership may only move to an entitled full-control session: view-mode sessions may
/// not take it,
/// and after sync is turned off/yielded, other sessions of the same peer can take over again.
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

/// The same purpose still requires a higher generation to replace; cross-purpose or standalone app
/// takeover by a different peer is still refused, and revocation cannot be bypassed.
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

/// Active revocation refuses old claims both while the window is present and after removal;
/// ordinary disconnects and new sessions are unaffected.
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

/// After a reconnect replaced the physical connection, a kick by the old ID must still revoke and
/// close the same logical session.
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

/// If the connection ends first the old ID is kept, but the logical session is only revoked after
/// the user kicks it.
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

/// A headless host without the live interaction check wired up does not admit apps even with
/// correct credentials.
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

/// Apps are not given desktop subscriptions and may not bypass window binding to inject input,
/// attach displays or trigger system commands.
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

/// Regression (Bug #1): after `AttachVirtualDisplay(3456x2234)`, if the real OS topology falls back
/// to `1920x1080`,
/// `HostSessionOrchestrator::update_displays` must recompute the active session's `negotiated`
/// width and height to `1920x1080`.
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

/// A driver without device names may only claim the single newly added virtual display; neither
/// equal size nor a temporary ID proves ownership.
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

/// When the display switch queue or local send fails the operation cannot be confirmed, and on
/// expiry the old snapshot must not be handed to the transport.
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

/// Updates between the handshake and the sync task start must be resent, and must be kept for the
/// next round after a failed send.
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

/// Closing an earlier virtual display renumbers the remaining ones. Even if the old ID is still
/// online, capture must follow the committed device identity.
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

/// An async enumeration result of a direct attach may only be committed with the original session,
/// handle and generation, and no ID may be changed first on refusal.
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

/// Targeted reclamation only handles attaches added this time and not confirmed by the system: the
/// main stream and subscriptions return to their pre-attach state,
/// while confirmed devices (including renumbered ones), screens selected later, other sessions and
/// failed cleanup sites are each kept.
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
    // The main stream baseline matches the attempt: both ID and device identity are recorded, so a
    // hot-plugged display reusing the old ID does not cause a switch to the wrong display.
    let baseline_primary = baseline_topology[0].clone();
    assert!(baseline_handles.is_empty(), "会话初始不应持有虚拟屏");
    assert_eq!(host.active_display_id(sid), Some(0));

    // 1) Unconfirmed attach (enumeration only ever shows physical displays): after reclamation the
    //    main stream and subscriptions return to their pre-attach state,
    // the external topology content is unchanged but the generation must advance, invalidating
    // in-flight enumeration snapshots already issued.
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
    // An in-flight enumeration (old generation, including the just-reclaimed display) must not be
    // committed back.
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

    // 2) A confirmed display (already in the topology, i.e. the "confirmed but later send failed"
    //    case) must not be reclaimed.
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

    // 3) A display selected later is not torn down: attach another unconfirmed display and switch
    //    back to the confirmed one; reclamation only targets the new display.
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

    // 4) Other (unknown) sessions cannot reclaim this session's displays.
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

    // 5) A failed cleanup keeps the handle as the retry basis, and the main stream still goes back
    //    to the original display.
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

/// Regression lock: after the first probe has committed confirmation, even if another session then
/// commits a snapshot missing the display and the second probe fails,
/// this attempt must not roll back the confirmed device; unconfirmed attempts can still be
/// reclaimed in a targeted way, and failures are never wrapped as success.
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

    // First round: after the driver creates the display the topology commit succeeds (equivalent to
    // a round that "committed but failed in the delivery half").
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
    // The caller only observes the failure in the second half, but must remember the identity is
    // confirmed.
    attempt.observe_commit(true);
    assert!(attempt.is_confirmed());

    // Another session then commits a snapshot missing that display (the display temporarily
    // disappears from the topology).
    let physical_only = vec![host.displays()[0].clone()];
    host.update_displays(physical_only);
    assert_eq!(
        host.session_virtual_displays(sid).len(),
        1,
        "已确认句柄必须继续保留"
    );
    let generation = host.displays_with_generation().0;

    // Rollback after the second probe fails: confirmed, so nothing may change (no display torn
    // down, no generation advance).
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

    // Control: an unconfirmed attempt can still be reclaimed in a targeted way, and only the
    // display added this time is reclaimed.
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

/// Attaches a virtual display in the given slot in extended mode, reused by the unconfirmed
/// reclamation regressions.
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

/// Also checks the consumption boundary of the one-shot resync request: expired probes keep
/// retrying, and only a valid commit ends this probe round.
/// Regression (review comment 2):
/// 1. With two concurrent sessions, after session A triggers a drift commit of a new generation and
///    delivers it, session B still sees the new generation and syncs its injector and viewer, never
///    missing an update;
/// 2. When the first send fails, `last_delivered_generation` is not advanced and the next tick
///    retries automatically until the send succeeds;
/// 3. When the user closes a virtual display during async enumeration and the generation advances,
///    the conditional commit of the old snapshot must be refused atomically, never writing back the
///    deleted display.
#[tokio::test]
async fn multi_session_topology_sync_retries_failed_delivery_and_rejects_stale_snapshot_after_detach()
 {
    use nndesk_application::SessionTopologySyncState;

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host(Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([5, 6, 7, 8, 1, 2, 3, 4], Utc::now(), 600, false)
        .expect("pin");

    // Set up two sessions: A (FullControl desktop session) and B (concurrent ViewOnly desktop
    // session)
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

    // 1. Session A detects the resolution falling back to 1920x1080 and conditionally commits a new
    //    generation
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

    // Session A syncs its injector and delivers successfully
    let (a_gen, a_need_inj, _) = sync_a
        .pending_delivery(&host, rec_a.session_id)
        .expect("A pending");
    assert_eq!(a_gen, new_gen);
    assert!(a_need_inj);
    sync_a.mark_injector_synced(a_gen);
    sync_a.mark_delivered(a_gen);
    assert!(sync_a.pending_delivery(&host, rec_a.session_id).is_none());

    // 2. Session B must not skip the refresh because A already updated the global list, and after
    //    the first failed send the next tick must keep retrying
    let (b_gen_1, b_need_inj_1, b_displays_1) = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B must also receive update");
    assert_eq!(b_gen_1, new_gen);
    assert!(b_need_inj_1);
    assert_eq!(b_displays_1.last().expect("vdisp").width, 1920);
    sync_b.mark_injector_synced(b_gen_1);
    // Simulate the first DisplayTopology send failing: mark_delivered is not called
    assert_eq!(sync_b.last_delivered_generation(), gen_before_drift);

    // Retry on the next tick: the injector needs no repeated sync, but the control message is still
    // pending delivery
    let (b_gen_2, b_need_inj_2, _) = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B must retry after failed send");
    assert_eq!(b_gen_2, new_gen);
    assert!(!b_need_inj_2);
    sync_b.mark_delivered(b_gen_2);
    assert!(sync_b.pending_delivery(&host, rec_b.session_id).is_none());

    // 3. The user closes a virtual display during async enumeration: the generation advances, and
    //    the old enumeration snapshot (still containing the deleted virtual display) must be
    //    refused atomically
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
