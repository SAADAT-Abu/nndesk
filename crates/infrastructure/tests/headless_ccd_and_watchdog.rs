//! Wave 5 无头虚拟屏引用计数、CCD 三级保底恢复、防窥防抢层/先点亮后锁屏与跨进程强杀状态看门狗回归测试。
//!
//! @author kongweiguang

mod headless_ccd_support;

use std::{
    collections::BTreeSet,
    env,
    error::Error,
    io::{BufRead, BufReader},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use headless_ccd_support::{OwnershipBackend, TieredApplier, mk_path, mk_route, mk_topo};
use nndesk_application::{
    AppError,
    ports::{
        media::{VirtualDisplayPort, VirtualDisplaySpec},
        system::HostPowerControlPort,
    },
};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayDriverKind};
use nndesk_infrastructure::*;

type TestResult = Result<(), Box<dyn Error>>;

/// 验证根因 ①：拦截 `modeInfoIdx == 0xFFFFFFFF` 与 `sourceId` 冲突、`QDC_ALL_PATHS` 候选过滤、保留用户扩展屏合并及三级保底恢复。
fn test_ccd_three_tier_restore() -> TestResult {
    let inv = CCD_MODE_IDX_INVALID;
    assert!(validate_ccd_paths_before_apply(&[mk_path(1, 0, 101, inv, inv)], 4).is_err());
    let dup = [mk_path(1, 0, 101, 0, 1), mk_path(1, 0, 102, 0, 2)];
    assert!(validate_ccd_paths_before_apply(&dup, 4).is_err());
    validate_ccd_paths_before_apply(&dup[..1], 2)?;

    // 验证 attach_path_in_memory_ccd 候选选择：跳过已活跃、targetAvailable=false 及 sourceId 已被占用的冲突条目。
    let candidates = [
        (true, true, false, true),
        (false, false, false, true),
        (false, true, true, true),
        (false, true, false, false),
        (false, true, false, true),
    ];
    assert_eq!(pick_attachable_ccd_path_index(&candidates), Some(4));

    let saved = vec![mk_route(1, 0, 101, r"\\.\DISPLAY1", false, 0, 2560)];
    let live = vec![
        mk_route(2, 0, 1, r"\\.\DISPLAY3", true, 0, 1920),
        mk_route(2, 1, 2, r"\\.\DISPLAY4", true, 0, 2560),
    ];
    let keep = vec![r"\\.\DISPLAY3".to_owned()];
    let merged = merge_saved_physical_with_preserved_virtual_routes(&saved, &live, &keep);
    assert_eq!(merged.len(), 2);
    assert_eq!(
        (merged[1].gdi_device_name.as_str(), merged[1].position_x),
        (r"\\.\DISPLAY3", 2560)
    );

    let snap = CcdActiveTopologySnapshot {
        path_struct_size: 72,
        mode_struct_size: 64,
        routes: saved,
        paths_b64: "AAAA".into(),
        modes_b64: "AAAA".into(),
    };
    for (f1, f2, expected, call_len) in [
        (false, false, CcdRestoreTier::ExactSavedActiveBuffers, 1),
        (true, false, CcdRestoreTier::DatabaseCurrent, 2),
        (true, true, CcdRestoreTier::TopologyExtend, 3),
    ] {
        let mut ap = TieredApplier::new(f1, f2, false);
        assert_eq!(
            execute_three_tier_ccd_restore(&mut ap, Some(&snap), &keep)?,
            expected
        );
        assert_eq!((ap.calls.len(), &ap.calls[0].1), (call_len, &keep));
    }
    Ok(())
}

