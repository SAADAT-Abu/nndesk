//! Wave 0 application-layer contract loop tests: verifies the `AssistAuthMode` authentication gate,
//! `HostInfo` handshake passthrough,
//! H.264 profile negotiation and object safety of the cross-platform system ports.
//!
//! @author kongweiguang

#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::{Duration as ChronoDuration, Utc};
use nndesk_application::{
    AppError, AssistAuthMode, AuthMethod, AuthProof, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, HostPlatformCapabilities, HostSessionConfig,
    HostSessionOrchestrator, PROTOCOL_VERSION, RemotePowerAction, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator, compute_auth_proof_digest,
    ports::{
        media::{
            CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, H264ProfileHint,
            InputInjector, VideoEncoder,
        },
        system::{
            AutoStartPort, HostPowerControlPort, PermissionStatus, PlatformPermissionPort,
            PlatformPermissionState, SleepInhibitPort,
        },
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, DomainError, EndpointIdentity, SessionGeneration,
    StreamProfile, TrustRecord, VideoCodecKind,
};
use nndesk_protocol::{HandshakeHello, ReliableInputEvent};

use crate::support::{MemoryEndpoint, MemoryPeerTransport};

/// Builds a valid test node identity.
fn make_endpoint_id(label: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("node-{label}-01")).expect("valid endpoint id")
}

/// Builds the standard test host session config.
fn sample_host_config(host_os: DeviceOs, host_name: &str) -> HostSessionConfig {
    HostSessionConfig {
        host_name: host_name.to_owned(),
        host_os,
        capabilities: CodecCapabilities::baseline(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Main".to_owned(),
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
    }
}

/// Releases the desktop slot between different credential cases, so a mutual exclusion refusal is
/// not mistaken for an authentication failure.
#[tokio::test]
async fn assist_auth_mode_strictly_gates_pin_and_unattended_methods() {
    let viewer_id = make_endpoint_id("viewer-auth-mode");
    let host_id = make_endpoint_id("host-auth-mode");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let policy = AccessPolicy {
        allow_unattended: true,
        ..AccessPolicy::default()
    };
    let host = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            sample_host_config(DeviceOs::Linux, "linux-workstation"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orchestrator"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], now, 600, false)
        .expect("rotate pin");
    let unattended_secret = b"strong-unattended-pass".to_vec();
    host.set_unattended_secret(Some(unattended_secret.clone()));

    // 1. Under UnattendedOnly, PIN login must be blocked completely even if an unexpired temporary
    //    PIN exists in memory
    host.set_assist_auth_mode(AssistAuthMode::UnattendedOnly);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::UnattendedOnly);

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let pin_err = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id.clone()),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "Client".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await;
    assert!(
        matches!(pin_err, Err(AppError::AuthFailed(_))),
        "UnattendedOnly 模式必须拒绝 TemporaryPin，实际结果：{pin_err:?}"
    );
    let _ = host_task.await;

    // 2. Under UnattendedOnly, the fixed unattended password should be allowed normally
    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    let viewer_unattended = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer unattended");
    let snap = viewer_unattended
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id.clone()),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::UnattendedPassword,
                credential: unattended_secret.clone(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "Client".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("unattended password should succeed");
    assert_eq!(snap.remote_os, Some(DeviceOs::Linux));
    let unattended = host_task.await.expect("join").expect("host accept");
    host.disconnect_session(
        unattended.session_id,
        "unattended authentication verified",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("release desktop slot");

    // 3. After hot-switching to TempPinOnly, the unattended password must be blocked and the
    //    temporary PIN takes effect immediately
    host.set_assist_auth_mode(AssistAuthMode::TempPinOnly);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::TempPinOnly);

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    let viewer_blocked = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer blocked");
    let unattended_err = viewer_blocked
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id.clone()),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::UnattendedPassword,
                credential: unattended_secret,
                capabilities: CodecCapabilities::baseline(),
                client_name: "Client".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await;
    assert!(
        matches!(unattended_err, Err(AppError::AuthFailed(_))),
        "TempPinOnly 模式必须拒绝 UnattendedPassword，实际结果：{unattended_err:?}"
    );
    let _ = host_task.await;

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    let viewer_pin = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer pin");
    viewer_pin
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "Client".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("pin should succeed in TempPinOnly mode");
    host_task.await.expect("join").expect("host pin accept");
}

#[tokio::test]
async fn host_info_propagates_to_viewer_snapshot_and_enforces_generation_guard() {
    let viewer_id = make_endpoint_id("viewer-hostinfo");
    let host_id = make_endpoint_id("host-hostinfo");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            sample_host_config(DeviceOs::MacOs, "MacBook-Pro-M4"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );

    let expected_caps = HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions: vec!["Accessibility".to_owned()],
    };
    host.set_platform_capabilities(expected_caps.clone());
    assert_eq!(host.platform_capabilities(), expected_caps);

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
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

    let snap = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "WinViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("connect");

    assert_eq!(snap.remote_os, Some(DeviceOs::MacOs));
    assert_eq!(snap.remote_capabilities, Some(expected_caps));
    let host_record = host_task.await.expect("join").expect("host");
    assert_eq!(host_record.client_os, DeviceOs::Windows);
    assert!(!host_record.client_name.is_empty());

    // A HostInfo update from an expired generation must be refused
    let stale_gen = SessionGeneration(snap.generation.0.saturating_sub(1));
    let stale_err = viewer.update_remote_host_info(
        stale_gen,
        DeviceOs::Windows,
        Some("stale-host".to_owned()),
        HostPlatformCapabilities::default(),
    );
    assert!(matches!(stale_err, Err(AppError::Cancelled(_))));

    // An incremental HostInfo refresh at the current generation should show up in the snapshot
    // immediately (including the real hostname, refusing the NNDesk-Host placeholder)
    let updated_caps = HostPlatformCapabilities {
        supports_clipboard: true,
        supports_system_audio: true,
        ..HostPlatformCapabilities::default()
    };
    viewer
        .update_remote_host_info(
            snap.generation,
            DeviceOs::MacOs,
            Some("studio-mac-pro".to_owned()),
            updated_caps.clone(),
        )
        .expect("current generation update");
    assert_eq!(
        viewer.snapshot().remote_host_name.as_deref(),
        Some("studio-mac-pro")
    );
    viewer
        .update_remote_host_info(
            snap.generation,
            DeviceOs::MacOs,
            Some("NNDesk-Host".to_owned()),
            updated_caps.clone(),
        )
        .expect("placeholder should not clobber real host_name");
    assert_eq!(
        viewer.snapshot().remote_host_name.as_deref(),
        Some("studio-mac-pro")
    );
    assert_eq!(viewer.snapshot().remote_capabilities, Some(updated_caps));
}

