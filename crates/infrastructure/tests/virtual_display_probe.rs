//! 虚拟显示器（超级屏）拓扑安全管理集成测试：验证驱动分类（GameViewer/Parsec/IddSample/Oray/SudoMaker）、
//! 只读宿主探测、分辨率刷新率匹配、物理拓扑快照保存与幂等 `restore_all` 回滚（绝不改动宿主机真实屏幕配置）。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    IddDriverProtocol, InfraError, OnlineIddInterfaces, PluggedIddSlot, SystemVirtualDisplayPort,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayMountMode,
    classify_virtual_driver, compute_primary_switch_shifts, evaluate_virtual_display_capability,
    pick_plugged_virtual_adapter, probe_from_adapters, select_best_display_mode,
    virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟支持物理拓扑快照与驱动激活的零副作用后端，用于验证完整超级屏生命周期而不改动宿主机屏幕。
#[derive(Default)]
struct MockTopologyDriverBackend {
    next_id: Mutex<u16>,
    snapshot_calls: Mutex<usize>,
    mount_snapshot: Option<DisplayTopologySnapshot>,
    claimed: Mutex<Vec<Vec<String>>>,
    destroyed_devices: Mutex<Vec<String>>,
    fail_on_create: bool,
    fail_on_enumerate: bool,
    fail_on_restore_topology: bool,
    fail_destroy_ids: Vec<u16>,
    headless: bool,
    virtual_display2_active: bool,
    virtual_device_name: Option<&'static str>,
    destroyed: Mutex<Vec<u16>>,
    created_screens: Mutex<Vec<(u16, String)>>,
    restored_snapshots: Mutex<Vec<DisplayTopologySnapshot>>,
    preserved_devices: Mutex<Vec<String>>,
}

impl MockTopologyDriverBackend {
    /// 返回固定的双屏物理基线拓扑快照，便于精确断言还原。
    fn sample_physical_snapshot() -> DisplayTopologySnapshot {
        DisplayTopologySnapshot {
            entries: vec![
                DisplayTopologyEntry {
                    device_name: "\\\\.\\DISPLAY1".to_owned(),
                    device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                    device_id: "PCI\\VEN_10DE".to_owned(),
                    active: true,
                    primary: true,
                    position_x: 0,
                    position_y: 0,
                    width: 2560,
                    height: 1440,
                    refresh_hz: 144,
                    bits_per_pel: 32,
                    detected_virtual_driver: None,
                },
                DisplayTopologyEntry {
                    device_name: "\\\\.\\DISPLAY2".to_owned(),
                    device_string: "SudoMaker Virtual Display Driver".to_owned(),
                    device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                    active: false,
                    primary: false,
                    position_x: 0,
                    position_y: 0,
                    width: 0,
                    height: 0,
                    refresh_hz: 0,
                    bits_per_pel: 0,
                    detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
                },
            ],
        }
    }
}

impl VirtualDisplayDriverBackend for MockTopologyDriverBackend {
    /// 新屏到达与旧屏在线状态分开控制，确保枚举失败或旧屏离线时不会伪造已知设备。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        if self.fail_on_enumerate {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟适配器枚举失败".to_owned(),
            });
        }
        let mut list = vec![
            DisplayAdapterInfo {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: "PCI\\VEN_10DE".to_owned(),
                active: true,
                primary: true,
                mirroring_driver: false,
                detected_virtual_driver: None,
            },
            DisplayAdapterInfo {
                device_name: self
                    .virtual_device_name
                    .unwrap_or(r"\\.\DISPLAY2")
                    .to_owned(),
                device_string: "SudoMaker Virtual Display Driver".to_owned(),
                device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                active: self.virtual_display2_active,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ];
        if self.virtual_display2_active || self.mount_snapshot.is_some() {
            list.push(DisplayAdapterInfo {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "SudoMaker Virtual Display Driver".to_owned(),
                device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                active: true,
                primary: false,
                mirroring_driver: false,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            });
        }
        Ok(list)
    }

    /// 保留插屏前的拓扑，令新设备仅在驱动插屏后参与候选筛选，同时记录满槽时是否发生探测。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        *self.snapshot_calls.lock().unwrap() += 1;
        if let Some(snapshot) = &self.mount_snapshot {
            return Ok(snapshot.clone());
        }
        let mut snapshot = Self::sample_physical_snapshot();
        // 真实驱动插屏后会把新屏枚举为在线虚拟屏；模拟后端也必须表达这一点，
        // 否则防窥核验无法区分“目标未到达”和“假后端不枚举”。
        let created = self
            .created_screens
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        for (_, device_name) in created {
            if let Some(entry) = snapshot
                .entries
                .iter_mut()
                .find(|entry| entry.device_name.eq_ignore_ascii_case(&device_name))
            {
                entry.active = true;
                entry.width = 1920;
                entry.height = 1080;
                entry.detected_virtual_driver = Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
            } else {
                snapshot.entries.push(DisplayTopologyEntry {
                    device_name,
                    device_string: "SudoMaker Virtual Display Driver".to_owned(),
                    device_id: "ROOT\\MTTVDD\\0000".to_owned(),
                    active: true,
                    primary: false,
                    position_x: 0,
                    position_y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    bits_per_pel: 32,
                    detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
                });
            }
        }
        if self.headless {
            snapshot.entries.clear();
        }
        Ok(snapshot)
    }

    /// 模拟后端与真实驱动一致：刚创建/借用的虚拟屏可被实时拓扑确认。
    fn topology_reports_virtual_displays(&self) -> bool {
        true
    }

    /// 同时核对点屏时交给 CCD 的保留清单，避免只检查驱动未拔屏而遗漏虚拟路径被分离。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd: Option<&nndesk_infrastructure::CcdActiveTopologySnapshot>,
        preserved: &[String],
    ) -> Result<(), InfraError> {
        *self.preserved_devices.lock().unwrap() = preserved.to_vec();
        self.restore_topology_snapshot(snapshot)
    }

    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        let mut guard = self
            .restored_snapshots
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        guard.push(snapshot.clone());
        if self.fail_on_restore_topology {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟拓扑快照还原失败（例如历史主屏已拔出）".to_owned(),
            });
        }
        Ok(())
    }

    /// 保留实际传入的槽位与模式，避免默认零号槽掩盖非零槽位的分配错误。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        if self.fail_on_create {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟未安装或未插入虚拟显示器驱动".to_owned(),
            });
        }
        let mut guard = self
            .next_id
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        *guard += 1;
        let id = *guard;
        let device = format!("\\\\.\\DISPLAY{}", id + 1);
        if let Ok(mut created) = self.created_screens.lock() {
            created.push((id, device.clone()));
        }
        Ok(VirtualDisplayHandle::with_slot_mode(
            id, spec.slot, spec.mode, device,
        ))
    }

    /// 复用生产筛选逻辑，让同驱动旧屏排在新屏之前，遗漏排除名单就会选回旧设备。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        self.claimed.lock().unwrap().push(claimed_devices.to_vec());
        if self.mount_snapshot.is_none() {
            return Ok((self.create_virtual_display(spec)?, None));
        }
        let protocol = IddDriverProtocol::MttVdd;
        let adapter = pick_plugged_virtual_adapter(
            &self.enumerate_adapters()?,
            |adapter| adapter.active,
            claimed_devices,
            Some(protocol.stable_id()),
            false,
        )
        .ok_or_else(|| InfraError::VirtualDisplay {
            reason: "未找到未认领的同驱动设备".to_owned(),
        })?;
        let handle = VirtualDisplayHandle::with_slot_mode(
            u16::from(slot) + 1,
            slot,
            spec.mode,
            format!("slot={slot};device={}", adapter.device_name),
        );
        let record = PluggedIddSlot {
            slot,
            protocol,
            driver_index: u16::from(slot),
            device_name: adapter.device_name,
            mode,
        };
        Ok((handle, Some(record)))
    }

    /// 同时记录真实设备名，避免仅凭可复用的显示编号误判卸载目标。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        if self.fail_destroy_ids.contains(&handle.display_id) {
            return Err(InfraError::VirtualDisplay {
                reason: format!("模拟卸载 display_id={} 失败", handle.display_id),
            });
        }
        let mut guard = self
            .destroyed
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "锁中毒".to_owned(),
            })?;
        guard.push(handle.display_id);
        if let Ok(mut created) = self.created_screens.lock() {
            created.retain(|(id, _)| *id != handle.display_id);
        }
        if let Some(device) = handle.device_name() {
            self.destroyed_devices
                .lock()
                .unwrap()
                .push(device.to_owned());
        }
        Ok(())
    }
}

