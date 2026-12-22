//! `LinkDiagPanelModel` 双端实测、会话未测被动态与单机预检五态展示模型构造子模块（由 `link_diagnostics_panel.rs` 聚合）。
//!
//! @author kongweiguang

use nndesk_application::{
    DiagHealthLevel, LinkDiagReport, LinkPathMode, diagnose_link, diagnose_local_env,
};

use super::{
    DiagCopyTarget, DiagVisualTone, LinkDiagPanelModel, format_local_probe_env_line,
    format_peer_net_env_line,
};
use crate::bridge::LocalNetProbeSnapshot;

impl LinkDiagPanelModel {
    /// 从会话报告或被动基线构造展示模型（`has_remote_peer == false` 时自动委托单机未测基线）。
    pub fn build(
        report: &LinkDiagReport,
        has_remote_peer: bool,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        if !has_remote_peer {
            return Self::build_local(
                &LocalNetProbeSnapshot {
                    env: report.local_env.clone(),
                    probed: false,
                    probe_elapsed_ms: None,
                    reflexive_addr: None,
                    checked_at_label: None,
                },
                running,
                last_error,
            );
        }
        let diagnosis = diagnose_link(report);
        let (level, detail) = match last_error.map(str::trim).filter(|s| !s.is_empty()) {
            Some(err) => (
                DiagHealthLevel::Warning,
                format!("Diagnostics did not finish: {err}"),
            ),
            None => (diagnosis.level, diagnosis.detail),
        };
        let (tone, collapsed_badge) = if running {
            (DiagVisualTone::Probing, "Detecting…")
        } else {
            let badge = match level {
                DiagHealthLevel::Good => "Direct ready",
                DiagHealthLevel::Warning => "Can be improved",
                DiagHealthLevel::Critical => "Needs checking",
            };
            (DiagVisualTone::from_health(level), badge)
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: diagnosis.headline,
            detail,
            local_env_line: format_peer_net_env_line(&report.local_env),
            remote_env_line: Some(format_peer_net_env_line(&report.remote_env)),
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                "Diagnosing…"
            } else {
                "Seamless diagnostics"
            },
            probe_button_disabled: running,
            rules_button_label: "Copy proxy rules",
            ai_button_label: "Copy AI troubleshooting prompt",
        }
    }

    /// 构造会话内未执行主动 1.5s 双端探测前的诚实被动展示模型：
    /// - 实时遥测已确认直连（局域网 / 公网直连）时如实展示直连就绪，但隐藏未探测的对端环境行；
    /// - 当前处于中继或建链中且尚未探测时，保持中性未测态，绝不拿全空 `PeerNetEnvSnapshot::default()` 伪造「对端未知 / 运营商大内网」黄灯归因。
    pub fn build_passive_session(
        report: &LinkDiagReport,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let is_direct = matches!(
            report.path_mode,
            LinkPathMode::Lan | LinkPathMode::DirectIpv4 | LinkPathMode::DirectIpv6
        );
        if is_direct {
            let mut direct = Self::build(report, true, running, last_error);
            direct.remote_env_line = None;
            return direct;
        }
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let (level, tone, collapsed_badge) = if running {
            (DiagHealthLevel::Good, DiagVisualTone::Probing, "Detecting…")
        } else if trimmed_err.is_some() {
            (
                DiagHealthLevel::Warning,
                DiagVisualTone::Warning,
                "To be confirmed",
            )
        } else if report.path_mode == LinkPathMode::Relay {
            (
                DiagHealthLevel::Warning,
                DiagVisualTone::Neutral,
                "Via relay · not diagnosed",
            )
        } else {
            (
                DiagHealthLevel::Good,
                DiagVisualTone::Neutral,
                "Not checked",
            )
        };
        let headline = if report.path_mode == LinkPathMode::Relay {
            "Currently transferring through an encrypted relay (the reason for no direct connection has not been measured yet)".to_owned()
        } else {
            "Establishing the link (two-side measurement not run yet)".to_owned()
        };
        let detail = match trimmed_err {
            Some(err) => format!("Diagnostics did not finish: {err}"),
            None => "The peer NAT and public IPv6 have not been probed yet. Click “Seamless diagnostics” below to measure both networks within 1.5 seconds and find direct connection improvements.".to_owned(),
        };
        let local_probed = report.local_env.nat_kind != nndesk_domain::NatTopologyKind::Unknown;
        Self {
            level,
            tone,
            collapsed_badge,
            headline,
            detail,
            local_env_line: format_local_probe_env_line(&report.local_env, local_probed),
            remote_env_line: None,
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                "Diagnosing…"
            } else {
                "Seamless diagnostics"
            },
            probe_button_disabled: running,
            rules_button_label: "Copy proxy rules",
            ai_button_label: "Copy AI troubleshooting prompt",
        }
    }

    /// 从主控台本机单端预检快照构造五态诚实展示模型（未探测显示中性灰点「待检测」，隐藏「对端：」行）。
    pub fn build_local(
        probe: &LocalNetProbeSnapshot,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let local_diag = diagnose_local_env(&probe.env, probe.probed);
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let level = if trimmed_err.is_some() {
            DiagHealthLevel::Warning
        } else {
            local_diag.level
        };
        let detail = match trimmed_err {
            Some(err) => format!("Diagnostics did not finish: {err}"),
            None => local_diag.detail.clone(),
        };
        let (tone, collapsed_badge) = if running {
            (DiagVisualTone::Probing, "Detecting…")
        } else if trimmed_err.is_some() {
            (DiagVisualTone::Warning, "To be confirmed")
        } else if local_diag.is_unprobed() {
            (DiagVisualTone::Neutral, local_diag.badge)
        } else {
            (
                DiagVisualTone::from_health(local_diag.level),
                local_diag.badge,
            )
        };
        let metrics_line = if running {
            "Probing STUN nodes from different sources and the local network adapter topology in parallel…".to_owned()
        } else if probe.probed {
            format_local_probe_metrics(probe)
        } else {
            "Public probing not run yet · click “Seamless diagnostics” to measure this computer's NAT and direct connection environment".to_owned()
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: if running && local_diag.is_unprobed() {
                "Checking this computer's NAT and public network environment…".to_owned()
            } else {
                local_diag.headline
            },
            detail,
            local_env_line: format_local_probe_env_line(&probe.env, probe.probed),
            remote_env_line: None,
            metrics_line,
            probe_button_label: if running {
                "Diagnosing…"
            } else {
                "Seamless diagnostics"
            },
            probe_button_disabled: running,
            rules_button_label: "Copy proxy rules",
            ai_button_label: "Copy AI troubleshooting prompt",
        }
    }

    /// 叠加复制按钮 1.5 秒 `"已复制 ✓"` 瞬时反馈文案。
    pub fn with_copy_feedback(mut self, copied: Option<DiagCopyTarget>) -> Self {
        match copied {
            Some(DiagCopyTarget::ProxyRules) => self.rules_button_label = "Copied ✓",
            Some(DiagCopyTarget::AiPrompt) => self.ai_button_label = "Copied ✓",
            None => {}
        }
        self
    }
}

