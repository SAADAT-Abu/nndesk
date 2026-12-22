//! IddCx 多驱动握手（MttVDD 独显 LUID 绑定 / Parsec 100ms 心跳 / Amyuni IOCTL）、3+5 多槽位配额、
//! 物理屏不匹配拒绝“假成功”与按分辨率持久化最适 DPI 记忆外置集成测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    DriverHealthProbeInputs, DriverSetupAction, HOST_SETUP_STEAM_AUDIO_ARG, HOST_SETUP_VDD_ARG,
    HardwareEncodeGpuBinding, IddDriverController, IddDriverProtocol, IddDriverTransport,
    InfraError, MTT_VDD_OFFICIAL_URL, MttVddCountOutcome, MttVddOpError, OnlineIddInterfaces,
    PairedVirtualMicRoute, PluggedIddSlot, ResolutionDpiMemory, SUDO_VDA_INTERFACE_GUID_U128,
    SystemVirtualDisplayPort, VB_CABLE_OFFICIAL_URL, VirtualAudioDriverHealth, VirtualAudioFamily,
    VirtualDisplayDiagKind, VirtualDisplayDiagnostic, VirtualDisplayDriverBackend,
    VirtualDisplayDriverHealth, VirtualDisplayMountMode, encode_amyuni_plug_packet,
    encode_parsec_remove_buffer, find_bundled_vdd_dir_near, find_oem_inf_in_pnputil_enum,
    find_steam_audio_driver_infs_in, find_steam_audio_driver_infs_in_roots, is_valid_inf_filename,
    is_valid_oem_inf_name, parse_inf_catalog_filename, parse_inf_root_hardware_id,
    parse_published_oem_inf, pick_plugged_virtual_adapter,
    rank_usable_virtual_adapters_with_preference, recommended_dpi_for_resolution,
    render_mtt_vdd_settings_xml, requires_virtual_display_fallback, resolve_host_exe_path_from,
    select_closest_physical_mode, select_preferred_encode_gpu,
    should_try_preattached_preferred_first, summarize_driver_health, virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 额外的同驱动设备会阻止归零，重新核对后即使旧屏路径也已分离，显式恢复仍可完成。
#[test]
fn cold_mtt_cleanup_preserves_unlisted_device_until_recheck() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    let records = [PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY8".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    }];
    let mut live = DisplayTopologySnapshot {
        entries: [8, 9]
            .map(|number| DisplayTopologyEntry {
                device_name: format!(r"\\.\DISPLAY{number}"),
                detected_virtual_driver: Some(
                    nndesk_infrastructure::VirtualDisplayDriverKind::IddSampleOrMttVdd,
                ),
                active: true,
                width: 1920,
                height: 1080,
                ..Default::default()
            })
            .into(),
    };
    ctrl.observe_idd_slots(&records, &live)?;
    assert!(ctrl.unplug_persisted_slots(&records).is_err());
    assert!(transport.events().is_empty());
    live.entries.clear();
    assert!(ctrl.observe_idd_slots(&records, &live)?);
    ctrl.unplug_persisted_slots(&records)?;
    assert_eq!(transport.events(), ["mtt:count=0:gpu=none"]);
    Ok(())
}

/// 旧屏不归新控制器所有。首次申请未绑定就回滚，第二次完成绑定再卸载，只有显式全量清理能归零。
#[test]
fn cold_mtt_survives_rollback_and_normal_detach() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    let persisted = [PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY8".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    }];
    let live = DisplayTopologySnapshot {
        entries: vec![DisplayTopologyEntry {
            device_name: r"\\.\display8".to_owned(),
            detected_virtual_driver: Some(
                nndesk_infrastructure::VirtualDisplayDriverKind::IddSampleOrMttVdd,
            ),
            active: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        }],
    };
    ctrl.observe_idd_slots(&persisted, &DisplayTopologySnapshot::default())?;
    assert!(
        ctrl.plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
            .is_err()
    );
    assert!(transport.events().is_empty());
    let mut ambiguous = live.clone();
    ambiguous.entries.push(live.entries[0].clone());
    ctrl.observe_idd_slots(&persisted, &ambiguous)?;
    assert!(
        ctrl.plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
            .is_err()
    );
    assert!(transport.events().is_empty());
    ctrl.observe_idd_slots(&persisted, &live)?;
    ctrl.observe_idd_slots(&persisted, &live)?;
    assert!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    for bound in [false, true] {
        let mode = VirtualDisplayMountMode::Extended;
        let (protocol, index) = ctrl
            .plug_in_slot(1, 1920, 1080, 60, mode)
            .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
        if bound {
            ctrl.finish_plug(1, protocol, index, mode, Ok(r"\\.\DISPLAY9".to_owned()))?;
            let mut stale = persisted.clone();
            stale[0].slot = 1;
            let before = ctrl.active_slots_and_heartbeat().expect("active slots");
            assert!(ctrl.observe_idd_slots(&stale, &live).is_err());
            assert_eq!(
                ctrl.active_slots_and_heartbeat().expect("active slots"),
                before
            );
            ctrl.unplug_slot(1)?;
        } else {
            let timeout = InfraError::VirtualDisplay {
                reason: "到达超时".to_owned(),
            };
            let error = ctrl
                .finish_plug(1, protocol, index, mode, Err(timeout))
                .unwrap_err();
            assert!(error.to_string().contains("到达超时"));
        }
        assert!(
            ctrl.active_slots_and_heartbeat()
                .expect("active slots")
                .0
                .is_empty()
        );
    }
    ctrl.unplug_untracked_protocol(IddDriverProtocol::MttVdd, 0)?;
    ctrl.unplug_persisted_slots(&persisted)?;
    assert_eq!(
        transport.events(),
        [2, 1, 2, 1, 0].map(|count| format!("mtt:count={count}:gpu=none"))
    );
    Ok(())
}

/// 无法确认冷启动屏数量时仍可使用逐槽协议，禁止向 MttVDD 发送任何试探性全局更新。
#[test]
fn uncertain_mtt_allows_amyuni_without_global_writes() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    let unknown = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: String::new(),
        mode: VirtualDisplayMountMode::Extended,
    };
    ctrl.observe_idd_slots(&[unknown], &DisplayTopologySnapshot::default())?;
    let (protocol, _) = ctrl
        .plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert_eq!(protocol, IddDriverProtocol::AmyuniUsbmmiddV2);
    ctrl.unplug_slot(1)?;
    assert_eq!(
        transport.events(),
        ["amyuni:slot=1:plug=true", "amyuni:slot=1:plug=false"]
    );
    Ok(())
}

/// 保护集合必须跟随权威恢复记录重建：记录移除后离线旧屏不再占位，仍在线则按未知设备拒绝。
#[test]
fn idd_protection_follows_authoritative_records() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    let record = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY8".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    let online = DisplayTopologySnapshot {
        entries: vec![DisplayTopologyEntry {
            device_name: r"\\.\DISPLAY8".to_owned(),
            detected_virtual_driver: Some(
                nndesk_infrastructure::VirtualDisplayDriverKind::IddSampleOrMttVdd,
            ),
            active: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        }],
    };
    assert!(ctrl.observe_idd_slots(std::slice::from_ref(&record), &online)?);
    assert!(
        !ctrl.observe_idd_slots(&[], &online)?,
        "记录已被移除但屏幕仍在线时必须按未知设备拒绝，不能沿用旧保护"
    );
    assert!(ctrl.observe_idd_slots(&[], &DisplayTopologySnapshot::default())?);
    let mode = VirtualDisplayMountMode::Extended;
    let (protocol, index) = ctrl
        .plug_in_slot(1, 1920, 1080, 60, mode)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert_eq!(protocol, IddDriverProtocol::MttVdd);
    ctrl.finish_plug(1, protocol, index, mode, Ok(r"\\.\DISPLAY9".to_owned()))?;
    assert_eq!(transport.events(), ["mtt:count=1:gpu=none"]);
    Ok(())
}

/// 模拟支持 MttVDD / Parsec VDD / Amyuni 三套协议切换与心跳计数的零副作用传输桩。
#[derive(Default)]
struct MockIddTransport {
    gpu: Option<HardwareEncodeGpuBinding>,
    probe_pause: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    mtt_mode: Mutex<MockDriverBehavior>,
    parsec_mode: Mutex<MockDriverBehavior>,
    amyuni_mode: Mutex<MockDriverBehavior>,
    parsec_keepalive_ticks: AtomicUsize,
    events: Mutex<Vec<String>>,
}

#[derive(Clone, Copy, Default)]
enum MockDriverBehavior {
    #[default]
    Unavailable,
    ElevationDenied,
    Available,
}

impl MockIddTransport {
    fn push_event(&self, ev: impl Into<String>) {
        if let Ok(mut g) = self.events.lock() {
            g.push(ev.into());
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// 统一模拟 MttVDD 池事务的可用性/提权错误与事件记法，供 attach/release 共用。
    fn record_mtt_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
    ) -> Result<(), MttVddOpError> {
        match *self.mtt_mode.lock().unwrap() {
            MockDriverBehavior::Unavailable => {
                Err(MttVddOpError::PipeUnavailable("no mtt pipe".to_owned()))
            }
            MockDriverBehavior::ElevationDenied => {
                Err(MttVddOpError::ElevationRequired("access denied".to_owned()))
            }
            MockDriverBehavior::Available => {
                let gpu_tag = gpu.map(|g| g.friendly_name.as_str()).unwrap_or("none");
                self.push_event(format!("mtt:count={count}:gpu={gpu_tag}"));
                Ok(())
            }
        }
    }
}

impl IddDriverTransport for MockIddTransport {
    /// 仅暂停第一次探测，让并发挂载在确定的时点完成，避免通过延时猜测线程顺序。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        let pause = self.probe_pause.lock().unwrap().take();
        if let Some((entered, resume)) = pause {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.gpu.clone()
    }

    fn mtt_attach_display(
        &self,
        _slot: u8,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        _requested_mode: Option<(u32, u32, u16)>,
        _mode: VirtualDisplayMountMode,
        _tracked_outputs: &[String],
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        self.record_mtt_count(count, gpu)?;
        Ok(MttVddCountOutcome {
            applied_count: count,
            activated_device: None,
            reused: false,
            rebound: Vec::new(),
            outputs: Vec::new(),
        })
    }

    fn mtt_release_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        _tracked_outputs: &[String],
        _target_device: Option<&str>,
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        self.record_mtt_count(remaining_count, gpu)?;
        Ok(MttVddCountOutcome {
            applied_count: remaining_count,
            activated_device: None,
            reused: false,
            rebound: Vec::new(),
            outputs: Vec::new(),
        })
    }

    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        let mode = *self.parsec_mode.lock().unwrap();
        match mode {
            MockDriverBehavior::Unavailable => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "no parsec".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::ElevationDenied => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: "parsec denied".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::Available => {
                self.push_event("parsec:add->2");
                Ok(2)
            }
        }
    }

    /// 拔屏时独立模拟权限变化，验证失败不会提前停止仍在使用的心跳。
    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic> {
        if matches!(
            *self.parsec_mode.lock().unwrap(),
            MockDriverBehavior::ElevationDenied
        ) {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: "parsec remove denied".to_owned(),
                user_action_hint: String::new(),
            });
        }
        self.push_event(format!("parsec:remove:{driver_index}"));
        Ok(())
    }

    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        self.parsec_keepalive_ticks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic> {
        let mode = *self.amyuni_mode.lock().unwrap();
        match mode {
            MockDriverBehavior::Available => {
                self.push_event(format!("amyuni:slot={slot}:plug={plug_in}"));
                Ok(())
            }
            MockDriverBehavior::ElevationDenied => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: "amyuni denied".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::Unavailable => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "no amyuni".to_owned(),
                user_action_hint: String::new(),
            }),
        }
    }
}

