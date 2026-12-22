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
        (TransportPathKind::Connecting, "Connecting…"),
        (TransportPathKind::DirectWan, "P2P direct"),
        (TransportPathKind::DirectLan, "P2P LAN"),
        (TransportPathKind::Relay, "Encrypted relay"),
    ] {
        for phase in PHASES {
            let suffix = (path == TransportPathKind::Relay && phase == P2pUpgradePhase::Probing)
                .then_some("· traversing");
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
        (
            P2pUpgradePhase::Idle,
            "Direct connection not established",
            "Try switching to P2P",
            false,
        ),
        (
            P2pUpgradePhase::Probing,
            "Traversing in background…",
            "Traversing…",
            true,
        ),
        (
            P2pUpgradePhase::Cooldown,
            "Retrying background maintenance",
            "Try switching to P2P",
            false,
        ),
        (
            P2pUpgradePhase::UpgradedDirect,
            "Direct connection not established",
            "Try switching to P2P",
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
            summary.contains("· traversing"),
            phase == P2pUpgradePhase::Probing
        );
        assert!(!summary.contains("upgraded to direct"));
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
    assert_eq!(action.diagnostic, "This probe round timed out");
    let summary = model.format_copy_summary();
    assert!(summary.contains("P2P probe diagnostics: This probe round timed out"));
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
        assert!(!forced.format_copy_summary().contains("· traversing"));
        for path in [
            TransportPathKind::DirectWan,
            TransportPathKind::DirectLan,
            TransportPathKind::Connecting,
        ] {
            for forced in [false, true] {
                let model = popover(path, phase, forced);
                assert_eq!(model.p2p_upgrade_action, None, "{path:?} {phase:?}");
                assert_eq!(
                    model.format_copy_summary().contains("upgraded to direct"),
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
    assert_eq!(action.button_label, "Traversing…");
    let mut pending = Some(now);
    let mut saw = false;
    assert_eq!(
        path_banner(&relay, &direct, false, &mut pending, &mut saw, now).as_deref(),
        Some("Switched to a P2P direct connection (latency 80ms → 12ms)")
    );
    assert_eq!(
        path_banner(&relay, &direct, false, &mut pending, &mut saw, now).as_deref(),
        Some("Switched to a P2P direct connection automatically (latency 80ms → 12ms)")
    );
    assert_eq!(
        path_banner(&direct, &relay, false, &mut pending, &mut saw, now).as_deref(),
        Some("The direct link fluctuated; switched back to the encrypted relay seamlessly")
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
            Some(
                "This direct traversal attempt did not succeed; continuing with the encrypted relay"
            )
        );
        assert!(pending.is_none() && !saw);
    }
}

/// 中间态 `Connecting` 不能丢失真实稳定路径跃迁：
/// `Relay -> Connecting -> DirectWan` 必须按上一个稳定路径触发一次自动/手动直连提示，
/// 连续相同落点不得重复弹出，且中间态不得清掉手动在途探测标记。
#[test]
fn connecting_intermediate_preserves_relay_to_direct_feedback_once() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::Instant;
    let now = Instant::now();
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        ..Default::default()
    };
    let direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 12,
        ..Default::default()
    };
    let connecting = TelemetrySnapshot {
        path_kind: TransportPathKind::Connecting,
        ..Default::default()
    };

    let mut auto = PathFeedbackState::from_telemetry(&relay);
    assert!(auto.observe(&connecting, false, now).is_none());
    assert_eq!(
        auto.observe(&direct, false, now).as_deref(),
        Some("Switched to a P2P direct connection automatically (latency 80ms → 12ms)")
    );
    assert!(
        auto.observe(&direct, false, now).is_none(),
        "同一稳定路径不得重复弹出"
    );

    let mut manual = PathFeedbackState::from_telemetry(&relay);
    manual.begin_manual_p2p_upgrade(now);
    assert!(manual.observe(&connecting, false, now).is_none());
    assert!(
        manual.manual_p2p_upgrade_pending(),
        "Connecting 中间态不得清除手动探测在途标记"
    );
    assert_eq!(
        manual.observe(&direct, false, now).as_deref(),
        Some("Switched to a P2P direct connection (latency 80ms → 12ms)")
    );
    assert!(!manual.manual_p2p_upgrade_pending());
    assert!(manual.observe(&direct, false, now).is_none());
}

