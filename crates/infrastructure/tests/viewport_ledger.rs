//! 视口账本外置测试：仅使用内存 fake 后端 + tempdir，绝不触碰真实窗口、焦点或剪贴板。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, fs, path::PathBuf, sync::Mutex};

use nndesk_infrastructure::{
    InfraError,
    platform::{
        mac_window_fit::{
            MAC_AX_MESSAGING_TIMEOUT_SECS, decode_mac_window_id, encode_mac_window_id,
        },
        viewport_ledger::{
            DisconnectOutcome, FitOutcome, FitRequest, LedgerConfig, LedgerOwner, OwnerKind,
            PlacedWindowRecord, RestoreOutcome, RestoreReport, StartOutcome,
            UnsupportedWindowFitBackend, ViewportLedger, WindowFitBackend, WindowRect, WindowState,
            exceeds_drift,
        },
        win_window_fit::{rect_from_ltrb, validate_hwnd_id},
    },
};
use tempfile::TempDir;

const FULL: WindowRect = WindowRect::new(0, 0, 1920, 1040);
const ORIG_1: WindowRect = WindowRect::new(10, 20, 1200, 800);
const ORIG_2: WindowRect = WindowRect::new(30, 40, 1100, 700);

/// 内存窗口：`normal` 存普通态矩形，最大化时 `state.rect` 等于整屏。
struct FakeWin {
    state: WindowState,
    normal: WindowRect,
}

#[derive(Default)]
struct FakeInner {
    wins: BTreeMap<u64, FakeWin>,
    log: Vec<String>,
    fail_rect: bool,
    fail_zoom: bool,
    min_w: i32,
}

/// 纯内存窗口后端，用于断言拒改不碰窗与还原顺序。
#[derive(Default)]
struct FakeBackend(Mutex<FakeInner>);

impl FakeBackend {
    /// 添加内存测试窗口。
    fn add(&self, id: u64, pid: u32, rect: WindowRect, max: bool, min: bool) {
        let state = WindowState {
            pid,
            rect: if max { FULL } else { rect },
            maximized: max,
            minimized: min,
        };
        let win = FakeWin {
            state,
            normal: rect,
        };
        self.0.lock().unwrap().wins.insert(id, win);
    }

    /// 读取当前窗口状态。
    fn state(&self, id: u64) -> WindowState {
        self.0.lock().unwrap().wins[&id].state
    }

    /// 模拟用户手动缩放窗口。
    fn user_resize(&self, id: u64, rect: WindowRect) {
        let mut g = self.0.lock().unwrap();
        let w = g.wins.get_mut(&id).unwrap();
        w.state.rect = rect;
        w.normal = rect;
    }

    /// 返回写操作日志副本。
    fn log(&self) -> Vec<String> {
        self.0.lock().unwrap().log.clone()
    }

    /// 变更内部故障/约束状态。
    fn mutate(&self, f: impl FnOnce(&mut FakeInner)) {
        f(&mut self.0.lock().unwrap());
    }
}

/// 构造 fake 窗口缺失错误。
fn missing(id: u64) -> InfraError {
    InfraError::invalid_input("window_id", format!("fake 窗口 {id} 不存在"))
}

impl WindowFitBackend for FakeBackend {
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(self.0.lock().unwrap().wins.keys().next().copied())
    }

    fn window_state(&self, id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(self.0.lock().unwrap().wins.get(&id).map(|w| w.state))
    }

    fn set_rect(&self, id: u64, r: WindowRect) -> Result<(), InfraError> {
        let mut g = self.0.lock().unwrap();
        if g.fail_rect {
            return Err(InfraError::invalid_input("set_rect", "fake 失败"));
        }
        let min_w = g.min_w;
        g.log.push(format!("set_rect:{id}"));
        let w = g.wins.get_mut(&id).ok_or_else(|| missing(id))?;
        let settled = WindowRect::new(r.x, r.y, r.width.max(min_w), r.height);
        w.state.rect = settled;
        w.normal = settled;
        Ok(())
    }

    fn restore_normal(&self, id: u64) -> Result<(), InfraError> {
        let mut g = self.0.lock().unwrap();
        g.log.push(format!("restore_normal:{id}"));
        let w = g.wins.get_mut(&id).ok_or_else(|| missing(id))?;
        w.state.maximized = false;
        w.state.minimized = false;
        w.state.rect = w.normal;
        Ok(())
    }

    fn set_maximized(&self, id: u64) -> Result<(), InfraError> {
        let mut g = self.0.lock().unwrap();
        g.log.push(format!("maximize:{id}"));
        let w = g.wins.get_mut(&id).ok_or_else(|| missing(id))?;
        w.state.maximized = true;
        w.state.rect = FULL;
        Ok(())
    }

    fn set_minimized(&self, id: u64) -> Result<(), InfraError> {
        let mut g = self.0.lock().unwrap();
        g.log.push(format!("minimize:{id}"));
        g.wins
            .get_mut(&id)
            .ok_or_else(|| missing(id))?
            .state
            .minimized = true;
        Ok(())
    }

    fn send_zoom_steps(&self, id: u64, steps: i32) -> Result<(), InfraError> {
        let mut g = self.0.lock().unwrap();
        if g.fail_zoom {
            return Err(InfraError::invalid_input("zoom", "fake 失败"));
        }
        g.log.push(format!("zoom:{id}:{steps}"));
        Ok(())
    }
}