#[test]
fn h264_profile_hint_and_system_media_ports_work_as_object_safe_contracts() {
    let mut caps = CodecCapabilities::baseline();
    assert_eq!(resolve_h264_profile_hint(&caps), H264ProfileHint::High);
    caps.prefers_constrained_baseline = true;
    assert_eq!(
        resolve_h264_profile_hint(&caps),
        H264ProfileHint::ConstrainedBaseline
    );

    let ready = PlatformPermissionState {
        screen_capture: PermissionStatus::Granted,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Unsupported,
        missing_permissions: Vec::new(),
        guidance: None,
    };
    assert!(ready.is_ready_for_host());

    let missing = PlatformPermissionState {
        screen_capture: PermissionStatus::Denied,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: vec!["ScreenRecording".to_owned()],
        guidance: Some("请在系统设置中授权录屏权限".to_owned()),
    };
    assert!(!missing.is_ready_for_host());

    struct DummyInjector;
    impl InputInjector for DummyInjector {
        fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
            Ok(())
        }
        fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
            Ok(())
        }
        fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
            Ok(())
        }
        fn release_all_modifiers(&mut self) -> Result<(), AppError> {
            Ok(())
        }
    }

    struct DummyEncoder;
    impl VideoEncoder for DummyEncoder {
        fn kind(&self) -> VideoCodecKind {
            VideoCodecKind::H264
        }
        fn is_hardware(&self) -> bool {
            false
        }
        fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
            Ok(())
        }
        fn request_keyframe(&mut self) {}
        fn encode(
            &mut self,
            _frame: &CapturedFrame,
            _out: &mut Vec<u8>,
        ) -> Result<EncodedPacketMeta, AppError> {
            Ok(EncodedPacketMeta {
                is_keyframe: true,
                encode_time_us: 100,
                is_hdr10: false,
                is_chroma_444: false,
            })
        }
    }

    struct DummySystemPorts {
        autostart: AtomicBool,
        inhibited: AtomicBool,
    }
    impl PlatformPermissionPort for DummySystemPorts {
        fn check_permissions(&self) -> PlatformPermissionState {
            PlatformPermissionState::default()
        }
        fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
            Ok(PlatformPermissionState::default())
        }
    }
    impl HostPowerControlPort for DummySystemPorts {
        fn capabilities(&self) -> HostPlatformCapabilities {
            HostPlatformCapabilities {
                supports_host_mute: true,
                ..HostPlatformCapabilities::default()
            }
        }
        fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
            Ok(())
        }
        fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
            Ok(())
        }
        fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
            Ok(())
        }
        fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
            Ok(())
        }
    }
    impl AutoStartPort for DummySystemPorts {
        fn is_enabled(&self) -> Result<bool, AppError> {
            Ok(self.autostart.load(Ordering::Relaxed))
        }
        fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
            self.autostart.store(enabled, Ordering::Relaxed);
            Ok(())
        }
    }
    impl SleepInhibitPort for DummySystemPorts {
        fn set_inhibited(&self, inhibited: bool, _reason: &str) -> Result<(), AppError> {
            self.inhibited.store(inhibited, Ordering::Relaxed);
            Ok(())
        }
        fn is_inhibited(&self) -> bool {
            self.inhibited.load(Ordering::Relaxed)
        }
    }

    // Verifies trait default methods and dynamic dispatch object safety
    let mut injector: Box<dyn InputInjector> = Box::new(DummyInjector);
    injector.update_displays(vec![DisplayInfo {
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
    }]);

    let mut encoder: Box<dyn VideoEncoder> = Box::new(DummyEncoder);
    encoder.set_h264_profile_hint(H264ProfileHint::ConstrainedBaseline);

    let ports = Arc::new(DummySystemPorts {
        autostart: AtomicBool::new(false),
        inhibited: AtomicBool::new(false),
    });
    let perm_port: Arc<dyn PlatformPermissionPort> = ports.clone();
    let power_port: Arc<dyn HostPowerControlPort> = ports.clone();
    let auto_port: Arc<dyn AutoStartPort> = ports.clone();
    let sleep_port: Arc<dyn SleepInhibitPort> = ports;

    assert!(!perm_port.check_permissions().is_ready_for_host());
    assert!(power_port.capabilities().supports_host_mute);
    auto_port.set_enabled(true).expect("enable autostart");
    assert!(auto_port.is_enabled().expect("check autostart"));
    sleep_port
        .set_inhibited(true, "远程会话进行中")
        .expect("inhibit sleep");
    assert!(sleep_port.is_inhibited());
}

