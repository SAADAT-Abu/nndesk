//! MttVDD 数量生命周期、跨进程锁、零闪屏复用、重排重绑与事务回滚外部回归测试。
//!
//! 使用可注入假 PnP/显示枚举/CCD 与临时 XML/锁/恢复日志路径，绝不接触真实驱动或宿主显示。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, MttVddCcdPort, MttVddCountOutcome,
    MttVddDisplayEnumeratorPort, MttVddIdleOutcome, MttVddOpError, MttVddPnpDevice, MttVddPnpPort,
    MttVddPnpState, MttVddPool, MttVddPoolConfig, VirtualDisplayDriverKind,
    VirtualDisplayMountMode, parse_mtt_vdd_settings_count, patch_mtt_vdd_settings_xml_with_mode,
    read_mtt_vdd_settings_xml, reconcile_mtt_output_names, render_mtt_vdd_settings_xml,
    write_mtt_vdd_settings_xml,
};

type TestResult = Result<(), Box<dyn Error>>;

#[cfg(windows)]
fn set_file_readonly(path: &Path, readonly: bool) -> TestResult {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, SetFileAttributesW,
        },
        core::PCWSTR,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let attrs = if readonly {
        FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), attrs) }?;
    Ok(())
}

#[cfg(not(windows))]
fn set_file_readonly(path: &Path, readonly: bool) -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(if readonly { 0o444 } else { 0o644 });
    fs::set_permissions(path, perms)?;
    Ok(())
}

const DISPLAY1: &str = r"\\.\DISPLAY1";
const DISPLAY2: &str = r"\\.\DISPLAY2";
const DISPLAY3: &str = r"\\.\DISPLAY3";
const DISPLAY4: &str = r"\\.\DISPLAY4";
const DISPLAY5: &str = r"\\.\DISPLAY5";

const TEMPLATE_WITH_COMMENT: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<!-- mttvdd test template keep -->\n\
<vdd_settings>\n\
  <monitors>\n\
    <count>0</count>\n\
  </monitors>\n\
  <gpu>\n\
    <friendlyname>Test GPU</friendlyname>\n\
  </gpu>\n\
  <options>\n\
    <CustomEdid>true</CustomEdid>\n\
  </options>\n\
</vdd_settings>\n";

fn physical_adapter(name: &str, active: bool) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: name.to_owned(),
        device_string: "Test Physical GPU".to_owned(),
        device_id: r"PCI\VEN_10DE&DEV_0000".to_owned(),
        active,
        primary: active,
        mirroring_driver: false,
        detected_virtual_driver: None,
    }
}

fn mtt_adapter(name: &str, active: bool) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: name.to_owned(),
        device_string: "Virtual Display Driver (MttVDD)".to_owned(),
        device_id: r"Root\MttVDD\0000".to_owned(),
        active,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
    }
}

fn mode_candidate(width: u32, height: u32, refresh_hz: u16) -> DisplayModeCandidate {
    DisplayModeCandidate {
        width,
        height,
        refresh_hz,
        bits_per_pel: 32,
    }
}

struct FakeState {
    xml_path: PathBuf,
    pnp: Mutex<MttVddPnpState>,
    physical: Mutex<Vec<DisplayAdapterInfo>>,
    mtt: Mutex<Vec<DisplayAdapterInfo>>,
    supported: Mutex<HashMap<String, Vec<DisplayModeCandidate>>>,
    enable_script: Mutex<VecDeque<Vec<String>>>,
    events: Mutex<Vec<String>>,
    fail_enable: AtomicBool,
    fail_disable: AtomicBool,
    fail_activate: AtomicBool,
    fail_detach: AtomicBool,
    fail_detach_on: Mutex<Option<String>>,
    fail_enumerate_after_activate: AtomicBool,
    activated_since_enumerate: AtomicBool,
}

impl FakeState {
    fn new(
        xml_path: PathBuf,
        pnp: MttVddPnpState,
        physical: Vec<DisplayAdapterInfo>,
        mtt: Vec<DisplayAdapterInfo>,
    ) -> Arc<Self> {
        Arc::new(Self {
            xml_path,
            pnp: Mutex::new(pnp),
            physical: Mutex::new(physical),
            mtt: Mutex::new(mtt),
            supported: Mutex::new(HashMap::new()),
            enable_script: Mutex::new(VecDeque::new()),
            events: Mutex::new(Vec::new()),
            fail_enable: AtomicBool::new(false),
            fail_disable: AtomicBool::new(false),
            fail_activate: AtomicBool::new(false),
            fail_detach: AtomicBool::new(false),
            fail_detach_on: Mutex::new(None),
            fail_enumerate_after_activate: AtomicBool::new(false),
            activated_since_enumerate: AtomicBool::new(false),
        })
    }

    fn adapters(&self) -> Vec<DisplayAdapterInfo> {
        let mut adapters = self.physical.lock().unwrap().clone();
        adapters.extend(self.mtt.lock().unwrap().clone());
        adapters
    }

