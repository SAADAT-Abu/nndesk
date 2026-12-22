//! External unit tests for the eight-branch plain-language link diagnostics attribution tree,
//! first-order RTT jitter, proxy direct rules and dual-role AI prompts.
//!
//! @author kongweiguang

use nndesk_domain::{
    AiPromptRole, DOMESTIC_STUN_HOSTS, DiagHealthLevel, LinkDiagReport, LinkPathMode,
    LinkQualityVerdict, LinkRootCause, LocalEnvStatus, NNDESK_DIRECT_PROCESS_NAMES,
    NatTopologyKind, PeerNetEnvSnapshot, ProxyRuleFlavor, TelemetrySnapshot,
    build_ai_troubleshoot_prompt, build_fake_ip_filter, build_local_ai_troubleshoot_prompt,
    build_proxy_direct_rules, collect_direct_targets, compute_rtt_stats, diagnose_link,
    diagnose_local_env, evaluate_link_quality, throughput_mbps,
};

fn base_relay_report() -> LinkDiagReport {
    LinkDiagReport {
        path_mode: LinkPathMode::Relay,
        rtt_avg_ms: 46,
        rtt_min_ms: 38,
        rtt_max_ms: 62,
        jitter_ms: 6,
        uplink_mbps: 12.5,
        downlink_mbps: 18.0,
        loss_percent: 0.0,
        local_env: PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: false,
            tun_interface: None,
            proxy_detected: false,
            hw_encode: false,
            capture_backend: String::new(),
            missing_permissions: Vec::new(),
        },
        remote_env: PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: false,
            tun_interface: None,
            proxy_detected: false,
            hw_encode: true,
            capture_backend: "DXGI".to_owned(),
            missing_permissions: Vec::new(),
        },
        same_lan_mdns_missed: false,
    }
}

#[test]
fn rtt_stats_computes_first_difference_jitter_and_throughput_guards_zero_elapsed() {
    assert_eq!(compute_rtt_stats(&[]).avg_ms, 0);
    let single = compute_rtt_stats(&[18]);
    assert_eq!(single.avg_ms, 18);
    assert_eq!(single.min_ms, 18);
    assert_eq!(single.max_ms, 18);
    assert_eq!(single.jitter_ms, 0);

    // Samples [10, 20, 14, 26]: mean 70/4 = 18 (rounded), first-order differences [10, 6, 12] with
    // mean 28/3 = 9
    let stats = compute_rtt_stats(&[10, 20, 14, 26]);
    assert_eq!(stats.avg_ms, 18);
    assert_eq!(stats.min_ms, 10);
    assert_eq!(stats.max_ms, 26);
    assert_eq!(stats.jitter_ms, 9);

    assert_eq!(throughput_mbps(524_288, 0), 0.0);
    let mbps = throughput_mbps(500_000, 100_000);
    assert!((mbps - 40.0).abs() < 0.01);
}

