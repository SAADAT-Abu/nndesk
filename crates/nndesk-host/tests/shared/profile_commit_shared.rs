//! 桌面与无头宿主共用的 Profile 原子事务与恢复提交契约。
//!
//! @author kongweiguang

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_application::{
    AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier, DisplayDescriptor,
    HostSessionConfig, HostSessionOrchestrator, HostSessionRecord, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, CursorCaptureMode, CursorMode,
    DeviceOs, StreamProfile, VideoCodecKind,
};

use super::shared_contract::host_cursor::CursorPublisher;
use super::shared_contract::{
    boundary, drain, next_generation, presentations, registry as cursor_registry, snapshot,
    wire_outcome,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};

#[path = "../../src/session_profile_commit.rs"]
mod profile_commit;

use profile_commit::{
    HostProfileUpdate, commit_profile_negotiation, commit_recovery_negotiation,
    rollback_profile_update,
};

type TestSession = (
    Arc<HostSessionOrchestrator>,
    HostSessionRecord,
    ViewerSessionOrchestrator,
    Arc<IrohTransportEndpoint>,
    Arc<IrohTransportEndpoint>,
);

/// 通过真实 Loopback 握手建立独立会话，提交断言不依赖 Mock 编排器状态。
async fn establish_session(tag: &str) -> TestSession {
    let host_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let profile = StreamProfile::balanced();
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: format!("profile-commit-{tag}"),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: profile.clone(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orchestrator"),
    );
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("rotate pin");
    let host_task = {
        let host = Arc::clone(&host);
        let endpoint = Arc::clone(&host_endpoint);
        tokio::spawn(async move {
            let incoming = endpoint.accept().await.expect("accept incoming");
            host.handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
        })
    };
    let viewer = ViewerSessionOrchestrator::new(
        viewer_endpoint.clone() as Arc<dyn TransportEndpoint>,
        host_endpoint.local_endpoint_id(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )
    .expect("viewer orchestrator");
    viewer
        .connect(
            ViewerConnectRequest {
                target: host_endpoint.local_peer_address().expect("host address"),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: format!("profile-commit-{tag}"),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("connect viewer");
    let record = host_task
        .await
        .expect("join host handshake")
        .expect("host handshake");
    (host, record, viewer, host_endpoint, viewer_endpoint)
}

#[tokio::test]
async fn atomic_transaction_commit_and_rollback_use_exact_revision() {
    let (host, record, _viewer, _host_endpoint, _viewer_endpoint) =
        establish_session("atomic").await;
    let session_id = record.session_id;
    let mut profile_b = record.current_profile.clone();
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install B atomically");
    let update_b = HostProfileUpdate::new(record.session_generation, tx_b);
    let mut negotiation_b = record.negotiated.clone();
    negotiation_b.adjustment_reasons = vec!["committed B".to_owned()];
    commit_profile_negotiation(&host, session_id, &update_b, negotiation_b).expect("commit B");

    let mut profile_c = profile_b.clone();
    profile_c.cursor_mode = CursorMode::Smart;
    let tx_c = host
        .handle_profile_update_control(session_id, &profile_c)
        .expect("install C atomically");
    assert_eq!(tx_c.candidate_revision, update_b.tx.candidate_revision + 1);
    let update_c = HostProfileUpdate::new(record.session_generation, tx_c);
    assert!(!rollback_profile_update(&host, session_id, &update_b));
    assert!(rollback_profile_update(&host, session_id, &update_c));

    let restored = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("restored session");
    assert_eq!(restored.current_profile, profile_b);
    assert_eq!(restored.last_committed_profile, profile_b);
    let mut late_c = restored.negotiated.clone();
    late_c.adjustment_reasons = vec!["stale C".to_owned()];
    assert!(
        commit_profile_negotiation(&host, session_id, &update_c, late_c).is_err(),
        "rolled-back C must not commit at its old revision"
    );
}

#[tokio::test]
async fn recovery_with_pending_profile_never_promotes_candidate() {
    let (host, record, _viewer, _host_endpoint, _viewer_endpoint) =
        establish_session("recovery").await;
    let session_id = record.session_id;
    let profile_a = record.current_profile.clone();
    let mut recovery = record.negotiated.clone();
    recovery.selected_codec = VideoCodecKind::H264;
    recovery.chroma = ChromaSubsampling::Yuv420;
    recovery.color_depth = ColorDepth::Bit8;
    recovery.adjustment_reasons = vec!["A recovery".to_owned()];

    let mut profile_b = profile_a.clone();
    profile_b.preferred_codec = VideoCodecKind::Hevc;
    profile_b.chroma = ChromaSubsampling::Yuv444;
    profile_b.color_depth = ColorDepth::Bit10;
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install pending B");
    let update_b = HostProfileUpdate::new(record.session_generation, tx_b);
    commit_recovery_negotiation(
        &host,
        session_id,
        record.session_generation,
        &profile_a,
        recovery,
    )
    .expect("commit A recovery while B is pending");

    let during = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("session during recovery");
    assert_eq!(during.current_profile, profile_b);
    assert_eq!(during.last_committed_profile, profile_a);
    assert!(
        rollback_profile_update(&host, session_id, &update_b),
        "recovery must preserve B's rollback transaction"
    );
    let restored = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("restored A session");
    assert_eq!(restored.current_profile, profile_a);
    assert_eq!(restored.last_committed_profile, profile_a);
}

/// 上一替换初始呈现仍占用容量时，新候选必须在提交 Profile 前失败且不污染已提交 B。
#[tokio::test]
async fn replacement_capacity_rejects_candidate_before_profile_promotion() {
    let (host, record, _viewer, _host_endpoint, _viewer_endpoint) =
        establish_session("capacity-fence").await;
    let session_id = record.session_id;
    let mut profile_b = record.current_profile.clone();
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install B transaction");
    let update_b = HostProfileUpdate::new(record.session_generation, tx_b);
    let mut negotiation_b = update_b.tx.candidate_negotiation.clone();
    negotiation_b.adjustment_reasons = vec!["committed B".to_owned()];
    commit_profile_negotiation(&host, session_id, &update_b, negotiation_b).expect("commit B");
    let committed_b = host
        .committed_host_media_profile(session_id)
        .expect("B committed snapshot");
    assert_eq!(committed_b.profile, profile_b);
    let fallback_b = committed_b.effective_fallback.clone();

    let registry = cursor_registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(1);
    registry.attach_publisher(publisher.clone());
    let mailbox_a = Arc::new(nndesk_media::CursorMailbox::new());
    let (snapshot_a, feed_a) = snapshot(&mailbox_a, CursorCaptureMode::Excluded, 0, 1);
    let gen_a = next_generation();
    assert!(registry.attach_runner_with_generation(1, gen_a, snapshot_a));
    publisher
        .try_reserve()
        .expect("fill sole publisher slot")
        .send(ControlMessage::Ping {
            seq: 1,
            client_ts_us: 0,
        });
    for runner_seq in 1..=128u64 {
        if runner_seq > 1 {
            feed_a.send_boundary(boundary(
                runner_seq,
                CursorCaptureMode::Embedded,
                runner_seq,
            ));
        }
        let outcome = wire_outcome(&registry, 1, gen_a, runner_seq, runner_seq);
        assert!(outcome.backpressured);
    }
    let mailbox_b = Arc::new(nndesk_media::CursorMailbox::new());
    let (snapshot_b, _feed_b) = snapshot(&mailbox_b, CursorCaptureMode::Separate, 128, 129);
    let gen_b = next_generation();
    assert!(registry.attach_primary_runner_with_generation(1, gen_b, snapshot_b));
    assert!(!registry.can_attach_primary_runner(1));

    let mut profile_c = profile_b.clone();
    profile_c.cursor_mode = CursorMode::Smart;
    let tx_c = host
        .handle_profile_update_control(session_id, &profile_c)
        .expect("install candidate C");
    let update_c = HostProfileUpdate::new(record.session_generation, tx_c);
    // 宿主重建在任何 Profile 提交前调用同一前检；失败路径必须回滚候选并保留 B。
    assert!(!registry.can_attach_primary_runner(1));
    let committed_before_reject = host
        .committed_host_media_profile(session_id)
        .expect("committed B remains");
    assert_eq!(committed_before_reject.profile, profile_b);
    assert_eq!(committed_before_reject.effective_fallback, fallback_b);
    let active_before_reject = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("active candidate C session");
    assert_eq!(active_before_reject.last_committed_profile, profile_b);

    let mailbox_c = Arc::new(nndesk_media::CursorMailbox::new());
    let (snapshot_c, _feed_c) = snapshot(&mailbox_c, CursorCaptureMode::Excluded, 129, 130);
    let gen_c = next_generation();
    assert!(!registry.attach_primary_runner_with_generation(1, gen_c, snapshot_c));
    {
        let state = registry.lock();
        let stream = super::shared_contract::host_cursor::HostCursorRegistry::stream_ref(&state, 1)
            .expect("B stream");
        assert_eq!(stream.runner_generation, gen_b);
        let initial = stream
            .pending_initial_presentation
            .as_ref()
            .expect("B initial still owns slot");
        assert_eq!(initial.actual_mode, CursorCaptureMode::Separate);
    }
    assert!(rollback_profile_update(&host, session_id, &update_c));
    let committed_after = host
        .committed_host_media_profile(session_id)
        .expect("B after rollback");
    assert_eq!(committed_after.profile, profile_b);
    assert_eq!(committed_after.effective_fallback, fallback_b);
    let active = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("active B session");
    assert_eq!(active.current_profile, profile_b);
    assert_eq!(active.last_committed_profile, profile_b);

    let first_b = wire_outcome(&registry, 1, gen_b, 129, 129);
    assert!(first_b.backpressured);
    assert!(matches!(
        drain(&mut rx).as_slice(),
        [ControlMessage::Ping { seq: 1, .. }]
    ));
    let mut updates = Vec::new();
    for _ in 0..129 {
        publisher.notify_capacity();
        updates.extend(presentations(&drain(&mut rx)));
    }
    assert_eq!(updates.len(), 129);
    assert_eq!(updates[128].capture_mode, CursorCaptureMode::Separate);
    assert_eq!(updates[128].effective_from_frame_seq, 129);
    assert!(registry.can_attach_primary_runner(1));

    let mailbox_c2 = Arc::new(nndesk_media::CursorMailbox::new());
    let (snapshot_c2, _feed_c2) = snapshot(&mailbox_c2, CursorCaptureMode::Excluded, 200, 300);
    let gen_c2 = next_generation();
    assert!(registry.attach_primary_runner_with_generation(1, gen_c2, snapshot_c2,));
    assert_eq!(registry.runner_generation(1), Some(gen_c2));
}

#[tokio::test]
async fn recovery_does_not_reroute_pending_hevc_candidate_to_h264() {
    let (host, record, _viewer, _host_endpoint, _viewer_endpoint) =
        establish_session("candidate-codec").await;
    let session_id = record.session_id;
    let mut profile_a = record.current_profile.clone();
    profile_a.preferred_codec = VideoCodecKind::H264;
    profile_a.chroma = ChromaSubsampling::Yuv420;
    profile_a.color_depth = ColorDepth::Bit8;
    profile_a.cursor_mode = CursorMode::DesktopLocal;
    let tx_a = host
        .handle_profile_update_control(session_id, &profile_a)
        .expect("install running A");
    let update_a = HostProfileUpdate::new(record.session_generation, tx_a);
    let mut negotiation_a = update_a.tx.candidate_negotiation.clone();
    negotiation_a.selected_codec = VideoCodecKind::H264;
    negotiation_a.adjustment_reasons = vec!["running A H264".to_owned()];
    commit_profile_negotiation(&host, session_id, &update_a, negotiation_a.clone())
        .expect("commit running A");

    let mut profile_b = profile_a.clone();
    profile_b.preferred_codec = VideoCodecKind::Hevc;
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install pending B");
    assert_eq!(
        tx_b.candidate_negotiation.selected_codec,
        VideoCodecKind::Hevc
    );
    let update_b = HostProfileUpdate::new(record.session_generation, tx_b);

    // A 编码器恢复完成时活动协商回到 H264，但 B 事务冻结的候选仍是 HEVC。
    let mut recovery = negotiation_a;
    recovery.selected_codec = VideoCodecKind::H264;
    recovery.adjustment_reasons = vec!["A encoder recovery".to_owned()];
    let recovered = commit_recovery_negotiation(
        &host,
        session_id,
        record.session_generation,
        &profile_a,
        recovery,
    )
    .expect("commit A recovery");
    assert_eq!(recovered.selected_codec, VideoCodecKind::H264);
    let active = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("active recovered session");
    let committed_a = active
        .last_committed_effective_fallback
        .as_ref()
        .expect("A committed fallback");
    assert_eq!(committed_a.codec, VideoCodecKind::H264);
    assert_eq!(
        update_b.tx.candidate_negotiation.selected_codec,
        VideoCodecKind::Hevc
    );
    assert_ne!(
        update_b.tx.candidate_negotiation.selected_codec, committed_a.codec,
        "B must still require a HEVC rebuild instead of taking the H264 shortcut"
    );

    let committed_b = commit_profile_negotiation(
        &host,
        session_id,
        &update_b,
        update_b.tx.candidate_negotiation.clone(),
    )
    .expect("commit B from frozen candidate");
    assert_eq!(committed_b.selected_codec, VideoCodecKind::Hevc);
    let final_profile = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == session_id)
        .expect("active B session");
    assert_eq!(final_profile.last_committed_profile, profile_b);
}