/// 验证双显卡主机自动锁定独立显卡 LUID 并生成带高刷与 XML 转义的 `vdd_settings.xml`。
#[test]
fn select_encode_gpu_prefers_discrete_luid_and_renders_valid_mtt_xml() {
    let candidates = vec![
        HardwareEncodeGpuBinding {
            friendly_name: "AMD Radeon(TM) Graphics".to_owned(),
            luid_high: 0,
            luid_low: 0x1041,
            dedicated_vram_bytes: 512 * 1024 * 1024 - 1,
        },
        HardwareEncodeGpuBinding {
            friendly_name: "GameViewer Virtual Display Adapter".to_owned(),
            luid_high: 0,
            luid_low: 0x9999,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
        },
        HardwareEncodeGpuBinding {
            friendly_name: "NVIDIA GeForce RTX 5080 & Studio".to_owned(),
            luid_high: 0,
            luid_low: 0x89d7,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
        },
    ];
    let chosen = select_preferred_encode_gpu(&candidates).expect("应选中 RTX 5080 独显");
    assert_eq!(chosen.luid_low, 0x89d7);

    let xml = render_mtt_vdd_settings_xml(2, Some(&chosen), Some((3440, 1440, 144)));
    assert!(xml.contains("<count>2</count>"));
    assert!(xml.contains("NVIDIA GeForce RTX 5080 &amp; Studio"));
    assert!(xml.contains("<luid>00000000:000089d7</luid>"));
    assert!(xml.contains("<width>3440</width>"));
    assert!(xml.contains("<refresh_rate>144</refresh_rate>"));
    // 请求分辨率必须置顶到 `<resolutions>` 首项（位于默认 1920x1080 之前），并紧随提供同分辨率 60Hz 兜底
    let pos_req = xml.find("<width>3440</width>").expect("3440 entry");
    let pos_1080 = xml.find("<width>1920</width>").expect("1920 entry");
    assert!(
        pos_req < pos_1080,
        "requested_mode 应置顶到 MttVDD <resolutions> 首项以便热重载默认命中"
    );
    assert!(
        xml.contains(
            "<width>3440</width>\n      <height>1440</height>\n      <refresh_rate>60</refresh_rate>"
        ),
        "非 60Hz 请求应附带同分辨率 60Hz 兜底条目"
    );
    // 已在预设表中的分辨率置顶时不产生重复条目
    let xml_preset = render_mtt_vdd_settings_xml(1, None, Some((2560, 1440, 120)));
    assert_eq!(
        xml_preset
            .matches("<width>2560</width>\n      <height>1440</height>\n      <refresh_rate>120</refresh_rate>")
            .count(),
        1
    );
    assert!(
        xml_preset.find("<width>2560</width>").expect("2560")
            < xml_preset.find("<width>1920</width>").expect("1920")
    );

    // 验证 Amyuni 与 Parsec 二进制报文编码精度
    assert_eq!(encode_amyuni_plug_packet(2, true), [0x12]);
    assert_eq!(encode_amyuni_plug_packet(2, false), [0x02]);
    let parsec_rm = encode_parsec_remove_buffer(0x0102);
    assert_eq!(&parsec_rm[..2], &[0x01, 0x02]);
}

/// 验证 IddCx 控制器按 `MttVDD -> Parsec VDD（启动 100ms 心跳并在拔屏后停止） -> Amyuni` 回退，以及非提权诊断。
#[test]
fn idd_controller_handles_mtt_parsec_100ms_heartbeat_amyuni_and_elevation_diag() -> TestResult {
    // 1. Parsec VDD 路径：验证 100ms 保活心跳自动启动，拔除最后一个槽位后自动停止。
    let transport = Arc::new(MockIddTransport::default());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());

    let (proto, idx) = ctrl
        .plug_in_slot(0, 2560, 1440, 144, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto, IddDriverProtocol::ParsecVdd);
    assert_eq!(idx, 2);
    assert!(ctrl.active_slots_and_heartbeat().expect("active slots").1);

    let hb_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while transport.parsec_keepalive_ticks.load(Ordering::SeqCst) < 2
        && std::time::Instant::now() < hb_deadline
    {
        thread::yield_now();
    }
    let ticks_while_alive = transport.parsec_keepalive_ticks.load(Ordering::SeqCst);
    assert!(
        ticks_while_alive >= 2,
        "100ms 心跳应在超时窗口内至少触发 2 次，实际 {ticks_while_alive}"
    );

    ctrl.unplug_slot(0)?;
    assert!(!ctrl.active_slots_and_heartbeat().expect("active slots").1);
    let ticks_after_stop = transport.parsec_keepalive_ticks.load(Ordering::SeqCst);
    assert_eq!(
        transport.parsec_keepalive_ticks.load(Ordering::SeqCst),
        ticks_after_stop,
        "拔除最后一个 Parsec 槽位后保活线程已同步 join 停止"
    );

    // 2. Amyuni 回退与拔屏
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Unavailable;
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::Available;
    let (proto_a, _) = ctrl
        .plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto_a, IddDriverProtocol::AmyuniUsbmmiddV2);
    ctrl.unplug_slot(1)?;
    assert!(
        transport
            .events()
            .contains(&"amyuni:slot=1:plug=true".to_owned())
    );
    assert!(
        transport
            .events()
            .contains(&"amyuni:slot=1:plug=false".to_owned())
    );

    // 3. 非提权进程遇 ERROR_ACCESS_DENIED 时必须返回 ElevationRequired -> PermissionDenied
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    let diag = ctrl
        .plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .expect_err("拒绝访问必须返回诊断错误");
    assert_eq!(diag.kind, VirtualDisplayDiagKind::ElevationRequired);
    assert!(matches!(
        AppError::from(diag.into_infra_error()),
        AppError::PermissionDenied(_)
    ));
    Ok(())
}

/// 模拟支持可配置物理屏数量与槽位创建的后端，用于验证 3 扩展屏/5 总屏上限、无头自动主屏与冷启动自愈。
#[derive(Default)]
struct QuotaMockBackend {
    controller: Option<Arc<IddDriverController>>,
    extra_mtt: AtomicUsize,
    old_offline: AtomicBool,
    old_physical: AtomicBool,
    old_physical_after: AtomicUsize,
    old_parsec: AtomicBool,
    extra0_parsec: AtomicBool,
    extra0_offline: AtomicBool,
    binding_physical: AtomicBool,
    binding_inactive: AtomicBool,
    hide_bindings: AtomicBool,
    captures: AtomicUsize,
    capture_fail_at: AtomicUsize,
    blanked_with: Mutex<Vec<Vec<String>>>,
    detach_calls: AtomicUsize,
    relit_with: Mutex<Vec<Vec<String>>>,
    physical_count: usize,
    detach_failure: Mutex<Option<(u8, &'static str)>>,
    unplugged_persisted: Mutex<Vec<u8>>,
}

impl VirtualDisplayDriverBackend for QuotaMockBackend {
    /// 记录防窥切换时额外保留的设备，主虚拟屏已独立传递，不应再占用一条保留路径。
    fn blank_physical_displays_for_privacy(
        &self,
        primary: &str,
        _width: u32,
        preserved: &[String],
    ) -> Result<(), InfraError> {
        assert!(
            !preserved
                .iter()
                .any(|name| name.eq_ignore_ascii_case(primary))
        );
        self.blanked_with.lock().unwrap().push(preserved.to_vec());
        Ok(())
    }

    /// 记录点亮物理屏时需要保持在线的虚拟路径，区分安全恢复和直接退出。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd: Option<&nndesk_infrastructure::CcdActiveTopologySnapshot>,
        preserved: &[String],
    ) -> Result<(), InfraError> {
        if snapshot.active_physical_count() > 0 {
            self.relit_with.lock().unwrap().push(preserved.to_vec());
        }
        Ok(())
    }

    /// 挂载和清理均透传生产控制器的安全判定，拓扑和真实驱动调用由内存替身隔离。
    fn observe_idd_slots(
        &self,
        records: &[PluggedIddSlot],
        live: &DisplayTopologySnapshot,
    ) -> Result<bool, InfraError> {
        if let Some(controller) = &self.controller {
            return nndesk_infrastructure::platform::virtual_display::WindowsDisplayBackend::with_idd_controller(controller.clone())
                .observe_idd_slots(records, live);
        }
        Ok(true)
    }

    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    /// 独立控制旧屏离线、进程内绑定和后来到达的外部屏，避免把控制器账本当作完整实时拓扑。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let capture = self.captures.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_at = self.capture_fail_at.load(Ordering::SeqCst);
        if fail_at != 0 && capture == fail_at {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟实时拓扑捕获失败".to_owned(),
            });
        }
        let old_physical = self.old_physical.load(Ordering::SeqCst)
            || (self.old_physical_after.load(Ordering::SeqCst) != 0
                && capture > self.old_physical_after.load(Ordering::SeqCst));
        let mut entries = Vec::new();
        for i in 0..self.physical_count {
            entries.push(DisplayTopologyEntry {
                device_name: format!("\\\\.\\DISPLAY{}", i + 1),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: "PCI\\VEN_10DE".to_owned(),
                active: true,
                primary: i == 0,
                position_x: (i as i32) * 1920,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            });
        }
        let mut devices = Vec::<(String, bool, bool)>::new();
        if let Some(controller) = &self.controller {
            if !self.old_offline.load(Ordering::SeqCst) {
                devices.push((r"\\.\DISPLAY10".to_owned(), !old_physical, true));
            }
            if !self.hide_bindings.load(Ordering::SeqCst) {
                let binding_active = !self.binding_inactive.load(Ordering::SeqCst);
                let binding_virtual = !self.binding_physical.load(Ordering::SeqCst);
                for binding in controller
                    .active_slots_and_heartbeat()
                    .expect("active slots")
                    .0
                {
                    devices.push((binding.device_name, binding_virtual, binding_active));
                }
            }
        }
        for offset in 0..self.extra_mtt.load(Ordering::SeqCst) {
            // 借用首屏可单独下线，模拟撤销后退出防窥的重试。
            if offset == 0 && self.extra0_offline.load(Ordering::SeqCst) {
                continue;
            }
            devices.push((format!(r"\\.\DISPLAY{}", 11 + offset), true, true));
        }
        devices.sort();
        devices.dedup();
        for (device_name, virtual_display, active) in devices {
            entries.push(DisplayTopologyEntry {
                device_name,
                device_string: if virtual_display {
                    "SudoMaker Virtual Display Driver".to_owned()
                } else {
                    "NVIDIA GeForce RTX 5080".to_owned()
                },
                device_id: if virtual_display {
                    "ROOT\\MTTVDD\\0000".to_owned()
                } else {
                    "PCI\\VEN_10DE".to_owned()
                },
                detected_virtual_driver: virtual_display
                    .then_some(nndesk_infrastructure::VirtualDisplayDriverKind::IddSampleOrMttVdd),
                active,
                width: 1920,
                height: 1080,
                ..Default::default()
            });
        }
        // 旧屏可模拟为非 Mtt 协议，验证保留名单物理复用时不把其误判成未知 Mtt 屏。
        if self.old_parsec.load(Ordering::SeqCst)
            && let Some(entry) = entries
                .iter_mut()
                .find(|entry| entry.device_name.eq_ignore_ascii_case(r"\\.\DISPLAY10"))
            && entry.detected_virtual_driver.is_some()
        {
            entry.device_string = "Parsec Virtual Display Adapter".to_owned();
            entry.device_id = "ROOT\\PARSEC\\0000".to_owned();
            entry.detected_virtual_driver =
                Some(nndesk_infrastructure::VirtualDisplayDriverKind::ParsecVdd);
        }
        // 借用首屏可模拟为 Parsec，验证同槽同名记录的驱动索引刷新而非沿用旧索引。
        if self.extra0_parsec.load(Ordering::SeqCst)
            && let Some(entry) = entries
                .iter_mut()
                .find(|entry| entry.device_name.eq_ignore_ascii_case(r"\\.\DISPLAY11"))
            && entry.detected_virtual_driver.is_some()
        {
            entry.device_string = "Parsec Virtual Display Adapter".to_owned();
            entry.device_id = "ROOT\\PARSEC\\0000".to_owned();
            entry.detected_virtual_driver =
                Some(nndesk_infrastructure::VirtualDisplayDriverKind::ParsecVdd);
        }
        Ok(DisplayTopologySnapshot { entries })
    }

    /// 模拟后端与真实 Windows 后端一致：虚拟屏可被实时拓扑确认，防窥核验必须严格要求目标在线。
    fn topology_reports_virtual_displays(&self) -> bool {
        true
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        Ok(VirtualDisplayHandle::with_slot_mode(
            u16::from(spec.slot) + 10,
            spec.slot,
            spec.mode,
            format!("slot={};device=\\\\.\\DISPLAY{}", spec.slot, spec.slot + 10),
        ))
    }

    /// 有控制器时只模拟即插即用到达，所有屏数写入仍由真实计数逻辑决定。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        _claimed: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = self.create_virtual_display(spec)?;
        if let Some(controller) = &self.controller {
            let (protocol, index) = controller
                .plug_in_slot(slot, spec.width, spec.height, spec.refresh_hz, mode)
                .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
            let device = handle.device_name().unwrap().to_owned();
            let plugged = controller.finish_plug(slot, protocol, index, mode, Ok(device))?;
            return Ok((handle, Some(plugged)));
        }
        let plugged = PluggedIddSlot {
            slot,
            protocol: IddDriverProtocol::MttVdd,
            driver_index: u16::from(slot),
            device_name: format!("\\\\.\\DISPLAY{}", slot + 10),
            mode,
        };
        Ok((handle, Some(plugged)))
    }

    /// 用实际卸载次数区分拓扑变更前的拒绝和批量写入前才发现的故障。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        self.detach_calls.fetch_add(1, Ordering::SeqCst);
        // 真实 Windows 会拒绝按物理屏名称分离；替身也必须拒绝，避免错误路径被“模拟一定成功”掩盖。
        if let Some(device) = handle.device_name() {
            let old_physical = self.old_physical.load(Ordering::SeqCst)
                || (self.old_physical_after.load(Ordering::SeqCst) != 0
                    && self.captures.load(Ordering::SeqCst)
                        > self.old_physical_after.load(Ordering::SeqCst));
            let controller_binding = self.controller.as_ref().is_some_and(|controller| {
                controller
                    .active_slots_and_heartbeat()
                    .expect("active slots")
                    .0
                    .iter()
                    .any(|binding| binding.device_name.eq_ignore_ascii_case(device))
            });
            if (device.eq_ignore_ascii_case(r"\\.\DISPLAY10") && old_physical)
                || (controller_binding && self.binding_physical.load(Ordering::SeqCst))
            {
                return Err(InfraError::VirtualDisplay {
                    reason: format!("Refused to detach physical display {device}"),
                });
            }
        }
        if let Some(controller) = &self.controller {
            return nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy(
                handle, None, controller, |_| Ok(()),
            );
        }
        if let Some((slot, reason)) = *self.detach_failure.lock().unwrap()
            && handle.slot == slot
        {
            return Err(InfraError::VirtualDisplay {
                reason: reason.to_owned(),
            });
        }
        Ok(())
    }

    /// 持久化旧屏只允许在显式批量恢复阶段归零。
    fn unplug_persisted_idd_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if let Some(controller) = &self.controller {
            return controller.unplug_persisted_slots(slots);
        }
        if let Ok(mut g) = self.unplugged_persisted.lock() {
            g.extend(slots.iter().map(|s| s.slot));
        }
        Ok(())
    }

    /// 恢复屏逐个关闭时透传生产控制器的屏数释放，避免替身绕过真实计数逻辑。
    fn release_protected_idd_slot(&self, record: &PluggedIddSlot) -> Result<(), InfraError> {
        if let Some(controller) = &self.controller {
            return controller.release_protected_mtt(record);
        }
        Ok(())
    }
}

