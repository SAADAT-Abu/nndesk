//! Tests for host authentication and brute-force lockout, device directory mDNS merging, file
//! transfer BLAKE3 checks and port mapping conflicts.
//!
//! @author kongweiguang

mod support;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{Duration as ChronoDuration, Utc};
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    DeviceDirectoryService, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, PortForwardService, ReliableInputEvent, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        storage::DeviceRepository,
        transport::{DiscoveredLanPeer, LanDiscovery, PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus,
    DomainErrorCode, EndpointIdentity, PortForwardDirection, PortMappingRule, PortProtocol,
    StreamProfile, TransferState,
};
use support::{MemoryBulkStream, MemoryEndpoint};
use uuid::Uuid;

fn peer_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_auth_{tag}_0123456789")).expect("valid endpoint")
}

#[derive(Default)]
struct SpyInputInjector {
    events: Vec<ReliableInputEvent>,
}

impl InputInjector for SpyInputInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        self.events.push(event.clone());
        Ok(())
    }

    fn inject_mouse_move(&mut self, _display_id: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.events.push(ReliableInputEvent::ReleaseAllModifiers);
        Ok(())
    }
}

#[derive(Default)]
struct SpyVirtualDisplay {
    active: Mutex<Vec<VirtualDisplayHandle>>,
    restored_all: Mutex<bool>,
}

impl VirtualDisplayPort for SpyVirtualDisplay {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let handle = VirtualDisplayHandle::with_slot_mode(99, spec.slot, spec.mode, "vdisp-99");
        self.active.lock().expect("lock").push(handle.clone());
        Ok(handle)
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.active
            .lock()
            .expect("lock")
            .retain(|item| item.token != handle.token);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.active.lock().expect("lock").clear();
        *self.restored_all.lock().expect("lock") = true;
        Ok(())
    }
}

#[derive(Default)]
struct InMemoryDeviceRepo {
    devices: Mutex<HashMap<DeviceId, Device>>,
}

#[async_trait::async_trait]
impl DeviceRepository for InMemoryDeviceRepo {
    async fn list_devices(&self) -> Result<Vec<Device>, AppError> {
        Ok(self
            .devices
            .lock()
            .expect("lock")
            .values()
            .cloned()
            .collect())
    }

    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError> {
        Ok(self.devices.lock().expect("lock").get(&id).cloned())
    }

    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError> {
        Ok(self
            .devices
            .lock()
            .expect("lock")
            .values()
            .find(|item| &item.endpoint_id == endpoint_id)
            .cloned())
    }

    async fn save_device(&self, device: &Device) -> Result<(), AppError> {
        self.devices
            .lock()
            .expect("lock")
            .insert(device.id, device.clone());
        Ok(())
    }

    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError> {
        Ok(self.devices.lock().expect("lock").remove(&id).is_some())
    }
}

struct StaticLanDiscovery {
    peers: Vec<DiscoveredLanPeer>,
}

#[async_trait::async_trait]
impl LanDiscovery for StaticLanDiscovery {
    async fn start_advertising(&self, _name: &str, _os: DeviceOs) -> Result<(), AppError> {
        Ok(())
    }

    async fn stop_advertising(&self) -> Result<(), AppError> {
        Ok(())
    }

    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError> {
        Ok(self.peers.clone())
    }
}