fn format_session_metrics_line(report: &LinkDiagReport, running: bool) -> String {
    if running && report.rtt_avg_ms == 0 {
        "Measuring two-side RTT, jitter and two-way burst throughput…".to_owned()
    } else if report.rtt_avg_ms > 0 || report.uplink_mbps > 0.0 || report.downlink_mbps > 0.0 {
        format!(
            "RTT {} ms · jitter {} ms · up/down {:.1}/{:.1} Mbps · loss {:.1}%",
            report.rtt_avg_ms,
            report.jitter_ms,
            report.uplink_mbps.max(0.0),
            report.downlink_mbps.max(0.0),
            report.loss_percent.max(0.0),
        )
    } else {
        "RTT -- · jitter -- · click “Seamless diagnostics” to measure two-side throughput and NAT"
            .to_owned()
    }
}

fn format_local_probe_metrics(probe: &LocalNetProbeSnapshot) -> String {
    let elapsed = match probe.probe_elapsed_ms {
        Some(ms) => format!("STUN probe {ms} ms"),
        None => "Local probe finished".to_owned(),
    };
    let mapped = match probe
        .reflexive_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(addr) => format!("Public mapping {addr}"),
        None => "Public mapping not detected".to_owned(),
    };
    match probe
        .checked_at_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ts) => format!("{elapsed} · {mapped} · checked at {ts}"),
        None => format!("{elapsed} · {mapped}"),
    }
}
