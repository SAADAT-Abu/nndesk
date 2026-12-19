//! 局域网 mDNS 自动发现（`iroh-mdns-address-lookup 0.6`）与热重挂代理模块。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use futures_core::Stream;
use iroh::{
    Endpoint, EndpointId,
    address_lookup::{
        AddressLookup, EndpointData, Error as AddressLookupError, Item as AddressLookupItem,
        UserData,
    },
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use nndesk_application::{
    AppError,
    ports::transport::{DiscoveredLanPeer, LanDiscovery},
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub use crate::ticket_addr::{
    build_peer_address_from_endpoint, build_share_ticket, decode_mdns_user_data,
    encode_mdns_user_data, parse_share_ticket, peer_address_to_endpoint_addr,
    resolve_effective_dial_target,
};

/// NNDesk 局域网 mDNS 专属服务名，避免与其它 Iroh 应用的广播记录混淆。
pub const NNDESK_MDNS_SERVICE_NAME: &str = "nndesk";

const DEFAULT_MDNS_CADENCE: Duration = Duration::from_millis(700);
const DEFAULT_PEER_TTL: Duration = Duration::from_secs(30);

/// 局域网 mDNS 发现配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanDiscoveryConfig {
    pub service_name: String,
    pub cadence: Duration,
    pub peer_ttl: Duration,
}

impl Default for LanDiscoveryConfig {
    /// 返回默认局域网发现参数（服务名 `nndesk`、700ms 探测节拍、30 秒节点过期时间）。
    fn default() -> Self {
        Self {
            service_name: NNDESK_MDNS_SERVICE_NAME.to_owned(),
            cadence: DEFAULT_MDNS_CADENCE,
            peer_ttl: DEFAULT_PEER_TTL,
        }
    }
}

#[derive(Clone, Debug)]
struct PeerCacheEntry {
    peer: DiscoveredLanPeer,
    last_seen: Instant,
}

#[derive(Clone, Debug, Default)]
struct SwappableMdnsProxy {
    inner: Arc<StdRwLock<Option<MdnsAddressLookup>>>,
}

impl SwappableMdnsProxy {
    fn swap(&self, next: Option<MdnsAddressLookup>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
    }
}

impl AddressLookup for SwappableMdnsProxy {
    fn publish(&self, data: &EndpointData) {
        let current = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(lookup) = current {
            lookup.publish(data);
        }
    }

    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<Pin<Box<dyn Stream<Item = Result<AddressLookupItem, AddressLookupError>> + Send>>>
    {
        let current = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        current.resolve(endpoint_id)
    }
}

struct ActiveMdnsSession {
    shutdown: CancellationToken,
    subscriber_task: JoinHandle<()>,
}

impl ActiveMdnsSession {
    fn stop(self) {
        self.shutdown.cancel();
        self.subscriber_task.abort();
    }
}

/// 基于 `iroh-mdns-address-lookup` 的局域网零配置发现实现，支持自动过期清理、防自环过滤与中继切换后端点重挂。
pub struct MdnsLanDiscovery {
    local_id: EndpointIdentity,
    local_raw_id: Option<EndpointId>,
    endpoint: StdMutex<Option<Endpoint>>,
    last_advertise: StdMutex<(bool, Option<UserData>)>,
    proxy: SwappableMdnsProxy,
    config: LanDiscoveryConfig,
    peers: Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    session: AsyncMutex<Option<ActiveMdnsSession>>,
}

impl MdnsLanDiscovery {
    /// 绑定到 `IrohTransportEndpoint` 并自动注册端点热替换钩子。
    pub async fn attach_to_transport(
        transport: &crate::endpoint::IrohTransportEndpoint,
        config: LanDiscoveryConfig,
    ) -> Result<Arc<Self>, AppError> {
        let raw_endpoint = transport.current_endpoint()?;
        let discovery = Arc::new(Self::attach_to_endpoint(raw_endpoint, config).await?);
        let weak = Arc::downgrade(&discovery);
        transport.set_endpoint_swap_hook(Arc::new(move |new_endpoint| {
            if let Some(live) = weak.upgrade() {
                live.reattach_endpoint(new_endpoint);
            }
        }));
        Ok(discovery)
    }

    /// 绑定到运行中的 `iroh::Endpoint` 并启动被动局域网监听（暂不对外广播设备名）。
    pub async fn attach_to_endpoint(
        endpoint: Endpoint,
        config: LanDiscoveryConfig,
    ) -> Result<Self, AppError> {
        let local_raw_id = endpoint.id();
        let local_id = EndpointIdentity::parse(local_raw_id.to_string())?;
        let proxy = SwappableMdnsProxy::default();
        if let Ok(services) = endpoint.address_lookup() {
            services.add(proxy.clone());
        }
        let discovery = Self {
            local_id,
            local_raw_id: Some(local_raw_id),
            endpoint: StdMutex::new(Some(endpoint)),
            last_advertise: StdMutex::new((false, None)),
            proxy,
            config,
            peers: Arc::new(StdMutex::new(BTreeMap::new())),
            session: AsyncMutex::new(None),
        };
        discovery.start_mdns_session(false, None).await?;
        Ok(discovery)
    }

    /// 将当前 mDNS 代理热重挂到中继策略切换后新创建的 `iroh::Endpoint`，并立即按新端口刷新对外广播。
    pub fn reattach_endpoint(&self, new_endpoint: Endpoint) {
        if let Ok(services) = new_endpoint.address_lookup() {
            services.add(self.proxy.clone());
        }
        let (advertise, user_data) = self
            .last_advertise
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        new_endpoint.set_user_data_for_address_lookup(user_data.clone());
        if advertise {
            let mut data = EndpointData::from(new_endpoint.addr());
            data.set_user_data(user_data);
            self.proxy.publish(&data);
        }
        *self
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(new_endpoint);
        debug!(
            endpoint_id = %self.local_id.short_label(),
            advertise,
            "热切换中继端点后已自动重挂 MdnsLanDiscovery 并刷新局域网地址"
        );
    }

    /// 构造纯内存模式的局域网发现表（不打开组播套接字），用于离线与确定性过期测试。
    pub fn in_memory(local_id: EndpointIdentity, config: LanDiscoveryConfig) -> Self {
        Self {
            local_id,
            local_raw_id: None,
            endpoint: StdMutex::new(None),
            last_advertise: StdMutex::new((false, None)),
            proxy: SwappableMdnsProxy::default(),
            config,
            peers: Arc::new(StdMutex::new(BTreeMap::new())),
            session: AsyncMutex::new(None),
        }
    }

    /// 返回当前发现器关联的本机节点标识。
    pub fn local_endpoint_id(&self) -> &EndpointIdentity {
        &self.local_id
    }

    /// 将一条 `DiscoveryEvent` 合并进局域网缓存：自动忽略本机回环并响应过期驱逐事件。
    pub fn ingest_event(
        &self,
        event: DiscoveryEvent,
        observed_at: Instant,
        wall_time: DateTime<Utc>,
    ) {
        apply_discovery_event(&self.local_id, &self.peers, event, observed_at, wall_time);
    }

    /// 直接记录或刷新一条局域网发现节点（自动过滤本机自身）。
    pub fn record_peer_at(&self, peer: DiscoveredLanPeer, observed_at: Instant) {
        if peer.endpoint_id == self.local_id {
            return;
        }
        let mut guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            peer.endpoint_id.clone(),
            PeerCacheEntry {
                peer,
                last_seen: observed_at,
            },
        );
    }

    /// 按指定单调时刻驱逐所有超过 `peer_ttl` 的过期节点并返回清理数量。
    pub fn prune_expired_at(&self, now: Instant) -> usize {
        let mut guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.len();
        let ttl = self.config.peer_ttl;
        guard.retain(|_, entry| now.saturating_duration_since(entry.last_seen) <= ttl);
        before.saturating_sub(guard.len())
    }

    /// 在指定单调时刻返回已过滤过期项后的稳定排序局域网节点快照。
    pub fn discovered_peers_at(&self, now: Instant) -> Vec<DiscoveredLanPeer> {
        let _ = self.prune_expired_at(now);
        let guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut list: Vec<DiscoveredLanPeer> =
            guard.values().map(|entry| entry.peer.clone()).collect();
        list.sort_by(|lhs, rhs| {
            lhs.device_name
                .to_lowercase()
                .cmp(&rhs.device_name.to_lowercase())
                .then_with(|| lhs.endpoint_id.cmp(&rhs.endpoint_id))
        });
        list
    }

    async fn start_mdns_session(
        &self,
        advertise: bool,
        user_data: Option<UserData>,
    ) -> Result<(), AppError> {
        let Some(raw_id) = self.local_raw_id else {
            return Ok(());
        };
        let cadence = if self.config.cadence.is_zero() {
            DEFAULT_MDNS_CADENCE
        } else {
            self.config.cadence
        };

        let mut builder = MdnsAddressLookup::builder()
            .advertise(advertise)
            .service_name(self.config.service_name.clone())
            .discovery_cadence(cadence);
        // 只把明确的物理 LAN（或无物理网卡时的受控网桥）交给组播层；
        // 空列表不调用新增方法，保留 Android 等环境的上游默认行为。
        let interfaces = crate::net_env_probe::local_mdns_ipv4s();
        if !interfaces.is_empty() {
            builder = builder.multicast_interfaces_v4(interfaces);
        }
        let lookup = builder
            .build(raw_id)
            .map_err(|err| AppError::Transport(format!("启动局域网 mDNS 发现失败：{err}")))?;

        *self
            .last_advertise
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = (advertise, user_data.clone());
        let events = lookup.subscribe().await;
        let current_endpoint = self
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(endpoint) = current_endpoint {
            endpoint.set_user_data_for_address_lookup(user_data.clone());
            if advertise {
                let mut data = EndpointData::from(endpoint.addr());
                data.set_user_data(user_data);
                lookup.publish(&data);
            }
        }
        self.proxy.swap(Some(lookup));

        let shutdown = CancellationToken::new();
        let subscriber_task = tokio::spawn(run_mdns_subscriber(
            self.local_id.clone(),
            Arc::clone(&self.peers),
            events,
            shutdown.clone(),
        ));

        let mut guard = self.session.lock().await;
        if let Some(previous) = guard.replace(ActiveMdnsSession {
            shutdown,
            subscriber_task,
        }) {
            previous.stop();
        }
        Ok(())
    }
}