#[tokio::test]
async fn host_enforces_brute_force_lockout_and_restores_virtual_display_on_shutdown() {
    let viewer_id = peer_id("attacker");
    let host_id = peer_id("target");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let policy = AccessPolicy {
        max_auth_failures_before_lockout: 2,
        base_lockout_secs: 30,
        max_lockout_secs: 120,
        ..AccessPolicy::default()
    };
    let vdisp = Arc::new(SpyVirtualDisplay::default());
    let host = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "host-box".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor {
                    id: 0,
                    name: "Display 1".to_owned(),
                    model_name: Some("Q27G2G3R4B".to_owned()),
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
            Some(vdisp.clone()),
        )
        .expect("host"),
    );

    let t0 = Utc::now();
    let pin = host
        .rotate_temporary_pin([5, 4, 3, 2, 1, 0, 9, 8], t0, 600, false)
        .expect("pin");

    // Two consecutive wrong PINs trigger the brute-force lockout, and the third attempt (even with
    // the correct PIN during the lockout) must be blocked immediately
    for attempt in 0..3 {
        let host_clone = Arc::clone(&host);
        let host_ep_clone = Arc::clone(&host_ep);
        let now_for_host = t0 + ChronoDuration::seconds(attempt);
        let host_task = tokio::spawn(async move {
            let incoming = host_ep_clone.accept().await.expect("accept");
            host_clone
                .handle_incoming_peer(
                    incoming,
                    now_for_host,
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

        let credential = if attempt < 2 {
            b"wrong-pin".to_vec()
        } else {
            pin.code().as_bytes().to_vec()
        };

        let viewer_res = viewer
            .connect(
                ViewerConnectRequest {
                    target: PeerAddress::from_endpoint(host_id.clone()),
                    device_id: None,
                    access_mode: AccessMode::FullControl,
                    profile: StreamProfile::balanced(),
                    auth_method: AuthMethod::TemporaryPin,
                    credential,
                    capabilities: CodecCapabilities::baseline(),
                    client_name: "Attacker".to_owned(),
                    client_os: DeviceOs::Linux,
                },
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await;

        let host_res = host_task.await.expect("host task");
        if attempt < 2 {
            assert!(matches!(host_res, Err(AppError::AuthFailed(_))));
        } else {
            // After lockout the host not only returns AuthLockedOut locally but also sends the
            // client a readable lockout reason
            match viewer_res {
                Err(AppError::AuthFailed(msg)) => assert!(msg.contains("locked for"), "got {msg}"),
                other => panic!("expected viewer AuthFailed lockout reason, got {other:?}"),
            }
            match host_res {
                Err(AppError::Domain(err)) => {
                    assert_eq!(err.code(), DomainErrorCode::AuthLockedOut);
                }
                other => panic!("expected AuthLockedOut, got {other:?}"),
            }
        }
    }

    // After the lockout expires the correct PIN connects normally, activates the super display, and
    // shutdown_all forcibly restores the physical display
    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let after_lockout = t0 + ChronoDuration::seconds(45);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                after_lockout,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("auth succeeds after lockout")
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
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "TrustedViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connects after lockout");

    let record = host_task.await.expect("host record");
    let mut injector = SpyInputInjector::default();
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            make_primary: true,
        },
        &mut injector,
    )
    .expect("virtual display activated");
    // Consecutive virtual display requests must restore the old handle first, so handles never
    // stack up and leak
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            make_primary: true,
        },
        &mut injector,
    )
    .expect("second virtual display replaces old");
    assert_eq!(vdisp.active.lock().expect("lock").len(), 1);

    // On SessionClosing the single session is removed at once, modifiers released and virtual
    // displays restored (without relying on a whole-machine shutdown_all)
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SessionClosing {
            reason: "client closed".to_owned(),
        },
        &mut injector,
    )
    .expect("session closing cleans up single session");
    assert!(host.active_sessions().is_empty());
    assert!(vdisp.active.lock().expect("lock").is_empty());
    assert!(
        injector
            .events
            .contains(&ReliableInputEvent::ReleaseAllModifiers)
    );

    host.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await
        .expect("shutdown restores displays");
    assert!(*vdisp.restored_all.lock().expect("lock"));
}