/// Constrains diagnostic priority and troubleshooting advice; a public address only proves
/// interface configuration, and firewall blocking needs extra evidence.
#[test]
fn decision_tree_evaluates_all_eight_priority_branches_in_strict_order() {
    // 0. Direct healthy state (a local TUN still gets a gentle hint but is not misjudged as a relay
    //    fault)
    let mut direct = base_relay_report();
    direct.path_mode = LinkPathMode::DirectIpv6;
    direct.local_env.tun_interface = Some("Mihomo".to_owned());
    let diag_direct = diagnose_link(&direct);
    assert_eq!(diag_direct.cause, LinkRootCause::DirectHealthy);
    assert_eq!(diag_direct.level, DiagHealthLevel::Good);
    assert!(diag_direct.detail.contains("Mihomo"));

    // (1) Highest priority: visible via LAN mDNS yet not using a LAN direct connection (overrides
    // all later TUN / IPv6 / NAT conditions)
    let mut b1 = base_relay_report();
    b1.same_lan_mdns_missed = true;
    b1.local_env.tun_interface = Some("Clash".to_owned());
    b1.local_env.has_global_ipv6 = true;
    b1.remote_env.has_global_ipv6 = true;
    let d1 = diagnose_link(&b1);
    assert_eq!(d1.cause, LinkRootCause::SameLanMissed);
    assert_eq!(d1.level, DiagHealthLevel::Critical);

    // (2) Local TUN virtual adapter hijacking (outranks peer TUN and two-ended IPv6)
    let mut b2 = base_relay_report();
    b2.local_env.tun_interface = Some("Mihomo-TUN".to_owned());
    b2.remote_env.tun_interface = Some("utun8".to_owned());
    b2.local_env.has_global_ipv6 = true;
    b2.remote_env.has_global_ipv6 = true;
    let d2 = diagnose_link(&b2);
    assert_eq!(d2.cause, LinkRootCause::LocalTunHijack);
    assert!(d2.detail.contains("Mihomo-TUN"));

    // (3) Peer TUN virtual adapter hijacking
    let mut b3 = base_relay_report();
    b3.remote_env.tun_interface = Some("utun8".to_owned());
    let d3 = diagnose_link(&b3);
    assert_eq!(d3.cause, LinkRootCause::RemoteTunHijack);
    assert!(d3.detail.contains("utun8"));

    // (4) Both ends already have public IPv6; end-to-end reachability still needs verifying
    let mut b4 = base_relay_report();
    b4.local_env.has_global_ipv6 = true;
    b4.remote_env.has_global_ipv6 = true;
    b4.local_env.nat_kind = NatTopologyKind::Symmetric;
    let d4 = diagnose_link(&b4);
    assert_eq!(d4.cause, LinkRootCause::Ipv6FirewallBlocked);
    assert!(!d4.headline.contains("blocked by the firewall"));
    for role in [AiPromptRole::Chat, AiPromptRole::Agent] {
        let prompt = build_ai_troubleshoot_prompt(role, &b4, &d4, &[], "Windows");
        assert!(!prompt.contains("turn off the IPv6 firewall"));
        assert!(!prompt.contains("IPv6 SPI firewall"));
    }

    // (5) Corporate/campus network blocks UDP
    let mut b5 = base_relay_report();
    b5.remote_env.nat_kind = NatTopologyKind::UdpBlocked;
    let d5 = diagnose_link(&b5);
    assert_eq!(d5.cause, LinkRootCause::UdpBlocked);

    // (6) Both ends symmetric NAT4
    let mut b6 = base_relay_report();
    b6.local_env.nat_kind = NatTopologyKind::Symmetric;
    b6.remote_env.nat_kind = NatTopologyKind::Symmetric;
    let d6 = diagnose_link(&b6);
    assert_eq!(d6.cause, LinkRootCause::BothSymmetricNat);
    assert!(d6.detail.contains("birthday collision"));

    // (7) One end symmetric NAT4 (verified separately for local and peer)
    let mut b7_local = base_relay_report();
    b7_local.local_env.nat_kind = NatTopologyKind::Symmetric;
    let d7_local = diagnose_link(&b7_local);
    assert_eq!(d7_local.cause, LinkRootCause::SingleSymmetricNat);
    assert!(d7_local.headline.contains("This computer"));
    assert!(d7_local.detail.contains("port stepping"));

    let mut b7_remote = base_relay_report();
    b7_remote.remote_env.nat_kind = NatTopologyKind::Symmetric;
    let d7_remote = diagnose_link(&b7_remote);
    assert_eq!(d7_remote.cause, LinkRootCause::SingleSymmetricNat);
    assert!(d7_remote.headline.contains("The host"));

    // (8) No public IPv6 + carrier CGNAT (with a system proxy bypass hint)
    let mut b8 = base_relay_report();
    b8.local_env.proxy_detected = true;
    let d8 = diagnose_link(&b8);
    assert_eq!(d8.cause, LinkRootCause::CgnatWithoutIpv6);
    assert!(d8.detail.contains("system proxy"));
}

#[test]
fn link_quality_verdict_prioritizes_jitter_loss_then_latency_then_bandwidth() {
    let mut good = base_relay_report();
    assert_eq!(evaluate_link_quality(&good), LinkQualityVerdict::Good);

    good.downlink_mbps = 1.8;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::LowBandwidth
    );

    good.rtt_avg_ms = 140;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::HighLatency
    );

    good.jitter_ms = 50;
    assert_eq!(
        evaluate_link_quality(&good),
        LinkQualityVerdict::SevereJitterOrLoss
    );
}

