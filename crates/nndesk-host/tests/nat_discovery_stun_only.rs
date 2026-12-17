//! 服务端纯 STUN 部署与逐中继 QAD 的发现提示回归。
//!
//! 覆盖 pre-release 审计 P0-02 / P0-03 / P1-10：自建 STUN 站点与中继 URL 解耦，
//! 逐中继 QAD 只作用于自己的中继，服务器显式关闭 QAD 时保持关闭。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::RelayPolicy;
use nndesk_host::cloud_sync::extract_startup_custom_relay_hint;
use nndesk_transport::QadState;
use serde_json::json;

/// 纯 STUN 服务器（无 `relay_url`）在 `DefaultN0` 下也必须把站点交付端点。
#[test]
fn stun_only_session_survives_without_relay_url() {
    let stored = json!({
        "server_url": "https://dir.example",
        "username": "host",
        "token": "fixture",
        "relay_url": null,
        "nat_discovery": {
            "version": 2,
            "stun_sites": [
                {"id": "edge", "host": "203.0.113.9", "ports": [3478, 3479], "supports_rfc5780": false}
            ],
            "qad": []
        }
    })
    .to_string();
    let hint = extract_startup_custom_relay_hint(Some(stored.as_bytes()), &RelayPolicy::DefaultN0);
    assert_eq!(
        hint.stun_addrs,
        [
            "203.0.113.9:3478".parse().unwrap(),
            "203.0.113.9:3479".parse().unwrap()
        ]
    );
    assert!(hint.extra_root_certs_der.is_empty());
}

/// 逐中继 QAD 只作用于匹配中继，显式关闭保持关闭。
#[test]
fn qad_hint_is_scoped_per_relay_and_keeps_explicit_disable() {
    let policy = RelayPolicy::Custom(vec![
        "https://relay-a.example/relay".to_owned(),
        "https://relay-b.example/relay".to_owned(),
    ]);
    let scoped = json!({
        "server_url": "https://dir.example",
        "username": "host",
        "token": "fixture",
        "relay_url": "https://relay-a.example/relay",
        "nat_discovery": {
            "version": 2,
            "stun_sites": [],
            "qad": [
                {"relay_url": "https://relay-a.example/relay", "host": "relay-a.example", "port": 17842}
            ]
        }
    })
    .to_string();
    let hint = extract_startup_custom_relay_hint(Some(scoped.as_bytes()), &policy);
    assert_eq!(
        hint.qad_state("https://relay-a.example/relay"),
        QadState::Configured {
            host: "relay-a.example".to_owned(),
            port: 17_842,
        }
    );
    assert_eq!(
        hint.qad_state("https://relay-b.example/relay"),
        QadState::Unknown
    );

    let disabled = json!({
        "server_url": "https://dir.example",
        "username": "host",
        "token": "fixture",
        "relay_url": "https://relay-a.example/relay",
        "nat_discovery": {"version": 2, "stun_sites": [], "qad": []}
    })
    .to_string();
    let hint = extract_startup_custom_relay_hint(Some(disabled.as_bytes()), &policy);
    assert_eq!(
        hint.qad_state("https://relay-a.example/relay"),
        QadState::Disabled
    );
}