/// `DirectWan -> Connecting -> Relay` 仍须提示一次直连回落中继；
/// 强制中继下不提示但必须更新稳定基线，后续普通采样不得补弹过时回落横幅。
#[test]
fn connecting_intermediate_preserves_direct_to_relay_fallback_once() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::Instant;
    let now = Instant::now();
    let direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectWan,
        rtt_ms: 12,
        ..Default::default()
    };
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        ..Default::default()
    };
    let connecting = TelemetrySnapshot {
        path_kind: TransportPathKind::Connecting,
        ..Default::default()
    };

    let mut state = PathFeedbackState::from_telemetry(&direct);
    assert!(state.observe(&connecting, false, now).is_none());
    assert_eq!(
        state.observe(&relay, false, now).as_deref(),
        Some("The direct link fluctuated; switched back to the encrypted relay seamlessly")
    );
    assert!(
        state.observe(&relay, false, now).is_none(),
        "稳定回落中继后不得重复提示"
    );

    let mut forced = PathFeedbackState::from_telemetry(&direct);
    assert!(forced.observe(&connecting, false, now).is_none());
    assert!(forced.observe(&relay, true, now).is_none());
    assert!(
        forced.observe(&relay, false, now).is_none(),
        "强制中继更新基线后不得补弹过时回落横幅"
    );
}

/// 手动探测跨过 `Connecting` 中间态后仍保留 `saw_probing` 与超时计时，
/// 落回 Relay 时仅提示一次失败，不因中间态丢状态或重复弹出。
#[test]
fn manual_p2p_probe_survives_connecting_and_reports_fallback_once() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        p2p_upgrade_phase: P2pUpgradePhase::Idle,
        ..Default::default()
    };
    let connecting = TelemetrySnapshot {
        path_kind: TransportPathKind::Connecting,
        ..Default::default()
    };
    let probing = TelemetrySnapshot {
        p2p_upgrade_phase: P2pUpgradePhase::Probing,
        ..relay.clone()
    };

    let mut state = PathFeedbackState::from_telemetry(&relay);
    state.begin_manual_p2p_upgrade(now);
    assert!(state.observe(&connecting, false, now).is_none());
    assert!(state.observe(&probing, false, now).is_none());
    assert!(state.observe(&connecting, false, now).is_none());
    assert_eq!(
        state
            .observe(&relay, false, now + Duration::from_secs(1))
            .as_deref(),
        Some("This direct traversal attempt did not succeed; continuing with the encrypted relay")
    );
    assert!(
        state
            .observe(&relay, false, now + Duration::from_secs(2))
            .is_none()
    );
    assert!(!state.manual_p2p_upgrade_pending());

    let mut timed_out = PathFeedbackState::from_telemetry(&relay);
    timed_out.begin_manual_p2p_upgrade(now);
    assert!(timed_out.observe(&connecting, false, now).is_none());
    assert!(timed_out.observe(&relay, false, now).is_none());
    assert_eq!(
        timed_out
            .observe(&relay, false, now + Duration::from_secs(12))
            .as_deref(),
        Some("This direct traversal attempt did not succeed; continuing with the encrypted relay")
    );
}

