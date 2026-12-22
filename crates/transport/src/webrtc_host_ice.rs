//! `webrtc-host` module for pure Rust Sans-IO `str0m` instance configuration, RFC 3758 PR-SCTP
//! channel parameters,
//! physical NIC IPv4 + native public IPv6 candidate binding and fast same-port STUN `srflx`
//! gathering.
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{WEBRTC_DC_BULK, WEBRTC_DC_CTRL, WEBRTC_DC_MEDIA};
use str0m::{
    Candidate, Rtc, RtcConfig,
    channel::{ChannelConfig, ChannelId, Reliability},
    net::Protocol,
};
use tokio::net::{UdpSocket, lookup_host};
use tracing::debug;
use uuid::Uuid;

use crate::{
    net_env::{is_unusable_direct_ip, local_global_ipv6s, local_routable_ipv4s},
    stats::classify_ip_path_kind,
    stun::{
        DEFAULT_DOMESTIC_STUN_SERVERS, build_stun_binding_request, parse_stun_binding_response,
    },
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error},
};

/// Maximum pending bytes a single WebRTC SCTP association may buffer (4 MiB).
pub const WEBRTC_SCTP_MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;
/// Sampling period of `str0m`'s internal ICE/PeerStats statistics events (250ms), driving real ICE
/// STUN RTT and throughput updates.
const WEBRTC_PEER_STATS_INTERVAL: Duration = Duration::from_millis(250);
/// DNS resolution budget of the fast same-port STUN `srflx` (180ms).
const FAST_SRFLX_DNS_BUDGET: Duration = Duration::from_millis(180);
/// First response budget of the fast same-port STUN `srflx` (240ms), so the Answer SDP returns
/// within ~300ms.
const FAST_SRFLX_RECV_BUDGET: Duration = Duration::from_millis(240);

/// Description of a UDP socket bound and registered as a `str0m` local ICE `host` candidate.
pub struct BoundIceSocket {
    pub socket: Arc<UdpSocket>,
    pub local_addr: SocketAddr,
    pub is_primary_v4: bool,
}

/// Builds a `str0m::Rtc` instance with 250ms ICE RTT statistics enabled, using the pure Rust
/// `str0m-rust-crypto` crypto provider.
pub fn new_str0m_rtc(now: Instant) -> Rtc {
    let crypto = Arc::new(str0m::crypto::from_feature_flags());
    RtcConfig::new()
        .set_crypto_provider(crypto)
        .set_sctp_max_buffered_amount(WEBRTC_SCTP_MAX_BUFFERED_BYTES)
        .set_stats_interval(Some(WEBRTC_PEER_STATS_INTERVAL))
        .build(now)
}

/// Builds the ordered reliable DataChannel config (used by `nndesk-ctrl` and `nndesk-bulk`).
pub fn ordered_reliable_channel_config(label: &str) -> ChannelConfig {
    ChannelConfig {
        label: label.to_owned(),
        ordered: true,
        reliability: Reliability::Reliable,
        negotiated: None,
        protocol: String::new(),
    }
}

/// Builds the RFC 3758 PR-SCTP unordered zero-retransmission config dedicated to `nndesk-media`
/// (`ordered = false, maxRetransmits = 0`),
/// fully removing the cross-frame head-of-line blocking caused by SCTP loss retransmission on weak
/// wireless networks.
pub fn media_pr_sctp_channel_config() -> ChannelConfig {
    ChannelConfig {
        label: WEBRTC_DC_MEDIA.to_owned(),
        ordered: false,
        reliability: Reliability::MaxRetransmits { retransmits: 0 },
        negotiated: None,
        protocol: String::new(),
    }
}

/// Attaches the three contract-frozen NNDesk DataChannels in one go on the Offer side (such as the
/// simulated browser `Rtc` in end-to-end tests):
/// returns `(ctrl_id, media_id, bulk_id)`.
pub fn add_standard_offer_channels(
    sdp_api: &mut str0m::change::SdpApi<'_>,
) -> (ChannelId, ChannelId, ChannelId) {
    let ctrl = sdp_api.add_channel_with_config(ordered_reliable_channel_config(WEBRTC_DC_CTRL));
    let media = sdp_api.add_channel_with_config(media_pr_sctp_channel_config());
    let bulk = sdp_api.add_channel_with_config(ordered_reliable_channel_config(WEBRTC_DC_BULK));
    (ctrl, media, bulk)
}

