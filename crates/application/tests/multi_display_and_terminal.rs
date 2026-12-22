//! v3 application-layer tests for multi-slot virtual displays, single-connection multi-display
//! subscriptions, high refresh and 4:4:4/HDR exclusive negotiation, audio/PTY ports and the pure
//! terminal grid.
//!
//! @author kongweiguang

#[path = "support/reconnect_harness.rs"]
pub mod reconnect_harness;
#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator, VirtualDisplayMode,
    negotiate_stream_for_display,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    QualityPreset, StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

fn endpoint(name: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_v3_{name}_0123456789")).expect("valid endpoint")
}

#[derive(Default)]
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

struct MultiSlotVirtualDisplaySpy {
    next_id: AtomicU16,
    bare_device_tokens: bool,
    backend_slot: Option<u8>,
    active: Mutex<Vec<VirtualDisplayHandle>>,
    untracked_detached: Mutex<Vec<(u16, String)>>,
    unverifiable_tokens: Mutex<Vec<String>>,
    fail_restore_once: Mutex<bool>,
}

impl Default for MultiSlotVirtualDisplaySpy {
    /// Each double records its own single-display fallback calls and both fault kinds, so
    /// concurrent tests do not affect each other.
    fn default() -> Self {
        Self {
            next_id: AtomicU16::new(100),
            bare_device_tokens: false,
            backend_slot: None,
            active: Mutex::new(Vec::new()),
            untracked_detached: Mutex::new(Vec::new()),
            unverifiable_tokens: Mutex::new(Vec::new()),
            fail_restore_once: Mutex::new(false),
        }
    }
}

impl VirtualDisplayPort for MultiSlotVirtualDisplaySpy {
    /// Follows the requested slot by default and only overrides it when the simulated backend
    /// reassigns, so slot selection and token format can be verified independently.
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let slot = self.backend_slot.unwrap_or(spec.slot);
        let device = format!("\\\\.\\DISPLAY{id}");
        let token = if self.bare_device_tokens {
            device
        } else {
            format!("slot={slot};device={device}")
        };
        let handle = VirtualDisplayHandle::with_slot_mode(id, slot, spec.mode, token);
        self.active.lock().expect("lock").push(handle.clone());
        Ok(handle)
    }

    /// Records detach requests for unregistered displays separately, to detect whether batch
    /// restore wrongly triggers the single-display fallback.
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        self.untracked_detached
            .lock()
            .expect("lock")
            .push((display_id, device_name.to_owned()));
        Ok(())
    }

    /// Unknown identity and transient faults both keep the device for retry; offline is returned
    /// explicitly only when the active table no longer has a matching token.
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        if self
            .unverifiable_tokens
            .lock()
            .expect("lock")
            .iter()
            .any(|t| t == &handle.token)
        {
            return Err(AppError::InvalidState(format!(
                "无法确认虚拟显示器 #{}（{}）的真实设备身份",
                handle.display_id, handle.token
            )));
        }
        {
            let mut fail = self.fail_restore_once.lock().expect("lock");
            if *fail {
                *fail = false;
                return Err(AppError::Internal(
                    "simulated transient restore error".to_owned(),
                ));
            }
        }
        let mut active = self.active.lock().expect("lock");
        let previous_count = active.len();
        active.retain(|item| item.token != handle.token);
        if active.len() == previous_count {
            return Err(AppError::NotFound(
                "virtual display already offline".to_owned(),
            ));
        }
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.active.lock().expect("lock").clear();
        Ok(())
    }
}

fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("显示屏 {}", id + 1),
        model_name: Some(format!("MON-{id}")),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        x: i32::from(id) * 2560,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

#[tokio::test]
async fn host_supports_3_extend_virtual_displays_5_total_cap_super_screen_and_multi_subscription() {
    let viewer_id = endpoint("viewer_multi");
    let host_id = endpoint("host_multi");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    host_caps.max_fps = 144;
    host_caps.max_width = 3840;
    host_caps.max_height = 2160;

    // Start with 2 physical displays: at most 3 more extended virtual displays may be attached (2 +
    // 3 = 5 displays in total)
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-vdd-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true), physical_display(1, false)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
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
                client_name: "MultiScreenViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");

    let record = accept_task.await.expect("record");
    let mut injector = NoopInjector;

    // Attach 3 extended virtual displays in a row (slots 0, 1, 2), never tearing down an earlier
    // slot!
    for slot in 0..3u8 {
        host.handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("attach extend slot");
    }
    let active_handles = host.session_virtual_displays(record.session_id);
    assert_eq!(active_handles.len(), 3);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 3);

    // Out-of-range slot 3 (the 4th extended display) must be refused with an explicit error
    let over_err = host
        .handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 3,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect_err("4th extend slot must fail");
    assert!(matches!(over_err, AppError::InvalidState(_)));

    // Single-connection multi-display window subscriptions: subscribe to the 1st extended display
    // and the physical secondary display; closing the secondary only unsubscribes without dropping
    // the main connection
    let middle_vdd_id = active_handles[1].display_id;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SubscribeDisplay {
            display_id: middle_vdd_id,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )
    .expect("subscribe secondary display");
    assert!(
        host.subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    // Detach the middle slot's virtual display alone; the other 2 virtual displays stay intact and
    // their subscriptions are cleaned up automatically
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay {
            display_id: middle_vdd_id,
        },
        &mut injector,
    )
    .expect("detach single virtual display");
    assert_eq!(host.session_virtual_displays(record.session_id).len(), 2);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 2);
    assert!(
        !host
            .subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    // When physical displays grow to 4 (4 physical + 2 existing virtual -> clear and retest first:
    // with 4 physical displays, attaching the 2nd extended virtual display hits the 5-display cap)
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("restore all");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());

    host.update_displays(vec![
        physical_display(0, true),
        physical_display(1, false),
        physical_display(2, false),
        physical_display(3, false),
    ]);
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("5th total display allowed");
    let total_cap_err = host
        .handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 1,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect_err("6th total display must be rejected");
    assert!(matches!(total_cap_err, AppError::InvalidState(_)));

    // Switching into the exclusive super display: extended virtual displays are detached
    // automatically, keeping only 1 super display handle
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )
    .expect("switch to super screen");
    let super_handles = host.session_virtual_displays(record.session_id);
    assert_eq!(super_handles.len(), 1);
    assert_eq!(
        super_handles[0].mode,
        VirtualDisplayMode::SuperScreenExclusive
    );

    // On session disconnect, everything is cleared automatically and the physical topology restored
    host.disconnect_session(
        record.session_id,
        "test done",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect cleans up");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

#[test]
fn stream_negotiation_unlocks_144hz_for_virtual_display_and_arbitrates_444_hdr_exclusivity() {
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    caps.yuv444_hdr_mutually_exclusive = true;
    caps.supports_virtual_display = true;
    caps.max_fps = 144;
    caps.max_width = 3840;
    caps.max_height = 2160;

    // Even if the enumerated physical primary is only 60Hz, a 144fps request must be allowed as
    // long as the host supports high-refresh virtual displays!
    let game_req = StreamProfile::high_refresh_game();
    let neg_high_fps = negotiate_stream_for_display(
        &game_req,
        None,
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_high_fps.target_fps, 144);
    assert!(neg_high_fps.true_opus_enabled);

    // Hardware declares 4:4:4 and 10-bit HDR mutually exclusive: turning on HDR on top of true
    // color -> switches automatically to regular color 4:2:0 + Bit10 with an explicit reason
    let prev_true_color = StreamProfile::office_true_color();
    let mut both_req = prev_true_color.clone();
    both_req.quality_preset = QualityPreset::Custom;
    both_req.color_depth = ColorDepth::Bit10;
    let neg_prefer_hdr = negotiate_stream_for_display(
        &both_req,
        Some(&prev_true_color),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_hdr.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(neg_prefer_hdr.color_depth, ColorDepth::Bit10);
    assert!(
        neg_prefer_hdr
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("HDR"))
    );

    // Turning on true color 4:4:4 on top of HDR -> turns off HDR automatically, keeping Yuv444 +
    // Bit8 with an explicit reason
    let prev_hdr = StreamProfile::ultra_hdr();
    let mut toggle_444 = prev_hdr.clone();
    toggle_444.quality_preset = QualityPreset::Custom;
    toggle_444.chroma = ChromaSubsampling::Yuv444;
    let neg_prefer_444 = negotiate_stream_for_display(
        &toggle_444,
        Some(&prev_hdr),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_444.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(neg_prefer_444.color_depth, ColorDepth::Bit8);
    assert!(
        neg_prefer_444
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("true color"))
    );
}

fn virtual_display_desc(id: u16, device_name: &str) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: device_name.to_owned(),
        model_name: Some("Virtual Display".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 1024 + i32::from(id) * 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

async fn connect_test_session(
    host: &Arc<HostSessionOrchestrator>,
    host_tag: &str,
    viewer_tag: &str,
    pin_code: &str,
) -> nndesk_application::HostSessionRecord {
    let viewer_id = endpoint(viewer_tag);
    let host_id = endpoint(host_tag);
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_clone = Arc::clone(host);
    let now = Utc::now();
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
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
                credential: pin_code.as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: viewer_tag.to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");

    accept_task.await.expect("record")
}

/// Regression lock for the root cause of virtual display ID drift:
/// 1. When the initial `handle.display_id` returned by the driver differs from the real DXGI
///    `display_id`, it can be detached exactly after alignment via `rebind_virtual_display_id`;
/// 2. When detaching the 1st virtual display shifts the 2nd virtual display's DXGI ID from 2 to 1,
///    `update_displays` corrects handle IDs, the active display and window subscriptions by device
///    name.
/// 3. When the old device goes offline first but its slot is not yet released, closing the new
///    device reusing that ID must hit the current device name.
#[tokio::test]
async fn rebind_and_reconcile_virtual_display_ids_allow_clean_detach() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-server-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("pin");
    let record = connect_test_session(&host, "host_win_srv", "viewer_win_srv", pin.code()).await;

    let mut injector = NoopInjector;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach vdd #1");
    let first_handle_id = host
        .active_display_id(record.session_id)
        .expect("active id");
    assert_eq!(first_handle_id, 100);
    assert!(host.rebind_virtual_display_id(record.session_id, first_handle_id, 1));
    assert_eq!(host.active_display_id(record.session_id), Some(1));

    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 1,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach vdd #2");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY100"),
        virtual_display_desc(2, "\\\\.\\DISPLAY101"),
    ]);
    assert_eq!(host.active_display_id(record.session_id), Some(2));

    host.handle_control_message(
        record.session_id,
        &ControlMessage::SubscribeDisplay {
            display_id: 2,
            profile: StreamProfile::balanced(),
        },
        &mut injector,
    )
    .expect("subscribe shifted target");

    // Close virtual display #1 (DXGI ID=1)
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("detach rebound vdd #1");
    assert_eq!(host.session_virtual_displays(record.session_id).len(), 1);

    // DXGI refreshes the topology: the remaining DISPLAY101 shifts from ID=2 to ID=1
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY101"),
    ]);
    assert_eq!(host.active_display_id(record.session_id), Some(1));
    assert!(host.subscribed_displays(record.session_id).contains_key(&1));

    // Close virtual display #1 again (formerly DISPLAY101)
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("detach shifted vdd #2 at id 1");
    assert!(host.session_virtual_displays(record.session_id).is_empty());
    assert!(spy_vdd.active.lock().expect("lock").is_empty());

    for slot in [0, 1] {
        host.handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("attach before external removal");
    }
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(102, "\\\\.\\DISPLAY103"),
    ]);
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 102 },
        &mut injector,
    )
    .expect("detach live device despite stale slot");
    assert_eq!(host.session_virtual_displays(record.session_id)[0].slot, 0);
    assert_eq!(spy_vdd.active.lock().expect("lock")[0].slot, 0);
}

