//! Eight-branch priority plain-language attribution decision tree for link diagnostics, plus pure
//! functions judging latency, jitter and bandwidth quality.
//!
//! Attribution order follows OpenUU `LinkDiagnosisEvaluator.DiagnoseHolePunchFailure`, adding peer
//! TUN and single-ended symmetric NAT:
//! visible via LAN mDNS but relayed -> local TUN -> peer TUN -> both ends IPv6 not yet direct ->
//! UDP blocked ->
//! both ends symmetric NAT4 -> one end symmetric NAT4 -> no public IPv6 plus carrier CGNAT.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::diagnostics::{LinkDiagReport, NatTopologyKind};

/// Health level of a diagnostic item.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DiagHealthLevel {
    #[default]
    Good,
    Warning,
    Critical,
}

/// Root-cause categories for a link that failed to connect directly (or connected with hidden
/// risk), ordered from highest to lowest priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkRootCause {
    /// The link is direct with no path-level risk.
    DirectHealthy,
    /// (1) Visible via LAN mDNS but not using a LAN direct connection (AP isolation / multiple
    /// subnets / TUN hijacking LAN traffic).
    SameLanMissed,
    /// (2) A local TUN virtual adapter hijacked the UDP hole-punching traffic.
    LocalTunHijack,
    /// (3) The peer's TUN virtual adapter hijacked the UDP hole-punching traffic.
    RemoteTunHijack,
    /// (4) Both ends have public IPv6 but are not yet direct. Keeps the existing serialized name; a
    /// firewall is only one candidate cause to verify.
    Ipv6FirewallBlocked,
    /// (5) At least one end's network blocks UDP (corporate/campus network).
    UdpBlocked,
    /// (6) Both ends are symmetric NAT4.
    BothSymmetricNat,
    /// (7) One end is symmetric NAT4.
    SingleSymmetricNat,
    /// (8) No public IPv6, and IPv4 sits behind carrier-grade CGNAT.
    CgnatWithoutIpv6,
}

/// Decision tree output: root cause, level and plain-language title/explanation (aimed directly at
/// ordinary users).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LinkDiagnosis {
    pub cause: LinkRootCause,
    pub level: DiagHealthLevel,
    pub headline: String,
    pub detail: String,
    /// Whether to suggest expanding the "copy proxy rules / AI troubleshooting prompt" guidance.
    pub suggest_guides: bool,
}

/// Verdict on latency, jitter and bandwidth quality.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkQualityVerdict {
    Good,
    SevereJitterOrLoss,
    HighLatency,
    LowBandwidth,
}

/// Severe jitter/loss thresholds (loss >= 2%, jitter >= 42ms, or RTT range >= 95ms).
const SEVERE_LOSS_PERCENT: f32 = 2.0;
const SEVERE_JITTER_MS: u32 = 42;
const SEVERE_RTT_SPREAD_MS: u32 = 95;
/// High latency threshold (mean RTT >= 125ms).
const HIGH_LATENCY_MS: u32 = 125;
/// Low bandwidth threshold (downlink < 2.4 Mbps and actually measured).
const LOW_BANDWIDTH_MBPS: f32 = 2.4;

/// Runs the eight-branch priority plain-language attribution decision tree.
///
/// Design: path-level root causes must be ordered by "most likely + most actionable", so users only
/// need the first conclusion to act;
/// Constraint: returns `DirectHealthy` when direct and the mDNS miss does not apply; a local proxy
/// (non-TUN) is only appended as an extra note
/// and never takes the root cause, because system proxies usually do not hijack UDP.
pub fn diagnose_link(report: &LinkDiagReport) -> LinkDiagnosis {
    let local = &report.local_env;
    let remote = &report.remote_env;
    let v6_note = ipv6_status_note(local.has_global_ipv6, remote.has_global_ipv6);

    if report.same_lan_mdns_missed {
        return LinkDiagnosis {
            cause: LinkRootCause::SameLanMissed,
            level: DiagHealthLevel::Critical,
            headline: "On the same LAN but not using a direct LAN connection".to_owned(),
            detail: "The two devices can discover each other on the LAN, but the video detours through a relay/the internet. Common causes: the router has AP isolation/a guest network enabled, the two devices are not on the same subnet, or a proxy's TUN mode took over LAN traffic. Turn off AP isolation or allow the LAN subnet in the proxy.".to_owned(),
            suggest_guides: true,
        };
    }
    if report.path_mode.is_direct() {
        let mut detail = "A peer-to-peer direct connection is established; the video does not go through any relay server.".to_owned();
        if let Some(tun) = local.tun_interface.as_deref().filter(|_| local.has_tun()) {
            detail.push_str(&format!(
                "A virtual network adapter “{tun}” was detected on this computer. If stuttering appears later, add direct rules for NNDesk."
            ));
        }
        return LinkDiagnosis {
            cause: LinkRootCause::DirectHealthy,
            level: DiagHealthLevel::Good,
            headline: "Peer-to-peer direct connection, optimal path".to_owned(),
            detail,
            suggest_guides: false,
        };
    }

    let (cause, headline, mut detail) = classify_relay_cause(report, &v6_note);
    if !local.has_tun() && local.proxy_detected {
        detail.push_str(
            "A system proxy was also detected on this computer, so some traffic may detour through the proxy. Setting NNDesk to direct is recommended.",
        );
    }
    LinkDiagnosis {
        cause,
        level: DiagHealthLevel::Warning,
        headline,
        detail,
        suggest_guides: true,
    }
}

