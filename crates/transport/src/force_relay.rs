//! `SetForceRelay` 底层强制中转拨号选项、纯 `TransportAddr::Relay` 寻址锁死、
//! 单路径 QUIC 配置与连接期**失效即断开**的路径监视守卫。
//!
//! 设计原因与约束：
//! - **严禁使用同一 `secret_key` 新建第二 `iroh::Endpoint`**：`iroh-relay` 按公钥单会话去重，
//!   同私钥并存两个 `Endpoint` 会在中继侧互相踢下线引发断连风暴；
//! - **寻址层锁死**：把拨号 `EndpointAddr` 严格收敛为单一 `TransportAddr::Relay`
//!   （目标缺省 `relay_url` 时回退本机活跃 Home Relay），先剥掉全部直连 IP 候选；
//! - **连接级参数收紧**：`iroh 1.5` 的 `QuicTransportConfigBuilder` 会静默忽略低于推荐下限的
//!   多路径/QNT 取值（最低 9 条路径、8 个远端打洞地址），因此**无法**用连接级参数真正关闭原生
//!   打洞；这一层只能削弱，不能作为保证；
//! - **真正的保证在 `RelayOnlyGuard`**：`iroh 1.5` 允许对端（或先前同身份直连留下的选中路径）
//!   在同一条连接上开出 IP 路径，公共 API 也不提供逐路径关闭能力，因此唯一可信的做法是
//!   **持续监视实际选路与实际承载报文**：任何 IP 路径一旦被选中或真的承载过数据报，
//!   立即关闭该连接（fail-closed），绝不让“强制安全中转”静默跑在直连上；
//! - 仅有备用 IP 路径（尚未承载业务）时保持连接但把状态如实降级，供 UI/HUD 报告真实路径。
//!
//! @author kongweiguang

use std::{
    future::Future,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use iroh::{
    EndpointAddr, EndpointId, RelayUrl, TransportAddr,
    endpoint::{ConnectOptions, Connection, QuicTransportConfig, VarInt},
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

/// `iroh 1.5` 会忽略低于推荐下限的多路径/QNT 取值并告警，因此这里固定使用合法最小值：
/// 多路径并发最低接受 `MAX_MULTIPATH_PATHS + 1 = 9`，QNT 远端地址最低接受 `8`。
/// 真正的强制中转保证由 [`RelayOnlyGuard`] 在连接期兜底，而不是依赖这两个参数。
const FORCE_RELAY_MIN_MULTIPATH_PATHS: u32 = 9;
const FORCE_RELAY_MIN_QNT_ADDRESSES: u8 = 8;

/// 强制中转路径监视周期：必须远小于一次业务往返，才能在 IP 路径真正跑起业务前断开。
const RELAY_ONLY_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// 强制中转被底层破坏时使用的应用级关闭码，便于两端日志与统计区分。
pub const FORCE_RELAY_VIOLATION_CLOSE_CODE: u32 = 0x4641_494c;

/// 构造受限最小并发、禁用观测地址上报的连接级 `QuicTransportConfig`。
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

/// 单条路径的监视样本：只保留判定强制中转契约所必需的事实。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForceRelayPathSample {
    /// 该路径是否经 `iroh-relay`。
    pub is_relay: bool,
    /// `iroh` 当前是否已把该路径选为业务路径。
    pub selected: bool,
    /// 该路径已实际发出的数据报数量（大于 0 即业务真的走过直连）。
    pub datagrams_sent: u64,
}

/// 强制中转路径判定结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ForceRelayPathVerdict {
    /// 仅有中继路径（或尚无路径），契约成立。
    #[default]
    RelayOnly,
    /// 存在尚未承载业务的 IP 路径：仍走中继，但必须如实降级报告。
    BackupIpPath,
    /// IP 路径已被选路或已承载报文：必须立刻断开（fail-closed）。
    DirectInUse,
}

/// 纯函数判定：只有“中继路径”可被视为满足强制中转契约。
///
/// 设计约束：`iroh 1.5` 在 `select_path` 时会主动在新连接上打开历史选中路径，
/// 因此“存在 IP 路径”本身不足以判定泄漏，但“被选路”或“已发出报文”足以判定业务已直连。
pub fn classify_force_relay_paths(samples: &[ForceRelayPathSample]) -> ForceRelayPathVerdict {
    let mut backup_ip = false;
    for sample in samples {
        if sample.is_relay {
            continue;
        }
        if sample.selected || sample.datagrams_sent > 0 {
            return ForceRelayPathVerdict::DirectInUse;
        }
        backup_ip = true;
    }
    if backup_ip {
        ForceRelayPathVerdict::BackupIpPath
    } else {
        ForceRelayPathVerdict::RelayOnly
    }
}