/// 验证常见虚拟显示器驱动名称与硬件 ID 识别规则（GameViewer/Parsec/IddSample/Oray/SudoMaker/NNDesk），不误报物理显卡。
#[test]
fn virtual_display_classifier_identifies_known_drivers() {
    assert_eq!(
        classify_virtual_driver("NVIDIA GeForce RTX 5080", "PCI\\VEN_10DE"),
        None
    );
    assert_eq!(
        classify_virtual_driver("AMD Radeon(TM) Graphics", "PCI\\VEN_1002"),
        None
    );
    assert_eq!(
        classify_virtual_driver("GameViewer Virtual Display Adapter", "ROOT\\GAMEVIEWER"),
        Some(VirtualDisplayDriverKind::GameViewerVdd)
    );
    assert_eq!(
        classify_virtual_driver("IddSampleDriver Device", "ROOT\\DISPLAY\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("MttVDD Virtual Display", "ROOT\\MTTVDD\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("SudoMaker Virtual Display", "ROOT\\SUDOMAKER"),
        Some(VirtualDisplayDriverKind::SudoVda)
    );
    assert_eq!(
        classify_virtual_driver("SudoVDA Virtual Display Adapter", "ROOT\\SUDOVDA\\0000"),
        Some(VirtualDisplayDriverKind::SudoVda)
    );
    assert_eq!(
        classify_virtual_driver("Parsec Virtual Display Adapter", "ROOT\\PARSEC"),
        Some(VirtualDisplayDriverKind::ParsecVdd)
    );
    assert_eq!(
        classify_virtual_driver("OrayIddDriver Device", "ROOT\\ORAY"),
        Some(VirtualDisplayDriverKind::OrayVdd)
    );
    assert_eq!(
        classify_virtual_driver("NNDesk Virtual Display", "ROOT\\NNDESK_IDD"),
        Some(VirtualDisplayDriverKind::NndeskIdd)
    );
    assert_eq!(
        classify_virtual_driver("spacedesk Graphics Adapter", "ROOT\\SPACEDESK"),
        Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay)
    );
}

/// 验证分辨率与刷新率最佳候选模式匹配算法优先精确命中、其次匹配同分辨率最接近刷新率。
#[test]
fn virtual_display_mode_matcher_selects_best_resolution_and_refresh() {
    let modes = vec![
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
    ];

    assert_eq!(
        select_best_display_mode(&modes, 2560, 1440, 120),
        Some(modes[2])
    );
    assert_eq!(
        select_best_display_mode(&modes, 2560, 1440, 144),
        Some(modes[2])
    );
    assert_eq!(
        select_best_display_mode(&modes, 1920, 1080, 60),
        Some(modes[0])
    );
    assert_eq!(select_best_display_mode(&[], 1920, 1080, 60), None);
}

/// 验证只读探测与快照采集在真实宿主机上安全无副作用，且无驱动失败路径绝不假成功。
#[test]
fn readonly_host_probe_and_fail_closed_when_driver_missing() -> TestResult {
    let real_port = SystemVirtualDisplayPort::new();
    let report = real_port.probe()?;
    let snapshot = real_port.capture_topology_snapshot()?;
    assert_eq!(
        probe_from_adapters(&report.adapters).adapters.len(),
        report.adapters.len()
    );
    assert_eq!(snapshot.entries.len(), report.adapters.len());
    // 无活跃虚拟屏时紧急全量还原严格幂等且不触发任何宿主显示变更。
    real_port.restore_all()?;

    // 模拟无驱动失败场景：返回清晰 Media 错误且不遗留基线或活跃句柄。
    let missing_backend = Arc::new(MockTopologyDriverBackend {
        fail_on_create: true,
        ..Default::default()
    });
    let fail_port = SystemVirtualDisplayPort::with_backend(missing_backend);
    let err = fail_port
        .create_or_activate(VirtualDisplaySpec {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
            ..Default::default()
        })
        .err()
        .ok_or("驱动缺失时严禁返回假成功")?;
    assert!(matches!(err, AppError::Media(_)));
    assert!(fail_port.active_handles()?.is_empty());
    assert!(fail_port.saved_baseline_snapshot()?.is_none());
    Ok(())
}