/// 冷启动端口、控制用模拟后端与模拟传输的组合，避免在长返回类型里重复展开三段结构。
type ColdMttPort = (
    SystemVirtualDisplayPort,
    Arc<QuotaMockBackend>,
    Arc<MockIddTransport>,
);

/// 共享无句柄的旧屏记录和模拟传输，避免不同清理入口使用不一致的初始拓扑。
fn cold_mtt_port(path: &std::path::Path) -> Result<ColdMttPort, Box<dyn Error>> {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let controller = Arc::new(IddDriverController::with_transport(transport.clone()));
    let backend = Arc::new(QuotaMockBackend {
        controller: Some(controller),
        physical_count: 1,
        ..Default::default()
    });
    let old = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY10".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    std::fs::write(
        path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "active_idd_slots": [old]
        }))?,
    )?;
    let port =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.to_owned());
    Ok((port, backend, transport))
}

/// 防窥中发现名单外的同驱动屏时只点亮物理屏，退出防窥也须复核冲突，不能绕过全量恢复的保护。
#[test]
fn blocked_mtt_cleanup_relights_without_detaching_or_granting_privacy() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(private.slot, 2);
    let before = std::fs::read(&path)?;
    backend.extra_mtt.store(2, Ordering::SeqCst);
    assert!(matches!(port.restore_all(), Err(AppError::Conflict(_))));
    let restores = backend.relit_with.lock().unwrap().clone();
    assert_eq!(restores.len(), 1);
    let mut kept = restores[0].clone();
    kept.sort();
    assert_eq!(kept, [r"\\.\DISPLAY10", r"\\.\DISPLAY11", r"\\.\DISPLAY12"]);
    assert_eq!(port.active_handles()?, [private]);
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(transport.events(), ["mtt:count=2:gpu=none"]);
    assert_eq!(std::fs::read(&path)?, before);
    assert!(port.acquire_privacy_takeover(1920, 1080, 60).is_err());
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert!(port.release_privacy_takeover().is_err());
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    backend.extra_mtt.store(0, Ordering::SeqCst);
    port.release_privacy_takeover()?;
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.relit_with.lock().unwrap().last().unwrap(),
        &[r"\\.\DISPLAY10"]
    );
    assert!(path.exists());
    port.acquire_privacy_takeover(1920, 1080, 60)?;
    port.restore_all()?;
    assert!(!path.exists());
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert_eq!(
        transport.events(),
        [2, 1, 2, 1, 0].map(|count| format!("mtt:count={count}:gpu=none"))
    );
    Ok(())
}

/// 同一份旧屏记录在专属接管和满槽借用时均应保留，借用屏退出后仍属于原用户。
#[test]
fn privacy_keeps_live_idd_only_devices() -> TestResult {
    for borrowed in [false, true] {
        let dir = tempfile::tempdir()?;
        let (port, backend, _) = cold_mtt_port(&virtual_display_state_path(dir.path()))?;
        if borrowed {
            port.create_or_activate(VirtualDisplaySpec::default())?;
            port.create_or_activate(VirtualDisplaySpec::default())?;
        }
        let original = port.active_handles()?;
        let primary = port.acquire_privacy_takeover(1920, 1080, 60)?;
        assert_eq!(primary.slot, if borrowed { 1 } else { 2 });
        let mut kept = backend.blanked_with.lock().unwrap()[0].clone();
        kept.sort();
        let mut expected = vec![r"\\.\DISPLAY10"];
        if borrowed {
            expected.push(r"\\.\DISPLAY12");
        }
        assert_eq!(kept, expected);
        port.release_privacy_takeover()?;
        assert_eq!(port.active_handles()?, original);
        let mut restored = backend.relit_with.lock().unwrap()[0].clone();
        restored.sort();
        if borrowed {
            expected.insert(1, r"\\.\DISPLAY11");
        }
        assert_eq!(restored, expected);
    }
    Ok(())
}

/// 旧屏持续离线时，全量还原必须释放新绑定；外部屏尚在时则连第一步分离也不能执行。
#[test]
fn missing_old_mtt_can_drain_owned_screen_after_external_leaves() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let current = port.create_or_activate(VirtualDisplaySpec::default())?;
    let before = std::fs::read(&path)?;
    backend.old_offline.store(true, Ordering::SeqCst);
    backend.extra_mtt.store(2, Ordering::SeqCst);
    assert!(matches!(port.restore_all(), Err(AppError::Conflict(_))));
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(port.active_handles()?, [current]);
    backend.extra_mtt.store(0, Ordering::SeqCst);
    port.restore_all()?;
    port.restore_all()?;
    assert!(port.active_handles()?.is_empty());
    assert!(
        backend
            .controller
            .as_ref()
            .unwrap()
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    assert!(!path.exists());
    assert_eq!(
        transport.events(),
        ["mtt:count=2:gpu=none", "mtt:count=0:gpu=none"]
    );
    Ok(())
}

/// 从恢复文件进入挂载与清理流程，新增外部屏时必须在单屏分离前停止，重试应重新核对实时设备。
#[test]
fn cold_mtt_count_reaches_controller_through_port() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let controller = backend.controller.as_ref().unwrap();
    let new = port.create_or_activate(VirtualDisplaySpec::default())?;
    assert_eq!(new.slot, 1);
    assert_eq!(
        controller
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .len(),
        1
    );
    let original = std::fs::read(&path)?;
    backend.extra_mtt.store(2, Ordering::SeqCst);
    assert!(matches!(
        port.restore_physical_topology(&new),
        Err(AppError::Conflict(_))
    ));
    assert!(backend.relit_with.lock().unwrap().is_empty());
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(transport.events(), ["mtt:count=2:gpu=none"]);
    assert_eq!(port.active_handles()?, std::slice::from_ref(&new));
    assert_eq!(std::fs::read(&path)?, original);
    backend.extra_mtt.store(0, Ordering::SeqCst);
    port.restore_physical_topology(&new)?;
    assert!(
        controller
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    assert!(path.exists());
    let before = std::fs::read(&path)?;
    backend.extra_mtt.store(1, Ordering::SeqCst);
    assert!(port.restore_all().is_err());
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&path)?, before);
    backend.extra_mtt.store(0, Ordering::SeqCst);
    port.restore_all()?;
    assert!(!path.exists());
    assert_eq!(
        transport.events(),
        [2, 1, 0].map(|count| format!("mtt:count={count}:gpu=none"))
    );
    Ok(())
}

/// 崩溃恢复的受保护屏被单独关闭时必须同步扣减驱动屏数，否则记录已删而驱动仍占槽位。
#[test]
fn recovered_idd_handle_detach_lowers_mtt_count() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let record = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY10".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    let handle = VirtualDisplayHandle::new(11, r"slot=0;device=\\.\DISPLAY10");
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "active_handles": [handle],
            "active_idd_slots": [record],
        }))?,
    )?;
    port.detach_slot(0)?;
    assert!(port.active_handles()?.is_empty());
    assert_eq!(transport.events(), ["mtt:count=0:gpu=none"]);
    backend.old_offline.store(true, Ordering::SeqCst);
    let next = port.create_or_activate(VirtualDisplaySpec::default())?;
    assert_eq!(next.slot, 0);
    assert_eq!(
        transport.events(),
        ["mtt:count=0:gpu=none", "mtt:count=1:gpu=none"]
    );
    Ok(())
}

/// 崩溃恢复的防窥专用屏退出防窥时同样要扣减驱动屏数，不能被 destroy 的绑定检查绕过。
#[test]
fn recovered_privacy_handle_release_lowers_mtt_count() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, _, transport) = cold_mtt_port(&path)?;
    let old = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY10".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    let private = PluggedIddSlot {
        slot: 2,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 2,
        device_name: r"\\.\DISPLAY12".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    let mut handle = VirtualDisplayHandle::new(12, r"slot=2;device=\\.\DISPLAY12");
    handle.slot = 2;
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "active_handles": [handle],
            "active_idd_slots": [old, private],
            "slot_owners": { "2": "PrivacyTakeover" },
        }))?,
    )?;
    port.release_privacy_takeover()?;
    assert!(port.active_handles()?.is_empty());
    assert_eq!(transport.events(), ["mtt:count=1:gpu=none"]);
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(disk["active_idd_slots"].as_array().unwrap().len(), 1);
    Ok(())
}

/// 另一实例用同一槽位/设备重建但更换驱动索引时，内存缓存不得沿用旧索引；全量恢复应按磁盘新索引拔除。
#[test]
fn restore_all_adopts_disk_record_index_over_stale_cache() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, _, transport) = cold_mtt_port(&path)?;
    let handle = VirtualDisplayHandle::new(13, r"slot=0;device=\\.\DISPLAY9");
    let stale = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::ParsecVdd,
        driver_index: 7,
        device_name: r"\\.\DISPLAY9".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    let seeded = serde_json::json!({
        "schema_version": 1,
        "active_handles": [handle.clone()],
        "active_idd_slots": [stale],
    });
    std::fs::write(&path, serde_json::to_vec(&seeded)?)?;
    // 先经端口合并一次；单屏卸载因恢复的 Parsec 索引不可确认而被拒绝，但旧记录已进入内存缓存。
    assert!(port.restore_physical_topology(&handle).is_err());
    let mut rebuilt = seeded;
    rebuilt["active_idd_slots"][0]["driver_index"] = serde_json::json!(9);
    std::fs::write(&path, serde_json::to_vec(&rebuilt)?)?;
    port.restore_all()?;
    assert_eq!(transport.events(), ["parsec:remove:9"]);
    assert!(!path.exists());
    Ok(())
}

/// 接管前发现历史 IDD 名称已被物理屏复用时，满槽借用与有空槽两条路径都必须零挂载拒绝；
/// 冲突解除后可重试成功，且不把物理屏写进保留名单。
#[test]
fn privacy_rejects_physical_reuse_before_mount() -> TestResult {
    for borrowed in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = virtual_display_state_path(dir.path());
        let (port, backend, transport) = cold_mtt_port(&path)?;
        if borrowed {
            port.create_or_activate(VirtualDisplaySpec::default())?;
            port.create_or_activate(VirtualDisplaySpec::default())?;
        }
        let handles = port.active_handles()?;
        let events = transport.events();
        let before = std::fs::read(&path)?;
        backend.old_physical.store(true, Ordering::SeqCst);
        let error = port.acquire_privacy_takeover(1920, 1080, 60).unwrap_err();
        assert!(
            matches!(&error, AppError::Conflict(reason) if reason.contains("physical display")),
            "{error:?}"
        );
        assert_eq!(port.privacy_takeover_ref_count()?, 0);
        assert_eq!(port.active_handles()?, handles);
        assert!(backend.blanked_with.lock().unwrap().is_empty());
        assert_eq!(transport.events(), events);
        assert_eq!(std::fs::read(&path)?, before);

        backend.old_physical.store(false, Ordering::SeqCst);
        let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
        assert_eq!(private.slot, if borrowed { 1 } else { 2 });
        assert_eq!(port.privacy_takeover_ref_count()?, 1);
        let kept = backend.blanked_with.lock().unwrap();
        assert_eq!(kept.len(), 1);
        let mut names = kept[0].clone();
        names.sort();
        let expected: Vec<String> = if borrowed {
            vec![r"\\.\DISPLAY10".to_owned(), r"\\.\DISPLAY12".to_owned()]
        } else {
            vec![r"\\.\DISPLAY10".to_owned()]
        };
        assert_eq!(names, expected);
    }
    Ok(())
}