/// Verifies the application layer's permission guard for `SetVoiceIntercom` (refused in view mode,
/// allowed with full control)
/// and backward compatible JSON deserialization of `HostPlatformCapabilities` missing
/// `supports_voice_intercom`.
#[tokio::test]
async fn view_only_rejects_set_voice_intercom_and_capabilities_json_defaults_false() {
    // 1. Backward compatible JSON deserialization with a missing field: a missing
    //    `supports_voice_intercom` must fall back to false
    let legacy_json = r#"{
        "supports_privacy_screen": true,
        "supports_lock_input": false,
        "supports_host_mute": true,
        "supports_virtual_display": false,
        "supports_ctrl_alt_del": false,
        "supports_system_audio": true,
        "supports_clipboard": true,
        "supports_mic_passthrough": true,
        "missing_permissions": []
    }"#;
    let parsed_caps: HostPlatformCapabilities =
        serde_json::from_str(legacy_json).expect("legacy capabilities json should deserialize");
    assert!(parsed_caps.supports_mic_passthrough);
    assert!(!parsed_caps.supports_voice_intercom);

    struct NoopInjector;
    impl InputInjector for NoopInjector {
        fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
            Ok(())
        }
        fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
            Ok(())
        }
        fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
            Ok(())
        }
        fn release_all_modifiers(&mut self) -> Result<(), AppError> {
            Ok(())
        }
    }

    // 2. A ViewOnly session must refuse SetVoiceIntercom
    let viewer_ro_id = make_endpoint_id("viewer-intercom-ro");
    let host_ro_id = make_endpoint_id("host-intercom-ro");
    let (viewer_ro_ep, host_ro_ep) = MemoryEndpoint::pair(viewer_ro_id, host_ro_id.clone());

    let host_ro = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                default_access_mode: AccessMode::ViewOnly,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "intercom-ro-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_ro"),
    );
    let now = Utc::now();
    let pin_ro = host_ro
        .rotate_temporary_pin([7, 6, 5, 4, 3, 2, 1, 0], now, 600, false)
        .expect("pin_ro");

    let host_ro_clone = Arc::clone(&host_ro);
    let host_ro_ep_clone = Arc::clone(&host_ro_ep);
    let ro_accept = tokio::spawn(async move {
        let incoming = host_ro_ep_clone.accept().await.expect("accept");
        host_ro_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host_ro handshake")
    });

    let viewer_ro = ViewerSessionOrchestrator::new(
        viewer_ro_ep,
        host_ro_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer_ro");
    viewer_ro
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_ro_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin_ro.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "ViewOnlyClient".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer_ro connect");

    let ro_record = ro_accept.await.expect("ro_accept");
    assert_eq!(ro_record.granted_mode, AccessMode::ViewOnly);
    let mut injector = NoopInjector;
    let err = host_ro
        .handle_control_message(
            ro_record.session_id,
            &nndesk_protocol::ControlMessage::SetVoiceIntercom { enabled: true },
            &mut injector,
        )
        .expect_err("ViewOnly mode must reject SetVoiceIntercom");
    match err {
        AppError::PermissionDenied(msg) => assert!(
            msg.contains("Toggle voice chat"),
            "拒绝原因应包含“切换语音对讲”，实际：{msg}"
        ),
        other => panic!("期望 PermissionDenied，实际：{other:?}"),
    }

    // 3. A FullControl session allows turning SetVoiceIntercom on/off
    let viewer_fc_id = make_endpoint_id("viewer-intercom-fc");
    let host_fc_id = make_endpoint_id("host-intercom-fc");
    let (viewer_fc_ep, host_fc_ep) = MemoryEndpoint::pair(viewer_fc_id, host_fc_id.clone());

    let host_fc = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            sample_host_config(DeviceOs::Windows, "intercom-fc-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_fc"),
    );
    let pin_fc = host_fc
        .rotate_temporary_pin([1, 3, 5, 7, 2, 4, 6, 8], now, 600, false)
        .expect("pin_fc");

    let host_fc_clone = Arc::clone(&host_fc);
    let host_fc_ep_clone = Arc::clone(&host_fc_ep);
    let fc_accept = tokio::spawn(async move {
        let incoming = host_fc_ep_clone.accept().await.expect("accept");
        host_fc_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host_fc handshake")
    });

    let viewer_fc = ViewerSessionOrchestrator::new(
        viewer_fc_ep,
        host_fc_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer_fc");
    viewer_fc
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_fc_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin_fc.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "FullControlClient".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer_fc connect");

    let fc_record = fc_accept.await.expect("fc_accept");
    assert_eq!(fc_record.granted_mode, AccessMode::FullControl);
    host_fc
        .handle_control_message(
            fc_record.session_id,
            &nndesk_protocol::ControlMessage::SetVoiceIntercom { enabled: true },
            &mut injector,
        )
        .expect("FullControl should allow enabling SetVoiceIntercom");
    host_fc
        .handle_control_message(
            fc_record.session_id,
            &nndesk_protocol::ControlMessage::SetVoiceIntercom { enabled: false },
            &mut injector,
        )
        .expect("FullControl should allow disabling SetVoiceIntercom");
}

