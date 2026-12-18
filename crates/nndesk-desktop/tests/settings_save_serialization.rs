//! O-01 回归：GUI 线程快速连续 `save_settings` 串行 FIFO 落盘与失败重读磁盘自愈测试。
//!
//! 独立测试二进制以隔离 `record_gui_thread()` 进程全局线程登记，避免影响其余非 GUI 线程语义测试。
//!
//! @author kongweiguang

#![allow(clippy::await_holding_lock)]

use std::{
    sync::{Arc, Mutex, MutexGuard, mpsc},
    time::Duration,
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::{
        storage::{SettingsStore, ThemePreference},
        system::AutoStartPort,
        transport::RelayPolicy,
    },
};
use nndesk_desktop::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::{is_real_gui_thread, record_gui_thread},
};
use nndesk_infrastructure::{DataDirLayout, TomlSettingsStore};
use tempfile::TempDir;

/// 串行化同二进制内所有依赖进程全局 `GUI_THREAD_ID` 的测试，消除并发线程登记竞态。
static GUI_THREAD_LOCK: Mutex<()> = Mutex::new(());

/// `GUI_THREAD_ID` 作用域守卫：加锁进入测试并在 `Drop` 时恢复非 GUI 初始状态。
struct GuiThreadTestGuard(Option<MutexGuard<'static, ()>>);

impl GuiThreadTestGuard {
    /// 获取全局测试互斥锁（中毒时恢复内部锁），并确认当前测试线程未处于已登记 GUI 状态。
    fn acquire() -> Self {
        let guard = GUI_THREAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = std::thread::spawn(record_gui_thread).join();
        assert!(
            !is_real_gui_thread(),
            "获取测试锁后当前线程不应仍被识别为真实 GUI 线程"
        );
        Self(Some(guard))
    }
}

impl Drop for GuiThreadTestGuard {
    /// 在测试正常结束或 panic 展开时重置全局 `GUI_THREAD_ID` 并释放互斥锁。
    fn drop(&mut self) {
        let _ = std::thread::spawn(record_gui_thread).join();
        drop(self.0.take());
    }
}

/// GUI 乐观事务观察点作用域守卫：即使断言失败也清除全局回调，避免污染同二进制内的后续测试。
struct GuiOptimisticHookGuard(Arc<DesktopRuntime>);

impl Drop for GuiOptimisticHookGuard {
    /// 清除进程全局 GUI 事务观察点。
    fn drop(&mut self) {
        self.0.set_gui_optimistic_transaction_hook_for_test(None);
    }
}

/// 中继落盘观察点作用域守卫：确保断言失败也不会把门控泄漏给同二进制内的后续测试。
struct AdvertisedRelaySaveHookGuard(Arc<DesktopRuntime>);

impl Drop for AdvertisedRelaySaveHookGuard {
    /// 清除进程全局中继落盘观察点。
    fn drop(&mut self) {
        self.0
            .account_sync
            .set_advertised_relay_save_hook_for_test(None);
    }
}

/// 可控的模拟 `AutoStartPort`：支持在开启自启时按需卡住门控并注入确定性失败。
struct ControlledFailingAutoStart {
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl ControlledFailingAutoStart {
    /// 构造无门控的即时失败自启端口（仅在 `set_enabled(true)` 时返回错误）。
    fn fail_immediately() -> Self {
        Self {
            gate: Mutex::new(None),
        }
    }

    /// 构造带同步门控的失败自启端口，用于在 `apply_auto_start` 悬停期间向队列插入后续变更。
    fn fail_after_gate() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        (
            Self {
                gate: Mutex::new(Some((entered_tx, release_rx))),
            },
            entered_rx,
            release_tx,
        )
    }
}

impl AutoStartPort for ControlledFailingAutoStart {
    /// 返回未启用开机自启的基线状态。
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(false)
    }

    /// 启用自启时按需通知门控并等待放行后返回失败；禁用自启时静默成功。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        if !enabled {
            return Ok(());
        }
        let gate = self.gate.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((entered_tx, release_rx)) = gate {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }
        Err(AppError::Internal(
            "simulated auto_start failure".to_owned(),
        ))
    }
}

/// 可门控且如实记录状态的自启端口：首次启用可暂停，后续回滚禁用必须成功并更新记录。
struct GatedRecordingAutoStart {
    enabled: Mutex<bool>,
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl GatedRecordingAutoStart {
    /// 构造首次启用时发放入口通知并等待放行的自启端口。
    fn gated() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        (
            Self {
                enabled: Mutex::new(false),
                gate: Mutex::new(Some((entered_tx, release_rx))),
            },
            entered_rx,
            release_tx,
        )
    }
}

impl AutoStartPort for GatedRecordingAutoStart {
    /// 返回该测试端口最近一次成功应用的自启状态。
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(*self
            .enabled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// 首次启用时等待测试放行；放行后如实记录状态，禁用路径不门控以便验证失败回滚。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        if enabled {
            let gate = self
                .gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some((entered_tx, release_rx)) = gate {
                let _ = entered_tx.send(());
                if release_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                    return Err(AppError::Internal(
                        "timed out waiting to apply auto_start".to_owned(),
                    ));
                }
            }
        }
        *self
            .enabled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = enabled;
        Ok(())
    }
}

