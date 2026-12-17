//! Iroh 1.x 本地传输端点实现：持久/临时 Ed25519 密钥、三态 RelayPolicy 热更新、
//! 自定义 HTTP 中继双向缺省回填、ALPN 路由与有界关闭。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{Endpoint, SecretKey, endpoint::VarInt};
use nndesk_application::ports::transport::ConnectionPurpose;
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, RelayPolicy},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{APP_PROTOCOL_ALPN, PROTOCOL_ALPN};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use crate::{
    discovery::{
        build_peer_address_from_endpoint, peer_address_to_endpoint_addr,
        resolve_effective_dial_target,
    },
    endpoint_builder::{POLICY_SWAP_CLOSE_BUDGET, bind_raw_endpoint, should_probe_domestic_stun},
    external_addr_maintainer::ExternalAddrMaintainer,
    force_relay::{
        RelayOnlyGuard, build_force_relay_connect_options, build_force_relay_endpoint_addr,
        classify_force_relay_connection,
    },
    multiplexer::IrohPeerTransport,
    stun::{StunNatTopology, StunTopologyProbe},
};
pub use crate::{
    endpoint_builder::{
        CustomRelayHint, QadState, RelayConnectionSnapshot, ValidatedRelayMode,
        build_custom_relay_config, diagnose_connect_failure, inspect_relay_connection,
        normalize_relay_key, parse_relay_policy_urls, validate_relay_policy,
    },
    endpoint_config::EndpointConfig,
    force_relay::{ForceRelayPathVerdict, PeerConnectOptions, RelayOnlyState},
};

const PRE_DIAL_RELAY_WAIT_CAP: Duration = Duration::from_secs(5);

pub(crate) struct ActiveEndpointState {
    pub(crate) endpoint: Endpoint,
    pub(crate) relay_policy: RelayPolicy,
    pub(crate) relay_hint: CustomRelayHint,
    pub(crate) stun: ExternalAddrMaintainer,
}

type EndpointSwapHook = std::sync::Arc<dyn Fn(Endpoint) + Send + Sync>;

/// 基于 Iroh 1.5 的生产级 P2P 传输端点，实现 `application::ports::transport::TransportEndpoint`。
pub struct IrohTransportEndpoint {
    secret_key: SecretKey,
    pub(crate) local_id: EndpointIdentity,
    config: EndpointConfig,
    pub(crate) state: Arc<StdRwLock<ActiveEndpointState>>,
    endpoint_swap_hook: std::sync::Mutex<Option<EndpointSwapHook>>,
    policy_swap_lock: AsyncMutex<()>,
    force_relay: AtomicBool,
    pub(crate) closed: AtomicBool,
}

impl IrohTransportEndpoint {
    /// 按给定配置绑定本地 Iroh QUIC 端点；支持持久 Ed25519 私钥或临时密钥启动。
    pub async fn bind(mut config: EndpointConfig) -> Result<Self, AppError> {
        config.custom_relay_hint.resolve_stun_host().await;
        let validated_mode = validate_relay_policy(&config.relay_policy)?;
        let secret_key = match config.secret_key {
            Some(bytes) => SecretKey::from_bytes(&bytes),
            None => SecretKey::generate(),
        };
        let local_id = EndpointIdentity::parse(secret_key.public().to_string())?;
        let (endpoint, probe) = bind_raw_endpoint(
            &secret_key,
            &config,
            &validated_mode,
            &config.custom_relay_hint,
        )
        .await?;

        info!(
            endpoint_id = %local_id.short_label(),
            relay_policy = ?config.relay_policy,
            mdns = config.enable_mdns,
            stun_topology = probe.topology.as_code(),
            "NNDesk Iroh 传输端点已启动"
        );

        let initial_force_relay = config.force_relay;
        let stun = ExternalAddrMaintainer::new(
            &endpoint,
            probe,
            &config.custom_relay_hint.stun_addrs,
            should_probe_domestic_stun(&validated_mode, &config),
        );
        Ok(Self {
            secret_key,
            local_id,
            config: config.clone(),
            state: Arc::new(StdRwLock::new(ActiveEndpointState {
                endpoint,
                relay_policy: config.relay_policy,
                relay_hint: config.custom_relay_hint,
                stun,
            })),
            endpoint_swap_hook: std::sync::Mutex::new(None),
            policy_swap_lock: AsyncMutex::new(()),
            force_relay: AtomicBool::new(initial_force_relay),
            closed: AtomicBool::new(false),
        })
    }