/// Names synthesized by the host differ from port tokens; only a full placeholder description may
/// be closed by the original session as a managed handle.
#[tokio::test]
async fn request_virtual_display_detaches_host_placeholder_only_for_its_owner() {
    let port = reconnect_harness::SpyVirtualDisplayPort::new();
    let host = reconnect_harness::build_host(port.clone());
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let owner = connect_test_session(&host, "host_owner", "viewer_owner", pin.code()).await;
    let other = connect_test_session(&host, "host_other", "viewer_other", pin.code()).await;
    host.handle_control_message(
        owner.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        },
        &mut NoopInjector,
    )
    .expect("create managed display");
    let display_id = host.active_display_id(owner.session_id).expect("active id");
    let detach = ControlMessage::DetachVirtualDisplay { display_id };
    let mut placeholder =
        virtual_display_desc(display_id, &format!("NNDesk Virtual Display #{display_id}"));
    placeholder.is_primary = true;
    placeholder.model_name = Some("nnDesk Virtual".to_owned());
    let mut real = placeholder.clone();
    real.name = "\\\\.\\DISPLAY999".to_owned();
    let mut wrong_model = placeholder.clone();
    wrong_model.model_name = None;
    for mismatched in [real, wrong_model] {
        host.update_displays(vec![physical_display(0, false), mismatched]);
        let error = host
            .handle_control_message(owner.session_id, &detach, &mut NoopInjector)
            .expect_err("mismatched identity");
        assert!(matches!(error, AppError::Conflict(_)));
    }
    host.update_displays(vec![physical_display(0, false), placeholder]);
    let denied = host.handle_control_message(other.session_id, &detach, &mut NoopInjector);
    assert!(port.active_specs().contains_key(&display_id));
    host.handle_control_message(owner.session_id, &detach, &mut NoopInjector)
        .expect("owner detaches synthesized display via original handle");
    assert!(matches!(denied, Err(AppError::Conflict(_))));
    assert!(port.active_specs().is_empty());
    assert!(host.session_virtual_displays(owner.session_id).is_empty());
    assert_eq!(host.displays(), vec![physical_display(0, true)]);
}