/// 验证根因 ① & ③：`HeadlessPrimary` 多会话引用计数 + 15s 二次核验回收，以及关闭 `PrivacyTakeover` 绝不误拆用户扩展屏。
fn test_headless_and_privacy_isolation() -> TestResult {
    assert_eq!(HEADLESS_RECLAIM_GRACE, Duration::from_secs(15));
    let hp = SystemVirtualDisplayPort::with_backend(Arc::new(OwnershipBackend::new(false)));
    let ha = hp.acquire_headless_session(2560, 1440, 120)?.ok_or("h1")?;
    let hb = hp.acquire_headless_session(2560, 1440, 120)?.ok_or("h2")?;
    assert_eq!(
        (ha.display_id, hp.headless_session_ref_count()?),
        (hb.display_id, 2)
    );
    assert_eq!(
        hp.slot_owner(ha.slot)?,
        Some(VirtualDisplayOwnerKind::HeadlessPrimary)
    );
    assert_eq!(hp.release_headless_session()?, None);
    let ep1 = hp.release_headless_session()?.ok_or("ep1")?;
    let _hc = hp.acquire_headless_session(2560, 1440, 120)?.ok_or("h3")?;
    assert!(!hp.reclaim_headless_if_idle(ep1, 1)? && !hp.reclaim_headless_if_idle(ep1, 0)?);
    let ep2 = hp.release_headless_session()?.ok_or("ep2")?;
    assert!(hp.reclaim_headless_if_idle(ep2, 0)? && hp.active_handles()?.is_empty());

    let dir = tempfile::tempdir()?;
    let mb = Arc::new(OwnershipBackend::new(true));
    let mp = SystemVirtualDisplayPort::with_backend_and_state_file(
        mb.clone(),
        virtual_display_state_path(dir.path()),
    );
    let user_ext = mp.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let priv_h = mp.acquire_privacy_takeover(2560, 1440, 144)?;
    assert_eq!(
        mp.slot_owner(priv_h.slot)?,
        Some(VirtualDisplayOwnerKind::PrivacyTakeover)
    );
    assert!(!*mb.phys_on.lock().unwrap());
    mp.release_privacy_takeover()?;
    assert!(*mb.phys_on.lock().unwrap() && mp.active_handles()? == vec![user_ext]);
    let evs = mb.events.lock().unwrap().clone();
    assert!(
        evs.iter()
            .any(|e| e.contains(r"blank:\\.\DISPLAY12:keep=\\.\DISPLAY10"))
    );
    assert!(
        evs.iter()
            .any(|e| e.contains(r"restore:keep=\\.\DISPLAY10"))
    );
    assert!(evs.contains(&"destroy:2".into()) && !evs.contains(&"destroy:0".into()));

    let vk = Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    let base = DisplayTopologySnapshot {
        entries: vec![mk_topo(r"\\.\DISPLAY1", true, true, 0, 2560, None)],
    };
    let live = DisplayTopologySnapshot {
        entries: vec![
            mk_topo(r"\\.\DISPLAY1", false, true, 0, 2560, None),
            mk_topo(r"\\.\DISPLAY10", true, false, 2560, 1920, vk),
            mk_topo(r"\\.\DISPLAY12", true, true, 0, 2560, vk),
        ],
    };
    let plan = plan_topology_restore_preserving_virtuals(&base, &live, &[r"\\.\DISPLAY10".into()]);
    let d10 = TopologyRestoreOp::DetachVirtual {
        device_name: r"\\.\DISPLAY10".into(),
    };
    let d12 = TopologyRestoreOp::DetachVirtual {
        device_name: r"\\.\DISPLAY12".into(),
    };
    assert!(!plan.ops.contains(&d10) && plan.ops.contains(&d12));
    Ok(())
}

