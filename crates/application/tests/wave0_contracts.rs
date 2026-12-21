//! Wave 0 应用层契约闭环测试：验证 `AssistAuthMode` 鉴权门控、`HostInfo` 握手透传、
//! H.264 档次协商与跨平台系统端口对象安全性。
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

/// 构造测试用合法节点标识。
fn make_endpoint_id(label: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("node-{label}-01")).expect("valid endpoint id")
}

/// 构造标准测试用被控端会话配置。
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

/// 不同凭据用例之间主动释放桌面槽位，避免把互斥拒绝误判为认证失败。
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

    // 1. UnattendedOnly 下即使内存中存在未过期临时 PIN，PIN 登录也必须被彻底拦截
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

    // 2. UnattendedOnly 下固定无人值守密码应正常放行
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

    // 3. 热切换到 TempPinOnly 后，无人值守密码必须被拦截，而临时 PIN 应立刻生效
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

    // 过期代次更新 HostInfo 必须被拒
    let stale_gen = SessionGeneration(snap.generation.0.saturating_sub(1));
    let stale_err = viewer.update_remote_host_info(
        stale_gen,
        DeviceOs::Windows,
        Some("stale-host".to_owned()),
        HostPlatformCapabilities::default(),
    );
    assert!(matches!(stale_err, Err(AppError::Cancelled(_))));

    // 当前代次增量刷新 HostInfo 应立即体现在 snapshot 中（含真实主机名且拒绝 NNDesk-Host 占位名）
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

    // 验证 Trait 默认方法与动态分发对象安全性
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

/// 验证应用层对 `SetVoiceIntercom` 的权限守卫（观看模式拒绝、完全控制放行）
/// 及 `HostPlatformCapabilities` 缺失 `supports_voice_intercom` 的 JSON 向后兼容反序列化。
#[tokio::test]
async fn view_only_rejects_set_voice_intercom_and_capabilities_json_defaults_false() {
    // 1. JSON 缺字段向后兼容反序列化：`supports_voice_intercom` 缺省必须回退 false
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

    // 2. ViewOnly 会话必须拒绝 SetVoiceIntercom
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
            msg.contains("切换语音对讲"),
            "拒绝原因应包含“切换语音对讲”，实际：{msg}"
        ),
        other => panic!("期望 PermissionDenied，实际：{other:?}"),
    }

    // 3. FullControl 会话放行 SetVoiceIntercom 开/关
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

/// 回归测试：验证 `HostSessionOrchestrator::new` 根据 `policy.allow_unattended`
/// 正确推导初始 `assist_auth_mode`（`false -> TempPinOnly`，`true -> Both`），
/// 且 `set_assist_auth_mode` 同步驱动 `policy.allow_unattended`，后续调用
/// `update_access_policy` 时不会把 `allow_unattended` 覆盖回退导致状态脑裂。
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

    // 3. set_assist_auth_mode(UnattendedOnly) 同步将 policy.allow_unattended 置为 true，
    //    后续 update_access_policy 携带旧的 allow_unattended = false 也不得回退覆盖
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

    // 4. 反向校验：切回 TempPinOnly 后，update_access_policy 携带 allow_unattended = true 也不得回升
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

/// 回归测试：`UnattendedOnly` 且尚未设置无人值守密码（或密码为空）时，
/// 入站握手直接拒绝（返回 `AppError::AuthFailed` 且包含 `"尚未设置无人值守密码"`），
/// 既不下发空 `AuthChallenge`，也不计入防爆破失败次数。
#[tokio::test]
async fn unattended_only_without_password_rejects_before_challenge_and_skips_brute_force() {
    let viewer_id = make_endpoint_id("viewer-unattended-unset");
    let host_id = make_endpoint_id("host-unattended-unset");

    // 故意将失败锁定阈值设为 1：一旦误计入任何防爆破失败，后续合法连接必被锁定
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

    // 场景 1（None）与场景 2（空切片）：均应在预检阶段直接拒绝，不下发空 AuthChallenge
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
                msg.contains("尚未设置无人值守密码"),
                "拒绝消息应包含“尚未设置无人值守密码”，实际：{msg}"
            ),
            other => panic!("期望返回 AppError::AuthFailed，实际：{other:?}"),
        }

        // 客户端侧只应收到拒绝 AuthResult，绝不能收到空 methods 的 AuthChallenge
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
                reason.contains("尚未设置无人值守密码"),
                "下发拒绝原因应包含“尚未设置无人值守密码”，实际：{reason}"
            ),
            other => panic!("不得下发空 AuthChallenge，期望 AuthResult(false)，实际：{other:?}"),
        }
    }

    // 配置合法无人值守密码后，同一 viewer_id 必须直接成功（证明未误记防爆破失败）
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

/// 回归测试：`TrustedDirect` 且 `allow_incoming == false` 时，
/// 即使本机已配置有效临时 PIN 与无人值守密码，挑战下发也只能包含 `AuthMethod::TrustedPeerKey`，
/// 绝不能混入 `TemporaryPin` 或 `UnattendedPassword`。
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

    // 使用 TrustedPeerKey 完成握手收尾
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

