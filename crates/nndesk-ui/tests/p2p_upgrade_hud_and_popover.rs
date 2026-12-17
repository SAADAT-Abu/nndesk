//! 覆盖实际承载路径、后台阶段与强制中继策略的组合。
//!
//! @author kongweiguang

use nndesk_domain::{DeviceOs, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind};
use nndesk_ui::session::{
    NetworkPopoverInput, NetworkPopoverModel, telemetry_hud::format_hud_path_badge,
};

const PHASES: [P2pUpgradePhase; 5] = [
    P2pUpgradePhase::Unavailable,
    P2pUpgradePhase::Idle,
    P2pUpgradePhase::Probing,
    P2pUpgradePhase::UpgradedDirect,
    P2pUpgradePhase::Cooldown,
];

/// 逐一验证路径标签，防止阶段滞后时在直连或建链状态残留探测后缀。
#[test]
fn hud_badge_reports_actual_path_in_every_phase() {
    for (path, label) in [
        (TransportPathKind::Connecting, "连接中…"),
        (TransportPathKind::DirectWan, "P2P 直连"),
        (TransportPathKind::DirectLan, "P2P 局域网"),
        (TransportPathKind::Relay, "加密中转"),
    ] {
        for phase in PHASES {
            let suffix = (path == TransportPathKind::Relay && phase == P2pUpgradePhase::Probing)
                .then_some("· 穿透中");
            assert_eq!(
                format_hud_path_badge(path, phase),
                (label, suffix),
                "{path:?} {phase:?}"
            );
        }
    }
}

/// 通过真实的模型入口注入策略，避免测试绕过强制中继的互斥判断。
fn popover(
    path_kind: TransportPathKind,
    p2p_upgrade_phase: P2pUpgradePhase,
    force_relay: bool,
) -> NetworkPopoverModel {
    NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &TelemetrySnapshot {
            path_kind,
            p2p_upgrade_phase,
            ..Default::default()
        },
        force_relay,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: false,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "test",
    })
}

/// 冷却期允许主动重试，但探测中的按钮须禁用，且中继不能提前宣告升级成功。
#[test]
fn relay_action_matches_phase_and_copy_summary() {
    for (phase, status, label, disabled) in [
        (P2pUpgradePhase::Idle, "直连未建立", "尝试切换 P2P", false),
        (P2pUpgradePhase::Probing, "后台穿透中…", "穿透中…", true),
        (
            P2pUpgradePhase::Cooldown,
            "后台维护重试中",
            "尝试切换 P2P",
            false,
        ),
        (
            P2pUpgradePhase::UpgradedDirect,
            "直连未建立",
            "尝试切换 P2P",
            false,
        ),
    ] {
        let model = popover(TransportPathKind::Relay, phase, false);
        let action = model.p2p_upgrade_action.expect("普通中继应展示操作");
        assert_eq!(
            (
                action.status_text,
                action.button_label,
                action.button_disabled
            ),
            (status, label, disabled)
        );
        let summary = model.format_copy_summary();
        assert_eq!(
            summary.contains("· 穿透中"),
            phase == P2pUpgradePhase::Probing
        );
        assert!(!summary.contains("已升级直连"));
    }
}

/// 脱敏后的最近一轮诊断应只显示稳定短语，且复制摘要保留既有结构。
#[test]
fn relay_diagnostics_are_concise_and_never_leak_addresses() {
    let model = NetworkPopoverModel::build(NetworkPopoverInput {
        telemetry: &TelemetrySnapshot {
            path_kind: TransportPathKind::Relay,
            p2p_upgrade_phase: P2pUpgradePhase::Cooldown,
            p2p_diagnostics:
                "中继 · 原生路径 · 第2轮 探测或握手超时；10秒后继续维护复查 203.0.113.9:3478"
                    .to_owned(),
            ..Default::default()
        },
        force_relay: false,
        negotiated: None,
        effective_res: (0, 0),
        remote_os: None,
        hardware_codec_enabled: false,
        local_os: DeviceOs::Windows,
        local_arch: "x86_64",
        client_version: "test",
    });
    let action = model.p2p_upgrade_action.expect("普通中继应展示操作");
    assert_eq!(action.diagnostic, "本轮探测超时");
    let summary = model.format_copy_summary();
    assert!(summary.contains("P2P 探测诊断：本轮探测超时"));
    assert!(!summary.contains("203.0.113.9") && !summary.contains("第2轮"));
}

/// 强制中继尊重用户策略；直连和建链路径在任意后台阶段均不占用操作行。
#[test]
fn popover_hides_inapplicable_actions() {
    assert!(
        popover(
            TransportPathKind::Relay,
            P2pUpgradePhase::Unavailable,
            false
        )
        .p2p_upgrade_action
        .is_none()
    );
    for phase in PHASES {
        let forced = popover(TransportPathKind::Relay, phase, true);
        assert_eq!(forced.p2p_upgrade_action, None);
        assert!(!forced.format_copy_summary().contains("· 穿透中"));
        for path in [
            TransportPathKind::DirectWan,
            TransportPathKind::DirectLan,
            TransportPathKind::Connecting,
        ] {
            for forced in [false, true] {
                let model = popover(path, phase, forced);
                assert_eq!(model.p2p_upgrade_action, None, "{path:?} {phase:?}");
                assert_eq!(
                    model.format_copy_summary().contains("已升级直连"),
                    path != TransportPathKind::Connecting
                        && phase == P2pUpgradePhase::UpgradedDirect
                );
            }
        }
    }
}

/// 推进窗口本地时间，覆盖手动、自动回退以及错过探测帧的超时。
#[test]
fn optimistic_action_and_path_feedback() {
    use nndesk_ui::session::{network_popover::P2pUpgradeActionModel, path_feedback::path_banner};
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        p2p_upgrade_phase: P2pUpgradePhase::Idle,
        ..Default::default()
    };
    let direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 12,
        ..Default::default()
    };
    let action = P2pUpgradeActionModel::for_path(&relay, false, true).unwrap();
    assert!(action.button_disabled);
    assert_eq!(action.button_label, "穿透中…");
    let mut pending = Some(now);
    let mut saw = false;
    assert_eq!(
        path_banner(&relay, &direct, false, &mut pending, &mut saw, now).as_deref(),
        Some("已切换至 P2P 直连（延迟 80ms → 12ms）")
    );
    assert_eq!(
        path_banner(&relay, &direct, false, &mut pending, &mut saw, now).as_deref(),
        Some("已自动切换至 P2P 直连（延迟 80ms → 12ms）")
    );
    assert_eq!(
        path_banner(&direct, &relay, false, &mut pending, &mut saw, now).as_deref(),
        Some("直连链路波动，已无缝切回加密中转")
    );
    assert!(path_banner(&direct, &relay, true, &mut pending, &mut saw, now).is_none());
    for observed in [true, false] {
        pending = Some(now);
        if observed {
            let probing = TelemetrySnapshot {
                p2p_upgrade_phase: P2pUpgradePhase::Probing,
                ..relay.clone()
            };
            assert!(path_banner(&relay, &probing, false, &mut pending, &mut saw, now).is_none());
        }
        let next = if observed {
            now
        } else {
            now + Duration::from_secs(12)
        };
        assert_eq!(
            path_banner(&relay, &relay, false, &mut pending, &mut saw, next).as_deref(),
            Some("本次直连穿透未成功，当前继续使用加密中转")
        );
        assert!(pending.is_none() && !saw);
    }
}