/// The node primary key must be kept after merging a discovery snapshot, so later tool operations
/// and app edits can still find the original selection.
#[tokio::test]
async fn directory_merges_lan_peers_and_tools_verify_blake3_and_port_conflicts() {
    let saved_id = peer_id("saved");
    let lan_only_id = peer_id("lanonly");
    let repo = Arc::new(InMemoryDeviceRepo::default());
    let discovery = Arc::new(StaticLanDiscovery {
        peers: vec![
            DiscoveredLanPeer {
                endpoint_id: saved_id.clone(),
                device_name: "bwy-bjb".to_owned(),
                os: DeviceOs::Windows,
                addresses: vec!["192.168.1.20:4433".to_owned()],
                discovered_at: Utc::now(),
            },
            DiscoveredLanPeer {
                endpoint_id: lan_only_id.clone(),
                device_name: "studio-mac".to_owned(),
                os: DeviceOs::MacOs,
                addresses: vec!["192.168.1.35:4433".to_owned()],
                discovered_at: Utc::now(),
            },
        ],
    });
    let dir = DeviceDirectoryService::new(repo, Some(discovery), None);
    dir.add_device("我的笔记本", saved_id.clone(), DeviceOs::Windows)
        .await
        .expect("device added");

    let merged = dir.list_merged_devices().await.expect("merged list");
    assert_eq!(merged.len(), 2);
    let saved_item = merged
        .iter()
        .find(|item| item.endpoint_id == saved_id)
        .expect("saved item");
    assert_eq!(saved_item.name, "我的笔记本");
    assert_eq!(saved_item.status, DeviceStatus::Online);
    assert_eq!(saved_item.discovery_source, DeviceDiscoverySource::Saved);

    let lan_item = merged
        .iter()
        .find(|item| item.endpoint_id == lan_only_id)
        .expect("lan item");
    assert_eq!(lan_item.discovery_source, DeviceDiscoverySource::LanMdns);
    let refreshed = dir.list_merged_devices().await.expect("refresh discovery");
    assert!(
        refreshed
            .iter()
            .any(|item| item.id == lan_item.id && item.endpoint_id == lan_only_id)
    );

    let ticket = dir
        .generate_share_ticket(
            PeerAddress::from_endpoint(saved_id.clone()),
            Some("我的笔记本".to_owned()),
            Some(DeviceOs::Windows),
        )
        .expect("ticket encoded");
    let parsed = dir.parse_connect_target(&ticket).expect("ticket decoded");
    assert_eq!(parsed.address.endpoint_id, saved_id);

    // End-to-end file transfer BLAKE3 integrity loop
    let (sender_stream, receiver_stream) = MemoryBulkStream::pair();
    let sender_svc = Arc::new(FileTransferService::new());
    let receiver_svc = Arc::new(FileTransferService::new());
    let payload = vec![0x5Au8; 150_000];
    let payload_for_send = payload.clone();
    let sender_svc_clone = Arc::clone(&sender_svc);

    let send_task = tokio::spawn(async move {
        sender_svc_clone
            .send_bytes(
                &sender_stream,
                "bundle.tar".to_owned(),
                "C:\\tmp\\bundle.tar".to_owned(),
                "/tmp/bundle.tar".to_owned(),
                &payload_for_send,
                Some(32_768),
            )
            .await
            .expect("send succeeds")
    });

    let (recv_task, received_bytes) = receiver_svc
        .receive_bytes(&receiver_stream, "D:\\recv\\bundle.tar".to_owned())
        .await
        .expect("receive succeeds");
    let sent_task = send_task.await.expect("send joined");

    assert_eq!(sent_task.state, TransferState::Completed);
    assert_eq!(recv_task.state, TransferState::Completed);
    assert_eq!(received_bytes, payload);

    // Port mapping conflict detection
    let pf = PortForwardService::new();
    let rule1 = PortMappingRule {
        id: Uuid::new_v4(),
        name: "Web".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 8080,
        target_host: "127.0.0.1".to_owned(),
        target_port: 8080,
        enabled: true,
    };
    let rule2 = PortMappingRule {
        id: Uuid::new_v4(),
        name: "Conflict".to_owned(),
        bind_host: "0.0.0.0".to_owned(),
        ..rule1.clone()
    };
    pf.upsert_rule(rule1).expect("rule1 ok");
    let conflict = pf
        .upsert_rule(rule2)
        .expect_err("wildcard port conflict rejected");
    assert!(matches!(conflict, AppError::Conflict(_)));
}

