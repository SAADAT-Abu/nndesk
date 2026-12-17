//! Iroh 底层端点构造、`RelayPolicy` 协议校验、Home Relay 连接诊断与低延迟 CUBIC QUIC 传输参数模块。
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

/// RFC 9002 默认 QUIC 初始 RTT（333ms）：
/// `noq-proto` 基于 `initial_rtt / 10` 计算全部 9 轮 QNT UDP 打洞探测窗口（约 4.13s）；
/// 严禁为局域网微调而将其压低（例如 30ms 会将整个跨网打洞窗口坍缩至 384ms，直接扼杀 WAN UDP P2P）。
pub const DEFAULT_QUIC_INITIAL_RTT: Duration = Duration::from_millis(333);

/// 判断给定校验后中继模式与端点配置是否应执行国内多节点 STUN NAT 映射预探测：
/// - `DefaultN0` 与自建 `Custom` 单中继模式均开启（单中继部署同样依赖多 STUN 节点判定 Cone NAT、预热公网 `external_addr` 与复用本地 UDP 端口）；
/// - 仅在环回隔离模式、显式关闭 STUN 探测或 `Disabled` 纯局域网模式下跳过。
pub fn should_probe_domestic_stun(mode: &ValidatedRelayMode, config: &EndpointConfig) -> bool {
    matches!(
        mode,
        ValidatedRelayMode::DefaultN0 | ValidatedRelayMode::Custom(_)
    ) && !config.bind_loopback_only
        && config.enable_domestic_stun_probe
}

/// 绑定前固定进程 MTA；只保留成功结果，让暂时失败的初始化可以在下次绑定时重试。
#[cfg(windows)]
fn ensure_process_mta() -> Result<(), AppError> {
    static MTA: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);
    let mut initialized = MTA.lock().unwrap_or_else(|poison| poison.into_inner());
    if initialized.is_some() {
        return Ok(());
    }
    let mut cookie = std::ptr::null_mut();
    // SAFETY: COM 接收有效的 cookie 输出指针；成功后的单个引用保留至进程退出。
    let result = unsafe { windows_sys::Win32::System::Com::CoIncrementMTAUsage(&mut cookie) };
    if result < 0 {
        return Err(AppError::Transport(format!(
            "初始化网络监测 COM MTA 失败：HRESULT 0x{:08X}",
            result as u32
        )));
    }
    *initialized = Some(cookie as usize);
    Ok(())
}

/// 按校验后的中继策略构造底层端点；首次绑定和热切换共享同一进程 MTA 引用。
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
        // 先在持有 `stun_socket` 期间完成全部 Builder 构造（含代理与证书加载），
        // 仅在 `builder.bind()` 前一瞬释放套接字，最大化消灭端口抢占窗口。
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
                        AppError::Transport(format!("绑定本地 Iroh 端点失败：{bind_err}"))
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
            .map_err(|err| AppError::Transport(format!("绑定本地 Iroh 端点失败：{err}")))?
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
            return Err(AppError::Timeout("等待 Home Relay 上线超时".to_owned()));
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

/// 逐 URL 对齐的 Cloudflare 无 QAD 嗅探结果：只对 `Unknown` 状态的中继发起探测。
struct QadProbeResults {
    urls: Vec<RelayUrl>,
    no_qad: Vec<bool>,
}

impl QadProbeResults {
    /// 返回该中继的探测结果；未探测（显式关闭/显式配置/环回）严格为 `false`。
    fn for_url(&self, url: &RelayUrl) -> bool {
        self.urls
            .iter()
            .position(|probed| probed == url)
            .and_then(|index| self.no_qad.get(index).copied())
            .unwrap_or(false)
    }
}

/// 并发嗅探自定义中继列表是否位于无 UDP 7842 QAD 的 Cloudflare 反代之后。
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

/// 组装 `iroh::endpoint::Builder`，集中处理代理、自定义中继证书固定、环回与 STUN 端口复用绑定。
/// 在 TLS 握手前限定用途，未授权的应用请求不能进入四平面分派。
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
            .map_err(|err| AppError::Transport(format!("配置环回监听地址失败：{err}")))?;
    } else if let Some((local_port, candidates)) = stun_probe {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, local_port))
            .map_err(|err| AppError::Transport(format!("绑定 STUN 复用 IPv4 端口失败：{err}")))?
            .bind_addr_with_opts(
                (Ipv6Addr::UNSPECIFIED, 0),
                BindOpts::default().set_is_required(false),
            )
            .map_err(|err| AppError::Transport(format!("配置可选 IPv6 监听地址失败：{err}")))?;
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

/// 在调用方预算耗尽或超时后，以独立有界任务继续完成底层 `Endpoint::close()` 回收端口资源。
pub(crate) fn spawn_bounded_endpoint_close(endpoint: Endpoint) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, endpoint.close()).await;
    });
}

/// 返回生产环境默认 QUIC 拥塞控制工厂（RFC 8312/9438 `CubicConfig`），
/// 供 `build_quic_transport_config` 与回归测试共享单一真值，防止回退至存在静置塌缩缺陷的实验性 `Bbr3Config`。
pub fn default_congestion_controller_factory()
-> std::sync::Arc<dyn noq_proto::congestion::ControllerFactory + Send + Sync> {
    std::sync::Arc::new(noq_proto::congestion::CubicConfig::default())
}

/// 构造适配远程桌面四平面并发与高频 Datagram 的低延迟 QUIC 传输参数：
/// - 选用生产稳定的 RFC 8312/9438 `CubicConfig` 替代 `noq-proto 1.5` 实验性 `Bbr3Config`：
///   `Bbr3::on_end_acks` 的 `else if app_limited` 缺陷会在后台静置低速率保活（500ms Ping / 750ms 静帧）期间
///   将 `is_app_limited` 误清零并覆写 `max_bw_filter`，导致 12 秒内 `pacing_rate` 塌缩数千倍、切回前台时画面与点击卡死；
///   CUBIC 在 `app_limited` 期间严格保持窗口不衰减且由 `cwnd / srtt` 稳定驱动平滑 pacing；
/// - 保留 RFC 9002 默认 `initial_rtt(333ms)`（`DEFAULT_QUIC_INITIAL_RTT`）：
///   `noq-proto` 按 `initial_rtt / 10` 推导整个 9 轮 QNT 打洞窗口，必须维持 333ms 保障跨网 WAN UDP P2P 有完整 ~4.13s 打洞窗口；
///   局域网真实 RTT 在首个握手 RTT 样本到达后即刻收敛，不牺牲 LAN 首帧延迟；
/// - `AckFrequencyConfig(max_ack_delay = 2ms)` 将对端延迟 ACK 上限从默认 `25ms` 收紧至 `2ms`，
///   消除局域网低包率与控制交互路径上多余的 25ms QUIC Delayed ACK 惩罚。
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