/// 验证非法分辨率或刷新率规格在触达驱动前即被拒绝。
#[test]
fn virtual_display_rejects_out_of_range_spec() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend);

    let bad_resolution = VirtualDisplaySpec {
        width: 320,
        height: 240,
        refresh_hz: 60,
        make_primary: false,
        ..Default::default()
    };
    assert!(matches!(
        port.create_or_activate(bad_resolution),
        Err(AppError::InvalidState(_))
    ));

    let bad_refresh = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 500,
        make_primary: false,
        ..Default::default()
    };
    assert!(matches!(
        port.create_or_activate(bad_refresh),
        Err(AppError::InvalidState(_))
    ));
    Ok(())
}

/// 只有可核验的离线设备才允许清账，未知令牌不得影响后续精确还原与全量幂等清理。
#[test]
fn virtual_display_saves_baseline_and_restores_topology_idempotently() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    let spec = VirtualDisplaySpec {
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        make_primary: true,
        ..Default::default()
    };
    let h1 = port.create_or_activate(spec)?;
    let h2 = port.create_or_activate(spec)?;
    assert_eq!(port.active_handles()?.len(), 2);

    let baseline = port
        .saved_baseline_snapshot()?
        .ok_or("首次激活后必须保留物理拓扑基线快照")?;
    assert_eq!(baseline.primary_physical_device(), Some("\\\\.\\DISPLAY1"));
    assert_eq!(baseline.right_most_active_edge(), 2560);

    let unknown = VirtualDisplayHandle::new(999, "unknown");
    assert!(matches!(
        port.restore_physical_topology(&unknown),
        Err(AppError::InvalidState(_))
    ));

    // 移除第一个虚拟屏时仍有第二个在活跃，暂不清空基线。
    port.restore_physical_topology(&h1)?;
    assert_eq!(port.active_handles()?, vec![h2.clone()]);
    assert!(port.saved_baseline_snapshot()?.is_some());

    // 紧急全量还原应卸载剩余虚拟屏并按基线快照恢复原物理主屏，且二次调用幂等。
    port.restore_all()?;
    assert!(port.active_handles()?.is_empty());
    assert!(port.saved_baseline_snapshot()?.is_none());
    port.restore_all()?;

    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![h1.display_id, h2.display_id]);

    let restored = backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0], baseline);
    Ok(())
}

/// 验证即使个别虚拟屏卸载失败，`restore_all` 仍强制尝试恢复物理拓扑基线以防物理主屏黑屏。
#[test]
fn virtual_display_restore_all_still_restores_baseline_on_partial_destroy_failure() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_destroy_ids: vec![1],
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let spec = VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        make_primary: true,
        ..Default::default()
    };
    let _h1 = port.create_or_activate(spec)?;
    let _h2 = port.create_or_activate(spec)?;

    let err = port
        .restore_all()
        .err()
        .ok_or("句柄 1 卸载失败时必须向上报告错误")?;
    assert!(matches!(err, AppError::Media(_)));
    // 句柄 2 仍被成功卸载，且物理拓扑基线快照仍被执行了恢复。
    assert_eq!(port.active_handles()?.len(), 1);
    let restored = backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    Ok(())
}

/// 验证跨进程崩溃恢复：Worker 激活虚拟屏后未经 `restore_all` 意外终止，新监管器实例共享状态文件调用 `restore_all()` 可完整卸载并恢复物理基线。
#[test]
fn virtual_display_cross_process_crash_recovery_via_persisted_state() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());

    // 1. 模拟子 `--worker` 进程激活虚拟屏后强杀退出（不调用 restore_all）。
    let worker_backend = Arc::new(MockTopologyDriverBackend::default());
    let worker_handle = {
        let worker_port = SystemVirtualDisplayPort::with_backend_and_state_file(
            worker_backend,
            state_path.clone(),
        );
        let handle = worker_port.create_or_activate(VirtualDisplaySpec {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            make_primary: true,
            ..Default::default()
        })?;
        assert!(state_path.exists());
        handle
    };

    // 2. 模拟父 Session 0 监管器（空内存态）检测到 Worker 崩溃，读取同一状态文件执行 `restore_all()`。
    let supervisor_backend = Arc::new(MockTopologyDriverBackend::default());
    let supervisor_port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::clone(&supervisor_backend) as Arc<dyn VirtualDisplayDriverBackend>,
        state_path.clone(),
    );
    assert!(supervisor_port.active_handles()?.is_empty());
    supervisor_port.restore_all()?;

    assert!(!state_path.exists());
    let destroyed = supervisor_backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![worker_handle.display_id]);

    let restored = supervisor_backend
        .restored_snapshots
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0],
        MockTopologyDriverBackend::sample_physical_snapshot()
    );

    // 3. 再次调用 `restore_all()` 保持严格幂等，不重复调用驱动。
    supervisor_port.restore_all()?;
    assert_eq!(
        supervisor_backend
            .destroyed
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .len(),
        1
    );
    Ok(())
}

/// 本进程挂载但不带驱动记录的屏同样是自有绑定：恢复文件被外部删除后，全量恢复仍必须回收它，
/// 不能把它当成可丢弃的恢复缓存而遗留一个无人管理的虚拟屏。
#[test]
fn restore_all_keeps_unpersisted_self_binding_without_record() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let handle = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    assert!(path.exists());
    std::fs::remove_file(&path)?;
    port.restore_all()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![handle.display_id]);
    assert!(port.active_handles()?.is_empty());
    assert!(!path.exists());
    Ok(())
}

/// 防窥专用屏没有 IDD 记录时同样是本进程绑定：恢复文件被外部删除后，退出防窥仍须实际拆屏，
/// 不能因为不在 in_process_slots 而静默丢掉句柄与记录。
#[test]
fn privacy_release_cleans_unpersisted_self_binding_after_state_loss() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert!(path.exists());
    std::fs::remove_file(&path)?;
    port.release_privacy_takeover()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![private.display_id]);
    assert!(port.active_handles()?.is_empty());
    assert!(!path.exists());
    Ok(())
}