/// 目标在实时拓扑里是物理屏时无法安全分离，必须保留待恢复屏、零引用、零点亮；显式恢复后可重试。
#[test]
fn dedicated_privacy_keeps_pending_screen_when_target_is_physical() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let old = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY10".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    backend.binding_physical.store(true, Ordering::SeqCst);
    let error = port.acquire_privacy_takeover(1920, 1080, 60).unwrap_err();
    let message = error.to_string();
    assert!(matches!(error, AppError::InvalidState(_)), "{message}");
    assert!(
        message.contains("privacy virtual display")
            && message.contains("pending virtual display was kept"),
        "{message}"
    );
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert_eq!(port.active_handles()?.len(), 1);
    assert_eq!(
        port.slot_owner(2)?,
        Some(nndesk_infrastructure::VirtualDisplayOwnerKind::PrivacyTakeover)
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert!(backend.relit_with.lock().unwrap().is_empty());
    assert!(backend.blanked_with.lock().unwrap().is_empty());
    assert_eq!(transport.events(), ["mtt:count=2:gpu=none"]);
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(disk["active_idd_slots"].as_array().unwrap().len(), 2);
    // 替身也必须像真实 Windows 一样拒绝按物理屏名称分离，防止错误路径用“模拟成功”掩盖。
    let pending = port
        .active_handles()?
        .into_iter()
        .next()
        .ok_or("待恢复屏应保留")?;
    let rejected = backend.destroy_virtual_display(&pending).unwrap_err();
    assert!(
        rejected
            .to_string()
            .contains("Refused to detach physical display"),
        "{rejected}"
    );

    // 冲突解除后先显式退出防窥回收待恢复屏，再重试接管。
    backend.binding_physical.store(false, Ordering::SeqCst);
    port.release_privacy_takeover()?;
    assert!(port.active_handles()?.is_empty());
    assert_eq!(port.slot_owner(2)?, None);
    assert_eq!(
        transport.events(),
        ["mtt:count=2:gpu=none", "mtt:count=1:gpu=none"]
    );
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(disk["active_idd_slots"], serde_json::json!([old]));
    assert_eq!(disk["active_handles"], serde_json::json!([]));
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(private.slot, 2);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert_eq!(transport.events().last().unwrap(), "mtt:count=2:gpu=none");
    Ok(())
}

/// 建屏后实时快照失败时必须保留可恢复记录并给出可操作错误，不能静默留下零引用句柄。
#[test]
fn dedicated_privacy_keeps_pending_screen_when_snapshot_fails() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    backend.capture_fail_at.store(3, Ordering::SeqCst);
    let error = port.acquire_privacy_takeover(1920, 1080, 60).unwrap_err();
    let message = error.to_string();
    assert!(matches!(error, AppError::InvalidState(_)), "{message}");
    assert!(
        message.contains("模拟实时拓扑捕获失败")
            && message.contains("pending virtual display was kept"),
        "{message}"
    );
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert_eq!(port.active_handles()?.len(), 1);
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert!(backend.relit_with.lock().unwrap().is_empty());
    assert!(backend.blanked_with.lock().unwrap().is_empty());
    assert_eq!(transport.events(), ["mtt:count=2:gpu=none"]);
    assert!(port.acquire_privacy_takeover(1920, 1080, 60).is_err());

    backend.capture_fail_at.store(0, Ordering::SeqCst);
    port.release_privacy_takeover()?;
    assert!(port.active_handles()?.is_empty());
    assert_eq!(
        transport.events(),
        ["mtt:count=2:gpu=none", "mtt:count=1:gpu=none"]
    );
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(private.slot, 2);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    Ok(())
}

/// 预检后旧屏名被物理屏复用时，用同一份最新快照重验并定向撤销新屏；不得重放基线。
#[test]
fn post_mount_physical_reuse_rolls_back_without_baseline_replay() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let old = PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::ParsecVdd,
        driver_index: 5,
        device_name: r"\\.\DISPLAY10".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    };
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "active_idd_slots": [old.clone()],
        }))?,
    )?;
    backend.old_physical_after.store(2, Ordering::SeqCst);
    backend.old_parsec.store(true, Ordering::SeqCst);
    let error = port.acquire_privacy_takeover(1920, 1080, 60).unwrap_err();
    assert!(
        matches!(&error, AppError::Conflict(reason) if reason.contains("physical display")),
        "{error:?}"
    );
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert!(port.active_handles()?.is_empty());
    assert_eq!(port.slot_owner(2)?, None);
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 1);
    assert!(backend.relit_with.lock().unwrap().is_empty());
    assert!(backend.blanked_with.lock().unwrap().is_empty());
    assert_eq!(
        transport.events(),
        ["mtt:count=1:gpu=none", "mtt:count=0:gpu=none"]
    );
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(disk["active_idd_slots"], serde_json::json!([old]));
    assert_eq!(disk["active_handles"], serde_json::json!([]));

    backend.old_physical_after.store(0, Ordering::SeqCst);
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(private.slot, 2);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert_eq!(transport.events().last().unwrap(), "mtt:count=1:gpu=none");
    Ok(())
}

/// 防窥目标缺失或未激活时不得报成功；保留待恢复屏，显式退出后可重试。
#[test]
fn privacy_target_must_be_listed_and_online() -> TestResult {
    for hidden in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = virtual_display_state_path(dir.path());
        let (port, backend, transport) = cold_mtt_port(&path)?;
        if hidden {
            backend.hide_bindings.store(true, Ordering::SeqCst);
        } else {
            backend.binding_inactive.store(true, Ordering::SeqCst);
        }
        let error = port.acquire_privacy_takeover(1920, 1080, 60).unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, AppError::InvalidState(_)), "{message}");
        assert!(
            message.contains("privacy virtual display")
                && message.contains("pending virtual display was kept"),
            "{message}"
        );
        assert_eq!(port.privacy_takeover_ref_count()?, 0);
        assert_eq!(port.active_handles()?.len(), 1);
        assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(backend.blanked_with.lock().unwrap().is_empty());
        assert_eq!(transport.events(), ["mtt:count=2:gpu=none"]);

        backend.hide_bindings.store(false, Ordering::SeqCst);
        backend.binding_inactive.store(false, Ordering::SeqCst);
        port.release_privacy_takeover()?;
        assert!(port.active_handles()?.is_empty());
        let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
        assert_eq!(private.slot, 2);
        assert_eq!(port.privacy_takeover_ref_count()?, 1);
    }
    Ok(())
}

/// 恢复的防窥专用 Parsec 屏同样无法确认旧索引：单屏卸载与防窥退出都必须拒绝并保留记录。
#[test]
fn recovered_privacy_parsec_requires_full_restore() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, _) = cold_mtt_port(&path)?;
    let mut private = VirtualDisplayHandle::new(12, r"slot=2;device=\\.\DISPLAY12");
    private.slot = 2;
    let seeded = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "active_handles": [private.clone()],
        "active_idd_slots": [PluggedIddSlot {
            slot: 2,
            protocol: IddDriverProtocol::ParsecVdd,
            driver_index: 7,
            device_name: r"\\.\DISPLAY12".to_owned(),
            mode: VirtualDisplayMountMode::Extended,
        }],
        "slot_owners": { "2": "PrivacyTakeover" },
    }))?;
    std::fs::write(&path, &seeded)?;
    let error = port.restore_physical_topology(&private).unwrap_err();
    assert!(
        matches!(&error, AppError::InvalidState(reason) if reason.contains("Restore physical displays")),
        "{error:?}"
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles()?, [private.clone()]);
    assert_eq!(std::fs::read(&path)?, seeded);

    let error = port.release_privacy_takeover().unwrap_err();
    assert!(
        matches!(&error, AppError::InvalidState(reason) if reason.contains("Restore physical displays")),
        "{error:?}"
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles()?, [private]);
    assert_eq!(std::fs::read(&path)?, seeded);
    Ok(())
}

/// 借用首屏的恢复项端口：三槽全为恢复项，slot0 可指定 Parsec 索引，用于验证磁盘索引刷新。
struct BorrowFixture {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    port: SystemVirtualDisplayPort,
    backend: Arc<QuotaMockBackend>,
    transport: Arc<MockIddTransport>,
}

/// 读取当前落盘的恢复状态，便于断言退出后没有复活旧记录或旧索引。
fn read_state_json(path: &std::path::Path) -> Result<serde_json::Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// 构造三槽全为恢复项且借用首屏的端口；首屏可模拟为 Parsec 以验证索引刷新。
fn seeded_borrow_fixture(parsec_index: Option<u16>) -> Result<BorrowFixture, Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    backend.old_offline.store(true, Ordering::SeqCst);
    backend.extra_mtt.store(3, Ordering::SeqCst);
    if parsec_index.is_some() {
        backend.extra0_parsec.store(true, Ordering::SeqCst);
    }
    let devices = [r"\\.\DISPLAY11", r"\\.\DISPLAY12", r"\\.\DISPLAY13"];
    let mut handles = Vec::new();
    let mut records = Vec::new();
    for (slot, device) in devices.iter().enumerate() {
        let slot = u8::try_from(slot)?;
        let mut handle =
            VirtualDisplayHandle::new(20 + u16::from(slot), format!("slot={slot};device={device}"));
        handle.slot = slot;
        handles.push(handle);
        records.push(PluggedIddSlot {
            slot,
            protocol: if slot == 0 && parsec_index.is_some() {
                IddDriverProtocol::ParsecVdd
            } else {
                IddDriverProtocol::MttVdd
            },
            driver_index: if slot == 0 {
                parsec_index.unwrap_or(0)
            } else {
                u16::from(slot)
            },
            device_name: (*device).to_owned(),
            mode: VirtualDisplayMountMode::Extended,
        });
    }
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "active_handles": handles,
            "active_idd_slots": records,
        }))?,
    )?;
    Ok(BorrowFixture {
        _dir: dir,
        path,
        port,
        backend,
        transport,
    })
}

/// 三槽全为恢复项、防窥借用其中一块后：满槽正常退出、文件删除/撤销不复活旧归属、
/// 槽位复用恢复后二次退出可开启；全部场景必须实际点亮且不误拆。
#[test]
fn privacy_release_restores_after_recovery_merge_without_dropping_borrow() -> TestResult {
    let devices = [r"\\.\DISPLAY11", r"\\.\DISPLAY12", r"\\.\DISPLAY13"];
    let mut expected_all: Vec<String> = devices.iter().map(|device| (*device).to_owned()).collect();
    expected_all.sort();

    // 1. 满槽正常退出：三块恢复屏完整保留，实际点亮物理屏，无拆屏/计数写入。
    {
        let f = seeded_borrow_fixture(None)?;
        let borrowed = f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        assert_eq!(borrowed.slot, 0);
        assert_eq!(f.port.privacy_takeover_ref_count()?, 1);
        assert_eq!(
            f.backend.blanked_with.lock().unwrap()[0],
            [devices[1].to_owned(), devices[2].to_owned()]
        );
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
        f.port.release_privacy_takeover()?;
        assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
        let disk = read_state_json(&f.path)?;
        assert_eq!(disk["active_idd_slots"].as_array().unwrap().len(), 3);
        assert_eq!(disk["active_handles"].as_array().unwrap().len(), 3);
        assert_eq!(
            disk["active_idd_slots"][0]["device_name"],
            serde_json::json!(devices[0])
        );
    }

    // 2. 文件删除：不得复活旧归属；借用身份仅用于点亮保留，退出后不残留文件/记录。
    {
        let f = seeded_borrow_fixture(None)?;
        f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        std::fs::remove_file(&f.path)?;
        f.port.release_privacy_takeover()?;
        assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
        assert!(f.port.active_handles()?.is_empty());
        assert!(!f.path.exists());
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        // 真实 Windows 精确 CCD 恢复会按保留名单过滤，未登记但在线的 12/13 也必须保留。
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
    }

    // 2b. 实时快照失败：不得用不完整保留名单恢复；保留状态可重试。
    {
        let f = seeded_borrow_fixture(None)?;
        f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        std::fs::remove_file(&f.path)?;
        f.backend.capture_fail_at.store(2, Ordering::SeqCst);
        let error = f.port.release_privacy_takeover().unwrap_err();
        assert!(
            error.to_string().contains("live display topology"),
            "{error}"
        );
        assert_eq!(f.port.privacy_takeover_ref_count()?, 1);
        assert!(f.backend.relit_with.lock().unwrap().is_empty());
        assert!(!f.path.exists());
        f.backend.capture_fail_at.store(0, Ordering::SeqCst);
        f.port.release_privacy_takeover()?;
        assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
        assert!(!f.path.exists());
    }

    // 3. 撤销槽0：先安全拒绝且不写回旧记录；借用屏撤销后重试成功且仍不复活。
    {
        let f = seeded_borrow_fixture(None)?;
        f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        let mut disk = read_state_json(&f.path)?;
        disk["active_idd_slots"]
            .as_array_mut()
            .unwrap()
            .retain(|record| record["slot"].as_u64() != Some(0));
        disk["active_handles"]
            .as_array_mut()
            .unwrap()
            .retain(|handle| handle["slot"].as_u64() != Some(0));
        std::fs::write(&f.path, serde_json::to_vec(&disk)?)?;
        assert!(matches!(
            f.port.release_privacy_takeover(),
            Err(AppError::Conflict(_))
        ));
        assert_eq!(f.port.privacy_takeover_ref_count()?, 1);
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        let disk = read_state_json(&f.path)?;
        assert!(
            disk["active_idd_slots"]
                .as_array()
                .unwrap()
                .iter()
                .all(|record| record["slot"].as_u64() != Some(0))
        );

        f.backend.extra0_offline.store(true, Ordering::SeqCst);
        f.port.release_privacy_takeover()?;
        assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
        let disk = read_state_json(&f.path)?;
        let records = disk["active_idd_slots"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record["slot"].as_u64() != Some(0))
        );
    }

    // 4. 槽0被复用后现场/磁盘恢复原设备：首次冲突，二次退出成功并可再次开启防窥。
    {
        let f = seeded_borrow_fixture(None)?;
        f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        let mut disk = read_state_json(&f.path)?;
        disk["active_idd_slots"][0]["device_name"] = serde_json::json!(r"\\.\DISPLAY14");
        disk["active_handles"][0]["token"] = serde_json::json!(r"slot=0;device=\\.\DISPLAY14");
        std::fs::write(&f.path, serde_json::to_vec(&disk)?)?;
        assert!(f.port.release_privacy_takeover().is_err());
        assert_eq!(f.port.privacy_takeover_ref_count()?, 1);
        let mut expected_reused = expected_all.clone();
        expected_reused.push(r"\\.\DISPLAY14".to_owned());
        expected_reused.sort();
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_reused);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);

        let mut disk = read_state_json(&f.path)?;
        disk["active_idd_slots"][0]["device_name"] = serde_json::json!(devices[0]);
        disk["active_idd_slots"][0]["driver_index"] = serde_json::json!(0);
        disk["active_handles"][0]["token"] =
            serde_json::json!(format!("slot=0;device={}", devices[0]));
        std::fs::write(&f.path, serde_json::to_vec(&disk)?)?;
        f.port.release_privacy_takeover()?;
        assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
        let relit = f
            .backend
            .relit_with
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let mut relit = relit;
        relit.sort();
        assert_eq!(relit, expected_all);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
        let disk = read_state_json(&f.path)?;
        assert_eq!(
            disk["active_idd_slots"][0]["device_name"],
            serde_json::json!(devices[0])
        );

        let again = f.port.acquire_privacy_takeover(1920, 1080, 60)?;
        assert_eq!(again.slot, 0);
        assert_eq!(f.port.privacy_takeover_ref_count()?, 1);
        let blanked = f.backend.blanked_with.lock().unwrap();
        assert_eq!(blanked.len(), 2);
        assert_eq!(blanked[1], [devices[1].to_owned(), devices[2].to_owned()]);
        assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
        assert!(f.transport.events().is_empty());
    }
    Ok(())
}

