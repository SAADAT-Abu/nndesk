//! Host inbound P2P handshake pipeline: brute-force precheck, strict protocol v3 gate,
//! challenge-response authentication and first-round stream negotiation.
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
    /// Validates the reconnect generation under the admission lock and hands over slots only after
    /// negotiation is written; standalone apps and video-free tools can never trigger display
    /// cleanup or subscriptions.
    ///
    /// Design: the empty-methods precheck runs before sending `AuthChallenge` and sends a readable
    /// refusal reason directly, so the viewer never
    /// receives an empty `methods` list; the precheck and commit stages get the baseline and latest
    /// decision times through `resolve_now`, and
    /// `verify_and_extract_bootstrap` recomputes the live policy, challenge allowlist and method
    /// allowlist under the lock, so switch changes,
    /// credential expiry or revoked permissions during the handshake window can neither bypass
    /// checks nor be miscounted as brute-force failures.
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
            return Err(AppError::Timeout(
                "The deadline was reached before the inbound handshake".to_owned(),
            ));
        }
        let _peer_handshake_guard = match tokio::time::timeout(lock_budget, peer_lock.lock()).await
        {
            Ok(guard) => guard,
            Err(_) => {
                let _ = transport
                    .close("handshake lock timeout", deadline.as_instant())
                    .await;
                return Err(AppError::Timeout(
                    "Timed out waiting for the concurrent handshake mutex with the same peer"
                        .to_owned(),
                ));
            }
        };

        let check_now = self.resolve_now(now);
        let precheck = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            match guard.brute_force.check_allowed(&peer_id, check_now) {
                Ok(()) => {
                    let decision = guard.policy.evaluate_peer(&peer_id, check_now);
                    // Untrusted peers can only use PIN/password, so the host-wide lockout refuses them up
                    // front; trusted devices skip it so an attacker's flood cannot lock the owner out.
                    let global_lock = if matches!(decision, AccessDecision::TrustedDirect { .. }) {
                        Ok(())
                    } else {
                        guard.brute_force.check_global_allowed(check_now)
                    };
                    global_lock.map(|()| {
                        let methods = build_allowed_methods(&decision, &guard, check_now);
                        let empty_methods_reason =
                            empty_auth_methods_reason(&decision, &methods, &guard);
                        (decision, methods, empty_methods_reason)
                    })
                }
                Err(lockout_err) => Err(lockout_err),
            }
        };

        let (decision, methods, empty_methods_reason) = match precheck {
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

        if let Some(reason) = empty_methods_reason {
            reject_and_close(
                &transport,
                reason.clone(),
                "no auth methods available",
                deadline,
            )
            .await;
            return Err(AppError::AuthFailed(reason));
        }

        let hello = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::Hello(hello) => hello,
            other => {
                let _ = transport
                    .close("unexpected hello", deadline.as_instant())
                    .await;
                return Err(AppError::Transport(format!(
                    "Expected Hello, got {other:?}"
                )));
            }
        };

        if hello.protocol_version != PROTOCOL_VERSION {
            let reason = format!(
                "Incompatible protocol version: host v{PROTOCOL_VERSION}, client v{}",
                hello.protocol_version
            );
            reject_and_close(&transport, reason, "version mismatch", deadline).await;
            return Err(AppError::AuthFailed(
                "Incompatible protocol version".to_owned(),
            ));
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
                    "Expected AuthResponse, got {other:?}"
                )));
            }
        };

        let verify_now = self.resolve_now(now);
        let bootstrap = self.verify_and_extract_bootstrap(VerifyBootstrapInput {
            peer_id: &peer_id,
            offered_methods: &methods,
            nonce: &nonce,
            proof: &proof,
            requested_mode: hello.requested_mode,
            now: verify_now,
        });

        let granted_mode = match bootstrap {
            AuthBootstrapOutcome::Verified { granted_mode } => granted_mode,
            AuthBootstrapOutcome::Denied { reason } => {
                reject_and_close(&transport, reason.clone(), "access denied", deadline).await;
                return Err(AppError::PermissionDenied(reason));
            }
            AuthBootstrapOutcome::Rejected { reason } => {
                reject_and_close(&transport, reason.clone(), "auth failed", deadline).await;
                return Err(AppError::AuthFailed(reason));
            }
        };
        let purpose = transport.connection_purpose();
        let standalone = purpose == ConnectionPurpose::StandaloneApp;
        let desktop_video = !standalone && !hello.capabilities.supported_codecs.is_empty();
        let interactive = standalone || desktop_video;
        if standalone && (granted_mode != AccessMode::FullControl || !(self.interactive_desktop)())
        {
            let reason =
                "Separate apps require full control permission and an unlocked interactive desktop"
                    .to_owned();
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
                    let reason =
                        "Invalid or duplicate reconnect claim or negotiation message".to_owned();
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
                    .map_err(|_| {
                        AppError::Timeout(
                            "Timed out waiting for interactive desktop admission".into(),
                        )
                    })?,
            )
        } else {
            None
        };
        if standalone && !(self.interactive_desktop)() {
            let reason = "The interactive desktop is locked or disconnected".to_owned();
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
            current_profile: requested_profile.clone(),
            last_committed_profile: requested_profile.clone(),
            last_committed_effective_fallback: None,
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
            media_revision: 0,
            rollback_snapshot: None,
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

    /// Performs the final credential verification and permission decision under the lock, guarding
    /// against privilege escalation from policy or auth mode hot switches during the handshake
    /// window.
    ///
    /// Design: the `self.state` lock is not held between the precheck and receiving `AuthResponse`,
    /// during which the host may turn off inbound assistance,
    /// revoke trust, switch `assist_auth_mode` or let the temporary PIN expire; so before
    /// verifying, `live_decision` and `live_methods` are recomputed from `input.now`,
    /// and the chosen method must also have been present in the original challenge's
    /// `offered_methods`.
    /// Trade-off: `!method_in_challenge` is treated as an illegal submission and counted as a
    /// brute-force failure; if `method_in_challenge` but
    /// `!method_still_allowed`, or `live_decision` has become `Denied`, it is refused as a
    /// policy/credential revocation within the window and
    /// not counted as a brute-force failure, so normal users are not locked out when the host flips
    /// a switch or the PIN expires at that moment.
    fn verify_and_extract_bootstrap(
        &self,
        input: VerifyBootstrapInput<'_>,
    ) -> AuthBootstrapOutcome {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let live_decision = guard.policy.evaluate_peer(input.peer_id, input.now);
        if let AccessDecision::Denied { reason } = live_decision {
            return AuthBootstrapOutcome::Denied { reason };
        }
        let live_methods = build_allowed_methods(&live_decision, &guard, input.now);
        let method_in_challenge = input.offered_methods.contains(&input.proof.method);
        let method_still_allowed = live_methods.contains(&input.proof.method);
        if !method_in_challenge {
            let policy_snapshot = guard.policy.clone();
            guard
                .brute_force
                .record_failure(input.peer_id, &policy_snapshot, input.now);
            return AuthBootstrapOutcome::Rejected {
                reason: "The host has not enabled the selected authentication method".to_owned(),
            };
        }
        if !method_still_allowed {
            let reason = empty_auth_methods_reason(&live_decision, &live_methods, &guard)
                .unwrap_or_else(|| "The selected authentication method was turned off by the host or is currently unavailable".to_owned());
            return AuthBootstrapOutcome::Rejected { reason };
        }

        // Re-check the host-wide lockout under the state lock: handshakes from different identities run in
        // parallel (the per-peer mutex does not serialize them), so a precheck alone would let a burst of
        // concurrent guesses through. Refusals here are not counted as new failures.
        let credential_method = input.proof.method != AuthMethod::TrustedPeerKey;
        if credential_method
            && let Err(lockout_err) = guard.brute_force.check_global_allowed(input.now)
        {
            return AuthBootstrapOutcome::Rejected {
                reason: lockout_err.to_string(),
            };
        }

        let verifier: &dyn HostAuthVerifier = self.verifier.as_ref();
        let unattended_secret = guard.unattended_secret.as_deref().filter(|s| !s.is_empty());
        let ok = verifier.verify_proof(
            input.peer_id,
            input.nonce,
            input.proof,
            guard.temporary_pin.as_ref(),
            unattended_secret,
            input.now,
        );
        if !ok {
            let policy_snapshot = guard.policy.clone();
            guard
                .brute_force
                .record_failure(input.peer_id, &policy_snapshot, input.now);
            AuthBootstrapOutcome::Rejected {
                reason: "Wrong credentials or the temporary PIN has expired".to_owned(),
            }
        } else {
            guard.brute_force.record_success(input.peer_id);
            if credential_method {
                guard.brute_force.record_global_success();
            }
            if input.proof.method == AuthMethod::TemporaryPin
                && let Some(pin) = guard.temporary_pin.as_mut()
            {
                let code = pin.code().to_owned();
                let _ = pin.verify_and_consume(&code, input.now);
            }
            let max_mode = match live_decision {
                AccessDecision::TrustedDirect { granted_mode } => granted_mode,
                AccessDecision::RequireAuthentication { max_mode, .. } => max_mode,
                AccessDecision::Denied { .. } => AccessMode::ViewOnly,
            };
            let granted = guard
                .policy
                .resolve_granted_mode(input.requested_mode, max_mode);
            AuthBootstrapOutcome::Verified {
                granted_mode: granted,
            }
        }
    }
}