/// Binds the host's ICE UDP candidate sockets and injects them into `str0m::Rtc`:
/// 1. binds local private IPv4 first, physical NICs before virtual ones (same-LAN `<2ms` P2P);
/// 2. binds the physical NIC's native public IPv6 first, keeping host bridge addresses to support
///    bridged environments like Hyper-V.
/// 3. binds a `127.0.0.1:0` loopback socket (same-host browser testing);
/// 4. runs a fast STUN probe **in place with zero rebinding** on the live primary physical IPv4
///    socket and injects the `srflx` candidate.
pub async fn bind_host_ice_sockets(
    rtc: &mut Rtc,
    enable_stun: bool,
) -> Result<(Vec<BoundIceSocket>, Option<SocketAddr>), AppError> {
    let mut bound = Vec::new();
    let mut primary_v4_idx: Option<usize> = None;

    for ip in local_routable_ipv4s() {
        if let Ok(sock) = bind_resilient_udp_socket(SocketAddr::new(IpAddr::V4(ip), 0)).await
            && let Ok(local_addr) = sock.local_addr()
            && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
        {
            rtc.add_local_candidate(cand);
            let is_primary = primary_v4_idx.is_none();
            if is_primary {
                primary_v4_idx = Some(bound.len());
            }
            bound.push(BoundIceSocket {
                socket: Arc::new(sock),
                local_addr,
                is_primary_v4: is_primary,
            });
        }
    }

    for ip6 in local_global_ipv6s() {
        if let Ok(sock) = bind_resilient_udp_socket(SocketAddr::new(IpAddr::V6(ip6), 0)).await
            && let Ok(local_addr) = sock.local_addr()
            && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
        {
            rtc.add_local_candidate(cand);
            bound.push(BoundIceSocket {
                socket: Arc::new(sock),
                local_addr,
                is_primary_v4: false,
            });
        }
    }

    if let Ok(sock) =
        bind_resilient_udp_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await
        && let Ok(local_addr) = sock.local_addr()
        && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
    {
        rtc.add_local_candidate(cand);
        bound.push(BoundIceSocket {
            socket: Arc::new(sock),
            local_addr,
            is_primary_v4: false,
        });
    }

    if bound.is_empty() {
        return Err(AppError::Transport(
            "The WebRTC host cannot bind any local UDP ICE socket".to_owned(),
        ));
    }

    let mut srflx_addr = None;
    if enable_stun && let Some(idx) = primary_v4_idx {
        let base_addr = bound[idx].local_addr;
        if let Some(ext_addr) = probe_fast_srflx_on_socket(&bound[idx].socket).await
            && let Ok(srflx) = Candidate::server_reflexive(ext_addr, base_addr, Protocol::Udp)
        {
            debug!(%ext_addr, %base_addr, "WebRTC 被控端同端口原位收集到 STUN srflx 候选");
            rtc.add_local_candidate(srflx);
            srflx_addr = Some(ext_addr);
        }
    }

    Ok((bound, srflx_addr))
}

/// Probes the first STUN `srflx` public mapping concurrently directly on the bound physical NIC
/// IPv4 `UdpSocket` (no `drop` then `bind` race).
async fn probe_fast_srflx_on_socket(socket: &UdpSocket) -> Option<SocketAddr> {
    let mut dns_set = tokio::task::JoinSet::new();
    for host in DEFAULT_DOMESTIC_STUN_SERVERS {
        dns_set.spawn(async move {
            lookup_host(host).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = tokio::time::Instant::now() + FAST_SRFLX_DNS_BUDGET;
    let mut tx_ids = Vec::with_capacity(DEFAULT_DOMESTIC_STUN_SERVERS.len());
    let mut sent_ips = Vec::with_capacity(DEFAULT_DOMESTIC_STUN_SERVERS.len());
    while !dns_set.is_empty() {
        let rem = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, dns_set.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if sent_ips.contains(&target.ip()) {
                    continue;
                }
                sent_ips.push(target.ip());
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
                let req = build_stun_binding_request(tx_id);
                if socket.send_to(&req, target).await.is_ok() {
                    tx_ids.push(tx_id);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_set.abort_all();
    if tx_ids.is_empty() {
        return None;
    }

    let recv_deadline = tokio::time::Instant::now() + FAST_SRFLX_RECV_BUDGET;
    let mut buf = [0u8; 256];
    while tokio::time::Instant::now() < recv_deadline {
        let rem = recv_deadline.saturating_duration_since(tokio::time::Instant::now());
        let len = match tokio::time::timeout(rem, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _))) => len,
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => break,
        };
        for tx_id in &tx_ids {
            if let Some(mapped) = parse_stun_binding_response(&buf[..len], tx_id)
                && !is_unusable_direct_ip(mapped.ip())
                && classify_ip_path_kind(mapped.ip()) == TransportPathKind::DirectWan
            {
                return Some(mapped);
            }
        }
    }
    None
}