/// Ensures the proxy rules and both troubleshooting entries use the same set of domestic STUN
/// targets.
#[test]
fn proxy_rule_and_ai_prompt_generators_cover_all_flavors_and_sanitize_inputs() {
    let endpoints = vec![
        "https://Relay.NNDesk.Example:8443/relay, 203.0.113.42:7842".to_owned(),
        "https://[2001:db8::88]:443/api; 198.51.100.0/24".to_owned(),
        "bad\"host\ninjection".to_owned(),
    ];
    let targets = collect_direct_targets(&endpoints);
    assert!(targets.domains.contains(&"relay.nndesk.example".to_owned()));
    for stun in DOMESTIC_STUN_HOSTS {
        assert!(targets.domains.contains(&(*stun).to_owned()));
    }
    assert_eq!(
        targets.ipv4_cidrs,
        vec!["203.0.113.42/32".to_owned(), "198.51.100.0/24".to_owned()]
    );
    assert_eq!(targets.ipv6_cidrs, vec!["2001:db8::88/128".to_owned()]);
    assert!(!targets.domains.iter().any(|d| d.contains('"')));

    let clash = build_proxy_direct_rules(ProxyRuleFlavor::ClashMihomo, &endpoints);
    for proc_name in NNDESK_DIRECT_PROCESS_NAMES {
        assert!(clash.contains(&format!("PROCESS-NAME,{proc_name},DIRECT")));
    }
    assert!(clash.contains("DOMAIN,relay.nndesk.example,DIRECT"));
    assert!(clash.contains("IP-CIDR,203.0.113.42/32,DIRECT,no-resolve"));
    assert!(clash.contains("IP-CIDR6,2001:db8::88/128,DIRECT,no-resolve"));
    assert!(clash.contains("fake-ip-filter:"));
    let filter = build_fake_ip_filter(&endpoints);
    for host in ["stun.miwifi.com", "stun.chat.bilibili.com"] {
        assert!(filter.contains(host));
    }
    for removed in ["stun.qq.com", "stun.cloudflare.com"] {
        assert!(!filter.contains(removed));
    }

    let surge = build_proxy_direct_rules(ProxyRuleFlavor::Surge, &endpoints);
    assert!(surge.contains("[Rule]"));
    assert!(surge.contains("always-real-ip = "));

    let sing_box = build_proxy_direct_rules(ProxyRuleFlavor::SingBox, &endpoints);
    assert!(sing_box.contains("\"outbound\": \"direct\""));
    assert!(sing_box.contains("\"ip_cidr\":"));

    let mut report = base_relay_report();
    report.local_env.tun_interface = Some("Clash".to_owned());
    let diag = diagnose_link(&report);
    let agent_prompt = build_ai_troubleshoot_prompt(
        AiPromptRole::Agent,
        &report,
        &diag,
        &endpoints,
        "Windows 11",
    );
    assert!(agent_prompt.contains("nndesk-bak"));
    assert!(agent_prompt.contains("fake-ip-filter"));
    assert!(agent_prompt.contains("roll"));

    let chat_prompt =
        build_ai_troubleshoot_prompt(AiPromptRole::Chat, &report, &diag, &endpoints, "macOS 15");
    assert!(chat_prompt.contains("step by step"));
    assert!(chat_prompt.contains("only one step at a time"));
    for prompt in [agent_prompt, chat_prompt] {
        assert!(prompt.contains("UDP 7842 / 3478 / 3479"));
        assert!(!prompt.contains("stun.qq.com"));
    }
}

/// An empty snapshot has no real observations and must not produce upgrade hints or diagnostic
/// conclusions.
#[test]
fn telemetry_snapshot_new_fields_default_cleanly() {
    let snap = TelemetrySnapshot::default();
    assert!(snap.p2p_diagnostics.is_empty());
    assert_eq!(
        snap.p2p_upgrade_phase,
        nndesk_domain::P2pUpgradePhase::Unavailable
    );
    assert_eq!(snap.tx_bitrate_kbps, 0);
    assert_eq!(snap.jitter_ms, 0);
    assert_eq!(snap.host_hw_encode, None);
    assert_eq!(snap.capture_backend, None);
}

