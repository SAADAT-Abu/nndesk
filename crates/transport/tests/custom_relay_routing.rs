//! Wave 3 regression tests: verifies backfilling the local address/ticket `relay_url` with a plain
//! HTTP self-hosted relay (no UDP 7842 QAD) (Bug 1A),
//! and automatically completing the dial relay route for bare `EndpointId` / relay-less targets
//! under `RelayPolicy::Custom` (Bug 1B).
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::Watcher as _;
use nndesk_application::ports::transport::{PeerAddress, RelayPolicy, TransportEndpoint};
use nndesk_domain::DeviceOs;
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, RelayConnectionSnapshot,
    build_peer_address_from_endpoint, build_share_ticket, diagnose_connect_failure,
    parse_share_ticket, peer_address_to_endpoint_addr, resolve_effective_dial_target,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// Verifies, for a plain HTTP self-hosted relay without UDP 7842 QUIC QAD open:
/// 1) on a cold start with no `home_relay_status` yet, `IrohTransportEndpoint::local_peer_address`
///    and the `nnd1:` share ticket backfill the custom `relay_url` immediately;
/// 2) after plain HTTP probing selects a candidate Home Relay (no UDP QAD),
///    `build_peer_address_from_endpoint` extracts that URL directly from `home_relay_status`;
/// 3) after hot switching and switching back to `RelayPolicy::Disabled` the state stays strictly in
///    sync with no leftover relay address.
#[tokio::test]
async fn local_peer_address_and_share_ticket_populate_custom_http_relay_without_qad()
-> Result<(), Box<dyn std::error::Error>> {
    let custom_policy = RelayPolicy::Custom(vec![
        "http://127.0.0.1:3340".to_owned(),
        "http://127.0.0.1:3341".to_owned(),
    ]);
    let config = EndpointConfig::loopback().with_relay_policy(custom_policy);
    let ep = IrohTransportEndpoint::bind(config).await?;

    // Confirms that with no UDP QAD response on a cold start the underlying
    // `endpoint.addr().relay_urls()` is empty (reproducing the root cause precondition of
    // production Bug 1A).
    let raw_ep = ep.current_endpoint()?;
    assert!(
        raw_ep.addr().relay_urls().next().is_none(),
        "无 UDP QAD 响应时 endpoint.addr().relay_urls() 为空"
    );

    // The local address returned by `IrohTransportEndpoint::local_peer_address` and the exported
    // `nnd1:` ticket both carry the first custom relay URL.
    let local_addr = ep.local_peer_address()?;
    assert_eq!(
        local_addr.relay_url.as_deref(),
        Some("http://127.0.0.1:3340/")
    );
    let ticket = build_share_ticket(
        local_addr,
        Some("Server-Host".to_owned()),
        Some(DeviceOs::Windows),
    )?;
    let decoded = parse_share_ticket(&ticket)?;
    assert_eq!(
        decoded.address.relay_url.as_deref(),
        Some("http://127.0.0.1:3340/")
    );

    // Starts a plain TCP HTTP `/ping` responder (zero UDP QAD), verifying that once
    // `home_relay_status` has an entry,
    // `build_peer_address_from_endpoint` can also extract that HTTP relay URL directly.
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let expected_http_relay = format!("http://{http_addr}/");
    let http_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = http_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                if tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf))
                    .await
                    .is_ok()
                {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            });
        }
    });

    ep.apply_relay_policy(RelayPolicy::Custom(vec![format!("http://{http_addr}")]))
        .await?;
    let swapped_raw = ep.current_endpoint()?;
    let probe_deadline = Instant::now() + Duration::from_millis(800);
    while swapped_raw.home_relay_status().get().is_empty() && Instant::now() < probe_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if !swapped_raw.home_relay_status().get().is_empty() {
        let from_raw = build_peer_address_from_endpoint(&swapped_raw)?;
        assert_eq!(
            from_raw.relay_url.as_deref(),
            Some(expected_http_relay.as_str())
        );
    }
    assert_eq!(
        ep.local_peer_address()?.relay_url.as_deref(),
        Some(expected_http_relay.as_str())
    );

    // After hot switching to another self-hosted HTTP relay, `local_peer_address` syncs to the new
    // relay URL immediately.
    ep.apply_relay_policy(RelayPolicy::Custom(vec![
        "http://10.20.30.40:7788".to_owned(),
    ]))
    .await?;
    assert_eq!(
        ep.local_peer_address()?.relay_url.as_deref(),
        Some("http://10.20.30.40:7788/")
    );

    // After hot switching back to `Disabled`, `local_peer_address` must clear `relay_url`.
    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.local_peer_address()?.relay_url, None);

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    http_task.abort();
    Ok(())
}

