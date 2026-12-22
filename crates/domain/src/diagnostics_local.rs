//! Ground truth for the single-machine local network precheck and the single-ended AI
//! troubleshooting prompt generator (used when no remote session exists).
//!
//! Design: with no host connected there is no "peer NAT / peer IPv6 / two-ended path"; forcing the
//! two-ended `diagnose_link`
//! would produce false conclusions such as "carrier NAT + host lacks public IPv6" or "both have
//! public IPv6 but a firewall blocks it";
//! and before a STUN probe, or when offline/DNS-restricted, it must honestly distinguish "not
//! checked / probe incomplete / real warning", never faking a green or red dot.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::{NatTopologyKind, PeerNetEnvSnapshot},
    diagnostics_eval::{DiagHealthLevel, LinkDiagnosis, LinkRootCause},
    diagnostics_rules::{
        AiPromptRole, NNDESK_DIRECT_PROCESS_NAMES, collect_direct_targets, yes_no,
    },
};

/// Real lifecycle state of the single-machine network precheck, letting the UI render grey
/// (unchecked) / yellow (hint) / green (ready) dots precisely.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LocalEnvStatus {
    /// The public STUN probe has not run and no local TUN adapter was found (the UI should show a
    /// neutral grey "not checked" dot).
    #[default]
    Unprobed,
    /// A probe was attempted but STUN returned nothing (offline, LAN sandbox, DNS timeout or
    /// Fake-IP interception; not a confirmed UDP block).
    ProbeUnavailable,
    /// This machine has good conditions for cross-network P2P direct connections (cone NAT or a
    /// global unicast IPv6 address).
    Ready,
    /// A real, actionable local improvement was found (TUN adapter, confirmed outbound UDP block,
    /// or symmetric NAT4 without IPv6).
    Advisory,
}

/// Single-machine precheck verdict value object (carries both the precise `LocalEnvStatus` and the
/// compatible three-state `DiagHealthLevel`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalEnvDiagnosis {
    pub status: LocalEnvStatus,
    pub cause: LinkRootCause,
    pub level: DiagHealthLevel,
    /// Collapsed or pill short badge (e.g. "Not checked", "To confirm", "Direct ready", "Needs
    /// tuning", "Relay only").
    pub badge: &'static str,
    pub headline: String,
    pub detail: String,
    pub suggest_guides: bool,
    /// Recommended default AI prompt role (`Agent` for local proxy/TUN, `Chat` for router/network
    /// environment).
    pub preferred_ai_role: AiPromptRole,
}

impl LocalEnvDiagnosis {
    /// Returns whether this is the initial neutral state before any probe (the UI renders a neutral
    /// grey dot, not a success green dot).
    pub fn is_unprobed(&self) -> bool {
        self.status == LocalEnvStatus::Unprobed
    }

    /// Projects into the generic `LinkDiagnosis` structure so callers can reuse the display
    /// components shared with the session state.
    pub fn into_link_diagnosis(self) -> LinkDiagnosis {
        LinkDiagnosis {
            cause: self.cause,
            level: self.level,
            headline: self.headline,
            detail: self.detail,
            suggest_guides: self.suggest_guides,
        }
    }
}