/// 验证 GUI 线程快速连续 `save_settings` 按提交顺序 FIFO 落盘，且后台落盘冲突后从磁盘自愈恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_rapid_sequential_saves_persist_in_exact_order_and_recover_on_failure() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    let cmd_rx = rt.take_window_command_receiver().expect("window cmd rx");
    let bridge = rt.ui_bridge();

    // 在专用 OS 线程登记为真实 GUI 线程，验证 is_real_gui_thread() == true 路径。
    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    let gui_thread = std::thread::spawn(move || {
        record_gui_thread();
        assert!(
            is_real_gui_thread(),
            "专用 GUI 线程必须进入 GUI 乐观保存路径"
        );
        let mut expected_rev = rt_gui.cached_settings().revision;
        for step in 1..=5u64 {
            let mut draft = rt_gui.cached_settings();
            draft.device_name = format!("Rapid-Host-{step}");
            let saved = bridge_gui
                .save_settings(draft, expected_rev)
                .expect("optimistic GUI save succeeds");
            assert_eq!(saved.revision, expected_rev + 1);
            assert_eq!(saved.device_name, format!("Rapid-Host-{step}"));
            expected_rev = saved.revision;
        }
        expected_rev
    });
    let final_expected_rev = gui_thread.join().expect("join GUI thread rapid saves");

    // 显式等待后台串行队列完全排空，零 sleep 猜时序。
    rt.wait_for_settings_saves_idle().await;

    let disk_after_rapid = rt.settings_store.load().await.expect("load disk settings");
    assert_eq!(disk_after_rapid.revision, final_expected_rev);
    assert_eq!(disk_after_rapid.device_name, "Rapid-Host-5");
    assert_eq!(rt.cached_settings().revision, final_expected_rev);
    assert_eq!(rt.cached_settings().device_name, "Rapid-Host-5");

    // 2. 验证落盘失败时从磁盘重读权威配置恢复 cached_settings 并通知 UI，不再假 revision 死锁。
    let external_store = TomlSettingsStore::from_layout(&layout);
    let mut external_draft = disk_after_rapid.clone();
    external_draft.device_name = "External-Authoritative".to_owned();
    let external_saved = external_store
        .save_if_revision_matches(&external_draft, disk_after_rapid.revision)
        .await
        .expect("external store bumps disk revision");
    assert_eq!(external_saved.revision, final_expected_rev + 1);

    // 清空历史窗口命令，准备捕获失败自愈后的 RefreshConsoleSnapshots。
    while cmd_rx.try_recv().is_ok() {}

    // GUI 线程仍以旧 cached revision 发起保存：乐观返回成功但后台落盘因磁盘版本领先而失败，
    // 必须自动重读磁盘权威配置 "External-Authoritative" 并下发 RefreshConsoleSnapshots。
    let rt_gui_fail = Arc::clone(&rt);
    let bridge_gui_fail = Arc::clone(&bridge);
    let fail_thread = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "失败自愈测试必须走 GUI 路径");
        let mut stale_draft = rt_gui_fail.cached_settings();
        let stale_rev = stale_draft.revision;
        stale_draft.device_name = "Stale-Optimistic-Fail".to_owned();
        let _ = bridge_gui_fail
            .save_settings(stale_draft, stale_rev)
            .expect("optimistic GUI save enqueues");
    });
    fail_thread.join().expect("join GUI fail thread");

    rt.wait_for_settings_saves_idle().await;

    let healed_cached = rt.cached_settings();
    assert_eq!(healed_cached.revision, external_saved.revision);
    assert_eq!(healed_cached.device_name, "External-Authoritative");

    let mut saw_refresh = false;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if matches!(cmd, WindowCommand::RefreshConsoleSnapshots) {
            saw_refresh = true;
        }
    }
    assert!(
        saw_refresh,
        "设置落盘失败恢复后必须发送 RefreshConsoleSnapshots 通知 UI"
    );

    // 恢复后的 revision 必须能立刻再次正常保存成功（无假 revision 死锁）。
    let rt_gui_recover = Arc::clone(&rt);
    let bridge_gui_recover = Arc::clone(&bridge);
    let recover_thread = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "恢复后保存必须走 GUI 路径");
        let mut next = rt_gui_recover.cached_settings();
        let expected = next.revision;
        next.device_name = "Recovered-After-Failure".to_owned();
        bridge_gui_recover
            .save_settings(next, expected)
            .expect("recovered GUI save succeeds")
    });
    let recovered_opt = recover_thread.join().expect("join GUI recover thread");
    rt.wait_for_settings_saves_idle().await;

    let disk_final = rt.settings_store.load().await.expect("load final settings");
    assert_eq!(disk_final.revision, recovered_opt.revision);
    assert_eq!(disk_final.device_name, "Recovered-After-Failure");
    assert_eq!(rt.cached_settings().device_name, "Recovered-After-Failure");

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：验证 GUI 乐观保存路径失败（修订冲突/参数校验失败）以及队列落盘失败（磁盘版本冲突与
/// 磁盘 I/O 异常）时，均不会在 `settings_save_queue` 中残留脏待写任务导致后续正常保存意外覆写磁盘，
/// 且 `cached_settings` 修订号始终与磁盘权威配置保持自洽。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_optimistic_and_queue_failure_clears_dirty_jobs_and_keeps_revision_consistent() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    let cmd_rx = rt.take_window_command_receiver().expect("window cmd rx");
    let bridge = rt.ui_bridge();

    // 先在磁盘建立基准 revision = 1（"Baseline-Host"）。
    let rt_init = Arc::clone(&rt);
    let bridge_init = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "基线设置保存应走 GUI 路径");
        let mut draft = rt_init.cached_settings();
        let rev = draft.revision;
        draft.device_name = "Baseline-Host".to_owned();
        let saved = bridge_init
            .save_settings(draft, rev)
            .expect("baseline GUI save");
        assert_eq!(saved.revision, rev + 1);
    })
    .join()
    .expect("join baseline GUI thread");
    rt.wait_for_settings_saves_idle().await;
    let baseline = rt.settings_store.load().await.expect("load baseline");
    assert_eq!(baseline.revision, 1);
    assert_eq!(baseline.device_name, "Baseline-Host");

    // 1. GUI 乐观保存路径前置失败（修订冲突与无效中继校验失败）：不得入队脏任务或污染 cached_settings。
    let rt_rej = Arc::clone(&rt);
    let bridge_rej = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "乐观前置校验拒绝测试应走 GUI 路径");
        let mut wrong_rev_draft = rt_rej.cached_settings();
        wrong_rev_draft.device_name = "Dirty-Wrong-Rev".to_owned();
        assert!(
            bridge_rej.save_settings(wrong_rev_draft, 99).is_err(),
            "修订号不匹配时 GUI 乐观保存必须同步拒绝"
        );

        let mut invalid_relay_draft = rt_rej.cached_settings();
        let rev = invalid_relay_draft.revision;
        invalid_relay_draft.device_name = "Dirty-Invalid-Relay".to_owned();
        invalid_relay_draft.relay_policy = RelayPolicy::Custom(Vec::new());
        assert!(
            bridge_rej.save_settings(invalid_relay_draft, rev).is_err(),
            "非法自定义中继必须在入队前被同步拦截"
        );
    })
    .join()
    .expect("join GUI rejection thread");
    rt.wait_for_settings_saves_idle().await;
    assert_eq!(rt.cached_settings().revision, 1);
    assert_eq!(rt.cached_settings().device_name, "Baseline-Host");
    let disk_after_rej = rt
        .settings_store
        .load()
        .await
        .expect("load after rejection");
    assert_eq!(disk_after_rej.revision, 1);
    assert_eq!(disk_after_rej.device_name, "Baseline-Host");

    // 2. 外部进程连续将磁盘推进到 rev = 3，GUI 仍基于缓存 rev = 1 连续提交两笔任务；
    //    队列首个任务落盘冲突后，必须清空剩余待写队列并从磁盘重读 rev = 3 自愈，绝不覆写外部配置。
    let external_store = TomlSettingsStore::from_layout(&layout);
    let mut ext1 = disk_after_rej.clone();
    ext1.device_name = "External-Rev-2".to_owned();
    let ext1_saved = external_store
        .save_if_revision_matches(&ext1, 1)
        .await
        .expect("external bump to rev 2");
    let mut ext2 = ext1_saved.clone();
    ext2.device_name = "External-Rev-3".to_owned();
    let ext2_saved = external_store
        .save_if_revision_matches(&ext2, 2)
        .await
        .expect("external bump to rev 3");
    assert_eq!(ext2_saved.revision, 3);

    while cmd_rx.try_recv().is_ok() {}
    let rt_conflict = Arc::clone(&rt);
    let bridge_conflict = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "队列冲突测试应走 GUI 路径");
        let mut d1 = rt_conflict.cached_settings();
        d1.device_name = "Dirty-Queue-1".to_owned();
        bridge_conflict
            .save_settings(d1, 1)
            .expect("optimistic enqueue #1");

        // 若后台任务尚未排空，d2 会入队（expected_revision = 2 < 磁盘 3）；
        // 若后台已先行自愈为 rev 3，则此处也会因修订冲突被安全拒绝。
        let mut d2 = rt_conflict.cached_settings();
        d2.device_name = "Dirty-Queue-2".to_owned();
        let _ = bridge_conflict.save_settings(d2, 2);
    })
    .join()
    .expect("join GUI conflict thread");
    rt.wait_for_settings_saves_idle().await;

    let disk_after_conflict = rt
        .settings_store
        .load()
        .await
        .expect("load disk after conflict");
    assert_eq!(disk_after_conflict.revision, 3);
    assert_eq!(disk_after_conflict.device_name, "External-Rev-3");
    assert_eq!(rt.cached_settings().revision, 3);
    assert_eq!(rt.cached_settings().device_name, "External-Rev-3");
    assert!(
        cmd_rx
            .try_iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "队列冲突自愈后必须通知 UI 刷新快照"
    );

    // 非 GUI 线程正常保存（内部先调用 drain_settings_save_queue_locked）不得受脏任务干扰。
    assert!(
        !is_real_gui_thread(),
        "冲突恢复后的同步保存必须在非 GUI 线程执行"
    );
    let mut normal_draft = rt.cached_settings();
    normal_draft.device_name = "Normal-After-Conflict".to_owned();
    let normal_saved = bridge
        .save_settings(normal_draft, 3)
        .expect("off-GUI normal save after conflict");
    assert_eq!(normal_saved.revision, 4);
    assert_eq!(normal_saved.device_name, "Normal-After-Conflict");
    let disk_rev4 = rt.settings_store.load().await.expect("load rev 4");
    assert_eq!(disk_rev4.revision, 4);
    assert_eq!(disk_rev4.device_name, "Normal-After-Conflict");

    // 3. 模拟磁盘落盘与重读同时发生 I/O 异常（将 settings.toml 临时替换为目录）：
    //    必须清空 settings_save_queue 并将 cached_settings.revision 回退到失败任务期望的修订号 4。
    let settings_path = layout.settings_path();
    let backup_toml = std::fs::read(&settings_path).expect("backup settings.toml");
    std::fs::remove_file(&settings_path).expect("remove settings.toml");
    std::fs::create_dir(&settings_path).expect("block settings.toml with dir");

    while cmd_rx.try_recv().is_ok() {}
    let rt_io_fail = Arc::clone(&rt);
    let bridge_io_fail = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "I/O 异常测试应走 GUI 路径");
        let mut d1 = rt_io_fail.cached_settings();
        d1.device_name = "Dirty-IO-1".to_owned();
        bridge_io_fail
            .save_settings(d1, 4)
            .expect("optimistic enqueue during IO failure");

        let mut d2 = rt_io_fail.cached_settings();
        d2.device_name = "Dirty-IO-2".to_owned();
        let _ = bridge_io_fail.save_settings(d2, 5);
    })
    .join()
    .expect("join GUI IO fail thread");
    rt.wait_for_settings_saves_idle().await;

    // 解除磁盘阻塞并恢复原 settings.toml（rev = 4）。
    std::fs::remove_dir(&settings_path).expect("remove blocking dir");
    std::fs::write(&settings_path, &backup_toml).expect("restore settings.toml");

    assert_eq!(
        rt.cached_settings().revision,
        4,
        "落盘与重读均失败时 cached_settings.revision 必须回退到与磁盘一致的 #4"
    );
    assert!(
        cmd_rx
            .try_iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "落盘异常恢复后必须通知 UI 刷新"
    );

    // 磁盘恢复后以权威配置发起正常保存，确认无 Dirty-IO-1/2 残留在队列中覆写磁盘。
    assert!(
        !is_real_gui_thread(),
        "磁盘 I/O 恢复后的正常保存必须在非 GUI 线程执行"
    );
    let mut clean_after_io = rt
        .settings_store
        .load()
        .await
        .expect("reload restored rev 4");
    clean_after_io.theme = ThemePreference::Dark;
    let saved_after_io = bridge
        .save_settings(clean_after_io, 4)
        .expect("normal save succeeds after IO recovery");
    assert_eq!(saved_after_io.revision, 5);
    assert_eq!(saved_after_io.device_name, "Normal-After-Conflict");
    assert_eq!(saved_after_io.theme, ThemePreference::Dark);

    let disk_final = rt.settings_store.load().await.expect("load final settings");
    assert_eq!(disk_final.revision, 5);
    assert_eq!(disk_final.device_name, "Normal-After-Conflict");
    assert_eq!(disk_final.theme, ThemePreference::Dark);
    assert_eq!(rt.cached_settings(), disk_final);

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：仅更改外观主题（`launch_on_startup` 未变）时，无论是 GUI 线程乐观保存路径还是非 GUI 线程
/// 同步落盘路径，均应立即广播 `RefreshAllThemes` 并快速落盘完成，不得触发异常自启阻塞。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_only_save_emits_theme_refresh_without_autostart_blocking() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    let cmd_rx = rt.take_window_command_receiver().expect("window cmd rx");
    let bridge = rt.ui_bridge();

    let initial = rt.cached_settings();
    assert!(!initial.launch_on_startup);
    while cmd_rx.try_recv().is_ok() {}

    // 1. GUI 线程仅切换主题（System -> Dark，launch_on_startup 保持 false）。
    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    let saved_gui = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "仅改主题 GUI 测试必须走 GUI 路径");
        let mut draft = rt_gui.cached_settings();
        let rev = draft.revision;
        draft.theme = ThemePreference::Dark;
        bridge_gui
            .save_settings(draft, rev)
            .expect("GUI theme-only save succeeds")
    })
    .join()
    .expect("join GUI theme thread");
    assert_eq!(saved_gui.theme, ThemePreference::Dark);
    assert!(!saved_gui.launch_on_startup);

    tokio::time::timeout(Duration::from_secs(3), rt.wait_for_settings_saves_idle())
        .await
        .expect("仅改主题的后台落盘应在有界时间内完成且无自启阻塞");

    let cmds_gui: Vec<_> = cmd_rx.try_iter().collect();
    assert!(
        cmds_gui.iter().any(|cmd| matches!(
            cmd,
            WindowCommand::RefreshAllThemes {
                preference: ThemePreference::Dark,
                reduce_motion: false,
            }
        )),
        "仅改主题必须派发 RefreshAllThemes(Dark)"
    );
    let disk_after_gui = rt
        .settings_store
        .load()
        .await
        .expect("load after GUI theme");
    assert_eq!(disk_after_gui.theme, ThemePreference::Dark);
    assert!(!disk_after_gui.launch_on_startup);
    assert_eq!(rt.cached_settings(), disk_after_gui);

    // 2. 非 GUI 线程仅切换主题（Dark -> Light，launch_on_startup 仍未变）。
    assert!(
        !is_real_gui_thread(),
        "仅改主题非 GUI 测试必须在非 GUI 线程执行"
    );
    let mut off_gui_draft = rt.cached_settings();
    let expected_rev = off_gui_draft.revision;
    off_gui_draft.theme = ThemePreference::Light;
    let saved_off_gui = bridge
        .save_settings(off_gui_draft, expected_rev)
        .expect("off-GUI theme-only save succeeds without autostart blocking");
    assert_eq!(saved_off_gui.revision, expected_rev + 1);
    assert_eq!(saved_off_gui.theme, ThemePreference::Light);
    assert!(!saved_off_gui.launch_on_startup);

    let cmds_off_gui: Vec<_> = cmd_rx.try_iter().collect();
    assert!(
        cmds_off_gui.iter().any(|cmd| matches!(
            cmd,
            WindowCommand::RefreshAllThemes {
                preference: ThemePreference::Light,
                reduce_motion: false,
            }
        )),
        "非 GUI 线程仅改主题也必须派发 RefreshAllThemes(Light)"
    );
    let disk_final = rt.settings_store.load().await.expect("load final theme");
    assert_eq!(disk_final.theme, ThemePreference::Light);
    assert!(!disk_final.launch_on_startup);
    assert_eq!(rt.cached_settings(), disk_final);

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：主题与自启前置应用失败并取消队列中后续 `allow_incoming = true` 保存时，
/// `host_orchestrator` 必须回滚并保持拒绝入站，绝不残留乐观运行期策略漂移。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_pre_apply_failure_cancels_queued_allow_incoming_without_runtime_drift() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    let cmd_rx = rt.take_window_command_receiver().expect("window cmd rx");
    let bridge = rt.ui_bridge();

    // 1. 先在非 GUI 线程建立权威基线：rev = 1, allow_incoming = false, Light 主题。
    assert!(!is_real_gui_thread(), "基线建立必须在非 GUI 线程同步执行");
    let mut baseline = rt.cached_settings();
    baseline.access_policy.allow_incoming = false;
    baseline.theme = ThemePreference::Light;
    baseline.launch_on_startup = false;
    let baseline_saved = bridge
        .save_settings(baseline, 0)
        .expect("baseline save succeeds");
    assert_eq!(baseline_saved.revision, 1);
    assert!(!rt.host_orchestrator.access_policy().allow_incoming);

    // 2. 注入带门控的失败自启端口：第一笔主题+自启任务在 pre-apply 悬停时，
    //    GUI 线程随后入队 `allow_incoming = true`（期间会乐观写入 host_orchestrator）。
    let (auto_start, entered_rx, release_tx) = ControlledFailingAutoStart::fail_after_gate();
    rt.prefs.set_auto_start_for_test(Arc::new(auto_start));
    while cmd_rx.try_recv().is_ok() {}

    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    let gui_handle = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "入队测试必须运行在真实 GUI 线程");

        let mut theme_draft = rt_gui.cached_settings();
        theme_draft.theme = ThemePreference::Dark;
        theme_draft.launch_on_startup = true;
        let opt_theme = bridge_gui
            .save_settings(theme_draft, 1)
            .expect("optimistic GUI theme + autostart save enqueues");
        assert_eq!(opt_theme.revision, 2);

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background drain enters apply_auto_start gate");

        let mut allow_draft = rt_gui.cached_settings();
        allow_draft.access_policy.allow_incoming = true;
        let opt_allow = bridge_gui
            .save_settings(allow_draft, 2)
            .expect("queued allow_incoming = true save enqueues");
        assert_eq!(opt_allow.revision, 3);
        assert!(
            rt_gui.host_orchestrator.access_policy().allow_incoming,
            "入队阶段乐观策略会暂时打开 allow_incoming，失败后必须被权威回滚"
        );

        release_tx
            .send(())
            .expect("release apply_auto_start gate to fail");
    });
    gui_handle.join().expect("join GUI queue cancel thread");

    rt.wait_for_settings_saves_idle().await;

    assert!(
        !rt.host_orchestrator.access_policy().allow_incoming,
        "前置失败清空待写队列后，host_orchestrator 必须恢复拒绝入站（零运行期漂移）"
    );
    let cached = rt.cached_settings();
    assert_eq!(cached.revision, 1);
    assert!(!cached.access_policy.allow_incoming);
    assert_eq!(cached.theme, ThemePreference::Light);
    assert!(!cached.launch_on_startup);

    let disk = rt.settings_store.load().await.expect("load disk settings");
    assert_eq!(disk, cached);

    let cmds: Vec<_> = cmd_rx.try_iter().collect();
    assert!(
        cmds.iter().any(|cmd| matches!(
            cmd,
            WindowCommand::RefreshAllThemes {
                preference: ThemePreference::Light,
                reduce_motion: false,
            }
        )),
        "队列失败回滚后必须广播权威 Light 主题还原界面"
    );
    assert!(
        cmds.iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "队列失败回滚后必须通知主控制台刷新快照"
    );

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：`apply_auto_start` 失败时不得消耗或偷跑下一笔修订号，
/// 无论是同步非 GUI 路径还是 GUI 队列路径，后续 `allow_incoming = false` 均应基于原修订号一次保存成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autostart_failure_does_not_steal_revision_for_subsequent_allow_incoming_save() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    let bridge = rt.ui_bridge();

    // 基线 rev = 1：允许入站、未启用开机自启。
    assert!(!is_real_gui_thread(), "基线建立必须在非 GUI 线程执行");
    let mut base = rt.cached_settings();
    base.access_policy.allow_incoming = true;
    base.launch_on_startup = false;
    let base_saved = bridge.save_settings(base, 0).expect("baseline rev 1");
    assert_eq!(base_saved.revision, 1);

    rt.prefs
        .set_auto_start_for_test(Arc::new(ControlledFailingAutoStart::fail_immediately()));

    // 1. 非 GUI 同步路径：开启自启失败时不得递增磁盘或缓存修订号，紧随其后的 allow_incoming = false 应以 rev 1 成功落盘为 rev 2。
    assert!(
        !is_real_gui_thread(),
        "非 GUI 自启失败路径必须在非 GUI 线程执行"
    );
    let mut fail_off_gui = rt.cached_settings();
    fail_off_gui.launch_on_startup = true;
    let err = bridge
        .save_settings(fail_off_gui, 1)
        .expect_err("apply_auto_start failure must abort save before bumping revision");
    assert!(err.contains("simulated auto_start failure"), "{err}");
    assert_eq!(rt.cached_settings().revision, 1);
    assert_eq!(
        rt.settings_store
            .load()
            .await
            .expect("load disk after off-GUI autostart failure")
            .revision,
        1
    );

    let mut deny_off_gui = rt.cached_settings();
    deny_off_gui.access_policy.allow_incoming = false;
    let saved_rev2 = bridge
        .save_settings(deny_off_gui, 1)
        .expect("subsequent allow_incoming = false save succeeds on rev 1");
    assert_eq!(saved_rev2.revision, 2);
    assert!(!saved_rev2.access_policy.allow_incoming);
    assert!(!rt.host_orchestrator.access_policy().allow_incoming);

    // 恢复 allow_incoming = true (rev = 3)，继续验证 GUI 异步队列路径。
    let mut reset_allow = rt.cached_settings();
    reset_allow.access_policy.allow_incoming = true;
    let saved_rev3 = bridge
        .save_settings(reset_allow, 2)
        .expect("reset allow_incoming = true to rev 3");
    assert_eq!(saved_rev3.revision, 3);

    // 2. GUI 队列路径：自启失败回滚后修订号必须停留在 3，后续 GUI 保存 allow_incoming = false 基于 rev 3 成功推进到 rev 4。
    let rt_gui_fail = Arc::clone(&rt);
    let bridge_gui_fail = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "GUI 自启失败测试必须在 GUI 线程执行");
        let mut draft = rt_gui_fail.cached_settings();
        draft.launch_on_startup = true;
        let opt = bridge_gui_fail
            .save_settings(draft, 3)
            .expect("optimistic GUI save enqueues");
        assert_eq!(opt.revision, 4);
    })
    .join()
    .expect("join GUI autostart fail thread");
    rt.wait_for_settings_saves_idle().await;

    assert_eq!(
        rt.cached_settings().revision,
        3,
        "GUI 队列自启失败后缓存修订号必须回滚到 3，不得占掉 #4"
    );
    assert_eq!(
        rt.settings_store
            .load()
            .await
            .expect("load disk after GUI autostart failure")
            .revision,
        3
    );

    let rt_gui_deny = Arc::clone(&rt);
    let bridge_gui_deny = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(
            is_real_gui_thread(),
            "自启失败后的 allow_incoming = false 保存必须在 GUI 线程执行"
        );
        let mut draft = rt_gui_deny.cached_settings();
        draft.access_policy.allow_incoming = false;
        let opt = bridge_gui_deny
            .save_settings(draft, 3)
            .expect("subsequent GUI allow_incoming = false succeeds on rev 3");
        assert_eq!(opt.revision, 4);
    })
    .join()
    .expect("join GUI deny thread");
    rt.wait_for_settings_saves_idle().await;

    let disk_final = rt.settings_store.load().await.expect("load final settings");
    assert_eq!(disk_final.revision, 4);
    assert!(!disk_final.access_policy.allow_incoming);
    assert!(!rt.host_orchestrator.access_policy().allow_incoming);
    assert_eq!(rt.cached_settings(), disk_final);

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// P1-05 回归测试：并发执行本地关闭 `allow_incoming = false`、切换同账号免密开关与云端设备同步时，
/// `policy_apply_lock` 必须保证 `base_policy` 先更新再发布，绝不允许云端同步用旧策略覆写已关闭的 `allow_incoming`。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cloud_sync_cannot_overwrite_newly_disabled_allow_incoming() {
    use nndesk_application::{
        DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator,
        ports::{
            storage::{AppSettings, SecretVault},
            transport::TransportEndpoint,
        },
    };
    use nndesk_desktop::{
        account_sync::{AccountSyncInit, AccountSyncManager},
        shared_peer::current_device_os,
    };
    use nndesk_domain::{AccessPolicy, EndpointIdentity, StreamProfile};
    use nndesk_infrastructure::{
        DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, SqliteDeviceRepository,
        TomlSettingsStore,
    };
    use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let dir = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vault = Arc::new(EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    ));
    let peer_ep = EndpointIdentity::parse("b".repeat(64)).expect("peer ep");
    let peer_ep_str = peer_ep.as_str().to_owned();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock devices server");
    let server_url = format!("http://{}", listener.local_addr().expect("server addr"));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((mut stream, _)) = res else { break; };
                    let peer_ep = peer_ep_str.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.starts_with("GET /api/v1/auth/me") {
                            serde_json::json!({
                                "id": "u-sync",
                                "username": "sync-race-user",
                                "device_count": 1,
                                "controller_count": 0
                            })
                            .to_string()
                        } else if req.starts_with("POST /api/v1/devices/register") {
                            serde_json::json!({
                                "endpoint_id": peer_ep,
                                "name": "P1-05-Host",
                                "os": "windows",
                                "role": "host",
                                "favorite": false,
                                "wol_mac": null,
                                "wol_broadcast": null,
                                "relay_url": null,
                                "direct_addrs": [],
                                "last_seen_at": "2026-01-01T00:00:00Z",
                                "online": true
                            })
                            .to_string()
                        } else {
                            serde_json::json!({
                                "devices": [{
                                    "endpoint_id": peer_ep,
                                    "name": "Peer-PC",
                                    "os": "windows",
                                    "role": "host",
                                    "online": true,
                                    "favorite": false,
                                    "wol_mac": null,
                                    "wol_broadcast": null,
                                    "direct_addrs": [],
                                    "relay_url": null,
                                    "last_seen_at": "2026-01-01T00:00:00Z"
                                }],
                                "controller_endpoint_ids": []
                            })
                            .to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    let sess_json = serde_json::json!({
        "server_url": server_url,
        "username": "sync-race-user",
        "token": "sync-race-token",
        "relay_url": null
    })
    .to_string();
    vault
        .store_secret("nndesk/account/session/v1", sess_json.as_bytes())
        .await
        .expect("store session");

    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback endpoint"),
    );
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_incoming: true,
                ..AccessPolicy::default()
            },
            HostSessionConfig {
                host_name: "P1-05-Host".to_owned(),
                host_os: current_device_os(),
                capabilities: Default::default(),
                displays: Vec::new(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create orchestrator"),
    );
    let mgr = AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault,
        device_repo: Arc::new(
            SqliteDeviceRepository::open(layout.devices_db_path()).expect("open device repo"),
        ),
        settings_store: Arc::new(TomlSettingsStore::from_layout(&layout)),
        cached_settings: Arc::new(Mutex::new(AppSettings::default())),
        endpoint: Arc::clone(&endpoint),
        host_orchestrator: Arc::clone(&orchestrator),
        initial_policy: AccessPolicy {
            allow_incoming: true,
            ..AccessPolicy::default()
        },
        allow_same_account: true,
        device_name: "P1-05-Host".to_owned(),
        service_host: None,
    })
    .expect("create account manager");
    mgr.restore_saved_session().await;

    // 并发执行：一方将 allow_incoming 设为 false，另一方高频切换同账号开关并触发云端设备同步。
    let disable_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mgr_sync = Arc::clone(&mgr);
    let done_flag = Arc::clone(&disable_done);
    let orch_check = Arc::clone(&orchestrator);
    let sync_task = tokio::spawn(async move {
        for i in 0..20 {
            let _ = mgr_sync.set_allow_same_account_control(i % 2 == 0);
            let _ = mgr_sync.sync_devices().await;
            if done_flag.load(std::sync::atomic::Ordering::Acquire) {
                assert!(
                    !orch_check.access_policy().allow_incoming,
                    "allow_incoming 关闭后，并发云端同步绝不得恢复 allow_incoming = true"
                );
            }
        }
    });

    mgr.update_base_policy_and_name(
        AccessPolicy {
            allow_incoming: false,
            ..AccessPolicy::default()
        },
        "P1-05-Host".to_owned(),
    )
    .expect("disable allow_incoming succeeds");
    disable_done.store(true, std::sync::atomic::Ordering::Release);

    sync_task.await.expect("join concurrent sync task");
    assert!(
        !orchestrator.access_policy().allow_incoming,
        "最终有效策略必须保持 allow_incoming = false"
    );

    let _ = stop_tx.send(());
    let _ = srv_task.await;
    mgr.shutdown().await;
    endpoint
        .shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown endpoint");
}

