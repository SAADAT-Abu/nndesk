//! Regression tests for proportional portrait display negotiation, session recomputation and
//! explicit virtual display geometry.
//!
//! @author kongweiguang

mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    host::auth::fit_dimensions_within_caps,
    negotiate_stream_for_display,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, StreamProfile, VirtualDisplayMode};
use support::MemoryEndpoint;

fn capabilities() -> CodecCapabilities {
    let mut caps = CodecCapabilities::baseline();
    caps.max_width = 3840;
    caps.max_height = 2160;
    caps.max_fps = 120;
    caps.supports_virtual_display = true;
    caps
}

/// Builds a display descriptor with only the topology fields this test needs.
fn display(id: u16, width: u32, height: u32) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!(r"\\.\DISPLAY{}", id + 1),
        model_name: Some("Portrait Test Display".to_owned()),
        width,
        height,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// Verifies proportional portrait scaling, even alignment, and that in-limit and zero inputs are
/// returned unchanged.
#[test]
fn fit_dimensions_preserves_aspect_ratio_and_unchanged_inputs() {
    let cases = [
        ((1440, 2560, 3840, 2160), (1214, 2160)),
        ((2160, 3840, 3840, 2160), (1214, 2160)),
        ((3840, 2160, 3840, 2160), (3840, 2160)),
        ((1920, 1080, 3840, 2160), (1920, 1080)),
        ((1081, 1921, 3840, 2160), (1081, 1921)),
        ((1081, 1921, 1000, 2000), (1000, 1776)),
        ((1440, 2560, 1200, 2000), (1124, 2000)),
        ((5120, 2880, 3840, 2160), (3840, 2160)),
        ((2880, 5120, 3840, 2160), (1214, 2160)),
        ((1, 1, 1, 1), (1, 1)),
        ((1, 100, 1, 50), (1, 50)),
        ((2, 2, 1, 2), (1, 2)),
        (
            (u32::MAX, u32::MAX, u32::MAX - 1, u32::MAX - 1),
            (u32::MAX - 1, u32::MAX - 1),
        ),
    ];
    for ((width, height, max_width, max_height), expected) in cases {
        assert_eq!(
            fit_dimensions_within_caps(width, height, max_width, max_height),
            expected,
            "{width}x{height} within {max_width}x{max_height}"
        );
    }

    for (width, height, max_width, max_height) in [
        (0, 2560, 3840, 2160),
        (1440, 0, 3840, 2160),
        (1440, 2560, 0, 2160),
        (1440, 2560, 3840, 0),
    ] {
        assert_eq!(
            fit_dimensions_within_caps(width, height, max_width, max_height),
            (width, height)
        );
    }
    assert_eq!(fit_dimensions_within_caps(20, 10, 1, 1), (1, 1));
    assert_eq!(fit_dimensions_within_caps(20, 10, 3, 3), (2, 2));
}

/// Verifies display negotiation uses the intersection of both sides' effective capabilities, no
/// longer clamping width and height independently and distorting the ratio.
#[test]
fn display_negotiation_uses_effective_caps_without_independent_axis_clamping() {
    let caps = capabilities();
    for (width, height, expected) in [
        (1440, 2560, (1214, 2160)),
        (2160, 3840, (1214, 2160)),
        (3840, 2160, (3840, 2160)),
        (1920, 1080, (1920, 1080)),
        (1081, 1921, (1081, 1921)),
    ] {
        let negotiated = negotiate_stream_for_display(
            &StreamProfile::balanced(),
            None,
            &caps,
            &caps,
            &[display(7, width, height)],
            Some(7),
        );
        assert_eq!((negotiated.width, negotiated.height), expected);
        assert_eq!(negotiated.display_id, 7);
    }

    let mut client = capabilities();
    client.max_width = 1200;
    client.max_height = 2000;
    let host = capabilities();
    let negotiated = negotiate_stream_for_display(
        &StreamProfile::balanced(),
        None,
        &client,
        &host,
        &[display(3, 1440, 2560)],
        Some(3),
    );
    assert_eq!((negotiated.width, negotiated.height), (1124, 2000));
}

#[derive(Default)]
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(&mut self, _display_id: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

#[derive(Default)]
struct SpyVirtualDisplay {
    active: Mutex<Vec<VirtualDisplayHandle>>,
}

impl VirtualDisplayPort for SpyVirtualDisplay {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let handle = VirtualDisplayHandle::with_slot_mode(99, spec.slot, spec.mode, "portrait-vdd");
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
        Ok(())
    }
}

/// Verifies session recomputation and explicit geometry before the topology reports back through a
/// real handshake and the control router, not just the pure function.
#[tokio::test]
async fn session_recompute_and_explicit_geometry_keep_portrait_aspect_ratio() {
    let caps = capabilities();
    let virtual_display = Arc::new(SpyVirtualDisplay::default());
    let host = Arc::new(
        HostSessionOrchestrator::new(
            Default::default(),
            HostSessionConfig {
                host_name: "portrait-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![display(7, 1440, 2560)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(virtual_display),
        )
        .expect("host"),
    );
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");
    let viewer_id = EndpointIdentity::parse("nndesk_portrait_viewer_0001").expect("viewer id");
    let host_id = EndpointIdentity::parse("nndesk_portrait_host_000001").expect("host id");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let host_task = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            let incoming = host_ep.accept().await.expect("accept");
            host.handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
        })
    };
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
                capabilities: caps,
                client_name: "portrait-viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connect");
    let record = host_task.await.expect("host task").expect("host session");
    let initial = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == record.session_id)
        .expect("session snapshot");
    assert_eq!(
        (initial.negotiated.width, initial.negotiated.height),
        (1214, 2160)
    );

    let recomputed = host
        .set_session_hardware_codec(record.session_id, false)
        .expect("recomputed negotiation");
    assert_eq!((recomputed.width, recomputed.height), (1214, 2160));

    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1440,
            height: 2560,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut NoopInjector,
    )
    .expect("attach portrait virtual display");
    let attached = host
        .active_sessions()
        .into_iter()
        .find(|item| item.session_id == record.session_id)
        .expect("attached snapshot");
    assert_eq!(
        (attached.negotiated.width, attached.negotiated.height),
        (1214, 2160)
    );
}
