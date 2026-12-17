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
    ports::{
        storage::clean_peer_display_name_for_os,
        transport::{ConnectionPurpose, PeerTransport},
    },
    viewer::handshake::{recv_control_with_deadline, send_control_with_deadline},
};

impl HostSessionOrchestrator {
    /// 在准入锁内校验重连代次，协商写完才交接槽位；单应用和免视频工具都不能触发屏幕清理或订阅。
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
        let purpose = transport.connection_purpose();
        let standalone = purpose == ConnectionPurpose::StandaloneApp;
        let desktop_video = !standalone && !hello.capabilities.supported_codecs.is_empty();
        let interactive = standalone || desktop_video;
        if standalone && (granted_mode != AccessMode::FullControl || !(self.interactive_desktop)())
        {
            let reason = "独立应用需要完全控制权限和已解锁的交互桌面".to_owned();
            reject_and_close(&transport, reason.clone(), "app unavailable", deadline).await;
            return Err(AppError::PermissionDenied(reason));
        }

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

        let mut claim = None;
        let mut initial_peer_capabilities_ext = None;
        let requested_profile = loop {
            match recv_control_with_deadline(&transport, deadline).await? {
                ControlMessage::SessionReconnectClaim {
                    logical_session_id,
                    session_generation,
                } if interactive
                    && claim.is_none()
                    && !logical_session_id.is_nil()
                    && session_generation > 0 =>
                {
                    claim = Some((logical_session_id, session_generation));
                }
                ControlMessage::PeerCapabilitiesExt {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                } if initial_peer_capabilities_ext.is_none() => {
                    if !standalone {
                        transport.configure_p2p_upgrade(feature_bits);
                    }
                    initial_peer_capabilities_ext = Some(crate::PeerCapabilitiesExtInfo {
                        feature_bits,
                        hw_encode,
                        capture_backend,
                    });
                }
                ControlMessage::UpdateProfile(profile) => {
                    profile.validate()?;
                    break profile;
                }
                _ => {
                    let reason = "无效或重复的重连声明或协商消息".to_owned();
                    reject_and_close(&transport, reason.clone(), "invalid negotiation", deadline)
                        .await;
                    return Err(AppError::AuthFailed(reason));
                }
            }
        };

        let admission = if interactive {
            Some(
                tokio::time::timeout(deadline.remaining(), self.admission.lock())
                    .await
                    .map_err(|_| AppError::Timeout("等待交互桌面准入超时".into()))?,
            )
        } else {
            None
        };
        if standalone && !(self.interactive_desktop)() {
            let reason = "交互桌面已锁定或断开".to_owned();
            reject_and_close(&transport, reason.clone(), "desktop locked", deadline).await;
            return Err(AppError::PermissionDenied(reason));
        }
        let replaced = if interactive {
            match self.check_slot_owner(&peer_id, purpose, claim) {
                Ok(owner) => owner,
                Err(err) => {
                    reject_and_close(&transport, err.to_string(), "session conflict", deadline)
                        .await;
                    return Err(err);
                }
            }
        } else {
            None
        };
        if desktop_video {
            self.cleanup_retained_virtual_displays_if_disabled();
        }
        let (displays, host_caps, host_os, host_name, platform_capabilities) = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            let displays = if standalone {
                Vec::new()
            } else {
                guard.displays_for_admission(replaced)
            };
            (
                displays,
                guard.config.capabilities.clone(),
                guard.config.host_os,
                guard.config.host_name.clone(),
                guard.platform_capabilities.clone(),
            )
        };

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
        if !standalone {
            send_control_with_deadline(
                &transport,
                &ControlMessage::DisplayTopology(displays),
                deadline,
            )
            .await?;
        }
        send_control_with_deadline(
            &transport,
            &ControlMessage::NegotiateStream(negotiated.clone()),
            deadline,
        )
        .await?;

        let display_slots = if desktop_video {
            SessionVirtualDisplaySlots::with_primary_subscription(
                negotiated.display_id,
                requested_profile.clone(),
            )
        } else {
            SessionVirtualDisplaySlots::default()
        };
        let session_id = SessionId::new();
        let (logical_session_id, session_generation) = claim.unwrap_or((session_id.0, 1));
        let client_name = clean_peer_display_name_for_os(&hello.client_name, hello.os);
        let record = HostSessionRecord {
            session_id,
            logical_session_id,
            session_generation,
            connection_purpose: purpose,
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

        let incoming = ActiveHostSession {
            record,
            transport: Arc::clone(&transport),
            display_slots,
            prefer_hardware_codec: true,
            peer_capabilities_ext: initial_peer_capabilities_ext,
            effective_fallback: None,
        };
        let (record, stale) = match self.commit_admission(replaced, incoming) {
            Ok(committed) => committed,
            Err(err) => {
                let _ = transport
                    .close("display recovery failed", deadline.as_instant())
                    .await;
                return Err(err);
            }
        };
        drop(admission);
        if let Some(stale) = stale {
            Self::retire_superseded(stale, deadline).await;
        }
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
