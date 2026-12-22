//! Direct-rule generator for proxy software (Clash / Mihomo / Surge / sing-box) using `DIRECT` +
//! `fake-ip-filter`,
//! plus the dual-role (Agent backs up and edits config automatically / Chat guides step by step) AI
//! troubleshooting prompt generator.
//!
//! All pure string-assembly functions: take server/relay URLs, hostnames or IPs and output config
//! snippets ready to copy and paste.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::LinkDiagReport,
    diagnostics_eval::{LinkDiagnosis, LinkRootCause},
};

/// Process names NNDesk needs allowed direct (Windows with `.exe`, macOS/Linux without).
pub const NNDESK_DIRECT_PROCESS_NAMES: [&str; 4] = [
    "nndesk-desktop.exe",
    "nndesk-host.exe",
    "nndesk-desktop",
    "nndesk-host",
];

/// Public STUN servers reachable in mainland China; they must go direct, otherwise the proxy
/// pollutes NAT type detection.
pub const DOMESTIC_STUN_HOSTS: [&str; 2] = ["stun.miwifi.com", "stun.chat.bilibili.com"];

/// Set of direct-rule targets (deduplicated and normalized to lowercase).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProxyDirectTargets {
    /// Exact domains (including domestic STUN).
    pub domains: Vec<String>,
    /// IPv4 CIDRs (literal IPs get `/32` automatically).
    pub ipv4_cidrs: Vec<String>,
    /// IPv6 CIDRs (literal IPs get `/128` automatically).
    pub ipv6_cidrs: Vec<String>,
}

/// Rule dialect of the target proxy software.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ProxyRuleFlavor {
    /// Clash Premium / Clash Verge / Mihomo (Clash.Meta) YAML.
    ClashMihomo,
    /// Surge / Loon style conf.
    Surge,
    /// sing-box JSON.
    SingBox,
}

/// AI troubleshooting prompt role.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AiPromptRole {
    /// For an AI agent with terminal/file access: back up first, then edit the config automatically
    /// and verify.
    Agent,
    /// For a ChatGPT-style chat assistant: guide the user through manual edits step by step.
    Chat,
}

/// Collects direct targets from server/relay URLs, hostnames, IPs or CIDR lists, and appends the
/// domestic STUN domains.
///
/// Design: user-entered server addresses come in every format (with scheme, port, path, `[v6]`), so
/// they are parsed once in the domain layer
/// to guarantee identical rules on desktop/mobile/web; constraint: entries with illegal characters
/// are dropped and never written into the config.
pub fn collect_direct_targets(endpoints: &[String]) -> ProxyDirectTargets {
    let mut targets = ProxyDirectTargets::default();
    for raw in endpoints {
        for item in raw.split([',', ';', ' ', '\t', '\r', '\n']) {
            classify_endpoint(item, &mut targets);
        }
    }
    for stun in DOMESTIC_STUN_HOSTS {
        push_unique(&mut targets.domains, stun.to_owned());
    }
    targets
}

/// Generates a `DIRECT` rule snippet for the given dialect (including Clash `fake-ip-filter` /
/// Surge `always-real-ip` / sing-box DNS rules).
///
/// Constraint: the rules must go at the very top of the user's rule list; only add entries, never
/// overwrite the user's existing rules.
pub fn build_proxy_direct_rules(flavor: ProxyRuleFlavor, endpoints: &[String]) -> String {
    let targets = collect_direct_targets(endpoints);
    match flavor {
        ProxyRuleFlavor::ClashMihomo => build_clash_rules(&targets),
        ProxyRuleFlavor::Surge => build_surge_rules(&targets),
        ProxyRuleFlavor::SingBox => build_sing_box_rules(&targets),
    }
}

