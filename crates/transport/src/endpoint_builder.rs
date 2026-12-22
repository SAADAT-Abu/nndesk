//! Module for underlying Iroh endpoint construction, `RelayPolicy` protocol validation, Home Relay
//! connection diagnostics and low-latency CUBIC QUIC transport parameters.
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    endpoint::{
        AckFrequencyConfig, BindOpts, QuicTransportConfig, QuicTransportConfigBuilder, VarInt,
        presets,
    },
    tls::CaTlsConfig,
};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use nndesk_application::AppError;
use nndesk_protocol::{APP_PROTOCOL_ALPN, PROTOCOL_ALPN};
use tracing::{info, warn};

pub use crate::relay_policy_utils::{
    CustomRelayHint, QadState, RelayConnectionSnapshot, ValidatedRelayMode,
    build_custom_relay_config, diagnose_connect_failure, inspect_relay_connection,
    normalize_relay_key, parse_relay_policy_urls, validate_relay_policy,
};
use crate::{
    discovery::NNDESK_MDNS_SERVICE_NAME,
    endpoint::EndpointConfig,
    net_env::probe_relay_disables_qad,
    proxy::{normalize_http_proxy_url, resolve_system_http_proxy},
    stun::{StunTopologyProbe, probe_stun_holding_socket_with_custom},
};

const RELAY_QAD_PROBE_TIMEOUT: Duration = Duration::from_millis(600);

pub(crate) const POLICY_SWAP_CLOSE_BUDGET: Duration = Duration::from_secs(3);
const DATAGRAM_BUFFER_BYTES: usize = 256 * 1024;
const CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const CONNECTION_SEND_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const STREAM_RECEIVE_WINDOW_BYTES: u32 = 2 * 1024 * 1024;
const MAX_CONCURRENT_UNI_STREAMS: u32 = 256;
const MAX_CONCURRENT_BIDI_STREAMS: u32 = 64;

/// RFC 9002 default QUIC initial RTT (333ms):
/// `noq-proto` computes all 9 rounds of QNT UDP hole punching probe windows from `initial_rtt / 10`
/// (about 4.13s);
/// it must never be lowered for LAN tuning (e.g. 30ms would collapse the whole cross-network hole
/// punching window to 384ms, killing WAN UDP P2P outright).
pub const DEFAULT_QUIC_INITIAL_RTT: Duration = Duration::from_millis(333);

/// Decides whether the validated relay mode and endpoint config should run the multi-node domestic
/// STUN NAT mapping pre-probe:
/// - enabled for both `DefaultN0` and self-hosted `Custom` single relay modes (single relay
///   deployments also rely on multiple STUN nodes to detect Cone NAT, warm up the public
///   `external_addr` and reuse the local UDP port);
/// - skipped only in loopback isolation mode, when STUN probing is explicitly off, or in `Disabled`
///   LAN-only mode.
pub fn should_probe_domestic_stun(mode: &ValidatedRelayMode, config: &EndpointConfig) -> bool {
    matches!(
        mode,
        ValidatedRelayMode::DefaultN0 | ValidatedRelayMode::Custom(_)
    ) && !config.bind_loopback_only
        && config.enable_domestic_stun_probe
}

/// Pins the process MTA before binding; only a successful result is kept, so a transiently failed
/// initialization can retry on the next bind.
#[cfg(windows)]
fn ensure_process_mta() -> Result<(), AppError> {
    static MTA: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);
    let mut initialized = MTA.lock().unwrap_or_else(|poison| poison.into_inner());
    if initialized.is_some() {
        return Ok(());
    }
    let mut cookie = std::ptr::null_mut();
    // SAFETY: COM receives a valid cookie output pointer; on success the single reference is kept
    // until process exit.
    let result = unsafe { windows_sys::Win32::System::Com::CoIncrementMTAUsage(&mut cookie) };
    if result < 0 {
        return Err(AppError::Transport(format!(
            "Failed to initialize the network monitor COM MTA: HRESULT 0x{:08X}",
            result as u32
        )));
    }
    *initialized = Some(cookie as usize);
    Ok(())
}