    /// 注册端点热替换回调（供 `MdnsLanDiscovery::attach_to_transport` 自动保持 mDNS 与最新端点同步）。
    pub fn set_endpoint_swap_hook(&self, hook: EndpointSwapHook) {
        *self
            .endpoint_swap_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    /// 返回当前端点私钥的 32 字节原始种子，便于基础设施层加密持久化到 Vault。
    pub fn secret_key_bytes(&self) -> [u8; 32] {
        self.secret_key.to_bytes()
    }

    /// 返回当前生效的中继策略快照。
    pub fn relay_policy(&self) -> RelayPolicy {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_policy
            .clone()
    }

    /// 返回当前生效的自定义中继 QAD 端口与证书提示快照。
    pub fn custom_relay_hint(&self) -> CustomRelayHint {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_hint
            .clone()
    }

    /// 兼容既有诊断调用方，同时反映最近一次周期采样。
    pub fn cached_nat_topology(&self) -> StunNatTopology {
        self.cached_stun_probe().topology
    }

    /// 提供当前代端点的完整快照，供升级协商复用同一轮拓扑与步长。
    pub fn cached_stun_probe(&self) -> StunTopologyProbe {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stun
            .snapshot()
    }

    /// 为后续升级探测保留双端口提示，避免复制证书数据。
    pub fn custom_stun_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_hint
            .stun_addrs
            .clone()
    }

    /// 切换单 `Endpoint` 默认出站拨号是否强制走中继（不重建第二 `Endpoint`，严防在 `iroh-relay` 自踢）。
    pub fn set_force_relay(&self, enabled: bool) {
        self.force_relay.store(enabled, Ordering::Release);
    }

    /// 返回当前端点默认出站拨号是否开启强制中转。
    pub fn is_force_relay(&self) -> bool {
        self.force_relay.load(Ordering::Acquire)
    }

    /// 热更新中继策略并应用自定义 QAD 端口与服务器证书固定提示，保持本机 `EndpointIdentity` 严格不变。
    pub async fn apply_relay_policy_with_hint(
        &self,
        policy: RelayPolicy,
        hint: CustomRelayHint,
    ) -> Result<(), AppError> {
        let validated_mode = validate_relay_policy(&policy)?;
        let _swap_guard = self.policy_swap_lock.lock().await;
        if self.is_closed() {
            return Err(AppError::InvalidState(
                "本地传输端点已关闭，无法更新中继策略".to_owned(),
            ));
        }

        let mut effective_hint = if matches!(policy, RelayPolicy::Disabled) {
            // 纯局域网模式不探测 STUN，但仍保留提示对象的一致性。
            CustomRelayHint::default()
        } else {
            hint
        };
        if !matches!(policy, RelayPolicy::Custom(_)) {
            // QAD 与固定证书只属于自定义中继；STUN 发现站点与中继策略解耦，必须继续生效。
            effective_hint.clear_relay_scoped();
        }
        effective_hint.resolve_stun_host().await;

        {
            let guard = self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.relay_policy == policy && guard.relay_hint == effective_hint {
                return Ok(());
            }
        }

        let mut next_config = self.config.clone();
        next_config.relay_policy = policy.clone();
        next_config.custom_relay_hint = effective_hint.clone();
        let (new_endpoint, new_probe) = bind_raw_endpoint(
            &self.secret_key,
            &next_config,
            &validated_mode,
            &effective_hint,
        )
        .await?;

        let swapped_new_endpoint = new_endpoint.clone();
        let old_endpoint = {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.is_closed() {
                drop(guard);
                let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, new_endpoint.close()).await;
                return Err(AppError::Cancelled("切换中继策略期间端点已关闭".to_owned()));
            }
            guard.relay_policy = policy.clone();
            guard.stun = ExternalAddrMaintainer::new(
                &new_endpoint,
                new_probe,
                &effective_hint.stun_addrs,
                should_probe_domestic_stun(&validated_mode, &next_config),
            );
            guard.relay_hint = effective_hint;
            std::mem::replace(&mut guard.endpoint, new_endpoint)
        };

        let swap_hook = self
            .endpoint_swap_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = swap_hook {
            hook(swapped_new_endpoint);
        }