impl Drop for MdnsLanDiscovery {
    fn drop(&mut self) {
        self.proxy.swap(None);
        if let Ok(mut guard) = self.session.try_lock()
            && let Some(active) = guard.take()
        {
            active.stop();
        }
    }
}

#[async_trait::async_trait]
impl LanDiscovery for MdnsLanDiscovery {
    async fn start_advertising(&self, device_name: &str, os: DeviceOs) -> Result<(), AppError> {
        let user_data = encode_mdns_user_data(device_name, os)?;
        self.start_mdns_session(true, Some(user_data)).await
    }

    async fn stop_advertising(&self) -> Result<(), AppError> {
        let current_ep = self
            .endpoint
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(endpoint) = current_ep {
            endpoint.set_user_data_for_address_lookup(None);
        }
        if self.local_raw_id.is_some() {
            self.start_mdns_session(false, None).await?;
        }
        Ok(())
    }

    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError> {
        Ok(self.discovered_peers_at(Instant::now()))
    }
}

async fn run_mdns_subscriber<S>(
    local_id: EndpointIdentity,
    peers: Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    mut events: S,
    shutdown: CancellationToken,
) where
    S: Stream<Item = DiscoveryEvent> + Unpin + Send + 'static,
{
    loop {
        let next_event = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            item = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)) => item,
        };
        let Some(event) = next_event else {
            debug!("mDNS 事件订阅流已结束");
            break;
        };
        apply_discovery_event(&local_id, &peers, event, Instant::now(), Utc::now());
    }
}

