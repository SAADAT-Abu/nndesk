//! Regression tests for the pure Rust terminal grid (fragmented UTF-8, ITU-T colon SGR, minimum
//! lines kept across the two-phase reconnect resize) and host software encoding clamping/display
//! switch consistency.
//!
//! @author kongweiguang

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
    AppError, AudioDeviceBrief, AudioEndpointPort, AuthMethod, CodecCapabilities, ControlMessage,
    DEFAULT_SCROLLBACK_LINES, DefaultHostAuthVerifier, DisplayDescriptor, HostSessionConfig,
    HostSessionOrchestrator, PersistentTerminalPort, ReliableInputEvent, ShutdownDeadline,
    TerminalColor, TerminalOutputChunk, TerminalScreenGrid, TerminalSessionInfo,
    ViewerConnectRequest, ViewerSessionOrchestrator, VirtualDisplayMode,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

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

#[derive(Default)]
struct SimpleVddPort {
    next_id: AtomicU16,
    active: Mutex<Vec<VirtualDisplayHandle>>,
}

impl VirtualDisplayPort for SimpleVddPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 200;
        let h = VirtualDisplayHandle::with_slot_mode(id, spec.slot, spec.mode, format!("vdd-{id}"));
        self.active.lock().expect("lock").push(h.clone());
        Ok(h)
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

fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("显示屏 {}", id + 1),
        model_name: Some(format!("DELL-{id}")),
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

#[test]
fn terminal_screen_grid_handles_split_utf8_cjk_sgr_scrollback_alt_screen_and_port_traits() {
    let mut grid = TerminalScreenGrid::new(4, 12, DEFAULT_SCROLLBACK_LINES);

    let stream = "\x1b]0;NNDesk PowerShell\x07\x1b[1;38;2;37;99;235m远程\x1b[0mOK\r\nLine2\r\nLine3\r\nLine4\r\nLine5";
    for chunk in stream.as_bytes().chunks(3) {
        grid.feed_bytes(chunk);
    }

    assert_eq!(grid.title(), Some("NNDesk PowerShell"));
    assert_eq!(grid.scrollback_len(), 1);

    grid.scroll_by(1);
    assert!(!grid.cursor().visible, "翻阅历史滚屏时应隐藏实时光标");
    let top_row = grid.visible_row(0).expect("row 0");
    assert_eq!(top_row[0].ch, '远');
    assert_eq!(top_row[0].fg, TerminalColor::Rgb(37, 99, 235));
    assert!(top_row[0].flags.bold && top_row[0].flags.wide);
    assert!(top_row[1].flags.wide_spacer);
    assert_eq!(top_row[2].ch, '程');
    assert_eq!(grid.extract_selection_text(0, 0, 0, 5), "远程OK");

    grid.set_scroll_offset(0);
    grid.feed_bytes(b"\x1b[?1049h\x1b[2J\x1b[1;1HVIM ALT\x1b[?25l");
    assert!(grid.is_alternate_screen());
    assert_eq!(grid.extract_selection_text(0, 0, 0, 7), "VIM ALT");
    grid.feed_bytes(b"\x1b[?25h\x1b[?1049l");
    assert!(!grid.is_alternate_screen());
    assert_eq!(grid.extract_selection_text(3, 0, 3, 5), "Line5");

    struct DummyAudioEndpoint;
    impl AudioEndpointPort for DummyAudioEndpoint {
        fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
            Ok(Vec::new())
        }
        fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
            Ok(Vec::new())
        }
        fn activate_virtual_mic_as_default(
            &self,
            _preferred: Option<&str>,
        ) -> Result<Option<AudioDeviceBrief>, AppError> {
            Ok(None)
        }
        fn restore_original_default_mic(&self) -> Result<bool, AppError> {
            Ok(false)
        }
    }

    struct DummyPtyPort;
    impl PersistentTerminalPort for DummyPtyPort {
        fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError> {
            Ok(Vec::new())
        }
        fn open_session(
            &self,
            session_id: String,
            name: String,
            shell: Option<String>,
            rows: u16,
            cols: u16,
        ) -> Result<TerminalSessionInfo, AppError> {
            Ok(TerminalSessionInfo {
                session_id,
                name,
                shell: shell.unwrap_or_else(|| "pwsh".to_owned()),
                rows,
                cols,
                created_at_unix_secs: 0,
                alive: true,
            })
        }
        fn attach_session(
            &self,
            session_id: &str,
            rows: u16,
            cols: u16,
        ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError> {
            Ok((
                TerminalSessionInfo {
                    session_id: session_id.to_owned(),
                    name: "Tab 1".to_owned(),
                    shell: "pwsh".to_owned(),
                    rows,
                    cols,
                    created_at_unix_secs: 0,
                    alive: true,
                },
                b"replay".to_vec(),
            ))
        }
        fn rename_session(&self, _id: &str, _name: String) -> Result<(), AppError> {
            Ok(())
        }
        fn write_stdin(&self, _id: &str, _data: &[u8]) -> Result<(), AppError> {
            Ok(())
        }
        fn resize_session(&self, _id: &str, _rows: u16, _cols: u16) -> Result<(), AppError> {
            Ok(())
        }
        fn drain_output(&self, _id: &str) -> Result<Vec<TerminalOutputChunk>, AppError> {
            Ok(Vec::new())
        }
        fn kill_session(&self, _id: &str) -> Result<(), AppError> {
            Ok(())
        }
        fn kill_all_sessions(&self) -> Result<(), AppError> {
            Ok(())
        }
    }

    let audio_port: Arc<dyn AudioEndpointPort> = Arc::new(DummyAudioEndpoint);
    let pty_port: Arc<dyn PersistentTerminalPort> = Arc::new(DummyPtyPort);
    assert!(!audio_port.recover_stale_endpoint_on_startup().expect("ok"));
    assert_eq!(
        pty_port
            .open_session("s1".to_owned(), "PS".to_owned(), None, 24, 80)
            .expect("open")
            .rows,
        24
    );
}

