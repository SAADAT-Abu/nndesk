//! Unit tests for the domain session state machine, generation cross-talk protection, quality tiers
//! and the device aggregate.
//!
//! @author kongweiguang

use chrono::{Duration, Utc};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, CursorMode, Device, DeviceOs, DomainErrorCode,
    EndpointIdentity, MacAddress, QualityPreset, QuickLaunchPreset, RemoteSession,
    SessionGeneration, SessionPhase, StreamProfile, TelemetrySnapshot, TransportPathKind,
    VideoCodecKind, WakeOnLanConfig,
};
use uuid::Uuid;

fn sample_endpoint() -> EndpointIdentity {
    EndpointIdentity::parse("nndesk_node_alpha_0123456789abcdef").expect("valid endpoint")
}

#[test]
fn session_follows_legal_lifecycle_and_rejects_illegal_jumps() {
    let now = Utc::now();
    let mut session = RemoteSession::new(
        sample_endpoint(),
        None,
        AccessMode::FullControl,
        StreamProfile::office_true_color(),
        now,
    )
    .expect("session created");

    assert_eq!(session.phase(), SessionPhase::Idle);
    assert_eq!(session.generation(), SessionGeneration(1));
    assert!(!session.can_send_input());

    // Jumping straight from Idle to Streaming is forbidden
    let err = session
        .transition_to(SessionPhase::Streaming, now)
        .expect_err("illegal jump must fail");
    assert_eq!(err.code(), DomainErrorCode::InvalidStateTransition);

    session.begin_connect(now).expect("begin connect");
    session
        .transition_to(SessionPhase::ConnectingTransport, now)
        .expect("connecting");
    session
        .transition_to(SessionPhase::Authenticating, now)
        .expect("auth");
    session
        .transition_to(SessionPhase::NegotiatingStream, now)
        .expect("negotiating");
    session
        .transition_to(SessionPhase::Streaming, now)
        .expect("streaming");

    assert!(session.can_send_input());
    assert!(session.connected_at().is_some());

    // After downgrading to view mode, sending input must be forbidden immediately
    session.apply_granted_access_mode(AccessMode::ViewOnly, now);
    assert!(!session.can_send_input());

    // Quality tier hot updates are supported while streaming
    let mut game = StreamProfile::high_refresh_game();
    game.target_fps = 120;
    session
        .update_profile(game.clone(), now)
        .expect("hot update allowed");
    assert_eq!(session.profile(), &game);
}