/// 借用期间同槽同名 Parsec 索引 7→9：退出后磁盘必须是新索引，全量恢复只拔 9。
#[test]
fn privacy_release_adopts_reindexed_parsec_record_and_full_restore_uses_it() -> TestResult {
    let f = seeded_borrow_fixture(Some(7))?;
    let borrowed = f.port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(borrowed.slot, 0);
    let mut disk = read_state_json(&f.path)?;
    disk["active_idd_slots"][0]["driver_index"] = serde_json::json!(9);
    std::fs::write(&f.path, serde_json::to_vec(&disk)?)?;
    f.port.release_privacy_takeover()?;
    assert_eq!(f.port.privacy_takeover_ref_count()?, 0);
    let relit = f
        .backend
        .relit_with
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or_default();
    let mut relit = relit;
    relit.sort();
    assert_eq!(
        relit,
        [
            r"\\.\DISPLAY11".to_owned(),
            r"\\.\DISPLAY12".to_owned(),
            r"\\.\DISPLAY13".to_owned()
        ]
    );
    assert_eq!(f.backend.detach_calls.load(Ordering::SeqCst), 0);
    assert!(f.transport.events().is_empty());
    let disk = read_state_json(&f.path)?;
    assert_eq!(disk["active_idd_slots"][0]["driver_index"], 9);
    assert_eq!(
        disk["active_idd_slots"][0]["protocol"],
        serde_json::json!("ParsecVdd")
    );

    f.port.restore_all()?;
    let events = f.transport.events();
    assert!(events.contains(&"parsec:remove:9".to_owned()), "{events:?}");
    assert!(
        !events.iter().any(|event| event == "parsec:remove:7"),
        "旧索引不得被全量恢复使用：{events:?}"
    );
    assert!(!f.path.exists());
    Ok(())
}

/// 防窥开启时普通单屏卸载撞上未知在线 Mtt 屏，必须零副作用拒绝：不点亮、不拆屏、不写驱动、不改记录。
#[test]
fn privacy_detach_conflict_has_no_side_effects() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let manual = port.create_or_activate(VirtualDisplaySpec::default())?;
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert_eq!(private.slot, 2);
    let before = std::fs::read(&path)?;
    let events = transport.events();
    backend.extra_mtt.store(3, Ordering::SeqCst);
    let error = port.restore_physical_topology(&manual).unwrap_err();
    assert!(matches!(error, AppError::Conflict(_)), "{error:?}");
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert!(backend.relit_with.lock().unwrap().is_empty());
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(transport.events(), events);
    assert_eq!(port.active_handles()?, [manual.clone(), private.clone()]);
    assert_eq!(std::fs::read(&path)?, before);

    backend.extra_mtt.store(0, Ordering::SeqCst);
    port.restore_physical_topology(&manual)?;
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert_eq!(port.active_handles()?, [private]);
    assert_eq!(transport.events().last().unwrap(), "mtt:count=2:gpu=none");
    Ok(())
}

/// 同槽句柄与恢复记录设备不一致时，单屏卸载和防窥释放都必须在任何破坏性操作前拒绝并保留记录。
#[test]
fn slot_device_mismatch_blocks_detach_and_privacy_release() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, _) = cold_mtt_port(&path)?;
    let handle = VirtualDisplayHandle::new(11, r"slot=0;device=\\.\DISPLAY9");
    let seeded = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "active_handles": [handle.clone()],
        "active_idd_slots": [PluggedIddSlot {
            slot: 0,
            protocol: IddDriverProtocol::MttVdd,
            driver_index: 0,
            device_name: r"\\.\DISPLAY10".to_owned(),
            mode: VirtualDisplayMountMode::Extended,
        }],
    }))?;
    std::fs::write(&path, &seeded)?;
    let error = port.restore_physical_topology(&handle).unwrap_err();
    assert!(
        matches!(&error, AppError::InvalidState(reason) if reason.contains("conflicts")),
        "{error:?}"
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles()?, [handle]);
    assert_eq!(std::fs::read(&path)?, seeded);

    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, _) = cold_mtt_port(&path)?;
    let mut private = VirtualDisplayHandle::new(12, r"slot=2;device=\\.\DISPLAY9");
    private.slot = 2;
    let seeded = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "active_handles": [private.clone()],
        "active_idd_slots": [PluggedIddSlot {
            slot: 2,
            protocol: IddDriverProtocol::MttVdd,
            driver_index: 2,
            device_name: r"\\.\DISPLAY10".to_owned(),
            mode: VirtualDisplayMountMode::Extended,
        }],
        "slot_owners": { "2": "PrivacyTakeover" },
    }))?;
    std::fs::write(&path, &seeded)?;
    let error = port.release_privacy_takeover().unwrap_err();
    assert!(
        matches!(&error, AppError::InvalidState(reason) if reason.contains("conflicts")),
        "{error:?}"
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles()?, [private]);
    assert_eq!(std::fs::read(&path)?, seeded);
    Ok(())
}

/// 恢复的 Parsec 屏无法确认旧索引，单屏卸载必须先拒绝；全量恢复与本进程正常挂载仍照常工作。
#[test]
fn recovered_parsec_requires_full_restore_but_in_process_detach_works() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let (port, backend, transport) = cold_mtt_port(&path)?;
    let handle = VirtualDisplayHandle::new(13, r"slot=0;device=\\.\DISPLAY9");
    let seeded = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "active_handles": [handle.clone()],
        "active_idd_slots": [PluggedIddSlot {
            slot: 0,
            protocol: IddDriverProtocol::ParsecVdd,
            driver_index: 7,
            device_name: r"\\.\DISPLAY9".to_owned(),
            mode: VirtualDisplayMountMode::Extended,
        }],
    }))?;
    std::fs::write(&path, &seeded)?;
    let error = port.restore_physical_topology(&handle).unwrap_err();
    assert!(
        matches!(&error, AppError::InvalidState(reason) if reason.contains("Restore physical displays")),
        "{error:?}"
    );
    assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
    assert!(transport.events().is_empty());
    assert_eq!(std::fs::read(&path)?, seeded);
    assert_eq!(port.active_handles()?, [handle]);

    port.restore_all()?;
    assert!(port.active_handles()?.is_empty());
    assert!(!path.exists());
    assert_eq!(transport.events(), ["parsec:remove:7"]);

    let transport = Arc::new(MockIddTransport::default());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let controller = Arc::new(IddDriverController::with_transport(transport.clone()));
    let backend = Arc::new(QuotaMockBackend {
        controller: Some(controller.clone()),
        physical_count: 1,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend);
    let mounted = port.create_or_activate(VirtualDisplaySpec::default())?;
    assert!(
        controller
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .iter()
            .all(|binding| binding.protocol == IddDriverProtocol::ParsecVdd)
    );
    port.restore_physical_topology(&mounted)?;
    assert!(
        controller
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    assert!(transport.events().contains(&"parsec:remove:2".to_owned()));
    Ok(())
}

/// 另一实例从磁盘移除旧恢复记录后，`restore_all` 不得把内存缓存当作有权清理的屏；文件不存在同样成立。
#[test]
fn restore_all_ignores_stale_recovered_records_after_external_rewrite() -> TestResult {
    for remove_file in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = virtual_display_state_path(dir.path());
        let (port, backend, transport) = cold_mtt_port(&path)?;
        let local = port.create_or_activate(VirtualDisplaySpec::default())?;
        assert_eq!(local.slot, 1);
        let controller = backend.controller.as_ref().unwrap();
        assert_eq!(
            controller
                .active_slots_and_heartbeat()
                .expect("active slots")
                .0
                .len(),
            1
        );
        if remove_file {
            std::fs::remove_file(&path)?;
        } else {
            let mut disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            let slots = disk["active_idd_slots"].as_array_mut().unwrap();
            slots.retain(|record| record["slot"].as_u64() != Some(0));
            std::fs::write(&path, serde_json::to_vec(&disk)?)?;
        }
        let before = std::fs::read(&path).ok();
        let events = transport.events();
        let error = port.restore_all().unwrap_err();
        assert!(matches!(error, AppError::Conflict(_)), "{error:?}");
        assert_eq!(transport.events(), events);
        assert_eq!(backend.detach_calls.load(Ordering::SeqCst), 0);
        assert_eq!(port.active_handles()?, std::slice::from_ref(&local));
        assert_eq!(
            controller
                .active_slots_and_heartbeat()
                .expect("active slots")
                .0
                .len(),
            1
        );
        assert_eq!(std::fs::read(&path).ok(), before);

        backend.old_offline.store(true, Ordering::SeqCst);
        port.restore_all()?;
        assert!(port.active_handles()?.is_empty());
        assert!(!path.exists());
        assert_eq!(
            transport.events(),
            [events.as_slice(), &["mtt:count=0:gpu=none".to_owned()]].concat()
        );
    }
    Ok(())
}

/// 单屏失败时必须阻止整批 MttVDD 归零，保留失败身份，恢复后只清理尚未完成的驱动记录。
#[test]
fn bulk_cleanup_must_not_bypass_failed_detach() -> TestResult {
    for (cold_start, reason) in [
        (false, "Refused to detach the only active display"),
        (true, "QueryDisplayConfig failed"),
    ] {
        let dir = tempfile::tempdir()?;
        let path = virtual_display_state_path(dir.path());
        let backend = Arc::new(QuotaMockBackend::default());
        let mut port =
            SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
        let failed = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
        port.create_or_activate(VirtualDisplaySpec::extend(1, 1920, 1080, 60))?;
        if cold_start {
            port = SystemVirtualDisplayPort::with_backend_and_state_file(
                backend.clone(),
                path.clone(),
            );
        }
        *backend.detach_failure.lock().unwrap() = Some((0, reason));
        let err = port.restore_all().expect_err("必须报告单屏失败");
        assert!(err.to_string().contains(reason));
        assert!(backend.unplugged_persisted.lock().unwrap().is_empty());
        assert_eq!(port.active_handles()?, vec![failed.clone()]);
        assert!(port.slot_owner(0)?.is_some());
        assert!(port.saved_baseline_snapshot()?.is_some());
        let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let pending: Vec<PluggedIddSlot> =
            serde_json::from_value(disk["active_idd_slots"].clone())?;
        assert_eq!(pending.len(), if cold_start { 2 } else { 1 });
        assert_eq!(pending[0].slot, 0);
        assert_eq!(Some(pending[0].device_name.as_str()), failed.device_name());
        *backend.detach_failure.lock().unwrap() = None;
        port.restore_all()?;
        port.restore_all()?;
        assert!(port.active_handles()?.is_empty());
        assert!(!path.exists());
        let expected = if cold_start { vec![0, 1] } else { vec![] };
        assert_eq!(*backend.unplugged_persisted.lock().unwrap(), expected);
    }
    Ok(())
}

