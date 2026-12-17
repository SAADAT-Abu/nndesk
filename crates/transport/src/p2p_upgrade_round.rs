//! 每轮协商独占临时证书、探测端口与信令收件箱。
//! Traversal V2 在双方提交实际打洞套接字的新鲜 NAT 观测后才提交计划，旧协议保留 Offer/Answer 兼容。
//! @author kongweiguang

use crate::{
    control_plane::{CONTROL_STREAM_PRIORITY, STREAM_TAG_CONTROL},
    multiplexer_sidecar::SidecarMux,
    oob_punch_engine::{OobPunchConfig, bind_punch_sockets, execute_oob_punch},
    oob_quic_sidecar::{
        DirectQuicSidecar, EphemeralSidecarIdentity, generate_ephemeral_sidecar_identity,
        sidecar_transport_config,
    },
    stun::{StunTopologyProbe, probe_preferred_routes},
};
use nndesk_application::AppError;
use nndesk_domain::{
    NatProfile, PortAllocation, PunchRole, TraversalPlan, TraversalStrategy, plan_traversal,
    predicted_ports_for_peer,
};
use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, FEAT_TRAVERSAL_V2, P2pUpgradeMessage as Signal, PunchMode,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc};

pub(crate) struct RoundContext {
    pub local: String,
    pub remote: String,
    pub endpoint: Arc<std::sync::RwLock<crate::endpoint::ActiveEndpointState>>,
    pub remote_nat: std::sync::Mutex<(nndesk_domain::NatTopologyKind, Option<i32>)>,
    pub loopback: bool,
}

/// 一轮升级请求的协商元数据，集中传递轮次、失败档位、对端能力与受邀消息。
pub(crate) struct EstablishParams {
    pub id: u64,
    pub failures: usize,
    pub remote_features: u64,
    pub offer: Option<Signal>,
}

struct RoundEnvironment {
    ips: Vec<IpAddr>,
    excluded: std::collections::HashSet<IpAddr>,
    stun: Vec<SocketAddr>,
    cached: StunTopologyProbe,
}

struct ObservedSocket {
    probe: StunTopologyProbe,
    profile: NatProfile,
    v2_candidates: Vec<String>,
    legacy_candidates: Vec<String>,
    ipv6_socket: Option<UdpSocket>,
}

/// 只为实际绑定的 IPv6 地址预留位置，纯 IPv4 轮次仍可用满线缆预算。
fn append_ipv6(candidates: &mut Vec<String>, ips: &[IpAddr], port: u16) {
    let ipv6: Vec<_> = ips
        .iter()
        .filter(|ip| ip.is_ipv6())
        .map(|ip| SocketAddr::new(*ip, port).to_string())
        .collect();
    let limit = nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES;
    candidates.truncate(limit - ipv6.len().min(2));
    candidates.extend(ipv6);
    candidates.truncate(limit);
}

/// 始终通过原会话传递证书指纹与切换标记。
pub(crate) async fn signal(mux: &SidecarMux, msg: Signal) -> Result<(), AppError> {
    mux.writer
        .write(ControlMessage::P2pUpgradeSignal(msg))
        .await
}

/// 所有阶段按随机轮号匹配，过期答复不能推动当前状态机。
pub(crate) fn nonce(msg: &Signal) -> u64 {
    match *msg {
        Signal::Offer { session_nonce, .. }
        | Signal::Answer { session_nonce, .. }
        | Signal::Ready { session_nonce }
        | Signal::DirectSwitchReady { session_nonce, .. }
        | Signal::Abort { session_nonce, .. }
        | Signal::ControlReceipt { session_nonce, .. }
        | Signal::ResumePrimary { session_nonce, .. }
        | Signal::TraversalV2Offer { session_nonce, .. }
        | Signal::TraversalV2Answer { session_nonce, .. }
        | Signal::TraversalV2Plan { session_nonce, .. }
        | Signal::TraversalV2Ready { session_nonce } => session_nonce,
    }
}