/// 验证根因 ②：真实跨进程强杀下 `--state-watchdog` 毫秒级唤醒自愈、正常撤防零误触，以及 `WindowsCcdDisplayOff` 冷启动零递归栈溢出。
fn test_state_watchdog_force_kill_and_no_recursion() -> TestResult {
    assert!(parse_state_watchdog_args(["nndesk", "--version"]).is_none());
    let parsed = parse_state_watchdog_args(["nndesk", STATE_WATCHDOG_CLI_FLAG, "4242", "/tmp/s"])
        .ok_or("cli")?;
    assert_eq!(parsed.parent_pid, 4242);

    // 锁死 #31 P0 防递归回归：磁盘残留 WindowsCcdDisplayOff 的 state_watchdog.json 时调用 startup_self_heal() 零递归完成并清除清单。
    let cold_dir = tempfile::tempdir()?;
    let cold_backend = Arc::new(OwnershipBackend::new(true));
    let cold_port = SystemVirtualDisplayPort::with_backend_and_state_file(
        cold_backend.clone(),
        virtual_display_state_path(cold_dir.path()),
    );
    let _lingering = cold_port.acquire_privacy_takeover(1920, 1080, 60)?;
    save_watchdog_manifest(
        cold_dir.path(),
        &StateWatchdogManifest {
            parent_pid: 99999,
            active_reasons: BTreeSet::from([
                WatchdogGuardReason::WindowsCcdDisplayOff,
                WatchdogGuardReason::SimulatedGlobalMutationProbe,
            ]),
        },
    )?;
    cold_port.startup_self_heal()?;
    assert!(!state_watchdog_manifest_path(cold_dir.path()).exists());
    assert!(
        cold_dir
            .path()
            .join("state_watchdog_probe_healed.marker")
            .exists()
    );
    assert!(*cold_backend.phys_on.lock().unwrap() && cold_port.active_handles()?.is_empty());

    // 二次重入钩子压测：即使自愈钩子恶意再次写回清单并重入调用 recover_lingering_global_state，AtomicBool 守卫亦立即短路不递归。
    let reent_dir = tempfile::tempdir()?;
    let manifest = StateWatchdogManifest {
        parent_pid: 88888,
        active_reasons: BTreeSet::from([WatchdogGuardReason::WindowsCcdDisplayOff]),
    };
    save_watchdog_manifest(reent_dir.path(), &manifest)?;
    let depth = AtomicUsize::new(0);
    let mut evil_hook = || {
        let cur = depth.fetch_add(1, Ordering::SeqCst);
        if cur == 0 {
            let _ = save_watchdog_manifest(reent_dir.path(), &manifest);
            let mut inner = || {
                depth.fetch_add(1, Ordering::SeqCst);
            };
            let _ = recover_lingering_global_state_with_custom_healer(
                reent_dir.path(),
                Some(&mut inner),
            );
        }
    };
    assert!(recover_lingering_global_state_with_custom_healer(
        reent_dir.path(),
        Some(&mut evil_hook),
    )?);
    assert_eq!(depth.load(Ordering::SeqCst), 1);

    let (exe, probe) = (
        env::current_exe()?,
        WatchdogGuardReason::SimulatedGlobalMutationProbe,
    );
    let clean = tempfile::tempdir()?;
    let ctrl =
        StateWatchdogController::with_executable_and_dir(exe.clone(), clean.path().to_path_buf());
    ctrl.arm_reason(probe)?;
    assert!(state_watchdog_manifest_path(clean.path()).exists());
    ctrl.disarm_reason(probe)?;
    assert!(!state_watchdog_manifest_path(clean.path()).exists());
    assert!(
        !clean
            .path()
            .join("state_watchdog_probe_healed.marker")
            .exists()
    );

    let crash = tempfile::tempdir()?;
    let marker = crash.path().join("state_watchdog_probe_healed.marker");
    let mut host = Command::new(&exe)
        .env("NNDESK_TEST_DUMMY_HOST_STATE_DIR", crash.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut reader = BufReader::new(host.stdout.take().ok_or("no stdout")?);
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 && !line.contains("ARMED_READY") {
        line.clear();
    }
    assert!(state_watchdog_manifest_path(crash.path()).exists());
    host.kill()?;
    let _ = host.wait();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(marker.exists());
    while state_watchdog_manifest_path(crash.path()).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!state_watchdog_manifest_path(crash.path()).exists());
    assert!(!recover_lingering_global_state_on_startup(crash.path())?);
    Ok(())
}

/// 验证根因 ③：30 次/秒防抢层限频器，以及 `Ctrl+Alt+P` 必须先确认物理屏恢复点亮成功后才调用 `LockWorkStation()`。
fn test_privacy_limiter_and_emergency_exit() -> TestResult {
    let (mut lim, t0) = (TopmostRaiseLimiter::new(), Instant::now());
    for _ in 0..MAX_TOPMOST_RAISES_PER_SECOND {
        assert!(lim.allow_raise(t0));
    }
    assert!(!lim.allow_raise(t0 + Duration::from_millis(200)));
    assert!(lim.allow_raise(t0 + Duration::from_millis(1005)));

    let run_seq = |relight_ok: bool| {
        let steps = Mutex::new(Vec::new());
        let push = |s: &'static str| steps.lock().unwrap().push(s);
        let res = execute_emergency_privacy_exit_sequence(
            || push("unblock"),
            || {
                push("relight");
                Ok(relight_ok)
            },
            || push("cursor"),
            || {
                push("lock");
                Ok(())
            },
            || push("teardown"),
        );
        (res, steps.into_inner().unwrap())
    };
    let (out, ok_steps) = run_seq(true);
    let out = out?;
    assert!(out.physical_display_confirmed_online && out.workstation_locked);
    assert_eq!(
        ok_steps,
        vec!["unblock", "relight", "cursor", "lock", "teardown"]
    );

    let (err, fail_steps) = run_seq(false);
    assert!(err.is_err() && !fail_steps.contains(&"lock"));
    Ok(())
}