/// Regression lock for fallback detach of pre-existing/orphaned virtual displays and cross-session
/// isolation:
/// - an orphaned display owned by no one may only be closed by an explicit single-display close,
///   and batch restore must skip it;
/// - if the virtual display belongs to another active session, `AppError::Conflict` must be
///   returned to refuse the unauthorized close.
#[tokio::test]
async fn detach_and_restore_untracked_virtual_display_respects_session_isolation() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-server-orphan".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![
                    physical_display(0, true),
                    virtual_display_desc(1, "\\\\.\\DISPLAY2"),
                ],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([2, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin");
    let session_a = connect_test_session(&host, "host_orphan_a", "viewer_a", pin.code()).await;
    let session_b = connect_test_session(&host, "host_orphan_b", "viewer_b", pin.code()).await;

    let mut injector = NoopInjector;
    // Session B attached its own virtual display (driver-assigned ID=100)
    host.handle_control_message(
        session_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("session B attach");
    let b_id = host.active_display_id(session_b.session_id).expect("b id");

    // Session A tries to close the virtual display held by session B -> must be refused by
    // cross-session isolation
    let conflict = host
        .handle_control_message(
            session_a.session_id,
            &ControlMessage::DetachVirtualDisplay { display_id: b_id },
            &mut injector,
        )
        .expect_err("must reject detaching another session's virtual display");
    assert!(matches!(conflict, AppError::Conflict(_)));

    // Session A alone closes the unclaimed orphaned virtual display #1 (\\\\.\\DISPLAY2) -> the
    // fallback detach succeeds and it is removed from the topology
    host.handle_control_message(
        session_a.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("detach untracked preexisting virtual display");
    assert_eq!(
        spy_vdd.untracked_detached.lock().expect("lock").as_slice(),
        &[(1, "\\\\.\\DISPLAY2".to_owned())]
    );
    assert!(!host.displays().iter().any(|d| d.id == 1 && d.is_virtual));

    // After session B releases its own virtual display, if the host topology still has an orphaned
    // virtual display of unknown ownership:
    // batch `RestoreDisplays` must not blindly tear down displays of unknown ownership; that is
    // left to an explicit single-display `DetachVirtualDisplay` by the user.
    host.handle_control_message(
        session_b.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: b_id },
        &mut injector,
    )
    .expect("session B detach own");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY3"),
    ]);
    host.handle_control_message(
        session_a.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("restore displays skips unowned virtual display");
    assert_eq!(
        spy_vdd.untracked_detached.lock().expect("lock").as_slice(),
        &[(1, "\\\\.\\DISPLAY2".to_owned())]
    );
    assert!(
        host.displays().iter().any(|d| d.id == 1 && d.is_virtual),
        "RestoreDisplays 不应删除未确认归属的虚拟屏"
    );

    // Only when the user explicitly closes #1 (\\.\DISPLAY3) is the fallback detach done precisely
    // by device name
    host.handle_control_message(
        session_a.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("explicit single-display detach succeeds");
    assert_eq!(
        spy_vdd.untracked_detached.lock().expect("lock").as_slice(),
        &[
            (1, "\\\\.\\DISPLAY2".to_owned()),
            (1, "\\\\.\\DISPLAY3".to_owned()),
        ]
    );
    assert!(!host.displays().iter().any(|d| d.is_virtual));
}

/// Regression lock for cross-process isolation: when two independent host instances each hold a
/// virtual display,
/// process A running `RestoreDisplays` only detaches displays confirmed as owned by process A,
/// never tearing down the virtual display process B is using.
#[tokio::test]
async fn restore_displays_does_not_detach_virtual_display_owned_by_another_process() {
    let shared_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;

    let build_host = |name: &str| {
        Arc::new(
            HostSessionOrchestrator::new(
                AccessPolicy::default(),
                HostSessionConfig {
                    host_name: name.to_owned(),
                    host_os: DeviceOs::Windows,
                    capabilities: host_caps.clone(),
                    displays: vec![physical_display(0, true)],
                    default_profile: StreamProfile::balanced(),
                },
                Arc::new(DefaultHostAuthVerifier),
                Some(shared_vdd.clone()),
            )
            .expect("create host"),
        )
    };
    let host_proc_a = build_host("proc-a");
    let host_proc_b = build_host("proc-b");
    let pin_a = host_proc_a
        .rotate_temporary_pin([3, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin a");
    let pin_b = host_proc_b
        .rotate_temporary_pin([4, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin b");
    let sess_a = connect_test_session(&host_proc_a, "host_pa", "viewer_pa", pin_a.code()).await;
    let sess_b = connect_test_session(&host_proc_b, "host_pb", "viewer_pb", pin_b.code()).await;

    let mut injector = NoopInjector;
    // Process A and process B each attach a virtual display
    host_proc_a
        .handle_control_message(
            sess_a.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("proc A attach");
    host_proc_b
        .handle_control_message(
            sess_b.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("proc B attach");
    let id_a = host_proc_a
        .active_display_id(sess_a.session_id)
        .expect("id a");
    let id_b = host_proc_b
        .active_display_id(sess_b.session_id)
        .expect("id b");

    // Both processes can see both online virtual displays in the system topology enumeration
    let combined_topology = vec![
        physical_display(0, true),
        virtual_display_desc(id_a, &format!("\\\\.\\DISPLAY{id_a}")),
        virtual_display_desc(id_b, &format!("\\\\.\\DISPLAY{id_b}")),
    ];
    host_proc_a.update_displays(combined_topology.clone());
    host_proc_b.update_displays(combined_topology);

    // Process A runs RestoreDisplays twice (the first clears its own display; the second has no own
    // handles left but process B's virtual display is still in the topology)
    host_proc_a
        .handle_control_message(
            sess_a.session_id,
            &ControlMessage::RestoreDisplays,
            &mut injector,
        )
        .expect("proc A first restore");
    host_proc_a
        .handle_control_message(
            sess_a.session_id,
            &ControlMessage::RestoreDisplays,
            &mut injector,
        )
        .expect("proc A second restore");

    // The virtual display held by process B must stay intact in the underlying active table, and no
    // untracked detach may be triggered
    let remaining_active: Vec<u16> = shared_vdd
        .active
        .lock()
        .expect("lock")
        .iter()
        .map(|h| h.display_id)
        .collect();
    assert_eq!(remaining_active, vec![id_b]);
    assert!(
        shared_vdd
            .untracked_detached
            .lock()
            .expect("lock")
            .is_empty()
    );
}

/// When the same ID points to different devices over time, an old handle must not delete the new
/// device's cache and subscriptions, nor bypass other sessions' ownership checks.
#[tokio::test]
async fn stale_owned_id_cannot_detach_or_unsubscribe_another_sessions_display() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut capabilities = CodecCapabilities::baseline();
    capabilities.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-reused-id".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    let pin = host
        .rotate_temporary_pin([6, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin");
    let first = connect_test_session(&host, "host_old", "viewer_old", pin.code()).await;
    let second = connect_test_session(&host, "host_new", "viewer_new", pin.code()).await;
    let mut injector = NoopInjector;
    for (session_id, slot) in [(first.session_id, 0), (second.session_id, 1)] {
        host.handle_control_message(
            session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("attach");
    }
    let reused = virtual_display_desc(100, "\\\\.\\DISPLAY101");
    host.update_displays(vec![physical_display(0, true), reused.clone()]);
    host.handle_control_message(
        first.session_id,
        &ControlMessage::SubscribeDisplay {
            display_id: reused.id,
            profile: StreamProfile::balanced(),
        },
        &mut injector,
    )
    .expect("subscribe to current device");
    let error = host
        .handle_control_message(
            first.session_id,
            &ControlMessage::DetachVirtualDisplay {
                display_id: reused.id,
            },
            &mut injector,
        )
        .expect_err("stale local slot must not override live ownership");
    assert!(matches!(error, AppError::Conflict(_)));
    host.handle_control_message(
        first.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("restore old token only");
    assert_eq!(host.displays(), vec![physical_display(0, true), reused]);
    assert!(
        host.subscribed_displays(first.session_id)
            .contains_key(&100)
    );
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);
    assert!(host.session_virtual_displays(first.session_id).is_empty());
    assert_eq!(host.session_virtual_displays(second.session_id).len(), 1);
}

/// Regression lock for partial failure semantics of batch `RestoreDisplays`:
/// when one virtual display detaches successfully and another's backend reports its identity cannot
/// be confirmed (`InvalidState`),
/// only the successful item's subscriptions and cached topology are removed, the unconfirmable
/// item's state is kept fully and an explicit error is returned.
/// The retry handle must be kept after the failed device goes offline, but the active picture and
/// negotiation must return to the online primary display.
#[tokio::test]
async fn restore_displays_partial_failure_keeps_unverifiable_display_and_removes_succeeded() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-partial-restore".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );

    let pin = host
        .rotate_temporary_pin([5, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 600, false)
        .expect("pin");
    let session = connect_test_session(&host, "host_partial", "viewer_partial", pin.code()).await;
    let mut injector = NoopInjector;

    // Attach two extended virtual displays and subscribe to each one's window stream
    host.handle_control_message(
        session.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach slot 0");
    let id_ok = host.active_display_id(session.session_id).expect("id ok");

    host.handle_control_message(
        session.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 1,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach slot 1");
    let id_unverifiable = host
        .active_display_id(session.session_id)
        .expect("id unverifiable");

    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(id_ok, &format!("\\\\.\\DISPLAY{id_ok}")),
        virtual_display_desc(id_unverifiable, &format!("\\\\.\\DISPLAY{id_unverifiable}")),
    ]);
    for vid in [id_ok, id_unverifiable] {
        host.handle_control_message(
            session.session_id,
            &ControlMessage::SubscribeDisplay {
                display_id: vid,
                profile: StreamProfile::balanced(),
            },
            &mut injector,
        )
        .expect("subscribe display");
    }

    // Simulate that the backend identity of the slot 1 handle cannot be verified (returns
    // InvalidState)
    let unverifiable_token = spy_vdd
        .active
        .lock()
        .expect("lock")
        .iter()
        .find(|h| h.display_id == id_unverifiable)
        .expect("handle exists")
        .token
        .clone();
    spy_vdd
        .unverifiable_tokens
        .lock()
        .expect("lock")
        .push(unverifiable_token);

    let err = host
        .handle_control_message(
            session.session_id,
            &ControlMessage::RestoreDisplays,
            &mut injector,
        )
        .expect_err("partial failure must return explicit error");
    assert!(matches!(err, AppError::InvalidState(_)));

    // The successful item id_ok has been detached and removed from the cached topology and
    // subscriptions; the unconfirmable item id_unverifiable is kept fully
    assert!(
        !host.displays().iter().any(|d| d.id == id_ok),
        "成功卸载项应从缓存拓扑移除"
    );
    assert!(
        host.displays().iter().any(|d| d.id == id_unverifiable),
        "身份无法确认项必须保留在缓存拓扑中"
    );
    let record = host
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == session.session_id)
        .expect("session record");
    assert!(!record.subscribed_displays.contains_key(&id_ok));
    assert!(record.subscribed_displays.contains_key(&id_unverifiable));
    assert_eq!(record.active_display_id, id_unverifiable);

    host.update_displays(vec![physical_display(0, true)]);
    let error = host
        .handle_control_message(
            session.session_id,
            &ControlMessage::RestoreDisplays,
            &mut injector,
        )
        .expect_err("offline handle still needs a confirmed teardown");
    assert!(matches!(error, AppError::InvalidState(_)));
    let fallback = host.active_sessions().pop().expect("session after retry");
    assert_eq!(fallback.active_display_id, 0);
    assert_eq!(fallback.negotiated.display_id, 0);
    assert!(fallback.subscribed_displays.contains_key(&id_unverifiable));
    assert_eq!(host.session_virtual_displays(session.session_id).len(), 1);

    spy_vdd.unverifiable_tokens.lock().expect("lock").clear();
    host.handle_control_message(
        session.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("retry failed slot");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
    assert!(host.session_virtual_displays(session.session_id).is_empty());
    assert!(
        !host
            .subscribed_displays(session.session_id)
            .contains_key(&id_unverifiable)
    );
}

/// Disconnect and revocation share a real handshake and two online displays, avoiding bypassing
/// ownership checks by modifying host internals directly.
async fn connected_host_for_teardown(
    spy: Arc<MultiSlotVirtualDisplaySpy>,
) -> (
    Arc<HostSessionOrchestrator>,
    nndesk_domain::SessionId,
    String,
) {
    let mut capabilities = CodecCapabilities::baseline();
    capabilities.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "teardown".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy),
        )
        .expect("create host"),
    );
    let pin = host
        .rotate_temporary_pin([9, 4, 3, 2, 1, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let session = connect_test_session(&host, "host_close", "viewer_close", pin.code()).await;
    for slot in [0, 1] {
        host.handle_control_message(
            session.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut NoopInjector,
        )
        .expect("attach");
    }
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY100"),
        virtual_display_desc(2, "\\\\.\\DISPLAY101"),
    ]);
    (host, session.session_id, pin.code().to_owned())
}

/// If the first item of the reverse-order detach fails, the remaining displays must still be
/// handled, and later handshake retries must not clear a device that reused the old ID.
#[tokio::test]
async fn disconnect_preserves_failed_display_until_retry_without_purging_reused_id() {
    let spy = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let (host, session_id, pin) = connected_host_for_teardown(spy.clone()).await;
    *spy.fail_restore_once.lock().expect("lock") = true;
    let error = host
        .handle_control_message(
            session_id,
            &ControlMessage::SessionClosing {
                reason: "disconnect".to_owned(),
            },
            &mut NoopInjector,
        )
        .expect_err("driver failure must reach caller");
    assert!(
        matches!(error, AppError::Internal(reason) if reason == "simulated transient restore error")
    );
    assert_eq!(spy.active.lock().expect("lock").len(), 1);
    assert_eq!(
        host.displays(),
        vec![
            physical_display(0, true),
            virtual_display_desc(2, "\\\\.\\DISPLAY101")
        ]
    );
    let pending = host.retained_virtual_displays();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].device_name(), Some("\\\\.\\DISPLAY101"));

    let reused = virtual_display_desc(2, "\\\\.\\OTHER");
    host.update_displays(vec![physical_display(0, true), reused.clone()]);
    let next = connect_test_session(&host, "host_retry", "viewer_retry", &pin).await;
    assert!(host.session_virtual_displays(next.session_id).is_empty());
    assert!(host.retained_virtual_displays().is_empty());
    assert!(spy.active.lock().expect("lock").is_empty());
    assert_eq!(host.displays(), vec![physical_display(0, true), reused]);
}

/// Before the network drop one device was already offline but still cached and another reused its
/// old ID; cleanup may only remove the cache entry whose device name matches.
#[tokio::test]
async fn network_disconnect_purges_confirmed_offline_device_but_not_reused_id() {
    let spy = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let (host, session_id, _) = connected_host_for_teardown(spy.clone()).await;
    let reused = virtual_display_desc(1, "\\\\.\\OTHER");
    host.update_displays(vec![
        physical_display(0, true),
        reused.clone(),
        virtual_display_desc(2, "\\\\.\\display101"),
    ]);
    spy.active
        .lock()
        .expect("lock")
        .retain(|handle| handle.slot != 1);
    assert!(
        host.disconnect_session(
            session_id,
            "network drop",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect("confirmed offline is idempotent")
    );
    assert_eq!(host.displays(), vec![physical_display(0, true), reused]);
    assert!(host.retained_virtual_displays().is_empty());
    assert!(spy.active.lock().expect("lock").is_empty());
}

/// A super display passed by device name also has a stable identity, so the only virtual primary
/// that reused its ID before the disconnect must be kept.
#[tokio::test]
async fn disconnect_preserves_replacement_primary_for_bare_device_token() {
    let spy = Arc::new(MultiSlotVirtualDisplaySpy {
        bare_device_tokens: true,
        ..Default::default()
    });
    let (host, session_id, _) = connected_host_for_teardown(spy.clone()).await;
    host.handle_control_message(
        session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut NoopInjector,
    )
    .expect("attach exclusive display");
    let id = host.active_display_id(session_id).expect("exclusive id");
    let mut replacement = virtual_display_desc(id, "\\\\.\\DISPLAY999");
    replacement.is_primary = true;
    host.update_displays(vec![replacement.clone()]);
    host.handle_control_message(
        session_id,
        &ControlMessage::SessionClosing {
            reason: "disconnect".to_owned(),
        },
        &mut NoopInjector,
    )
    .expect("detach original display");
    assert!(spy.active.lock().expect("lock").is_empty());
    assert_eq!(host.displays(), vec![replacement]);
}

/// When forced revocation hits a persistent fault, the resident switch must not let the next
/// session take over, and the handshake must still retry cleanup after the fault clears.
#[tokio::test]
async fn revoked_displays_retry_without_becoming_adoptable() {
    let spy = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let (host, session_id, pin) = connected_host_for_teardown(spy.clone()).await;
    host.set_keep_virtual_displays_on_disconnect(true);
    let token = spy.active.lock().expect("lock")[0].token.clone();
    spy.unverifiable_tokens.lock().expect("lock").push(token);
    let error = host
        .revoke_session(
            session_id,
            "revoke",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect_err("revoke must report driver failure");
    assert!(matches!(error, AppError::InvalidState(_)));
    assert!(host.retained_virtual_displays().is_empty());
    let next = connect_test_session(&host, "host_revoked", "viewer_revoked", &pin).await;
    assert!(host.session_virtual_displays(next.session_id).is_empty());
    assert_eq!(spy.active.lock().expect("lock").len(), 1);
    assert_eq!(
        host.displays(),
        vec![
            physical_display(0, true),
            virtual_display_desc(1, "\\\\.\\DISPLAY100")
        ]
    );

    spy.unverifiable_tokens.lock().expect("lock").clear();
    let last = connect_test_session(&host, "host_final", "viewer_final", &pin).await;
    assert!(host.session_virtual_displays(last.session_id).is_empty());
    assert!(spy.active.lock().expect("lock").is_empty());
    assert_eq!(host.displays(), vec![physical_display(0, true)]);
}

/// Verifies the "keep virtual displays after remote control disconnects" switch:
/// - when on, `SessionClosing` skips the detach and stashes the virtual displays in
///   `retained_virtual_displays`;
/// - when a new session later reconnects, they are re-adopted automatically by aligning the live
///   `display_id` by device name, supporting manual close or retention again on the next
///   disconnect;
/// - when the switch is off (the default), virtual displays are detached on disconnect.
#[tokio::test]
async fn keep_virtual_displays_on_disconnect_retains_and_readopts_on_reconnect() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-server-persistent".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    assert!(!host.keep_virtual_displays_on_disconnect());
    host.set_keep_virtual_displays_on_disconnect(true);
    assert!(host.keep_virtual_displays_on_disconnect());

    let pin = host
        .rotate_temporary_pin([7, 7, 7, 7, 1, 2, 3, 4], Utc::now(), 600, false)
        .expect("pin");
    let session_1 = connect_test_session(&host, "host_keep_1", "viewer_keep_1", pin.code()).await;

    let mut injector = NoopInjector;
    host.handle_control_message(
        session_1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach vdd");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // Simulates the host's live topology (device name in the driver handle token is \\.\DISPLAY100,
    // live DXGI ID is 1)
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY100"),
    ]);

    // Session 1 disconnects normally: since resident virtual displays are on, the underlying driver
    // must not detach, and the handle moves into retained_virtual_displays
    host.handle_control_message(
        session_1.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("session 1 closing");
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // Session 2 reconnects: the retained virtual display is re-adopted automatically, aligned to
    // live ID=1 by device name, and written into the window subscription snapshot
    let session_2 = connect_test_session(&host, "host_keep_2", "viewer_keep_2", pin.code()).await;
    assert!(host.retained_virtual_displays().is_empty());
    let adopted = host.session_virtual_displays(session_2.session_id);
    assert_eq!(adopted.len(), 1);
    assert_eq!(adopted[0].display_id, 1);
    assert!(
        session_2.subscribed_displays.contains_key(&1),
        "重连纳管保留虚拟屏后必须同步写入 HostSessionRecord.subscribed_displays"
    );
    assert!(
        host.subscribed_displays(session_2.session_id)
            .contains_key(&1)
    );

    // Simulate an abnormal control channel drop (network loss, calling disconnect_session directly
    // without receiving SessionClosing):
    // with the resident switch on, manual virtual displays should still be kept and taken over
    // seamlessly on the next reconnect.
    host.disconnect_session(
        session_2.session_id,
        "control channel ended",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("network drop disconnect");
    assert_eq!(
        spy_vdd.active.lock().expect("lock").len(),
        1,
        "断网通道结束时开启常驻的手动虚拟屏必须保留，不得销毁"
    );
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // Reconnect after the network drop: the retained virtual display should be taken over again
    // automatically and the window subscriptions synced
    let session_2b =
        connect_test_session(&host, "host_keep_2b", "viewer_keep_2b", pin.code()).await;
    assert!(host.retained_virtual_displays().is_empty());
    let adopted_after_drop = host.session_virtual_displays(session_2b.session_id);
    assert_eq!(adopted_after_drop.len(), 1);
    assert_eq!(adopted_after_drop[0].display_id, 1);
    assert!(
        session_2b.subscribed_displays.contains_key(&1),
        "断网重连接管后必须同步写入分窗订阅"
    );

    // The host actively revokes/kicks the remote session (revoke_session): even with the resident
    // switch on it must force a detach, so the kicked peer's desktop cannot be inherited
    host.revoke_session(
        session_2b.session_id,
        "revoked by host",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("host revoke session");
    assert!(
        spy_vdd.active.lock().expect("lock").is_empty(),
        "宿主主动撤销会话必须强制卸载该会话虚拟屏"
    );
    assert!(host.retained_virtual_displays().is_empty());

    // Reconnect after turning the switch off: previously retained virtual display handles are no
    // longer adopted but cleaned up automatically
    let session_3 = connect_test_session(&host, "host_keep_3", "viewer_keep_3", pin.code()).await;
    host.handle_control_message(
        session_3.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("s3 attach");
    host.handle_control_message(
        session_3.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("s3 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);

    host.set_keep_virtual_displays_on_disconnect(false);
    let session_4 = connect_test_session(&host, "host_keep_4", "viewer_keep_4", pin.code()).await;
    assert!(
        host.session_virtual_displays(session_4.session_id)
            .is_empty()
    );
    assert!(host.retained_virtual_displays().is_empty());
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

/// Regression lock for the safety boundaries of resident virtual display reconnect adoption and
/// explicit restore:
/// 1. Device offline: the original virtual display was removed externally after the disconnect;
///    reconnect never blindly adopts by old ID and discards the invalid handle automatically;
/// 2. ID reuse: after the original virtual display went offline, another virtual display with a
///    different device name reused the same numeric ID; reconnect never adopts the new display by
///    mistake;
/// 3. Slot conflict: when another active session holds the same slot, reconnect never takes over,
///    and the original retained handle stays in `retained_virtual_displays` without being lost.
/// 4. Same-slot restore: a failed stashed display must not move into this session, and retries must
///    not clear a device that reused the old ID.
/// 5. Explicitly closing a stashed display must detach by handle; failures may be retried, and
///    success must leave no record that could be taken over again.
#[tokio::test]
async fn keep_virtual_displays_readopt_rejects_offline_id_reuse_and_preserves_slot_conflicts() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-server-readopt-safety".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    host.set_keep_virtual_displays_on_disconnect(true);

    let pin = host
        .rotate_temporary_pin([5, 4, 3, 2, 1, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let mut injector = NoopInjector;

    // Scenarios 1 & 2: device offline + old ID reused by another virtual display with a different
    // device name
    let s1 = connect_test_session(&host, "host_safe_1", "viewer_safe_1", pin.code()).await;
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("s1 attach");
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::SessionClosing {
            reason: "disconnect".to_owned(),
        },
        &mut injector,
    )
    .expect("s1 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // The original device \\.\DISPLAY100 is offline, and another new device \\.\DISPLAY200 reused
    // numeric ID=100
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(100, "\\\\.\\DISPLAY200"),
    ]);
    let s2 = connect_test_session(&host, "host_safe_2", "viewer_safe_2", pin.code()).await;
    assert!(
        host.session_virtual_displays(s2.session_id).is_empty(),
        "原设备已离线且 ID 被他屏复用时绝不能误纳管"
    );
    assert!(host.retained_virtual_displays().is_empty());

    // Scenario 3: slot conflict -- s2 and s3 are online at the same time; s2 attaches slot 0
    // (\\.\DISPLAY101) then disconnects with retention;
    // then active session s3 takes slot 0 (\\.\DISPLAY102); s4 connecting now must not take over
    // slot 0,
    // and the \\.\DISPLAY101 handle must stay in retained_virtual_displays and never be lost.
    let s3 = connect_test_session(&host, "host_safe_3", "viewer_safe_3", pin.code()).await;
    host.handle_control_message(
        s2.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("s2 attach slot 0");
    let retained_dev = host
        .session_virtual_displays(s2.session_id)
        .pop()
        .and_then(|h| h.device_name().map(str::to_owned))
        .expect("s2 device name");
    host.handle_control_message(
        s2.session_id,
        &ControlMessage::SessionClosing {
            reason: "disconnect s2".to_owned(),
        },
        &mut injector,
    )
    .expect("s2 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // Active session s3 takes slot 0
    host.handle_control_message(
        s3.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("s3 attach slot 0");
    let s3_dev = host
        .session_virtual_displays(s3.session_id)
        .pop()
        .and_then(|h| h.device_name().map(str::to_owned))
        .expect("s3 device name");

    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, &retained_dev),
        virtual_display_desc(2, &s3_dev),
    ]);

    // s4 connects: slot 0 is held by s3, so s4 must not adopt it and retained_virtual_displays must
    // not drop the original handle
    let s4 = connect_test_session(&host, "host_safe_4", "viewer_safe_4", pin.code()).await;
    assert!(
        host.session_virtual_displays(s4.session_id).is_empty(),
        "目标槽位正被其他活跃会话占用时绝不能抢占纳管"
    );
    let still_retained = host.retained_virtual_displays();
    assert_eq!(still_retained.len(), 1);
    assert_eq!(still_retained[0].device_name(), Some(retained_dev.as_str()));

    host.handle_control_message(
        s4.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("skip another session's slot and retained display");
    assert_eq!(host.retained_virtual_displays(), still_retained);
    assert_eq!(host.session_virtual_displays(s3.session_id).len(), 1);

    spy_vdd
        .unverifiable_tokens
        .lock()
        .expect("lock")
        .push(still_retained[0].token.clone());
    let error = host
        .handle_control_message(
            s3.session_id,
            &ControlMessage::RestoreDisplays,
            &mut injector,
        )
        .expect_err("retained failure must be reported despite owned slot success");
    assert!(matches!(error, AppError::InvalidState(_)));
    assert!(host.session_virtual_displays(s3.session_id).is_empty());
    assert_eq!(host.retained_virtual_displays(), still_retained);
    assert!(!host.displays().iter().any(|display| display.name == s3_dev));
    assert!(
        host.displays()
            .iter()
            .any(|display| display.name == retained_dev)
    );

    let reused = virtual_display_desc(1, "\\\\.\\DISPLAY_OTHER");
    host.update_displays(vec![
        physical_display(0, true),
        reused.clone(),
        virtual_display_desc(3, &retained_dev),
    ]);
    spy_vdd.unverifiable_tokens.lock().expect("lock").clear();
    host.handle_control_message(
        s3.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("retry retained display after renumbering");
    assert!(host.retained_virtual_displays().is_empty());
    assert_eq!(host.displays(), vec![physical_display(0, true), reused]);
    assert!(spy_vdd.untracked_detached.lock().expect("lock").is_empty());
    assert!(spy_vdd.active.lock().expect("lock").iter().all(|handle| {
        handle.device_name() != Some(&retained_dev) && handle.device_name() != Some(&s3_dev)
    }));

    host.handle_control_message(
        s3.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach before disconnect");
    let handle = host
        .session_virtual_displays(s3.session_id)
        .pop()
        .expect("handle");
    host.handle_control_message(
        s3.session_id,
        &ControlMessage::SessionClosing {
            reason: "disconnect".to_owned(),
        },
        &mut injector,
    )
    .expect("retain for single detach");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(4, handle.device_name().expect("device")),
    ]);
    let detach = ControlMessage::DetachVirtualDisplay { display_id: 4 };
    *spy_vdd.fail_restore_once.lock().expect("lock") = true;
    let error = host
        .handle_control_message(s4.session_id, &detach, &mut injector)
        .expect_err("retained detach failure must reach the caller");
    assert!(matches!(error, AppError::Internal(_)));
    assert_eq!(host.retained_virtual_displays().len(), 1);
    assert!(host.displays().iter().any(|display| display.id == 4));
    host.handle_control_message(s4.session_id, &detach, &mut injector)
        .expect("retry retained detach");
    assert!(host.retained_virtual_displays().is_empty());
    assert_eq!(host.displays(), vec![physical_display(0, true)]);
    assert!(spy_vdd.untracked_detached.lock().expect("lock").is_empty());
}

/// With only a super display subscription on reconnect, both single-display close and batch restore
/// must add the main stream subscription back to the physical display actually restored.
#[tokio::test]
async fn restoring_readopted_super_screen_subscribes_to_recovered_primary() {
    for bulk in [false, true] {
        let mut capabilities = CodecCapabilities::baseline();
        capabilities.supports_virtual_display = true;
        let host = Arc::new(
            HostSessionOrchestrator::new(
                AccessPolicy::default(),
                HostSessionConfig {
                    host_name: "win-super-restore".to_owned(),
                    host_os: DeviceOs::Windows,
                    capabilities,
                    displays: vec![physical_display(7, true)],
                    default_profile: StreamProfile::balanced(),
                },
                Arc::new(DefaultHostAuthVerifier),
                Some(Arc::new(MultiSlotVirtualDisplaySpy::default())),
            )
            .expect("create host"),
        );
        host.set_keep_virtual_displays_on_disconnect(true);
        let pin = host
            .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
            .expect("pin");
        let first = connect_test_session(&host, "host_first", "viewer_first", pin.code()).await;
        let mut injector = NoopInjector;
        host.handle_control_message(
            first.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                mode: VirtualDisplayMode::SuperScreenExclusive,
            },
            &mut injector,
        )
        .expect("attach super screen");
        let mut exclusive = virtual_display_desc(1, "\\\\.\\DISPLAY100");
        exclusive.is_primary = true;
        host.update_displays(vec![exclusive]);
        host.handle_control_message(
            first.session_id,
            &ControlMessage::SessionClosing {
                reason: "disconnect".to_owned(),
            },
            &mut injector,
        )
        .expect("retain super screen");
        let next = connect_test_session(&host, "host_next", "viewer_next", pin.code()).await;
        assert_eq!(next.active_display_id, 1);
        assert_eq!(next.subscribed_displays.len(), 1);
        let message = if bulk {
            ControlMessage::RestoreDisplays
        } else {
            ControlMessage::DetachVirtualDisplay { display_id: 1 }
        };
        host.handle_control_message(next.session_id, &message, &mut injector)
            .expect("restore physical primary");
        let record = host.active_sessions().pop().expect("active session");
        assert_eq!(record.active_display_id, 7);
        assert_eq!(record.negotiated.display_id, 7);
        assert_eq!(
            record.subscribed_displays.get(&7),
            Some(&next.current_profile)
        );
        assert_eq!(record.subscribed_displays.len(), 1);
        assert_eq!(
            record.subscribed_displays,
            host.subscribed_displays(next.session_id)
        );
    }
}

/// Regression lock for the "retained exclusive super display -> turn off resident switch (including
/// a transient detach failure retry) -> first reconnect" loop:
/// 1. If the underlying detach fails transiently when turning off the resident switch, a retryable
///    handle must be kept instead of being silently lost after `mem::take`;
/// 2. The first reconnect must finish cleaning up the retained super display and refill the
///    physical primary before taking the topology/stream negotiation snapshot;
/// 3. The `DisplayTopology` and `NegotiateStream.display_id` the client receives must exactly match
///    the server's actual `subscribed_displays`, never selecting a detached super display and going
///    black.
#[tokio::test]
async fn disabling_keep_virtual_displays_cleans_retained_super_screen_before_first_reconnect_negotiation()
 {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-super-keep".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    host.set_keep_virtual_displays_on_disconnect(true);

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], now, 600, false)
        .expect("pin");
    let s1 = connect_test_session(&host, "host_sup_1", "viewer_sup_1", pin.code()).await;
    let mut injector = NoopInjector;

    // 1. Attach the exclusive super display and simulate the system topology having only the
    //    exclusive super display left (physical displays turned off)
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )
    .expect("attach super screen");
    let super_handle = host
        .session_virtual_displays(s1.session_id)
        .pop()
        .expect("super handle");
    let super_dev = super_handle
        .device_name()
        .expect("super device name")
        .to_owned();
    let mut super_desc = virtual_display_desc(super_handle.display_id, &super_dev);
    super_desc.is_primary = true;
    host.update_displays(vec![super_desc]);

    // 2. Disconnect with resident on; the super display is kept in retained_virtual_displays
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("s1 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // 3. Simulate one underlying detach failure when turning off the resident switch: the failed
    //    handle must be kept for later retries and never lost
    *spy_vdd.fail_restore_once.lock().expect("lock") = true;
    host.set_keep_virtual_displays_on_disconnect(false);
    assert_eq!(
        host.retained_virtual_displays().len(),
        1,
        "关闭常驻清理失败时必须保留可重试句柄"
    );
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // 4. First reconnect: the handshake must finish the retry cleanup and refill the physical
    //    primary (id=0) before sampling the topology and negotiating streams,
    //    and the DisplayTopology, NegotiateStream and server subscriptions the client receives must
    //    all agree.
    let viewer_id = endpoint("viewer_sup_reconnect");
    let host_id = endpoint("host_sup_reconnect");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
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
                client_name: "ReconnectViewer".to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");

    let s2 = accept_task.await.expect("host record");
    let viewer_snap = viewer.snapshot();

    assert!(
        host.retained_virtual_displays().is_empty(),
        "首次重连重试清理成功后滞留句柄必须清空"
    );
    assert!(
        spy_vdd.active.lock().expect("lock").is_empty(),
        "独占超级屏必须在握手发送拓扑前完成卸载"
    );
    assert_eq!(
        viewer_snap.displays.len(),
        1,
        "客户端收到的 DisplayTopology 应仅包含回填后的物理主屏"
    );
    assert_eq!(viewer_snap.displays[0].id, 0);
    assert!(!viewer_snap.displays[0].is_virtual);
    assert_eq!(
        viewer_snap.negotiated.as_ref().map(|n| n.display_id),
        Some(0),
        "客户端收到的 NegotiateStream 必须选中物理主屏 id=0"
    );
    assert_eq!(s2.active_display_id, 0);
    assert!(s2.subscribed_displays.contains_key(&0));
    assert!(
        !s2.subscribed_displays
            .contains_key(&super_handle.display_id)
    );
}

/// Regression lock for precisely cleaning stashed virtual displays by stable device name when
/// renumbered:
/// after stashed display A (old id=2) is renumbered to id=1 and another display B reuses id=2,
/// turning off the resident switch must clear only A by stable device name,
/// never clearing B by the old numeric ID=2, and the topology the reconnecting client receives
/// keeps only the physical display and B.
#[tokio::test]
async fn disabling_keep_virtual_displays_purges_renumbered_retained_display_by_device_name_only() {
    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-renumber-keep".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("create host"),
    );
    host.set_keep_virtual_displays_on_disconnect(true);

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([6, 7, 8, 9, 1, 2, 3, 4], now, 600, false)
        .expect("pin");
    let s1 = connect_test_session(&host, "host_renum_1", "viewer_renum_1", pin.code()).await;
    let mut injector = NoopInjector;

    // 1. Attach virtual display A (initial driver ID 100), rebound to id=2 after a topology refresh
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach display A");
    let dev_a = host
        .session_virtual_displays(s1.session_id)
        .pop()
        .and_then(|h| h.device_name().map(str::to_owned))
        .expect("display A device name");
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(2, &dev_a),
    ]);
    assert_eq!(
        host.session_virtual_displays(s1.session_id)[0].display_id,
        2
    );

    // 2. Disconnect with resident on; A (recorded with old id=2) enters retained_virtual_displays
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("s1 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // 3. The system renumbers: A becomes id=1, and another virtual display B (\\\\.\\DISPLAY_B)
    //    reuses id=2
    let dev_b = "\\\\.\\DISPLAY_B";
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, &dev_a),
        virtual_display_desc(2, dev_b),
    ]);

    // 4. Turn off the resident switch: the backend detaches A by token, and the cached topology
    //    must remove only A (id=1) by stable device name, keeping B (id=2) intact
    host.set_keep_virtual_displays_on_disconnect(false);
    assert!(host.retained_virtual_displays().is_empty());
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
    let cached_after = host.displays();
    assert!(
        !cached_after
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(&dev_a)),
        "已卸载的暂存屏 A 必须从缓存拓扑移除"
    );
    assert!(
        cached_after.iter().any(|d| d.id == 2 && d.name == dev_b),
        "复用旧 ID=2 的虚拟屏 B 绝不能被误删"
    );

    // 5. On reconnect, verify the DisplayTopology the client receives keeps only the physical
    //    display and B, without the detached A
    let viewer_id = endpoint("viewer_renum_reconnect");
    let host_id = endpoint("host_renum_reconnect");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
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
                client_name: "RenumberViewer".to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");
    let _s2 = accept_task.await.expect("host record");
    let snap = viewer.snapshot();
    assert!(
        !snap
            .displays
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(&dev_a))
    );
    assert!(snap.displays.iter().any(|d| d.id == 2 && d.name == dev_b));
}

/// Out-of-range or over-quota requests must not tear down the exclusive display and its
/// subscriptions early; after correcting the request it should switch directly to an extended
/// display.
#[test]
fn rejected_extend_slot_keeps_super_screen_until_valid_retry() -> Result<(), AppError> {
    let port = MultiSlotVirtualDisplaySpy::default();
    let mut slots = nndesk_application::SessionVirtualDisplaySlots::default();
    let screen =
        slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::super_screen(1920, 1080, 60))?;
    slots.subscribe_display(screen.display_id, StreamProfile::high_refresh_game())?;
    for (physical_count, slot) in [(5, 0), (1, 3)] {
        let result = slots.attach_virtual_display(
            &port,
            physical_count,
            VirtualDisplaySpec::extend(slot, 1920, 1080, 60),
        );
        assert!(matches!(result, Err(AppError::InvalidState(_))));
        assert_eq!(slots.active_handles(), std::slice::from_ref(&screen));
        assert_eq!(*port.active.lock().unwrap(), std::slice::from_ref(&screen));
        assert!(slots.subscribed_displays().contains_key(&screen.display_id));
    }
    let extended = slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::default())?;
    assert_eq!(slots.active_handles(), std::slice::from_ref(&extended));
    assert_eq!(*port.active.lock().unwrap(), [extended]);
    assert!(!slots.subscribed_displays().contains_key(&screen.display_id));
    Ok(())
}