/// 加载失败不能把空内存当作已清理的依据，恢复文件修复后同一端口应能准确重试一次。
#[test]
fn restore_all_preserves_unreadable_recovery_state_until_retry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let worker =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let handle = worker.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    drop(worker);
    let original = std::fs::read(&path)?;
    let truncated = &original[..original.len() / 2];
    std::fs::write(&path, truncated)?;

    let recovery =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    for _ in 0..2 {
        assert!(recovery.restore_all().is_err());
        assert_eq!(std::fs::read(&path)?, truncated);
    }
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());

    std::fs::write(&path, original)?;
    recovery.restore_all()?;
    recovery.restore_all()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![handle.display_id]);
    assert_eq!(backend.restored_snapshots.lock().unwrap().len(), 1);
    assert!(!path.exists());
    Ok(())
}

/// 防窥接管后若恢复文件损坏，关机清理仍需尝试点亮物理屏，同时保留未核验的槽位及原文件。
#[test]
fn unreadable_state_does_not_block_live_physical_recovery() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let handle = port.acquire_privacy_takeover(1920, 1080, 60)?;
    let original = std::fs::read(&path)?;
    let truncated = &original[..original.len() / 2];
    std::fs::write(&path, truncated)?;

    assert!(port.restore_all().is_err());
    assert_eq!(
        *backend.restored_snapshots.lock().unwrap(),
        vec![MockTopologyDriverBackend::sample_physical_snapshot()]
    );
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert_eq!(port.active_handles()?, vec![handle.clone()]);
    assert_eq!(port.privacy_takeover_ref_count()?, 1);
    assert_eq!(std::fs::read(&path)?, truncated);

    std::fs::write(&path, original)?;
    port.restore_all()?;
    assert_eq!(*backend.destroyed.lock().unwrap(), vec![handle.display_id]);
    assert_eq!(port.privacy_takeover_ref_count()?, 0);
    assert!(!path.exists());
    Ok(())
}

/// 读盘与物理屏恢复同时失败时要报告两项原因，保留手动屏与专用屏，避免丢失故障线索。
#[test]
fn live_recovery_preserves_manual_displays_and_reports_both_failures() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_on_restore_topology: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), path.clone());
    let manual = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let private = port.acquire_privacy_takeover(1920, 1080, 60)?;
    std::fs::write(&path, b"{")?;
    let error = port
        .restore_all()
        .expect_err("两项失败均须报告")
        .to_string();
    assert!(error.contains("Failed to parse the state file"));
    assert!(error.contains("模拟拓扑快照还原失败"));
    assert_eq!(
        *backend.preserved_devices.lock().unwrap(),
        vec![
            manual.device_name().unwrap(),
            private.device_name().unwrap()
        ]
    );
    assert_eq!(port.active_handles()?, vec![manual, private]);
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&path)?, b"{");
    Ok(())
}

/// 验证设为主屏时的坐标平移算法：消除新主屏 `(0, 0)` 与原主屏/负坐标副屏的重叠并保留相对排布。
#[test]
fn primary_switch_shifts_existing_active_displays_without_overlap() {
    let single = MockTopologyDriverBackend::sample_physical_snapshot();
    assert_eq!(
        compute_primary_switch_shifts(&single, "\\\\.\\DISPLAY2", 1920),
        vec![("\\\\.\\DISPLAY1".to_owned(), 1920, 0)]
    );

    let multi_with_negative = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "Left Monitor".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: false,
                position_x: -1920,
                position_y: 120,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "Primary Monitor".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: false,
                primary: false,
                position_x: 0,
                position_y: 0,
                width: 0,
                height: 0,
                refresh_hz: 0,
                bits_per_pel: 0,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ],
    };
    let shifts = compute_primary_switch_shifts(&multi_with_negative, "\\\\.\\DISPLAY3", 3840);
    assert_eq!(
        shifts,
        vec![
            ("\\\\.\\DISPLAY1".to_owned(), 3840, 120),
            ("\\\\.\\DISPLAY2".to_owned(), 5760, 0),
        ]
    );

    // 若现有活跃显示器均已位于新主屏右侧，则无需额外平移。
    let already_right = DisplayTopologySnapshot {
        entries: vec![DisplayTopologyEntry {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            device_string: "Right Monitor".to_owned(),
            device_id: "PCI\\1".to_owned(),
            active: true,
            primary: false,
            position_x: 4000,
            position_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
            detected_virtual_driver: None,
        }],
    };
    assert!(compute_primary_switch_shifts(&already_right, "\\\\.\\DISPLAY2", 1920).is_empty());
}

/// 真实故障回归：磁盘残留“空 `active_handles` + 孤立过期 `baseline_snapshot`”毒丸文件时，
/// `restore_all()` 必须零副作用直接清除该过期文件（绝不触碰宿主机显示），`create_or_activate()` 也不得复用该过期基线。
#[test]
fn virtual_display_purges_orphaned_baseline_without_touching_host_display() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());

    let stale_json = r#"{
  "schema_version": 1,
  "active_handles": [],
  "baseline_snapshot": {
    "entries": [
      {
        "device_name": "\\\\.\\DISPLAY10",
        "device_string": "GameViewer Virtual Display Adapter",
        "device_id": "Root\\GameViewerIddDriver",
        "active": true,
        "primary": true,
        "position_x": 0,
        "position_y": 0,
        "width": 3840,
        "height": 2160,
        "refresh_hz": 144,
        "bits_per_pel": 32,
        "detected_virtual_driver": "GameViewerVdd"
      }
    ]
  }
}"#;
    std::fs::write(&state_path, stale_json)?;

    // 1. 启动/退出触发 restore_all()：不得回放孤立过期快照，并立即删除毒丸文件。
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::clone(&backend) as Arc<dyn VirtualDisplayDriverBackend>,
        state_path.clone(),
    );
    port.restore_all()?;
    assert!(
        !state_path.exists(),
        "孤立无句柄的过期状态文件必须在 restore_all 后立即删除"
    );
    assert!(
        backend
            .restored_snapshots
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .is_empty(),
        "无托管虚拟屏句柄时严禁调用 restore_topology_snapshot 覆写用户桌面"
    );

    // 2. 若在激活新虚拟屏前磁盘存在孤立过期状态文件，不得将其合并为新会话基线，必须采集实时物理基线。
    std::fs::write(&state_path, stale_json)?;
    let _handle = port.create_or_activate(VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        make_primary: false,
        ..Default::default()
    })?;
    let saved = port
        .saved_baseline_snapshot()?
        .ok_or("激活后应保存实时物理基线")?;
    assert_eq!(
        saved,
        MockTopologyDriverBackend::sample_physical_snapshot(),
        "绝不能把孤立旧快照污染为新会话的物理基线"
    );
    Ok(())
}