/// 隔离单个用例的临时目录、账本路径与内存后端。
struct Harness {
    _dir: TempDir,
    path: PathBuf,
    be: FakeBackend,
}

impl Harness {
    /// 构造带默认窗口 1 的测试环境。
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("viewport").join("placed-windows.json");
        let be = FakeBackend::default();
        be.add(1, 10, ORIG_1, false, false);
        Self {
            _dir: dir,
            path,
            be,
        }
    }

    /// 以指定持有者启动账本，返回完整启动结论。
    fn try_start(&self, kind: OwnerKind, inst: &str, now: u64) -> Result<StartOutcome, InfraError> {
        let own = LedgerOwner::new(kind, inst);
        ViewportLedger::start(&self.path, own, LedgerConfig::for_windows(), &self.be, now)
    }

    /// 启动并解包账本。
    fn start(&self, kind: OwnerKind, inst: &str, now: u64) -> ViewportLedger {
        self.try_start(kind, inst, now).unwrap().ledger
    }

    /// 读取磁盘账本 JSON。
    fn disk(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(&self.path).unwrap()).unwrap()
    }
}

/// 构造目标矩形改窗请求。
fn req(id: u64, width: i32, zoom: Option<i32>) -> FitRequest {
    FitRequest {
        window_id: id,
        target: WindowRect::new(100, 50, width, 900),
        zoom_steps: zoom,
    }
}

/// 断言返回并发冲突错误。
fn assert_conflict<T: std::fmt::Debug>(res: Result<T, InfraError>) {
    assert!(matches!(res, Err(InfraError::Conflict { .. })), "{res:?}");
}

/// 断言返回平台不支持错误。
fn assert_unsupported<T: std::fmt::Debug>(res: Result<T, InfraError>) {
    let ok = matches!(res, Err(InfraError::Unsupported { .. }));
    assert!(ok, "{res:?}");
}

/// 关闭后的恢复只在绝对期限内重试，用户改动和新会话始终优先。
#[test]
fn app_restore_retries_are_bounded_and_cancelled_by_reconnect() {
    let harness = Harness::new();
    let mut ledger = harness.start(OwnerKind::UserWorker, "app", 0);
    ledger
        .fit_window(&harness.be, &req(1, 430, None), 1)
        .unwrap();
    harness.be.mutate(|state| state.fail_rect = true);
    ledger.schedule_app_restore(100);
    assert!(matches!(
        ledger.poll(&harness.be, 100).unwrap().entries[0].1,
        RestoreOutcome::Failed(_)
    ));
    assert_eq!(ledger.next_deadline_ms(), Some(400));
    harness.be.mutate(|state| state.fail_rect = false);
    harness.be.user_resize(1, WindowRect::new(8, 9, 700, 600));
    assert_eq!(
        ledger.poll(&harness.be, 400).unwrap().entries[0].1,
        RestoreOutcome::SkippedUserOverridden
    );
    ledger
        .fit_window(&harness.be, &req(1, 430, None), 500)
        .unwrap();
    ledger.schedule_app_restore(500);
    ledger.on_reconnect();
    assert!(ledger.poll(&harness.be, 501).unwrap().is_empty());
    ledger.schedule_app_restore(1000);
    assert!(ledger.poll(&harness.be, 121000).unwrap().is_empty());
    assert_eq!(ledger.next_deadline_ms(), None);
    ledger.schedule_app_restore(122000);
    ledger
        .fit_window(&harness.be, &req(1, 500, None), 122001)
        .unwrap();
    assert!(ledger.poll(&harness.be, 122002).unwrap().is_empty());
}

