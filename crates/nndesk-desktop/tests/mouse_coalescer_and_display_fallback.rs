//! 主控端零积压鼠标移动最新值合并器（`MouseMoveCoalescer`）、物理屏超上限自动回退超级屏与远程服务提权回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AppError, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier,
    DisplayDescriptor, FileTransferService, HostPlatformCapabilities, HostSessionConfig,
    HostSessionOrchestrator, KeyState, MouseButton, ReliableInputEvent, RemotePowerAction,
    ShutdownDeadline, SystemControlKind, ViewerConnectRequest,
    host::host_orchestrator::DisplayEnumerator,
    ports::{
        media::{
            DisplayInfo, InputInjector, VirtualDisplayHandle, VirtualDisplayPort,
            VirtualDisplaySpec,
        },
        system::HostPowerControlPort,
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_control_os::{
        PHYSICAL_DISPLAY_FALLBACK_USER_HINT, execute_input_elevation_with,
        is_physical_display_mode_mismatch,
    },
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::{CoalescedMouseEvent, DesktopSessionBridge, MouseMoveCoalescer},
    shared_peer::current_device_os,
    viewer_pumps::should_activate_uac_warning_for_rejection,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, SessionPhase, StreamProfile, VideoCodecKind, VirtualDisplayMode,
};
use nndesk_infrastructure::{
    HostServiceRuntimeState, InfraError, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;

/// 构造仅启用 H.264 软编解码的轻量测试能力集合。
fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// `win_sendinput_worker.rs:55` 生产真实 UIPI 拦截原因及其经 `AppError::PermissionDenied` 格式化后的完整线缆原文（含 `"管理员提权窗口"`）。
const REAL_UIPI_DENIED_REASON: &str =
    "SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面、系统截屏覆盖层或管理员提权窗口）";
const REAL_UIPI_WIRE_FULL_TEXT: &str = "Permission limited: SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面、系统截屏覆盖层或管理员提权窗口）";
/// UIPI rejection text as sent by hosts that predate the English translation.
const LEGACY_UIPI_WIRE_FULL_TEXT: &str =
    "权限受限：SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面、系统截屏覆盖层或管理员提权窗口）";

/// 可按开关模拟生产真实 `SendInput / UIPI` 权限拦截的零桌面副作用输入注入器。
struct TinyInjector {
    simulate_uipi: Arc<AtomicBool>,
}

impl InputInjector for TinyInjector {
    fn inject_reliable(&mut self, ev: &ReliableInputEvent) -> Result<(), AppError> {
        if !matches!(ev, ReliableInputEvent::ReleaseAllModifiers)
            && self.simulate_uipi.load(Ordering::Acquire)
        {
            return Err(AppError::PermissionDenied(
                REAL_UIPI_DENIED_REASON.to_owned(),
            ));
        }
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 验证 `MouseMoveCoalescer` 在 1000Hz 突发绝对移动下零排队积压、100% 保留最终落点，且点击前清除陈旧待发绝对坐标。
#[test]
fn mouse_coalescer_overwrites_absolute_preserves_final_stop_point_and_clears_before_click() {
    let coalescer = MouseMoveCoalescer::new();
    assert_eq!(coalescer.try_pop(), None);
    for step in 1..=500u16 {
        coalescer.push_absolute(0, step * 100, step * 80);
    }
    let expected = CoalescedMouseEvent::Absolute {
        display_id: 0,
        x_norm: 50_000,
        y_norm: 40_000,
    };
    assert_eq!(coalescer.try_pop(), Some(expected));
    assert_eq!(coalescer.try_pop(), None);

    coalescer.push_absolute(1, 12_345, 54_321);
    coalescer.clear_pending_absolute();
    assert_eq!(coalescer.try_pop(), None);
}

/// 验证高速甩鼠大增量在 `i32` 累加器中零丢失聚合，消费端按 `i16::MIN..=i16::MAX` 精确分块且不受 `clear_pending_absolute` 影响。
#[tokio::test]
async fn mouse_coalescer_accumulates_high_speed_relative_deltas_into_i16_chunks_without_loss() {
    let coalescer = Arc::new(MouseMoveCoalescer::new());
    coalescer.push_relative(0, 0);
    assert_eq!(coalescer.try_pop(), None);

    coalescer.push_relative(30_000, -25_000);
    coalescer.push_relative(30_000, -25_000);
    coalescer.push_relative(20_000, 0);
    coalescer.push_absolute(0, 9_999, 8_888);
    coalescer.clear_pending_absolute();

    let (mut sum_dx, mut sum_dy, mut chunks) = (0i32, 0i32, 0usize);
    while let Some(ev) = coalescer.try_pop() {
        match ev {
            CoalescedMouseEvent::Relative { dx, dy } => {
                sum_dx += i32::from(dx);
                sum_dy += i32::from(dy);
                chunks += 1;
            }
            CoalescedMouseEvent::Absolute { .. } => panic!("已清理的绝对位置不得弹出"),
        }
    }
    assert_eq!((chunks, sum_dx, sum_dy), (3, 80_000, -50_000));

    let c_bg = Arc::clone(&coalescer);
    let waiter = tokio::spawn(async move { (c_bg.recv().await, c_bg.recv().await) });
    tokio::task::yield_now().await;
    coalescer.push_relative(-420, 315);
    tokio::time::sleep(Duration::from_millis(20)).await;
    coalescer.close();

    let (first, after_close) = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("coalescer finish")
        .expect("join waiter");
    assert_eq!(
        first,
        Some(CoalescedMouseEvent::Relative { dx: -420, dy: 315 })
    );
    assert_eq!(after_close, None);
}

/// 验证远程请求启用高权限系统服务的全分支状态机（非 Windows、已运行免 UAC、安装成功、用户取消 UAC）。
#[test]
fn execute_input_elevation_covers_non_windows_already_running_install_and_uac_cancel() {
    assert!(is_physical_display_mode_mismatch(
        "暂不支持所需能力：physical_display_mode_mismatch (物理屏仅支持 2240x1400)"
    ));
    assert!(!PHYSICAL_DISPLAY_FALLBACK_USER_HINT.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE));
    assert!(should_activate_uac_warning_for_rejection(Some(
        REAL_UIPI_WIRE_FULL_TEXT
    )));
    assert!(should_activate_uac_warning_for_rejection(Some(
        LEGACY_UIPI_WIRE_FULL_TEXT
    )));
    assert!(!should_activate_uac_warning_for_rejection(Some(
        "View-only sessions cannot request enabling the host elevated system service"
    )));
    assert!(!should_activate_uac_warning_for_rejection(Some(
        "启用被控端高权限系统服务未完成：系统控制权限不足：用户取消了管理员权限确认（UAC）"
    )));

    let state_of = |on: bool| {
        if on {
            HostServiceRuntimeState::Running
        } else {
            HostServiceRuntimeState::NotInstalled
        }
    };
    let no_uac = || panic!("严禁触发 UAC");
    // 1. 非 Windows 平台诚实拒绝；2. 服务已运行则免弹 UAC 直接成功
    assert!(execute_input_elevation_with(false, || Ok(state_of(false)), no_uac).is_err());
    let already = execute_input_elevation_with(true, || Ok(state_of(true)), no_uac).unwrap();
    assert!(already.contains("system service is already running"));

    // 3. 服务未安装 -> 受控拉起安装成功 -> 回读 Running
    let (installed_flag, install_calls) = (AtomicBool::new(false), AtomicUsize::new(0));
    let installed_ok = execute_input_elevation_with(
        true,
        || Ok(state_of(installed_flag.load(Ordering::Acquire))),
        || {
            install_calls.fetch_add(1, Ordering::SeqCst);
            installed_flag.store(true, Ordering::Release);
            Ok(())
        },
    )
    .expect("install ok");
    assert_eq!(install_calls.load(Ordering::SeqCst), 1);
    assert!(installed_ok.contains("installed and started"));

    // 4. 被控端用户取消 UAC 时返回清晰中文说明
    let cancel_uac = || {
        Err(InfraError::PermissionDenied {
            action: "launch_elevated_host_driver_setup",
            reason: "用户取消了管理员权限确认（UAC）".to_owned(),
        })
    };
    let err_msg = execute_input_elevation_with(true, || Ok(state_of(false)), cancel_uac)
        .expect_err("uac cancelled should fail");
    assert!(err_msg.contains("UAC"));
}

/// 模拟物理屏上限为 `2240x1400` 的系统控制端口：超限或任意窗口分辨率均返回 `physical_display_mode_mismatch`。
struct PhysicalLimitPowerControl;

impl HostPowerControlPort for PhysicalLimitPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_display_mode_switch: true,
            supports_virtual_display: true,
            ..HostPlatformCapabilities::default()
        }
    }
    fn execute_power_action(&self, _: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_display_mode(&self, _: u16, w: u32, h: u32, _: u16) -> Result<(), AppError> {
        if w == 2240 && h == 1400 {
            return Ok(());
        }
        Err(AppError::from(InfraError::Unsupported {
            feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
            reason: format!("物理屏不支持 {w}x{h}"),
        }))
    }
}