/// 验证当拓扑快照还原失败但全部 `active_handles` 均已回收时，本次向上报错不吞错，
/// 同时强制清空 `baseline_snapshot` 并删除磁盘文件，杜绝每次启停反复触发死循环。
#[test]
fn virtual_display_restore_all_clears_baseline_after_handles_drained_on_topology_error()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());
    let backend = Arc::new(MockTopologyDriverBackend {
        fail_on_restore_topology: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::clone(&backend) as Arc<dyn VirtualDisplayDriverBackend>,
        state_path.clone(),
    );

    let _h1 = port.create_or_activate(VirtualDisplaySpec {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        make_primary: true,
        ..Default::default()
    })?;
    assert!(state_path.exists());

    // 首次 restore_all：拓扑还原报错但句柄销毁成功 -> 向上报错，同时清除基线与状态文件。
    let err = port
        .restore_all()
        .err()
        .ok_or("拓扑还原失败时本次调用必须向上暴露错误")?;
    assert!(matches!(err, AppError::Media(_)));
    assert!(port.active_handles()?.is_empty());
    assert!(port.saved_baseline_snapshot()?.is_none());
    assert!(
        !state_path.exists(),
        "所有句柄清空后必须删除持久化文件，禁止残留空句柄+过期快照形成死循环"
    );

    // 二次 restore_all：严格幂等零操作，不再反复调用拓扑还原。
    port.restore_all()?;
    assert_eq!(
        backend
            .restored_snapshots
            .lock()
            .map_err(|_| "mock lock poisoned")?
            .len(),
        1
    );
    Ok(())
}

/// 根因回归：卸载驱动后磁盘即使残留 `vdd_settings.xml`，只要在线管道与 PnP 接口均离线且无可用虚拟显示适配器，
/// `evaluate_virtual_display_capability` 必须返回 `false`（杜绝能力误报）；一旦 SudoVDA 或 MttVDD 真实在线则返回 `true`。
#[test]
fn virtual_display_capability_never_false_positives_on_stale_xml_without_online_interface()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let stale_xml = dir.path().join("vdd_settings.xml");
    std::fs::write(
        &stale_xml,
        "<vdd_settings><monitors><count>1</count></monitors></vdd_settings>",
    )?;
    assert!(stale_xml.exists());

    let physical_only = vec![DisplayAdapterInfo {
        device_name: "\\\\.\\DISPLAY1".to_owned(),
        device_string: "NVIDIA GeForce RTX 5080".to_owned(),
        device_id: "PCI\\VEN_10DE".to_owned(),
        active: true,
        primary: true,
        mirroring_driver: false,
        detected_virtual_driver: None,
    }];

    // 无任何在线管道/PnP 接口且仅有物理显卡时，必须判定为 false
    let offline = OnlineIddInterfaces::default();
    assert!(!offline.has_any_connectable());
    assert!(!evaluate_virtual_display_capability(
        offline,
        &physical_only,
        |adapter| adapter.active
    ));

    // SudoVDA PnP 设备接口单独在线（尚未接入 SudoVDA IOCTL 插屏握手）时绝不能误报可握手或可用
    let sudo_online = OnlineIddInterfaces {
        sudo_vda_online: true,
        ..Default::default()
    };
    assert!(!sudo_online.has_any_connectable());
    assert_eq!(sudo_online.primary_driver_label(), None);
    assert!(!evaluate_virtual_display_capability(
        sudo_online,
        &physical_only,
        |adapter| adapter.active
    ));

    // SudoVDA 已作为可用 GDI 显示适配器挂载时，由 rank_usable_virtual_adapters 承接并判定为 true
    let with_mounted_sudo = vec![
        physical_only[0].clone(),
        DisplayAdapterInfo {
            device_name: "\\\\.\\DISPLAY2".to_owned(),
            device_string: "SudoVDA Virtual Display Adapter".to_owned(),
            device_id: "ROOT\\SUDOVDA\\0000".to_owned(),
            active: true,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: Some(VirtualDisplayDriverKind::SudoVda),
        },
    ];
    assert!(evaluate_virtual_display_capability(
        sudo_online,
        &with_mounted_sudo,
        |adapter| adapter.active
    ));

    // MttVDD 管道触发 ERROR_ACCESS_DENIED 且无其他可握手接口时，绝不能误报可握手或可用
    let mtt_denied = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        mtt_vdd_pipe_access_denied: true,
        ..Default::default()
    };
    assert!(!mtt_denied.has_any_connectable());
    assert_eq!(mtt_denied.primary_driver_label(), None);
    assert!(!evaluate_virtual_display_capability(
        mtt_denied,
        &physical_only,
        |adapter| adapter.active
    ));

    // MttVDD 管道被拒但存在在线 Parsec VDD 时，由 Parsec 承接并判定为可握手
    let mtt_denied_parsec_ok = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        mtt_vdd_pipe_access_denied: true,
        parsec_vdd_online: true,
        ..Default::default()
    };
    assert!(mtt_denied_parsec_ok.has_any_connectable());
    assert_eq!(
        mtt_denied_parsec_ok.primary_driver_label(),
        Some("Parsec Virtual Display Adapter")
    );
    assert!(evaluate_virtual_display_capability(
        mtt_denied_parsec_ok,
        &physical_only,
        |adapter| adapter.active
    ));

    // MttVDD 真实命名管道在线且未被拒绝访问时应判定为 true
    let mtt_online = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        ..Default::default()
    };
    assert!(mtt_online.has_any_connectable());
    assert_eq!(
        mtt_online.primary_driver_label(),
        Some("Virtual Display Driver (MttVDD)")
    );
    assert!(evaluate_virtual_display_capability(
        mtt_online,
        &physical_only,
        |adapter| adapter.active
    ));
    Ok(())
}