/// Builds the underlying endpoint from the validated relay policy; the first bind and hot switches
/// share the same process MTA reference.
pub(crate) async fn bind_raw_endpoint(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
) -> Result<(Endpoint, StunTopologyProbe), AppError> {
    #[cfg(windows)]
    ensure_process_mta()?;
    let probe_stun = should_probe_domestic_stun(mode, config);
    let qad_probe_urls: Vec<RelayUrl> = match mode {
        ValidatedRelayMode::Custom(urls) if !config.bind_loopback_only => {
            hint.qad_urls_needing_probe(urls)
        }
        _ => Vec::new(),
    };

    let (held_stun, qad_probes) = tokio::join!(
        async {
            if probe_stun {
                probe_stun_holding_socket_with_custom(&hint.stun_addrs).await
            } else {
                None
            }
        },
        probe_custom_relay_no_qad_flags(&qad_probe_urls, &hint.extra_root_certs_der),
    );

    let (stun_socket, stun_report) = match held_stun {
        Some((sock, report)) => (Some(sock), report),
        None => (None, StunTopologyProbe::default()),
    };
    let candidates = stun_report.initial_candidate_addrs();
    let endpoint = if !candidates.is_empty() {
        // All Builder construction (including proxy and certificate loading) is completed while
        // holding `stun_socket` first,
        // and the socket is released only right before `builder.bind()`, minimizing the port
        // takeover window.
        let builder = build_endpoint_builder(
            secret_key,
            config,
            mode,
            hint,
            &qad_probes,
            Some((stun_report.local_port, &candidates)),
        )?;
        drop(stun_socket);
        match builder.bind().await {
            Ok(ep) => ep,
            Err(err) => {
                warn!(
                    local_port = stun_report.local_port,
                    error = %err,
                    "复用 STUN 探测 UDP 端口绑定失败，已自动回退随机端口继续启动"
                );
                let ep = build_endpoint_builder(secret_key, config, mode, hint, &qad_probes, None)?
                    .bind()
                    .await
                    .map_err(|bind_err| {
                        AppError::Transport(format!(
                            "Failed to bind the local Iroh endpoint: {bind_err}"
                        ))
                    })?;
                if stun_report.port_preserved
                    && let Some(mapped) = stun_report.external_addr
                    && let Some(bound_v4) = ep.bound_sockets().into_iter().find(|s| s.is_ipv4())
                {
                    ep.add_external_addr(SocketAddr::new(mapped.ip(), bound_v4.port()))
                        .await;
                }
                ep
            }
        }
    } else {
        drop(stun_socket);
        build_endpoint_builder(secret_key, config, mode, hint, &qad_probes, None)?
            .bind()
            .await
            .map_err(|err| {
                AppError::Transport(format!("Failed to bind the local Iroh endpoint: {err}"))
            })?
    };

    if mode.allows_relay()
        && !config.online_timeout.is_zero()
        && tokio::time::timeout(config.online_timeout, endpoint.online())
            .await
            .is_err()
    {
        if config.strict_online_check {
            if tokio::time::timeout(Duration::from_secs(1), endpoint.close())
                .await
                .is_err()
            {
                spawn_bounded_endpoint_close(endpoint);
            }
            return Err(AppError::Timeout(
                "Timed out waiting for the Home Relay to come online".to_owned(),
            ));
        }
        let snap = inspect_relay_connection(&endpoint);
        warn!(
            wait_ms = config.online_timeout.as_millis() as u64,
            last_error = ?snap.last_error,
            "Home Relay 在预热窗口内尚未完成握手，端点已降级就绪并将由 Iroh 在后台自动重连"
        );
    }

    Ok((endpoint, stun_report))
}

/// Per-URL Cloudflare no-QAD sniffing result: only relays in the `Unknown` state are probed.
struct QadProbeResults {
    urls: Vec<RelayUrl>,
    no_qad: Vec<bool>,
}

