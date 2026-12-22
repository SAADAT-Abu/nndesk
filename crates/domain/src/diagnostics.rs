//! Plain-language link diagnostics domain model: two-ended network environment snapshots, link
//! health reports and first-order RTT jitter statistics as pure functions.
//!
//! This module only describes "diagnostic facts"; the attribution decision tree is in
//! `diagnostics_eval`, and proxy direct rules and AI troubleshooting prompts are in
//! `diagnostics_rules`; everything is a zero-I/O pure value object shared by desktop, mobile and
//! browser WASM viewers.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

pub use crate::{
    diagnostics_eval::{
        DiagHealthLevel, LinkDiagnosis, LinkQualityVerdict, LinkRootCause, diagnose_link,
        evaluate_link_quality, ipv6_status_note,
    },
    diagnostics_local::{
        LocalEnvDiagnosis, LocalEnvStatus, build_local_ai_troubleshoot_prompt, diagnose_local_env,
    },
    diagnostics_rules::{
        AiPromptRole, DOMESTIC_STUN_HOSTS, NNDESK_DIRECT_PROCESS_NAMES, ProxyDirectTargets,
        ProxyRuleFlavor, build_ai_troubleshoot_prompt, build_fake_ip_filter,
        build_proxy_direct_rules, collect_direct_targets,
    },
};

/// Single-ended NAT topology type (determined by the transport layer comparing mappings from
/// multiple STUN sources).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum NatTopologyKind {
    /// Cone NAT (NAT1-3): the same local port maps consistently to different destinations, so hole
    /// punching can connect directly.
    Cone,
    /// Symmetric NAT (NAT4): each destination maps to a different port, so hole punching rarely
    /// succeeds.
    Symmetric,
    /// Outbound UDP is blocked entirely (common with corporate and campus firewalls).
    UdpBlocked,
    /// Not yet probed, or probing failed.
    #[default]
    Unknown,
}

impl NatTopologyKind {
    /// Returns a plain-language label for ordinary users, shown directly on diagnostic card badges
    /// and in copied reports.
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Cone => "Cone NAT (easy direct)",
            Self::Symmetric => "Symmetric NAT4 (hard direct)",
            Self::UdpBlocked => "UDP blocked",
            Self::Unknown => "Unknown",
        }
    }

    /// Fine-grained label for single-machine precheck: uses `probed` to honestly distinguish "not
    /// checked yet" from "not detected (offline or DNS restricted)".
    pub fn local_label_zh(self, probed: bool) -> &'static str {
        match (self, probed) {
            (Self::Unknown, false) => "Not checked",
            (Self::Unknown, true) => "Not detected (offline or DNS limited)",
            _ => self.label_zh(),
        }
    }
}

/// Single-ended network and capture environment snapshot: sampled locally on the viewer, returned
/// by the host via `DiagProbeResponse`.
///
/// Note: this struct goes over the `postcard` wire (`DiagProbeResponse.host_env`);
/// once released, fields must never be added, removed, changed or reordered; new information must
/// use a new control message variant.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PeerNetEnvSnapshot {
    pub nat_kind: NatTopologyKind,
    /// Whether there is a routable global unicast IPv6 address (excluding `fe80::`, ULA and fake
    /// TUN addresses).
    pub has_global_ipv6: bool,
    /// Name of a detected TUN virtual adapter (e.g. `Clash`, `Mihomo`, `utun7`, `wintun`), or
    /// `None`.
    pub tun_interface: Option<String>,
    /// Whether a system proxy or a common proxy listening port was detected on this machine.
    pub proxy_detected: bool,
    /// Whether a hardware encoder is currently in use (always `false` on the viewer).
    pub hw_encode: bool,
    /// Screen capture backend name (e.g. `DXGI`, `WGC`, `SCK`, `PipeWire`; empty on the viewer).
    pub capture_backend: String,
    /// Descriptions of missing system permissions (e.g. "Screen Recording", "Accessibility").
    pub missing_permissions: Vec<String>,
}

