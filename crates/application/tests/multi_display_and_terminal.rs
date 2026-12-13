//! v3 应用层多槽位虚拟屏、单连接多屏订阅、高刷与 4:4:4/HDR 互斥协商、音频/PTY 端口与纯终端网格测试。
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
    active: Mutex<Vec<VirtualDisplayHandle>>,
    untracked_detached: Mutex<Vec<(u16, String)>>,
    unverifiable_tokens: Mutex<Vec<String>>,
}

impl Default for MultiSlotVirtualDisplaySpy {
    fn default() -> Self {
        Self {
            next_id: AtomicU16::new(100),
            active: Mutex::new(Vec::new()),
            untracked_detached: Mutex::new(Vec::new()),
            unverifiable_tokens: Mutex::new(Vec::new()),
        }
    }
}

impl VirtualDisplayPort for MultiSlotVirtualDisplaySpy {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!("slot={};device=\\\\.\\DISPLAY{}", spec.slot, id),
        );
        self.active.lock().expect("lock").push(handle.clone());
        Ok(handle)
    }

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

    // 初始 2 块物理屏：允许最多再挂 3 块扩展虚拟屏（总屏 2 + 3 = 5）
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

    // 连续挂载 3 块扩展虚拟屏（槽位 0、1、2），绝不误拆前序槽位！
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

    // 越界槽位 3（第 4 块扩展屏）必须明确报错拒绝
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

    // 单连接多屏分窗订阅：订阅第 1 块扩展屏与物理副屏，关闭副屏仅退订不断主连接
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

    // 单独拔除中间槽位虚拟屏，其余 2 块虚拟屏保持完好且对应订阅自动清理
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

    // 当物理屏增加到 4 块时（4 物理 + 已有 2 虚拟 -> 先清空重测：4 物理屏下挂第 2 块扩展虚拟屏触发 5 总屏上限）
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

    // 切换进入独占超级屏：自动卸下扩展虚拟屏，仅保留 1 块超级屏句柄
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

    // 会话断开时自动清空并恢复物理拓扑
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

    // 即使当前枚举到的物理主屏仅 60Hz，只要主机支持虚拟显示器高刷，请求 144fps 必须放行！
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

    // 硬件声明 4:4:4 与 10-bit HDR 互斥：在真彩基础上打开 HDR -> 自动切常规色彩 4:2:0 + Bit10 并给出明确原因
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

    // 在 HDR 基础上新开启真彩 4:4:4 -> 自动关闭 HDR 保留 Yuv444 + Bit8 并给出明确原因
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
            .any(|r| r.contains("真彩"))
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

/// 回归锁死虚拟屏编号漂移根因：
/// 1. 驱动返回的初始 `handle.display_id` 与 DXGI 真实 `display_id` 不一致时，经 `rebind_virtual_display_id` 对齐后可精确拔除；
/// 2. 拔除第 1 块虚拟屏导致第 2 块虚拟屏 DXGI 编号从 2 顺移至 1 时，`update_displays` 按设备名统一校正句柄编号、活跃屏与分窗订阅。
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

    // 关闭虚拟屏 #1（DXGI ID=1）
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("detach rebound vdd #1");
    assert_eq!(host.session_virtual_displays(record.session_id).len(), 1);

    // DXGI 刷新拓扑：剩余的 DISPLAY101 从 ID=2 顺移为 ID=1
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY101"),
    ]);
    assert_eq!(host.active_display_id(record.session_id), Some(1));
    assert!(host.subscribed_displays(record.session_id).contains_key(&1));

    // 再次关闭虚拟屏 #1（原 DISPLAY101）
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 1 },
        &mut injector,
    )
    .expect("detach shifted vdd #2 at id 1");
    assert!(host.session_virtual_displays(record.session_id).is_empty());
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

/// 回归锁死预存在/孤儿虚拟屏兜底卸载与跨会话隔离：
/// - 若宿主机拓扑中已有未登记在当前会话的虚拟屏且无其他活跃会话占用，关闭与 `RestoreDisplays` 均可按设备名兜底卸载；
/// - 若该虚拟屏归属另一活跃会话，则必须返回 `AppError::Conflict` 拒绝越权关闭。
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
    // 会话 B 挂载了一块专属虚拟屏（驱动分配 ID=100）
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

    // 会话 A 试图关闭会话 B 持有的虚拟屏 -> 必须被跨会话隔离拒绝
    let conflict = host
        .handle_control_message(
            session_a.session_id,
            &ControlMessage::DetachVirtualDisplay { display_id: b_id },
            &mut injector,
        )
        .expect_err("must reject detaching another session's virtual display");
    assert!(matches!(conflict, AppError::Conflict(_)));

    // 会话 A 单独关闭无人认领的孤儿虚拟屏 #1（\\\\.\\DISPLAY2）-> 兜底卸载成功并从拓扑移除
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

    // 会话 B 释放自有虚拟屏后，若宿主机拓扑中仍有归属不明的孤儿虚拟屏：
    // 批量 `RestoreDisplays` 不得越权盲拆未知归属屏幕，需留给用户显式单屏 `DetachVirtualDisplay` 关闭。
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

    // 用户显式单屏关闭 #1（\\.\DISPLAY3）时，才按设备名精确兜底卸载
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

/// 回归锁死跨进程隔离：两个独立宿主实例各持有一块虚拟屏时，
/// 进程 A 执行 `RestoreDisplays` 仅卸载进程 A 确认归属的屏幕，绝不拆掉进程 B 正在使用的虚拟屏。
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
    // 进程 A 与进程 B 各挂载一块虚拟屏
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

    // 两个进程都能在系统拓扑枚举中同时看到这两块在线虚拟屏
    let combined_topology = vec![
        physical_display(0, true),
        virtual_display_desc(id_a, &format!("\\\\.\\DISPLAY{id_a}")),
        virtual_display_desc(id_b, &format!("\\\\.\\DISPLAY{id_b}")),
    ];
    host_proc_a.update_displays(combined_topology.clone());
    host_proc_b.update_displays(combined_topology);

    // 进程 A 连续两次执行 RestoreDisplays（第一次清自有屏，第二次已无自有句柄但拓扑中仍有进程 B 的虚拟屏）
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

    // 进程 B 持有的虚拟屏必须完好无损地留在底层活跃表中，且未触发任何 untracked 卸载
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

/// 回归锁死批量 `RestoreDisplays` 部分失败语义：
/// 当一块虚拟屏卸载成功、另一块底层返回身份无法确认（`InvalidState`）时，
/// 仅移除成功项的订阅与缓存拓扑，完整保留无法确认项的状态并返回明确错误。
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

    // 挂载两块扩展虚拟屏并分别订阅分窗流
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

    // 模拟 slot 1 对应句柄底层身份无法核实（返回 InvalidState）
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

    // 成功项 id_ok 已被卸载并从缓存拓扑与订阅移除；无法确认项 id_unverifiable 完整保留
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
}