        debug!(
            endpoint_id = %self.local_id.short_label(),
            new_policy = ?policy,
            "热更新 RelayPolicy 与自定义中继提示成功，开始有界回收旧 Iroh Endpoint"
        );
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, old_endpoint.close()).await;
        Ok(())
    }

    /// 返回当前端点是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// 克隆底层活跃 `iroh::Endpoint` 句柄，供同层 `MdnsLanDiscovery` 挂载事件源。
    pub fn current_endpoint(&self) -> Result<Endpoint, AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState("本地传输端点已关闭".to_owned()));
        }
        Ok(self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone())
    }

    /// 采样本机当前完整可达寻址信息（含 `EndpointIdentity`、直连套接字与活跃中继 URL）。
    ///
    /// 当处于 `RelayPolicy::Custom(urls)` 且底层 `Endpoint` 尚未写入 `relay_url` 时（例如纯 HTTP 自建中继刚初始化），
    /// 自动回填首个已校验自定义中继 URL，确保 `nnd1:` 分享票据与 `nndesk-server` 在线心跳永不遗漏 `relay_url`。
    pub fn local_peer_address(&self) -> Result<PeerAddress, AppError> {
        let (endpoint, policy) = self.snapshot_endpoint_and_policy()?;
        let mut peer_addr = build_peer_address_from_endpoint(&endpoint)?;
        let missing_relay = peer_addr
            .relay_url
            .as_deref()
            .is_none_or(|raw| raw.trim().is_empty());
        if missing_relay && let RelayPolicy::Custom(urls) = &policy {
            peer_addr.relay_url = parse_relay_policy_urls(urls)?
                .into_iter()
                .next()
                .map(|url| url.to_string());
        }
        Ok(peer_addr)
    }

    /// 采样本地端点当前 Home Relay 连接健康状态与已探测公网直连地址数量。
    pub fn relay_connection_snapshot(&self) -> RelayConnectionSnapshot {
        match self.current_endpoint() {
            Ok(endpoint) => inspect_relay_connection(&endpoint),
            Err(_) => RelayConnectionSnapshot::default(),
        }
    }

    /// 在绝对截止时间内向目标节点建立四平面复用连接（继承端点当前 `is_force_relay()` 开关）。
    pub async fn connect_peer(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<IrohPeerTransport, AppError> {
        self.connect_peer_with_options(
            target,
            PeerConnectOptions::new(self.is_force_relay()),
            deadline,
        )
        .await
    }

    /// 按显式连接选项（支持 `force_relay`）在既有单 `Endpoint` 上发起建链：
    /// 开启 `force_relay` 时绝不新建同密钥 `Endpoint`，仅拨号 `TransportAddr::Relay`（缺省回退本机 Home Relay）
    /// 并通过 `Endpoint::connect_with_opts` 传入禁用多路径与远端打洞通告的连接级 `QuicTransportConfig`。
    pub async fn connect_peer_with_options(
        &self,
        target: PeerAddress,
        options: PeerConnectOptions,
        deadline: Instant,
    ) -> Result<IrohPeerTransport, AppError> {
        self.connect_peer_with_purpose(target, options, ConnectionPurpose::Desktop, deadline)
            .await
    }

    /// 直连和强制中继只提供一个 ALPN，旧主机不支持应用时必须在建流前失败。
    pub async fn connect_peer_with_purpose(
        &self,
        target: PeerAddress,
        options: PeerConnectOptions,
        purpose: ConnectionPurpose,
        deadline: Instant,
    ) -> Result<IrohPeerTransport, AppError> {
        let alpn = match purpose {
            ConnectionPurpose::Desktop => PROTOCOL_ALPN,
            ConnectionPurpose::StandaloneApp => APP_PROTOCOL_ALPN,
        };
        let budget = ShutdownDeadline::at(deadline);
        if budget.is_expired() {
            return Err(AppError::Timeout("建链开始前已超过截止时间".to_owned()));
        }

        let (endpoint, policy) = self.snapshot_endpoint_and_policy()?;
        let (effective_target, allow_relay) = resolve_effective_dial_target(&target, &policy)?;

        let should_wait_relay = options.force_relay
            || (allow_relay && !crate::stats::has_lan_direct_addr(&effective_target.direct_addrs));
        if should_wait_relay && !inspect_relay_connection(&endpoint).connected {
            let wait_cap = (budget.remaining() / 3).min(PRE_DIAL_RELAY_WAIT_CAP);
            if !wait_cap.is_zero() {
                let _ = tokio::time::timeout(wait_cap, endpoint.online()).await;
            }
        }

        let conn_result = if options.force_relay {
            let relay_snap = inspect_relay_connection(&endpoint);
            let relay_only_addr = build_force_relay_endpoint_addr(
                &effective_target,
                &policy,
                relay_snap.home_relay_url.as_deref(),
            )?;
            let opts = build_force_relay_connect_options();
            tokio::time::timeout(budget.remaining(), async {
                let connecting = endpoint
                    .connect_with_opts(relay_only_addr, alpn, opts)
                    .await
                    .map_err(|err| err.to_string())?;
                connecting.await.map_err(|err| err.to_string())
            })
            .await
        } else {
            let endpoint_addr = peer_address_to_endpoint_addr(&effective_target, allow_relay)?;
            tokio::time::timeout(budget.remaining(), async {
                endpoint
                    .connect(endpoint_addr, alpn)
                    .await
                    .map_err(|err| err.to_string())
            })
            .await
        };

        let conn = match conn_result {
            Ok(Ok(conn)) => conn,
            Ok(Err(err_str)) => {
                let relay_snap = inspect_relay_connection(&endpoint);
                let message = diagnose_connect_failure(
                    &policy,
                    &effective_target,
                    &relay_snap,
                    false,
                    Some(&err_str),
                );
                return Err(AppError::Transport(message));
            }
            Err(_) => {
                let relay_snap = inspect_relay_connection(&endpoint);
                let message =
                    diagnose_connect_failure(&policy, &effective_target, &relay_snap, true, None);
                return Err(AppError::Timeout(message));
            }
        };

        if conn.alpn() != alpn {
            conn.close(VarInt::from_u32(1), b"unexpected alpn");
            return Err(AppError::Transport("协商的 ALPN 与请求用途不一致".into()));
        }
        match IrohPeerTransport::from_initiator(conn.clone(), self.config.video_queue, budget).await
        {
            Ok(mut transport) => {
                if options.force_relay {
                    // 拨号完成后先验一次：一旦底层已经跑在 IP 路径上，立即失败关闭而不是静默直连。
                    if classify_force_relay_connection(&conn)
                        == crate::force_relay::ForceRelayPathVerdict::DirectInUse
                    {
                        conn.close(
                            VarInt::from_u32(crate::force_relay::FORCE_RELAY_VIOLATION_CLOSE_CODE),
                            b"force relay: direct path in use",
                        );
                        return Err(AppError::Transport(
                            "强制安全中转未生效：底层连接已使用直连路径，已立即断开".to_owned(),
                        ));
                    }
                    transport.attach_force_relay_guard(RelayOnlyGuard::spawn(conn.clone()));
                }
                self.attach_upgrade(&mut transport, true, options.force_relay);
                Ok(transport)
            }
            Err(err) => {
                conn.close(VarInt::from_u32(2), b"control init failed");
                Err(err)
            }
        }
    }

    /// 仅为已授权且用途已知的入站连接创建复用器。
    pub async fn accept_peer(&self) -> Result<IrohPeerTransport, AppError> {
        loop {
            let endpoint = self.current_endpoint()?;
            let Some(incoming) = endpoint.accept().await else {
                if self.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                let current = self.current_endpoint()?;
                if current.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                continue;
            };

            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(err) => {
                    warn!(error = %err, "接受入站 QUIC 握手失败，已忽略并继续监听");
                    continue;
                }
            };

            let purpose = crate::quic_adapter::negotiated_purpose(&conn);
            if purpose.is_none()
                || (purpose == Some(ConnectionPurpose::StandaloneApp)
                    && !self.config.accept_standalone_app)
            {
                warn!(
                    alpn = %String::from_utf8_lossy(conn.alpn()),
                    "拒绝非 NNDesk ALPN 的入站连接"
                );
                conn.close(VarInt::from_u32(1), b"unsupported alpn");
                continue;
            }

            let mut transport =
                IrohPeerTransport::from_acceptor(conn.clone(), self.config.video_queue)?;
            let force_relay = self.is_force_relay();
            if force_relay {
                // 强制中转在本代端点上全局生效时，入站连接也必须全程中继（fail-closed）。
                if classify_force_relay_connection(&conn)
                    == crate::force_relay::ForceRelayPathVerdict::DirectInUse
                {
                    conn.close(
                        VarInt::from_u32(crate::force_relay::FORCE_RELAY_VIOLATION_CLOSE_CODE),
                        b"force relay: direct path in use",
                    );
                    warn!("强制中转模式下拒绝入站直连连接");
                    continue;
                }
                transport.attach_force_relay_guard(RelayOnlyGuard::spawn(conn.clone()));
            }
            self.attach_upgrade(&mut transport, false, force_relay);
            return Ok(transport);
        }
    }

    /// 将端点策略绑定到这一代会话，后续能力消息不能解除强制中继。
    fn attach_upgrade(&self, peer: &mut IrohPeerTransport, initiator: bool, force_relay: bool) {
        let context = crate::p2p_upgrade_round::RoundContext {
            local: self.local_id.to_string(),
            remote: peer.remote_id.to_string(),
            endpoint: self.state.clone(),
            remote_nat: Default::default(),
            loopback: self.config.bind_loopback_only,
        };
        let mut timing = self.config.oob_timing.clone();
        timing.exercise_loopback_relay &=
            self.config.bind_loopback_only && self.relay_policy() == RelayPolicy::Disabled;
        peer.upgrade = Some(crate::p2p_upgrade_actor::P2pUpgradeController::start(
            peer.mux.clone(),
            context,
            initiator,
            force_relay,
            timing,
        ));
    }

    fn snapshot_endpoint_and_policy(&self) -> Result<(Endpoint, RelayPolicy), AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState("本地传输端点已关闭".to_owned()));
        }
        let guard = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok((guard.endpoint.clone(), guard.relay_policy.clone()))
    }
}