    fn push_enable_script(&self, names: &[&str]) {
        self.enable_script
            .lock()
            .unwrap()
            .push_back(names.iter().map(|name| (*name).to_owned()).collect());
    }

    fn set_modes(&self, device: &str, modes: &[(u32, u32, u16)]) {
        self.supported.lock().unwrap().insert(
            device.to_owned(),
            modes
                .iter()
                .map(|(width, height, refresh)| mode_candidate(*width, *height, *refresh))
                .collect(),
        );
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn pnp_state(&self) -> MttVddPnpState {
        *self.pnp.lock().unwrap()
    }

    fn set_fail_detach_on(&self, device: Option<&str>) {
        *self.fail_detach_on.lock().unwrap() = device.map(str::to_owned);
    }
}

struct FakePnp(Arc<FakeState>);

impl MttVddPnpPort for FakePnp {
    fn enumerate_devices(&self) -> Result<Vec<MttVddPnpDevice>, MttVddOpError> {
        let state = self.0.pnp_state();
        if state == MttVddPnpState::Missing {
            return Ok(Vec::new());
        }
        Ok(vec![MttVddPnpDevice {
            hardware_id: r"Root\MttVDD".to_owned(),
            state,
        }])
    }

    fn query_state(&self, hardware_id: &str) -> Result<MttVddPnpState, MttVddOpError> {
        if hardware_id.eq_ignore_ascii_case(r"Root\MttVDD") {
            Ok(self.0.pnp_state())
        } else {
            Err(MttVddOpError::PnpFailed(format!(
                "未知硬件 ID：{hardware_id}"
            )))
        }
    }

    fn set_enabled(&self, hardware_id: &str, enabled: bool) -> Result<(), MttVddOpError> {
        if !hardware_id.eq_ignore_ascii_case(r"Root\MttVDD") {
            return Err(MttVddOpError::PnpFailed(format!(
                "未知硬件 ID：{hardware_id}"
            )));
        }
        if enabled {
            self.0.events.lock().unwrap().push("pnp:enable".to_owned());
            if self.0.fail_enable.load(Ordering::SeqCst) {
                return Err(MttVddOpError::PnpFailed("模拟 PnP 启用失败".to_owned()));
            }
            let names = match self.0.enable_script.lock().unwrap().pop_front() {
                Some(script) => script,
                None => {
                    let count = read_mtt_vdd_settings_xml(&self.0.xml_path)
                        .ok()
                        .flatten()
                        .and_then(|xml| parse_mtt_vdd_settings_count(&xml).ok())
                        .unwrap_or(0);
                    (0..count)
                        .map(|index| format!(r"\\.\DISPLAY{}", index + 2))
                        .collect()
                }
            };
            {
                let mut mtt = self.0.mtt.lock().unwrap();
                mtt.clear();
                for name in names {
                    mtt.push(mtt_adapter(&name, false));
                }
            }
            *self.0.pnp.lock().unwrap() = MttVddPnpState::Enabled;
            Ok(())
        } else {
            self.0.events.lock().unwrap().push("pnp:disable".to_owned());
            if self.0.fail_disable.load(Ordering::SeqCst) {
                return Err(MttVddOpError::PnpFailed("模拟 PnP 停用失败".to_owned()));
            }
            self.0.mtt.lock().unwrap().clear();
            *self.0.pnp.lock().unwrap() = MttVddPnpState::Disabled;
            Ok(())
        }
    }
}

struct FakeDisplays(Arc<FakeState>);

impl MttVddDisplayEnumeratorPort for FakeDisplays {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        if self.0.fail_enumerate_after_activate.load(Ordering::SeqCst)
            && self
                .0
                .activated_since_enumerate
                .swap(false, Ordering::SeqCst)
        {
            return Err(MttVddOpError::IoFailure(
                "模拟激活后枚举显示适配器失败".to_owned(),
            ));
        }
        Ok(self.0.adapters())
    }

    fn supported_modes(
        &self,
        device_name: &str,
    ) -> Result<Vec<DisplayModeCandidate>, MttVddOpError> {
        if let Some(modes) = self.0.supported.lock().unwrap().get(device_name) {
            return Ok(modes.clone());
        }
        Ok(vec![
            mode_candidate(1920, 1080, 60),
            mode_candidate(2560, 1440, 60),
        ])
    }
}

struct FakeCcd(Arc<FakeState>);

impl MttVddCcdPort for FakeCcd {
    fn activate(
        &self,
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u16,
        _mode: VirtualDisplayMountMode,
    ) -> Result<(), MttVddOpError> {
        self.0.events.lock().unwrap().push(format!(
            "ccd:activate:{device_name}:{width}x{height}@{refresh_hz}"
        ));
        if self.0.fail_activate.load(Ordering::SeqCst) {
            return Err(MttVddOpError::PnpFailed("模拟 CCD 激活失败".to_owned()));
        }
        let mut mtt = self.0.mtt.lock().unwrap();
        let Some(adapter) = mtt
            .iter_mut()
            .find(|adapter| adapter.device_name.eq_ignore_ascii_case(device_name))
        else {
            return Err(MttVddOpError::PnpFailed(format!(
                "模拟 CCD 目标输出不存在：{device_name}"
            )));
        };
        adapter.active = true;
        self.0
            .activated_since_enumerate
            .store(true, Ordering::SeqCst);
        Ok(())
    }