#[test]
fn single_host_local_env_diagnosis_and_ai_prompt_eliminate_fake_remote_alarms() {
    // 1. Cold start before any public STUN probe (probed = false): must be the neutral `Unprobed`
    //    ("not checked"), never a faked green success or red UDP block
    let cold_env = PeerNetEnvSnapshot::default();
    assert_eq!(cold_env.nat_kind.local_label_zh(false), "Not checked");
    assert_eq!(
        cold_env.nat_kind.local_label_zh(true),
        "Not detected (offline or DNS limited)"
    );
    let cold_diag = diagnose_local_env(&cold_env, false);
    assert_eq!(cold_diag.status, LocalEnvStatus::Unprobed);
    assert!(cold_diag.is_unprobed());
    assert_eq!(cold_diag.badge, "Not checked");
    assert!(!cold_diag.headline.contains("environment is good"));
    assert!(!cold_diag.headline.contains("block"));

    // 2. STUN not run yet but the static adapter scan found a local TUN: reliably hint
    //    `LocalTunHijack` + the `Agent` role immediately
    let tun_env = PeerNetEnvSnapshot {
        tun_interface: Some("Mihomo".to_owned()),
        ..PeerNetEnvSnapshot::default()
    };
    let tun_diag = diagnose_local_env(&tun_env, false);
    assert_eq!(tun_diag.status, LocalEnvStatus::Advisory);
    assert_eq!(tun_diag.cause, LinkRootCause::LocalTunHijack);
    assert_eq!(tun_diag.level, DiagHealthLevel::Warning);
    assert_eq!(tun_diag.preferred_ai_role, AiPromptRole::Agent);

    // 3. Probed but offline/DNS timeout/Fake-IP (probed = true, Unknown): returns
    //    `ProbeUnavailable` (Warning), never misreporting a UDP block
    let offline_diag = diagnose_local_env(&cold_env, true);
    assert_eq!(offline_diag.status, LocalEnvStatus::ProbeUnavailable);
    assert_eq!(offline_diag.level, DiagHealthLevel::Warning);
    assert!(!offline_diag.headline.contains("block"));

    // 4. Confirmed `UdpBlocked`: level is `Warning` (the encrypted relay still works), not raised
    //    to a glaring red `Critical`
    let udp_blocked_env = PeerNetEnvSnapshot {
        nat_kind: NatTopologyKind::UdpBlocked,
        ..PeerNetEnvSnapshot::default()
    };
    let udp_diag = diagnose_local_env(&udp_blocked_env, true);
    assert_eq!(udp_diag.status, LocalEnvStatus::Advisory);
    assert_eq!(udp_diag.cause, LinkRootCause::UdpBlocked);
    assert_eq!(udp_diag.level, DiagHealthLevel::Warning);

    // 5. Symmetric NAT4: `Warning` without IPv6, `Ready` (`Good`) with public IPv6
    let sym_v4_only = PeerNetEnvSnapshot {
        nat_kind: NatTopologyKind::Symmetric,
        has_global_ipv6: false,
        ..PeerNetEnvSnapshot::default()
    };
    assert_eq!(
        diagnose_local_env(&sym_v4_only, true).level,
        DiagHealthLevel::Warning
    );
    let sym_with_v6 = PeerNetEnvSnapshot {
        has_global_ipv6: true,
        ..sym_v4_only
    };
    let sym_v6_diag = diagnose_local_env(&sym_with_v6, true);
    assert_eq!(sym_v6_diag.status, LocalEnvStatus::Ready);
    assert_eq!(sym_v6_diag.level, DiagHealthLevel::Good);

    // 6. Healthy cone NAT (with or without IPv6) + single-machine AI prompt: must never show false
    //    conclusions like "carrier NAT / host lacks public IPv6 / firewall blocking"
    for has_v6 in [false, true] {
        let cone_env = PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: has_v6,
            proxy_detected: true,
            ..PeerNetEnvSnapshot::default()
        };
        let cone_diag = diagnose_local_env(&cone_env, true);
        assert_eq!(cone_diag.status, LocalEnvStatus::Ready);
        assert_eq!(cone_diag.level, DiagHealthLevel::Good);
        assert_eq!(cone_diag.preferred_ai_role, AiPromptRole::Agent);

        let endpoints = vec!["https://desk.nndesk.example:8443".to_owned()];
        for role in [AiPromptRole::Agent, AiPromptRole::Chat] {
            let prompt = build_local_ai_troubleshoot_prompt(
                role,
                &cone_env,
                &cone_diag,
                &endpoints,
                "Windows 11",
            );
            assert!(prompt.contains(&cone_diag.headline));
            assert!(prompt.contains("No remote host connected yet"));
            assert!(!prompt.contains("[Peer network]"));
            assert!(!prompt.contains("the host has no public IPv6"));
            assert!(!prompt.contains("Both sides have public IPv6"));
            assert!(!prompt.contains("Carrier-grade NAT"));
        }
    }
}