/// Regression test: verifies `HostSessionOrchestrator::new` derives the initial `assist_auth_mode`
/// correctly from `policy.allow_unattended`
/// (`false -> TempPinOnly`, `true -> Both`),
/// and that `set_assist_auth_mode` drives `policy.allow_unattended` in sync, so a later call to
/// `update_access_policy` cannot overwrite `allow_unattended` back and split the state.
#[test]
fn host_orchestrator_derives_initial_auth_mode_and_prevents_policy_overwrite() {
    // 1. allow_unattended == false -> TempPinOnly
    let pin_only_host = HostSessionOrchestrator::new(
        AccessPolicy {
            allow_unattended: false,
            ..AccessPolicy::default()
        },
        sample_host_config(DeviceOs::Windows, "init-pin-only"),
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .expect("pin_only_host");
    assert_eq!(
        pin_only_host.assist_auth_mode(),
        AssistAuthMode::TempPinOnly
    );
    assert!(!pin_only_host.access_policy().allow_unattended);

    // 2. allow_unattended == true -> Both
    let both_host = HostSessionOrchestrator::new(
        AccessPolicy {
            allow_unattended: true,
            ..AccessPolicy::default()
        },
        sample_host_config(DeviceOs::Windows, "init-both"),
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .expect("both_host");
    assert_eq!(both_host.assist_auth_mode(), AssistAuthMode::Both);
    assert!(both_host.access_policy().allow_unattended);

    // 3. set_assist_auth_mode(UnattendedOnly) sets policy.allow_unattended to true in sync,
    //    and a later update_access_policy carrying the old allow_unattended = false must not
    //    overwrite it back
    pin_only_host.set_assist_auth_mode(AssistAuthMode::UnattendedOnly);
    assert_eq!(
        pin_only_host.assist_auth_mode(),
        AssistAuthMode::UnattendedOnly
    );
    assert!(pin_only_host.access_policy().allow_unattended);

    pin_only_host
        .update_access_policy(AccessPolicy {
            allow_incoming: false,
            allow_unattended: false,
            ..AccessPolicy::default()
        })
        .expect("update_access_policy");
    assert_eq!(
        pin_only_host.assist_auth_mode(),
        AssistAuthMode::UnattendedOnly
    );
    assert!(!pin_only_host.access_policy().allow_incoming);
    assert!(
        pin_only_host.access_policy().allow_unattended,
        "update_access_policy 不得把 UnattendedOnly 下的 allow_unattended 覆盖回 false"
    );

    // 4. Reverse check: after switching back to TempPinOnly, update_access_policy carrying
    //    allow_unattended = true must not raise it again
    pin_only_host.set_assist_auth_mode(AssistAuthMode::TempPinOnly);
    assert!(!pin_only_host.access_policy().allow_unattended);
    pin_only_host
        .update_access_policy(AccessPolicy {
            allow_incoming: true,
            allow_unattended: true,
            ..AccessPolicy::default()
        })
        .expect("update_access_policy back");
    assert_eq!(
        pin_only_host.assist_auth_mode(),
        AssistAuthMode::TempPinOnly
    );
    assert!(
        !pin_only_host.access_policy().allow_unattended,
        "update_access_policy 不得把 TempPinOnly 下的 allow_unattended 覆盖回 true"
    );
}

/// Regression test: under `UnattendedOnly` with no unattended password set yet (or an empty one),
/// the inbound handshake is refused directly (returning `AppError::AuthFailed` with the
/// unattended-password-not-set reason),
/// neither sending an empty `AuthChallenge` nor counting a brute-force failure.
#[tokio::test]
async fn unattended_only_without_password_rejects_before_challenge_and_skips_brute_force() {
    let viewer_id = make_endpoint_id("viewer-unattended-unset");
    let host_id = make_endpoint_id("host-unattended-unset");

    // The failure lockout threshold is deliberately 1: if any brute-force failure were miscounted,
    // later legitimate connections would be locked out
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_unattended: true,
                max_auth_failures_before_lockout: 1,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "unattended-unset-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );
    host.set_assist_auth_mode(AssistAuthMode::UnattendedOnly);
    let now = Utc::now();

    // Scenario 1 (None) and scenario 2 (empty slice): both should be refused directly at the
    // precheck stage without sending an empty AuthChallenge
    for empty_secret in [None, Some(Vec::new())] {
        host.set_unattended_secret(empty_secret);
        let (viewer_transport, host_transport) =
            MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
        let host_clone = Arc::clone(&host);
        let host_task = tokio::spawn(async move {
            host_clone
                .handle_incoming_peer(
                    Box::new(host_transport),
                    now,
                    ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                )
                .await
        });

        let host_res = host_task.await.expect("host task join");
        match host_res {
            Err(AppError::AuthFailed(msg)) => assert!(
                msg.contains("no unattended password has been set"),
                "拒绝消息应包含“尚未设置无人值守密码”，实际：{msg}"
            ),
            other => panic!("期望返回 AppError::AuthFailed，实际：{other:?}"),
        }

        // The client side should only receive a refusing AuthResult, never an AuthChallenge with
        // empty methods
        let msg = viewer_transport
            .recv_control()
            .await
            .expect("recv control")
            .expect("expected AuthResult");
        match msg {
            ControlMessage::AuthResult {
                accepted: false,
                reason: Some(reason),
                ..
            } => assert!(
                reason.contains("no unattended password has been set"),
                "下发拒绝原因应包含“尚未设置无人值守密码”，实际：{reason}"
            ),
            other => panic!("不得下发空 AuthChallenge，期望 AuthResult(false)，实际：{other:?}"),
        }
    }

    // After configuring a valid unattended password, the same viewer_id must succeed directly
    // (proving no brute-force failure was miscounted)
    let secret = b"configured-unattended-pass".to_vec();
    host.set_unattended_secret(Some(secret.clone()));
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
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
    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::UnattendedPassword,
                credential: secret,
                capabilities: CodecCapabilities::baseline(),
                client_name: "Client".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("未触发防爆破误锁定时，设置密码后同对端应正常接入");
    host_task.await.expect("join").expect("host accept");
}

/// Regression test: with `TrustedDirect` and `allow_incoming == false`,
/// even if this machine has a valid temporary PIN and unattended password configured, the challenge
/// may only contain `AuthMethod::TrustedPeerKey`,
/// never mixing in `TemporaryPin` or `UnattendedPassword`.
#[tokio::test]
async fn trusted_direct_with_allow_incoming_false_only_offers_trusted_peer_key() {
    let viewer_id = make_endpoint_id("viewer-trusted-only");
    let host_id = make_endpoint_id("host-trusted-only");
    let now = Utc::now();

    let policy = AccessPolicy {
        allow_incoming: false,
        allow_unattended: true,
        trusted_peers: vec![TrustRecord {
            peer_endpoint: viewer_id.clone(),
            display_name: "Trusted-Peer".to_owned(),
            granted_mode: AccessMode::FullControl,
            trusted_at: now,
            expires_at: None,
            revoked: false,
        }],
        ..AccessPolicy::default()
    };
    let host = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            sample_host_config(DeviceOs::Windows, "trusted-only-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );
    host.rotate_temporary_pin([2, 4, 6, 8, 1, 3, 5, 7], now, 600, false)
        .expect("rotate pin");
    host.set_unattended_secret(Some(b"secret-must-not-leak".to_vec()));
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::Both);

    let (viewer_transport, host_transport) = MemoryPeerTransport::pair(viewer_id.clone(), host_id);
    let host_clone = Arc::clone(&host);
    let host_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(
                Box::new(host_transport),
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_transport
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "TrustedClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello");

    let challenge = viewer_transport
        .recv_control()
        .await
        .expect("recv challenge")
        .expect("some challenge");
    let nonce = match challenge {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert_eq!(
                methods,
                vec![AuthMethod::TrustedPeerKey],
                "allow_incoming == false 的受信任节点仅允许 TrustedPeerKey，实际：{methods:?}"
            );
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // Completes the handshake with TrustedPeerKey
    let client_nonce = [0x33u8; 16];
    let proof_bytes = compute_auth_proof_digest(&nonce, &client_nonce, b"trusted-peer");
    viewer_transport
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes,
            client_nonce,
        }))
        .await
        .expect("send auth response");

    match viewer_transport
        .recv_control()
        .await
        .expect("recv auth result")
        .expect("some auth result")
    {
        ControlMessage::AuthResult {
            accepted: true,
            granted_mode: AccessMode::FullControl,
            ..
        } => {}
        other => panic!("期望 AuthResult(accepted = true)，实际：{other:?}"),
    }

    viewer_transport
        .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
        .await
        .expect("send update profile");
    let record = host_task
        .await
        .expect("host task join")
        .expect("trusted peer handshake");
    assert_eq!(record.auth_method, AuthMethod::TrustedPeerKey);
    assert_eq!(record.granted_mode, AccessMode::FullControl);
}