/// 观测型超级屏虚拟显示器端口：记录自动回退挂载的 `VirtualDisplaySpec` 与还原次数。
///
/// 与真实 IddCx 驱动一致，插屏后模拟设备立即出现在系统枚举中、卸载后立即消失，句柄令牌里的设备名
/// 就是枚举名；宿主因此能按真实设备身份确认新屏是否可见，而不是靠临时编号猜屏。
#[derive(Default)]
struct RecordingVirtualDisplayPort {
    specs: Mutex<Vec<VirtualDisplaySpec>>,
    visible: Mutex<Vec<DisplayInfo>>,
    restores: AtomicUsize,
}

impl RecordingVirtualDisplayPort {
    /// 构造始终带一块物理内屏（与 `HostSessionConfig` 一致）的模拟宿主枚举源。
    fn with_physical_panel() -> Arc<Self> {
        let port = Self::default();
        port.visible
            .lock()
            .expect("visible lock")
            .push(physical_panel());
        Arc::new(port)
    }

    /// 供被控端枚举依赖读取的当前可见显示器快照（物理内屏加已插上的模拟虚拟屏）。
    fn enumerate(&self) -> Vec<DisplayInfo> {
        self.visible.lock().expect("visible lock").clone()
    }
}

/// 模拟宿主真实存在且与初始拓扑一致的物理内屏。
fn physical_panel() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "Physical Panel".to_owned(),
        width: 2240,
        height: 1400,
        refresh_hz: 60,
        is_primary: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
        ..DisplayInfo::default()
    }
}