/// When the backend reassigns to slot zero, the bare device token has no slot number, so the second
/// auto allocation and per-display detach must both go by the actual slot.
#[test]
fn extend_virtual_display_tracks_zero_without_slot_token() -> Result<(), AppError> {
    let mut port = MultiSlotVirtualDisplaySpy {
        backend_slot: Some(0),
        bare_device_tokens: true,
        ..Default::default()
    };
    let mut slots = nndesk_application::SessionVirtualDisplaySlots::default();
    let first =
        slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::extend(1, 1920, 1080, 60))?;
    assert_eq!(first.slot, 0);
    assert!(!first.token.contains("slot="));
    port.backend_slot = None;
    let second = slots.attach_virtual_display(
        &port,
        1,
        VirtualDisplaySpec {
            slot: nndesk_application::AUTO_VIRTUAL_DISPLAY_SLOT,
            ..Default::default()
        },
    )?;
    assert_eq!(second.slot, 1);
    assert_eq!(slots.active_handles(), [first.clone(), second.clone()]);
    assert_eq!(slots.detach_by_display_id(&port, first.display_id)?, first);
    assert_eq!(slots.active_handles(), std::slice::from_ref(&second));
    assert_eq!(*port.active.lock().unwrap(), std::slice::from_ref(&second));
    assert_eq!(
        slots.detach_by_display_id(&port, second.display_id)?,
        second
    );
    assert!(slots.active_handles().is_empty());
    assert!(port.active.lock().unwrap().is_empty());
    Ok(())
}