/// Verifies the target relay completion and explicit address preservation semantics of
/// `resolve_effective_dial_target` under the three `RelayPolicy` states.
#[tokio::test]
async fn resolve_effective_dial_target_handles_custom_default_and_disabled_policies()
-> Result<(), Box<dyn std::error::Error>> {
    let ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key([11u8; 32])).await?;
    let peer_id = ep.local_endpoint_id();
    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;

    let bare_target = PeerAddress::from_endpoint(peer_id);
    let custom_policy = RelayPolicy::Custom(vec![
        "http://192.168.50.10:3340, http://192.168.50.11:3340".to_owned(),
    ]);

    // 1. Custom + `relay_url: None` -> automatically fills in the first valid custom relay and
    //    injects it into `EndpointAddr`.
    let (eff_none, allow_custom) = resolve_effective_dial_target(&bare_target, &custom_policy)?;
    assert!(allow_custom);
    assert_eq!(
        eff_none.relay_url.as_deref(),
        Some("http://192.168.50.10:3340/")
    );
    let iroh_addr = peer_address_to_endpoint_addr(&eff_none, allow_custom)?;
    assert_eq!(
        iroh_addr
            .relay_urls()
            .next()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://192.168.50.10:3340/")
    );

    // 2. Custom + blank string `relay_url` -> treated as missing and filled in automatically.
    let mut blank_target = bare_target.clone();
    blank_target.relay_url = Some("   ".to_owned());
    let (eff_blank, _) = resolve_effective_dial_target(&blank_target, &custom_policy)?;
    assert_eq!(
        eff_blank.relay_url.as_deref(),
        Some("http://192.168.50.10:3340/")
    );

    // 3. Custom + target already explicitly carrying another relay URL -> the target's explicit
    //    address is strictly kept, not overwritten.
    let mut explicit_target = bare_target.clone();
    explicit_target.relay_url = Some("http://explicit.relay.local:9000/".to_owned());
    let (eff_explicit, _) = resolve_effective_dial_target(&explicit_target, &custom_policy)?;
    assert_eq!(
        eff_explicit.relay_url.as_deref(),
        Some("http://explicit.relay.local:9000/")
    );

    // 4. DefaultN0 + `relay_url: None` -> stays `None` (left to N0 Pkarr DNS resolution), with
    //    relay allowed.
    let (eff_n0, allow_n0) = resolve_effective_dial_target(&bare_target, &RelayPolicy::DefaultN0)?;
    assert!(allow_n0);
    assert_eq!(eff_n0.relay_url, None);

    // 5. Disabled -> `allow_relay == false`, and the converted `EndpointAddr` contains no relay.
    let (eff_disabled, allow_disabled) =
        resolve_effective_dial_target(&explicit_target, &RelayPolicy::Disabled)?;
    assert!(!allow_disabled);
    let disabled_addr = peer_address_to_endpoint_addr(&eff_disabled, allow_disabled)?;
    assert!(disabled_addr.relay_urls().next().is_none());

    // 6. Together with `diagnose_connect_failure`: a completed target no longer falsely reports
    //    "target carries no relay address" when the custom relay is connected.
    let relay_snap = RelayConnectionSnapshot {
        connected: true,
        home_relay_url: Some("http://192.168.50.10:3340/".to_owned()),
        last_error: None,
        observed_public_addrs: 0,
    };
    let diag = diagnose_connect_failure(&custom_policy, &eff_none, &relay_snap, true, None);
    assert!(!diag.contains("目标未附带中继地址"), "实际诊断文本：{diag}");
    assert!(diag.contains("192.168.50.10:3340"), "实际诊断文本：{diag}");

    Ok(())
}

/// Verifies that when `IrohTransportEndpoint::connect_peer` dials a bare `EndpointId` (no direct
/// IP, no `relay_url`) under `RelayPolicy::Custom`,
/// it does not fail instantly with no addressing information because `presets::Minimal` has no
/// Pkarr DNS, but really starts a TCP connection to the local self-hosted HTTP relay port.
#[tokio::test]
async fn connect_peer_routes_bare_endpoint_id_over_custom_http_relay_listener()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let listen_addr = listener.local_addr()?;
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let accepted_clone = Arc::clone(&accepted_connections);

    let accept_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted_clone.fetch_add(1, Ordering::AcqRel);
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                let _ =
                    tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await;
            });
        }
    });

    let remote_stub =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key([22u8; 32])).await?;
    let remote_id = remote_stub.local_endpoint_id();
    remote_stub
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;

    let relay_url = format!("http://{listen_addr}");
    let viewer_ep = IrohTransportEndpoint::bind(
        EndpointConfig::loopback().with_relay_policy(RelayPolicy::Custom(vec![relay_url])),
    )
    .await?;

    // Builds a bare target with no direct address at all and `relay_url: None` (simulating a
    // historical trusted device or old ticket that only saved the EndpointId).
    let bare_target = parse_share_ticket(remote_id.as_str())?.address;
    assert!(bare_target.direct_addrs.is_empty());
    assert!(bare_target.relay_url.is_none());

    let err = match viewer_ep
        .connect_peer(bare_target, Instant::now() + Duration::from_millis(450))
        .await
    {
        Ok(_) => return Err("对端已离线且伪监听器非真实中继，不应建链成功".into()),
        Err(err) => err,
    };
    let err_msg = err.to_string();
    assert!(
        !err_msg.contains("No addressing information"),
        "不应因 EndpointAddr 缺少 relay_url 触发 No addressing information：{err_msg}"
    );
    assert!(
        !err_msg.contains("目标未附带中继地址"),
        "不应误报目标未附带中继地址：{err_msg}"
    );
    assert!(
        accepted_connections.load(Ordering::Acquire) >= 1,
        "应当向自定义 HTTP 中继监听端口发起真实 TCP 连接"
    );

    viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    accept_task.abort();
    Ok(())
}