/// 验证根因 ④：macOS `CGVirtualDisplay` HiDPI 单模式锁定、`⌃⌥P` 状态回写与热插拔异步排除二次校验防竞态。
fn test_macos_hidpi_and_privacy_state_sync() -> TestResult {
    let r4k = MacVirtualDisplaySpec::resolve(Some((3840, 2160, 200)), (0, 0), 144);
    assert!(r4k.hidpi && r4k.panel_ppi() == 220.0);
    assert_eq!(
        (r4k.logical_width(), r4k.logical_height(), r4k.refresh_hz),
        (1920, 1080, 144)
    );

    let qhd = MacVirtualDisplaySpec::resolve(Some((2560, 1440, 150)), (0, 0), 120);
    assert!(!qhd.hidpi && qhd.panel_ppi() == 110.0 && qhd.logical_width() == 2560);
    assert_ne!(r4k.deterministic_serial(), qhd.deterministic_serial());

    let uw = MacVirtualDisplaySpec::resolve(Some((3840, 1600, 100)), (0, 0), 60);
    assert!(uw.hidpi && (uw.logical_width(), uw.logical_height()) == (1920, 800));
    assert!(is_macos_placeholder_display(
        MAC_PLACEHOLDER_VENDOR_ID,
        MAC_PLACEHOLDER_MODEL_ID
    ));

    for (cmd, tag, pid, exp) in [
        (false, 0, 900, false),
        (false, 1, 0, false),
        (true, 0, 0, false),
        (false, 0, 0, true),
    ] {
        assert_eq!(
            is_mac_physical_emergency_hotkey(MAC_VK_ANSI_P, true, true, cmd, tag, pid, 900),
            exp
        );
    }

    // 验证 #31 Must-Fix 3：① 即使外部注册了紧急退出回调，物理 ⌃⌥P 触发后 MacPowerControl.privacy_screen_mode() 仍同步归为 Off；
    // ② 热插拔 sync_fn 等待期间若触发 ⌃⌥P / Off，二次校验必须拦截不重新 reveal。
    let ext_cb_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&ext_cb_hits);
    register_mac_privacy_emergency_exit_callback(Some(Arc::new(move || {
        hits_clone.fetch_add(1, Ordering::SeqCst);
    })));
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sc_clone = Arc::clone(&sync_calls);
    let mp = MacPowerControl::new().with_privacy_exclusion_synchronizer(
        Arc::new(move |_ids| {
            sc_clone.fetch_add(1, Ordering::SeqCst);
            // 模拟在等待 SCContentFilter 更新期间用户按下了物理 ⌃⌥P 退出防窥
            handle_mac_emergency_hotkey_reset();
            Ok(())
        }),
        true,
    );
    mp.set_simulated_privacy_mode_for_test(PrivacyScreenMode::MonitorPowerOff);
    assert_eq!(mp.privacy_screen_mode(), PrivacyScreenMode::MonitorPowerOff);
    assert_eq!(
        current_mac_privacy_mode(),
        PrivacyScreenMode::MonitorPowerOff
    );
    notify_mac_layout_changed_for_test(vec![101, 102]);
    assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ext_cb_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mp.privacy_screen_mode(), PrivacyScreenMode::Off);
    assert_eq!(current_mac_privacy_mode(), PrivacyScreenMode::Off);

    // 异步 Gamma 部分失败恢复 ColorSync 后必须同步通知 Rust 降级为黑幕，不能继续伪报真熄屏。
    mp.set_simulated_privacy_mode_for_test(PrivacyScreenMode::MonitorPowerOff);
    handle_mac_gamma_downgraded();
    assert_eq!(mp.privacy_screen_mode(), PrivacyScreenMode::BlackoutCurtain);
    assert_eq!(
        current_mac_privacy_mode(),
        PrivacyScreenMode::BlackoutCurtain
    );

    // 物理紧急退出回调透传真实清理结果：光标恢复失败不得撤 watchdog/伪报成功，必须保留恢复责任。
    mp.set_simulated_privacy_mode_for_test(PrivacyScreenMode::MonitorPowerOff);
    handle_mac_emergency_hotkey_reset_with_cleanup_status(-6);
    assert_eq!(mp.privacy_screen_mode(), PrivacyScreenMode::Off);
    assert_eq!(ext_cb_hits.load(Ordering::SeqCst), 1);
    assert!(
        mp.privacy_recovery_pending(),
        "紧急退出清理失败必须保留 CursorHidden 恢复责任"
    );
    handle_mac_emergency_hotkey_reset_with_cleanup_status(0);
    assert_eq!(ext_cb_hits.load(Ordering::SeqCst), 2);
    assert!(!mp.privacy_recovery_pending());
    register_mac_privacy_emergency_exit_callback(None);
    register_mac_privacy_layout_change_callback(None);

    let bare_res = MacPowerControl::new().set_privacy_mode(PrivacyScreenMode::MonitorPowerOff);
    assert!(matches!(bare_res, Err(AppError::InvalidState(_))));
    #[cfg(not(target_os = "macos"))]
    {
        let vd_res =
            MacVirtualDisplayBackend::new().create_virtual_display(VirtualDisplaySpec::default());
        assert!(matches!(vd_res, Err(InfraError::Unsupported { .. })));
    }
    Ok(())
}