/// When the backend falsely reports a slot as occupied or out of range, a reliable new device
/// identity allows precise rollback, neither missing a display nor tearing down the old device.
#[test]
fn extend_virtual_display_rejects_invalid_backend_slots() -> Result<(), AppError> {
    for reported in [0, 3] {
        let mut port = MultiSlotVirtualDisplaySpy::default();
        let mut slots = nndesk_application::SessionVirtualDisplaySlots::default();
        let first = slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::default())?;
        port.backend_slot = Some(reported);
        let result =
            slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::extend(1, 1920, 1080, 60));
        assert!(matches!(
            (reported, result),
            (0, Err(AppError::Conflict(_))) | (3, Err(AppError::InvalidState(_)))
        ));
        assert_eq!(slots.active_handles(), std::slice::from_ref(&first));
        assert_eq!(*port.active.lock().unwrap(), [first]);
    }
    Ok(())
}

/// When a wrong slot number and an old device identity are returned together, rollback would tear
/// down the original display by mistake, so only the conflict must be reported.
#[test]
fn invalid_slot_with_repeated_identity_never_detaches_original() -> Result<(), AppError> {
    let port = MultiSlotVirtualDisplaySpy {
        backend_slot: Some(0),
        ..Default::default()
    };
    let mut slots = nndesk_application::SessionVirtualDisplaySlots::default();
    let original = slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::default())?;
    port.next_id.store(original.display_id, Ordering::Relaxed);
    let result =
        slots.attach_virtual_display(&port, 1, VirtualDisplaySpec::extend(1, 1920, 1080, 60));
    assert!(matches!(result, Err(AppError::Conflict(_))));
    assert!(port.active.lock().unwrap().contains(&original));
    assert_eq!(slots.active_handles(), [original]);
    Ok(())
}