/// 周期/会话切换后 `reset()` 必须清空旧稳定路径与手动探测状态，
/// 新周期首次观测只建立基线不跨周期误弹，随后周期内真实跃迁仍正常提示。
#[test]
fn reset_clears_stale_settled_path_and_manual_pending() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::Instant;
    let now = Instant::now();
    let relay = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        ..Default::default()
    };
    let direct = TelemetrySnapshot {
        path_kind: TransportPathKind::DirectLan,
        rtt_ms: 4,
        ..Default::default()
    };

    let mut state = PathFeedbackState::from_telemetry(&direct);
    state.begin_manual_p2p_upgrade(now);
    state.reset();
    assert!(!state.manual_p2p_upgrade_pending());
    assert!(
        state.observe(&relay, false, now).is_none(),
        "重置后首次观测只建立基线，不得跨周期误弹直连回落"
    );
    assert_eq!(
        state.observe(&direct, false, now).as_deref(),
        Some("Switched to a P2P direct connection automatically (latency 80ms → 4ms)")
    );
}

/// `Relay/Idle -> begin_manual_p2p_upgrade -> Connecting/Probing -> Relay/Cooldown`
/// 必须在 `Connecting` 早退前记录探测阶段，回落到 Relay/Cooldown 时立即结算失败，无需等待 12 秒兜底超时。
#[test]
fn manual_p2p_probe_crossing_connecting_settles_immediately_on_relay_cooldown() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::Instant;
    let now = Instant::now();
    let relay_idle = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        p2p_upgrade_phase: P2pUpgradePhase::Idle,
        ..Default::default()
    };
    let connecting_probing = TelemetrySnapshot {
        path_kind: TransportPathKind::Connecting,
        p2p_upgrade_phase: P2pUpgradePhase::Probing,
        ..Default::default()
    };
    let relay_cooldown = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        p2p_upgrade_phase: P2pUpgradePhase::Cooldown,
        ..relay_idle.clone()
    };

    let mut state = PathFeedbackState::from_telemetry(&relay_idle);
    state.begin_manual_p2p_upgrade(now);
    assert!(state.manual_p2p_upgrade_pending());
    assert!(state.observe(&connecting_probing, false, now).is_none());
    assert!(
        state.manual_p2p_upgrade_pending(),
        "探测阶段中间采样不得提前清除在途请求"
    );
    assert_eq!(
        state.observe(&relay_cooldown, false, now).as_deref(),
        Some("This direct traversal attempt did not succeed; continuing with the encrypted relay"),
        "回落 Relay/Cooldown 时必须立即结算失败，不等待 12 秒兜底超时"
    );
    assert!(!state.manual_p2p_upgrade_pending());
    assert!(state.observe(&relay_cooldown, false, now).is_none());
}

/// `forced == true` 表示强制中继策略已生效，必须立即清空在途手动探测上下文，
/// 后续即使出现 Probing 或超过 12 秒也不得补弹过期超时失败提示。
#[test]
fn forced_relay_clears_manual_pending_and_suppresses_late_timeout() {
    use nndesk_ui::session::path_feedback::PathFeedbackState;
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let relay_idle = TelemetrySnapshot {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 80,
        p2p_upgrade_phase: P2pUpgradePhase::Idle,
        ..Default::default()
    };
    let relay_cooldown = TelemetrySnapshot {
        p2p_upgrade_phase: P2pUpgradePhase::Cooldown,
        ..relay_idle.clone()
    };
    let relay_probing = TelemetrySnapshot {
        p2p_upgrade_phase: P2pUpgradePhase::Probing,
        ..relay_idle.clone()
    };

    let mut state = PathFeedbackState::from_telemetry(&relay_idle);
    state.begin_manual_p2p_upgrade(now);
    assert!(state.manual_p2p_upgrade_pending());
    assert!(state.observe(&relay_cooldown, true, now).is_none());
    assert!(!state.manual_p2p_upgrade_pending());
    assert!(state.observe(&relay_probing, false, now).is_none());
    assert!(state.observe(&relay_cooldown, false, now).is_none());
    assert!(
        state
            .observe(&relay_cooldown, false, now + Duration::from_secs(12))
            .is_none(),
        "强制中继清空 pending 后不得在超时后补弹失败提示"
    );
}