    fn detach(&self, device_name: &str) -> Result<(), MttVddOpError> {
        self.0
            .events
            .lock()
            .unwrap()
            .push(format!("ccd:detach:{device_name}"));
        let targeted_failure = self
            .0
            .fail_detach_on
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|target| target.eq_ignore_ascii_case(device_name));
        if self.0.fail_detach.load(Ordering::SeqCst) || targeted_failure {
            return Err(MttVddOpError::PnpFailed("模拟 CCD 分离失败".to_owned()));
        }
        let mut mtt = self.0.mtt.lock().unwrap();
        if let Some(adapter) = mtt
            .iter_mut()
            .find(|adapter| adapter.device_name.eq_ignore_ascii_case(device_name))
        {
            adapter.active = false;
        }
        Ok(())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    xml_path: PathBuf,
    lock_path: PathBuf,
    recovery_path: PathBuf,
    state: Arc<FakeState>,
    pool: Arc<MttVddPool>,
}

impl Fixture {
    fn new(
        xml: Option<&str>,
        pnp: MttVddPnpState,
        physical: Vec<DisplayAdapterInfo>,
        mtt: Vec<DisplayAdapterInfo>,
    ) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let xml_path = dir.path().join("vdd_settings.xml");
        let lock_path = dir.path().join("mttvdd.lock");
        let recovery_path = dir.path().join("mttvdd.recovery.json");
        if let Some(xml) = xml {
            fs::write(&xml_path, xml)?;
        }
        let state = FakeState::new(xml_path.clone(), pnp, physical, mtt);
        let config = MttVddPoolConfig::new(&xml_path)
            .with_lock_path(&lock_path)
            .with_wait_timeout(Duration::from_millis(150))
            .with_poll_interval(Duration::from_millis(5));
        let pool = Arc::new(MttVddPool::new(
            config,
            Arc::new(FakePnp(state.clone())),
            Arc::new(FakeDisplays(state.clone())),
            Arc::new(FakeCcd(state.clone())),
        ));
        Ok(Self {
            _dir: dir,
            xml_path,
            lock_path,
            recovery_path,
            state,
            pool,
        })
    }

    fn second_pool(&self) -> Arc<MttVddPool> {
        let config = MttVddPoolConfig::new(&self.xml_path)
            .with_lock_path(&self.lock_path)
            .with_wait_timeout(Duration::from_millis(150))
            .with_poll_interval(Duration::from_millis(5));
        Arc::new(MttVddPool::new(
            config,
            Arc::new(FakePnp(self.state.clone())),
            Arc::new(FakeDisplays(self.state.clone())),
            Arc::new(FakeCcd(self.state.clone())),
        ))
    }

    fn xml(&self) -> String {
        fs::read_to_string(&self.xml_path).unwrap_or_default()
    }
}

#[test]
fn lifecycle_0_to_1_1_to_2_2_to_1_1_to_0_physical() -> TestResult {
    let fixture = Fixture::new(
        Some(TEMPLATE_WITH_COMMENT),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    fixture.state.push_enable_script(&[DISPLAY2]);
    fixture.state.push_enable_script(&[DISPLAY3, DISPLAY4]);
    fixture.state.push_enable_script(&[DISPLAY5]);

    // 0 -> 1：写入 count=1，启用 PnP，激活唯一新输出，降级共享锁。
    let first = fixture.pool.attach_display(
        1,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    )?;
    assert_eq!(first.applied_count, 1);
    assert_eq!(first.activated_device.as_deref(), Some(DISPLAY2));
    assert!(!first.reused);
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(fixture.xml().contains("<!-- mttvdd test template keep -->"));
    assert!(fixture.xml().contains("<CustomEdid>true</CustomEdid>"));
    assert!(fixture.second_pool().other_process_active()?);

    // 1 -> 2：独占事务重启 PnP；旧槽位 DISPLAY2 重排重绑到 DISPLAY3，新槽位用 DISPLAY4。
    let second = fixture.pool.attach_display(
        2,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[DISPLAY2.to_owned()],
    )?;
    assert_eq!(second.applied_count, 2);
    assert_eq!(second.activated_device.as_deref(), Some(DISPLAY4));
    assert_eq!(
        second.rebound,
        vec![(DISPLAY2.to_owned(), DISPLAY3.to_owned())]
    );
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 2);
    let after_scale: Vec<String> = fixture
        .state
        .events()
        .into_iter()
        .filter(|event| event.starts_with("pnp:"))
        .collect();
    assert_eq!(after_scale, vec!["pnp:enable", "pnp:disable", "pnp:enable"]);

    // 2 -> 1：先分离目标屏，再在独占锁下重启并重绑剩余槽位 DISPLAY3 -> DISPLAY5。
    let third = fixture.pool.detach_display(
        1,
        None,
        &[DISPLAY3.to_owned(), DISPLAY4.to_owned()],
        Some(DISPLAY4),
    )?;
    assert_eq!(third.applied_count, 1);
    assert_eq!(third.activated_device, None);
    assert_eq!(
        third.rebound,
        vec![(DISPLAY3.to_owned(), DISPLAY5.to_owned())]
    );
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    let events = fixture.state.events();
    let detach_display4 = events
        .iter()
        .position(|event| event == "ccd:detach:\\\\.\\DISPLAY4")
        .expect("应 CCD 分离 DISPLAY4");
    let last_disable = events
        .iter()
        .rposition(|event| event == "pnp:disable")
        .expect("数量变化应重启 PnP");
    assert!(detach_display4 < last_disable, "CCD 分离必须先于 PnP 重启");

    // 1 -> 0：物理屏仍活跃，末屏回收成功停用驱动并写 count=0，释放全部锁。
    let fourth = fixture
        .pool
        .detach_display(0, None, &[DISPLAY5.to_owned()], Some(DISPLAY5))?;
    assert_eq!(fourth.applied_count, 0);
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 0);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!fixture.pool.other_process_active()?);
    assert!(fixture.xml().contains("<!-- mttvdd test template keep -->"));
    let events = fixture.state.events();
    let detach_display5 = events
        .iter()
        .position(|event| event == "ccd:detach:\\\\.\\DISPLAY5")
        .expect("应 CCD 分离 DISPLAY5");
    let final_disable = events
        .iter()
        .rposition(|event| event == "pnp:disable")
        .expect("应停用 PnP");
    assert!(detach_display5 < final_disable);
    Ok(())
}

