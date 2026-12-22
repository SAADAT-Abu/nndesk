//! Iroh 1.x local transport endpoint implementation: persistent/ephemeral Ed25519 keys, three-state
//! RelayPolicy hot updates,
//! two-way default backfill for custom HTTP relays, ALPN routing and bounded close.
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

/// Production-grade P2P transport endpoint built on Iroh 1.5, implementing
/// `application::ports::transport::TransportEndpoint`.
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
    /// Binds a local Iroh QUIC endpoint with the given config; supports starting with a persistent
    /// Ed25519 private key or an ephemeral key.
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

    /// Registers the endpoint hot replacement callback (for `MdnsLanDiscovery::attach_to_transport`
    /// to keep mDNS in sync with the latest endpoint automatically).
    pub fn set_endpoint_swap_hook(&self, hook: EndpointSwapHook) {
        *self
            .endpoint_swap_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    /// Returns the 32-byte raw seed of the current endpoint private key, so the infrastructure
    /// layer can encrypt and persist it to the Vault.
    pub fn secret_key_bytes(&self) -> [u8; 32] {
        self.secret_key.to_bytes()
    }

    /// Returns a snapshot of the current effective relay policy.
    pub fn relay_policy(&self) -> RelayPolicy {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_policy
            .clone()
    }

    /// Returns a snapshot of the current effective custom relay QAD port and certificate hints.
    pub fn custom_relay_hint(&self) -> CustomRelayHint {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_hint
            .clone()
    }

    /// Compatible with existing diagnostics callers, while reflecting the latest periodic sample.
    pub fn cached_nat_topology(&self) -> StunNatTopology {
        self.cached_stun_probe().topology
    }

    /// Provides a full snapshot of the current endpoint generation, so upgrade negotiation reuses
    /// the same round's topology and step.
    pub fn cached_stun_probe(&self) -> StunTopologyProbe {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stun
            .snapshot()
    }

    /// Keeps dual port hints for later upgrade probes, avoiding copying certificate data.
    pub fn custom_stun_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_hint
            .stun_addrs
            .clone()
    }

    /// Switches whether the single `Endpoint`'s default outbound dials are forced through the relay
    /// (without building a second `Endpoint`, which would kick itself off `iroh-relay`).
    pub fn set_force_relay(&self, enabled: bool) {
        self.force_relay.store(enabled, Ordering::Release);
    }

    /// Returns whether forced relay is enabled for the current endpoint's default outbound dials.
    pub fn is_force_relay(&self) -> bool {
        self.force_relay.load(Ordering::Acquire)
    }

    /// Hot-updates the relay policy and applies the custom QAD port and server certificate pinning
    /// hints, keeping the local `EndpointIdentity` strictly unchanged.
    pub async fn apply_relay_policy_with_hint(
        &self,
        policy: RelayPolicy,
        hint: CustomRelayHint,
    ) -> Result<(), AppError> {
        let validated_mode = validate_relay_policy(&policy)?;
        let _swap_guard = self.policy_swap_lock.lock().await;
        if self.is_closed() {
            return Err(AppError::InvalidState(
                "The local transport endpoint is closed, so the relay policy cannot be updated"
                    .to_owned(),
            ));
        }

        let mut effective_hint = if matches!(policy, RelayPolicy::Disabled) {
            // LAN-only mode does not probe STUN, but still keeps the hint object consistent.
            CustomRelayHint::default()
        } else {
            hint
        };
        if !matches!(policy, RelayPolicy::Custom(_)) {
            // QAD and pinned certificates belong only to custom relays; STUN discovery sites are
            // decoupled from the relay policy and must stay in effect.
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
                return Err(AppError::Cancelled(
                    "The endpoint closed while switching the relay policy".to_owned(),
                ));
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

    /// Returns whether the current endpoint is closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Clones the underlying active `iroh::Endpoint` handle, for the same-layer `MdnsLanDiscovery`
    /// to attach its event source.
    pub fn current_endpoint(&self) -> Result<Endpoint, AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState(
                "The local transport endpoint is closed".to_owned(),
            ));
        }
        Ok(self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone())
    }

    /// Samples this machine's full current reachable addressing (including `EndpointIdentity`,
    /// direct sockets and the active relay URL).
    ///
    /// When under `RelayPolicy::Custom(urls)` and the underlying `Endpoint` has not yet written
    /// `relay_url` (e.g. a plain HTTP self-hosted relay just initialized),
    /// the first validated custom relay URL is backfilled automatically, so `nnd1:` share tickets
    /// and `nndesk-server` online heartbeats never miss `relay_url`.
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

    /// Samples the local endpoint's current Home Relay connection health and the number of probed
    /// public direct addresses.
    pub fn relay_connection_snapshot(&self) -> RelayConnectionSnapshot {
        match self.current_endpoint() {
            Ok(endpoint) => inspect_relay_connection(&endpoint),
            Err(_) => RelayConnectionSnapshot::default(),
        }
    }

    /// Establishes a four-plane multiplexed connection to the target node within the absolute
    /// deadline (inheriting the endpoint's current `is_force_relay()` switch).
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

    /// Starts a connection on the existing single `Endpoint` with explicit connection options
    /// (supporting `force_relay`):
    /// with `force_relay` on, no `Endpoint` with the same key is ever created; it only dials
    /// `TransportAddr::Relay` (falling back to the local Home Relay by default)
    /// and passes a connection-level `QuicTransportConfig` with multipath and remote hole punching
    /// announcements disabled through `Endpoint::connect_with_opts`.
    pub async fn connect_peer_with_options(
        &self,
        target: PeerAddress,
        options: PeerConnectOptions,
        deadline: Instant,
    ) -> Result<IrohPeerTransport, AppError> {
        self.connect_peer_with_purpose(target, options, ConnectionPurpose::Desktop, deadline)
            .await
    }

    /// Direct and forced relay each offer only one ALPN; when an old host does not support apps it
    /// must fail before the stream is built.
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
            return Err(AppError::Timeout(
                "The deadline passed before the connection started".to_owned(),
            ));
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
            return Err(AppError::Transport(
                "The negotiated ALPN does not match the requested purpose".into(),
            ));
        }
        match IrohPeerTransport::from_initiator(conn.clone(), self.config.video_queue, budget).await
        {
            Ok(mut transport) => {
                if options.force_relay {
                    // Checks once right after dialing: if the underlying connection is already
                    // running on an IP path, it fails and closes immediately instead of silently
                    // going direct.
                    if classify_force_relay_connection(&conn)
                        == crate::force_relay::ForceRelayPathVerdict::DirectInUse
                    {
                        conn.close(
                            VarInt::from_u32(crate::force_relay::FORCE_RELAY_VIOLATION_CLOSE_CODE),
                            b"force relay: direct path in use",
                        );
                        return Err(AppError::Transport(
                            "Forced secure relay did not take effect: the connection was already using a direct path and was disconnected immediately".to_owned(),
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

    /// Only creates multiplexers for authorized inbound connections with a known purpose.
    pub async fn accept_peer(&self) -> Result<IrohPeerTransport, AppError> {
        loop {
            let endpoint = self.current_endpoint()?;
            let Some(incoming) = endpoint.accept().await else {
                if self.is_closed() {
                    return Err(AppError::Cancelled(
                        "The local transport endpoint is closed".to_owned(),
                    ));
                }
                let current = self.current_endpoint()?;
                if current.is_closed() {
                    return Err(AppError::Cancelled(
                        "The local transport endpoint is closed".to_owned(),
                    ));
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
                // When forced relay is in effect globally on this endpoint generation, inbound
                // connections must also stay relayed throughout (fail-closed).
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

    /// Binds the endpoint policy to this session generation, so later capability messages cannot
    /// lift forced relay.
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
            return Err(AppError::InvalidState(
                "The local transport endpoint is closed".to_owned(),
            ));
        }
        let guard = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok((guard.endpoint.clone(), guard.relay_policy.clone()))
    }
}