/// Regression test: handshake TOCTOU protection.
/// If the server turns off `allow_incoming` after the peer receives the challenge but before it
/// submits `AuthResponse`,
/// or switches the auth mode to disable the original method, `handle_incoming_peer` must finally
/// refuse access without miscounting a brute-force failure.
#[tokio::test]
async fn handshake_toctou_rejects_after_policy_or_mode_change_without_brute_force_penalty() {
    let now = Utc::now();

    // Scenario A: turn off allow_incoming after receiving the challenge, before submitting
    // AuthResponse
    let viewer_a = make_endpoint_id("viewer-toctou-incoming");
    let host_a_id = make_endpoint_id("host-toctou-incoming");
    let host_a = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: true,
                allow_unattended: false,
                max_auth_failures_before_lockout: 1,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "toctou-incoming-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_a"),
    );
    let pin_a = host_a
        .rotate_temporary_pin([4, 2, 4, 2, 4, 2, 4, 2], now, 600, false)
        .expect("pin_a");

    let (viewer_tx_a, host_tx_a) = MemoryPeerTransport::pair(viewer_a.clone(), host_a_id.clone());
    let host_a_clone = Arc::clone(&host_a);
    let host_a_task = tokio::spawn(async move {
        host_a_clone
            .handle_incoming_peer(
                Box::new(host_tx_a),
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_tx_a
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "ToctouClientA".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello a");

    let nonce_a = match viewer_tx_a
        .recv_control()
        .await
        .expect("recv challenge a")
        .expect("some challenge a")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert!(methods.contains(&AuthMethod::TemporaryPin));
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // Turn off the inbound assistance switch after the challenge is sent, before AuthResponse
    // arrives
    let mut closed_policy = host_a.access_policy();
    closed_policy.allow_incoming = false;
    host_a
        .update_access_policy(closed_policy)
        .expect("disable allow_incoming");

    let client_nonce_a = [0x44u8; 16];
    let proof_a = compute_auth_proof_digest(&nonce_a, &client_nonce_a, pin_a.code().as_bytes());
    viewer_tx_a
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TemporaryPin,
            proof_bytes: proof_a,
            client_nonce: client_nonce_a,
        }))
        .await
        .expect("send auth response a");

    match viewer_tx_a
        .recv_control()
        .await
        .expect("recv reject a")
        .expect("some reject a")
    {
        ControlMessage::AuthResult {
            accepted: false, ..
        } => {}
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let res_a = host_a_task.await.expect("join a");
    assert!(
        matches!(res_a, Err(AppError::PermissionDenied(_))),
        "关闭 allow_incoming 后必须拒绝接入，实际：{res_a:?}"
    );

    // Turn allow_incoming back on; the same viewer_a (threshold=1) using a valid PIN again must
    // pass directly
    let mut reopened_policy = host_a.access_policy();
    reopened_policy.allow_incoming = true;
    host_a
        .update_access_policy(reopened_policy)
        .expect("re-enable allow_incoming");
    let (viewer_ep_a, host_ep_a) = MemoryEndpoint::pair(viewer_a, host_a_id.clone());
    let host_a_clone = Arc::clone(&host_a);
    let host_ep_a_clone = Arc::clone(&host_ep_a);
    let reconnect_a_task = tokio::spawn(async move {
        let incoming = host_ep_a_clone.accept().await.expect("accept");
        host_a_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    ViewerSessionOrchestrator::new(
        viewer_ep_a,
        host_a_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer a")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_a_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin_a.code().as_bytes().to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "ToctouClientA".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("TOCTOU 拒绝不得误计入防爆破失败，重开开关后应允许接入");
    reconnect_a_task.await.expect("join").expect("accept");

    // Scenario B: switch assist_auth_mode to disable TemporaryPin after receiving the challenge,
    // before submitting AuthResponse
    let viewer_b = make_endpoint_id("viewer-toctou-mode");
    let host_b_id = make_endpoint_id("host-toctou-mode");
    let host_b = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: true,
                allow_unattended: true,
                max_auth_failures_before_lockout: 1,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "toctou-mode-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_b"),
    );
    let pin_b = host_b
        .rotate_temporary_pin([5, 3, 5, 3, 5, 3, 5, 3], now, 600, false)
        .expect("pin_b");
    let unattended_secret_b = b"toctou-unattended-secret".to_vec();
    host_b.set_unattended_secret(Some(unattended_secret_b.clone()));

    let (viewer_tx_b, host_tx_b) = MemoryPeerTransport::pair(viewer_b.clone(), host_b_id.clone());
    let host_b_clone = Arc::clone(&host_b);
    let host_b_task = tokio::spawn(async move {
        host_b_clone
            .handle_incoming_peer(
                Box::new(host_tx_b),
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_tx_b
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "ToctouClientB".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello b");

    let nonce_b = match viewer_tx_b
        .recv_control()
        .await
        .expect("recv challenge b")
        .expect("some challenge b")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert!(methods.contains(&AuthMethod::TemporaryPin));
            assert!(methods.contains(&AuthMethod::UnattendedPassword));
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // Switch to UnattendedOnly after the challenge is sent, before AuthResponse arrives, disabling
    // TemporaryPin
    host_b.set_assist_auth_mode(AssistAuthMode::UnattendedOnly);

    let client_nonce_b = [0x55u8; 16];
    let proof_b = compute_auth_proof_digest(&nonce_b, &client_nonce_b, pin_b.code().as_bytes());
    viewer_tx_b
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TemporaryPin,
            proof_bytes: proof_b,
            client_nonce: client_nonce_b,
        }))
        .await
        .expect("send auth response b");

    match viewer_tx_b
        .recv_control()
        .await
        .expect("recv reject b")
        .expect("some reject b")
    {
        ControlMessage::AuthResult {
            accepted: false,
            reason: Some(reason),
            ..
        } => assert!(
            reason.contains("turned off by the host"),
            "禁用原方法后拒绝消息应明确提示，实际：{reason}"
        ),
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let res_b = host_b_task.await.expect("join b");
    assert!(
        matches!(res_b, Err(AppError::AuthFailed(_))),
        "切换鉴权模式禁用原方法后必须拒绝接入，实际：{res_b:?}"
    );

    // The same viewer_b (threshold=1) connects with the currently allowed unattended password
    // instead, verifying no brute-force lockout was triggered
    let (viewer_ep_b, host_ep_b) = MemoryEndpoint::pair(viewer_b, host_b_id.clone());
    let host_b_clone = Arc::clone(&host_b);
    let host_ep_b_clone = Arc::clone(&host_ep_b);
    let reconnect_b_task = tokio::spawn(async move {
        let incoming = host_ep_b_clone.accept().await.expect("accept");
        host_b_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    ViewerSessionOrchestrator::new(
        viewer_ep_b,
        host_b_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer b")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_b_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::UnattendedPassword,
            credential: unattended_secret_b,
            capabilities: CodecCapabilities::baseline(),
            client_name: "ToctouClientB".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("切换模式拒绝原方法不得误计入防爆破失败");
    reconnect_b_task.await.expect("join").expect("accept");
}

/// Regression test: with a controllable clock injected, when time advancing between the challenge
/// and the verification makes the temporary PIN or trust expire,
/// it must be refused at verification, and the brute-force lockout timestamp is computed from the
/// verification time `verify_now` rather than the inbound baseline `now`.
#[tokio::test]
async fn with_clock_rejects_expired_pin_or_trust_at_verify_and_tracks_verify_time_lockout() {
    let t0 = Utc::now();
    let clock_time = Arc::new(Mutex::new(t0));
    let make_clock = {
        let clock_ref = Arc::clone(&clock_time);
        Arc::new(move || *clock_ref.lock().expect("clock mutex poisoned"))
    };

    // 1. The temporary PIN expires after the challenge is sent and before AuthResponse
    //    verification; verification must refuse without triggering a brute-force lockout
    let viewer_pin_id = make_endpoint_id("viewer-clock-pin");
    let host_pin_id = make_endpoint_id("host-clock-pin");
    let host_pin = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                max_auth_failures_before_lockout: 1,
                base_lockout_secs: 30,
                max_lockout_secs: 60,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "clock-pin-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_pin")
        .with_clock(make_clock.clone()),
    );
    let expiring_pin = host_pin
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], t0, 60, false)
        .expect("expiring_pin");

    let (viewer_tx, host_tx) =
        MemoryPeerTransport::pair(viewer_pin_id.clone(), host_pin_id.clone());
    let host_pin_clone = Arc::clone(&host_pin);
    let pin_task = tokio::spawn(async move {
        host_pin_clone
            .handle_incoming_peer(
                Box::new(host_tx),
                t0,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_tx
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "ClockPinClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello");

    let nonce = match viewer_tx
        .recv_control()
        .await
        .expect("recv challenge")
        .expect("some challenge")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert!(methods.contains(&AuthMethod::TemporaryPin));
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // The challenge has been sent but AuthResponse not yet submitted: advance the simulated clock
    // past the 60s validity
    *clock_time.lock().expect("clock") = t0 + ChronoDuration::seconds(61);

    let client_nonce = [0x12u8; 16];
    let proof_bytes =
        compute_auth_proof_digest(&nonce, &client_nonce, expiring_pin.code().as_bytes());
    viewer_tx
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TemporaryPin,
            proof_bytes,
            client_nonce,
        }))
        .await
        .expect("send expired pin response");

    match viewer_tx
        .recv_control()
        .await
        .expect("recv auth result")
        .expect("some auth result")
    {
        ControlMessage::AuthResult {
            accepted: false, ..
        } => {}
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let pin_res = pin_task.await.expect("join pin task");
    assert!(
        matches!(pin_res, Err(AppError::AuthFailed(_))),
        "核验时刻 PIN 已过期必须拒绝，实际：{pin_res:?}"
    );

    // After issuing a new PIN, an immediate reconnect from the same peer should be allowed directly
    // (proving the expiry revocation did not miscount a brute-force failure)
    let fresh_now = *clock_time.lock().expect("clock");
    let fresh_pin = host_pin
        .rotate_temporary_pin([8, 7, 6, 5, 4, 3, 2, 1], fresh_now, 300, false)
        .expect("fresh_pin");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_pin_id, host_pin_id.clone());
    let host_pin_clone = Arc::clone(&host_pin);
    let host_ep_clone = Arc::clone(&host_ep);
    let reconnect_pin_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_pin_clone
            .handle_incoming_peer(
                incoming,
                fresh_now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    ViewerSessionOrchestrator::new(
        viewer_ep,
        host_pin_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer fresh pin")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_pin_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: fresh_pin.code().as_bytes().to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "ClockPinClient".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("PIN 过期拒绝不得误计入防爆破锁定");
    reconnect_pin_task.await.expect("join").expect("accept");

    // 2. The trusted device authorization expires after the challenge is sent and before
    //    verification; verification must refuse based on the latest time
    *clock_time.lock().expect("clock") = t0;
    let viewer_trust_id = make_endpoint_id("viewer-clock-trust");
    let host_trust_id = make_endpoint_id("host-clock-trust");
    let host_trust = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: false,
                trusted_peers: vec![TrustRecord {
                    peer_endpoint: viewer_trust_id.clone(),
                    display_name: "ExpiringTrust".to_owned(),
                    granted_mode: AccessMode::FullControl,
                    trusted_at: t0,
                    expires_at: Some(t0 + ChronoDuration::seconds(60)),
                    revoked: false,
                }],
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "clock-trust-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_trust")
        .with_clock(make_clock.clone()),
    );

    let (viewer_trust_tx, host_trust_tx) =
        MemoryPeerTransport::pair(viewer_trust_id, host_trust_id);
    let host_trust_clone = Arc::clone(&host_trust);
    let trust_task = tokio::spawn(async move {
        host_trust_clone
            .handle_incoming_peer(
                Box::new(host_trust_tx),
                t0,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_trust_tx
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "ClockTrustClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send trust hello");

    let trust_nonce = match viewer_trust_tx
        .recv_control()
        .await
        .expect("recv trust challenge")
        .expect("some trust challenge")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert_eq!(methods, vec![AuthMethod::TrustedPeerKey]);
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // Advance the simulated clock so the trust record expires at verification time
    *clock_time.lock().expect("clock") = t0 + ChronoDuration::seconds(61);

    let trust_client_nonce = [0x24u8; 16];
    let trust_proof = compute_auth_proof_digest(&trust_nonce, &trust_client_nonce, b"trusted-peer");
    viewer_trust_tx
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes: trust_proof,
            client_nonce: trust_client_nonce,
        }))
        .await
        .expect("send expired trust response");

    match viewer_trust_tx
        .recv_control()
        .await
        .expect("recv trust reject")
        .expect("some trust reject")
    {
        ControlMessage::AuthResult {
            accepted: false, ..
        } => {}
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let trust_res = trust_task.await.expect("join trust task");
    assert!(
        matches!(trust_res, Err(AppError::PermissionDenied(_))),
        "核验时刻信任记录已过期必须拒绝接入，实际：{trust_res:?}"
    );

    // 3. Verifies the brute-force lockout timestamp is based on verify_now (t0 + 100s) rather than
    //    the entry fallback now (t0)
    *clock_time.lock().expect("clock") = t0;
    let viewer_bf_id = make_endpoint_id("viewer-clock-bf");
    let host_bf_id = make_endpoint_id("host-clock-bf");
    let host_bf = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                max_auth_failures_before_lockout: 1,
                base_lockout_secs: 30,
                max_lockout_secs: 60,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "clock-bf-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_bf")
        .with_clock(make_clock),
    );
    let long_pin = host_bf
        .rotate_temporary_pin([9, 1, 2, 3, 4, 5, 6, 7], t0, 600, false)
        .expect("long_pin");

    let (viewer_bf_tx, host_bf_tx) =
        MemoryPeerTransport::pair(viewer_bf_id.clone(), host_bf_id.clone());
    let host_bf_clone = Arc::clone(&host_bf);
    let bf_fail_task = tokio::spawn(async move {
        host_bf_clone
            .handle_incoming_peer(
                Box::new(host_bf_tx),
                t0,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_bf_tx
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "ClockBfClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send bf hello");

    let bf_nonce = match viewer_bf_tx
        .recv_control()
        .await
        .expect("recv bf challenge")
        .expect("some bf challenge")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert!(methods.contains(&AuthMethod::TemporaryPin));
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // After the challenge is sent, advance the clock to t0 + 100s and submit a wrong PIN: the
    // lockout should end at (t0 + 100s) + 30s = t0 + 130s
    *clock_time.lock().expect("clock") = t0 + ChronoDuration::seconds(100);
    let wrong_client_nonce = [0x36u8; 16];
    let wrong_proof = compute_auth_proof_digest(&bf_nonce, &wrong_client_nonce, b"000000");
    viewer_bf_tx
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TemporaryPin,
            proof_bytes: wrong_proof,
            client_nonce: wrong_client_nonce,
        }))
        .await
        .expect("send wrong pin");

    match viewer_bf_tx
        .recv_control()
        .await
        .expect("recv bf fail")
        .expect("some bf fail")
    {
        ControlMessage::AuthResult {
            accepted: false, ..
        } => {}
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let bf_fail_res = bf_fail_task.await.expect("join bf fail");
    assert!(matches!(bf_fail_res, Err(AppError::AuthFailed(_))));

    // Advance to t0 + 110s: if t0 were wrongly used the 30s lockout would long be over; based on
    // verify_now(t0 + 100s) 20s of lockout remain
    *clock_time.lock().expect("clock") = t0 + ChronoDuration::seconds(110);
    let (viewer_locked_tx, host_locked_tx) =
        MemoryPeerTransport::pair(viewer_bf_id.clone(), host_bf_id.clone());
    let host_bf_clone = Arc::clone(&host_bf);
    let bf_locked_task = tokio::spawn(async move {
        host_bf_clone
            .handle_incoming_peer(
                Box::new(host_locked_tx),
                t0,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    match viewer_locked_tx
        .recv_control()
        .await
        .expect("recv lockout auth result")
        .expect("some lockout auth result")
    {
        ControlMessage::AuthResult {
            accepted: false, ..
        } => {}
        other => panic!("锁定期间应直接返回 AuthResult(false)，实际：{other:?}"),
    }
    let locked_res = bf_locked_task.await.expect("join locked");
    match locked_res {
        Err(AppError::Domain(DomainError::AuthLockedOut { retry_after_secs })) => assert_eq!(
            retry_after_secs, 20,
            "锁定期剩余时间应按 verify_now(t0+100s)+30s-(t0+110s)=20s 计算，实际：{retry_after_secs}"
        ),
        other => panic!("期望 AuthLockedOut，实际：{other:?}"),
    }

    // After advancing to t0 + 130s (lockout just expired), the correct PIN must unlock and connect
    *clock_time.lock().expect("clock") = t0 + ChronoDuration::seconds(130);
    let (viewer_ok_ep, host_ok_ep) = MemoryEndpoint::pair(viewer_bf_id, host_bf_id.clone());
    let host_bf_clone = Arc::clone(&host_bf);
    let host_ok_ep_clone = Arc::clone(&host_ok_ep);
    let bf_ok_task = tokio::spawn(async move {
        let incoming = host_ok_ep_clone.accept().await.expect("accept");
        host_bf_clone
            .handle_incoming_peer(
                incoming,
                t0,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    ViewerSessionOrchestrator::new(
        viewer_ok_ep,
        host_bf_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer ok")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_bf_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: long_pin.code().as_bytes().to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "ClockBfClient".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("锁定期满后使用正确 PIN 应恢复接入");
    bf_ok_task.await.expect("join ok").expect("accept ok");
}

/// Regression test: distinguishes "submitting a method the challenge did not offer
/// (`!method_in_challenge`)" from
/// "submitting a method the challenge offered but that was revoked before verification
/// (`method_in_challenge && !method_still_allowed`)":
/// the former returns a not-enabled refusal reason and counts a brute-force failure (triggering
/// lockout), the latter returns a method-closed reason without a brute-force penalty.
#[tokio::test]
async fn unoffered_vs_revoked_auth_method_produces_distinct_rejection_and_brute_force_behavior() {
    let now = Utc::now();

    // 1. Method not offered in AuthChallenge (forcing UnattendedPassword under TempPinOnly):
    //    must return the "host has not enabled the selected method" reason and count a brute-force
    //    failure (threshold=1 locks immediately).
    let viewer_unoffered = make_endpoint_id("viewer-unoffered-method");
    let host_unoffered_id = make_endpoint_id("host-unoffered-method");
    let host_unoffered = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: true,
                allow_unattended: false,
                max_auth_failures_before_lockout: 1,
                base_lockout_secs: 30,
                max_lockout_secs: 60,
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "unoffered-method-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_unoffered"),
    );
    let pin_a = host_unoffered
        .rotate_temporary_pin([2, 3, 4, 5, 6, 7, 8, 9], now, 600, false)
        .expect("pin_a");
    let secret_a = b"unused-in-temp-pin-only".to_vec();
    host_unoffered.set_unattended_secret(Some(secret_a.clone()));
    host_unoffered.set_assist_auth_mode(AssistAuthMode::TempPinOnly);

    let (viewer_tx_a, host_tx_a) =
        MemoryPeerTransport::pair(viewer_unoffered.clone(), host_unoffered_id.clone());
    let host_a_clone = Arc::clone(&host_unoffered);
    let task_a = tokio::spawn(async move {
        host_a_clone
            .handle_incoming_peer(
                Box::new(host_tx_a),
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_tx_a
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "UnofferedClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello a");

    let nonce_a = match viewer_tx_a
        .recv_control()
        .await
        .expect("recv challenge a")
        .expect("some challenge a")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert_eq!(methods, vec![AuthMethod::TemporaryPin]);
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    let client_nonce_a = [0x61u8; 16];
    let unoffered_proof = compute_auth_proof_digest(&nonce_a, &client_nonce_a, &secret_a);
    viewer_tx_a
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::UnattendedPassword,
            proof_bytes: unoffered_proof,
            client_nonce: client_nonce_a,
        }))
        .await
        .expect("send unoffered auth response");

    let unoffered_reason = match viewer_tx_a
        .recv_control()
        .await
        .expect("recv auth result a")
        .expect("some auth result a")
    {
        ControlMessage::AuthResult {
            accepted: false,
            reason: Some(reason),
            ..
        } => reason,
        other => panic!("期望 AuthResult(false, reason)，实际：{other:?}"),
    };
    assert_eq!(
        unoffered_reason,
        "The host has not enabled the selected authentication method"
    );
    let res_a = task_a.await.expect("join a");
    assert!(
        matches!(res_a, Err(AppError::AuthFailed(ref msg)) if msg == "The host has not enabled the selected authentication method"),
        "未提供的方法必须返回 AuthFailed(被控端未启用所选鉴权方式)，实际：{res_a:?}"
    );

    // The same peer then switching to a legitimate TemporaryPin must be blocked by the brute-force
    // lockout
    let (viewer_ep_a, host_ep_a) =
        MemoryEndpoint::pair(viewer_unoffered, host_unoffered_id.clone());
    let host_a_clone = Arc::clone(&host_unoffered);
    let host_ep_a_clone = Arc::clone(&host_ep_a);
    let locked_task_a = tokio::spawn(async move {
        let incoming = host_ep_a_clone.accept().await.expect("accept");
        host_a_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    let locked_err = ViewerSessionOrchestrator::new(
        viewer_ep_a,
        host_unoffered_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer locked")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_unoffered_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin_a.code().as_bytes().to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "UnofferedClient".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect_err("提交未提供方法计入防爆破失败后应触发锁定");
    assert!(
        matches!(locked_err, AppError::AuthFailed(_)),
        "主控端应收到锁定 AuthResult 拒绝，实际：{locked_err:?}"
    );
    let host_locked_res = locked_task_a.await.expect("join locked a");
    assert!(
        matches!(
            host_locked_res,
            Err(AppError::Domain(DomainError::AuthLockedOut { .. }))
        ),
        "被控端应以 AuthLockedOut 拦截后续连接，实际：{host_locked_res:?}"
    );

    // 2. Method offered in AuthChallenge (TrustedPeerKey), but trust is revoked before AuthResponse
    //    verification:
    //    must return the "selected method was turned off by the host or is currently unavailable"
    //    reason without counting a brute-force failure.
    let viewer_revoked = make_endpoint_id("viewer-revoked-method");
    let host_revoked_id = make_endpoint_id("host-revoked-method");
    let host_revoked = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: true,
                allow_unattended: false,
                max_auth_failures_before_lockout: 1,
                base_lockout_secs: 30,
                max_lockout_secs: 60,
                trusted_peers: vec![TrustRecord {
                    peer_endpoint: viewer_revoked.clone(),
                    display_name: "RevokedPeer".to_owned(),
                    granted_mode: AccessMode::FullControl,
                    trusted_at: now,
                    expires_at: None,
                    revoked: false,
                }],
                ..AccessPolicy::default()
            },
            sample_host_config(DeviceOs::Windows, "revoked-method-host"),
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_revoked"),
    );
    let pin_b = host_revoked
        .rotate_temporary_pin([3, 4, 5, 6, 7, 8, 9, 1], now, 600, false)
        .expect("pin_b");

    let (viewer_tx_b, host_tx_b) =
        MemoryPeerTransport::pair(viewer_revoked.clone(), host_revoked_id.clone());
    let host_b_clone = Arc::clone(&host_revoked);
    let task_b = tokio::spawn(async move {
        host_b_clone
            .handle_incoming_peer(
                Box::new(host_tx_b),
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });

    viewer_tx_b
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "RevokedClient".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }))
        .await
        .expect("send hello b");

    let nonce_b = match viewer_tx_b
        .recv_control()
        .await
        .expect("recv challenge b")
        .expect("some challenge b")
    {
        ControlMessage::AuthChallenge { nonce, methods } => {
            assert!(methods.contains(&AuthMethod::TrustedPeerKey));
            assert!(methods.contains(&AuthMethod::TemporaryPin));
            nonce
        }
        other => panic!("期望 AuthChallenge，实际：{other:?}"),
    };

    // Revoke the peer's trust record after the challenge is sent, before the verification submit
    let mut revoked_policy = host_revoked.access_policy();
    assert!(revoked_policy.revoke_trust(&viewer_revoked));
    host_revoked
        .update_access_policy(revoked_policy)
        .expect("revoke trust");

    let client_nonce_b = [0x72u8; 16];
    let revoked_proof = compute_auth_proof_digest(&nonce_b, &client_nonce_b, b"trusted-peer");
    viewer_tx_b
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes: revoked_proof,
            client_nonce: client_nonce_b,
        }))
        .await
        .expect("send revoked trust response");

    let revoked_reason = match viewer_tx_b
        .recv_control()
        .await
        .expect("recv auth result b")
        .expect("some auth result b")
    {
        ControlMessage::AuthResult {
            accepted: false,
            reason: Some(reason),
            ..
        } => reason,
        other => panic!("期望 AuthResult(false, reason)，实际：{other:?}"),
    };
    assert_eq!(
        revoked_reason,
        "The selected authentication method was turned off by the host or is currently unavailable"
    );
    assert_ne!(revoked_reason, unoffered_reason);
    let res_b = task_b.await.expect("join b");
    assert!(
        matches!(res_b, Err(AppError::AuthFailed(ref msg)) if msg == "The selected authentication method was turned off by the host or is currently unavailable"),
        "挑战后被撤销的方法必须返回 AuthFailed(所选鉴权方式已被被控端关闭或当前不可用)，实际：{res_b:?}"
    );

    // The same peer then switching to a legitimate TemporaryPin still in the challenge list should
    // pass directly (no brute-force penalty triggered)
    let (viewer_ep_b, host_ep_b) = MemoryEndpoint::pair(viewer_revoked, host_revoked_id.clone());
    let host_b_clone = Arc::clone(&host_revoked);
    let host_ep_b_clone = Arc::clone(&host_ep_b);
    let ok_task_b = tokio::spawn(async move {
        let incoming = host_ep_b_clone.accept().await.expect("accept");
        host_b_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
    });
    ViewerSessionOrchestrator::new(
        viewer_ep_b,
        host_revoked_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer ok b")
    .connect(
        ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_revoked_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin_b.code().as_bytes().to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "RevokedClient".to_owned(),
            client_os: DeviceOs::Windows,
        },
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("挑战后方法被撤销的拒绝不得误计入防爆破失败");
    ok_task_b.await.expect("join ok b").expect("accept ok b");
}

/// Verifies that when the viewer finds locally that the challenge did not offer the chosen method,
/// it only returns the localized business name,
/// without leaking the Rust enum, without sending `AuthResponse`, and without changing the server's
/// trust or brute-force state.
#[tokio::test]
async fn unoffered_viewer_auth_method_errors_are_localized_without_enum_leaks() {
    let cases = [
        (
            AuthMethod::TrustedPeerKey,
            "Trusted device passwordless access",
        ),
        (AuthMethod::TemporaryPin, "Temporary PIN"),
        (AuthMethod::UnattendedPassword, "Unattended password"),
    ];

    for (method, expected_label) in cases {
        let viewer_id = make_endpoint_id("viewer-localized-method");
        let host_id = make_endpoint_id("host-localized-method");
        let (client, server) = MemoryPeerTransport::pair(viewer_id, host_id.clone());
        let sent_messages = Arc::clone(&client.sent_control_messages);
        let client: Arc<dyn PeerTransport> = Arc::new(client);
        let server: Arc<dyn PeerTransport> = Arc::new(server);
        let request = ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: method,
            credential: b"unused-secret".to_vec(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "LocalizedClient".to_owned(),
            client_os: DeviceOs::Windows,
        };

        let server_task = tokio::spawn(async move {
            let hello = server
                .recv_control()
                .await
                .expect("recv hello")
                .expect("hello message");
            assert!(matches!(hello, ControlMessage::Hello(_)));
            server
                .send_control(&ControlMessage::AuthChallenge {
                    nonce: [0x19; 32],
                    methods: Vec::new(),
                })
                .await
                .expect("send empty challenge");
        });

        let error = nndesk_application::viewer::handshake::execute_viewer_auth(
            &client,
            &request,
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect_err("unoffered method must fail before AuthResponse");
        server_task.await.expect("join challenge server");

        let message = match error {
            AppError::AuthFailed(message) => message,
            other => panic!("期望 AuthFailed，实际：{other:?}"),
        };
        assert_eq!(
            message,
            format!(
                "The host has not enabled the selected authentication method: {expected_label}"
            )
        );
        for enum_name in ["TrustedPeerKey", "TemporaryPin", "UnattendedPassword"] {
            assert!(
                !message.contains(enum_name),
                "错误文本不得泄漏 {enum_name}：{message}"
            );
        }
        assert_eq!(
            sent_messages
                .lock()
                .expect("control log mutex poisoned")
                .len(),
            1,
            "本地拒绝分支只能发送 Hello，不得提交凭据或改变服务端核验状态"
        );
    }
}