impl QadProbeResults {
    /// Returns this relay's probe result; strictly `false` when not probed (explicitly
    /// off/explicitly configured/loopback).
    fn for_url(&self, url: &RelayUrl) -> bool {
        self.urls
            .iter()
            .position(|probed| probed == url)
            .and_then(|index| self.no_qad.get(index).copied())
            .unwrap_or(false)
    }
}

/// Concurrently sniffs whether custom relays sit behind a Cloudflare reverse proxy without UDP 7842
/// QAD.
async fn probe_custom_relay_no_qad_flags(
    urls: &[RelayUrl],
    extra_root_certs_der: &[Vec<u8>],
) -> QadProbeResults {
    if urls.is_empty() {
        return QadProbeResults {
            urls: Vec::new(),
            no_qad: Vec::new(),
        };
    }
    let mut handles = Vec::with_capacity(urls.len());
    for url in urls {
        let cloned_url = url.clone();
        let certs = extra_root_certs_der.to_vec();
        handles.push(tokio::spawn(async move {
            probe_relay_disables_qad(&cloned_url, &certs, RELAY_QAD_PROBE_TIMEOUT).await
        }));
    }
    let mut no_qad = Vec::with_capacity(handles.len());
    for handle in handles {
        no_qad.push(handle.await.unwrap_or(false));
    }
    QadProbeResults {
        urls: urls.to_vec(),
        no_qad,
    }
}

/// Assembles the `iroh::endpoint::Builder`, centralizing proxy, custom relay certificate pinning,
/// loopback and STUN port reuse binding.
/// Restricts the purpose before the TLS handshake, so unauthorized app requests cannot enter the
/// four-plane dispatch.
fn build_endpoint_builder(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
    qad_probes: &QadProbeResults,
    stun_probe: Option<(u16, &[SocketAddr])>,
) -> Result<iroh::endpoint::Builder, AppError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = match mode {
        ValidatedRelayMode::DefaultN0 => {
            let mut b = Endpoint::builder(presets::N0);
            let proxy = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
                .or_else(resolve_system_http_proxy);
            if let Some(proxy_url) = proxy {
                info!(
                    proxy = %proxy_url,
                    "DefaultN0 端点已自动应用 HTTP/HTTPS 代理，用于加速或连通海外 N0 中继与 Pkarr 发现"
                );
                b = b.proxy_url(proxy_url.into());
            }
            b
        }
        ValidatedRelayMode::Custom(urls) => {
            let relay_configs: Vec<RelayConfig> = urls
                .iter()
                .cloned()
                .map(|url| {
                    let probed_no_qad = qad_probes.for_url(&url);
                    build_custom_relay_config(url, hint, probed_no_qad)
                })
                .collect();
            let relay_map = RelayMap::from_iter(relay_configs);
            let mut b =
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(relay_map));
            if let Some(proxy_url) = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
            {
                b = b.proxy_url(proxy_url.into());
            }
            if !hint.extra_root_certs_der.is_empty() {
                let ca_tls = CaTlsConfig::embedded()
                    .with_extra_roots(hint.extra_root_certs_der.iter().cloned().map(Into::into));
                b = b.ca_tls_config(ca_tls);
            }
            b
        }
        ValidatedRelayMode::Disabled => {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        }
    };

    builder = builder
        .secret_key(secret_key.clone())
        .transport_config(build_quic_transport_config());

    if config.accept_incoming {
        let mut alpns = vec![PROTOCOL_ALPN.to_vec()];
        if config.accept_standalone_app {
            alpns.push(APP_PROTOCOL_ALPN.to_vec());
        }
        builder = builder.alpns(alpns);
    }

    if config.bind_loopback_only
        && config.oob_timing.exercise_loopback_relay
        && matches!(mode, ValidatedRelayMode::Custom(_))
    {
        builder = builder.clear_ip_transports();
    } else if config.bind_loopback_only {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .map_err(|err| {
                AppError::Transport(format!(
                    "Failed to configure the loopback listen address: {err}"
                ))
            })?;
    } else if let Some((local_port, candidates)) = stun_probe {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, local_port))
            .map_err(|err| {
                AppError::Transport(format!("Failed to bind the STUN-shared IPv4 port: {err}"))
            })?
            .bind_addr_with_opts(
                (Ipv6Addr::UNSPECIFIED, 0),
                BindOpts::default().set_is_required(false),
            )
            .map_err(|err| {
                AppError::Transport(format!(
                    "Failed to configure the optional IPv6 listen address: {err}"
                ))
            })?;
        for &addr in candidates {
            builder = builder.external_addr(addr);
        }
    }

    if config.enable_mdns {
        builder = builder
            .address_lookup(MdnsAddressLookup::builder().service_name(NNDESK_MDNS_SERVICE_NAME));
    }

    Ok(builder)
}