#[test]
fn exact_mode_reuse_avoids_xml_and_pnp_restart() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, false)],
    )?;
    fixture.state.set_modes(DISPLAY2, &[(1920, 1080, 60)]);

    let outcome = fixture
        .pool
        .reuse_existing_output((1920, 1080, 60), VirtualDisplayMountMode::Extended, &[])?
        .expect("唯一未使用且精确支持模式的输出应复用");
    assert_eq!(
        outcome,
        MttVddCountOutcome {
            applied_count: 1,
            activated_device: Some(DISPLAY2.to_owned()),
            reused: true,
            rebound: Vec::new(),
            outputs: vec![DISPLAY2.to_owned()],
        }
    );
    assert_eq!(fixture.xml(), xml, "复用路径不得改写 XML");
    assert!(
        fixture
            .state
            .events()
            .iter()
            .all(|event| !event.starts_with("pnp:")),
        "复用路径不得触发 PnP 启停/重启"
    );
    assert_eq!(
        fixture.state.events(),
        vec!["ccd:activate:\\\\.\\DISPLAY2:1920x1080@60"]
    );
    assert!(fixture.second_pool().other_process_active()?);

    // 另一实例在活动租约被占用时不能复用同一输出，必须显式 Busy（序列化跨进程认领）。
    let second = fixture.second_pool();
    match second.reuse_existing_output((1920, 1080, 60), VirtualDisplayMountMode::Extended, &[]) {
        Err(MttVddOpError::Busy(_)) => {}
        other => panic!("活动租约占用时复用必须 Busy，实际：{other:?}"),
    }

    // count=2 时若 XML 已为 2 且仅剩一个未使用精确模式输出，扩容同样零闪屏复用。
    let xml_two = render_mtt_vdd_settings_xml(2, None, None);
    let scale_fixture = Fixture::new(
        Some(&xml_two),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, true), mtt_adapter(DISPLAY3, false)],
    )?;
    scale_fixture.state.set_modes(DISPLAY3, &[(2560, 1440, 60)]);
    let scaled = scale_fixture.pool.attach_display(
        2,
        None,
        Some((2560, 1440, 60)),
        VirtualDisplayMountMode::Extended,
        &[DISPLAY2.to_owned()],
    )?;
    assert!(scaled.reused);
    assert_eq!(scaled.activated_device.as_deref(), Some(DISPLAY3));
    assert_eq!(scale_fixture.xml(), xml_two);
    assert!(
        scale_fixture
            .state
            .events()
            .iter()
            .all(|event| !event.starts_with("pnp:"))
    );

    // 请求模式不被支持时不得错误复用。
    let unsupported_fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, false)],
    )?;
    unsupported_fixture
        .state
        .set_modes(DISPLAY2, &[(1280, 720, 60)]);
    assert_eq!(
        unsupported_fixture.pool.reuse_existing_output(
            (1920, 1080, 60),
            VirtualDisplayMountMode::Extended,
            &[]
        )?,
        None
    );
    Ok(())
}