/// 两次冷启动之间先前分离成功的屏可能重新上线，只有本轮所有待拔槽位均通过 CCD 才能归零。
#[test]
fn cold_retry_rechecks_pending_slots_without_live_handles() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(QuotaMockBackend::default());
    let restart =
        || SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let worker = restart();
    for slot in 0..2 {
        worker.create_or_activate(VirtualDisplaySpec::extend(slot, 1920, 1080, 60))?;
    }
    drop(worker);

    for slot in [0, 1, 0] {
        *backend.detach_failure.lock().unwrap() = Some((slot, "模拟显示路径重新上线后拒绝分离"));
        let result = restart().restore_all();
        assert!(backend.unplugged_persisted.lock().unwrap().is_empty());
        assert!(result.is_err());
        assert!(path.exists());
    }
    *backend.detach_failure.lock().unwrap() = None;
    restart().restore_all()?;
    assert_eq!(*backend.unplugged_persisted.lock().unwrap(), vec![0, 1]);
    assert!(!path.exists());
    Ok(())
}

/// 恢复文件中的同槽位设备名一旦冲突，不能生成第二个拔屏目标，也不能清空待核实的原记录。
#[test]
fn cold_retry_preserves_conflicting_slot_identity() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(QuotaMockBackend::default());
    let restart =
        || SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    restart().create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let original = std::fs::read(&path)?;
    let mut disk: serde_json::Value = serde_json::from_slice(&original)?;
    disk["active_idd_slots"][0]["device_name"] = serde_json::json!(r"\\.\DISPLAY99");
    let conflicting = serde_json::to_vec(&disk)?;
    std::fs::write(&path, &conflicting)?;
    assert!(matches!(
        restart().restore_all(),
        Err(AppError::InvalidState(_))
    ));
    assert!(backend.unplugged_persisted.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&path)?, conflicting);
    std::fs::write(&path, original)?;
    restart().restore_all()?;
    assert_eq!(*backend.unplugged_persisted.lock().unwrap(), vec![0]);
    Ok(())
}

/// 保留正常挂载与冷启动自愈基线，默认关闭单屏故障注入以检验成功路径不受影响。
#[test]
fn quota_3_virtual_5_total_headless_auto_primary_and_cold_start_self_heal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_file = virtual_display_state_path(dir.path());

    // 场景 A：1 块物理屏时最多挂 3 块扩展虚拟屏，第 4 块拒绝；且可按槽位单独拔除槽位 1
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::new(QuotaMockBackend {
            physical_count: 1,
            ..Default::default()
        }),
        state_file.clone(),
    );
    let _s0 = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let _s1 = port.create_or_activate(VirtualDisplaySpec::extend(1, 2560, 1440, 120))?;
    let _s2 = port.create_or_activate(VirtualDisplaySpec::extend(2, 3840, 2160, 144))?;
    assert!(
        port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))
            .is_err()
    );
    port.detach_slot(1)?;
    assert_eq!(port.active_handles()?.len(), 2);

    // 模拟此刻进程崩溃，冷启动新实例调用 `startup_self_heal` 必须自动回收残留 IddCx 槽位
    let heal_backend = Arc::new(QuotaMockBackend {
        physical_count: 1,
        ..Default::default()
    });
    let heal_port =
        SystemVirtualDisplayPort::with_backend_and_state_file(heal_backend.clone(), state_file);
    heal_port.startup_self_heal()?;
    assert_eq!(
        *heal_backend.unplugged_persisted.lock().unwrap(),
        vec![0, 2]
    );

    // 场景 B：4 块物理屏时只允许再挂 1 块扩展屏（总计 5 块上限）
    let four_phys = SystemVirtualDisplayPort::with_backend(Arc::new(QuotaMockBackend {
        physical_count: 4,
        ..Default::default()
    }));
    let _ok_fifth = four_phys.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    assert!(
        four_phys
            .create_or_activate(VirtualDisplaySpec::extend(1, 1920, 1080, 60))
            .is_err()
    );

    // 场景 C：无头主机（0 物理屏）自动创建 1 块虚拟主屏
    let headless = SystemVirtualDisplayPort::with_backend(Arc::new(QuotaMockBackend {
        physical_count: 0,
        ..Default::default()
    }));
    let created = headless.ensure_headless_primary_display(1920, 1080, 60)?;
    assert!(created.is_some());
    assert!(
        headless
            .ensure_headless_primary_display(1920, 1080, 60)?
            .is_none()
    );
    Ok(())
}

/// 验证物理模式不匹配时拒绝静默回弹“假成功”，且按分辨率持久化记忆最适 DPI（`3840x2160 -> 150%`，`2560x1440 -> 100%`）。
#[test]
fn physical_mode_rejects_mismatch_and_persists_per_resolution_dpi_memory() -> TestResult {
    // 笔记本单模式 eDP 屏幕（仅有 2560x1600@60/120Hz）：请求窗口尺寸 1920x1080 严禁吸附回 2560x1600
    let laptop_single = vec![
        DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
    ];
    assert_eq!(
        select_closest_physical_mode(&laptop_single, 1920, 1080, 0),
        None
    );
    assert_eq!(
        select_closest_physical_mode(&laptop_single, 3840, 2160, 60),
        None
    );

    let fallback_err = InfraError::Unsupported {
        feature: nndesk_infrastructure::PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
        reason: "need virtual display".to_owned(),
    };
    assert!(requires_virtual_display_fallback(&fallback_err));

    // 按分辨率默认与自定义记忆最适 DPI
    assert_eq!(recommended_dpi_for_resolution(3840, 2160), 150);
    assert_eq!(recommended_dpi_for_resolution(2560, 1440), 100);

    let dir = tempfile::tempdir()?;
    let dpi_path = dir.path().join("display_dpi_memory.json");
    let mut mem = ResolutionDpiMemory::new();
    assert_eq!(mem.resolve_scale_for(3840, 2160), 150);
    assert_eq!(mem.resolve_scale_for(2560, 1440), 100);

    // 用户在 4K 下调为 175% 落盘后，重新加载在 4K 下记忆 175%，切回 2560x1440 仍恢复 100%
    mem.remember(3840, 2160, 175)?;
    mem.save_to_path(&dpi_path)?;
    let reloaded = ResolutionDpiMemory::load_from_path(&dpi_path)?;
    assert_eq!(reloaded.resolve_scale_for(3840, 2160), 175);
    assert_eq!(reloaded.resolve_scale_for(2560, 1440), 100);
    Ok(())
}

/// 验证 `IddDriverController::bind_slot_device_name` 及时回填激活后的 `\\.\DISPLAY#` 设备名，消除槽位滞空问题，
/// 并校验 `SUDO_VDA_INTERFACE_GUID_U128` 常量准确无误。
#[test]
fn idd_controller_binds_slot_device_name_and_exposes_sudo_vda_guid() -> TestResult {
    assert_eq!(
        SUDO_VDA_INTERFACE_GUID_U128,
        0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d
    );

    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport);

    let (proto, _) = ctrl
        .plug_in_slot(1, 2560, 1440, 120, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto, IddDriverProtocol::MttVdd);
    assert!(
        ctrl.bind_slot_device_name(1, "\\\\.\\DISPLAY5")
            .expect("bind")
    );
    assert!(
        !ctrl
            .bind_slot_device_name(2, "\\\\.\\DISPLAY6")
            .expect("bind")
    );

    let (slots, _) = ctrl.active_slots_and_heartbeat().expect("active slots");
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].slot, 1);
    assert_eq!(slots[0].device_name, "\\\\.\\DISPLAY5");
    Ok(())
}

/// 验证 `DriverHealthReport` 纯函数汇总规则、Steam/随包路径探测、`oem<N>.inf` 解析及提权白名单参数安全约束。
#[test]
fn driver_health_summary_and_setup_path_helpers_cover_all_states() -> TestResult {
    // 0. 官方 MttVDD 发布页面常量必须指向安全 HTTPS 发布入口
    assert_eq!(
        MTT_VDD_OFFICIAL_URL,
        "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest"
    );

    // 1. 全未配置 + 无 Steam + 无随包驱动 -> NotInstalled + NotConfigured(VB-Cable HTTPS URL)
    let empty_report = summarize_driver_health(DriverHealthProbeInputs::default());
    assert_eq!(
        empty_report.virtual_display,
        VirtualDisplayDriverHealth::NotInstalled
    );
    assert_eq!(
        empty_report.virtual_audio,
        VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        }
    );
    assert!(!empty_report.bundled_vdd_available);
    assert!(!empty_report.managed_vdd_installed);

    // 2. MttVDD 管道在线但配置目录不可写 -> PermissionRestricted；含 SteamStreamingMicrophone.inf -> SteamDriverAvailable
    let restricted_report = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            mtt_vdd_pipe_online: true,
            ..Default::default()
        },
        mtt_config_dir_writable: false,
        steam_audio_infs: vec![std::path::PathBuf::from(
            r"C:\Program Files (x86)\Common Files\Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf",
        )],
        bundled_vdd_dir: Some(std::path::PathBuf::from(
            r"C:\Program Files\nnDesk\drivers\vdd",
        )),
        managed_vdd_installed: true,
        ..Default::default()
    });
    assert!(matches!(
        restricted_report.virtual_display,
        VirtualDisplayDriverHealth::PermissionRestricted { .. }
    ));
    assert!(matches!(
        restricted_report.virtual_audio,
        VirtualAudioDriverHealth::SteamDriverAvailable { ref inf_paths } if inf_paths.len() == 1
    ));
    assert!(restricted_report.bundled_vdd_available);
    assert!(restricted_report.managed_vdd_installed);

    // 2b. 单边 SteamStreamingSpeakers.inf 绝不报告 SteamDriverAvailable；SudoVDA 单独在线不报告 Ready；
    //     MttVDD 管道拒访且无其他可用驱动时报告 PermissionRestricted，有 Parsec/已挂载适配器时报告 Ready。
    let single_sided_and_sudo = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            sudo_vda_online: true,
            ..Default::default()
        },
        steam_audio_infs: vec![std::path::PathBuf::from(
            r"C:\Program Files (x86)\Common Files\Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf",
        )],
        ..Default::default()
    });
    assert_eq!(
        single_sided_and_sudo.virtual_display,
        VirtualDisplayDriverHealth::NotInstalled
    );
    assert_eq!(
        single_sided_and_sudo.virtual_audio,
        VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        }
    );

    let sudo_mounted = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            sudo_vda_online: true,
            ..Default::default()
        },
        usable_display_driver_name: Some("SudoVDA Virtual Display (SudoMaker)".to_owned()),
        ..Default::default()
    });
    assert_eq!(
        sudo_mounted.virtual_display,
        VirtualDisplayDriverHealth::Ready {
            driver_name: "SudoVDA Virtual Display (SudoMaker)".to_owned(),
        }
    );

    let mtt_denied_only = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            mtt_vdd_pipe_online: true,
            mtt_vdd_pipe_access_denied: true,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(matches!(
        mtt_denied_only.virtual_display,
        VirtualDisplayDriverHealth::PermissionRestricted { .. }
    ));

    let mtt_denied_with_parsec = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            mtt_vdd_pipe_online: true,
            mtt_vdd_pipe_access_denied: true,
            parsec_vdd_online: true,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        mtt_denied_with_parsec.virtual_display,
        VirtualDisplayDriverHealth::Ready {
            driver_name: "Parsec Virtual Display Adapter".to_owned(),
        }
    );

    // 3. MttVDD 管道在线且目录可写 + 成对 VB-Cable 就绪 -> 双 Ready
    let ready_report = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            mtt_vdd_pipe_online: true,
            ..Default::default()
        },
        mtt_config_dir_writable: true,
        paired_virtual_mic: Some(PairedVirtualMicRoute {
            family: VirtualAudioFamily::VbCable,
            render_device_id: "{vb-in}".to_owned(),
            render_device_name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            capture_device_id: "{vb-out}".to_owned(),
            capture_device_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
        }),
        ..Default::default()
    });
    assert_eq!(
        ready_report.virtual_display,
        VirtualDisplayDriverHealth::Ready {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
        }
    );
    assert_eq!(
        ready_report.virtual_audio,
        VirtualAudioDriverHealth::Ready {
            family_name: "VB-Cable virtual sound card".to_owned(),
            render_device_name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            capture_device_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
        }
    );

    // 4. Steam INF（单边 Speakers 拒绝 / 双 INF 识别 / 多根目录去重回退）、随包 VDD 目录与同目录 nndesk-host.exe 纯函数路径探测
    let temp = tempfile::tempdir()?;
    let x86_root = temp.path().join("common_x86");
    let native_root = temp.path().join("common_native");
    let x86_steam = x86_root
        .join("Steam")
        .join("drivers")
        .join("Windows10")
        .join("x64");
    std::fs::create_dir_all(&x86_steam)?;
    // 仅有单边 SteamStreamingSpeakers.inf 而缺 SteamStreamingMicrophone.inf 时必须返回空列表
    std::fs::write(x86_steam.join("SteamStreamingSpeakers.inf"), "[Version]\n")?;
    assert!(
        find_steam_audio_driver_infs_in(&x86_root).is_empty(),
        "仅有 SteamStreamingSpeakers.inf 时绝不能判定为可一键启用虚拟麦克风"
    );

    // 当 x86 目录缺 Microphone.inf 时，应回退扫描第二个候选目录 CommonProgramFiles
    let native_steam = native_root
        .join("Steam")
        .join("drivers")
        .join("Windows10")
        .join("x64");
    std::fs::create_dir_all(&native_steam)?;
    std::fs::write(
        native_steam.join("SteamStreamingMicrophone.inf"),
        "[Version]\n",
    )?;
    let fallback_found =
        find_steam_audio_driver_infs_in_roots(&[&x86_root, &x86_root, &native_root]);
    assert_eq!(fallback_found.len(), 1);
    assert!(fallback_found[0].ends_with("SteamStreamingMicrophone.inf"));

    // 双 INF 均在 x86 目录时完整识别两个文件（Speakers + Microphone）
    std::fs::write(
        x86_steam.join("SteamStreamingMicrophone.inf"),
        "[Version]\n",
    )?;
    let found_steam = find_steam_audio_driver_infs_in(&x86_root);
    assert_eq!(found_steam.len(), 2);
    assert!(found_steam[0].ends_with("SteamStreamingSpeakers.inf"));
    assert!(found_steam[1].ends_with("SteamStreamingMicrophone.inf"));

    let app_dir = temp.path().join("app");
    let vdd_dir = app_dir.join("drivers").join("vdd");
    std::fs::create_dir_all(&vdd_dir)?;
    assert_eq!(find_bundled_vdd_dir_near(&app_dir), None);
    std::fs::write(vdd_dir.join("MttVDD.inf"), "[Version]\n")?;
    assert_eq!(find_bundled_vdd_dir_near(&app_dir), Some(vdd_dir));

    let fake_gui = app_dir.join("nnDesk.exe");
    let fake_host = app_dir.join("nndesk-host.exe");
    std::fs::write(&fake_gui, b"gui")?;
    assert_eq!(resolve_host_exe_path_from(&fake_gui), None);
    std::fs::write(&fake_host, b"host")?;
    assert_eq!(resolve_host_exe_path_from(&fake_gui), Some(fake_host));

    // 5. pnputil 中英文输出解析与防注入 oem<N>.inf 校验 + 提权白名单参数
    assert_eq!(
        parse_published_oem_inf("Published Name: oem42.inf\nDriver package added successfully."),
        Some("oem42.inf".to_owned())
    );
    assert_eq!(
        parse_published_oem_inf("发布名称：OEM108.INF\n已成功添加驱动程序包。"),
        Some("oem108.inf".to_owned())
    );
    assert!(is_valid_oem_inf_name("oem7.inf"));
    assert!(!is_valid_oem_inf_name("oem7.inf /force"));
    assert!(!is_valid_oem_inf_name("../oem7.inf"));
    assert!(is_valid_inf_filename("MttVDD.inf"));
    assert!(!is_valid_inf_filename(""));
    assert!(!is_valid_inf_filename("vdd"));
    assert!(!is_valid_inf_filename("../MttVDD.inf"));
    assert!(!is_valid_inf_filename("MttVDD.inf /force"));

    // 6. pnputil /enum-drivers 精确文件名匹配：严禁空串或短子串误命中 oem0.inf 等系统无关驱动
    let enum_sample = "\
Published Name:     oem0.inf
Original Name:      nv_dispig.inf
Provider Name:      NVIDIA