impl VirtualDisplayPort for RecordingVirtualDisplayPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.specs.lock().expect("specs lock").push(spec);
        let device = "NNDesk Super Screen".to_owned();
        let mut visible = self.visible.lock().expect("visible lock");
        // 真实驱动插上的屏幕会排在现有枚举末尾；编号与设备名必须同时落下，避免两次加锁出现不一致快照。
        let next_id = visible
            .iter()
            .map(|display| display.id + 1)
            .max()
            .unwrap_or(0);
        // 独占超级屏必须是唯一主屏，与 `synthesize_virtual_display_list` 的语义保持一致。
        if spec.make_primary {
            for display in visible.iter_mut() {
                display.is_primary = false;
            }
        }
        visible.push(DisplayInfo {
            id: next_id,
            name: device.clone(),
            width: spec.width,
            height: spec.height,
            refresh_hz: spec.refresh_hz,
            is_primary: spec.make_primary,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
            ..DisplayInfo::default()
        });
        Ok(VirtualDisplayHandle::with_slot_mode(
            next_id,
            spec.slot,
            spec.mode,
            format!("slot={};device={device}", spec.slot),
        ))
    }

    /// 卸载按句柄设备名生效，与生产驱动一致：编号可能被后续屏幕复用，不能用作身份。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        let Some(device) = handle.device_name() else {
            return Ok(());
        };
        self.visible
            .lock()
            .expect("visible lock")
            .retain(|display| !display.is_virtual || !display.name.eq_ignore_ascii_case(device));
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        self.visible
            .lock()
            .expect("visible lock")
            .retain(|display| !display.is_virtual);
        Ok(())
    }
}

/// 桌面端环回集成测试夹具（持有双端 Iroh 节点、被控服务与主控桥接器）。
struct DesktopLoopbackHarness {
    _temp: TempDir,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_svc: Arc<HostRuntimeService>,
    host_orch: Arc<HostSessionOrchestrator>,
    viewer: Arc<LiveViewerSession>,
    bridge: Arc<DesktopSessionBridge>,
    simulate_uipi: Arc<AtomicBool>,
}