#[test]
fn shared_locks_allow_concurrent_shared_and_block_exclusive_mutations() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, false)],
    )?;

    // 进程 A 复用显示并持有独占活动租约。
    let pool_a = fixture.second_pool();
    let reused = pool_a
        .reuse_existing_output((1920, 1080, 60), VirtualDisplayMountMode::Extended, &[])?
        .expect("应复用 DISPLAY2");
    assert_eq!(reused.activated_device.as_deref(), Some(DISPLAY2));
    assert!(!pool_a.other_process_active()?);
    let pool_b = fixture.second_pool();
    assert!(pool_b.other_process_active()?);

    // 进程 B 复用/附加/末屏回收都必须显式 Busy，且 Busy 前不得执行任何 CCD 分离或 PnP 操作。
    match pool_b.reuse_existing_output((1920, 1080, 60), VirtualDisplayMountMode::Extended, &[]) {
        Err(MttVddOpError::Busy(_)) => {}
        other => panic!("活动租约占用时复用必须 Busy，实际：{other:?}"),
    }
    match pool_b.attach_display(
        2,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::Busy(_)) => {}
        other => panic!("共享锁被占用时独占事务必须 Busy，实际：{other:?}"),
    }
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);

    // 末屏归零也要独占锁：B 必须 Busy，驱动与 XML 保持完整。
    let events_before = fixture.state.events();
    match pool_b.detach_display(0, None, &[DISPLAY2.to_owned()], Some(DISPLAY2)) {
        Err(MttVddOpError::Busy(_)) => {}
        other => panic!("活动租约被占用时末屏回收必须 Busy，实际：{other:?}"),
    }
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert_eq!(
        fixture.state.events(),
        events_before,
        "Busy 路径不得执行 CCD 分离或 PnP 启停"
    );

    // 模拟进程 A 退出（drop 即内核释放锁），B 现在可以回收末屏并停用驱动。
    drop(pool_a);
    assert!(!fixture.pool.other_process_active()?);
    let outcome = pool_b.detach_display(0, None, &[DISPLAY2.to_owned()], Some(DISPLAY2))?;
    assert_eq!(outcome.applied_count, 0);
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 0);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    Ok(())
}

#[test]
fn headless_detach_and_idle_reclaim_keep_driver_alive_count_one() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        Vec::new(),
        vec![mtt_adapter(DISPLAY2, true)],
    )?;

    // 仅剩 MttVDD 活跃屏时，目标末屏分离必须拒绝停用并保持 count=1/PnP Enabled。
    match fixture
        .pool
        .detach_display(0, None, &[DISPLAY2.to_owned()], Some(DISPLAY2))
    {
        Err(MttVddOpError::WouldBlackout(_)) => {}
        other => panic!("无头末屏回收必须 WouldBlackout，实际：{other:?}"),
    }
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(
        fixture
            .state
            .events()
            .iter()
            .all(|event| !event.starts_with("pnp:")),
        "防黑屏拒绝路径不得触发 PnP 启停"
    );
    assert!(
        fixture
            .state
            .events()
            .iter()
            .all(|event| !event.starts_with("ccd:detach")),
        "防黑屏拒绝必须在任何 CCD 分离之前返回"
    );
    assert!(fixture.second_pool().other_process_active()?);

    // 空闲回收路径同样保持驱动存活，并转为 KeptAliveHeadless。
    let idle_fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        Vec::new(),
        vec![mtt_adapter(DISPLAY2, true)],
    )?;
    assert_eq!(
        idle_fixture.pool.reclaim_idle()?,
        MttVddIdleOutcome::KeptAliveHeadless
    );
    assert_eq!(parse_mtt_vdd_settings_count(&idle_fixture.xml())?, 1);
    assert_eq!(idle_fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(idle_fixture.second_pool().other_process_active()?);
    Ok(())
}

/// Root\MttVDD 已处于 Disabled/Missing 时，无头 detach_display(0) 必须先识别非启用态并干净收敛：
/// 不得误报 WouldBlackout，也不得把既有空闲 XML `<count>0</count>` 改写为 1，亦不得触碰 CCD/PnP。
#[test]
fn headless_detach_zero_when_mtt_already_disabled_converges_without_blackout() -> TestResult {
    let xml_zero = render_mtt_vdd_settings_xml(0, None, None);
    for state in [MttVddPnpState::Disabled, MttVddPnpState::Missing] {
        let fixture = Fixture::new(
            Some(&xml_zero),
            state,
            Vec::new(),
            vec![mtt_adapter(DISPLAY2, false)],
        )?;
        let outcome = fixture.pool.detach_display(0, None, &[], Some(DISPLAY2))?;
        assert_eq!(outcome.applied_count, 0);
        assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 0);
        assert_eq!(fixture.state.pnp_state(), state);
        assert!(!fixture.recovery_path.exists());
        assert!(!fixture.pool.other_process_active()?);
        let events = fixture.state.events();
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("pnp:") && !event.starts_with("ccd:")),
            "非启用态收敛不得触碰 PnP 或 CCD：{events:?}"
        );
    }
    Ok(())
}