发布名称：          oem42.inf
原始名称：          MttVDD.inf
提供程序名称：      VirtualDrivers
";
    assert_eq!(
        find_oem_inf_in_pnputil_enum(enum_sample, "MttVDD.inf"),
        Some("oem42.inf".to_owned())
    );
    assert_eq!(find_oem_inf_in_pnputil_enum(enum_sample, ""), None);
    assert_eq!(find_oem_inf_in_pnputil_enum(enum_sample, "inf"), None);
    assert_eq!(find_oem_inf_in_pnputil_enum(enum_sample, "vdd.inf"), None);
    assert_eq!(find_oem_inf_in_pnputil_enum(enum_sample, "nv.inf"), None);

    assert_eq!(DriverSetupAction::SetupVdd.cli_arg(), HOST_SETUP_VDD_ARG);
    assert_eq!(
        DriverSetupAction::SetupSteamAudio.cli_arg(),
        HOST_SETUP_STEAM_AUDIO_ARG
    );

    // 7. MttVDD 26.12.3 INF 元数据解析（CatalogFile + Root\MttVDD 硬件 ID）与真实命名管道指令格式校验
    let mtt_inf_sample = "\
[Version]
Class = Display
CatalogFile=MttVDD.cat ; signed by SignPath Foundation
DriverVer = 12/03/2026,26.12.3.103

[Standard.NTamd64]
%DeviceName%=MyDevice_Install, Root\\MttVDD ; TODO: edit hw-id
%DeviceName%=MyDevice_Install, MttVDD
";
    assert_eq!(
        parse_inf_catalog_filename(mtt_inf_sample),
        Some("MttVDD.cat".to_owned())
    );
    assert_eq!(
        parse_inf_root_hardware_id(mtt_inf_sample),
        Some("Root\\MttVDD".to_owned())
    );
    assert_eq!(
        parse_inf_catalog_filename("[Version]\nCatalogFile=../evil.cat\n"),
        None
    );

    Ok(())
}

/// 根因回归：验证 `IddDriverController` 首选驱动优先路由、失效平滑回退、混合协议下 MttVDD 屏数精确计数，
/// 以及 `summarize_driver_health` 多驱动全量枚举（含第三方声卡已就绪时仍上报 Steam WHQL 可启用）。
#[test]
fn idd_controller_honors_preferred_driver_mixed_slot_count_and_full_driver_list() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());

    // 1. 首选 parsec_vdd 时，即使 MttVDD 也在可用态，槽位 0 优先走 Parsec VDD
    ctrl.set_preferred_driver(Some("parsec_vdd".to_owned()));
    let (proto0, _) = ctrl
        .plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto0, IddDriverProtocol::ParsecVdd);

    // 2. 切换首选 mtt_vdd 后再挂载槽位 1：MttVDD 屏数必须只计 MttVDD 自身槽位（count=1），而非包含 Parsec 的总数 2！
    ctrl.set_preferred_driver(Some("mtt_vdd".to_owned()));
    let (proto1, _) = ctrl
        .plug_in_slot(1, 2560, 1440, 144, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto1, IddDriverProtocol::MttVdd);
    assert!(
        transport
            .events()
            .iter()
            .any(|ev| ev.starts_with("mtt:count=1:")),
        "混合协议下 MttVDD 屏数应仅计自身槽位 count=1，实际事件：{:?}",
        transport.events()
    );

    // 3. 当首选驱动不可用时平滑回退到其余可用协议，不阻断建屏
    ctrl.unplug_slot(0)?;
    ctrl.unplug_slot(1)?;
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Unavailable;
    ctrl.set_preferred_driver(Some("parsec_vdd".to_owned()));
    let (fallback_proto, _) = ctrl
        .plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(fallback_proto, IddDriverProtocol::MttVdd);
    ctrl.unplug_slot(0)?;

    // 4. 适配器排序尊重首选虚拟屏驱动
    let adapters = vec![
        DisplayAdapterInfo {
            device_name: r"\\.\DISPLAY2".to_owned(),
            device_string: "Virtual Display Driver (MttVDD)".to_owned(),
            device_id: r"Root\MttVDD".to_owned(),
            active: false,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: None,
        },
        DisplayAdapterInfo {
            device_name: r"\\.\DISPLAY3".to_owned(),
            device_string: "Parsec Virtual Display Adapter".to_owned(),
            device_id: r"Root\ParsecVDA".to_owned(),
            active: false,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: None,
        },
    ];
    let ranked =
        rank_usable_virtual_adapters_with_preference(&adapters, |_| true, Some("parsec_vdd"));
    assert_eq!(ranked[0].1.device_name, r"\\.\DISPLAY3");

    // 5. 多驱动共存汇总：同时保留 MttVDD（权限受限）+ Parsec（就绪）+ 双成对虚拟声卡 + Steam WHQL 可启用标记
    let multi = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: OnlineIddInterfaces {
            mtt_vdd_pipe_online: true,
            mtt_vdd_pipe_access_denied: true,
            parsec_vdd_online: true,
            ..Default::default()
        },
        usable_display_drivers: vec![(
            "gameviewer_vdd".to_owned(),
            "GameViewer / UU Remote Virtual Display".to_owned(),
        )],
        available_paired_virtual_mics: vec![
            PairedVirtualMicRoute {
                family: VirtualAudioFamily::UuRemote,
                render_device_id: "{uu-r}".to_owned(),
                render_device_name: "扬声器 (UU远程虚拟音频设备)".to_owned(),
                capture_device_id: "{uu-c}".to_owned(),
                capture_device_name: "麦克风阵列 (UU远程虚拟音频设备)".to_owned(),
            },
            PairedVirtualMicRoute {
                family: VirtualAudioFamily::ToDesk,
                render_device_id: "{td-r}".to_owned(),
                render_device_name: "扬声器 (ToDesk Virtual Audio)".to_owned(),
                capture_device_id: "{td-c}".to_owned(),
                capture_device_name: "麦克风 (ToDesk Virtual Audio)".to_owned(),
            },
        ],
        steam_audio_infs: vec![std::path::PathBuf::from(
            r"C:\Program Files (x86)\Common Files\Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf",
        )],
        ..Default::default()
    });
    assert_eq!(multi.available_display_drivers.len(), 3);
    assert!(!multi.available_display_drivers[0].ready);
    assert_eq!(multi.available_display_drivers[0].id, "mtt_vdd");
    assert!(multi.available_display_drivers[1].ready);
    assert_eq!(multi.available_display_drivers[1].id, "parsec_vdd");
    assert_eq!(multi.available_display_drivers[2].id, "gameviewer_vdd");
    assert_eq!(multi.available_audio_drivers.len(), 2);
    assert!(multi.steam_audio_available);

    // 6. 根因回归：预挂载型第三方首选驱动（GameViewer/Oray/SudoVDA）必须优先于主动插屏协议尝试激活；
    //    PnP 等待窗口内（allow_fallback = false）等待 parsec_vdd 时绝不抢走已存在的 gameviewer_vdd。
    assert!(should_try_preattached_preferred_first(Some(
        "gameviewer_vdd"
    )));
    assert!(should_try_preattached_preferred_first(Some("oray_vdd")));
    assert!(should_try_preattached_preferred_first(Some("sudo_vda")));
    assert!(!should_try_preattached_preferred_first(None));
    assert!(!should_try_preattached_preferred_first(Some("auto")));
    assert!(!should_try_preattached_preferred_first(Some("mtt_vdd")));
    assert!(!should_try_preattached_preferred_first(Some("parsec_vdd")));

    let pre_existing_only = vec![DisplayAdapterInfo {
        device_name: r"\\.\DISPLAY4".to_owned(),
        device_string: "GameViewer Virtual Display".to_owned(),
        device_id: r"Root\GameViewerVdd".to_owned(),
        active: false,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: None,
    }];
    assert!(
        pick_plugged_virtual_adapter(&pre_existing_only, |_| true, &[], Some("parsec_vdd"), false)
            .is_none(),
        "等待 parsec_vdd PnP 到达期间绝不能误抢已存在的 GameViewer 虚拟适配器"
    );
    let fallback_pick =
        pick_plugged_virtual_adapter(&pre_existing_only, |_| true, &[], Some("parsec_vdd"), true)
            .expect("超时兜底应回退返回可用未认领虚拟适配器");
    assert_eq!(fallback_pick.device_name, r"\\.\DISPLAY4");

    let mut after_arrival = pre_existing_only;
    after_arrival.push(DisplayAdapterInfo {
        device_name: r"\\.\DISPLAY5".to_owned(),
        device_string: "Parsec Virtual Display Adapter".to_owned(),
        device_id: r"Root\ParsecVDA".to_owned(),
        active: false,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: None,
    });
    let strict_pick =
        pick_plugged_virtual_adapter(&after_arrival, |_| true, &[], Some("parsec_vdd"), false)
            .expect("Parsec 到达后应精准锁定 Parsec 适配器");
    assert_eq!(strict_pick.device_name, r"\\.\DISPLAY5");
    Ok(())
}