impl DesktopLoopbackHarness {
    /// 启动带可选虚拟屏端口与显示器枚举依赖的环回被控端，并建立指定权限模式的主控会话。
    ///
    /// 枚举依赖必须与虚拟屏端口共享同一份可见设备快照，否则模拟驱动插上的设备在系统枚举里不可见，
    /// 宿主的身份确认永远失败；生产环境传 `None` 时保持真实 DXGI/SCK 枚举。
    async fn start(
        vdd_port: Option<Arc<dyn VirtualDisplayPort>>,
        display_enumerator: Option<DisplayEnumerator>,
        access_mode: AccessMode,
    ) -> Self {
        let temp = TempDir::new().expect("tempdir");
        let rt = tokio::runtime::Handle::current();
        let host_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("bind host"),
        );
        let viewer_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("bind viewer"),
        );
        let host_config = HostSessionConfig {
            host_name: "fallback-desktop-host".to_owned(),
            host_os: current_device_os(),
            capabilities: h264_software_caps(),
            displays: vec![DisplayDescriptor {
                id: 0,
                name: "Physical Panel".to_owned(),
                width: 2240,
                height: 1400,
                refresh_hz: 60,
                is_primary: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
                ..DisplayDescriptor::default()
            }],
            default_profile: StreamProfile::balanced(),
        };
        let policy = AccessPolicy {
            default_access_mode: access_mode,
            ..AccessPolicy::default()
        };
        let auth = Arc::new(DefaultHostAuthVerifier);
        // 注入枚举依赖时以它的首帧为初始可见拓扑，避免夹具内“配置拓扑”与“枚举拓扑”两套事实源。
        let cap_info = match &display_enumerator {
            Some(enumerate) => enumerate(),
            None => vec![AcceptanceDesktopCapturer::display_info(320, 240)],
        };
        let host_orch = HostSessionOrchestrator::new(policy, host_config, auth, vdd_port).unwrap();
        let host_orch = match display_enumerator {
            Some(enumerate) => host_orch.with_display_enumerator(enumerate),
            None => host_orch,
        };
        let host_orch = Arc::new(host_orch);
        let pin = host_orch
            .rotate_temporary_pin([2, 4, 6, 8, 1, 3, 5, 7], Utc::now(), 300, false)
            .expect("pin");

        let ft = Arc::new(FileTransferService::new());
        let mut deps = HostRuntimeDeps::production(
            Arc::clone(&host_ep),
            Arc::clone(&host_orch),
            Arc::clone(&ft),
            None,
            cap_info,
            temp.path().join("dl"),
        );
        deps.system_control = Arc::new(PhysicalLimitPowerControl);
        deps.prefer_hardware_encoder = false;
        deps.prefer_vram_zero_copy = false;
        deps.enable_audio_capture = false;
        deps.use_paired_capture_and_input = false;
        let simulate_uipi = Arc::new(AtomicBool::new(false));
        let uipi_for_inj = Arc::clone(&simulate_uipi);
        deps.capturer_builder =
            Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(320, 240))));
        deps.injector_builder = Arc::new(move |_| {
            Ok(Box::new(TinyInjector {
                simulate_uipi: Arc::clone(&uipi_for_inj),
            }))
        });
        let host_svc = HostRuntimeService::start(&rt, deps);

        let viewer = LiveViewerSession::create(ViewerSessionInit {
            device_name: "fallback-desktop-host".to_owned(),
            runtime: rt,
            endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: host_ep.local_peer_address().expect("host addr"),
                device_id: None,
                access_mode,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: h264_software_caps(),
                client_name: "fallback-viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: ft,
            clipboard: None,
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("create viewer");
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(8));
        let snap = viewer.connect_and_start(deadline).await.expect("connect");
        assert_eq!(snap.phase, SessionPhase::Streaming);
        let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
        Self {
            _temp: temp,
            host_ep,
            viewer_ep,
            host_svc,
            host_orch,
            viewer,
            bridge,
            simulate_uipi,
        }
    }

    /// 在有界超时内轮询桥接队列等待指定类型的 `SystemControlAck`。
    async fn wait_for_ack(&self, expected_kind: SystemControlKind) -> SystemControlAck {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(ack) = self
                .bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|a| a.action == expected_kind)
            {
                return ack;
            }
            assert!(Instant::now() < deadline, "等待 {expected_kind:?} 回执超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 有界优雅回收测试会话与双端 Iroh 传输节点。
    async fn teardown(self) {
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
        let _ = self.viewer.disconnect_and_stop("test done", sd).await;
        self.host_svc.shutdown(sd).await.expect("shutdown host_svc");
        self.viewer_ep.shutdown(sd.as_instant()).await.expect("vep");
        self.host_ep.shutdown(sd.as_instant()).await.expect("hep");
    }
}