/// 孤儿清理不能替代会话释放，即使请求中的编号已变化，两个引用与延迟回收能力也必须保留。
#[test]
fn untracked_detach_preserves_active_headless_sessions() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        headless: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let handle = port
        .acquire_headless_session(1920, 1080, 60)?
        .ok_or("未创建无头屏")?;
    assert_eq!(
        port.acquire_headless_session(1920, 1080, 60)?,
        Some(handle.clone())
    );
    let result = port.detach_untracked_virtual_display(99, r"\\.\display2");
    assert_eq!(port.headless_session_ref_count()?, 2);
    assert_eq!(port.active_handles()?, vec![handle]);
    assert!(matches!(result, Err(AppError::InvalidState(_))));
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());
    assert_eq!(port.release_headless_session()?, None);
    let epoch = port.release_headless_session()?.ok_or("未生成回收令牌")?;
    assert!(port.reclaim_headless_if_idle(epoch, 0)?);
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 显式挂载不得覆盖无头屏的所有权，否则后续按名卸载会误以为该槽属于用户。
#[test]
fn occupied_headless_slot_cannot_be_reassigned() -> TestResult {
    use nndesk_infrastructure::VirtualDisplayMountMode;

    let backend = Arc::new(MockTopologyDriverBackend {
        headless: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let handle = port
        .acquire_headless_session(1920, 1080, 60)?
        .ok_or("无头主屏未创建")?;
    let spec = VirtualDisplaySpec::extend(0, 1920, 1080, 60);
    let result = port.attach_slot(0, spec, VirtualDisplayMountMode::Extended);
    assert_eq!(*backend.next_id.lock().unwrap(), 1);
    assert!(matches!(result, Err(AppError::Conflict(_))));
    assert_eq!(port.active_handles()?, vec![handle]);
    assert_eq!(port.headless_session_ref_count()?, 1);
    assert!(
        port.detach_untracked_virtual_display(1, r"\\.\DISPLAY2")
            .is_err()
    );
    Ok(())
}

/// 克隆端口并发指定相同槽位时只允许一次驱动挂载，释放后该槽可再次申请。
#[test]
fn cloned_ports_share_slot_ownership_during_mount() -> TestResult {
    use nndesk_infrastructure::VirtualDisplayMountMode;

    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let spec = VirtualDisplaySpec::extend(0, 1920, 1080, 60);
    let workers = [port.clone(), port.clone()].map(|worker| {
        let start = barrier.clone();
        std::thread::spawn(move || {
            start.wait();
            worker.attach_slot(0, spec, VirtualDisplayMountMode::Extended)
        })
    });
    let results = workers.map(|worker| worker.join().expect("挂载线程异常退出"));
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .any(|result| matches!(result, Err(AppError::Conflict(_))))
    );
    assert_eq!(*backend.next_id.lock().unwrap(), 1);
    port.detach_slot(0)?;
    port.attach_slot(0, spec, VirtualDisplayMountMode::Extended)?;
    assert_eq!(*backend.next_id.lock().unwrap(), 2);
    Ok(())
}

/// 防窥既可专用也可借用满槽时的手动屏，保护仅限接管目标，退出后手动屏仍可正常卸载。
#[test]
fn untracked_detach_preserves_dedicated_and_reused_privacy_displays() -> TestResult {
    for manual_count in [0, 3] {
        let backend = Arc::new(MockTopologyDriverBackend::default());
        let port = SystemVirtualDisplayPort::with_backend(backend.clone());
        for slot in 0..manual_count {
            port.create_or_activate(VirtualDisplaySpec::extend(slot, 1920, 1080, 60))?;
        }
        let handle = port.acquire_privacy_takeover(1920, 1080, 60)?;
        let device = handle.device_name().ok_or("无防窥设备名")?;
        assert!(matches!(
            port.detach_untracked_virtual_display(99, device),
            Err(AppError::InvalidState(_))
        ));
        assert_eq!(port.privacy_takeover_ref_count()?, 1);
        assert!(port.active_handles()?.contains(&handle));
        assert!(backend.destroyed.lock().unwrap().is_empty());
        if manual_count > 0 {
            port.detach_untracked_virtual_display(99, r"\\.\DISPLAY3")?;
        }
        port.release_privacy_takeover()?;
        if manual_count > 0 {
            port.detach_untracked_virtual_display(99, device)?;
        }
        assert!(!port.active_handles()?.contains(&handle));
    }
    Ok(())
}

/// 已持有原句柄的会话也必须尊重后续防窥借用，退出接管后同一请求应能重试成功。
#[test]
fn tracked_detach_respects_privacy_borrow_until_release() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    for slot in 0..3 {
        port.create_or_activate(VirtualDisplaySpec::extend(slot, 1920, 1080, 60))?;
    }
    let borrowed = port.acquire_privacy_takeover(1920, 1080, 60)?;
    assert!(matches!(
        port.restore_physical_topology(&borrowed),
        Err(AppError::InvalidState(_))
    ));
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(port.active_handles()?.contains(&borrowed));
    port.release_privacy_takeover()?;
    port.restore_physical_topology(&borrowed)?;
    assert!(!port.active_handles()?.contains(&borrowed));
    Ok(())
}

/// 两个卸载入口必须对同名物理屏、合成名和没有受管句柄的 CG 设备作出一致的保留决定。
#[test]
fn untracked_detach_rejects_ambiguous_device_identity() {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        virtual_device_name: Some("cgdisplay:virtual:65537"),
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    for device in [r"\\.\DISPLAY1", "unknown", "cgdisplay:virtual:65537"] {
        assert!(matches!(
            port.detach_untracked_virtual_display(1, device),
            Err(AppError::InvalidState(_))
        ));
    }
    assert!(backend.destroyed.lock().unwrap().is_empty());
}

/// 令牌失配时，同名在线、设备身份不明和编号复用都不能触发清账，原句柄必须可重试。
#[test]
fn unmatched_token_requires_confirmed_offline_device() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let active = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    for token in [
        r"slot=1;device=\\.\display2",
        r"device=\\.\DISPLAY3",
        r"device=\\.\DISPLAY1",
        "device=NNDesk Virtual Display #1",
        "slot=0",
        "",
    ] {
        let stale = VirtualDisplayHandle::new(active.display_id, token);
        assert!(
            matches!(
                port.restore_physical_topology(&stale),
                Err(AppError::InvalidState(_))
            ),
            "{token:?}"
        );
    }
    assert_eq!(port.active_handles()?, vec![active.clone()]);
    assert!(backend.destroyed.lock().unwrap().is_empty());
    assert!(backend.restored_snapshots.lock().unwrap().is_empty());
    port.restore_physical_topology(&active)?;
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 同一 CG 设备号的长短名称必须互认，枚举失败也不能像明确停用的适配器一样清账。
#[test]
fn unmatched_token_distinguishes_platform_alias_and_probe_failure_from_offline() {
    let mac = SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        virtual_device_name: Some("cgdisplay:virtual:65537"),
        ..Default::default()
    }));
    let alias = VirtualDisplayHandle::new(1, "slot=0;device=cgdisplay:65537");
    assert!(matches!(
        mac.restore_physical_topology(&alias),
        Err(AppError::InvalidState(_))
    ));

    let handle = VirtualDisplayHandle::new(1, r"slot=0;device=\\.\DISPLAY2");
    let unavailable = SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend {
        fail_on_enumerate: true,
        ..Default::default()
    }));
    assert!(matches!(
        unavailable.restore_physical_topology(&handle),
        Err(AppError::InvalidState(_))
    ));
    let offline =
        SystemVirtualDisplayPort::with_backend(Arc::new(MockTopologyDriverBackend::default()));
    assert!(matches!(
        offline.restore_physical_topology(&handle),
        Err(AppError::NotFound(_))
    ));
}