/// Reproduces the real Windows IddCx numbering behaviour: the handle's temporary ID is always
/// `slot + 1`, while the device name is the system's final enumerated `\\.\DISPLAY{N}`; two
/// physical displays 0 and 1 put the first virtual display at 2, so the second one's temporary ID
/// also lands on 2.
struct WindowsTempSlotPort {
    plugged: Mutex<Vec<String>>,
    rebindings: Mutex<Vec<(String, String)>>,
}

impl Default for WindowsTempSlotPort {
    fn default() -> Self {
        Self {
            plugged: Mutex::new(Vec::new()),
            rebindings: Mutex::new(Vec::new()),
        }
    }
}

impl WindowsTempSlotPort {
    /// Registers the old/new output device name mapping produced by the next PnP restart, for the
    /// port to return to the orchestrator when consumed.
    fn queue_rebinding(&self, old: &str, new: &str) {
        self.rebindings
            .lock()
            .expect("lock")
            .push((old.to_owned(), new.to_owned()));
    }
}

impl VirtualDisplayPort for WindowsTempSlotPort {
    /// The separation of temporary IDs and device names is exactly why the host can only rebind
    /// real DXGI IDs by device identity.
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let device = format!("\\\\.\\DISPLAY{}", usize::from(spec.slot) + 2);
        self.plugged.lock().expect("lock").push(device.clone());
        Ok(VirtualDisplayHandle::with_slot_mode(
            u16::from(spec.slot) + 1,
            spec.slot,
            spec.mode,
            format!("slot={};device={device}", spec.slot),
        ))
    }

    /// Detaches by stable device name, never guessing the target from a temporary ID that may be
    /// reused.
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        let device = handle.device_name().ok_or_else(|| {
            AppError::NotFound(format!("未找到已激活的虚拟显示器 #{}", handle.display_id))
        })?;
        let mut plugged = self.plugged.lock().expect("lock");
        let before = plugged.len();
        plugged.retain(|name| !name.eq_ignore_ascii_case(device));
        (plugged.len() != before)
            .then_some(())
            .ok_or_else(|| AppError::NotFound(format!("虚拟显示器 {device} 已离线")))
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.plugged.lock().expect("lock").clear();
        Ok(())
    }

    /// Simulates the port handing over the pending device name reorder mapping at once after a PnP
    /// restart.
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.rebindings.lock().expect("lock"))
    }
}

/// Sets up the real reorder scenario of "two physical displays 0/1 + IddCx temporary ID port",
/// shared by the temporary ID and reorder regressions.
async fn idd_temp_session(
    tag: &str,
) -> (
    Arc<HostSessionOrchestrator>,
    Arc<WindowsTempSlotPort>,
    nndesk_domain::SessionId,
) {
    idd_temp_session_with(
        tag,
        vec![physical_display(0, true), physical_display(1, false)],
    )
    .await
}

/// Sets up an IddCx temporary ID scenario with the given physical displays, to reproduce the
/// interleaving of "a physical display hot-plugged during attach".
async fn idd_temp_session_with(
    tag: &str,
    displays: Vec<DisplayDescriptor>,
) -> (
    Arc<HostSessionOrchestrator>,
    Arc<WindowsTempSlotPort>,
    nndesk_domain::SessionId,
) {
    let port = Arc::new(WindowsTempSlotPort::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    host_caps.max_width = 3840;
    host_caps.max_height = 2160;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: format!("win-idd-{tag}"),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays,
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(port.clone()),
        )
        .expect("host"),
    );
    let pin = host
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 600, false)
        .expect("pin");
    let record = connect_test_session(
        &host,
        &format!("host_{tag}"),
        &format!("viewer_{tag}"),
        pin.code(),
    )
    .await;
    (host, port, record.session_id)
}

/// Regression lock: when a PnP restart produces a `\\.\DISPLAY#` reorder mapping, the orchestrator
/// must update stored handle/subscription identities
/// before topology alignment, then rebind the real display_id by the new device name, taking effect
/// through both the control and drift commit paths.
#[tokio::test]
async fn pnp_rebindings_update_handle_identity_before_display_reconcile() -> Result<(), AppError> {
    let (host, port, sid) = idd_temp_session("pnp_rebind").await;
    let mut injector = NoopInjector;
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )?;
    let (base, first) = host
        .active_display_attachment(sid)
        .expect("first attachment");
    let initial = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    let generation = host
        .try_commit_control_displays(sid, base, initial, Some((&first, 2)))
        .expect("bind first screen at DXGI 2");
    assert_eq!(host.active_display_id(sid), Some(2));

    // Control commit path: after a PnP restart the old DISPLAY2 becomes DISPLAY3, and the new
    // enumeration ID is reordered from 2 to 1.
    port.queue_rebinding("\\\\.\\DISPLAY2", "\\\\.\\DISPLAY3");
    host.try_commit_control_displays(
        sid,
        generation,
        vec![
            physical_display(0, true),
            virtual_display_desc(1, "\\\\.\\DISPLAY3"),
        ],
        None,
    )
    .expect("control commit after PnP rebind");
    let handle = host
        .session_virtual_displays(sid)
        .into_iter()
        .next()
        .expect("rebound handle");
    assert_eq!(handle.device_name(), Some("\\\\.\\DISPLAY3"));
    assert_eq!(handle.display_id, 1, "句柄必须按重绑后设备名认领新编号");
    assert_eq!(host.active_display_id(sid), Some(1));

    // Drift commit path: the chained reorder DISPLAY3 -> DISPLAY5 -> DISPLAY6 is folded at once and
    // the active display updated.
    let generation = host.displays_with_generation().0;
    port.queue_rebinding("\\\\.\\DISPLAY3", "\\\\.\\DISPLAY4");
    port.queue_rebinding("\\\\.\\DISPLAY4", "\\\\.\\DISPLAY5");
    let generation = host
        .try_commit_drifted_displays(
            sid,
            generation,
            vec![
                physical_display(0, true),
                virtual_display_desc(3, "\\\\.\\DISPLAY5"),
            ],
        )
        .expect("drift commit after chained PnP rebind");
    assert_eq!(generation, host.displays_with_generation().0);
    let handle = host
        .session_virtual_displays(sid)
        .into_iter()
        .next()
        .expect("rebound handle");
    assert_eq!(handle.device_name(), Some("\\\\.\\DISPLAY5"));
    assert_eq!(handle.display_id, 3);
    assert_eq!(host.active_display_id(sid), Some(3));
    Ok(())
}

/// Attaches a virtual display in the given slot in extended mode, reproducing the real Windows
/// driver attach semantics of "temporary ID `slot + 1`".
fn attach_extend(
    host: &HostSessionOrchestrator,
    session_id: nndesk_domain::SessionId,
    slot: u8,
    injector: &mut NoopInjector,
) -> Result<(), AppError> {
    host.handle_control_message(
        session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        injector,
    )
}