/// 锁屏期间失败后解锁，账本应在期限内恢复原始尺寸并结束重试。
#[test]
fn app_restore_recovers_after_transient_failure() {
    let harness = Harness::new();
    let mut ledger = harness.start(OwnerKind::UserWorker, "app", 0);
    ledger
        .fit_window(&harness.be, &req(1, 430, None), 1)
        .unwrap();
    harness.be.mutate(|state| state.fail_rect = true);
    ledger.schedule_app_restore(100);
    assert!(matches!(
        ledger.poll(&harness.be, 100).unwrap().entries[0].1,
        RestoreOutcome::Failed(_)
    ));
    harness.be.mutate(|state| state.fail_rect = false);
    assert_eq!(
        ledger.poll(&harness.be, 400).unwrap().entries[0].1,
        RestoreOutcome::Restored
    );
    assert_eq!(harness.be.state(1).rect, ORIG_1);
    assert_eq!(ledger.next_deadline_ms(), None);
}

#[test]
fn write_ahead_persists_before_touch_and_write_failure_refuses() {
    let h = Harness::new();
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    let out = l.fit_window(&h.be, &req(1, 430, Some(2)), 1_000).unwrap();
    let expect = WindowRect::new(100, 50, 430, 900);
    assert_eq!(out, FitOutcome::Fitted { settled: expect });
    let rec = &h.disk()["records"][0];
    assert_eq!(rec["original_rect"]["width"], 1200);
    assert_eq!(rec["placed_width"], 430);
    assert_eq!(rec["applied_zoom_steps"], 2);
    assert_eq!(rec["recorded_at_ms"], 1_000);
    assert_eq!(h.be.log(), vec!["set_rect:1", "zoom:1:2"]);

    let h2 = Harness::new();
    let mut l2 = h2.start(OwnerKind::UserWorker, "u1", 0);
    fs::create_dir_all(&h2.path).unwrap();
    assert!(l2.fit_window(&h2.be, &req(1, 430, None), 1_000).is_err());
    assert!(h2.be.log().is_empty() && l2.record(1).is_none());
    assert_eq!(h2.be.state(1).rect, ORIG_1);
}

#[test]
fn maximized_window_roundtrip_restores_rect_then_maximizes() {
    let h = Harness::new();
    let normal = WindowRect::new(200, 100, 1000, 700);
    h.be.add(1, 10, normal, true, false);
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    l.fit_window(&h.be, &req(1, 430, None), 10).unwrap();
    let rec = l.record(1).unwrap();
    assert!(rec.was_maximized && rec.original_rect == normal);

    let rep = l.restore_all(&h.be, 20).unwrap();
    assert_eq!(rep.entries, vec![(1, RestoreOutcome::Restored)]);
    assert!(h.be.state(1).maximized && !h.path.exists());
    let log = h.be.log();
    let p_rect = log.iter().position(|x| x == "set_rect:1");
    let p_max = log.iter().position(|x| x == "maximize:1");
    assert!(p_rect < p_max);
}

/// 尺寸不变的平移也要让出控制权，原始小窗口必须能精确往返。
#[test]
fn position_only_override_and_small_window_restore() {
    let harness = Harness::new();
    let tiny = WindowRect::new(-800, 1, 90, 70);
    harness.be.add(1, 10, tiny, false, false);
    let mut ledger = harness.start(OwnerKind::UserWorker, "small", 0);
    ledger
        .fit_window(&harness.be, &req(1, 430, None), 1)
        .unwrap();
    ledger.restore_all(&harness.be, 2).unwrap();
    assert_eq!(harness.be.state(1).rect, tiny);
    ledger
        .fit_window(&harness.be, &req(1, 430, None), 3)
        .unwrap();
    let mut moved = harness.be.state(1).rect;
    moved.y += 37;
    harness.be.user_resize(1, moved);
    assert_eq!(
        ledger.restore_window(&harness.be, 1, 4).unwrap(),
        Some(RestoreOutcome::SkippedUserOverridden)
    );
    assert_eq!(harness.be.state(1).rect, moved);
}