#[test]
fn pnp_enable_failure_rolls_back_without_journal() -> TestResult {
    let fixture = Fixture::new(
        Some(TEMPLATE_WITH_COMMENT),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    fixture.state.fail_enable.store(true, Ordering::SeqCst);

    match fixture.pool.attach_display(
        1,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::PnpFailed(_)) => {}
        other => panic!("PnP 启用失败必须返回 PnpFailed，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), TEMPLATE_WITH_COMMENT);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!fixture.recovery_path.exists(), "成功回滚应清理恢复日志");
    assert!(!fixture.pool.other_process_active()?);
    Ok(())
}

#[test]
fn wait_timeout_rolls_back_and_preserves_original_config() -> TestResult {
    let template = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&template),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, true)],
    )?;
    fixture.state.push_enable_script(&[]);
    match fixture.pool.attach_display(
        2,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[DISPLAY2.to_owned(), DISPLAY3.to_owned()],
    ) {
        Err(MttVddOpError::Timeout(_)) => {}
        other => panic!("启用后无输出必须返回 Timeout，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), template, "回滚后 XML 必须恢复原始字节");
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(!fixture.recovery_path.exists());
    assert!(!fixture.pool.other_process_active()?);
    Ok(())
}

#[test]
fn ccd_activation_failure_rolls_back_pnp_and_xml() -> TestResult {
    let fixture = Fixture::new(
        Some(TEMPLATE_WITH_COMMENT),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    fixture.state.push_enable_script(&[DISPLAY2]);
    fixture.state.fail_activate.store(true, Ordering::SeqCst);
    match fixture.pool.attach_display(
        1,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::PnpFailed(_)) => {}
        other => panic!("CCD 激活失败必须显式返回错误，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), TEMPLATE_WITH_COMMENT);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!fixture.recovery_path.exists());
    let events = fixture.state.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("pnp:"))
            .cloned()
            .collect::<Vec<_>>(),
        vec!["pnp:enable", "pnp:disable"],
        "回滚必须把 PnP 恢复到原先 Disabled"
    );
    Ok(())
}

#[test]
fn rollback_pnp_failure_preserves_record_until_recover_pending() -> TestResult {
    let fixture = Fixture::new(
        Some(TEMPLATE_WITH_COMMENT),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    fixture.state.push_enable_script(&[DISPLAY2]);
    fixture.state.fail_activate.store(true, Ordering::SeqCst);
    fixture.state.fail_disable.store(true, Ordering::SeqCst);

    match fixture.pool.attach_display(
        1,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::RollbackPending(_)) => {}
        other => panic!("回滚 PnP 停用失败必须 RollbackPending，实际：{other:?}"),
    }
    assert!(fixture.recovery_path.exists(), "回滚失败必须保留恢复日志");
    assert!(
        fixture.pool.pending_recovery().is_some(),
        "RollbackPending 后不得清空池内待恢复记录"
    );
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 0);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(!fixture.pool.other_process_active()?);

    // 清除故障后 recover_pending 精确还原 XML/PnP 并清理记录。
    fixture.state.fail_disable.store(false, Ordering::SeqCst);
    assert!(fixture.pool.recover_pending()?);
    assert_eq!(fixture.xml(), TEMPLATE_WITH_COMMENT);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!fixture.recovery_path.exists());
    assert!(!fixture.pool.recover_pending()?);
    Ok(())
}

#[test]
fn reuse_post_activation_enumeration_failure_keeps_owner_lease() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, false)],
    )?;
    fixture.state.set_modes(DISPLAY2, &[(1920, 1080, 60)]);
    fixture
        .state
        .fail_enumerate_after_activate
        .store(true, Ordering::SeqCst);
    match fixture.pool.reuse_existing_output(
        (1920, 1080, 60),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::IoFailure(_)) => {}
        other => panic!("激活后枚举失败必须显式返回错误，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), xml);
    assert!(
        fixture
            .state
            .events()
            .iter()
            .all(|event| !event.starts_with("pnp:"))
    );
    assert!(
        fixture.second_pool().other_process_active()?,
        "CCD 激活成功后即使枚举失败也必须保留活动租约保护显示"
    );
    Ok(())
}

#[test]
fn lock_io_failure_during_active_lease_returns_explicit_error_and_keeps_protection() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, false)],
    )?;
    fixture.state.set_modes(DISPLAY2, &[(1920, 1080, 60)]);
    fixture
        .pool
        .reuse_existing_output((1920, 1080, 60), VirtualDisplayMountMode::Extended, &[])?
        .expect("应复用 DISPLAY2");
    let events_before = fixture.state.events();

    set_file_readonly(&fixture.lock_path, true)?;
    // 非 Windows 平台使用独立 `.lock.gate` 文件串行化事务，必须同时置只读才能真实制造锁 I/O 失败。
    #[cfg(not(windows))]
    let gate_path = fixture.lock_path.with_extension("lock.gate");
    #[cfg(not(windows))]
    set_file_readonly(&gate_path, true)?;
    let result = fixture
        .pool
        .detach_display(0, None, &[DISPLAY2.to_owned()], Some(DISPLAY2));
    set_file_readonly(&fixture.lock_path, false)?;
    #[cfg(not(windows))]
    set_file_readonly(&gate_path, false)?;

    match result {
        Err(MttVddOpError::ElevationRequired(_)) | Err(MttVddOpError::IoFailure(_)) => {}
        Err(MttVddOpError::Busy(_)) => {
            panic!("锁 I/O 失败不得被静默归类为普通 Busy")
        }
        other => panic!("锁 I/O 失败必须显式报错，实际：{other:?}"),
    }
    assert_eq!(fixture.state.events(), events_before);
    assert_eq!(parse_mtt_vdd_settings_count(&fixture.xml())?, 1);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(
        fixture.second_pool().other_process_active()?,
        "事务进入失败不得丢弃已持有的活动租约"
    );
    Ok(())
}

