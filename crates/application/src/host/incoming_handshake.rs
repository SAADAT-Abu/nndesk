//! 被控端入站 P2P 握手流水线：防爆破预检、协议版本 v3 强门禁、挑战响应认证与首轮流协商。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::{DateTime, Utc};
use nndesk_domain::{AccessDecision, AccessMode, EndpointIdentity, PinRotationPolicy, SessionId};
use nndesk_protocol::{AuthMethod, ControlMessage, PROTOCOL_VERSION};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::{HostAuthVerifier, generate_challenge_nonce, negotiate_stream_parameters},
        display_slots::SessionVirtualDisplaySlots,
        host_orchestrator::{
            ActiveHostSession, AssistAuthMode, HostInternalState, HostSessionOrchestrator,
            HostSessionRecord,
        },
    },
    ports::{storage::clean_peer_display_name_for_os, transport::PeerTransport},
    viewer::handshake::{recv_control_with_deadline, send_control_with_deadline},
};

impl HostSessionOrchestrator {
    /// 接入一条新的入站 P2P 连接并完成全量握手、防爆破校验、v3 版本门禁、鉴权、拓扑同步与流协商。
    pub async fn handle_incoming_peer(
        &self,
        transport: Box<dyn PeerTransport>,
        now: DateTime<Utc>,
        deadline: ShutdownDeadline,
    ) -> Result<HostSessionRecord, AppError> {
        let transport: Arc<dyn PeerTransport> = Arc::from(transport);
        let peer_id = transport.remote_endpoint_id();

        let peer_lock = self.peer_handshake_mutex(&peer_id);
        let lock_budget = deadline.remaining();
        if lock_budget.is_zero() {
            let _ = transport
                .close("handshake deadline expired", deadline.as_instant())
                .await;
            return Err(AppError::Timeout("入站握手前已到达截止时间".to_owned()));
        }
        let _peer_handshake_guard = match tokio::time::timeout(lock_budget, peer_lock.lock()).await
        {
            Ok(guard) => guard,
            Err(_) => {
                let _ = transport
                    .close("handshake lock timeout", deadline.as_instant())
                    .await;
                return Err(AppError::Timeout("等待同对端并发握手互斥锁超时".to_owned()));
            }
        };

        let precheck = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            match guard.brute_force.check_allowed(&peer_id, now) {
                Ok(()) => {
                    let decision = guard.policy.evaluate_peer(&peer_id, now);
                    let methods = build_allowed_methods(&decision, &guard, now);
                    Ok((decision, methods))
                }
                Err(lockout_err) => Err(lockout_err),
            }
        };

        let (decision, methods) = match precheck {
            Ok(ok) => ok,
            Err(lockout_err) => {
                reject_and_close(
                    &transport,
                    lockout_err.to_string(),
                    "auth locked out",
                    deadline,
                )
                .await;
                return Err(AppError::Domain(lockout_err));
            }
        };

        if let AccessDecision::Denied { reason } = decision {
            reject_and_close(&transport, reason.clone(), "access denied", deadline).await;
            return Err(AppError::PermissionDenied(reason));
        }