/// Regression lock: when the driver temporary ID `slot + 1` collides with an already rebound real
/// ID on a host with two physical displays, the session must still locate the new display
/// and rebind it exactly to 3; rebinding and unsubscribing must not move the original display's ID
/// and subscriptions, and detaching the second must not tear down the first.
/// Also checks that the old `RequestVirtualDisplay` and the multi-slot `AttachVirtualDisplay` go
/// through the same identity correction.
#[tokio::test]
async fn repeated_driver_temp_number_rebinds_only_the_new_screen() -> Result<(), AppError> {
    let (host, port, sid) = idd_temp_session("idd_temp").await;
    let mut injector = NoopInjector;

    // First virtual display: temporary ID 1 collides with physical display 1, so it must switch to
    // the session-internal placeholder ID and then rebind to DXGI 2 by device name.
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )?;
    let (base, first) = host
        .active_display_attachment(sid)
        .expect("first attachment stays locatable");
    assert_eq!(first.device_name(), Some("\\\\.\\DISPLAY2"));
    assert_ne!(first.display_id, 1, "临时号不得冒充在线物理屏 1");
    let mut live = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    let committed = host
        .try_commit_control_displays(sid, base, live.clone(), Some((&first, 2)))
        .expect("rebind first screen to DXGI 2");
    assert_eq!(host.active_display_id(sid), Some(2));
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 2,
            profile: StreamProfile::balanced(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);

    // Second virtual display: its temporary ID is also 2, colliding with the first one's rebound
    // real ID.
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 1,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )?;
    let (pending, second) = host
        .active_display_attachment(sid)
        .expect("second attachment must not be hidden by a repeated id");
    assert_eq!(second.device_name(), Some("\\\\.\\DISPLAY3"));
    assert_ne!(second.display_id, u16::from(second.slot) + 1);
    assert_ne!(second.display_id, first.display_id);
    assert!(live.iter().all(|display| display.id != second.display_id));

    // Neither expired generations nor old handles may rewrite committed IDs and subscriptions.
    assert_eq!(
        host.try_commit_control_displays(sid, base, live.clone(), Some((&second, 3))),
        None
    );
    assert_eq!(host.active_display_id(sid), Some(second.display_id));
    assert_eq!(host.subscribed_displays(sid), subscribed);
    live.push(virtual_display_desc(3, "\\\\.\\DISPLAY3"));
    assert_eq!(
        host.try_commit_control_displays(sid, pending, live.clone(), Some((&first, 2))),
        None
    );
    assert_eq!(
        host.session_virtual_displays(sid)
            .iter()
            .map(|handle| handle.display_id)
            .collect::<Vec<_>>(),
        vec![2, second.display_id],
    );
    assert_eq!(
        host.try_commit_control_displays(sid, pending, live.clone(), Some((&second, 3)))
            .expect("rebind second screen to DXGI 3"),
        pending.saturating_add(1)
    );
    assert_eq!(host.active_display_id(sid), Some(3));
    assert_eq!(
        host.session_virtual_displays(sid)
            .iter()
            .map(|handle| handle.display_id)
            .collect::<Vec<_>>(),
        vec![2, 3],
    );
    assert_eq!(host.subscribed_displays(sid), subscribed);
    assert!(
        !host
            .subscribed_displays(sid)
            .contains_key(&second.display_id)
    );

    // Detaching the second only releases its own device and subscriptions; the first display and
    // its subscriptions stay untouched.
    host.handle_control_message(
        sid,
        &ControlMessage::DetachVirtualDisplay { display_id: 3 },
        &mut injector,
    )?;
    assert_eq!(
        host.session_virtual_displays(sid)
            .iter()
            .map(|handle| handle.display_id)
            .collect::<Vec<_>>(),
        vec![2],
    );
    assert_eq!(*port.plugged.lock().expect("lock"), ["\\\\.\\DISPLAY2"]);
    assert_eq!(host.subscribed_displays(sid), subscribed);
    assert_eq!(host.active_display_id(sid), Some(2));

    // The old compatibility entry also goes through device identity correction: temporary ID 2
    // collides again and should still rebind only to the new DXGI 3.
    host.handle_control_message(
        sid,
        &ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
        },
        &mut injector,
    )?;
    let (legacy_base, legacy) = host
        .active_display_attachment(sid)
        .expect("legacy request stays locatable");
    assert_eq!(legacy.slot, 1);
    assert_ne!(legacy.display_id, 2);
    let legacy_gen = host
        .try_commit_control_displays(sid, legacy_base, live, Some((&legacy, 3)))
        .expect("legacy request rebinds to DXGI 3");
    assert_eq!(host.active_display_id(sid), Some(3));
    assert_eq!(host.subscribed_displays(sid), subscribed);
    assert!(legacy_gen > committed);
    assert_eq!(
        *port.plugged.lock().expect("lock"),
        ["\\\\.\\DISPLAY2", "\\\\.\\DISPLAY3"]
    );
    Ok(())
}

/// Regression lock: on a real host, adding a virtual display renumbers existing displays as a whole
/// (A: 2 -> 3, new display B takes 2).
/// The commit must plan the mapping from complete and unique device identities and move them
/// atomically in the same critical section,
/// keeping A's subscriptions and making B the main stream; legitimate reorders are no longer
/// refused forever because "the target ID is held by an old handle".
#[tokio::test]
async fn renumbered_existing_screen_migrates_atomically_with_new_attachment() -> Result<(), AppError>
{
    let (host, _port, sid) = idd_temp_session("renumber").await;
    let mut injector = NoopInjector;

    // A: slot0 rebinds to DXGI 2 first and subscribes to that display as the old subscription to
    // keep.
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, screen_a) = host.active_display_attachment(sid).expect("screen A");
    let live = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    let first_commit = host
        .try_commit_control_displays(sid, base, live, Some((&screen_a, 2)))
        .expect("rebind A to DXGI 2");
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 2,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);

    // B: slot1's driver temporary ID is also 2, conflicting with A's rebound real ID.
    attach_extend(&host, sid, 1, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    assert_ne!(screen_b.display_id, 2, "临时号不得与已重绑的真实号共存");

    // The real enumeration renumbers existing displays as a whole: A becomes 3 and B takes 2.
    let renumbered = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(3, "\\\\.\\DISPLAY2"),
        virtual_display_desc(2, "\\\\.\\DISPLAY3"),
    ];
    let second_commit = host
        .try_commit_control_displays(sid, pending, renumbered, Some((&screen_b, 2)))
        .expect("合法重排必须能按设备身份原子迁移");
    assert!(second_commit > first_commit, "拓扑代际必须推进");

    let handles = host.session_virtual_displays(sid);
    let screen_a = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
        .expect("screen A stays tracked");
    let screen_b = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY3"))
        .expect("screen B stays tracked");
    assert_eq!(screen_a.display_id, 3, "A 必须迁到重排后的真实编号 3");
    assert_eq!(screen_b.display_id, 2, "B 必须准确重绑到 2");
    assert_eq!(host.active_display_id(sid), Some(2), "B 必须成为当前主流");
    let migrated = host.subscribed_displays(sid);
    assert_eq!(
        migrated.get(&3),
        subscribed.get(&2),
        "A 的订阅必须随重排迁移"
    );
    assert!(!migrated.contains_key(&2), "旧号不得残留订阅");
    Ok(())
}

/// Regression lock: when there is a true old-ID conflict (an existing handle cannot be located in
/// the enumeration but still holds the target ID),
/// the reorder commit must be refused as a whole, without moving half or changing subscriptions,
/// and without advancing the topology generation.
#[tokio::test]
async fn renumbered_commit_rejects_unresolved_old_number_without_partial_write()
-> Result<(), AppError> {
    let (host, _port, sid) = idd_temp_session("renumber_conflict").await;
    let mut injector = NoopInjector;
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, screen_a) = host.active_display_attachment(sid).expect("screen A");
    let live = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    host.try_commit_control_displays(sid, base, live, Some((&screen_a, 2)))
        .expect("rebind A to DXGI 2");
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 2,
            profile: StreamProfile::balanced(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);
    let before = host.displays_with_generation();

    attach_extend(&host, sid, 1, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    // A's device `\\.\DISPLAY2` disappears from the enumeration, so only old ID 2 can be kept; B
    // also maps to 2, so they still collide after planning.
    let conflicting = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY3"),
    ];
    assert_eq!(
        host.try_commit_control_displays(sid, pending, conflicting, Some((&screen_b, 2))),
        None,
        "旧号真冲突时不得放宽校验"
    );
    assert_eq!(
        host.displays_with_generation(),
        before,
        "拒绝时不得推进代际"
    );
    assert_eq!(
        host.active_display_id(sid),
        Some(screen_b.display_id),
        "拒绝时不得改动主流"
    );
    let handles = host.session_virtual_displays(sid);
    assert_eq!(handles.len(), 2);
    assert_eq!(
        handles
            .iter()
            .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
            .map(|handle| handle.display_id),
        Some(2),
        "既有屏编号不得被局部迁移"
    );
    assert_eq!(host.subscribed_displays(sid), subscribed);
    Ok(())
}

/// Regression lock: when enumeration jitters, an earlier virtual display goes offline and another
/// display is reordered onto its old ID, so the offline handle must yield to a reserved placeholder
/// ID;
/// otherwise both handles share one ID, rebinding moves both, and detaching by id cannot tell the
/// devices apart;
/// when the device reappears it must return to its real ID by device name.
#[tokio::test]
async fn offline_screen_yields_reused_id_to_renumbered_live_screen() -> Result<(), AppError> {
    let (host, _port, sid) = idd_temp_session("offline_yield").await;
    let mut injector = NoopInjector;

    // A: slot0 -> DXGI 2; B: slot1 -> DXGI 3.
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, screen_a) = host.active_display_attachment(sid).expect("screen A");
    let live = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    host.try_commit_control_displays(sid, base, live, Some((&screen_a, 2)))
        .expect("A at DXGI 2");
    attach_extend(&host, sid, 1, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    let live = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
        virtual_display_desc(3, "\\\\.\\DISPLAY3"),
    ];
    host.try_commit_control_displays(sid, pending, live, Some((&screen_b, 3)))
        .expect("B at DXGI 3");

    // A's device is temporarily offline and B is reordered onto old ID 2: A must yield and cannot
    // share an ID with an online display.
    host.update_displays(vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY3"),
    ]);
    let handles = host.session_virtual_displays(sid);
    assert_eq!(handles.len(), 2, "离线句柄必须保留以便恢复");
    let screen_a = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
        .expect("screen A stays tracked");
    let screen_b = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY3"))
        .expect("screen B stays tracked");
    assert_eq!(screen_b.display_id, 2, "在线屏必须拿到重排后的真实号");
    assert_ne!(screen_a.display_id, 2, "离线句柄不得占用在线屏的真实号");
    let mut ids: Vec<u16> = handles.iter().map(|handle| handle.display_id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), handles.len(), "同一会话内句柄编号必须唯一");
    assert_eq!(host.active_display_id(sid), Some(2), "在线屏仍是当前主流");

    // Detaching by id may only hit the online display B, never the offline handle A.
    host.handle_control_message(
        sid,
        &ControlMessage::DetachVirtualDisplay { display_id: 2 },
        &mut injector,
    )?;
    let remaining = host.session_virtual_displays(sid);
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        remaining[0].device_name(),
        Some("\\\\.\\DISPLAY2"),
        "卸载必须命中在线设备而不是离线句柄"
    );

    // When the device reappears it returns to its real ID by device name, and the placeholder ID
    // expires naturally.
    host.update_displays(vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(4, "\\\\.\\DISPLAY2"),
    ]);
    assert_eq!(
        host.session_virtual_displays(sid)[0].display_id,
        4,
        "恢复后必须回到真实编号"
    );
    Ok(())
}

