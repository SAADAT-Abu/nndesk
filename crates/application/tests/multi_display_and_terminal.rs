//! v3 应用层多槽位虚拟屏、单连接多屏订阅、高刷与 4:4:4/HDR 互斥协商、音频/PTY 端口与纯终端网格测试。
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
    active: Mutex<Vec<VirtualDisplayHandle>>,
    untracked_detached: Mutex<Vec<(u16, String)>>,
    unverifiable_tokens: Mutex<Vec<String>>,
    fail_restore_once: Mutex<bool>,
}

impl Default for MultiSlotVirtualDisplaySpy {
    /// 每个替身独立记录单屏兜底调用和两类故障，避免并发测试互相影响。
    fn default() -> Self {
        Self {
            next_id: AtomicU16::new(100),
            bare_device_tokens: false,
            active: Mutex::new(Vec::new()),
            untracked_detached: Mutex::new(Vec::new()),
            unverifiable_tokens: Mutex::new(Vec::new()),
            fail_restore_once: Mutex::new(false),
        }
    }
}

impl VirtualDisplayPort for MultiSlotVirtualDisplaySpy {
    /// 覆盖设备名直传和复合令牌两种身份格式，确保断开清理不依赖令牌是否含等号。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let device = format!("\\\\.\\DISPLAY{id}");
        let token = if self.bare_device_tokens {
            device
        } else {
            format!("slot={};device={device}", spec.slot)
        };
        let handle = VirtualDisplayHandle::with_slot_mode(id, spec.slot, spec.mode, token);
        self.active.lock().expect("lock").push(handle.clone());
        Ok(handle)
    }

    /// 单独记录未登记屏的卸载请求，以检测批量还原是否越权触发单屏兜底。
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

    /// 身份不明和临时故障都保留设备供重试，只有活跃表已无对应令牌时才明确返回离线。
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
/// 3. 旧设备先离线但槽位尚未释放时，关闭复用该编号的新设备必须命中当前设备名。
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

/// 宿主合成的名称不等于端口令牌，只有完整占位描述可交由原会话按受管句柄关闭。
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

/// 回归锁死预存在/孤儿虚拟屏兜底卸载与跨会话隔离：
/// - 无人持有的孤儿屏仅允许显式单屏关闭，批量还原必须跳过；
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

/// 同一编号先后指向不同设备时，旧句柄不得删除新设备的缓存和订阅，也不能绕过其他会话的归属校验。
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

/// 回归锁死批量 `RestoreDisplays` 部分失败语义：
/// 当一块虚拟屏卸载成功、另一块底层返回身份无法确认（`InvalidState`）时，
/// 仅移除成功项的订阅与缓存拓扑，完整保留无法确认项的状态并返回明确错误。
/// 失败设备离线后仍需保留重试句柄，但活动画面与协商结果必须回到在线主屏。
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

/// 让断开和撤销共用真实握手与两块在线屏，避免直接修改宿主内部状态绕过归属校验。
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

/// 逆序卸载首项失败仍须处理其余屏，后续握手重试时不得误清已复用旧编号的设备。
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

/// 断网前一块设备已离线但仍在缓存，另一块的旧编号被复用，清理只能摘除设备名相符的缓存。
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

/// 设备名直传的超级屏同样具备稳定身份，断开前已复用其编号的唯一虚拟主屏必须保留。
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

/// 强制撤销遇到持续故障时，常驻开关不能让下一会话接管，故障消失后的握手仍要重试清理。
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

/// 验证「断开远控后保留虚拟显示器」开关：
/// - 开启时 `SessionClosing` 跳过卸载并将虚拟屏暂存至 `retained_virtual_displays`；
/// - 后续新会话重连时按设备名对齐实时 `display_id` 自动重新纳管，支持手动关闭或再次断开保留；
/// - 关闭该开关（默认）时，断开即卸载虚拟屏。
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

    // 模拟宿主机实时拓扑（驱动句柄 token 中设备名为 \\.\DISPLAY100，DXGI 实时 ID 为 1）
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, "\\\\.\\DISPLAY100"),
    ]);

    // 会话 1 正常断开：由于开启常驻虚拟屏，底层驱动不得卸载，句柄转入 retained_virtual_displays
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

    // 会话 2 重连：自动重新纳管保留的虚拟屏，按设备名对齐实时 ID=1，并同步写入分窗订阅快照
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

    // 模拟控制通道异常断开（断网，未收到 SessionClosing 直接调用 disconnect_session）：
    // 开启常驻开关时，手动虚拟屏仍应保留并允许下次重连无缝接管。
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

    // 断网后重连：应自动重新接管保留的虚拟屏并同步分窗订阅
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

    // 宿主主动撤销/踢出远控会话（revoke_session）：即使开启常驻开关也必须强制卸载，防止被踢对端桌面被继承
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

    // 关闭开关后重连：先前滞留的虚拟屏句柄不再被纳管而是自动清理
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

