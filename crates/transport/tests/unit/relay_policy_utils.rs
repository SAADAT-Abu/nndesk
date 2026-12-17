//! 逐中继 QAD 状态、DNS 预算保留与站点归并顺序稳定性的确定性单元回归。
//!
//! 覆盖 pre-release 审计 P0-03 / P1-03 / P1-04 / P1-10。
//!
//! @author kongweiguang

use std::{net::IpAddr, str::FromStr, time::Duration};

use iroh::RelayUrl;

use crate::relay_policy_utils::{
    CustomRelayHint, QadState, build_custom_relay_config, resolve_hosts_with_budget,
};

fn ip(raw: &str) -> IpAddr {
    raw.parse().expect("合法 IP")
}

fn relay(raw: &str) -> RelayUrl {
    RelayUrl::from_str(raw).expect("合法 RelayUrl")
}

/// 一个挂起的解析器不得丢弃其余已完成结果，且总预算仍然生效。
#[tokio::test]
async fn dns_budget_keeps_completed_sites_when_one_resolver_hangs() {
    let entries = vec![
        ("fast-a.example".to_owned(), [3478_u16, 3479]),
        ("slow.example".to_owned(), [3490, 3491]),
        ("fast-b.example".to_owned(), [3480, 3481]),
    ];
    let started = std::time::Instant::now();
    let resolved =
        resolve_hosts_with_budget(entries, Duration::from_millis(150), |host| async move {
            if host.starts_with("slow") {
                tokio::time::sleep(Duration::from_millis(2_000)).await;
                return None;
            }
            Some(vec![ip("203.0.113.7")])
        })
        .await;
    let elapsed = started.elapsed();
    assert_eq!(
        resolved.len(),
        2,
        "已完成的两个站点必须保留，不能被超时的解析器一起丢弃"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "总预算必须约束整体等待，实际 {elapsed:?}"
    );
}

/// 站点归并必须与 DNS 完成顺序无关：排序 + 去重保证端点复用比较稳定。
#[test]
fn stun_site_merge_is_order_independent_and_deduplicated() {
    let site_a = (vec![ip("203.0.113.9")], [3478_u16, 3479]);
    let site_b = (vec![ip("203.0.113.5")], [3480, 3481]);

    let mut forward = CustomRelayHint::default();
    forward.merge_resolved_stun_sites(vec![site_a.clone(), site_b.clone()]);
    let mut reversed = CustomRelayHint::default();
    reversed.merge_resolved_stun_sites(vec![site_b, site_a]);
    let mut duplicated = CustomRelayHint::default();
    duplicated.merge_resolved_stun_sites(vec![
        (vec![ip("203.0.113.9")], [3478_u16, 3479]),
        (vec![ip("203.0.113.9")], [3478_u16, 3479]),
        (vec![ip("203.0.113.5")], [3480, 3481]),
    ]);

    assert_eq!(forward.stun_addrs, reversed.stun_addrs);
    assert_eq!(forward.stun_addrs, duplicated.stun_addrs);
    assert!(
        forward.stun_addrs.windows(2).all(|pair| pair[0] < pair[1]),
        "站点地址必须严格升序且无重复：{:?}",
        forward.stun_addrs
    );
}

/// 逐中继 QAD：端口只作用于匹配的中继，其它中继继续沿用 Iroh 默认端口。
#[test]
fn qad_override_applies_only_to_its_own_relay() {
    let mut hint = CustomRelayHint::default();
    hint.set_qad_configured("https://RELAY-A.example/relay/", "relay-a.example", 17_842);

    let relay_a = relay("https://relay-a.example/relay");
    let relay_b = relay("https://relay-b.example/relay");
    assert_eq!(
        hint.qad_state(relay_a.as_str()),
        QadState::Configured {
            host: "relay-a.example".to_owned(),
            port: 17_842,
        },
        "规范化键必须忽略大小写与尾部斜杠"
    );

    let cfg_a = build_custom_relay_config(relay_a, &hint, false);
    assert_eq!(cfg_a.quic.map(|quic| quic.port), Some(17_842));

    let cfg_b = build_custom_relay_config(relay_b, &hint, false);
    assert_eq!(
        cfg_b.quic.map(|quic| quic.port),
        Some(7842),
        "未通告 QAD 的中继必须继续沿用默认端口，绝不能吃到邻居的覆盖值"
    );
}

/// 服务器显式关闭 QAD 时，Iroh 默认端口绝不能把它重新打开（审计 P1-10）。
#[test]
fn explicitly_disabled_qad_is_never_reenabled_by_iroh_defaults() {
    let relay_a = relay("https://relay.example/relay");
    let mut hint = CustomRelayHint::default();
    hint.set_qad_disabled("https://relay.example/relay");
    let cfg = build_custom_relay_config(relay_a.clone(), &hint, false);
    assert!(
        cfg.quic.is_none(),
        "显式 Disabled 必须映射为 RelayConfig::new(url, None)"
    );

    // 端口 0 是服务器「不使用 QAD」的另一种表达，同样归一到显式关闭。
    let mut zero_port = CustomRelayHint::default();
    zero_port.set_qad_configured("https://relay.example/relay", "relay.example", 0);
    assert_eq!(
        zero_port.qad_state("https://relay.example/relay"),
        QadState::Disabled
    );
    assert!(
        build_custom_relay_config(relay_a, &zero_port, false)
            .quic
            .is_none()
    );
}

/// 拆分子域 QAD（HTTP 中继主机与 UDP 发现主机不同）不得把探针打到错误主机。
#[test]
fn split_host_qad_is_disabled_instead_of_misrouted() {
    let relay_a = relay("https://relay.example/relay");
    let mut hint = CustomRelayHint::default();
    hint.set_qad_configured("https://relay.example/relay", "udp.example", 17_842);
    let cfg = build_custom_relay_config(relay_a, &hint, false);
    assert!(
        cfg.quic.is_none(),
        "Iroh RelayQuicConfig 只有端口字段，拆分子域时必须关闭而不是打到中继主机"
    );
}

/// 只有 `Unknown` 的中继需要 Cloudflare 无 QAD 嗅探，显式状态不再被探测结果覆盖。
#[test]
fn only_unknown_qad_relays_are_probed() {
    let relay_a = relay("https://relay-a.example/relay");
    let relay_b = relay("https://relay-b.example/relay");
    let relay_c = relay("https://relay-c.example/relay");
    let mut hint = CustomRelayHint::default();
    hint.set_qad_disabled("https://relay-a.example/relay");
    hint.set_qad_configured("https://relay-b.example/relay", "relay-b.example", 7843);

    let probing = hint.qad_urls_needing_probe(&[relay_a, relay_b, relay_c.clone()]);
    assert_eq!(probing, vec![relay_c]);
}