/// Regression lock: an unconfirmed display's temporary ID may equal the ID of an old display that
/// moved after a hot-plug reorder.
/// The ordinary drift commit must yield by identity (two displays cannot share an ID), and rollback
/// must detach in a targeted way by (slot + mode + token),
/// never tearing down the confirmed display, let alone deleting its subscriptions or changing the
/// main stream.
#[tokio::test]
async fn unconfirmed_temp_number_cannot_hijack_renumbered_screen() -> Result<(), AppError> {
    // Start from 1 physical display: A(slot0) lands on DXGI 1, then B(slot1)'s temporary ID 2 is
    // currently free.
    let (host, port, sid) =
        idd_temp_session_with("temp_hijack", vec![physical_display(0, true)]).await;
    let mut injector = NoopInjector;
    attach_extend(&host, sid, 0, &mut injector)?;
    let (base, screen_a) = host.active_display_attachment(sid).expect("screen A");
    let live = vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY2"),
    ];
    host.try_commit_control_displays(sid, base, live, Some((&screen_a, 1)))
        .expect("A at DXGI 1");
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 1,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);
    let screen_a_before = host
        .displays()
        .into_iter()
        .find(|display| display.is_virtual)
        .expect("A descriptor");

    // B: slot1 temporary ID 2 really is free at this moment, so 2 is kept as-is.
    let before_b = host.session_virtual_displays(sid);
    attach_extend(&host, sid, 1, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    assert_eq!(screen_b.display_id, 2, "空闲临时号应原样保留");

    // Hot-plug physical display P1: after the driver reorders, the ordinary drift commit (no
    // attachment) snapshot is [P0, P1, A@2], and B is not yet visible.
    // Same effect as a commit triggered by another session: apply_displays_locked recomputes this
    // session's IDs by device name.
    let hot_plugged = vec![
        physical_display(0, true),
        physical_display(1, false),
        virtual_display_desc(2, "\\\\.\\DISPLAY2"),
    ];
    let drift_generation = host
        .try_commit_drifted_displays(sid, pending, hot_plugged)
        .expect("drift commit with hot-plugged physical screen");
    let handles = host.session_virtual_displays(sid);
    let screen_a = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
        .expect("screen A stays tracked");
    let screen_b = handles
        .iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY3"))
        .expect("screen B stays tracked");
    assert_eq!(screen_a.display_id, 2, "A 必须迁到热插拔后的真实编号 2");
    assert_ne!(
        screen_b.display_id, 2,
        "B 的临时号不得与迁移后的 A 同号，否则按编号就会误拆"
    );
    assert_eq!(
        host.subscribed_displays(sid).get(&2),
        subscribed.get(&1),
        "A 的订阅必须随重排迁移"
    );
    assert_eq!(
        host.active_display_id(sid),
        Some(screen_b.display_id),
        "回滚前 B 仍是当前主流"
    );
    assert_eq!(
        host.displays_with_generation().0,
        drift_generation,
        "漂移提交后不应再有其它写入"
    );

    // Roll back B: must detach in a targeted way by token, never tearing down A by ID 2.
    host.rollback_unconfirmed_attachment(sid, &before_b, Some(&screen_a_before))?;
    let remaining = host.session_virtual_displays(sid);
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        remaining[0].device_name(),
        Some("\\\\.\\DISPLAY2"),
        "不得误拆已确认屏 A"
    );
    assert_eq!(remaining[0].display_id, 2);
    assert_eq!(
        host.subscribed_displays(sid).get(&2),
        subscribed.get(&1),
        "不得删掉 A 的订阅"
    );
    assert_eq!(
        host.active_display_id(sid),
        Some(2),
        "主流必须回到 A 的真实编号"
    );
    assert_eq!(
        *port.plugged.lock().expect("lock"),
        ["\\\\.\\DISPLAY2"],
        "只卸载本次未确认的 B"
    );
    Ok(())
}

/// Regression lock: if an unconfirmed display's temporary ID is taken by a newly hot-plugged
/// physical display at drift commit, it must yield,
/// otherwise a later remap would move that physical display's main stream and subscriptions to the
/// unconfirmed display.
#[tokio::test]
async fn hot_plugged_online_id_is_never_reclaimed_by_unconfirmed_temp_number()
-> Result<(), AppError> {
    let (host, _port, sid) =
        idd_temp_session_with("hotplug_keep", vec![physical_display(0, true)]).await;
    let mut injector = NoopInjector;
    // B: slot0 temporary ID 1; right now the online topology only has P0@0, so 1 is kept as-is.
    attach_extend(&host, sid, 0, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    assert_eq!(screen_b.display_id, 1);

    // Hot-plug physical display P1 taking ID 1 (B not yet enumerated): B must yield.
    let hot_plugged = vec![physical_display(0, true), physical_display(1, false)];
    let generation = host
        .try_commit_drifted_displays(sid, pending, hot_plugged.clone())
        .expect("hot-plug drift commit");
    let screen_b = host
        .session_virtual_displays(sid)
        .into_iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
        .expect("screen B stays tracked");
    assert_ne!(
        screen_b.display_id, 1,
        "未确认屏不得占用新热插拔物理屏的编号"
    );

    // The user makes P1 the main stream and subscribes: the subscription key is 1.
    host.handle_control_message(
        sid,
        &ControlMessage::SwitchDisplay { display_id: 1 },
        &mut injector,
    )?;
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 1,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);
    assert!(subscribed.contains_key(&1));

    // B then appears at 2: P1's main stream and subscriptions must not move.
    let mut with_b = hot_plugged;
    with_b.push(virtual_display_desc(2, "\\\\.\\DISPLAY2"));
    host.try_commit_drifted_displays(sid, generation, with_b)
        .expect("B appears at DXGI 2");
    let screen_b = host
        .session_virtual_displays(sid)
        .into_iter()
        .find(|handle| handle.device_name() == Some("\\\\.\\DISPLAY2"))
        .expect("screen B stays tracked");
    assert_eq!(screen_b.display_id, 2, "B 必须重绑到自己的真实编号");
    assert_eq!(
        host.active_display_id(sid),
        Some(1),
        "P1 必须保持主流，不得被迁给 B"
    );
    assert_eq!(
        host.subscribed_displays(sid),
        subscribed,
        "P1 的订阅不得被迁给 B"
    );
    Ok(())
}

/// Regression lock: when an unconfirmed display times out and rolls back, if its temporary ID was
/// taken over by a newly hot-plugged physical display that became the main stream,
/// the rollback may only tear itself down by token, never deleting that physical display's
/// subscriptions or switching the main stream back to the pre-attach display.
#[tokio::test]
async fn timed_out_unconfirmed_screen_keeps_hot_plugged_main_and_subscription()
-> Result<(), AppError> {
    let (host, port, sid) =
        idd_temp_session_with("hotplug_timeout", vec![physical_display(0, true)]).await;
    let mut injector = NoopInjector;
    let before_attach = host.session_virtual_displays(sid);
    let restore_active = host
        .displays()
        .into_iter()
        .find(|display| display.id == 0)
        .expect("P0 descriptor");
    attach_extend(&host, sid, 0, &mut injector)?;
    let (pending, screen_b) = host.active_display_attachment(sid).expect("screen B");
    assert_eq!(screen_b.display_id, 1);

    // Hot-plug P1@1, B yields; the user makes P1 the main stream and subscribes.
    let generation = host
        .try_commit_drifted_displays(
            sid,
            pending,
            vec![physical_display(0, true), physical_display(1, false)],
        )
        .expect("hot-plug drift commit");
    host.handle_control_message(
        sid,
        &ControlMessage::SwitchDisplay { display_id: 1 },
        &mut injector,
    )?;
    host.handle_control_message(
        sid,
        &ControlMessage::SubscribeDisplay {
            display_id: 1,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )?;
    let subscribed = host.subscribed_displays(sid);

    // B times out unconfirmed: rollback only tears down B (by token), keeping P1's main stream and
    // subscriptions without switching back to P0.
    host.rollback_unconfirmed_attachment(sid, &before_attach, Some(&restore_active))?;
    assert!(host.session_virtual_displays(sid).is_empty());
    assert!(
        port.plugged.lock().expect("lock").is_empty(),
        "只卸载本次未确认的 B"
    );
    assert_eq!(
        host.active_display_id(sid),
        Some(1),
        "不得把主流切回挂载前的 P0"
    );
    assert_eq!(
        host.subscribed_displays(sid),
        subscribed,
        "不得删除 P1 的订阅"
    );
    assert!(host.displays_with_generation().0 > generation);
    Ok(())
}

/// Regression lock: when the backend, because a headless primary holds slot 0, shifts the client's
/// requested `slot=0` allocation to `slot=1`,
/// `SessionVirtualDisplaySlots` must keep the real slot `1` returned by the backend (rather than
/// overwriting it back to `0`),
/// so creating a second extended display later does not collide with the attached `slot=1`.
#[test]
fn extend_virtual_display_preserves_backend_fallback_slot_when_slot_zero_occupied() {
    struct HeadlessSlot0Port {
        next_id: AtomicU16,
    }
    impl VirtualDisplayPort for HeadlessSlot0Port {
        fn create_or_activate(
            &self,
            spec: VirtualDisplaySpec,
        ) -> Result<VirtualDisplayHandle, AppError> {
            let actual_slot = if spec.slot == 0 { 1 } else { spec.slot };
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            Ok(VirtualDisplayHandle::with_slot_mode(
                id,
                actual_slot,
                spec.mode,
                format!("slot={actual_slot};device=\\\\.\\DISPLAY{id}"),
            ))
        }
        fn restore_physical_topology(
            &self,
            _handle: &VirtualDisplayHandle,
        ) -> Result<(), AppError> {
            Ok(())
        }
        fn restore_all(&self) -> Result<(), AppError> {
            Ok(())
        }
    }

    let port = HeadlessSlot0Port {
        next_id: AtomicU16::new(10),
    };
    let mut slots = nndesk_application::SessionVirtualDisplaySlots::default();
    let h1 = slots
        .attach_virtual_display(&port, 0, VirtualDisplaySpec::extend(0, 1920, 1080, 60))
        .expect("fallback slot 1");
    assert_eq!(h1.slot, 1, "必须保留底层顺延分配的真实槽位 1");
    let active_slots: Vec<u8> = slots.active_handles().iter().map(|h| h.slot).collect();
    assert_eq!(active_slots, vec![1]);
}