/// 回归锁死常驻虚拟屏重连纳管及显式还原的安全边界：
/// 1. 设备离线：原虚拟屏断开后被外部移除，重连绝不按旧 ID 盲目纳管，自动丢弃失效句柄；
/// 2. ID 复用：原虚拟屏离线后另一块不同设备名的虚拟屏复用了相同数字 ID，重连绝不误纳管到新屏上；
/// 3. 槽位冲突：另一活跃会话正占用同一槽位时，重连绝不抢占，且原保留句柄继续留存在 `retained_virtual_displays` 不丢失。
/// 4. 同槽还原：暂存屏失败不得转入本会话，重试时也不得误清复用旧编号的设备。
/// 5. 显式关闭暂存屏必须按句柄卸载，失败可重试，成功后不得留下可重新接管的记录。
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

    // 场景 1 & 2：设备离线 + 旧 ID 被另一块不同设备名的虚拟屏复用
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

    // 原设备 \\.\DISPLAY100 已离线，另一块新设备 \\.\DISPLAY200 复用了数字 ID=100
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

    // 场景 3：槽位冲突 —— s2 与 s3 同时在线，s2 挂载 slot 0（\\.\DISPLAY101）后断开保留；
    // 随后活跃会话 s3 占用了 slot 0（\\.\DISPLAY102）；此时 s4 连入不得抢占 slot 0，
    // 且 \\.\DISPLAY101 句柄必须继续保留在 retained_virtual_displays 中绝不丢失。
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

    // 活跃会话 s3 占用 slot 0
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

    // s4 连入：slot 0 已被 s3 占用，s4 不得纳管且 retained_virtual_displays 不得丢弃原句柄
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

/// 重连时只有超级屏订阅，单屏关闭和批量还原都必须把主流订阅补回实际恢复的物理屏。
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

/// 回归锁死「独占超级屏保留 -> 关闭常驻开关（含临时卸载失败重试）-> 首次重连」闭环：
/// 1. 关闭常驻开关时若底层卸载临时失败，必须保留可重试句柄而非 `mem::take` 后静默丢失；
/// 2. 首次重连必须在取拓扑/流协商快照之前完成滞留超级屏清理并回填物理主屏；
/// 3. 客户端收到的 `DisplayTopology`、`NegotiateStream.display_id` 与服务端实际 `subscribed_displays` 必须完全一致，绝不选中已卸载超级屏导致黑屏。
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

    // 1. 挂载独占超级屏，并模拟系统拓扑仅剩独占超级屏（物理屏已关断）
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

    // 2. 开启常驻时断开，超级屏被保留在 retained_virtual_displays 中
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

    // 3. 关闭常驻开关时模拟一次底层卸载失败：失败句柄必须保留以便后续重试，绝不丢失
    *spy_vdd.fail_restore_once.lock().expect("lock") = true;
    host.set_keep_virtual_displays_on_disconnect(false);
    assert_eq!(
        host.retained_virtual_displays().len(),
        1,
        "关闭常驻清理失败时必须保留可重试句柄"
    );
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 1);

    // 4. 首次重连：握手必须在采样拓扑与流协商前完成重试清理并回填物理主屏（id=0），
    //    客户端收到的 DisplayTopology、NegotiateStream 与服务端订阅全部一致。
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

/// 回归锁死重编号场景下按稳定设备名精准清理暂存虚拟屏：
/// 暂存屏 A（旧 id=2）重编号变为 id=1、另一块屏 B 复用 id=2 后，关闭常驻开关必须仅按稳定设备名清除 A，
/// 绝不能拿旧数字 ID=2 误清 B，重连客户端收到的拓扑中只保留物理屏与 B。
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

    // 1. 挂载虚拟屏 A（初始驱动编号 100），经拓扑刷新重绑为 id=2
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

    // 2. 开启常驻断开，A（记录着旧 id=2）进入 retained_virtual_displays
    host.handle_control_message(
        s1.session_id,
        &ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        },
        &mut injector,
    )
    .expect("s1 closing");
    assert_eq!(host.retained_virtual_displays().len(), 1);

    // 3. 系统发生重编号：A 变为 id=1，另一块虚拟屏 B（\\\\.\\DISPLAY_B）复用了 id=2
    let dev_b = "\\\\.\\DISPLAY_B";
    host.update_displays(vec![
        physical_display(0, true),
        virtual_display_desc(1, &dev_a),
        virtual_display_desc(2, dev_b),
    ]);

    // 4. 关闭常驻开关：底层按 token 卸载 A，缓存拓扑必须按稳定设备名只移除 A（id=1），完整保留 B（id=2）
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

    // 5. 重连验证客户端收到的 DisplayTopology 只保留物理屏与 B，不包含已卸载的 A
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

/// 回归锁死：当底层因无头主屏占着槽位 0 而将客户端请求的 `slot=0` 顺延分配到 `slot=1` 时，
/// `SessionVirtualDisplaySlots` 必须保留底层返回的真实槽位 `1`（而非覆写回 `0`），
/// 保证后续再新建第二块扩展屏时不会与已挂载的 `slot=1` 碰撞。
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
