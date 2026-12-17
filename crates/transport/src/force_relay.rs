//! `SetForceRelay` 底层强制中转拨号选项、纯 `TransportAddr::Relay` 寻址锁死与单路径 QUIC 配置。
//!
//! 设计原因与约束：
//! - **严禁使用同一 `secret_key` 新建第二 `iroh::Endpoint`**：`iroh-relay` 按公钥单会话去重，
//!   同私钥并存两个 `Endpoint` 会在中继侧互相踢下线引发断连风暴；
//! - **单 `Endpoint` 连接级隔离**：直接在既有 `Endpoint` 上通过 `Endpoint::connect_with_opts` 注入
//!   `max_concurrent_multipath_paths(0)` + `max_remote_nat_traversal_addresses(0)` 的连接级 `QuicTransportConfig`，
//!   同时把拨号 `EndpointAddr` 严格收敛为单一 `TransportAddr::Relay`（目标缺省 `relay_url` 时回退本机活跃 Home Relay），
//!   从寻址与传输参数双层阻止自动打洞切回直连。
//!
//! @author kongweiguang

use std::str::FromStr;

use iroh::{
    EndpointAddr, EndpointId, RelayUrl, TransportAddr,
    endpoint::{ConnectOptions, QuicTransportConfig},
};
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};

use crate::endpoint_builder::{base_quic_transport_config_builder, parse_relay_policy_urls};

/// 单次 `connect_peer_with_options` 拨号行为选项。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerConnectOptions {
    /// 是否强制本次连接全程锚定 `iroh-relay` 中转路径，禁止拨号直连 IP 与打洞切换。
    pub force_relay: bool,
}

impl PeerConnectOptions {
    /// 按给定 `force_relay` 布尔开关构造连接选项。
    pub const fn new(force_relay: bool) -> Self {
        Self { force_relay }
    }

    /// 构造开启强制中转模式的连接选项。
    pub const fn force_relay() -> Self {
        Self { force_relay: true }
    }
}

/// iroh 1.5 的 `QuicTransportConfigBuilder` 会静默忽略低于推荐下限的参数并告警：
/// 多路径并发最低接受 `MAX_MULTIPATH_PATHS + 1 = 9`，QNT 远端地址最低接受 `8`。
/// 直接传 0 无法关闭协议扩展反而产生告警，因此这里固定使用合法最小值，
/// 并与“仅 Relay 拨号地址 + 关闭 OOB 升级 / 观测地址上报”共同落实强制中继策略。
const FORCE_RELAY_MIN_MULTIPATH_PATHS: u32 = 9;
const FORCE_RELAY_MIN_QNT_ADDRESSES: u8 = 8;

/// 构造受限最小并发、禁用观测地址上报的连接级 `QuicTransportConfig`（不再触发 iroh 忽略告警）。
pub fn build_force_relay_quic_transport_config() -> QuicTransportConfig {
    base_quic_transport_config_builder()
        .max_concurrent_multipath_paths(FORCE_RELAY_MIN_MULTIPATH_PATHS)
        .max_remote_nat_traversal_addresses(FORCE_RELAY_MIN_QNT_ADDRESSES)
        .send_observed_address_reports(false)
        .receive_observed_address_reports(false)
        .build()
}

/// 构造强制中转专用的 `iroh::endpoint::ConnectOptions`。
pub fn build_force_relay_connect_options() -> ConnectOptions {
    ConnectOptions::new().with_transport_config(build_force_relay_quic_transport_config())
}

/// 解析强制中转模式下的唯一生效 `RelayUrl`：
/// 1. 优先使用目标显式携带的 `target.relay_url`；
/// 2. 目标未携带时回退至本机 `Endpoint` 当前活跃 Home Relay（`local_home_relay`）；
/// 3. 冷启动尚未握手完成且处于 `RelayPolicy::Custom` 时，回退首个已校验自定义中继 URL。
pub fn resolve_force_relay_url(
    target: &PeerAddress,
    policy: &RelayPolicy,
    local_home_relay: Option<&str>,
) -> Result<RelayUrl, AppError> {
    if matches!(policy, RelayPolicy::Disabled) {
        return Err(AppError::InvalidState(
            "当前已禁用公网中继（RelayPolicy::Disabled），无法开启强制安全中转连接".to_owned(),
        ));
    }

    if let Some(raw) = target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return RelayUrl::from_str(raw)
            .map_err(|err| AppError::InvalidState(format!("目标中继地址 `{raw}` 非法：{err}")));
    }

    if let Some(home) = local_home_relay.map(str::trim).filter(|s| !s.is_empty()) {
        return RelayUrl::from_str(home).map_err(|err| {
            AppError::InvalidState(format!("本机活跃 Home Relay 地址 `{home}` 非法：{err}"))
        });
    }

    if let RelayPolicy::Custom(urls) = policy
        && let Some(first) = parse_relay_policy_urls(urls)?.into_iter().next()
    {
        return Ok(first);
    }

    Err(AppError::InvalidState(
        "目标未携带中继地址且本机尚未连通 Home Relay，暂时无法建立强制安全中转连接".to_owned(),
    ))
}

/// 构造仅包含单一 `TransportAddr::Relay`（彻底剥离全部直连 `SocketAddr`）的强制中转 `EndpointAddr`。
pub fn build_force_relay_endpoint_addr(
    target: &PeerAddress,
    policy: &RelayPolicy,
    local_home_relay: Option<&str>,
) -> Result<EndpointAddr, AppError> {
    let id = EndpointId::from_str(target.endpoint_id.as_str()).map_err(|err| {
        AppError::InvalidState(format!(
            "非法 Iroh EndpointId `{}`：{err}",
            target.endpoint_id.as_str()
        ))
    })?;
    let relay_url = resolve_force_relay_url(target, policy, local_home_relay)?;
    Ok(EndpointAddr::from_parts(
        id,
        [TransportAddr::Relay(relay_url)],
    ))
}