/// 单阶段有界等待，同轮 Abort 立即解除占用。
pub(crate) async fn receive(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<Signal, AppError> {
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(msg) = rx.recv().await {
            if nonce(&msg) == id {
                return match msg {
                    Signal::Abort { reason, .. } => Err(AppError::Transport(reason)),
                    other => Ok(other),
                };
            }
        }
        Err(AppError::Cancelled("信令泵已关闭".into()))
    })
    .await
    .map_err(|_| AppError::Timeout("等待升级信令".into()))?
}

fn strategy_to_mode(strategy: TraversalStrategy) -> PunchMode {
    match strategy {
        TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
            PunchMode::ConeDirect
        }
        TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable => {
            PunchMode::LinearStride
        }
        TraversalStrategy::AsymmetricBirthday => PunchMode::BirthdaySpray,
    }
}

/// 计算本轮额外绑定的打洞套接字数量（不含首个主套接字）。
///
/// 设计约束：
/// - 困难端按计划预算扩容；
/// - 双侧可预测额外需要一条备用 IPv4 套接字隔离直连候选/挑战，保护预测映射序号；
/// - 旧协议（无 V2 计划）只排单套接字猜测，不得预绑 `BirthdaySpray` 整套池（审计 P1-05）。
pub(crate) fn desired_extra_sockets(plan: Option<&TraversalPlan>, role: PunchRole) -> usize {
    let Some(plan) = plan else {
        return 0;
    };
    let difficult_extra = if role == PunchRole::Difficult
        && matches!(
            plan.strategy,
            TraversalStrategy::AsymmetricBirthday | TraversalStrategy::PredictableStride
        ) {
        usize::from(plan.difficult_socket_count).saturating_sub(1)
    } else {
        0
    };
    let prediction_aux = usize::from(matches!(plan.strategy, TraversalStrategy::DualPredictable));
    difficult_extra + prediction_aux
}

impl RoundContext {
    /// 端点缓存和中继端口来自同一代配置，网卡枚举与异步探测都在解锁后执行。
    fn environment(&self) -> RoundEnvironment {
        let (endpoint, stun, cached) = {
            let state = self.endpoint.read().unwrap();
            (
                state.endpoint.clone(),
                state.relay_hint.stun_addrs.clone(),
                state.stun.snapshot(),
            )
        };
        let excluded = crate::net_env::detect_local_tun_ips();
        let ips = crate::net_env::sanitize_direct_socket_addrs_excluding(
            endpoint.addr().ip_addrs().copied(),
            &excluded,
        )
        .into_iter()
        .map(|addr| addr.ip())
        .collect();
        RoundEnvironment {
            ips,
            excluded,
            stun,
            cached,
        }
    }