#[test]
fn recovery_journal_supports_near_1mib_xml_and_patch_over_limit_is_rejected() -> TestResult {
    let padding = "x\n".repeat(500_000);
    let big_template = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<vdd_settings>\n  <monitors>\n    <count>0</count>\n  </monitors>\n  <!--{padding}-->\n  <resolutions>\n    <resolution>\n      <width>1920</width>\n      <height>1080</height>\n      <refresh_rate>60</refresh_rate>\n    </resolution>\n  </resolutions>\n</vdd_settings>\n"
    );
    assert!(big_template.len() < 1024 * 1024);
    let fixture = Fixture::new(
        Some(&big_template),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    fixture.state.push_enable_script(&[DISPLAY2]);
    fixture.state.fail_activate.store(true, Ordering::SeqCst);
    fixture.state.fail_disable.store(true, Ordering::SeqCst);
    match fixture.pool.attach_display(
        1,
        None,
        Some((1920, 1080, 60)),
        VirtualDisplayMountMode::Extended,
        &[],
    ) {
        Err(MttVddOpError::RollbackPending(_)) => {}
        other => panic!("回滚失败必须 RollbackPending，实际：{other:?}"),
    }
    assert!(fixture.recovery_path.exists());
    assert!(
        fixture.pool.pending_recovery().is_some(),
        "RollbackPending 后无论是否保留活动租约都必须保留待恢复记录"
    );
    assert!(
        fs::metadata(&fixture.recovery_path)?.len() > 1024 * 1024,
        "内嵌近 1 MiB XML 的恢复日志 JSON 必然超过旧 1 MiB XML 读取上限"
    );
    fixture.state.fail_disable.store(false, Ordering::SeqCst);
    assert!(fixture.pool.recover_pending()?);
    assert_eq!(fixture.xml(), big_template);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!fixture.recovery_path.exists());

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("vdd_settings.xml");
    let head = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<vdd_settings>\n  <monitors>\n    <count>1</count>\n  </monitors>\n  <resolutions>\n    <resolution>\n      <width>1920</width>\n      <height>1080</height>\n      <refresh_rate>60</refresh_rate>\n    </resolution>\n  </resolutions>\n  <!--";
    let tail = "-->\n</vdd_settings>\n";
    let target_len = 1024 * 1024 - 40;
    let near = format!(
        "{head}{}{tail}",
        "x".repeat(target_len - head.len() - tail.len())
    );
    assert_eq!(near.len(), target_len);
    fs::write(&path, &near)?;
    assert!(patch_mtt_vdd_settings_xml_with_mode(&near, 1, Some((1728, 1080, 120))).is_err());
    match write_mtt_vdd_settings_xml(&path, 1, None, Some((1728, 1080, 120))) {
        Err(MttVddOpError::IoFailure(_)) => {}
        other => panic!("补丁超过 1 MiB 必须显式拒绝，实际：{other:?}"),
    }
    assert_eq!(fs::read_to_string(&path)?, near);
    Ok(())
}