/// 强制中转连接期状态，供 HUD/诊断如实呈现（绝不把不满足契约的连接显示为已中转）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelayOnlyState {
    /// 仅中继路径，契约成立。
    #[default]
    RelayOnly,
    /// 存在备用 IP 路径但业务仍走中继：状态降级并继续监视。
    BackupIpPath,
    /// 已检测到直连业务：连接已被强制断开。
    Violated,
    /// 连接已结束，监视停止。
    Finished,
}

impl RelayOnlyState {
    const fn code(self) -> u8 {
        match self {
            Self::RelayOnly => 0,
            Self::BackupIpPath => 1,
            Self::Violated => 2,
            Self::Finished => 3,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::BackupIpPath,
            2 => Self::Violated,
            3 => Self::Finished,
            _ => Self::RelayOnly,
        }
    }

    /// 是否仍满足“业务全程走中继”的用户可见承诺。
    pub const fn is_relay_only(self) -> bool {
        matches!(self, Self::RelayOnly | Self::BackupIpPath | Self::Finished)
    }
}

/// 读取 `iroh` 当前路径并投影为判定样本。
fn sample_paths(conn: &Connection) -> Vec<ForceRelayPathSample> {
    conn.paths()
        .iter()
        .map(|path| ForceRelayPathSample {
            is_relay: path.is_relay(),
            selected: path.is_selected(),
            datagrams_sent: path.stats().udp_tx.datagrams,
        })
        .collect()
}

/// 判定当前连接是否仍满足强制中转契约（拨号完成瞬间也要先验一次）。
pub fn classify_force_relay_connection(conn: &Connection) -> ForceRelayPathVerdict {
    classify_force_relay_paths(&sample_paths(conn))
}

/// 强制中转连接期监视守卫：发现直连业务立即关闭连接并记录状态。
pub struct RelayOnlyGuard {
    state: Arc<AtomicU8>,
    task: tokio::task::JoinHandle<()>,
}

impl RelayOnlyGuard {
    /// 为已建立的中转连接启动守卫；连接关闭或守卫被丢弃时任务自动结束。
    pub fn spawn(conn: Connection) -> Self {
        let state = Arc::new(AtomicU8::new(RelayOnlyState::RelayOnly.code()));
        let published = state.clone();
        let task = tokio::spawn(async move {
            let closed: std::pin::Pin<
                Box<dyn Future<Output = iroh::endpoint::ConnectionError> + Send>,
            > = Box::pin(conn.closed());
            tokio::pin!(closed);
            // 建链后的第一个采样与拨号前校验共用同一判定：越早发现越少报文落到直连。
            if classify_force_relay_connection(&conn) == ForceRelayPathVerdict::DirectInUse {
                published.store(RelayOnlyState::Violated.code(), Ordering::Release);
                conn.close(
                    VarInt::from_u32(FORCE_RELAY_VIOLATION_CLOSE_CODE),
                    b"force relay: direct path in use",
                );
                return;
            }
            loop {
                tokio::select! {
                    _ = &mut closed => {
                        published.store(RelayOnlyState::Finished.code(), Ordering::Release);
                        return;
                    }
                    _ = tokio::time::sleep(RELAY_ONLY_POLL_INTERVAL) => {
                        match classify_force_relay_connection(&conn) {
                            ForceRelayPathVerdict::DirectInUse => {
                                published.store(RelayOnlyState::Violated.code(), Ordering::Release);
                                conn.close(
                                    VarInt::from_u32(FORCE_RELAY_VIOLATION_CLOSE_CODE),
                                    b"force relay: direct path in use",
                                );
                                return;
                            }
                            ForceRelayPathVerdict::BackupIpPath => {
                                published.store(RelayOnlyState::BackupIpPath.code(), Ordering::Release);
                            }
                            ForceRelayPathVerdict::RelayOnly => {
                                published.store(RelayOnlyState::RelayOnly.code(), Ordering::Release);
                            }
                        }
                    }
                }
            }
        });
        Self { state, task }
    }

    /// 返回最近一次采样得到的强制中转状态。
    pub fn state(&self) -> RelayOnlyState {
        RelayOnlyState::from_code(self.state.load(Ordering::Acquire))
    }
}

impl Drop for RelayOnlyGuard {
    /// 会话结束时停止采样，避免后台任务泄漏。
    fn drop(&mut self) {
        self.task.abort();
    }
}