    /// 在同一个实际打洞套接字上执行新鲜 STUN 观测并生成 V2 档案与候选列表。
    async fn observe(
        &self,
        socket: &UdpSocket,
        env: &RoundEnvironment,
    ) -> Result<ObservedSocket, AppError> {
        let probe = if self.loopback {
            StunTopologyProbe::default()
        } else {
            probe_preferred_routes(socket, &env.stun).await
        };
        let port = socket
            .local_addr()
            .map_err(|err| AppError::Transport(err.to_string()))?
            .port();
        let mut profile = probe.to_nat_profile();
        let mut v2_addrs: Vec<SocketAddr> = Vec::new();
        for obs in &probe.observations {
            if !v2_addrs.contains(&obs.mapped_addr) {
                v2_addrs.push(obs.mapped_addr);
            }
        }
        if let Some(external) = probe.external_addr
            && !v2_addrs.contains(&external)
        {
            v2_addrs.push(external);
        }
        if self.loopback {
            v2_addrs.push(SocketAddr::from(([127, 0, 0, 1], port)));
        }
        for ip in &env.ips {
            if ip.is_ipv4() && (!ip.is_loopback() || self.loopback) && !env.excluded.contains(ip) {
                let addr = SocketAddr::new(*ip, port);
                if !v2_addrs.contains(&addr) {
                    v2_addrs.push(addr);
                }
            }
        }

        let mut legacy_addrs = probe.initial_candidate_addrs();
        legacy_addrs.extend(v2_addrs.iter().copied());
        if probe.topology == crate::stun::StunNatTopology::Unknown {
            // 旧协议兼容：仅用于 V1 候选提示，不把缓存映射写入新 V2 档案候选。
            legacy_addrs.extend(
                env.cached
                    .predicted_external_addrs()
                    .into_iter()
                    .filter(|addr| !addr.ip().is_unspecified()),
            );
        }

        let mut ipv6_socket = None;
        let has_ipv6 = !self.loopback && env.ips.iter().any(IpAddr::is_ipv6);
        let mut v2_candidates: Vec<String> = v2_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        let mut legacy_candidates: Vec<String> = legacy_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        if has_ipv6 {
            match bind_punch_sockets(PunchMode::ConeDirect, 1, true).await {
                Ok(mut v6) => {
                    let v6_socket = v6.remove(0);
                    let v6_port = v6_socket
                        .local_addr()
                        .map_err(|err| AppError::Transport(err.to_string()))?
                        .port();
                    append_ipv6(&mut v2_candidates, &env.ips, v6_port);
                    append_ipv6(&mut legacy_candidates, &env.ips, v6_port);
                    profile.ipv6_udp_reachable = true;
                    ipv6_socket = Some(v6_socket);
                }
                Err(err) => tracing::debug!(%err, "IPv6 候选不可用，沿用本轮 IPv4 映射"),
            }
        }
        v2_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        legacy_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        Ok(ObservedSocket {
            probe,
            profile,
            v2_candidates,
            legacy_candidates,
            ipv6_socket,
        })
    }

    /// 按计划角色组成套接字集合：稳定端仅保留单 IPv4 套接字，困难端按预算扩容并优雅降级。
    async fn allocate_sockets(
        &self,
        primary: UdpSocket,
        ipv6: Option<UdpSocket>,
        plan: Option<&TraversalPlan>,
        role: PunchRole,
        legacy_mode: Option<PunchMode>,
    ) -> Result<Vec<UdpSocket>, AppError> {
        let mut sockets = vec![primary];
        // 旧协议不管 `PunchMode` 如何都只使用第一个 IPv4 套接字。
        let _ = legacy_mode;
        let desired_extra = desired_extra_sockets(plan, role);
        if desired_extra > 0 {
            let count = desired_extra.min(127);
            match bind_punch_sockets(PunchMode::BirthdaySpray, count, false).await {
                Ok(pool) => sockets.extend(pool),
                Err(err) => tracing::warn!(%err, "额外打洞套接字绑定失败，按已绑定套接字降级继续"),
            }
        }
        if let Some(ipv6) = ipv6 {
            sockets.push(ipv6);
        }
        Ok(sockets)
    }

    /// 证书指纹仅来自已认证主流，QUIC 接管同一个胜出的 UDP 端口。
    pub(crate) async fn establish(
        &self,
        mux: &SidecarMux,
        rx: &mut mpsc::Receiver<Signal>,
        params: EstablishParams,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        let EstablishParams {
            id,
            failures,
            remote_features,
            offer,
        } = params;
        let initiator = offer.is_none();
        let env = self.environment();
        let primary = bind_punch_sockets(PunchMode::ConeDirect, 1, false)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Transport("无法绑定 IPv4 打洞套接字".into()))?;
        let mut observed = self.observe(&primary, &env).await?;
        let identity = generate_ephemeral_sidecar_identity()?;
        let peer_v2 =
            remote_features & FEAT_TRAVERSAL_V2 != 0 && remote_features & FEAT_OOB_P2P_UPGRADE != 0;
        let use_v2 = match &offer {
            Some(Signal::TraversalV2Offer { .. }) => true,
            Some(_) => false,
            None => peer_v2,
        };

