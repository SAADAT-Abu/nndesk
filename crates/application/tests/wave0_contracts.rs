//! Wave 0 应用层契约闭环测试：验证 `AssistAuthMode` 鉴权门控、`HostInfo` 握手透传、
//! H.264 档次协商与跨平台系统端口对象安全性。
//!
//! @author kongweiguang

#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AssistAuthMode, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier,
    DisplayDescriptor, HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator,
    RemotePowerAction, ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, H264ProfileHint,
            InputInjector, VideoEncoder,
        },
        system::{
            AutoStartPort, HostPowerControlPort, PermissionStatus, PlatformPermissionPort,
            PlatformPermissionState, SleepInhibitPort,
        },
        transport::{PeerAddress, TransportEndpoint},
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SessionGeneration, StreamProfile,
    VideoCodecKind,
};
use nndesk_protocol::ReliableInputEvent;

use crate::support::MemoryEndpoint;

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
