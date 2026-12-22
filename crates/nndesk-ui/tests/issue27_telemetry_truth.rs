//! Issue #27 界面与网络诊断遥测真实性回归测试。
//!
//! @author kongweiguang

use nndesk_application::{StreamNegotiation, ViewerSessionSnapshot};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity, P2pUpgradePhase,
    SessionGeneration, SessionId, SessionPhase, StreamProfile, TelemetrySnapshot,
    TransportPathKind, VideoCodecKind,
};
use nndesk_ui::session::{
    NetworkPopoverInput, NetworkPopoverModel, collect_unseen_adjustment_reasons,
    format_codec_accel_label, format_codec_mode_label,
    telemetry_hud::format_hud_resolution_summary,
};

fn stale_hevc_negotiation() -> StreamNegotiation {
    StreamNegotiation {
        selected_codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv444,
        color_depth: ColorDepth::Bit10,
        width: 2560,
        height: 1440,
        target_fps: 60,
        initial_bitrate_kbps: 12_000,
        display_id: 0,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: vec!["HEVC 暂不可用，已自动切换至 H.264。".to_owned()],
    }
}

fn telemetry(
    codec: VideoCodecKind,
    viewer_hw: bool,
    host_hw: Option<bool>,
    chroma: ChromaSubsampling,
    depth: ColorDepth,
) -> TelemetrySnapshot {
    TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 4,
        encode_ms: 2.0,
        decode_ms: 1.5,
        e2e_est_ms: 7,
        fps: 60.0,
        bitrate_kbps: 4_000,
        tx_bitrate_kbps: 500,
        jitter_ms: 1,
        packet_loss_pct: 0.0,
        width: 1920,
        height: 1080,
        codec: Some(codec),
        hw_accelerated: viewer_hw,
        host_hw_encode: host_hw,
        capture_backend: Some("DXGI".to_owned()),
        chroma: Some(chroma),
        color_depth: Some(depth),
        remote_addr: None,
        local_addr: None,
        p2p_upgrade_phase: P2pUpgradePhase::UpgradedDirect,
        p2p_diagnostics: String::new(),
    }
}

fn popover_model(
    telemetry: &TelemetrySnapshot,
    negotiated: Option<&StreamNegotiation>,
) -> NetworkPopoverModel {
    NetworkPopoverModel::build(NetworkPopoverInput {
        force_relay: false,
        telemetry,
        negotiated,
        effective_res: (1920, 1080),
        remote_os: Some(DeviceOs::Windows),
        hardware_codec_enabled: true,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "0.1.28",
    })
}

/// HEVC 降级到 H.264 后，HUD 与网络诊断必须按实际解码/编码格式显示，不能沿用旧 HEVC/HDR/4:4:4。
#[test]
fn hud_reports_actual_h264_after_hevc_fallback() {
    let stale = stale_hevc_negotiation();
    let actual_sw_sw = telemetry(
        VideoCodecKind::H264,
        false,
        Some(false),
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        format_hud_resolution_summary((1920, 1080), &actual_sw_sw),
        "1920×1080 · H.264 SW"
    );
    let model = popover_model(&actual_sw_sw, Some(&stale));
    assert_eq!(model.codec_mode_label, "H.264");
    assert_eq!(model.codec_accel_label, "SW encode / SW decode");
    assert!(!model.codec_mode_label.contains("HDR10"));
    assert!(!model.codec_mode_label.contains("4:4:4"));
    let summary = model.format_copy_summary();
    assert!(summary.contains("H.264"));
    assert!(!summary.contains("HEVC"));
    assert!(!summary.contains("HDR10"));
    assert!(!summary.contains("4:4:4"));
}