impl PeerNetEnvSnapshot {
    /// Returns whether this end is at risk of TUN virtual adapter hijacking.
    pub fn has_tun(&self) -> bool {
        self.tun_interface
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

/// Transport path mode the link actually uses.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkPathMode {
    /// Direct connection on the same LAN.
    Lan,
    /// Direct connection via public IPv4 hole punching.
    DirectIpv4,
    /// Direct connection over public IPv6.
    DirectIpv6,
    /// Forwarded through an encrypted relay.
    Relay,
    /// Not yet established, or cannot be determined.
    #[default]
    Unknown,
}

impl LinkPathMode {
    /// Returns whether this is a peer-to-peer direct path (LAN or public direct).
    pub fn is_direct(self) -> bool {
        matches!(self, Self::Lan | Self::DirectIpv4 | Self::DirectIpv6)
    }
}

/// Complete report of one transparent link diagnosis (assembled by the transport diagnostics
/// executor and interpreted by the attribution decision tree).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkDiagReport {
    pub path_mode: LinkPathMode,
    pub rtt_avg_ms: u32,
    pub rtt_min_ms: u32,
    pub rtt_max_ms: u32,
    /// Mean absolute first-order difference of adjacent RTT samples (simplified RFC 3550 style
    /// jitter).
    pub jitter_ms: u32,
    pub uplink_mbps: f32,
    pub downlink_mbps: f32,
    /// Packet loss percentage (0.0 to 100.0).
    pub loss_percent: f32,
    pub local_env: PeerNetEnvSnapshot,
    pub remote_env: PeerNetEnvSnapshot,
    /// LAN mDNS discovered the peer, yet the link actually goes through the relay or the public
    /// internet (usually AP isolation or TUN hijacking).
    pub same_lan_mdns_missed: bool,
}

/// RTT sample statistics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct RttStats {
    pub avg_ms: u32,
    pub min_ms: u32,
    pub max_ms: u32,
    pub jitter_ms: u32,
}

/// Computes mean/min/max and first-order difference jitter from RTT samples collected in time
/// order.
///
/// Design: jitter is the mean absolute difference of adjacent samples rather than `max - min`, so a
/// single spike does not inflate overall jitter;
/// Constraint: empty samples return all zeros and a single sample has zero jitter; `u64`
/// accumulation prevents overflow and results are rounded.
pub fn compute_rtt_stats(samples_ms: &[u32]) -> RttStats {
    let Some((&first, rest)) = samples_ms.split_first() else {
        return RttStats::default();
    };
    let mut sum = u64::from(first);
    let mut min_ms = first;
    let mut max_ms = first;
    let mut diff_sum = 0_u64;
    let mut prev = first;
    for &sample in rest {
        sum += u64::from(sample);
        min_ms = min_ms.min(sample);
        max_ms = max_ms.max(sample);
        diff_sum += u64::from(sample.abs_diff(prev));
        prev = sample;
    }
    let count = samples_ms.len() as u64;
    let avg_ms = rounded_div(sum, count);
    let jitter_ms = if rest.is_empty() {
        0
    } else {
        rounded_div(diff_sum, rest.len() as u64)
    };
    RttStats {
        avg_ms,
        min_ms,
        max_ms,
        jitter_ms,
    }
}

/// Converts bytes and elapsed microseconds to Mbps (returns 0 when elapsed is 0, so no division by
/// zero or infinity reaches the UI).
pub fn throughput_mbps(bytes: u64, elapsed_us: u64) -> f32 {
    if elapsed_us == 0 {
        return 0.0;
    }
    let bits = bytes as f64 * 8.0;
    let mbps = bits / elapsed_us as f64;
    if mbps.is_finite() { mbps as f32 } else { 0.0 }
}

/// Rounding integer division saturated to `u32`, used for rounding statistics.
fn rounded_div(numerator: u64, denominator: u64) -> u32 {
    if denominator == 0 {
        return 0;
    }
    let value = (numerator + denominator / 2) / denominator;
    u32::try_from(value).unwrap_or(u32::MAX)
}