struct VerifyBootstrapInput<'a> {
    peer_id: &'a EndpointIdentity,
    offered_methods: &'a [AuthMethod],
    nonce: &'a [u8; 32],
    proof: &'a nndesk_protocol::AuthProof,
    requested_mode: AccessMode,
    now: DateTime<Utc>,
}

enum AuthBootstrapOutcome {
    Verified { granted_mode: AccessMode },
    Denied { reason: String },
    Rejected { reason: String },
}

/// Makes a best effort to send the client a readable refusal reason within the deadline, then
/// closes the transport gracefully.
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

/// Builds the list of allowed authentication methods from the admission decision, the
/// `AssistAuthMode` gate and credentials still valid now.
///
/// Design: when external remote assistance is off (`!state.policy.allow_incoming`) and the peer is
/// a trusted device, only
/// `TrustedPeerKey` is offered, preventing a temporary PIN or unattended password bypass from
/// mixing in; unattended access is gated solely by `assist_auth_mode`
/// and a non-empty `unattended_secret`, removing the dependency on a redundant boolean.
fn build_allowed_methods(
    decision: &AccessDecision,
    state: &HostInternalState,
    now: DateTime<Utc>,
) -> Vec<AuthMethod> {
    if matches!(decision, AccessDecision::Denied { .. }) {
        return Vec::new();
    }
    let mut methods = Vec::new();
    if matches!(decision, AccessDecision::TrustedDirect { .. }) {
        methods.push(AuthMethod::TrustedPeerKey);
        if !state.policy.allow_incoming {
            return methods;
        }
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
    if unattended_allowed
        && state
            .unattended_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    {
        methods.push(AuthMethod::UnattendedPassword);
    }
    methods
}

/// Produces a clear refusal reason when external authentication is required but the list of
/// available methods is empty, so an empty `AuthChallenge` is never sent.
///
/// Design: distinguishes "only unattended password access, but no password set yet" from "no
/// external verification method is currently available", so the viewer
/// can show the user an actionable hint directly instead of a generic error after receiving an
/// empty method list.
/// Constraint: returns `Some(reason)` only when `decision` is `RequireAuthentication` and `methods`
/// is empty.
fn empty_auth_methods_reason(
    decision: &AccessDecision,
    methods: &[AuthMethod],
    state: &HostInternalState,
) -> Option<String> {
    if !matches!(decision, AccessDecision::RequireAuthentication { .. }) || !methods.is_empty() {
        return None;
    }
    let reason = if state.assist_auth_mode == AssistAuthMode::UnattendedOnly
        && state
            .unattended_secret
            .as_ref()
            .is_none_or(|s| s.is_empty())
    {
        "The host only accepts the unattended password, but no unattended password has been set"
    } else {
        "The host currently has no available external verification method"
    };
    Some(reason.to_owned())
}

/// Maps the domain `PinRotationPolicy` to a `(ttl_secs, single_use)` parameter pair.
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