        let hello = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::Hello(hello) => hello,
            other => {
                let _ = transport
                    .close("unexpected hello", deadline.as_instant())
                    .await;
                return Err(AppError::Transport(format!("期望 Hello，收到 {other:?}")));
            }
        };

        if hello.protocol_version != PROTOCOL_VERSION {
            let reason = format!(
                "协议版本不兼容：主机 v{PROTOCOL_VERSION}，客户端 v{}",
                hello.protocol_version
            );
            reject_and_close(&transport, reason, "version mismatch", deadline).await;
            return Err(AppError::AuthFailed("协议版本不兼容".to_owned()));
        }

        let nonce = generate_challenge_nonce();
        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthChallenge {
                nonce,
                methods: methods.clone(),
            },
            deadline,
        )
        .await?;

        let proof = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::AuthResponse(proof) => proof,
            other => {
                let _ = transport
                    .close("unexpected auth", deadline.as_instant())
                    .await;
                return Err(AppError::AuthFailed(format!(
                    "期望 AuthResponse，收到 {other:?}"
                )));
            }
        };

        let bootstrap = self.verify_and_extract_bootstrap(VerifyBootstrapInput {
            peer_id: &peer_id,
            decision: &decision,
            methods: &methods,
            nonce: &nonce,
            proof: &proof,
            requested_mode: hello.requested_mode,
            now,
        });

        if !bootstrap.verified {
            reject_and_close(
                &transport,
                "凭据错误或临时 PIN 已过期".to_owned(),
                "auth failed",
                deadline,
            )
            .await;
            return Err(AppError::AuthFailed("凭据错误或临时 PIN 已过期".to_owned()));
        }

        let granted_mode = bootstrap.granted_mode;
        let is_video_session = !hello.capabilities.supported_codecs.is_empty();

        // 在新连接鉴权通过后、采样拓扑与流协商前，先行顶替同一 `peer_endpoint` 残留的旧视频会话：
        // 同步还原旧会话持有的虚拟屏槽位并清洗缓存拓扑，随后以 200ms 有界预算关闭黑洞旧连接，
        // 彻底根治切网重连（QUIC 20s idle timeout 前）虚拟屏泄漏、旧虚拟屏拓扑污染与新握手阻塞。
        if is_video_session {
            self.supersede_same_peer_video_sessions(&peer_id, deadline)
                .await;
        }

        let (displays, host_caps, default_profile, host_os, host_name, platform_capabilities) = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            (
                guard.config.displays.clone(),
                guard.config.capabilities.clone(),
                guard.config.default_profile.clone(),
                guard.config.host_os,
                guard.config.host_name.clone(),
                guard.platform_capabilities.clone(),
            )
        };

        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthResult {
                accepted: true,
                reason: None,
                granted_mode,
            },
            deadline,
        )
        .await?;

        let mut requested_profile = default_profile;
        let mut initial_peer_capabilities_ext = None;
        for _ in 0..4 {
            match recv_control_with_deadline(&transport, deadline).await? {
                ControlMessage::PeerCapabilitiesExt {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                } => {
                    transport.configure_p2p_upgrade(feature_bits);
                    initial_peer_capabilities_ext = Some(crate::PeerCapabilitiesExtInfo {
                        feature_bits,
                        hw_encode,
                        capture_backend,
                    });
                }
                ControlMessage::UpdateProfile(profile) => {
                    profile.validate()?;
                    requested_profile = profile;
                    break;
                }
                _ => break,
            }
        }

        let negotiated = negotiate_stream_parameters(
            &requested_profile,
            &hello.capabilities,
            &host_caps,
            &displays,
        );

        send_control_with_deadline(
            &transport,
            &ControlMessage::HostInfo {
                host_os,
                host_name,
                capabilities: platform_capabilities,
            },
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::DisplayTopology(displays),
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::NegotiateStream(negotiated.clone()),
            deadline,
        )
        .await?;

        if is_video_session {
            self.supersede_same_peer_video_sessions(&peer_id, deadline)
                .await;
        }

        let mut display_slots = SessionVirtualDisplaySlots::with_primary_subscription(
            negotiated.display_id,
            requested_profile.clone(),
        );
        let client_name = clean_peer_display_name_for_os(&hello.client_name, hello.os);
        // 若用户已关闭「断开远控后保留虚拟显示器」开关但此前仍有滞留句柄，先按 `virtual_display_op_lock -> state` 锁序清理。
        let stale_retained_to_teardown = {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned");
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            if !guard.keep_virtual_displays_on_disconnect
                && !guard.retained_virtual_displays.is_empty()
            {
                std::mem::take(&mut guard.retained_virtual_displays)
            } else {
                Vec::new()
            }
        };
        if !stale_retained_to_teardown.is_empty()
            && let Some(port) = self.virtual_display_port.as_deref()
        {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned");
            for handle in &stale_retained_to_teardown {
                if !handle.token.trim().is_empty() {
                    let _ = port.restore_physical_topology(handle);
                }
            }
        }

        let mut record = HostSessionRecord {
            session_id: SessionId::new(),
            peer_endpoint: peer_id,
            client_name,
            client_os: hello.os,
            auth_method: proof.method,
            granted_mode,
            active_display_id: negotiated.display_id,
            negotiated,
            peer_capabilities: hello.capabilities,
            initial_profile: requested_profile.clone(),
            current_profile: requested_profile,
            subscribed_displays: display_slots.subscribed_displays().clone(),
            force_relay: false,
            selected_audio_output_device: None,
            selected_audio_input_device: None,
            accepted_at: now,
        };

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if is_video_session
            && granted_mode == AccessMode::FullControl
            && guard.keep_virtual_displays_on_disconnect
            && !guard.retained_virtual_displays.is_empty()
        {
            let retained = std::mem::take(&mut guard.retained_virtual_displays);
            let live_displays = guard.config.displays.clone();
            let occupied_extend_slots = guard
                .slot_registry
                .occupied_slots_excluding(record.session_id);
            let other_has_super = guard
                .slot_registry
                .has_other_session_super_screen(record.session_id);
            let other_has_any = guard
                .slot_registry
                .has_other_session_virtual_displays(record.session_id);
            let (adopted, still_retained, discarded_offline) = display_slots
                .adopt_retained_handles(
                    retained,
                    &live_displays,
                    &occupied_extend_slots,
                    other_has_super,
                    other_has_any,
                );
            if !discarded_offline.is_empty() {
                guard.discarded_retained_displays.extend(discarded_offline);
            }
            guard.retained_virtual_displays = still_retained;
            for handle in &adopted {
                let _ = display_slots
                    .subscribe_display(handle.display_id, record.current_profile.clone());
                guard
                    .slot_registry
                    .record_attached(record.session_id, handle);
            }
            record.subscribed_displays = display_slots.subscribed_displays().clone();
        }
        guard.sessions.insert(
            record.session_id,
            ActiveHostSession {
                record: record.clone(),
                transport,
                display_slots,
                prefer_hardware_codec: true,
                peer_capabilities_ext: initial_peer_capabilities_ext,
            },
        );
        Ok(record)
    }

    fn verify_and_extract_bootstrap(
        &self,
        input: VerifyBootstrapInput<'_>,
    ) -> AuthBootstrapOutcome {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let method_allowed = input.methods.contains(&input.proof.method);
        let verifier: &dyn HostAuthVerifier = self.verifier.as_ref();
        let ok = method_allowed
            && verifier.verify_proof(
                input.peer_id,
                input.nonce,
                input.proof,
                guard.temporary_pin.as_ref(),
                guard.unattended_secret.as_deref(),
                input.now,
            );
        if !ok {
            let policy_snapshot = guard.policy.clone();
            guard
                .brute_force
                .record_failure(input.peer_id, &policy_snapshot, input.now);
            AuthBootstrapOutcome {
                verified: false,
                granted_mode: AccessMode::ViewOnly,
            }
        } else {
            guard.brute_force.record_success(input.peer_id);
            if input.proof.method == AuthMethod::TemporaryPin
                && let Some(pin) = guard.temporary_pin.as_mut()
            {
                let code = pin.code().to_owned();
                let _ = pin.verify_and_consume(&code, input.now);
            }
            let max_mode = match input.decision {
                AccessDecision::TrustedDirect { granted_mode } => *granted_mode,
                AccessDecision::RequireAuthentication { max_mode, .. } => *max_mode,
                AccessDecision::Denied { .. } => AccessMode::ViewOnly,
            };
            let granted = guard
                .policy
                .resolve_granted_mode(input.requested_mode, max_mode);
            AuthBootstrapOutcome {
                verified: true,
                granted_mode: granted,
            }
        }
    }
}