#[test]
fn reconcile_names_exact_positional_mapping_and_attach_rejects_zero() -> TestResult {
    assert_eq!(
        reconcile_mtt_output_names(
            &[
                r"\\.\DISPLAY2".to_owned(),
                r"\\.\DISPLAY3".to_owned(),
                r"\\.\DISPLAY4".to_owned()
            ],
            &[
                r"\\.\DISPLAY3".to_owned(),
                r"\\.\DISPLAY2".to_owned(),
                r"\\.\DISPLAY4".to_owned()
            ]
        ),
        vec![
            (r"\\.\DISPLAY2".to_owned(), r"\\.\DISPLAY3".to_owned()),
            (r"\\.\DISPLAY3".to_owned(), r"\\.\DISPLAY2".to_owned()),
        ]
    );
    let fixture = Fixture::new(
        Some(TEMPLATE_WITH_COMMENT),
        MttVddPnpState::Disabled,
        vec![physical_adapter(DISPLAY1, true)],
        Vec::new(),
    )?;
    match fixture
        .pool
        .attach_display(0, None, None, VirtualDisplayMountMode::Extended, &[])
    {
        Err(MttVddOpError::IoFailure(_)) => {}
        other => panic!("目标屏数 0 不得写 XML 启用驱动，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), TEMPLATE_WITH_COMMENT);
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Disabled);
    assert!(!Path::new(&fixture.lock_path).exists() || !fixture.pool.other_process_active()?);
    Ok(())
}

/// 回归锁死：恢复日志写入失败必须在任何 CCD 分离之前中止，绝不能让屏幕已分离却无日志可回滚。
#[test]
fn journal_write_failure_aborts_before_any_ccd_detach() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(1, None, None);
    for use_idle_reclaim in [false, true] {
        let fixture = Fixture::new(
            Some(&xml),
            MttVddPnpState::Enabled,
            vec![physical_adapter(DISPLAY1, true)],
            vec![mtt_adapter(DISPLAY2, true)],
        )?;
        // 用目录占据恢复日志路径，迫使原子落盘在触碰 CCD 之前失败。
        fs::create_dir_all(&fixture.recovery_path)?;
        let result = if use_idle_reclaim {
            fixture
                .pool
                .reclaim_idle()
                .map(|_| MttVddIdleOutcome::Disabled)
        } else {
            fixture
                .pool
                .detach_display(0, None, &[DISPLAY2.to_owned()], Some(DISPLAY2))
                .map(|outcome| {
                    if outcome.applied_count == 0 {
                        MttVddIdleOutcome::Disabled
                    } else {
                        MttVddIdleOutcome::AlreadyIdle
                    }
                })
        };
        assert!(result.is_err(), "恢复日志写入失败必须显式返回错误");
        assert!(
            fixture
                .state
                .events()
                .iter()
                .all(|event| !event.starts_with("ccd:detach")),
            "恢复日志落盘失败前绝不得执行 CCD 分离：{:?}",
            fixture.state.events()
        );
        assert_eq!(fixture.xml(), xml, "未分离显示时 XML 必须保持原样");
        assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    }
    Ok(())
}

/// 回归锁死：循环分离中途失败必须触发快照回滚（恢复 XML/PnP 并清理日志），不得直接 abort 丢弃现场。
#[test]
fn mid_loop_detach_failure_rolls_back_snapshot_and_cleans_journal() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(2, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, true), mtt_adapter(DISPLAY3, true)],
    )?;
    fixture.state.set_fail_detach_on(Some(DISPLAY3));

    match fixture.pool.reclaim_idle() {
        Err(MttVddOpError::PnpFailed(reason)) if reason.contains("模拟 CCD 分离失败") => {}
        other => panic!("mid-loop 分离失败必须返回原始 PnP 错误，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), xml, "回滚必须恢复操作前 XML 字节");
    assert_eq!(fixture.state.pnp_state(), MttVddPnpState::Enabled);
    assert!(
        !fixture.recovery_path.exists(),
        "成功回滚必须清理恢复日志，不得遗留悬空事务记录"
    );
    assert!(fixture.pool.pending_recovery().is_none());
    let events = fixture.state.events();
    let first_detach = events
        .iter()
        .position(|event| event == "ccd:detach:\\\\.\\DISPLAY2")
        .expect("应已分离第一个输出");
    let failed_detach = events
        .iter()
        .position(|event| event == "ccd:detach:\\\\.\\DISPLAY3")
        .expect("应尝试分离第二个输出");
    let rollback_restart = events
        .iter()
        .rposition(|event| event == "pnp:enable")
        .expect("失败回滚必须重启 PnP 恢复快照");
    assert!(first_detach < failed_detach);
    assert!(
        failed_detach < rollback_restart,
        "回滚必须发生在分离失败之后：{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "pnp:disable"),
        "启用态快照回滚必须通过停用再启用恢复原显示配置"
    );
    Ok(())
}

/// 回归锁死：非末屏单路分离失败同样必须走 fail_and_rollback 而不是 tx.abort，保留恢复日志语义。
#[test]
fn targeted_detach_failure_rolls_back_journal_and_preserves_snapshot() -> TestResult {
    let xml = render_mtt_vdd_settings_xml(2, None, None);
    let fixture = Fixture::new(
        Some(&xml),
        MttVddPnpState::Enabled,
        vec![physical_adapter(DISPLAY1, true)],
        vec![mtt_adapter(DISPLAY2, true), mtt_adapter(DISPLAY3, true)],
    )?;
    fixture.state.set_fail_detach_on(Some(DISPLAY2));

    match fixture.pool.detach_display(
        1,
        None,
        &[DISPLAY2.to_owned(), DISPLAY3.to_owned()],
        Some(DISPLAY2),
    ) {
        Err(MttVddOpError::PnpFailed(reason)) if reason.contains("模拟 CCD 分离失败") => {}
        other => panic!("目标分离失败必须返回原始错误，实际：{other:?}"),
    }
    assert_eq!(fixture.xml(), xml);
    assert!(!fixture.recovery_path.exists());
    assert!(fixture.pool.pending_recovery().is_none());
    let events = fixture.state.events();
    assert!(
        events.iter().any(|event| event == "pnp:enable"),
        "目标分离失败回滚必须重启 PnP 还原显示：{events:?}"
    );
    Ok(())
}