/// 验证桌面被控端收到超物理上限 `SetDisplayMode` 时：
/// 1) 无虚拟屏驱动时返回干净人性化中文说明，绝不裸露 `physical_display_mode_mismatch`；
/// 2) 观看模式调用 `DesktopSessionBridge::request_input_elevation` 诚实回发 `InputElevationRequired(accepted=false)`；
/// 3) 有虚拟屏驱动时自动挂载独占超级屏（`refresh_hz.max(60)`）并返回成功回执，随后 `RestoreDisplays` 完整还原。
#[tokio::test]
async fn desktop_host_set_display_mode_mismatch_falls_back_to_super_screen_or_clean_chinese_hint() {
    let kind_elev = SystemControlKind::InputElevationRequired;
    // 场景 A：未启用虚拟屏驱动返回人性化引导 + 真实生产 UIPI 全文（含「管理员提权窗口」）必须点亮 uac_warning
    let h_a = DesktopLoopbackHarness::start(None, None, AccessMode::FullControl).await;
    h_a.bridge.set_display_mode(0, 3840, 2160, 60).unwrap();
    let rejected_ack = h_a.wait_for_ack(SystemControlKind::DisplayMode).await;
    assert!(!rejected_ack.accepted);
    let rejected_detail = rejected_ack.detail.unwrap_or_default();
    assert_eq!(rejected_detail, PHYSICAL_DISPLAY_FALLBACK_USER_HINT);
    assert!(!rejected_detail.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE));

    h_a.simulate_uipi.store(true, Ordering::Release);
    let click = ReliableInputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Pressed,
        display_id: 0,
        pos: None,
    };
    h_a.bridge.send_reliable_input(click).expect("uipi click");
    let uipi_ack = h_a.wait_for_ack(kind_elev).await;
    assert!(!uipi_ack.accepted);
    assert_eq!(uipi_ack.detail.as_deref(), Some(REAL_UIPI_WIRE_FULL_TEXT));
    assert!(h_a.viewer.uac_warning());
    h_a.teardown().await;
    assert!(!should_activate_uac_warning_for_rejection(Some("普通拒绝")));

    // 场景 B：观看模式请求远程高权限接管时不弹 UAC、通过 EnableHostService 回传中文拒绝详情且不误置 uac_warning
    let h_vo = DesktopLoopbackHarness::start(None, None, AccessMode::ViewOnly).await;
    assert!(!h_vo.viewer.uac_warning());
    h_vo.bridge.request_input_elevation().unwrap();
    let elev_ack = h_vo
        .wait_for_ack(SystemControlKind::EnableHostService)
        .await;
    assert!(!elev_ack.accepted);
    assert!(elev_ack.detail.unwrap_or_default().contains("View-only"));
    assert!(!h_vo.viewer.uac_warning());
    h_vo.teardown().await;

    // 场景 C：已挂载虚拟屏驱动 -> 自动无感回退独占超级屏 -> RestoreDisplays 自动还原闭环
    let vdd = RecordingVirtualDisplayPort::with_physical_panel();
    let vdd_port: Arc<dyn VirtualDisplayPort> = Arc::clone(&vdd) as _;
    let enumerate: DisplayEnumerator = {
        let vdd = Arc::clone(&vdd);
        Arc::new(move || vdd.enumerate())
    };
    let h_b =
        DesktopLoopbackHarness::start(Some(vdd_port), Some(enumerate), AccessMode::FullControl)
            .await;
    h_b.bridge.set_display_mode(0, 3840, 2160, 0).unwrap();
    let fb_ack = h_b.wait_for_ack(SystemControlKind::DisplayMode).await;
    assert!(fb_ack.accepted, "超级屏回退必须成功：{fb_ack:?}");

    let recorded_specs = vdd.specs.lock().expect("specs lock").clone();
    assert_eq!(recorded_specs.len(), 1);
    let spec = &recorded_specs[0];
    assert_eq!((spec.width, spec.height, spec.refresh_hz), (3840, 2160, 60));
    assert!(spec.make_primary);
    assert_eq!(spec.mode, VirtualDisplayMode::SuperScreenExclusive);
    assert!(
        vdd.enumerate()
            .iter()
            .any(|display| display.is_virtual && display.width == 3840),
        "模拟驱动插屏后系统枚举必须真实可见 3840x2160 超级屏"
    );

    h_b.bridge.restore_physical_displays().unwrap();
    let restore_ack = h_b.wait_for_ack(SystemControlKind::RestoreDisplays).await;
    assert!(restore_ack.accepted);
    assert!(vdd.restores.load(Ordering::SeqCst) >= 1);
    assert!(
        vdd.enumerate().iter().all(|display| !display.is_virtual),
        "还原后模拟虚拟屏必须从系统枚举中消失"
    );
    h_b.teardown().await;
}