/// 并发压力回归：多组线程在 `Barrier` 同刻调用 `recover_lingering_global_state_on_startup`，
/// 验证 Windows `Magnification.dll` 进程全局互斥与 RAII 配对释放绝不触发 `0xC0000374` 堆损坏。
fn test_concurrent_startup_cursor_recovery_heap_safe() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = Arc::new(dir.path().to_path_buf());
    let threads = 6usize;
    let barrier = Arc::new(std::sync::Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let root_c = Arc::clone(&root);
        let barrier_c = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || -> Result<(), String> {
            barrier_c.wait();
            for _ in 0..6 {
                let had = recover_lingering_global_state_on_startup(&root_c)
                    .map_err(|e| e.to_string())?;
                if had {
                    return Err("空目录不应命中残留清单".to_owned());
                }
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join()
            .map_err(|_| "并发自愈线程 panic")?
            .map_err(|e| format!("并发自愈返回错误：{e}"))?;
    }
    Ok(())
}

/// 自定义无内置 harness 入口：首行直接验证生产级 `maybe_run_state_watchdog_from_args()` 同二进制 `--state-watchdog` 契约。
fn main() -> ExitCode {
    if let Some(code) = maybe_run_state_watchdog_from_args() {
        return code;
    }
    if let Ok(sdir) = env::var("NNDESK_TEST_DUMMY_HOST_STATE_DIR") {
        let exe = env::current_exe().expect("current_exe");
        StateWatchdogController::with_executable_and_dir(exe, sdir.into())
            .arm_reason(WatchdogGuardReason::SimulatedGlobalMutationProbe)
            .expect("arm");
        println!("ARMED_READY");
        loop {
            std::thread::sleep(Duration::from_secs(30));
        }
    }
    type CaseFn = fn() -> TestResult;
    let cases: [(&str, CaseFn); 6] = [
        ("ccd_three_tier_restore", test_ccd_three_tier_restore),
        (
            "headless_privacy_isolation",
            test_headless_and_privacy_isolation,
        ),
        (
            "state_watchdog_force_kill_and_no_recursion",
            test_state_watchdog_force_kill_and_no_recursion,
        ),
        (
            "privacy_limiter_emergency",
            test_privacy_limiter_and_emergency_exit,
        ),
        (
            "macos_hidpi_and_privacy_state_sync",
            test_macos_hidpi_and_privacy_state_sync,
        ),
        (
            "concurrent_startup_cursor_recovery_heap_safe",
            test_concurrent_startup_cursor_recovery_heap_safe,
        ),
    ];
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--list") {
        cases.iter().for_each(|(n, _)| println!("{n}: test"));
        return ExitCode::SUCCESS;
    }
    let (filter, mut passed) = (args.iter().find(|a| !a.starts_with('-')), 0usize);
    println!("\nrunning {} tests", cases.len());
    for (name, func) in cases {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        if let Err(err) = func() {
            eprintln!("test {name} ... FAILED: {err}");
            return ExitCode::FAILURE;
        }
        println!("test {name} ... ok");
        passed += 1;
    }
    println!("\ntest result: ok. {passed} passed; 0 failed; 0 ignored\n");
    ExitCode::SUCCESS
}