fn apply_discovery_event(
    local_id: &EndpointIdentity,
    peers: &Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    event: DiscoveryEvent,
    observed_at: Instant,
    wall_time: DateTime<Utc>,
) {
    match event {
        DiscoveryEvent::Discovered { endpoint_info, .. } => {
            let Ok(peer_id) = EndpointIdentity::parse(endpoint_info.endpoint_id.to_string()) else {
                warn!("忽略无法规范化的 mDNS EndpointId");
                return;
            };
            if &peer_id == local_id {
                return;
            }
            let (device_name, os) = endpoint_info
                .user_data()
                .and_then(|ud| decode_mdns_user_data(ud.as_ref()))
                .unwrap_or_else(|| {
                    (
                        nndesk_application::default_device_display_name(DeviceOs::Unknown)
                            .to_owned(),
                        DeviceOs::Unknown,
                    )
                });
            let addresses: Vec<String> =
                crate::net_env::sanitize_direct_socket_addrs(endpoint_info.ip_addrs().copied())
                    .into_iter()
                    .map(|sa| sa.to_string())
                    .collect();
            let peer = DiscoveredLanPeer {
                endpoint_id: peer_id.clone(),
                device_name,
                os,
                addresses,
                discovered_at: wall_time,
            };
            let mut guard = peers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                peer_id,
                PeerCacheEntry {
                    peer,
                    last_seen: observed_at,
                },
            );
        }
        DiscoveryEvent::Expired { endpoint_id } => {
            if let Ok(peer_id) = EndpointIdentity::parse(endpoint_id.to_string()) {
                let mut guard = peers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&peer_id);
            }
        }
        _ => {}
    }
}