/// 回归锁死孤儿虚拟屏兜底卸载的驱动保护与部分失败反馈：
/// 1. 同协议下存在其他适配器（无论活跃或非活跃，`other_same_protocol_adapters = 1`）时，绝不全局改写 MttVDD `count=0`；
/// 2. Amyuni 未知槽位时绝不盲关 slot 0；
/// 3. 确认无其他同协议适配器（`other_same_protocol_adapters = 0`）时同步下发 MttVDD `count=0`；
/// 4. 底层驱动写入失败时必须明确向上报错，绝不静默吞错。
#[test]
fn idd_controller_unplug_untracked_protocol_lowers_mtt_count_and_amyuni_slot() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());

    // 1. 两块未登记屏只关闭其中一块（或存在非活跃同协议适配器）：必须跳过全局驱动改写
    ctrl.unplug_untracked_protocol(IddDriverProtocol::MttVdd, 1)?;
    // 2. Amyuni 孤儿屏未知真实槽位：绝不盲关 slot 0
    ctrl.unplug_untracked_protocol(IddDriverProtocol::AmyuniUsbmmiddV2, 0)?;
    assert!(
        transport.events().is_empty(),
        "存在其他同协议适配器或 Amyuni 未知槽位时绝不能全局改写驱动"
    );

    // 3. 确认已无其他同协议适配器且无受管槽位 -> 同步下发 MttVDD count=0
    ctrl.unplug_untracked_protocol(IddDriverProtocol::MttVdd, 0)?;
    assert_eq!(transport.events(), vec!["mtt:count=0:gpu=none".to_owned()]);

    // 4. 底层驱动写入被拒绝访问时必须明确向上返回错误，绝不静默吞错
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    let write_err = ctrl
        .unplug_untracked_protocol(IddDriverProtocol::MttVdd, 0)
        .expect_err("驱动写入失败必须显式向上反馈");
    assert!(write_err.to_string().contains("access denied"));
    Ok(())
}

/// 孤儿屏清理准备写入全局屏数时，新挂载的受管屏必须受到保护，之后仍可按槽位正常释放。
#[test]
fn untracked_cleanup_preserves_mtt_slot_added_during_gpu_probe() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = Arc::new(IddDriverController::with_transport(transport.clone()));
    let (entered, probing) = channel();
    let (resume, resumed) = channel();
    *transport.probe_pause.lock().unwrap() = Some((entered, resumed));
    let cleanup = ctrl.clone();
    let worker =
        thread::spawn(move || cleanup.unplug_untracked_protocol(IddDriverProtocol::MttVdd, 0));
    probing.recv_timeout(Duration::from_secs(5))?;
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert!(
        ctrl.bind_slot_device_name(0, r"\\.\DISPLAY9")
            .expect("bind")
    );
    let live = ctrl.active_slots_and_heartbeat().expect("active slots");
    resume.send(())?;
    worker.join().expect("孤儿屏清理线程异常退出")?;
    assert_eq!(transport.events(), vec!["mtt:count=1:gpu=none"]);
    assert_eq!(
        ctrl.active_slots_and_heartbeat().expect("active slots"),
        live
    );
    ctrl.unplug_slot(0)?;
    assert_eq!(transport.events().last().unwrap(), "mtt:count=0:gpu=none");
    Ok(())
}

/// 写入失败必须保留绑定、协议索引和心跳，恢复权限后重试须真实写驱动且成功后幂等。
#[test]
fn tracked_retry_must_write_to_driver() -> TestResult {
    for parsec in [false, true] {
        let transport = Arc::new(MockIddTransport::default());
        let mode = if parsec {
            &transport.parsec_mode
        } else {
            &transport.mtt_mode
        };
        *mode.lock().unwrap() = MockDriverBehavior::Available;
        let ctrl = IddDriverController::with_transport(transport.clone());
        ctrl.plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
            .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
        assert!(
            ctrl.bind_slot_device_name(1, r"\\.\DISPLAY9")
                .expect("bind")
        );
        let before = ctrl.active_slots_and_heartbeat().expect("active slots");
        assert_eq!(before.1, parsec);
        *mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
        assert!(ctrl.unplug_slot(1).is_err());
        assert_eq!(
            ctrl.active_slots_and_heartbeat().expect("active slots"),
            before
        );
        *mode.lock().unwrap() = MockDriverBehavior::Available;
        ctrl.unplug_slot(1)?;
        ctrl.unplug_slot(1)?;
        let events = transport.events();
        assert_eq!(events.len(), 2);
        let expected = if parsec {
            "parsec:remove:2"
        } else {
            "mtt:count=0:gpu=none"
        };
        assert_eq!(events[1], expected);
        assert_eq!(
            ctrl.active_slots_and_heartbeat().expect("active slots"),
            (Vec::new(), false)
        );
    }
    Ok(())
}

/// 冷启动快照可能早于当前进程插屏，批量清理不能抹掉仍需重试的绑定或全局归零。
#[test]
fn persisted_cleanup_preserves_live_retry_until_slot_is_released() -> TestResult {
    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    ctrl.plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert!(
        ctrl.bind_slot_device_name(1, r"\\.\DISPLAY9")
            .expect("bind")
    );
    let live = ctrl.active_slots_and_heartbeat().expect("active slots");
    let persisted = [PluggedIddSlot {
        slot: 0,
        protocol: IddDriverProtocol::MttVdd,
        driver_index: 0,
        device_name: r"\\.\DISPLAY8".to_owned(),
        mode: VirtualDisplayMountMode::Extended,
    }];
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    assert!(ctrl.unplug_slot(1).is_err());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let before = transport.events();
    let result = ctrl.unplug_persisted_slots(&persisted);
    assert_eq!(
        ctrl.active_slots_and_heartbeat().expect("active slots"),
        live
    );
    assert_eq!(transport.events(), before);
    assert!(result.is_err());
    ctrl.unplug_slot(1)?;
    ctrl.unplug_persisted_slots(&persisted)?;
    assert_eq!(transport.events().len(), before.len() + 2);
    Ok(())
}

/// 用外部 CCD 回调精确模拟重试窗口中的槽位复用（非 MttVDD 仍由外部完成显示分离），
/// 旧请求不可删除刚替换的设备。
#[test]
fn retry_rechecks_slot_binding_after_ccd() -> TestResult {
    use nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy;

    let transport = Arc::new(MockIddTransport::default());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert!(
        ctrl.bind_slot_device_name(0, r"\\.\DISPLAY2")
            .expect("bind")
    );
    let handle = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    assert!(execute_windows_virtual_display_destroy(&handle, None, &ctrl, |_| Ok(())).is_err());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let before = transport.events();
    let result = execute_windows_virtual_display_destroy(&handle, None, &ctrl, |_| {
        assert!(
            ctrl.bind_slot_device_name(0, r"\\.\DISPLAY3")
                .expect("bind")
        );
        Ok(())
    });
    assert_eq!(transport.events(), before);
    assert!(result.is_err());
    assert_eq!(
        ctrl.active_slots_and_heartbeat().expect("active slots").0[0].device_name,
        r"\\.\DISPLAY3"
    );
    Ok(())
}

/// 旧令牌中的设备已经离线时，不能以相同槽位为由误拔后续绑定的新设备。
#[test]
fn stale_device_cannot_unplug_rebound_driver_slot() -> TestResult {
    use nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy;

    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert!(
        ctrl.bind_slot_device_name(0, r"\\.\DISPLAY3")
            .expect("bind")
    );
    let before = transport.events();
    let stale = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    let mut ccd_called = false;
    let result = execute_windows_virtual_display_destroy(&stale, None, &ctrl, |_| {
        ccd_called = true;
        Ok(())
    });
    assert!(!ccd_called);
    assert_eq!(transport.events(), before);
    assert!(result.is_err());
    assert_eq!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .len(),
        1
    );
    let current = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\display3");
    execute_windows_virtual_display_destroy(&current, None, &ctrl, |_| Ok(()))?;
    assert!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    Ok(())
}

/// 缺少设备名时无法通过 CCD 验证，不能仅凭可复用的槽位号写驱动，完整令牌仍可重试。
#[test]
fn missing_device_cannot_bypass_ccd_before_driver_write() -> TestResult {
    use nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy;

    let transport = Arc::new(MockIddTransport::default());
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    let before = transport.events();
    let incomplete = VirtualDisplayHandle::new(1, "slot=0;device=");
    assert!(execute_windows_virtual_display_destroy(&incomplete, None, &ctrl, |_| Ok(())).is_err());
    assert_eq!(transport.events(), before);
    assert_eq!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .len(),
        1
    );
    let complete = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    execute_windows_virtual_display_destroy(&complete, None, &ctrl, |_| Ok(()))?;
    assert!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .is_empty()
    );
    Ok(())
}

/// 非 MttVDD 路径的外部 CCD 查询失败必须原样上报且零驱动写入；
/// 分离成功后驱动拒绝须给出可读部分失败；MttVDD 由池事务内部完成分离，不再调用外部 CCD 回调。
#[test]
fn ccd_query_failure_blocks_driver_updates_until_detach_succeeds() -> TestResult {
    use nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy;

    let transport = Arc::new(MockIddTransport::default());
    let ctrl = IddDriverController::with_transport(transport.clone());
    let untracked = VirtualDisplayHandle::new(1, r"device=\\.\DISPLAY2");
    let query_failure = |_: &str| {
        Err(InfraError::VirtualDisplay {
            reason: "QueryDisplayConfig failed".to_owned(),
        })
    };
    let err = execute_windows_virtual_display_destroy(
        &untracked,
        Some((IddDriverProtocol::ParsecVdd, 0)),
        &ctrl,
        query_failure,
    )
    .expect_err("查询失败必须原样上报");
    assert!(err.to_string().contains("QueryDisplayConfig failed"));
    assert!(transport.events().is_empty());

    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    assert!(
        ctrl.bind_slot_device_name(0, r"\\.\DISPLAY2")
            .expect("bind")
    );
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    let tracked = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    let partial = execute_windows_virtual_display_destroy(&tracked, None, &ctrl, |_| Ok(()))
        .expect_err("分离成功但驱动拒绝必须明确提示");
    assert!(
        partial
            .to_string()
            .contains("The display path was detached")
    );
    assert!(partial.to_string().contains("parsec remove denied"));

    // MttVDD 池事务自管 CCD 分离：外部回调不得被调用，直接完成驱动释放。
    *transport.mtt_mode.lock().unwrap() = MockDriverBehavior::Available;
    ctrl.plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    let mtt_handle = VirtualDisplayHandle::new(1, r"slot=1;device=\\.\DISPLAY4");
    let mut external_ccd_called = false;
    execute_windows_virtual_display_destroy(&mtt_handle, None, &ctrl, |_| {
        external_ccd_called = true;
        Ok(())
    })?;
    assert!(
        !external_ccd_called,
        "MttVDD 池事务接管分离时不得重复调用外部 CCD"
    );
    assert!(
        !ctrl
            .active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .iter()
            .any(|slot| slot.slot == 1)
    );
    Ok(())
}

/// 回归锁死非 MttVDD 外部 CCD 路径的保护性拒绝防黑屏：
/// 无论目标虚拟屏是未登记孤儿还是有 `slot=` 的受管槽位，
/// 一旦 CCD 明确返回「拒绝分离唯一活跃显示器」，必须立即中止并保证底层驱动写入次数为 0。
#[test]
fn protective_sole_display_ccd_rejection_blocks_driver_writes_for_tracked_and_untracked()
-> TestResult {
    use nndesk_infrastructure::platform::virtual_display::execute_windows_virtual_display_destroy;

    let transport = Arc::new(MockIddTransport::default());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());

    let ccd_reject = |dev: &str| {
        Err(InfraError::VirtualDisplay {
            reason: format!("Refused to detach the only active display {dev}"),
        })
    };

    // 1. 未登记孤儿 Parsec 屏：CCD 保护性拒绝后不得触发任何驱动写入。
    let untracked_handle = VirtualDisplayHandle::new(1, r"device=\\.\DISPLAY2");
    let err_untracked = execute_windows_virtual_display_destroy(
        &untracked_handle,
        Some((IddDriverProtocol::ParsecVdd, 0)),
        &ctrl,
        ccd_reject,
    )
    .expect_err("CCD 拒绝分离唯一活跃孤儿屏必须返回错误");
    assert!(
        err_untracked
            .to_string()
            .contains("Refused to detach the only active display")
    );
    assert!(
        transport.events().is_empty(),
        "拒绝分离唯一活跃孤儿屏时驱动写入次数必须为 0"
    );

    // 2. 已登记受管 Parsec 槽位：CCD 保护性拒绝后同样不得写驱动，且已登记槽位必须保留。
    ctrl.plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
    let events_after_plug = transport.events().len();
    let tracked_handle = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    let err_tracked =
        execute_windows_virtual_display_destroy(&tracked_handle, None, &ctrl, ccd_reject)
            .expect_err("CCD 拒绝分离唯一活跃受管屏必须返回错误");
    assert!(
        err_tracked
            .to_string()
            .contains("Refused to detach the only active display")
    );
    assert_eq!(
        transport.events().len(),
        events_after_plug,
        "拒绝分离唯一活跃受管屏时驱动写入次数必须为 0"
    );
    assert_eq!(
        ctrl.active_slots_and_heartbeat()
            .expect("active slots")
            .0
            .len(),
        1,
        "拒绝分离后原受管槽位状态必须完整保留"
    );
    Ok(())
}