/// Gives troubleshooting direction for relayed or unknown paths. A public address only proves
/// interface configuration; inbound blocking needs separate evidence.
fn classify_relay_cause(report: &LinkDiagReport, v6_note: &str) -> (LinkRootCause, String, String) {
    let local = &report.local_env;
    let remote = &report.remote_env;
    let both_v6 = local.has_global_ipv6 && remote.has_global_ipv6;

    if local.has_tun() {
        let tun = local.tun_interface.as_deref().unwrap_or_default();
        let mut detail = format!(
            "This computer's virtual network adapter “{tun}” (TUN mode of Clash/Mihomo/Surge, etc.) took over UDP traffic, so hole punching packets go into the proxy tunnel and it can only fall back to a relay. Add DIRECT rules for the nndesk-desktop / nndesk-host processes and the server domain, or turn off TUN temporarily."
        );
        if !both_v6 {
            detail.push_str(v6_note);
        }
        return (
            LinkRootCause::LocalTunHijack,
            "The local proxy TUN hijacked direct connection traffic".to_owned(),
            detail,
        );
    }
    if remote.has_tun() {
        let tun = remote.tun_interface.as_deref().unwrap_or_default();
        let mut detail = format!(
            "The host's virtual network adapter “{tun}” took over UDP traffic, so the peer cannot answer hole punching. Add DIRECT rules for nndesk-host / nndesk-desktop in the host's proxy software or turn off TUN."
        );
        if !both_v6 {
            detail.push_str(v6_note);
        }
        return (
            LinkRootCause::RemoteTunHijack,
            "The peer proxy TUN hijacked direct connection traffic".to_owned(),
            detail,
        );
    }
    if both_v6 {
        return (
            LinkRootCause::Ipv6FirewallBlocked,
            "Both sides have public IPv6, but a direct connection is not confirmed yet".to_owned(),
            "Check IPv6 connectivity on both sides first. If the firewall log shows NNDesk UDP traffic being blocked, add an allow rule for that traffic.".to_owned(),
        );
    }
    if local.nat_kind == NatTopologyKind::UdpBlocked
        || remote.nat_kind == NatTopologyKind::UdpBlocked
    {
        return (
            LinkRootCause::UdpBlocked,
            "The current network blocks UDP".to_owned(),
            format!(
                "At least one side is on a network that blocks UDP (common in company, school or hotel networks), so hole punching cannot connect directly and only a relay can be used. Try switching to a phone hotspot or home broadband.{v6_note}"
            ),
        );
    }
    let local_sym = local.nat_kind == NatTopologyKind::Symmetric;
    let remote_sym = remote.nat_kind == NatTopologyKind::Symmetric;
    if local_sym && remote_sym {
        return (
            LinkRootCause::BothSymmetricNat,
            "Both sides are symmetric NAT4; a direct connection depends on port mapping on both sides".to_owned(),
            format!(
                "The public ports on both sides may change with the destination address. When both sides support direct upgrades, they keep the relay session and try a direct connection automatically in the background with port stepping or birthday collision strategies. If it still goes through the relay, enable IPv6 or check the router's UPnP settings.{v6_note}"
            ),
        );
    }
    if local_sym || remote_sym {
        let side = if local_sym {
            "This computer"
        } else {
            "The host"
        };
        return (
            LinkRootCause::SingleSymmetricNat,
            format!("{side} is symmetric NAT4, so hole punching is difficult"),
            format!(
                "The public port of {side} may change with the destination address. When both sides support direct upgrades, they try a direct connection automatically in the background with port stepping or birthday collision strategies while continuing to use the relay. If it still goes through the relay, enable IPv6 on {side} or check the router's UPnP settings.{v6_note}"
            ),
        );
    }
    (
        LinkRootCause::CgnatWithoutIpv6,
        "Carrier-grade NAT + no public IPv6".to_owned(),
        format!(
            "The broadband is behind carrier-grade NAT (CGNAT) and has no usable public IPv6, so it can only forward through a relay for now. Ask the carrier for a public IP or enable IPv6 on the modem.{v6_note}"
        ),
    )
}

/// Builds the supplementary note from both ends' IPv6 availability, reused by several attribution
/// branches.
pub fn ipv6_status_note(local_v6: bool, remote_v6: bool) -> String {
    match (local_v6, remote_v6) {
        (false, false) => " (neither side has public IPv6)",
        (false, true) => " (this computer has no public IPv6)",
        (true, false) => " (the host has no public IPv6)",
        (true, true) => "",
    }
    .to_owned()
}

/// Judges latency/jitter/bandwidth quality: severe jitter or loss > high latency > low bandwidth >
/// good.
///
/// Design: jitter and loss hurt remote control the most (stutter, corrupted frames), so they
/// outrank steady high latency;
/// bandwidth only counts when the measured value is above 0, avoiding false alarms before a speed
/// test.
pub fn evaluate_link_quality(report: &LinkDiagReport) -> LinkQualityVerdict {
    let spread = report.rtt_max_ms.saturating_sub(report.rtt_min_ms);
    if report.loss_percent >= SEVERE_LOSS_PERCENT
        || report.jitter_ms >= SEVERE_JITTER_MS
        || spread >= SEVERE_RTT_SPREAD_MS
    {
        return LinkQualityVerdict::SevereJitterOrLoss;
    }
    if report.rtt_avg_ms >= HIGH_LATENCY_MS {
        return LinkQualityVerdict::HighLatency;
    }
    if report.downlink_mbps > 0.0 && report.downlink_mbps < LOW_BANDWIDTH_MBPS {
        return LinkQualityVerdict::LowBandwidth;
    }
    LinkQualityVerdict::Good
}
