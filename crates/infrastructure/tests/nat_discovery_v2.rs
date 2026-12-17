//! `GET /api/v1/health` 的 nat_discovery v2 解析、逐中继 QAD 与 legacy 回退回归。
//!
//! @author kongweiguang

use nndesk_infrastructure::cloud::server_client::{
    ServerHealthResponse, collect_stun_sites_for_hint,
};

/// v2 优先读取 stun_sites 与逐 URL 匹配的 QAD，并保持未知版本/旧响应向 legacy 字段回退。
#[test]
fn parses_nat_discovery_v2_and_falls_back_to_legacy_fields() {
    let v2: ServerHealthResponse = serde_json::from_str(
        r#"{
            "status": "ok",
            "version": "0.1.27",
            "relay_url": "https://relay.example/relay",
            "embedded_relay_enabled": true,
            "relay_quic_port": 7842,
            "relay_stun_ports": [3478, 3479],
            "relay_quic_cert_pem": null,
            "registration_mode": "open",
            "nat_discovery": {
                "version": 2,
                "stun_sites": [
                    {"id": "edge", "host": "stun.example", "ports": [3478, 3479], "supports_rfc5780": true},
                    {"id": "backup", "host": "203.0.113.9", "ports": [3480, 3481], "supports_rfc5780": false}
                ],
                "qad": [
                    {"relay_url": "https://relay.example/relay", "host": "relay.example", "port": 7843},
                    {"relay_url": "https://other.example/relay", "host": "other.example", "port": 7844}
                ]
            }
        }"#,
    )
    .unwrap();
    let discovery = v2.nat_discovery.as_ref().expect("应保留 v2 扩展");
    assert!(discovery.is_v2());
    assert_eq!(
        v2.effective_qad_port_for("https://relay.example/relay/"),
        Some(7843),
        "逐中继 URL 匹配应忽略尾部斜杠"
    );
    assert_eq!(
        v2.effective_qad_port_for("https://missing.example/relay"),
        Some(7842),
        "未匹配 URL 应回退 legacy relay_quic_port"
    );
    let sites = collect_stun_sites_for_hint(&v2, v2.relay_url.as_deref());
    assert_eq!(
        sites,
        vec![
            ("stun.example".to_owned(), [3478, 3479]),
            ("203.0.113.9".to_owned(), [3480, 3481]),
        ]
    );

    let legacy: ServerHealthResponse = serde_json::from_str(
        r#"{
            "status": "ok",
            "version": "0.1.26",
            "relay_url": "https://relay.example/relay",
            "embedded_relay_enabled": true,
            "relay_quic_port": 7850,
            "relay_stun_ports": [3478, 3479],
            "relay_quic_cert_pem": null,
            "registration_mode": "open"
        }"#,
    )
    .unwrap();
    assert!(legacy.nat_discovery.is_none());
    assert_eq!(
        legacy.effective_qad_port_for("https://relay.example/relay"),
        Some(7850)
    );
    assert_eq!(
        collect_stun_sites_for_hint(&legacy, legacy.relay_url.as_deref()),
        vec![("relay.example".to_owned(), [3478, 3479])]
    );

    let unsupported: ServerHealthResponse = serde_json::from_str(
        r#"{
            "status": "ok",
            "version": "0.1.28",
            "relay_url": "https://relay.example/relay",
            "embedded_relay_enabled": true,
            "relay_quic_port": 7860,
            "relay_stun_ports": [3478, 3479],
            "relay_quic_cert_pem": null,
            "registration_mode": "open",
            "nat_discovery": {
                "version": 3,
                "stun_sites": [{"id": "x", "host": "203.0.113.10", "ports": [3478, 3479], "supports_rfc5780": false}],
                "qad": [{"relay_url": "https://relay.example/relay", "host": "relay.example", "port": 7999}]
            }
        }"#,
    )
    .unwrap();
    assert_eq!(
        unsupported.effective_qad_port_for("https://relay.example/relay"),
        Some(7860),
        "未知版本必须整体回退 legacy 字段"
    );
    assert_eq!(
        collect_stun_sites_for_hint(&unsupported, unsupported.relay_url.as_deref()),
        vec![("relay.example".to_owned(), [3478, 3479])]
    );
}