/// After reconnecting, telemetry must be isolated by generation, including path state upgraded by
/// the previous generation.
#[test]
fn generation_advances_on_reconnect_and_disconnect_and_rejects_stale_telemetry() {
    let now = Utc::now();
    let mut session = RemoteSession::new(
        sample_endpoint(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
        now,
    )
    .expect("session created");

    session.begin_connect(now).expect("connect");
    session
        .transition_to(SessionPhase::ConnectingTransport, now)
        .expect("connecting");
    session
        .transition_to(SessionPhase::Authenticating, now)
        .expect("auth");
    session
        .transition_to(SessionPhase::NegotiatingStream, now)
        .expect("negotiate");
    session
        .transition_to(SessionPhase::Streaming, now)
        .expect("stream");

    let gen1 = session.generation();
    let snapshot = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 3,
        encode_ms: 1.8,
        decode_ms: 1.2,
        e2e_est_ms: 7,
        fps: 144.0,
        bitrate_kbps: 24_000,
        packet_loss_pct: 0.0,
        width: 2560,
        height: 1440,
        codec: Some(VideoCodecKind::Hevc),
        hw_accelerated: true,
        chroma: Some(ChromaSubsampling::Yuv444),
        color_depth: Some(ColorDepth::Bit10),
        remote_addr: None,
        local_addr: None,
        tx_bitrate_kbps: 1_200,
        jitter_ms: 2,
        host_hw_encode: Some(true),
        capture_backend: Some("DXGI".to_owned()),
        p2p_upgrade_phase: nndesk_domain::P2pUpgradePhase::UpgradedDirect,
        p2p_diagnostics: "局域网直连 · P2P 升级路径".to_owned(),
    };
    session
        .record_telemetry(gen1, snapshot.clone(), now)
        .expect("current generation accepted");

    let reconnect = session
        .enter_reconnecting("network drop", now + Duration::seconds(1))
        .expect("reconnect 1");
    assert_eq!(reconnect.to, SessionPhase::Reconnecting { attempt: 1 });
    assert!(reconnect.generation > gen1);

    let stale_err = session
        .record_telemetry(gen1, snapshot, now + Duration::seconds(2))
        .expect_err("stale generation must be rejected");
    assert_eq!(stale_err.code(), DomainErrorCode::StaleGeneration);

    let disconnect = session
        .begin_disconnect(now + Duration::seconds(3))
        .expect("disconnect");
    assert!(disconnect.generation > reconnect.generation);
    session
        .mark_closed(now + Duration::seconds(4))
        .expect("closed");

    let profile_err = session
        .update_profile(StreamProfile::ultra_hdr(), now + Duration::seconds(5))
        .expect_err("terminal session forbids profile update");
    assert_eq!(profile_err.code(), DomainErrorCode::InvalidStateTransition);

    // Terminal sessions refuse telemetry snapshot writes
    let closed_gen = session.generation();
    let telemetry_err = session
        .record_telemetry(
            closed_gen,
            TelemetrySnapshot::default(),
            now + Duration::seconds(6),
        )
        .expect_err("terminal session forbids telemetry");
    assert_eq!(
        telemetry_err.code(),
        DomainErrorCode::InvalidStateTransition
    );

    // Restarting from the Closed terminal state must bump the generation, and an illegal
    // begin_connect must not clobber the existing last_error
    let restarted = session
        .begin_connect(now + Duration::seconds(7))
        .expect("restart from Closed");
    assert!(restarted.generation > closed_gen);
    let fail_transition = session
        .mark_failed("auth rejected", now + Duration::seconds(8))
        .expect("mark failed");
    assert!(fail_transition.generation > restarted.generation);
    assert_eq!(session.last_error(), Some("auth rejected"));
}

#[test]
fn stream_profile_validation_and_device_aggregate_invariants() {
    let mut bad = StreamProfile::balanced();
    bad.target_fps = 0;
    assert_eq!(
        bad.validate().expect_err("0 fps invalid").code(),
        DomainErrorCode::InvalidArgument
    );

    let mut bad_bitrate = StreamProfile::office_true_color();
    bad_bitrate.min_bitrate_kbps = 50_000;
    bad_bitrate.max_bitrate_kbps = 10_000;
    assert_eq!(
        bad_bitrate
            .validate()
            .expect_err("max < min invalid")
            .code(),
        DomainErrorCode::InvalidArgument
    );

    let now = Utc::now();
    let mut device = Device::new("  bwy-bjb  ", sample_endpoint(), DeviceOs::Windows, now)
        .expect("device created");
    assert_eq!(device.name, "bwy-bjb");

    let mac = MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("valid mac");
    let packet = mac.magic_packet();
    assert_eq!(&packet[..6], &[0xFF; 6]);
    assert_eq!(&packet[6..12], &mac.0);
    assert_eq!(&packet[96..102], &mac.0);
    device
        .set_wol(Some(WakeOnLanConfig::new(mac)), now)
        .expect("valid wol");

    let preset_id = Uuid::new_v4();
    let preset = QuickLaunchPreset {
        id: preset_id,
        name: "超清办公 4:4:4".to_owned(),
        description: "写代码专用无色度模糊".to_owned(),
        profile: StreamProfile {
            quality_preset: QualityPreset::OfficeTrueColor,
            target_fps: 60,
            min_bitrate_kbps: 4_000,
            max_bitrate_kbps: 45_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        },
        preferred_display_id: Some(0),
        access_mode: AccessMode::FullControl,
    };
    device.upsert_preset(preset, now).expect("preset added");
    assert_eq!(device.presets.len(), 1);
    assert!(device.remove_preset(preset_id, now));
    assert!(device.presets.is_empty());
}