/// Generates Clash/Mihomo `dns.fake-ip-filter` list entries (one `- 'domain'` per line), so Fake-IP
/// does not pollute hole-punching addresses.
pub fn build_fake_ip_filter(endpoints: &[String]) -> String {
    let targets = collect_direct_targets(endpoints);
    targets
        .domains
        .iter()
        .map(|domain| format!("    - '{domain}'"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generates the dual-role AI troubleshooting prompt: includes the diagnosis, both ends' network
/// environment, and the processes/domains/IPs to allow.
///
/// Design: lets users paste the whole prompt into an AI to get exact steps for their proxy software
/// or modem;
/// the `Agent` role enforces "back up first, append only, verify after editing, roll back on
/// failure" so the AI cannot break the user's existing config.
pub fn build_ai_troubleshoot_prompt(
    role: AiPromptRole,
    report: &LinkDiagReport,
    diagnosis: &LinkDiagnosis,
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
    let facts = format!(
        "[Diagnosis conclusion] {}: {}\n[Local network] {}, public IPv6: {}, TUN: {}, system proxy: {}\n[Peer network] {}, public IPv6: {}, TUN: {}\n[Link] path {:?}, RTT {}/{}/{} ms (avg/min/max), jitter {} ms, loss {:.1}%\n[Processes needing direct] {}\n[Domains/IPs needing direct] {}\nIf you use a self-hosted server, check that the server firewall and security groups allow UDP 7842 / 3478 / 3479.",
        diagnosis.headline,
        diagnosis.detail,
        report.local_env.nat_kind.label_zh(),
        yes_no(report.local_env.has_global_ipv6),
        report.local_env.tun_interface.as_deref().unwrap_or("None"),
        yes_no(report.local_env.proxy_detected),
        report.remote_env.nat_kind.label_zh(),
        yes_no(report.remote_env.has_global_ipv6),
        report.remote_env.tun_interface.as_deref().unwrap_or("None"),
        report.path_mode,
        report.rtt_avg_ms,
        report.rtt_min_ms,
        report.rtt_max_ms,
        report.jitter_ms,
        report.loss_percent,
        NNDESK_DIRECT_PROCESS_NAMES.join(", "),
        domain_items.join(", "),
    );
    let focus = prompt_focus(diagnosis.cause);
    match role {
        AiPromptRole::Agent => format!(
            "You are a network troubleshooting agent with local terminal and file read/write access, running on {os}. The remote desktop software NNDesk cannot connect P2P directly; the diagnostic data is:\n{facts}\n\nPlease handle it automatically with these steps:\n1. {focus}\n2. Locate the running proxy client (Clash Verge / Mihomo / Surge / sing-box, etc.) and the path of its config file currently in effect.\n3. Before changing anything, back up the original config completely as “original-file-name.nndesk-bak-timestamp” and tell me the backup path.\n4. Only append DIRECT rules for the process names, domains and IPs above at the very top of the rule list; for Clash/Mihomo also append the domains to dns.fake-ip-filter; never delete or rewrite any of my existing rules.\n5. After reloading the proxy config, verify that the STUN domains above resolve to real IPs (not 198.18.x.x) and that NNDesk process traffic goes DIRECT.\n6. If any step fails, roll back with the backup immediately and output the failure reason and manual handling suggestions."
        ),
        AiPromptRole::Chat => format!(
            "I am using the remote desktop software NNDesk (system: {os}). It could not connect P2P directly and can only use a relay. The diagnostic data is:\n{facts}\n\nPlease guide me step by step like a patient network engineer:\n1. {focus}\n2. First ask which proxy software or router/modem model I use, then give the exact steps for that interface.\n3. Give me only one step at a time and wait for my result before continuing.\n4. Remind me to back up before changing config; only add DIRECT rules and do not ask me to delete existing rules.\n5. Finally tell me how to confirm the change took effect (for example NNDesk seamless diagnostics showing direct after running it again)."
        ),
    }
}

/// Has the AI troubleshoot from the same evidence the panel uses, and verify actual block records
/// before changing a firewall.
fn prompt_focus(cause: LinkRootCause) -> &'static str {
    match cause {
        LinkRootCause::SameLanMissed => {
            "Focus on checking whether router AP isolation/a guest network or a proxy TUN took over the LAN subnet (192.168.0.0/16, 10.0.0.0/8 and 172.16.0.0/12 need to be allowed)."
        }
        LinkRootCause::LocalTunHijack | LinkRootCause::RemoteTunHijack => {
            "Focus on adding DIRECT rules for the NNDesk processes and server domain in proxy TUN mode, and adding them to fake-ip-filter."
        }
        LinkRootCause::Ipv6FirewallBlocked => {
            "First verify IPv6 connectivity on both sides, then check the firewall log. If blocking is confirmed, only allow the UDP traffic NNDesk needs."
        }
        LinkRootCause::UdpBlocked => {
            "Focus on confirming whether the current network blocks UDP, and suggest switching networks or requesting that UDP be allowed."
        }
        LinkRootCause::BothSymmetricNat | LinkRootCause::SingleSymmetricNat => {
            "Focus on guiding me to enable UPnP/NAT-PMP on the router, switch to bridge dialing or enable IPv6 to get out of symmetric NAT4."
        }
        LinkRootCause::CgnatWithoutIpv6 => {
            "Focus on guiding me to request a public IPv4 from the carrier, or enable IPv6 on the modem and router (SLAAC/DHCPv6-PD)."
        }
        LinkRootCause::DirectHealthy => {
            "Already connected directly; only confirm that proxy rules will not hijack NNDesk traffic later."
        }
    }
}

/// Generates a Clash/Mihomo YAML snippet: DIRECT rules at the top of `rules` +
/// `dns.fake-ip-filter`.
fn build_clash_rules(targets: &ProxyDirectTargets) -> String {
    let mut lines = vec![
        "# NNDesk direct rules (Clash / Clash Verge / Mihomo): append to the very top of the rules: list".to_owned(),
        "rules:".to_owned(),
    ];
    for process in NNDESK_DIRECT_PROCESS_NAMES {
        lines.push(format!("  - PROCESS-NAME,{process},DIRECT"));
    }
    for domain in &targets.domains {
        lines.push(format!("  - DOMAIN,{domain},DIRECT"));
    }
    for cidr in &targets.ipv4_cidrs {
        lines.push(format!("  - IP-CIDR,{cidr},DIRECT,no-resolve"));
    }
    for cidr in &targets.ipv6_cidrs {
        lines.push(format!("  - IP-CIDR6,{cidr},DIRECT,no-resolve"));
    }
    lines.push("# Append to dns.fake-ip-filter so Fake-IP (198.18.0.0/15) does not pollute hole punching addresses".to_owned());
    lines.push("dns:".to_owned());
    lines.push("  fake-ip-filter:".to_owned());
    for domain in &targets.domains {
        lines.push(format!("    - '{domain}'"));
    }
    lines.join("\n")
}

/// Generates a Surge conf snippet: `[Rule]` DIRECT rules + `[General] always-real-ip`.
fn build_surge_rules(targets: &ProxyDirectTargets) -> String {
    let mut lines = vec![
        "# NNDesk direct rules (Surge): append to the very top of the [Rule] section".to_owned(),
        "[Rule]".to_owned(),
    ];
    for process in NNDESK_DIRECT_PROCESS_NAMES {
        lines.push(format!("PROCESS-NAME,{process},DIRECT"));
    }
    for domain in &targets.domains {
        lines.push(format!("DOMAIN,{domain},DIRECT"));
    }
    for cidr in &targets.ipv4_cidrs {
        lines.push(format!("IP-CIDR,{cidr},DIRECT,no-resolve"));
    }
    for cidr in &targets.ipv6_cidrs {
        lines.push(format!("IP-CIDR6,{cidr},DIRECT,no-resolve"));
    }
    lines.push(
        "# Merge into [General] always-real-ip, equivalent to Clash fake-ip-filter".to_owned(),
    );
    lines.push("[General]".to_owned());
    lines.push(format!("always-real-ip = {}", targets.domains.join(", ")));
    lines.join("\n")
}

/// Generates a sing-box JSON snippet: one direct rule each in `route.rules` and `dns.rules`.
fn build_sing_box_rules(targets: &ProxyDirectTargets) -> String {
    let mut cidrs: Vec<String> = targets.ipv4_cidrs.clone();
    cidrs.extend(targets.ipv6_cidrs.iter().cloned());
    let process_names: Vec<String> = NNDESK_DIRECT_PROCESS_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut route_fields = vec![
        format!("\"process_name\": {}", json_string_array(&process_names)),
        format!("\"domain\": {}", json_string_array(&targets.domains)),
    ];
    if !cidrs.is_empty() {
        route_fields.push(format!("\"ip_cidr\": {}", json_string_array(&cidrs)));
    }
    route_fields.push("\"outbound\": \"direct\"".to_owned());
    format!(
        "// NNDesk direct rules (sing-box): insert at the front of the route.rules and dns.rules arrays respectively\n{{\n  \"route\": {{ \"rules\": [ {{ {} }} ] }},\n  \"dns\": {{ \"rules\": [ {{ \"domain\": {}, \"server\": \"local\" }} ] }}\n}}",
        route_fields.join(", "),
        json_string_array(&targets.domains),
    )
}

/// Parses a single endpoint entry and classifies it as domain / IPv4 / IPv6 / CIDR.
fn classify_endpoint(raw: &str, targets: &mut ProxyDirectTargets) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((addr, prefix)) = trimmed.split_once('/')
        && !trimmed.contains("://")
        && prefix.parse::<u8>().is_ok()
    {
        if is_ipv4_literal(addr) && prefix.parse::<u8>().is_ok_and(|p| p <= 32) {
            push_unique(&mut targets.ipv4_cidrs, trimmed.to_owned());
        } else if is_ipv6_literal(addr) && prefix.parse::<u8>().is_ok_and(|p| p <= 128) {
            push_unique(&mut targets.ipv6_cidrs, trimmed.to_ascii_lowercase());
        }
        return;
    }
    let Some(host) = extract_host(trimmed) else {
        return;
    };
    if is_ipv4_literal(&host) {
        push_unique(&mut targets.ipv4_cidrs, format!("{host}/32"));
    } else if is_ipv6_literal(&host) {
        push_unique(&mut targets.ipv6_cidrs, format!("{host}/128"));
    } else if is_valid_domain(&host) {
        push_unique(&mut targets.domains, host);
    }
}

/// Extracts the lowercase hostname from a URL or `host:port` (stripping scheme, user info, port,
/// path and IPv6 brackets).
fn extract_host(raw: &str) -> Option<String> {
    let without_scheme = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']')?.0
    } else if host_port.matches(':').count() > 1 {
        host_port
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Returns whether the string is a valid IPv4 literal (four decimal parts 0-255).
fn is_ipv4_literal(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

/// Returns whether the string is an IPv6 literal (loose check: only hex digits, colons and an
/// optional dotted tail).
fn is_ipv6_literal(host: &str) -> bool {
    host.contains(':')
        && host.len() <= 45
        && host
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
}

/// Returns whether the string is a domain safe to put in a config (only `a-z0-9.-`, at least one
/// dot).
fn is_valid_domain(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= 63 && !label.starts_with('-'))
        && host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
}

/// Order-preserving deduplicating append.
fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Serializes a string array as a JSON array literal (inputs are already validated as safe, but
/// quotes and backslashes are still escaped as a fallback).
fn json_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| format!("\"{}\"", item.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// Converts a boolean to "yes/no".
pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "Yes" } else { "None" }
}
