//! Regression tests for the host-wide brute-force lockout: rotating peer identities must not
//! bypass the PIN guess limit, and trusted devices must stay reachable during an attack.
//!
//! @author kongweiguang

mod support;

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier, DisplayDescriptor,
    HostSessionConfig, HostSessionOrchestrator, HostSessionRecord, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{PeerAddress, TransportEndpoint},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, DomainErrorCode, EndpointIdentity,
    GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT, GLOBAL_BASE_LOCKOUT_SECS, StreamProfile, TrustRecord,
};
use support::MemoryEndpoint;

/// Builds a valid endpoint identity from a short tag.
fn peer_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_glock_{tag}_0123456789")).expect("valid endpoint")
}

/// Builds a host orchestrator with one physical display and the given policy.
fn build_host(policy: AccessPolicy) -> Arc<HostSessionOrchestrator> {
    Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "host-box".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor {
                    id: 0,
                    name: "Display 1".to_owned(),
                    model_name: None,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    x: 0,
                    y: 0,
                    is_primary: true,
                    is_virtual: false,
                    scale_percent: 100,
                    dpi_scale_percent: 100,
                }],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    )
}

/// Runs one full handshake from a brand-new viewer identity, returning both sides' results.
///
/// Design: every call creates its own endpoint pair, which is exactly what an attacker does by
/// generating a new key per attempt to dodge the per-peer lockout.
async fn attempt(
    host: &Arc<HostSessionOrchestrator>,
    viewer_tag: &str,
    method: AuthMethod,
    credential: Vec<u8>,
    now: DateTime<Utc>,
) -> (Result<(), AppError>, Result<HostSessionRecord, AppError>) {
    let viewer_id = peer_id(viewer_tag);
    let host_id = peer_id("target");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_clone = Arc::clone(host);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let viewer_res = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: method,
                credential,
                capabilities: CodecCapabilities::baseline(),
                client_name: "Viewer".to_owned(),
                client_os: DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .map(|_| ());
    let host_res = host_task.await.expect("host task");
    (viewer_res, host_res)
}

/// Asserts that the host refused the attempt with the lockout error.
fn assert_locked_out(host_res: &Result<HostSessionRecord, AppError>) {
    match host_res {
        Err(AppError::Domain(err)) => assert_eq!(err.code(), DomainErrorCode::AuthLockedOut),
        other => panic!("expected host-wide AuthLockedOut, got {other:?}"),
    }
}

#[tokio::test]
async fn rotating_peer_identities_cannot_bypass_host_wide_pin_lockout() {
    let owner_device = peer_id("owner");
    let t0 = Utc::now();
    let mut policy = AccessPolicy::default();
    policy.upsert_trust(TrustRecord {
        peer_endpoint: owner_device.clone(),
        display_name: "Owner laptop".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: t0,
        expires_at: None,
        revoked: false,
    });
    let host = build_host(policy);
    let pin = host
        .rotate_temporary_pin([9, 1, 8, 2, 7, 3, 6, 4], t0, 3_600, false)
        .expect("pin");

    // Each wrong guess comes from a fresh identity, so the per-peer limit (3) never trips.
    for i in 0..GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT {
        let (_, host_res) = attempt(
            &host,
            &format!("rotating{i}"),
            AuthMethod::TemporaryPin,
            b"000000-wrong".to_vec(),
            t0 + ChronoDuration::seconds(i64::from(i)),
        )
        .await;
        assert!(
            matches!(host_res, Err(AppError::AuthFailed(_))),
            "attempt {i} should be a plain auth failure, got {host_res:?}"
        );
    }

    // The next fresh identity is refused even with the correct PIN: the host-wide lockout is active.
    let locked_at = t0 + ChronoDuration::seconds(i64::from(GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT));
    let (viewer_res, host_res) = attempt(
        &host,
        "rotating-final",
        AuthMethod::TemporaryPin,
        pin.code().as_bytes().to_vec(),
        locked_at,
    )
    .await;
    assert!(viewer_res.is_err(), "viewer must not connect while locked");
    assert_locked_out(&host_res);

    // The owner's trusted device is exempt, so an attacker's flood cannot lock the owner out.
    let (viewer_res, host_res) = attempt(
        &host,
        "owner",
        AuthMethod::TrustedPeerKey,
        b"trusted-peer".to_vec(),
        locked_at,
    )
    .await;
    viewer_res.expect("trusted device connects during the host-wide lockout");
    let owner_record = host_res.expect("trusted device admitted");
    assert_eq!(owner_record.peer_endpoint, owner_device);

    // Once the lockout expires, the correct PIN works again and the global counter resets.
    let after_lockout = locked_at + ChronoDuration::seconds(GLOBAL_BASE_LOCKOUT_SECS as i64 + 1);
    let (viewer_res, host_res) = attempt(
        &host,
        "legit-helper",
        AuthMethod::TemporaryPin,
        pin.code().as_bytes().to_vec(),
        after_lockout,
    )
    .await;
    viewer_res.expect("correct PIN connects after the lockout expires");
    host_res.expect("helper admitted after the lockout expires");

    host.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await
        .expect("shutdown");
}