/// 回归测试：握手 TOCTOU 防护。
/// 若对端开始握手拿到挑战后、在提交 `AuthResponse` 前服务端关闭 `allow_incoming`
/// 或切换鉴权模式禁用原方法，`handle_incoming_peer` 最终必须拒绝接入，且不会误计入防爆破失败次数。
#[tokio::test]
async fn handshake_toctou_rejects_after_policy_or_mode_change_without_brute_force_penalty() {
    let now = Utc::now();

    // 场景 A：拿到挑战后、提交 AuthResponse 前关闭 allow_incoming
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

    // 挑战发出后、AuthResponse 到达前关闭入站协助开关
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

    // 重新打开 allow_incoming，同一 viewer_a（阈值=1）再次使用有效 PIN 必须直接通过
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

    // 场景 B：拿到挑战后、提交 AuthResponse 前切换 assist_auth_mode 禁用 TemporaryPin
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

    // 挑战发出后、AuthResponse 到达前切换为 UnattendedOnly，禁用 TemporaryPin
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
            reason.contains("已被被控端关闭"),
            "禁用原方法后拒绝消息应明确提示，实际：{reason}"
        ),
        other => panic!("期望 AuthResult(false)，实际：{other:?}"),
    }
    let res_b = host_b_task.await.expect("join b");
    assert!(
        matches!(res_b, Err(AppError::AuthFailed(_))),
        "切换鉴权模式禁用原方法后必须拒绝接入，实际：{res_b:?}"
    );

    // 同一 viewer_b（阈值=1）改用当前允许的无人值守密码接入，验证未触发防爆破锁定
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

/// 回归测试：注入可控时钟后，挑战发出与提交核验之间时间推进导致临时 PIN 或信任过期时，
/// 必须在核验阶段被拒绝，且防爆破锁定时间戳按核验时刻 `verify_now` 计算而非入站基准时间 `now`。
#[tokio::test]
async fn with_clock_rejects_expired_pin_or_trust_at_verify_and_tracks_verify_time_lockout() {
    let t0 = Utc::now();
    let clock_time = Arc::new(Mutex::new(t0));
    let make_clock = {
        let clock_ref = Arc::clone(&clock_time);
        Arc::new(move || *clock_ref.lock().expect("clock mutex poisoned"))
    };

    // 1. 临时 PIN 在挑战发出后、AuthResponse 核验前过期，核验必须拒绝且不触发防爆破锁定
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

    // 挑战已发出但尚未提交 AuthResponse：推进模拟时钟越过 60s 有效期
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

    // 签发新 PIN 后同一对端立即重连应直接放行（证明过期撤销未误记防爆破失败）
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

    // 2. 受信任设备授权在挑战发出后、核验前过期，核验时刻必须按最新时间拒绝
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

    // 推进模拟时钟使信任记录在核验时刻过期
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

    // 3. 验证防爆破锁定时间戳基于 verify_now（t0 + 100s）而非入口 fallback now（t0）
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

    // 挑战发出后推进时钟至 t0 + 100s，再提交错误 PIN：锁定截止应为 (t0 + 100s) + 30s = t0 + 130s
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

    // 推进至 t0 + 110s：若错误使用 t0 则 30s 锁定期早已过去；基于 verify_now(t0 + 100s) 此时仍剩 20s 锁定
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

    // 推进至 t0 + 130s（锁定期刚好届满）后，使用正确 PIN 必须成功解锁接入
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

/// 回归测试：区分“提交挑战未提供的方法（`!method_in_challenge`）”与
/// “提交挑战已提供但核验前被撤销的方法（`method_in_challenge && !method_still_allowed`）”——
/// 前者返回未启用拒绝原因并计入防爆破失败（触发锁定），后者返回方式被关闭原因且不计入防爆破惩罚。
#[tokio::test]
async fn unoffered_vs_revoked_auth_method_produces_distinct_rejection_and_brute_force_behavior() {
    let now = Utc::now();

    // 1. 方法未在 AuthChallenge 中提供（TempPinOnly 下强行提交 UnattendedPassword）：
    //    必须返回“被控端未启用所选鉴权方式”并计入防爆破失败（阈值=1 立即锁定）。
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
    assert_eq!(unoffered_reason, "被控端未启用所选鉴权方式");
    let res_a = task_a.await.expect("join a");
    assert!(
        matches!(res_a, Err(AppError::AuthFailed(ref msg)) if msg == "被控端未启用所选鉴权方式"),
        "未提供的方法必须返回 AuthFailed(被控端未启用所选鉴权方式)，实际：{res_a:?}"
    );

    // 同一对端紧接着改用合法 TemporaryPin 必须被防爆破锁定拦截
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

    // 2. 方法已在 AuthChallenge 中提供（TrustedPeerKey），但在 AuthResponse 核验前信任被撤销：
    //    必须返回“所选鉴权方式已被被控端关闭或当前不可用”且不计入防爆破失败。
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

    // 挑战发出后、核验提交前撤销该对端信任记录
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
    assert_eq!(revoked_reason, "所选鉴权方式已被被控端关闭或当前不可用");
    assert_ne!(revoked_reason, unoffered_reason);
    let res_b = task_b.await.expect("join b");
    assert!(
        matches!(res_b, Err(AppError::AuthFailed(ref msg)) if msg == "所选鉴权方式已被被控端关闭或当前不可用"),
        "挑战后被撤销的方法必须返回 AuthFailed(所选鉴权方式已被被控端关闭或当前不可用)，实际：{res_b:?}"
    );

    // 同一对端紧接着改用仍在挑战列表内的合法 TemporaryPin，应直接通过（未触发防爆破惩罚）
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

/// 验证主控端在本地发现挑战未提供所选方式时只返回中文业务名称，
/// 不泄漏 Rust 枚举、不发送 `AuthResponse`，也不改动服务端信任或防爆破状态。
#[tokio::test]
async fn unoffered_viewer_auth_method_errors_are_localized_without_enum_leaks() {
    let cases = [
        (AuthMethod::TrustedPeerKey, "受信任设备免密接入"),
        (AuthMethod::TemporaryPin, "临时验证码"),
        (AuthMethod::UnattendedPassword, "无人值守密码"),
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
            format!("被控端未启用所选鉴权方式：{expected_label}")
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