/// P2-01 回归测试：`auto_apply_advertised_relay` 在持有 `settings_save_lock` 后、读取磁盘设置前，
/// 必须先排空 `settings_save_queue` 中已提交的 GUI 修改，防止后台中继自动切换导致 GUI 修改因 CAS 冲突丢失。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_apply_advertised_relay_drains_queued_gui_saves_before_cas_save() {
    use nndesk_application::ports::transport::TransportEndpoint;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    rt.account_sync.attach_desktop_runtime(&rt);
    let bridge = rt.ui_bridge();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock auth server");
    let server_url = format!("http://{}", listener.local_addr().expect("server addr"));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let local_ep_str = rt.endpoint.local_endpoint_id().as_str().to_owned();
    let srv_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((mut stream, _)) = res else { break; };
                    let local_ep = local_ep_str.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.starts_with("GET /api/v1/health") {
                            serde_json::json!({
                                "status": "ok",
                                "version": "1.0.0",
                                "relay_url": "https://advertised-relay.example.com",
                                "embedded_relay_enabled": true,
                                "registration_mode": "open"
                            }).to_string()
                        } else if req.starts_with("POST /api/v1/auth/login") {
                            serde_json::json!({
                                "token": "p2-01-token",
                                "expires_at": "2099-01-01T00:00:00Z",
                                "user": { "id": "u-p2-01", "username": "p2-01-user" }
                            }).to_string()
                        } else if req.starts_with("POST /api/v1/devices/register") {
                            serde_json::json!({
                                "endpoint_id": local_ep,
                                "name": "Gui-Queued-Edit",
                                "os": "windows",
                                "role": "host",
                                "favorite": false,
                                "wol_mac": null,
                                "wol_broadcast": null,
                                "relay_url": "https://advertised-relay.example.com",
                                "direct_addrs": [],
                                "last_seen_at": "2026-01-01T00:00:00Z",
                                "online": true
                            }).to_string()
                        } else {
                            serde_json::json!({
                                "devices": [],
                                "controller_endpoint_ids": []
                            }).to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    // 1. 使用门控失败的 AutoStartPort 让一笔非 GUI 保存持有 settings_save_lock 并停在门控处（不写盘、不消费队列）。
    let (auto_start, entered_rx, release_tx) = ControlledFailingAutoStart::fail_after_gate();
    rt.prefs.set_auto_start_for_test(Arc::new(auto_start));

    let bridge_blocker = Arc::clone(&bridge);
    let mut blocker_draft = rt.cached_settings();
    blocker_draft.launch_on_startup = true;
    let blocker_thread = std::thread::spawn(move || {
        assert!(!is_real_gui_thread());
        bridge_blocker.save_settings(blocker_draft, 0)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("off-GUI blocker holds settings_save_lock");

    // 2. 在锁被占用期间启动 login，使其作为 FIFO Waiter #1 停在 auto_apply_advertised_relay 的 settings_save_lock 上。
    let rt_login = Arc::clone(&rt);
    let url_for_login = server_url.clone();
    let login_task = tokio::spawn(async move {
        rt_login
            .account_sync
            .login(&url_for_login, "p2-01-user", "secret")
            .await
    });
    while !rt.account_sync.snapshot().signed_in {
        if login_task.is_finished() {
            let res = login_task.await.expect("join finished login");
            panic!("login 在进入 settings_save_lock 前意外结束：{res:?}");
        }
        tokio::task::yield_now().await;
    }
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // 3. 在 GUI 线程入队一笔修改 device_name 的设置保存（expected_revision = 0），其后台 drain 任务排在 login 之后。
    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread());
        let mut draft = rt_gui.cached_settings();
        draft.device_name = "Gui-Queued-Edit".to_owned();
        let opt = bridge_gui
            .save_settings(draft, 0)
            .expect("GUI edit enqueues");
        assert_eq!(opt.revision, 1);
    })
    .join()
    .expect("join GUI enqueue thread");

    // 4. 放行非 GUI 门控：login 先拿到 settings_save_lock 并调用 auto_apply_advertised_relay；
    //    必须先排空 GUI 队列保存 "Gui-Queued-Edit" (rev 1)，再保存自定义中继 (rev 2)。
    release_tx.send(()).expect("release blocker");
    let blocker_res = blocker_thread.join().expect("join blocker");
    assert!(blocker_res.is_err());

    login_task
        .await
        .expect("join login")
        .expect("login succeeds");
    rt.wait_for_settings_saves_idle().await;

    let final_disk = rt.settings_store.load().await.expect("load final settings");
    assert_eq!(
        final_disk.device_name, "Gui-Queued-Edit",
        "GUI 队列中的设备名修改绝不能因 CAS 冲突丢失"
    );
    assert_eq!(
        final_disk.relay_policy,
        RelayPolicy::Custom(vec!["https://advertised-relay.example.com".to_owned()]),
        "自建中继自动切换必须基于排空后的最新修订继续生效"
    );
    assert_eq!(final_disk.revision, 2);

    let _ = stop_tx.send(());
    let _ = srv_task.await;
    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// P2 回归：中继写盘与 GUI 自启乐观事务交错时，提交流程不得把未确认的自启翻转写入基线；