/// 回归锁死 `SystemVirtualDisplayPort` 严格按稳定 `token` 匹配卸载：
/// 1. 当活跃列表里 A 的旧 ID 为 1、B 重编号后也变成 1 时，按 B 的 token 卸载只销毁 B，A 必须完好保留；
/// 2. 携带有效但不存在的 token 即使 display_id 与 A 相同，也必须返回 `NotFound`，绝不误拆 A。
#[test]
fn system_virtual_display_port_matches_rebound_handle_by_token() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    let handle_a = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let handle_b = port.create_or_activate(VirtualDisplaySpec::extend(1, 2560, 1440, 60))?;
    assert_ne!(handle_a.token, handle_b.token);

    // 模拟 B 重编号后与 A 的旧 display_id 冲突（均等于 handle_a.display_id）
    let mut rebound_b = handle_b.clone();
    rebound_b.display_id = handle_a.display_id;

    // 携带不存在的有效 token 即使 display_id 撞上 A，也绝不能回退到数字 ID 误拆 A
    let unknown_same_id = VirtualDisplayHandle::with_slot_mode(
        handle_a.display_id,
        0,
        handle_a.mode,
        "slot=0;device=\\\\.\\DISPLAY999",
    );
    assert!(matches!(
        port.restore_physical_topology(&unknown_same_id),
        Err(AppError::NotFound(_))
    ));
    assert_eq!(port.active_handles()?.len(), 2);

    // 按 B 的稳定 token 卸载：必须只销毁 B，A 依然保留在 active_handles 中
    port.restore_physical_topology(&rebound_b)?;
    assert_eq!(port.active_handles()?, vec![handle_a.clone()]);
    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![handle_b.display_id]);
    Ok(())
}

/// 回归锁死 `SystemVirtualDisplayPort::detach_untracked_virtual_display` 的三项安全约束：
/// 1. 在线孤儿虚拟屏（`\\.\DISPLAY2`）按设备名精确卸载成功；
/// 2. 合成名或离线/不存在设备名必须返回 `NotFound`，绝不报「假成功」；
/// 3. 设备名未命中活跃句柄时绝不回退到可能复用的数字 `display_id` 误拆其他活跃句柄。
#[test]
fn system_virtual_display_port_detaches_untracked_virtual_display_by_device_name() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend {
        virtual_display2_active: true,
        ..Default::default()
    });
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    // 先创建一个已受管句柄（display_id = 1, token = mock-1），确保不同设备名但同 ID=1 绝不会误拆它
    let active_handle = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;

    // 合成名（含空白字符）无法核实底层设备身份，即使 display_id 撞上 active_handle 也必须返回 InvalidState，绝不假成功、绝不误拆
    assert!(matches!(
        port.detach_untracked_virtual_display(
            active_handle.display_id,
            "NNDesk Virtual Display #1"
        ),
        Err(AppError::InvalidState(_))
    ));
    // 合法设备名但已不在适配器列表中：已确认离线，返回 NotFound
    assert!(matches!(
        port.detach_untracked_virtual_display(active_handle.display_id, "\\\\.\\DISPLAY9"),
        Err(AppError::NotFound(_))
    ));
    assert_eq!(port.active_handles()?.len(), 1);

    // 真实在线孤儿虚拟屏 \\.\DISPLAY3（即使传入与 active_handle 相同的 display_id）仅走未登记设备分离，绝不误删 active_handle（\\.\DISPLAY2）
    port.detach_untracked_virtual_display(active_handle.display_id, "\\\\.\\DISPLAY3")?;
    assert_eq!(port.active_handles()?.len(), 1);
    let destroyed = backend
        .destroyed
        .lock()
        .map_err(|_| "mock lock poisoned")?
        .clone();
    assert_eq!(destroyed, vec![active_handle.display_id]);

    // 按 \\.\DISPLAY2 卸载时精确命中并移除 active_handle
    port.detach_untracked_virtual_display(99, "\\\\.\\DISPLAY2")?;
    assert!(port.active_handles()?.is_empty());
    Ok(())
}

/// 满槽必须在选槽阶段提示释放资源，不能进入拓扑探测或把内部产生的越界编号归咎于用户。
#[test]
fn full_slots_conflict_before_driver_and_reuse_released_slot() -> TestResult {
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());
    let spec = VirtualDisplaySpec::default();
    for slot in 0..3 {
        assert_eq!(port.create_or_activate(spec)?.slot, slot);
    }
    let snapshots = *backend.snapshot_calls.lock().unwrap();
    let error = port.create_or_activate(spec).unwrap_err();
    assert_eq!(*backend.next_id.lock().unwrap(), 3);
    assert!(
        matches!(&error, AppError::Conflict(reason) if reason.contains("slots are full")),
        "{error:?}"
    );
    assert_eq!(*backend.snapshot_calls.lock().unwrap(), snapshots);
    port.detach_slot(1)?;
    assert_eq!(port.create_or_activate(spec)?.slot, 1);
    assert_eq!(*backend.next_id.lock().unwrap(), 4);
    Ok(())
}