/// After the caller's budget runs out or times out, a separate bounded task keeps finishing the
/// underlying `Endpoint::close()` to reclaim port resources.
pub(crate) fn spawn_bounded_endpoint_close(endpoint: Endpoint) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, endpoint.close()).await;
    });
}

/// Returns the production default QUIC congestion control factory (RFC 8312/9438 `CubicConfig`),
/// shared by `build_quic_transport_config` and regression tests as the single source of truth,
/// preventing a fallback to the experimental `Bbr3Config` with its idle collapse defect.
pub fn default_congestion_controller_factory()
-> std::sync::Arc<dyn noq_proto::congestion::ControllerFactory + Send + Sync> {
    std::sync::Arc::new(noq_proto::congestion::CubicConfig::default())
}

/// Builds low-latency QUIC transport parameters suited to four-plane remote desktop concurrency and
/// high-frequency datagrams:
/// - uses the production-stable RFC 8312/9438 `CubicConfig` instead of the experimental `noq-proto
///   1.5` `Bbr3Config`:
///   the `else if app_limited` defect in `Bbr3::on_end_acks`, during low-rate background keepalive
///   (500ms Ping / 750ms static frames),
///   wrongly clears `is_app_limited` and overwrites `max_bw_filter`, collapsing `pacing_rate`
///   thousands of times within 12 seconds and freezing picture and clicks on return to the
///   foreground;
///   CUBIC strictly keeps the window from decaying while `app_limited` and drives smooth pacing
///   steadily from `cwnd / srtt`;
/// - keeps the RFC 9002 default `initial_rtt(333ms)` (`DEFAULT_QUIC_INITIAL_RTT`):
///   `noq-proto` derives the whole 9-round QNT hole punching window from `initial_rtt / 10`, so
///   333ms must be kept to give cross-network WAN UDP P2P a full ~4.13s window;
///   the real LAN RTT converges as soon as the first handshake RTT sample arrives, without
///   sacrificing LAN first frame latency;
/// - `AckFrequencyConfig(max_ack_delay = 2ms)` tightens the peer's delayed ACK cap from the default
///   `25ms` to `2ms`,
///   removing the extra 25ms QUIC delayed ACK penalty on LAN low packet rate and control
///   interaction paths.
pub(crate) fn base_quic_transport_config_builder() -> QuicTransportConfigBuilder {
    let mut ack_freq = AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(VarInt::from_u32(1))
        .max_ack_delay(Some(Duration::from_millis(2)));

    let mut builder = QuicTransportConfig::builder()
        .congestion_controller_factory(default_congestion_controller_factory())
        .initial_rtt(DEFAULT_QUIC_INITIAL_RTT)
        .ack_frequency_config(Some(ack_freq))
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW_BYTES))
        .send_window(CONNECTION_SEND_WINDOW_BYTES)
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES)
        .max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS))
        .keep_alive_interval(Duration::from_secs(5));
    if let Ok(idle_timeout) = Duration::from_secs(20).try_into() {
        builder = builder.max_idle_timeout(Some(idle_timeout));
    }
    builder
}

fn build_quic_transport_config() -> QuicTransportConfig {
    base_quic_transport_config_builder().build()
}