/// 后续 GUI 写盘与磁盘重读双失败后，缓存和 `last_confirmed` 必须保留原始自启值及新中继策略。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_apply_advertised_relay_never_commits_optimistic_autostart_to_rollback_baseline() {
    use nndesk_application::ports::transport::TransportEndpoint;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    rt.account_sync.attach_desktop_runtime(&rt);
    let bridge = rt.ui_bridge();

    // 建立 rev = 1 的已确认基线：DefaultN0 且未启用自启。
    assert!(!is_real_gui_thread(), "基线建立必须在非 GUI 线程执行");
    let mut baseline = rt.cached_settings();
    baseline.relay_policy = RelayPolicy::DefaultN0;
    baseline.launch_on_startup = false;
    let baseline_revision = baseline.revision;
    let confirmed = bridge
        .save_settings(baseline, baseline_revision)
        .expect("confirmed baseline save");
    let confirmed_revision = confirmed.revision;
    let initial_launch_on_startup = confirmed.launch_on_startup;
    assert!(!initial_launch_on_startup);
    assert_eq!(confirmed.relay_policy, RelayPolicy::DefaultN0);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock auth server");
    let server_url = format!("http://{}", listener.local_addr().expect("server addr"));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let local_ep_str = rt.endpoint.local_endpoint_id().as_str().to_owned();
    let srv_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((mut stream, _)) = res else { break; };
                    let local_ep = local_ep_str.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.starts_with("GET /api/v1/health") {
                            serde_json::json!({
                                "status": "ok",
                                "version": "1.0.0",
                                "relay_url": "https://p2-autostart-relay.example.com",
                                "embedded_relay_enabled": true,
                                "registration_mode": "open"
                            }).to_string()
                        } else if req.starts_with("POST /api/v1/auth/login") {
                            serde_json::json!({
                                "token": "p2-autostart-token",
                                "expires_at": "2099-01-01T00:00:00Z",
                                "user": { "id": "u-p2-autostart", "username": "p2-autostart-user" }
                            }).to_string()
                        } else if req.starts_with("POST /api/v1/devices/register") {
                            serde_json::json!({
                                "endpoint_id": local_ep,
                                "name": "P2-Autostart-Host",
                                "os": "windows",
                                "role": "host",
                                "favorite": false,
                                "wol_mac": null,
                                "wol_broadcast": null,
                                "relay_url": "https://p2-autostart-relay.example.com",
                                "direct_addrs": [],
                                "last_seen_at": "2026-01-01T00:00:00Z",
                                "online": true
                            }).to_string()
                        } else {
                            serde_json::json!({
                                "devices": [],
                                "controller_endpoint_ids": []
                            }).to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    // GUI 队列保存会在自启前置应用处暂停；放行后必须能成功应用自启，才能继续验证磁盘失败回滚。
    let (auto_start, autostart_entered_rx, release_autostart_tx) = GatedRecordingAutoStart::gated();
    let auto_start = Arc::new(auto_start);
    let auto_start_port: Arc<dyn AutoStartPort> = auto_start.clone();
    rt.prefs.set_auto_start_for_test(auto_start_port);

    // 在中继完成初始队列排空、尚未写盘时暂停，方便在同一修订窗口插入真实 GUI 自启事务。
    let (relay_save_entered_tx, relay_save_entered_rx) = mpsc::channel();
    let (release_relay_save_tx, release_relay_save_rx) = mpsc::channel();
    let release_relay_save_rx = Mutex::new(release_relay_save_rx);
    rt.account_sync
        .set_advertised_relay_save_hook_for_test(Some(Arc::new(move || {
            relay_save_entered_tx
                .send(())
                .expect("notify relay save gate entered");
            release_relay_save_rx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .recv_timeout(Duration::from_secs(5))
                .expect("release relay save gate");
        })));
    let _relay_hook_guard = AdvertisedRelaySaveHookGuard(Arc::clone(&rt));

    let rt_login = Arc::clone(&rt);
    let url_for_login = server_url.clone();
    let login_task = tokio::spawn(async move {
        rt_login
            .account_sync
            .login(&url_for_login, "p2-autostart-user", "secret")
            .await
    });
    relay_save_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("relay save pauses after draining the settings queue");

    // 真实 GUI 路径先保留 rev = 1 的确认基线，再把自启乐观翻转及 rev = 2 草稿入队。
    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "自启翻转必须走真实 GUI 乐观路径");
        let mut draft = rt_gui.cached_settings();
        assert_eq!(draft.revision, confirmed_revision);
        assert_eq!(draft.relay_policy, RelayPolicy::DefaultN0);
        draft.launch_on_startup = !initial_launch_on_startup;
        let optimistic = bridge_gui
            .save_settings(draft, confirmed_revision)
            .expect("optimistic GUI autostart toggle enqueues");
        assert_eq!(optimistic.revision, confirmed_revision + 1);
        assert_eq!(optimistic.launch_on_startup, !initial_launch_on_startup);
    })
    .join()
    .expect("join GUI autostart toggle");
    assert_eq!(
        rt.cached_settings().launch_on_startup,
        !initial_launch_on_startup
    );
    assert_eq!(
        rt.last_confirmed_settings().launch_on_startup,
        initial_launch_on_startup,
        "GUI 入队不得改写预翻转确认基线"
    );

    // 放行中继写盘；GUI 后台任务取得串行锁后会在自启门控处暂停，此时中继提交已经完成。
    release_relay_save_tx
        .send(())
        .expect("release relay disk save");
    autostart_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("queued GUI save pauses before its disk write");
    let relay_saved = rt
        .settings_store
        .load()
        .await
        .expect("load successfully saved relay settings");
    let settings_path = layout.settings_path();
    let backup_toml = std::fs::read(&settings_path).expect("backup relay-saved settings.toml");

    // 让排队 GUI 写盘与失败后的权威重读都失败，强制回滚使用 `last_confirmed`。
    std::fs::remove_file(&settings_path).expect("remove relay-saved settings.toml");
    std::fs::create_dir(&settings_path).expect("block settings.toml with dir");
    release_autostart_tx
        .send(())
        .expect("release queued GUI autostart apply");
    tokio::time::timeout(Duration::from_secs(10), rt.wait_for_settings_saves_idle())
        .await
        .expect("queued GUI failure and rollback settle");

    // 先恢复现场并加入后台任务，再统一断言，避免失败时留下门控或服务器任务。
    std::fs::remove_dir(&settings_path).expect("remove blocking dir");
    std::fs::write(&settings_path, backup_toml).expect("restore relay-saved settings.toml");
    login_task
        .await
        .expect("join login")
        .expect("login succeeds");
    let _ = stop_tx.send(());
    let _ = srv_task.await;

    let expected_relay_policy =
        RelayPolicy::Custom(vec!["https://p2-autostart-relay.example.com".to_owned()]);
    assert_eq!(relay_saved.revision, confirmed_revision + 1);
    assert_eq!(relay_saved.relay_policy, expected_relay_policy);
    assert_eq!(
        relay_saved.launch_on_startup, initial_launch_on_startup,
        "中继落盘回执必须保留已确认自启值"
    );

    let cached = rt.cached_settings();
    assert_eq!(
        cached.launch_on_startup, initial_launch_on_startup,
        "双失败回滚不得恢复失败的 GUI 乐观自启翻转"
    );
    assert_eq!(cached.relay_policy, expected_relay_policy);
    assert_eq!(cached.revision, relay_saved.revision);
    let last_confirmed = rt.last_confirmed_settings();
    assert_eq!(
        last_confirmed.launch_on_startup, initial_launch_on_startup,
        "中继提交绝不能把乐观自启草稿提升为 last_confirmed"
    );
    assert_eq!(last_confirmed.relay_policy, expected_relay_policy);
    assert!(
        !auto_start
            .is_enabled()
            .expect("read recorded auto_start state"),
        "GUI 写盘失败后必须回滚 OS 自启状态"
    );

    rt.account_sync
        .set_advertised_relay_save_hook_for_test(None);
    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// P1 回归：磁盘写入失败且权威重读也失败时，缓存完整 `AppSettings`、有效被控策略、设备名、