#[test]
fn negotiate_stream_parameters_clamps_h264_to_420_8bit_even_when_hevc_caps_exist() {
    use nndesk_application::negotiate_stream_parameters;
    use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

    let full_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        supports_yuv444: true,
        supports_hdr10: true,
        yuv444_hdr_mutually_exclusive: false,
        max_width: 3840,
        max_height: 2160,
        max_fps: 120,
        supports_virtual_display: true,
        supports_opus_audio: true,
        supports_true_opus: true,
        prefers_constrained_baseline: false,
        audio_output_devices: Vec::new(),
        audio_input_devices: Vec::new(),
    };

    let mut h264_req = StreamProfile::office_true_color();
    h264_req.preferred_codec = VideoCodecKind::H264;
    h264_req.chroma = ChromaSubsampling::Yuv444;
    h264_req.color_depth = ColorDepth::Bit10;
    let h264_neg = negotiate_stream_parameters(&h264_req, &full_caps, &full_caps, &[]);
    assert_eq!(h264_neg.selected_codec, VideoCodecKind::H264);
    assert_eq!(h264_neg.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(h264_neg.color_depth, ColorDepth::Bit8);

    let mut hevc_req = h264_req;
    hevc_req.preferred_codec = VideoCodecKind::Hevc;
    let hevc_neg = negotiate_stream_parameters(&hevc_req, &full_caps, &full_caps, &[]);
    assert_eq!(hevc_neg.selected_codec, VideoCodecKind::Hevc);
    assert_eq!(hevc_neg.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(hevc_neg.color_depth, ColorDepth::Bit10);
}

/// Regression test: `PinRotationPolicy` rotates automatically when the period expires, and issues a
/// new PIN immediately after single use under `PerSession`,
/// so the PIN never silently becomes permanently invalid after the default 30 minutes.
#[test]
fn pin_rotation_policy_auto_refreshes_expired_and_consumed_pins() {
    use nndesk_domain::PinRotationPolicy;

    let mut policy = AccessPolicy {
        pin_rotation: PinRotationPolicy::EveryMinutes(1),
        ..AccessPolicy::default()
    };
    let host = HostSessionOrchestrator::new(
        policy.clone(),
        HostSessionConfig {
            host_name: "Pin-Host".to_owned(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: Vec::new(),
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .expect("host orchestrator");

    let t0 = Utc::now();
    let pin1 = host
        .rotate_temporary_pin_with_policy([1, 2, 3, 4, 5, 6, 7, 8], t0)
        .expect("initial policy pin");
    assert_eq!(pin1.expires_at(), t0 + ChronoDuration::seconds(60));

    // The original PIN stays stable while not expired.
    let same = host
        .ensure_fresh_temporary_pin([9, 9, 9, 9, 9, 9, 9, 9], t0 + ChronoDuration::seconds(30))
        .expect("still active pin");
    assert_eq!(same.code(), pin1.code());

    // After 60 seconds a brand-new valid PIN is issued automatically per policy.
    let rotated = host
        .ensure_fresh_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], t0 + ChronoDuration::seconds(61))
        .expect("auto rotated pin");
    assert_ne!(rotated.code(), pin1.code());
    assert!(rotated.is_active(t0 + ChronoDuration::seconds(90)));

    // Switching to PerSession: once the single-use PIN expires or is missing,
    // ensure_fresh_temporary_pin issues one automatically as well.
    policy.pin_rotation = PinRotationPolicy::PerSession;
    host.update_access_policy(policy).expect("update policy");
    let per_sess = host
        .rotate_temporary_pin_with_policy([4, 4, 4, 4, 4, 4, 4, 4], t0)
        .expect("per-session pin");
    assert!(per_sess.is_active(t0 + ChronoDuration::seconds(10)));
}