/// 冷启动时仅有持久化 IDD 记录也能占满全部槽位，拒绝新建时须保留原恢复依据。
#[test]
fn full_slots_from_persisted_idd_only_conflict_before_driver() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());
    let entries: Vec<_> = (0..3)
        .map(|slot| {
            serde_json::json!({
                "slot": slot,
                "protocol": "MttVdd",
                "driver_index": slot,
                "device_name": format!(r"\\.\DISPLAY{}", slot + 2),
                "mode": "Extended"
            })
        })
        .collect();
    let seeded = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "active_idd_slots": entries
    }))?;
    std::fs::write(&state_path, &seeded)?;
    let backend = Arc::new(MockTopologyDriverBackend::default());
    let port =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path.clone());
    let error = port
        .create_or_activate(VirtualDisplaySpec::default())
        .unwrap_err();
    assert_eq!(*backend.next_id.lock().unwrap(), 0);
    assert!(
        matches!(&error, AppError::Conflict(reason) if reason.contains("slots are full")),
        "{error:?}"
    );
    assert_eq!(*backend.snapshot_calls.lock().unwrap(), 0);
    assert_eq!(std::fs::read(&state_path)?, seeded);
    Ok(())
}

/// 模拟旧进程只留下驱动记录的恢复窗口，不预先补造应用层句柄。
fn persisted_idd_only() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "active_handles": [],
        "active_idd_slots": [
            {
                "slot": 0,
                "protocol": "MttVdd",
                "driver_index": 0,
                "device_name": "\\\\.\\DISPLAY2",
                "mode": "HeadlessPrimary"
            }
        ]
    })
}

/// 插屏前只有旧虚拟屏，插屏后才枚举到同驱动的新屏，避免把恢复记录直接当作在线证据。
fn idd_arrival_backend(physical_count: usize, old_online: bool) -> Arc<MockTopologyDriverBackend> {
    let mut snapshot = MockTopologyDriverBackend::sample_physical_snapshot();
    let old = &mut snapshot.entries[1];
    if old_online {
        old.active = true;
        old.width = 1920;
        old.height = 1080;
    }
    for index in 1..physical_count {
        let mut physical = snapshot.entries[0].clone();
        physical.primary = false;
        physical.device_name = format!(r"\\.\DISPLAY{}", index + 3);
        snapshot.entries.push(physical);
    }
    Arc::new(MockTopologyDriverBackend {
        mount_snapshot: Some(snapshot),
        virtual_display2_active: old_online,
        ..Default::default()
    })
}

/// 恢复基线早于旧屏上线，单屏卸载时还须核对拓扑计划，不能只凭驱动销毁目标判断旧屏安全。
#[test]
fn create_or_activate_skips_slot_occupied_only_in_persisted_idd_slots() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());
    let mut seeded = persisted_idd_only();
    seeded["baseline_snapshot"] =
        serde_json::to_value(MockTopologyDriverBackend::sample_physical_snapshot())?;
    std::fs::write(&state_path, serde_json::to_vec(&seeded)?)?;
    let backend = idd_arrival_backend(1, true);
    let port =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path.clone());
    let attached = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    assert_eq!(
        attached.slot, 1,
        "槽位 0 被持久化 active_idd_slots 占用时必须顺延分配到槽位 1，绝不报 Conflict"
    );

    assert_eq!(
        attached.device_name(),
        Some(r"\\.\DISPLAY3"),
        "驱动收到的排除名单为 {:?}",
        backend.claimed.lock().unwrap()
    );
    assert_eq!(backend.claimed.lock().unwrap()[0], [r"\\.\DISPLAY2"]);
    assert_eq!(port.active_handles()?, [attached]);
    port.detach_slot(1)?;
    assert_eq!(
        *backend.destroyed_devices.lock().unwrap(),
        [r"\\.\DISPLAY3"]
    );
    let mut live = backend.mount_snapshot.clone().unwrap();
    let mut new_display = live.entries[1].clone();
    new_display.device_name = r"\\.\DISPLAY3".to_owned();
    live.entries.push(new_display);
    let plan = nndesk_infrastructure::plan_topology_restore_preserving_virtuals(
        &backend.restored_snapshots.lock().unwrap()[0],
        &live,
        &backend.preserved_devices.lock().unwrap(),
    );
    let detached: Vec<_> = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            nndesk_infrastructure::TopologyRestoreOp::DetachVirtual { device_name } => {
                Some(device_name.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(detached, [r"\\.\DISPLAY3"]);
    assert!(port.active_handles()?.is_empty());
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&state_path)?)?;
    assert_eq!(disk["active_idd_slots"], seeded["active_idd_slots"]);
    assert_eq!(disk["active_handles"], seeded["active_handles"]);
    Ok(())
}

/// 四块物理屏时，只有实时拓扑确认的旧虚拟屏才占用第五个名额，离线记录仍保留设备名和槽位。
#[test]
fn persisted_idd_only_counts_toward_quota_when_live() -> TestResult {
    for online in [true, false] {
        let dir = tempfile::tempdir()?;
        let state_path = virtual_display_state_path(dir.path());
        std::fs::write(&state_path, serde_json::to_vec(&persisted_idd_only())?)?;
        let backend = idd_arrival_backend(4, online);
        let port =
            SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path);
        let result = port.create_or_activate(VirtualDisplaySpec::default());
        if online {
            assert!(
                matches!(result, Err(AppError::InvalidState(reason)) if reason.contains("total limit"))
            );
            assert!(backend.claimed.lock().unwrap().is_empty());
            assert!(port.active_handles()?.is_empty());
        } else {
            assert_eq!(result?.slot, 1);
            assert_eq!(backend.claimed.lock().unwrap()[0], [r"\\.\DISPLAY2"]);
        }
    }
    Ok(())
}

/// 同槽位句柄和驱动记录只占一份配额，设备名忽略大小写去重，未绑定的空白名称不得传给驱动。
#[test]
fn persisted_idd_claims_deduplicate_names_and_slots() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_path = virtual_display_state_path(dir.path());
    let mut seeded = persisted_idd_only();
    seeded["active_handles"] = serde_json::json!([VirtualDisplayHandle::new(1, r"\\.\display2")]);
    let mut pending = seeded["active_idd_slots"][0].clone();
    pending["slot"] = serde_json::json!(1);
    pending["driver_index"] = serde_json::json!(1);
    pending["device_name"] = serde_json::json!("  ");
    seeded["active_idd_slots"]
        .as_array_mut()
        .unwrap()
        .push(pending);
    std::fs::write(&state_path, serde_json::to_vec(&seeded)?)?;
    let backend = idd_arrival_backend(3, true);
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path);
    let attached = port.create_or_activate(VirtualDisplaySpec::default())?;
    assert_eq!(attached.slot, 2);
    assert_eq!(attached.device_name(), Some(r"\\.\DISPLAY3"));
    assert_eq!(backend.claimed.lock().unwrap()[0], [r"\\.\display2"]);
    Ok(())
}