/// 驱动已建屏但枚举始终只显示原物理屏时：挂载必须以失败回执有界收尾，
/// 本次未确认屏按句柄定向回收（重试不累积占槽），原会话主流物理屏与订阅不被破坏，不得 panic 拖死测试。
#[tokio::test]
async fn failed_virtual_display_attach_reclaims_only_unconfirmed_screen() {
    let vdd = RecordingVirtualDisplayPort::with_physical_panel();
    let vdd_port: Arc<dyn VirtualDisplayPort> = Arc::clone(&vdd) as _;
    // 枚举源永远只返回物理内屏：模拟驱动已插屏、但系统从未暴露目标设备的持续超时现场。
    let enumerate: DisplayEnumerator = Arc::new(|| vec![physical_panel()]);
    let h = DesktopLoopbackHarness::start(Some(vdd_port), Some(enumerate), AccessMode::FullControl)
        .await;
    let session = h.host_orch.active_sessions();
    let sid = session
        .first()
        .expect("会话握手完成后必须存在活跃会话")
        .session_id;

    // 两次自动选槽重试：若未回收未确认屏，第二次会因槽位被占而顺延，累积多块虚拟屏。
    for attempt in 1..=2 {
        h.bridge
            .attach_virtual_display(AUTO_VIRTUAL_DISPLAY_SLOT, 1920, 1080, 60)
            .unwrap();
        let ack = h.wait_for_ack(SystemControlKind::VirtualDisplay).await;
        assert!(
            !ack.accepted,
            "第 {attempt} 次未确认挂载必须回执失败：{ack:?}"
        );
        assert!(
            ack.detail.unwrap_or_default().contains("sync"),
            "失败原因必须提示尚未完成同步"
        );
        assert!(
            vdd.enumerate().iter().all(|display| !display.is_virtual),
            "第 {attempt} 次失败后不得残留未确认虚拟屏"
        );
        assert_eq!(
            h.host_orch.active_display_id(sid),
            Some(0),
            "回收后主流必须回到原物理屏"
        );
    }
    assert_eq!(
        vdd.specs.lock().expect("specs lock").len(),
        2,
        "两次重试确实都新建了设备"
    );
    assert!(
        vdd.restores.load(Ordering::SeqCst) >= 2,
        "每次失败都必须向驱动发起定向卸载"
    );
    assert!(vdd.enumerate().iter().all(|display| !display.is_virtual));

    // 原物理主屏仍可正常调节分辨率，证明失败回收没有拖垮会话主流与订阅。
    h.bridge.set_display_mode(0, 2240, 1400, 60).unwrap();
    let accepted = h.wait_for_ack(SystemControlKind::DisplayMode).await;
    assert!(
        accepted.accepted,
        "失败回收后原物理屏必须仍可用：{accepted:?}"
    );
    h.teardown().await;
}