/// 旧账本缺失位置时依然校验尺寸，原点则是新记录的有效位置。
#[test]
fn drift_thresholds_and_user_override_yield_control() {
    let h = Harness::new();
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    l.fit_window(&h.be, &req(1, 430, None), 1).unwrap();

    h.be.user_resize(1, WindowRect::new(100, 50, 466, 900));
    let ok = l.fit_window(&h.be, &req(1, 430, None), 2).unwrap();
    assert!(matches!(ok, FitOutcome::Fitted { .. }));

    h.be.user_resize(1, WindowRect::new(100, 50, 467, 900));
    let before = h.be.log().len();
    let y = l.fit_window(&h.be, &req(1, 430, None), 3).unwrap();
    assert_eq!(y, FitOutcome::YieldedToUser);
    assert_eq!(h.be.log().len(), before);
    assert_eq!(h.disk()["records"][0]["user_overridden"], true);
    let rep = l.restore_all(&h.be, 4).unwrap();
    assert_eq!(
        rep.entries,
        vec![(1, RestoreOutcome::SkippedUserOverridden)]
    );
    assert_eq!(h.be.state(1).rect.width, 467);

    let mut rec = PlacedWindowRecord {
        app_identity: None,
        window_id: 1,
        pid: 1,
        original_rect: ORIG_1,
        was_maximized: false,
        was_minimized: false,
        applied_zoom_steps: 0,
        placed_width: 430,
        placed_x: 0,
        placed_y: 0,
        has_placed_position: true,
        placed_height: 900,
        has_placed_geometry: true,
        user_overridden: false,
        recorded_at_ms: 0,
        updated_at_ms: 0,
    };
    let mac = LedgerConfig::for_macos().drift_threshold;
    assert_eq!(mac, 28);
    assert!(exceeds_drift(&rec, WindowRect::new(-29, 0, 430, 900), mac));
    let mut legacy = serde_json::to_value(&rec).unwrap();
    for field in ["placed_x", "placed_y", "has_placed_position"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let legacy = serde_json::from_value(legacy).unwrap();
    assert!(!exceeds_drift(
        &legacy,
        WindowRect::new(-500, 50, 430, 900),
        mac
    ));
    assert!(exceeds_drift(
        &legacy,
        WindowRect::new(-500, 50, 430, 929),
        mac
    ));
    assert!(!exceeds_drift(&rec, WindowRect::new(0, 0, 458, 900), mac));
    assert!(exceeds_drift(&rec, WindowRect::new(0, 0, 459, 900), mac));
    rec.has_placed_geometry = false;
    assert!(!exceeds_drift(&rec, WindowRect::new(0, 0, 5000, 5000), 36));
}

#[test]
fn switch_debounce_1500ms_return_cancel_and_defer_restore() {
    let h = Harness::new();
    h.be.add(2, 11, ORIG_2, false, false);
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    l.fit_window(&h.be, &req(1, 430, None), 0).unwrap();
    l.fit_window(&h.be, &req(2, 430, None), 5_000).unwrap();
    l.set_active_target(Some(2), false, 5_000);
    assert_eq!(l.next_deadline_ms(), Some(6_500));
    assert!(l.poll(&h.be, 6_499).unwrap().is_empty());
    let due = l.poll(&h.be, 6_500).unwrap();
    assert_eq!(due.entries, vec![(1, RestoreOutcome::Restored)]);
    assert_eq!(h.be.state(1).rect, ORIG_1);

    l.fit_window(&h.be, &req(1, 430, None), 7_000).unwrap();
    l.set_active_target(Some(1), false, 7_000);
    l.fit_window(&h.be, &req(2, 430, None), 7_800).unwrap();
    l.set_active_target(Some(2), false, 7_800);
    let rep = l.poll(&h.be, 9_300).unwrap();
    assert_eq!(rep.entries, vec![(1, RestoreOutcome::Restored)]);
    l.set_active_target(Some(9), true, 10_000);
    assert!(l.poll(&h.be, 80_000).unwrap().is_empty() && l.record(2).is_some());
}

#[test]
fn disconnect_grace_15s_reconnect_cap_and_immediate_zero() {
    let h = Harness::new();
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    let nothing = l.on_disconnect(&h.be, 0, None).unwrap();
    assert_eq!(nothing, DisconnectOutcome::Nothing);
    l.fit_window(&h.be, &req(1, 430, None), 0).unwrap();
    let sched = l.on_disconnect(&h.be, 1_000, None).unwrap();
    assert_eq!(
        sched,
        DisconnectOutcome::Scheduled {
            deadline_ms: 16_000
        }
    );
    assert!(l.poll(&h.be, 15_999).unwrap().is_empty());
    l.on_reconnect();
    assert!(l.poll(&h.be, 99_000).unwrap().is_empty());

    let capped = l.on_disconnect(&h.be, 100_000, Some(9_999_999)).unwrap();
    assert_eq!(
        capped,
        DisconnectOutcome::Scheduled {
            deadline_ms: 220_000
        }
    );
    let now = l.on_disconnect(&h.be, 100_010, Some(0)).unwrap();
    let expect = RestoreReport {
        entries: vec![(1, RestoreOutcome::Restored)],
    };
    assert_eq!(now, DisconnectOutcome::RestoredNow(expect));
    assert!(l.is_empty() && !h.path.exists());
}

/// 摘除只恢复单窗，另一窗保留直到宽限期到期，手动移动的第三窗不能被覆盖。
#[test]
fn app_windows_detach_yield_and_grace_are_independent() {
    let harness = Harness::new();
    harness.be.add(2, 11, ORIG_2, false, false);
    harness.be.add(3, 12, ORIG_1, false, false);
    let mut ledger = harness.start(OwnerKind::UserWorker, "app", 0);
    for id in 1..=3 {
        ledger
            .fit_window(&harness.be, &req(id, 740, None), 10)
            .unwrap();
    }
    harness.be.user_resize(3, ORIG_2);
    assert_eq!(
        ledger
            .fit_window(&harness.be, &req(3, 900, None), 20)
            .unwrap(),
        FitOutcome::YieldedToUser
    );
    ledger.restore_window(&harness.be, 1, 30).unwrap();
    assert_eq!(harness.be.state(1).rect, ORIG_1);
    ledger.on_disconnect(&harness.be, 40, None).unwrap();
    ledger.poll(&harness.be, 15039).unwrap();
    assert_eq!(harness.be.state(2).rect.width, 740);
    ledger.poll(&harness.be, 15040).unwrap();
    assert_eq!(harness.be.state(2).rect, ORIG_2);
    assert_eq!(harness.be.state(3).rect, ORIG_2);
}

#[test]
fn crash_leftover_self_heals_and_reused_pid_is_skipped() {
    let h = Harness::new();
    h.be.add(2, 11, WindowRect::new(0, 0, 900, 600), false, true);
    h.be.add(3, 12, ORIG_2, false, false);
    let mut crashed = h.start(OwnerKind::UserWorker, "u1", 0);
    crashed.fit_window(&h.be, &req(1, 430, Some(3)), 1).unwrap();
    crashed.fit_window(&h.be, &req(2, 430, None), 2).unwrap();
    crashed.fit_window(&h.be, &req(3, 430, None), 3).unwrap();
    drop(crashed);
    h.be.add(3, 99, WindowRect::new(5, 5, 640, 480), false, false);

    let out = h.try_start(OwnerKind::UserWorker, "u2", 1_000_000).unwrap();
    let restored = out
        .report
        .restored
        .count(|o| *o == RestoreOutcome::Restored);
    let gone = out
        .report
        .restored
        .count(|o| *o == RestoreOutcome::WindowGone);
    assert_eq!((restored, gone), (2, 1));
    assert_eq!(h.be.state(1).rect, ORIG_1);
    assert!(h.be.state(2).minimized);
    assert_eq!(h.be.state(3).rect, WindowRect::new(5, 5, 640, 480));
    assert!(h.be.log().contains(&"zoom:1:-3".to_owned()));
    assert!(!h.path.exists() && out.ledger.epoch() == 2);
}

#[test]
fn service_takeover_adopts_without_flashback_and_handles_expiry_cancel() {
    let h = Harness::new();
    let mut u = h.start(OwnerKind::UserWorker, "worker-1", 0);
    u.fit_window(&h.be, &req(1, 430, Some(2)), 1).unwrap();
    let writes_before = h.be.log().len();

    u.begin_handoff(OwnerKind::HostService, 100, 10_000)
        .unwrap();
    assert!(u.is_handing_off());
    assert_conflict(u.fit_window(&h.be, &req(1, 500, None), 101));
    assert!(u.poll(&h.be, 50_000).unwrap().is_empty());
    assert_conflict(h.try_start(OwnerKind::UserWorker, "w2", 150));

    let adopted = h.try_start(OwnerKind::HostService, "svc", 200).unwrap();
    assert_eq!(adopted.report.adopted, 1);
    assert!(adopted.report.restored.is_empty() && h.be.log().len() == writes_before);
    assert_conflict(u.restore_all(&h.be, 300));
    assert_conflict(u.cancel_handoff(300));

    let mut svc = adopted.ledger;
    svc.begin_handoff(OwnerKind::UserWorker, 350, 1_000)
        .unwrap();
    svc.cancel_handoff(360).unwrap();
    assert!(!svc.is_handing_off());

    svc.begin_handoff(OwnerKind::UserWorker, 400, 1_000)
        .unwrap();
    let exp = h.try_start(OwnerKind::UserWorker, "w3", 1_401).unwrap();
    assert_eq!(exp.report.adopted, 0);
    assert_eq!(
        exp.report.restored.entries,
        vec![(1, RestoreOutcome::Restored)]
    );
    assert_eq!(h.be.state(1).rect, ORIG_1);
    assert!(h.be.log().contains(&"zoom:1:-2".to_owned()));
}

#[test]
fn backend_failures_rollback_min_size_and_corrupt_schema_guards() {
    let h = Harness::new();
    let mut l = h.start(OwnerKind::UserWorker, "u1", 0);
    h.be.mutate(|i| i.fail_rect = true);
    assert!(l.fit_window(&h.be, &req(1, 430, None), 1).is_err());
    assert!(!l.record(1).unwrap().has_placed_geometry);

    h.be.mutate(|i| (i.fail_rect, i.min_w, i.fail_zoom) = (false, 600, true));
    assert!(l.fit_window(&h.be, &req(1, 430, Some(20)), 2).is_err());
    let r = l.record(1).unwrap();
    assert_eq!((r.placed_width, r.applied_zoom_steps), (600, 0));

    h.be.mutate(|i| i.fail_zoom = false);
    let fitted = l.fit_window(&h.be, &req(1, 430, Some(20)), 3).unwrap();
    let expect = WindowRect::new(100, 50, 600, 900);
    assert_eq!(fitted, FitOutcome::Fitted { settled: expect });
    assert_eq!(l.record(1).unwrap().applied_zoom_steps, 8);
    h.be.mutate(|i| {
        i.wins.remove(&1);
    });
    assert_eq!(
        l.restore_window(&h.be, 1, 4).unwrap(),
        Some(RestoreOutcome::WindowGone)
    );

    fs::create_dir_all(h.path.parent().unwrap()).unwrap();
    fs::write(&h.path, b"{ bad").unwrap();
    let c = h.try_start(OwnerKind::UserWorker, "u2", 5).unwrap();
    assert!(c.report.corrupt_quarantined);
    assert!(
        h.path
            .with_file_name("placed-windows.json.corrupt")
            .exists()
    );

    let future = br#"{"schema_version":99,"owner":{"kind":"UserWorker","instance":"x"},"epoch":1,"handoff":null,"updated_at_ms":0,"records":[]}"#;
    fs::write(&h.path, future).unwrap();
    let err = h.try_start(OwnerKind::UserWorker, "u3", 6);
    assert!(matches!(
        err,
        Err(InfraError::UnsupportedSchemaVersion { .. })
    ));
    assert_eq!(fs::read(&h.path).unwrap(), future);
}

#[test]
fn platform_helpers_and_unsupported_backends_behave_honestly() {
    assert!((MAC_AX_MESSAGING_TIMEOUT_SECS - 0.15).abs() < f32::EPSILON);
    assert_eq!(encode_mac_window_id(0, 12), None);
    assert_eq!(encode_mac_window_id(-1, 12), None);
    assert_eq!(encode_mac_window_id(42, 0), None);
    let enc = encode_mac_window_id(42, 9001).unwrap();
    assert_eq!(decode_mac_window_id(enc), Some((42, 9001)));
    assert_eq!(decode_mac_window_id(0), None);
    let rect = rect_from_ltrb(10, 20, 410, 620);
    assert_eq!(rect, WindowRect::new(10, 20, 400, 600));
    assert!(validate_hwnd_id(0).is_err());
    assert_eq!(validate_hwnd_id(0x1234).unwrap(), 0x1234);

    let u = UnsupportedWindowFitBackend;
    assert_eq!(u.foreground_window().unwrap(), None);
    assert_eq!(u.window_state(1).unwrap(), None);
    assert_unsupported(u.set_rect(1, ORIG_1));
    assert_unsupported(u.restore_normal(1));
    assert_unsupported(u.set_maximized(1));
    assert_unsupported(u.set_minimized(1));
    assert_unsupported(u.send_zoom_steps(1, 1));

    #[cfg(not(target_os = "macos"))]
    {
        use nndesk_infrastructure::platform::mac_window_fit::MacWindowFitBackend;
        let mac = MacWindowFitBackend::new();
        assert_eq!(mac.foreground_window().unwrap(), None);
        assert_unsupported(mac.set_rect(enc, ORIG_1));
    }
}