/// 主题与修订号必须全部回滚到 `last_confirmed`，且后续保存不得携带失败草稿的脏修改。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_persistence_failure_rolls_back_cache_and_runtime_to_last_confirmed() {
    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    let cmd_rx = rt.take_window_command_receiver().expect("window cmd rx");
    let bridge = rt.ui_bridge();

    // 1. 在非 GUI 线程建立已确认落盘的权威基线（rev = 1）。
    assert!(!is_real_gui_thread(), "基线建立必须在非 GUI 线程执行");
    let mut base = rt.cached_settings();
    base.device_name = "Confirmed-Host".to_owned();
    base.access_policy.allow_incoming = false;
    base.theme = ThemePreference::Light;
    base.launch_on_startup = false;
    let base_saved = bridge
        .save_settings(base, 0)
        .expect("baseline save succeeds");
    assert_eq!(base_saved.revision, 1);
    let confirmed = rt.cached_settings();
    assert_eq!(confirmed.revision, 1);
    assert_eq!(confirmed.device_name, "Confirmed-Host");
    assert!(!confirmed.access_policy.allow_incoming);
    assert_eq!(confirmed.theme, ThemePreference::Light);
    assert_eq!(rt.host_orchestrator.host_name(), "Confirmed-Host");
    assert!(!rt.host_orchestrator.access_policy().allow_incoming);
    while cmd_rx.try_recv().is_ok() {}

    // 2. 用门控失败的 autostart 占住 settings_save_lock，确保能先观察 GUI 乐观状态再触发后台失败。
    let (auto_start, entered_rx, release_tx) = ControlledFailingAutoStart::fail_after_gate();
    rt.prefs.set_auto_start_for_test(Arc::new(auto_start));
    let bridge_blocker = Arc::clone(&bridge);
    let mut blocker_draft = rt.cached_settings();
    blocker_draft.launch_on_startup = true;
    let blocker_thread = std::thread::spawn(move || {
        assert!(!is_real_gui_thread());
        bridge_blocker.save_settings(blocker_draft, 1)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("off-GUI blocker holds settings_save_lock");

    // 将 settings.toml 临时替换为目录，使后续写盘与权威重读同时发生 I/O 异常。
    let settings_path = layout.settings_path();
    let backup_toml = std::fs::read(&settings_path).expect("backup settings.toml");
    std::fs::remove_file(&settings_path).expect("remove settings.toml");
    std::fs::create_dir(&settings_path).expect("block settings.toml with dir");

    // 3. GUI 线程提交一笔修改策略、设备名与主题的乐观保存（rev 1 -> 2）。
    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "失败回滚测试必须走 GUI 路径");
        let mut draft = rt_gui.cached_settings();
        draft.device_name = "Failed-Draft-Host".to_owned();
        draft.access_policy.allow_incoming = true;
        draft.theme = ThemePreference::Dark;
        let optimistic = bridge_gui
            .save_settings(draft, 1)
            .expect("optimistic GUI save enqueues");
        assert_eq!(optimistic.revision, 2);
    })
    .join()
    .expect("join GUI enqueue thread");

    // 乐观阶段确认草稿已进入缓存与被控编排器，随后放行 blocker 触发真实失败路径。
    assert_eq!(rt.cached_settings().revision, 2);
    assert_eq!(rt.cached_settings().device_name, "Failed-Draft-Host");
    assert!(rt.cached_settings().access_policy.allow_incoming);
    assert!(rt.host_orchestrator.access_policy().allow_incoming);
    assert_eq!(rt.host_orchestrator.host_name(), "Failed-Draft-Host");

    release_tx.send(()).expect("release blocker autostart gate");
    let blocker_res = blocker_thread.join().expect("join blocker");
    assert!(blocker_res.is_err(), "blocker autostart 失败应返回错误");

    rt.wait_for_settings_saves_idle().await;

    // 4. 写盘与重读同时失败后，必须完整回滚到 last_confirmed（而非仅改 revision）。
    let rolled_back = rt.cached_settings();
    assert_eq!(
        rolled_back, confirmed,
        "缓存 AppSettings 必须完整回滚到 last_confirmed"
    );
    assert_eq!(rolled_back.revision, 1);
    assert_eq!(rolled_back.device_name, "Confirmed-Host");
    assert!(!rolled_back.access_policy.allow_incoming);
    assert_eq!(rolled_back.theme, ThemePreference::Light);
    assert_eq!(rt.host_orchestrator.host_name(), "Confirmed-Host");
    assert!(
        !rt.host_orchestrator.access_policy().allow_incoming,
        "有效被控策略必须回滚为拒绝入站"
    );

    let cmds: Vec<_> = cmd_rx.try_iter().collect();
    assert!(
        cmds.iter().any(|cmd| matches!(
            cmd,
            WindowCommand::RefreshAllThemes {
                preference: ThemePreference::Light,
                reduce_motion: false,
            }
        )),
        "双失败回滚后必须广播 last_confirmed 的 Light 主题"
    );
    assert!(
        cmds.iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "双失败回滚后必须通知 UI 刷新快照"
    );
    assert!(
        cmds.iter()
            .any(|cmd| matches!(cmd, WindowCommand::SettingsSaveFailed(_))),
        "双失败回滚后必须向控制台报告真实保存失败原因"
    );

    // 解除磁盘阻塞并恢复权威 settings.toml（rev = 1）。
    std::fs::remove_dir(&settings_path).expect("remove blocking dir");
    std::fs::write(&settings_path, &backup_toml).expect("restore settings.toml");

    // 5. 后续保存只能基于 last_confirmed，不得混入 Failed-Draft-Host / allow_incoming = true。
    assert!(
        !is_real_gui_thread(),
        "磁盘恢复后的后续保存必须在非 GUI 线程执行"
    );
    let mut next = rt.cached_settings();
    assert_eq!(next.revision, 1);
    next.theme = ThemePreference::Dark;
    let after_failure = bridge
        .save_settings(next, 1)
        .expect("subsequent save succeeds after full rollback");
    assert_eq!(after_failure.revision, 2);
    assert_eq!(after_failure.device_name, "Confirmed-Host");
    assert!(!after_failure.access_policy.allow_incoming);
    assert_eq!(after_failure.theme, ThemePreference::Dark);
    assert!(!rt.host_orchestrator.access_policy().allow_incoming);
    assert_eq!(rt.host_orchestrator.host_name(), "Confirmed-Host");

    let disk_final = rt.settings_store.load().await.expect("load final settings");
    assert_eq!(disk_final, after_failure);

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// P1 并发回归：回滚穿插 GUI 乐观事务后，冲突重试绝不能用事务前的旧缓存恢复已被拒绝的
/// `access_policy` 或设备名；观察点同时证明整个乐观事务连续持有 `settings_save_queue`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_rollback_and_gui_retry_never_resurrect_rejected_access_policy() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let _gui_guard = GuiThreadTestGuard::acquire();
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    let bridge = rt.ui_bridge();

    // 基线 rev = 1 允许入站；外部权威写入随后将 rev = 2 拒绝入站，但暂不更新桌面缓存。
    assert!(!is_real_gui_thread(), "基线建立必须在非 GUI 线程执行");
    let mut baseline = rt.cached_settings();
    baseline.device_name = "Stale-Allowed-Host".to_owned();
    baseline.access_policy.allow_incoming = true;
    baseline.launch_on_startup = false;
    let baseline_saved = bridge
        .save_settings(baseline, 0)
        .expect("baseline save succeeds");
    assert_eq!(baseline_saved.revision, 1);

    let external_store = TomlSettingsStore::from_layout(&layout);
    let mut rejected_draft = rt
        .settings_store
        .load()
        .await
        .expect("load baseline from disk");
    rejected_draft.device_name = "Rejected-Host".to_owned();
    rejected_draft.access_policy.allow_incoming = false;
    let rejected = external_store
        .save_if_revision_matches(&rejected_draft, 1)
        .await
        .expect("external authoritative rejection");
    assert_eq!(rejected.revision, 2);
    assert!(!rejected.access_policy.allow_incoming);
    assert!(rt.cached_settings().access_policy.allow_incoming);

    // 占住 settings_save_lock，确保 GUI 事务后的后台落盘不会干扰确定性的回滚编排。
    let (auto_start, entered_rx, release_tx) = ControlledFailingAutoStart::fail_after_gate();
    rt.prefs.set_auto_start_for_test(Arc::new(auto_start));
    let bridge_blocker = Arc::clone(&bridge);
    let mut blocker_draft = rt.cached_settings();
    blocker_draft.launch_on_startup = true;
    let blocker_thread = std::thread::spawn(move || {
        assert!(!is_real_gui_thread());
        bridge_blocker.save_settings(blocker_draft, 1)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("off-GUI blocker holds settings_save_lock");

    // 观察点在修订检查后尝试立即回滚。正确实现持有队列锁，try_restore 必然返回 false；
    // 若事务在检查后提前解锁，回滚会成功穿插，随后旧实现可能用 prev_cached 恢复 allow_incoming = true。
    let rolled_back_during_gui = Arc::new(AtomicBool::new(false));
    let hook_rt = Arc::clone(&rt);
    let hook_rejected = rejected.clone();
    let hook_flag = Arc::clone(&rolled_back_during_gui);
    rt.set_gui_optimistic_transaction_hook_for_test(Some(Arc::new(move || {
        let restored = hook_rt.try_restore_confirmed_settings_for_test(hook_rejected.clone());
        hook_flag.store(restored, Ordering::SeqCst);
    })));
    let _hook_guard = GuiOptimisticHookGuard(Arc::clone(&rt));

    let rt_gui = Arc::clone(&rt);
    let bridge_gui = Arc::clone(&bridge);
    let gui_result = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "并发回滚测试必须走 GUI 路径");
        let mut draft = rt_gui.cached_settings();
        assert_eq!(draft.revision, 1);
        draft.device_name = "Gui-Draft-Host".to_owned();
        draft.access_policy.allow_incoming = true;
        bridge_gui.save_settings(draft, 1)
    })
    .join()
    .expect("join GUI optimistic transaction");
    rt.set_gui_optimistic_transaction_hook_for_test(None);

    let rolled_during_gui = rolled_back_during_gui.load(Ordering::SeqCst);
    // 新实现下观察点被队列锁挡在事务外，这里在事务结束后代替后台 worker 完成同一次权威回滚。
    // 旧实现下回滚已在事务中穿插完成，不再重复执行，以保留并暴露其脏策略投影。
    let restored_after_save = if rolled_during_gui {
        true
    } else {
        rt.try_restore_confirmed_settings_for_test(rejected.clone())
    };

    // 使用事务前的 revision 发起冲突重试；它不得重新应用已被权威配置拒绝的允许入站策略。
    let rt_retry = Arc::clone(&rt);
    let bridge_retry = Arc::clone(&bridge);
    let retry_result = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_real_gui_thread(), "冲突重试必须走 GUI 路径");
        let mut draft = rt_retry.cached_settings();
        draft.device_name = "Stale-Retry-Host".to_owned();
        draft.access_policy.allow_incoming = true;
        bridge_retry.save_settings(draft, 1)
    })
    .join()
    .expect("join GUI conflict retry");

    let cached_after_retry = rt.cached_settings();
    let policy_after_retry = rt.host_orchestrator.access_policy();
    let host_after_retry = rt.host_orchestrator.host_name();

    // 先完整释放门控并排空后台任务，再统一断言，避免失败时留下阻塞线程污染其他测试。
    release_tx.send(()).expect("release blocker autostart gate");
    let blocker_result = blocker_thread.join().expect("join blocker");
    rt.wait_for_settings_saves_idle().await;

    assert!(
        !rolled_during_gui,
        "回滚不得穿插进 GUI 修订检查与乐观入队之间"
    );
    assert!(restored_after_save, "测试必须完成一次权威回滚编排");
    assert!(
        gui_result.is_ok(),
        "连续持锁的 GUI 乐观事务应在回滚前完成入队"
    );
    assert!(
        retry_result.is_err(),
        "基于已回滚修订的过期重试必须被修订检查拒绝"
    );
    assert_eq!(cached_after_retry.revision, 2);
    assert_eq!(cached_after_retry.device_name, "Rejected-Host");
    assert!(!cached_after_retry.access_policy.allow_incoming);
    assert!(
        !policy_after_retry.allow_incoming,
        "冲突重试绝不能用旧 prev_cached 恢复已被拒绝的 allow_incoming = true"
    );
    assert_eq!(host_after_retry, "Rejected-Host");
    assert!(blocker_result.is_err());

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}