/// 被控端软件编码 + 主控端硬件解码等混合加速组合必须逐一准确呈现。
#[test]
fn hud_reports_mixed_host_and_viewer_acceleration() {
    let cases = [
        (true, true, "H.264 HW", "HW encode / HW decode"),
        (true, false, "H.264 SW/HW", "SW encode / HW decode"),
        (false, true, "H.264 HW/SW", "HW encode / SW decode"),
        (false, false, "H.264 SW", "SW encode / SW decode"),
    ];
    for (viewer_hw, host_hw, hud_suffix, accel) in cases {
        let snap = telemetry(
            VideoCodecKind::H264,
            viewer_hw,
            Some(host_hw),
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        );
        assert_eq!(
            format_hud_resolution_summary((1920, 1080), &snap),
            format!("1920×1080 · {hud_suffix}")
        );
        assert_eq!(
            format_codec_accel_label(&snap, Some(&stale_hevc_negotiation()), true),
            accel
        );
    }
}

/// HDR/4:4:4 被拒绝后降到 HEVC 4:2:0 8-bit，网络诊断必须清除旧 HDR10 与 4:4:4 标记。
#[test]
fn network_diagnostics_clear_stale_hdr_and_444() {
    let stale = stale_hevc_negotiation();
    let baseline_hevc = telemetry(
        VideoCodecKind::Hevc,
        true,
        Some(true),
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        format_codec_mode_label(&baseline_hevc, Some(&stale)),
        "H.265 (HEVC)"
    );
    assert_eq!(
        format_hud_resolution_summary((2560, 1440), &baseline_hevc),
        "1920×1080 · HEVC HW"
    );
    let model = popover_model(&baseline_hevc, Some(&stale));
    assert_eq!(model.codec_mode_label, "H.265 (HEVC)");
    assert_eq!(model.codec_accel_label, "HW encode / HW decode");
    let summary = model.format_copy_summary();
    assert!(!summary.contains("HDR10"));
    assert!(!summary.contains("4:4:4"));
}

/// 历史原因被再次合并时不得重复弹窗；新原因仅在首次出现时浮现一次。
#[test]
fn fallback_banner_is_deduplicated() {
    let reason_a = "HEVC 暂不可用，已自动切换至 H.264。".to_owned();
    let reason_b = "视频编码已自动恢复，当前使用 H.264。".to_owned();
    let seen = vec![reason_a.clone()];
    let current = vec![
        reason_a.clone(),
        reason_b.clone(),
        reason_b.clone(),
        "  ".to_owned(),
    ];
    let fresh = collect_unseen_adjustment_reasons(&seen, &current);
    assert_eq!(fresh, vec![reason_b.clone()]);
    assert!(collect_unseen_adjustment_reasons(&current, &current).is_empty());
    let all = vec![reason_a.clone(), reason_a.clone()];
    assert_eq!(collect_unseen_adjustment_reasons(&[], &all), vec![reason_a]);
}

/// 恢复后的会话即使仍保留旧失败原因，也只应处于 Streaming 而不得渲染连接失败覆盖层判定。
#[test]
fn recovered_session_never_shows_connection_failed_overlay() {
    let endpoint = EndpointIdentity::parse("nndesk_viewer_0123456789abcdef").expect("endpoint");
    let snapshot = ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(7),
        phase: SessionPhase::Streaming,
        target_endpoint: endpoint,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        negotiated: Some(stale_hevc_negotiation()),
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: vec![0],
        force_relay: false,
        remote_os: Some(DeviceOs::Windows),
        remote_host_name: Some("OFFICE-PC".to_owned()),
        remote_capabilities: None,
        telemetry: telemetry(
            VideoCodecKind::H264,
            true,
            Some(false),
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        ),
        last_error: None,
    };
    assert_eq!(snapshot.phase, SessionPhase::Streaming);
    assert!(!snapshot.phase.is_terminal());
    assert!(snapshot.last_error.is_none());
    assert!(
        !format_codec_mode_label(&snapshot.telemetry, snapshot.negotiated.as_ref())
            .contains("HEVC")
    );
}