#[test]
fn terminal_sgr_colon_subparams_underline_color_cjk_erase_and_two_phase_resize() {
    let mut grid = TerminalScreenGrid::new(4, 16, DEFAULT_SCROLLBACK_LINES);

    // 1. ITU-T T.416 colon sub-parameter SGR (38:2::r:g:b, 4:3 curly underline, 38:5:208, 4:0
    //    underline off) and the 58;2;1;2;4 underline color do not wrongly enable bold/dim/underline
    grid.feed_bytes(b"\x1b[38:2::37:99:235;4:3mA\x1b[38:5:208;4:0;58;2;1;2;4mB\x1b[0m\r\n");
    let row0 = grid.visible_row(0).expect("row0");
    assert_eq!(row0[0].ch, 'A');
    assert_eq!(row0[0].fg, TerminalColor::Rgb(37, 99, 235));
    assert!(row0[0].flags.underline);
    assert_eq!(row0[1].ch, 'B');
    assert_eq!(row0[1].fg, TerminalColor::Indexed(208));
    assert!(!row0[1].flags.underline);
    assert!(!row0[1].flags.bold);
    assert!(!row0[1].flags.dim);

    // 2. When the right half of a CJK double-width character is erased by CSI K, the left half must
    //    be cleared automatically without ghosting
    grid.feed_bytes("中文\x1b[2G\x1b[K!\r\nLine3\r\nPS C:\\> ".as_bytes());
    let row1 = grid.visible_row(1).expect("row1");
    assert_eq!(row1[0].ch, ' ');
    assert!(!row1[0].flags.wide);
    assert_eq!(row1[1].ch, '!');

    // 3. Simulate the ConPTY two-phase reconnect resize(rows - 1) -> resize(rows): the bottom
    //    active prompt line must never be cut off and lost
    assert_eq!(grid.cursor().row, 3);
    grid.resize(3, 16);
    grid.resize(4, 16);
    assert_eq!(grid.scrollback_len(), 1);
    assert_eq!(grid.extract_selection_text(2, 0, 2, 8), "PS C:\\>");
    assert_eq!(grid.cursor().row, 2);
}

#[tokio::test]
async fn host_software_codec_clamp_and_virtual_display_switch_keep_negotiated_invariants() {
    let viewer_id = EndpointIdentity::parse("nndesk_v3_clamp_viewer_0123").expect("id");
    let host_id = EndpointIdentity::parse("nndesk_v3_clamp_host_012345").expect("id");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2160;
    caps.max_fps = 144;

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "clamp-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![physical_display(0, true), physical_display(1, false)],
                default_profile: StreamProfile::office_true_color(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(Arc::new(SimpleVddPort::default())),
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], now, 600, false)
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
            .expect("handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::office_true_color(),
    )
    .expect("viewer");

    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::office_true_color(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: caps,
                client_name: "ClampViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("connect");

    let record = accept_task.await.expect("record");
    assert_eq!(record.negotiated.selected_codec, VideoCodecKind::Hevc);
    assert_eq!(record.negotiated.chroma, ChromaSubsampling::Yuv444);

    let mut injector = NoopInjector;

    // 1. Attach a virtual display (orchestrator.displays has not yet refreshed the new display
    //    id=200): negotiated.display_id must sync to 200 and never flash back to 0
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach vdd");

    // 2. After turning off hardware codecs (forced software encoding), send UpdateProfile(Hevc +
    //    Yuv444): it must stay clamped to H264 + Yuv420 + Bit8 and keep display_id = 200
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SetHardwareCodec { enabled: false },
        &mut injector,
    )
    .expect("disable hw codec");

    let mut custom_req = StreamProfile::office_true_color();
    custom_req.target_fps = 120;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::UpdateProfile(custom_req),
        &mut injector,
    )
    .expect("update profile while sw codec");

    let sw_neg = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == record.session_id)
        .expect("active session")
        .negotiated;
    assert_eq!(sw_neg.selected_codec, VideoCodecKind::H264);
    assert_eq!(sw_neg.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(sw_neg.color_depth, ColorDepth::Bit8);
    assert_eq!(sw_neg.display_id, 200);
    assert!(
        sw_neg
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("Software codec"))
    );

    // 3. Turn hardware codecs back on: Hevc + Yuv444 are restored automatically from
    //    current_profile
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SetHardwareCodec { enabled: true },
        &mut injector,
    )
    .expect("re-enable hw codec");
    let hw_neg = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == record.session_id)
        .expect("active session")
        .negotiated;
    assert_eq!(hw_neg.selected_codec, VideoCodecKind::Hevc);
    assert_eq!(hw_neg.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(hw_neg.display_id, 200);
}