/// Evaluates the single-machine local network (`probed == false` means only the zero-network static
/// adapter/proxy precheck ran, not the public STUN probe).
///
/// Priorities and trade-offs:
/// 1. An active local TUN adapter is 100% confirmed by the static precheck without waiting for
///    STUN, so `Warning` direct-rule guidance is given immediately;
/// 2. `!probed && nat_kind == Unknown` honestly returns `Unprobed` ("not checked"), never a fake
///    green "environment good" or red "UDP blocked";
/// 3. `probed && nat_kind == Unknown` returns `ProbeUnavailable` (`Warning`), distinguishing
///    offline/DNS/Fake-IP from a real UDP block;
/// 4. A real `UdpBlocked` can still remote-control through the encrypted relay, so like the session
///    state it is `Warning`, not a glaring `Critical`;
/// 5. With global IPv6 or cone NAT it is truthfully `Ready`, never including any "host / both
///    sides" wording.
pub fn diagnose_local_env(env: &PeerNetEnvSnapshot, probed: bool) -> LocalEnvDiagnosis {
    if let Some(tun) = env.tun_interface.as_deref().filter(|_| env.has_tun()) {
        return LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::LocalTunHijack,
            level: DiagHealthLevel::Warning,
            badge: "Can be improved",
            headline: "Local proxy TUN virtual network adapter detected".to_owned(),
            detail: format!(
                "This computer's virtual network adapter “{tun}” may take over UDP hole punching traffic and make remote control fall back to a relay. Copy the proxy direct rules below to allow DIRECT for the NNDesk processes and STUN domains."
            ),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Agent,
        };
    }

    match env.nat_kind {
        NatTopologyKind::Unknown if !probed => {
            let detail = if env.proxy_detected {
                "A system proxy was detected on this computer (no TUN virtual network adapter). Click “Seamless diagnostics” to measure this computer's NAT type and public IPv6 direct connection conditions."
            } else {
                "Click “Seamless diagnostics” to measure this computer's NAT type, public IPv6 and proxy direct connection conditions (fully seamless, without interrupting existing connections)."
            };
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Unprobed,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "Not checked",
                headline: "This computer's NAT and public network environment have not been checked yet".to_owned(),
                detail: detail.to_owned(),
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::Unknown => {
            let (headline, detail) = if env.has_global_ipv6 {
                (
                    "Could not finish the STUN probe (public IPv6 available)",
                    "This computer has a public IPv6, but the public STUN domain resolution or probe did not respond (possibly affected by DNS, proxy Fake-IP or network isolation). If a proxy is on, copy the direct rules to allow the STUN domains.",
                )
            } else {
                (
                    "Cannot probe the public NAT type right now",
                    "The public STUN servers did not respond (possibly offline/internal-only network, or DNS intercepted by proxy Fake-IP). LAN direct connections are not affected; for cross-network direct connections check external connectivity or allow the STUN domains.",
                )
            };
            LocalEnvDiagnosis {
                status: LocalEnvStatus::ProbeUnavailable,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Warning,
                badge: "To be confirmed",
                headline: headline.to_owned(),
                detail: detail.to_owned(),
                suggest_guides: true,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::UdpBlocked => LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::UdpBlocked,
            level: DiagHealthLevel::Warning,
            badge: "Relay only",
            headline: "The current network blocks outbound UDP".to_owned(),
            detail: "This computer's network blocks external UDP traffic (common with company/campus network firewalls). Cross-network remote control connects through an encrypted relay automatically; the same LAN or switching to a hotspot restores direct connections.".to_owned(),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Chat,
        },
        NatTopologyKind::Symmetric if !env.has_global_ipv6 => LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::SingleSymmetricNat,
            level: DiagHealthLevel::Warning,
            badge: "Can be improved",
            headline: "This computer is symmetric NAT4 with no public IPv6".to_owned(),
            detail: "Symmetric NAT can only hole punch directly when the peer has cone NAT or a public IP. Enable UPnP on the router, switch to bridge dialing or enable IPv6 to improve the cross-network direct connection rate.".to_owned(),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Chat,
        },
        NatTopologyKind::Symmetric => {
            let mut detail = "This computer has a public IPv6 for direct connections first; IPv4 is symmetric NAT4 and only falls back to a relay when the peer has no IPv6 and is also symmetric NAT.".to_owned();
            append_system_proxy_hint(&mut detail, env.proxy_detected);
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Ready,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "Direct ready",
                headline: "Public IPv6 available (IPv4 is symmetric NAT4)".to_owned(),
                detail,
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::Cone => {
            let (headline, base_detail) = if env.has_global_ipv6 {
                (
                    "This computer is dual stack (cone NAT + public IPv6) and ready for direct connections",
                    "This computer has both an easy-to-punch cone NAT and public IPv6, the best conditions for cross-network P2P direct connections.",
                )
            } else {
                (
                    "This computer's cone NAT direct connection environment is good",
                    "This computer has an easy-to-punch cone NAT with good cross-network P2P direct connection conditions (enabling IPv6 can improve traversal further).",
                )
            };
            let mut detail = base_detail.to_owned();
            append_system_proxy_hint(&mut detail, env.proxy_detected);
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Ready,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "Direct ready",
                headline: headline.to_owned(),
                detail,
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
    }
}

/// Generates the dual-role AI troubleshooting prompt specific to the single-machine precheck (never
/// mixing in fake peer or fake relay data).
///
/// Design: when a user copies the AI prompt from console "Settings -> Network" or mobile "Me"
/// before connecting to any remote device,
/// the conclusion in the prompt must come from exactly the same source as the `LocalEnvDiagnosis`
/// shown in the UI.
pub fn build_local_ai_troubleshoot_prompt(
    role: AiPromptRole,
    env: &PeerNetEnvSnapshot,
    local_diag: &LocalEnvDiagnosis,
    endpoints: &[String],
    host_os: &str,
) -> String {
    let targets = collect_direct_targets(endpoints);
    let mut domain_items: Vec<String> = targets.domains.clone();
    domain_items.extend(targets.ipv4_cidrs.iter().cloned());
    domain_items.extend(targets.ipv6_cidrs.iter().cloned());
    let os = if host_os.trim().is_empty() {
        "desktop system"
    } else {
        host_os.trim()
    };
    let probed = !local_diag.is_unprobed();
    let facts = format!(
        "[Local precheck conclusion] {}: {}\n[Local network] NAT: {}, public IPv6: {}, TUN virtual adapter: {}, system proxy: {}\n[Current session] No remote host connected yet (this is only a local one-sided network precheck, with no peer data)\n[Processes needing direct] {}\n[Domains/IPs needing direct] {}",
        local_diag.headline,
        local_diag.detail,
        env.nat_kind.local_label_zh(probed),
        yes_no(env.has_global_ipv6),
        env.tun_interface.as_deref().unwrap_or("None"),
        yes_no(env.proxy_detected),
        NNDESK_DIRECT_PROCESS_NAMES.join(", "),
        domain_items.join(", "),
    );
    let focus = local_prompt_focus(local_diag);
    match role {
        AiPromptRole::Agent => format!(
            "You are a network configuration and troubleshooting agent with local terminal and file read/write access, running on {os}. I am running a local one-sided network precheck of the remote desktop software NNDesk; the data is:\n{facts}\n\nPlease handle it automatically with these steps:\n1. {focus}\n2. If a proxy client is running on this computer (Clash Verge / Mihomo / Surge / sing-box, etc.), back up the original config completely as “original-file-name.nndesk-bak-timestamp” before changing anything, and tell me the backup path.\n3. Only append DIRECT rules for the process names, domains and IPs above at the very top of the rule list; for Clash/Mihomo also append the domains to dns.fake-ip-filter; never delete or rewrite any of my existing rules.\n4. After reloading the proxy config, verify that the STUN domains above resolve to real public IPs (not 198.18.x.x) and that NNDesk process traffic goes DIRECT.\n5. If any step fails, roll back with the backup immediately and output the failure reason and manual handling suggestions."
        ),
        AiPromptRole::Chat => format!(
            "I am using the remote desktop software NNDesk (local system: {os}). No remote device is connected yet; I ran a local one-sided network precheck first, and the data is:\n{facts}\n\nPlease guide me step by step like a patient network engineer to check or improve this computer's direct connection environment:\n1. {focus}\n2. First confirm whether proxy software is on, or which router/modem model I use, then give the exact steps for that interface.\n3. Give me only one step at a time and wait for my result before continuing.\n4. Remind me to back up before changing any config; only add DIRECT entries to proxy rules and do not ask me to delete existing rules.\n5. Finally tell me how to confirm the settings took effect (for example by clicking “Seamless diagnostics” in NNDesk again to check the local NAT and IPv6 status)."
        ),
    }
}

fn preferred_role_for_proxy(proxy_detected: bool) -> AiPromptRole {
    if proxy_detected {
        AiPromptRole::Agent
    } else {
        AiPromptRole::Chat
    }
}

fn append_system_proxy_hint(detail: &mut String, proxy_detected: bool) {
    if proxy_detected {
        detail.push_str(
            "A system proxy was detected. If traffic detours, configure direct rules for NNDesk.",
        );
    }
}

fn local_prompt_focus(diag: &LocalEnvDiagnosis) -> &'static str {
    match (diag.status, diag.cause) {
        (_, LinkRootCause::LocalTunHijack) => {
            "Focus on adding DIRECT rules for the NNDesk processes and server/STUN domains in proxy TUN mode, and adding them to fake-ip-filter."
        }
        (LocalEnvStatus::ProbeUnavailable, _) => {
            "Focus on checking this computer's external connectivity and whether DNS/proxy Fake-IP intercepts the public STUN domains (the STUN domains need to be added to fake-ip-filter and DIRECT)."
        }
        (_, LinkRootCause::UdpBlocked) => {
            "Focus on confirming whether the current network firewall blocks external UDP, and suggest switching networks, allowing UDP or using the encrypted relay."
        }
        (_, LinkRootCause::SingleSymmetricNat) => {
            "Focus on guiding me to enable UPnP/NAT-PMP on the router, switch the modem to bridge dialing, or enable IPv6 to improve symmetric NAT4."
        }
        (LocalEnvStatus::Unprobed, _) => {
            "First guide me to click “Seamless diagnostics” in NNDesk to finish the local NAT probe, or configure NNDesk direct allow rules for my proxy software in advance."
        }
        (LocalEnvStatus::Ready, _) => {
            "This computer already has good P2P direct connection conditions; if I use proxy software, please help me check the direct rules so traffic is not hijacked when TUN is turned on later."
        }
        _ => "Focus on checking the local proxy direct rules, router UPnP and IPv6 config.",
    }
}