        if use_v2 {
            if initiator {
                signal(
                    mux,
                    Signal::TraversalV2Offer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile.clone(),
                        direct_candidates: observed.v2_candidates.clone(),
                    },
                )
                .await?;
                let answer = receive(rx, id).await?;
                let Signal::TraversalV2Answer {
                    cert_sha256: pin,
                    profile: mut remote_profile,
                    direct_candidates,
                    ..
                } = answer
                else {
                    return Err(AppError::InvalidState("升级 V2 应答阶段不匹配".into()));
                };
                remote_profile.sanitize();
                let plan = plan_traversal(
                    &observed.profile,
                    &remote_profile,
                    failures.min(u32::MAX as usize) as u32,
                );
                plan.validate()
                    .map_err(|reason| AppError::InvalidState(format!("本端计划无效：{reason}")))?;
                signal(
                    mux,
                    Signal::TraversalV2Plan {
                        session_nonce: id,
                        plan: plan.clone(),
                    },
                )
                .await?;
                if !matches!(receive(rx, id).await?, Signal::TraversalV2Ready { .. }) {
                    return Err(AppError::InvalidState("缺少 V2 就绪确认".into()));
                }
                let role = plan.role_for(true);
                let mode = strategy_to_mode(plan.strategy);
                let sockets = self
                    .allocate_sockets(
                        primary,
                        observed.ipv6_socket.take(),
                        Some(&plan),
                        role,
                        None,
                    )
                    .await?;
                return self
                    .run_punch(
                        mux,
                        id,
                        identity,
                        pin,
                        remote_profile,
                        direct_candidates,
                        Some(plan),
                        role,
                        mode,
                        None,
                        sockets,
                        true,
                        handshaking,
                    )
                    .await;
            }
            let Some(Signal::TraversalV2Offer {
                cert_sha256: pin,
                profile: mut remote_profile,
                direct_candidates,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少 V2 发起观测".into()));
            };
            remote_profile.sanitize();
            signal(
                mux,
                Signal::TraversalV2Answer {
                    session_nonce: id,
                    cert_sha256: identity.cert_sha256,
                    profile: observed.profile.clone(),
                    direct_candidates: observed.v2_candidates.clone(),
                },
            )
            .await?;
            let plan = match receive(rx, id).await? {
                Signal::TraversalV2Plan { plan, .. } => plan,
                _ => return Err(AppError::InvalidState("缺少 V2 计划".into())),
            };
            plan.validate()
                .map_err(|reason| AppError::InvalidState(format!("对端计划无效：{reason}")))?;
            let expected = plan_traversal(&remote_profile, &observed.profile, 0);
            if plan.strategy != expected.strategy
                || plan.initiator_role != expected.initiator_role
                || plan.responder_role != expected.responder_role
            {
                return Err(AppError::InvalidState("对端计划与双方观测不匹配".into()));
            }
            let role = plan.role_for(false);
            let mode = strategy_to_mode(plan.strategy);
            let sockets = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    Some(&plan),
                    role,
                    None,
                )
                .await?;
            signal(mux, Signal::TraversalV2Ready { session_nonce: id }).await?;
            return self
                .run_punch(
                    mux,
                    id,
                    identity,
                    pin,
                    remote_profile,
                    direct_candidates,
                    Some(plan),
                    role,
                    mode,
                    None,
                    sockets,
                    false,
                    handshaking,
                )
                .await;
        }

        // 旧协议 FEAT_OOB_P2P_UPGRADE 兼容路径：Offer/Answer 内联模式，不支持 V2 计划交换。
        if initiator {
            let (remote_nat, remote_stride) = *self.remote_nat.lock().unwrap();
            let mode = crate::oob_punch_wire::round_punch_mode(
                &observed.probe,
                remote_nat,
                remote_stride,
                failures,
            );
            signal(
                mux,
                Signal::Offer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
            )
            .await?;
            let answer = receive(rx, id).await?;
            let Signal::Answer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode,
                nat_kind,
                ..
            } = answer
            else {
                return Err(AppError::InvalidState("升级应答阶段不匹配".into()));
            };
            if punch_mode != mode {
                return Err(AppError::InvalidState("升级应答模式不匹配".into()));
            }
            *self.remote_nat.lock().unwrap() = (nat_kind, port_stride);
            signal(mux, Signal::Ready { session_nonce: id }).await?;
            let sockets = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                )
                .await?;
            self.run_punch(
                mux,
                id,
                identity,
                pin,
                NatProfile::default(),
                direct_candidates,
                None,
                PunchRole::Stable,
                mode,
                port_stride,
                sockets,
                true,
                handshaking,
            )
            .await
        } else {
            let Some(Signal::Offer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode: mode,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少升级发起消息".into()));
            };
            signal(
                mux,
                Signal::Answer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
            )
            .await?;
            if !matches!(receive(rx, id).await?, Signal::Ready { .. }) {
                return Err(AppError::InvalidState("缺少探测同步标记".into()));
            }
            let sockets = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                )
                .await?;
            self.run_punch(
                mux,
                id,
                identity,
                pin,
                NatProfile::default(),
                direct_candidates,
                None,
                PunchRole::Stable,
                mode,
                port_stride,
                sockets,
                false,
                handshaking,
            )
            .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_punch(
        &self,
        mux: &SidecarMux,
        id: u64,
        identity: EphemeralSidecarIdentity,
        pin: [u8; 32],
        remote_profile: NatProfile,
        remote_candidates: Vec<String>,
        plan: Option<TraversalPlan>,
        own_role: PunchRole,
        mode: PunchMode,
        legacy_remote_stride: Option<i32>,
        sockets: Vec<UdpSocket>,
        initiator: bool,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        // 双侧可预测必须使用零邻居容差：每步只发送一个中心端口，才能与对端预测序号严格对齐；
        // 稳定端向困难端预测时保留 ±2 容差以吸收分配器抖动。
        let neighbor_tolerance = if matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::DualPredictable)
        ) {
            0
        } else {
            2
        };
        let predicted_ports = predicted_ports_for_peer(&remote_profile, 64, neighbor_tolerance);
        let remote_public_ipv4 = remote_profile.public_ipv4_ips();
        let plan_stride = matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable)
        )
        .then_some(remote_profile.allocation)
        .and_then(|allocation| match allocation {
            PortAllocation::Sequential { stride, .. } if stride != 0 => Some(stride),
            _ => None,
        });
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote_candidates
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: plan_stride.or(legacy_remote_stride),
            timeout: plan
                .as_ref()
                .map(|plan| Duration::from_millis(u64::from(plan.duration_ms)))
                .unwrap_or(Duration::from_secs(3)),
            birthday_socket_count: 128,
            max_packets_per_sec: plan
                .as_ref()
                .map(|plan| u32::from(plan.max_packets_per_sec))
                .unwrap_or(80),
            enable_low_ttl_prewarm: false,
            plan,
            role: Some(own_role),
            remote_predicted_ports: predicted_ports,
            remote_public_ipv4,
            allow_loopback: self.loopback,
        };
        let punched = execute_oob_punch(sockets, config, mux.cancel.child_token()).await?;
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }
}

#[cfg(test)]
#[path = "../tests/unit/round_environment.rs"]
mod tests;

/// 在已认证直连流上交换路由标签与回声，以实际应用往返作为切换前置条件。
async fn control_stream(
    conn: &noq::Connection,
    initiator: bool,
) -> Result<(noq::SendStream, noq::RecvStream), AppError> {
    let (mut send, mut recv) = if initiator {
        conn.open_bi().await
    } else {
        conn.accept_bi().await
    }
    .map_err(|err| AppError::Transport(err.to_string()))?;
    send.set_priority(CONTROL_STREAM_PRIORITY)
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if initiator {
        send.write_all(&[STREAM_TAG_CONTROL])
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    let mut tag = [255];
    recv.read_exact(&mut tag)
        .await
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if tag != [STREAM_TAG_CONTROL] {
        return Err(AppError::Transport("直连控制标签错误".into()));
    }
    if !initiator {
        send.write_all(&tag)
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    Ok((send, recv))
}