struct VerifyBootstrapInput<'a> {
    peer_id: &'a EndpointIdentity,
    decision: &'a AccessDecision,
    methods: &'a [AuthMethod],
    nonce: &'a [u8; 32],
    proof: &'a nndesk_protocol::AuthProof,
    requested_mode: AccessMode,
    now: DateTime<Utc>,
}

struct AuthBootstrapOutcome {
    verified: bool,
    granted_mode: AccessMode,
}

/// 在截止时间内尽力向客户端下发可读中文拒绝原因并优雅关闭传输。
async fn reject_and_close(
    transport: &Arc<dyn PeerTransport>,
    reason: String,
    close_reason: &str,
    deadline: ShutdownDeadline,
) {
    let _ = send_control_with_deadline(
        transport,
        &ControlMessage::AuthResult {
            accepted: false,
            reason: Some(reason),
            granted_mode: AccessMode::ViewOnly,
        },
        deadline,
    )
    .await;
    let _ = transport.close(close_reason, deadline.as_instant()).await;
}

/// 根据准入决策、`AssistAuthMode` 门控与当前仍有效的凭据组装允许的鉴权方式列表。
fn build_allowed_methods(
    decision: &AccessDecision,
    state: &HostInternalState,
    now: DateTime<Utc>,
) -> Vec<AuthMethod> {
    let mut methods = Vec::new();
    if matches!(decision, AccessDecision::TrustedDirect { .. }) {
        methods.push(AuthMethod::TrustedPeerKey);
    }
    let pin_allowed = matches!(
        state.assist_auth_mode,
        AssistAuthMode::TempPinOnly | AssistAuthMode::Both
    );
    if pin_allowed
        && state
            .temporary_pin
            .as_ref()
            .is_some_and(|pin| pin.is_active(now))
    {
        methods.push(AuthMethod::TemporaryPin);
    }
    let unattended_allowed = matches!(
        state.assist_auth_mode,
        AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
    );
    if unattended_allowed && state.policy.allow_unattended && state.unattended_secret.is_some() {
        methods.push(AuthMethod::UnattendedPassword);
    }
    methods
}

/// 将领域 `PinRotationPolicy` 映射为 `(ttl_secs, single_use)` 参数对。
pub(crate) fn pin_params_for_policy(policy: PinRotationPolicy) -> (u64, bool) {
    match policy {
        PinRotationPolicy::EveryMinutes(minutes) => (
            u64::from(minutes).saturating_mul(60).clamp(60, 86_400),
            false,
        ),
        PinRotationPolicy::PerSession => (1_800, true),
        PinRotationPolicy::Disabled => (86_400, false),
    }
}
