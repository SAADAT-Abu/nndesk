//! `#118` BLOCKER-1 回归测试：跨进程共享视口账本路径决策、首次装服务镜像交接/取消清理、
//! `active_record_count` 查询与 `MacPowerControl::with_viewport_fit_controller` 对称注入。
//!
//! 全部基于 `tempfile::tempdir()` 与纯内存 `FakeBackend`，绝不触碰宿主机真实窗口或 `%ProgramData%`。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::ports::system::MobileViewportFitParams;
use nndesk_infrastructure::{
    DisconnectOutcome, HostViewportFitController, InfraError, MacPowerControl, OwnerKind,
    WindowFitBackend, WindowRect, WindowState, resolve_shared_viewport_ledger_path_with_inputs,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 持锁期间撤销的新会话不得迟到接管、改窗或移除恢复记录。
#[test]
fn app_viewport_rechecks_authorization_after_waiting_for_ledger() -> TestResult {
    use nndesk_application::{NativeWindowHandle, WindowInstanceToken};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    let directory = tempfile::tempdir()?;
    let backend = FakeWindowBackend::single(7, WindowRect::new(10, 20, 1200, 800));
    let controller = Arc::new(HostViewportFitController::with_backend_and_path(
        backend.clone(),
        directory.path().join("ledger.json"),
    ));
    let owner = ("peer:session".to_owned(), 1);
    let token = WindowInstanceToken {
        handle: NativeWindowHandle(7),
        pid: 9001,
        process_create_time_100ns: 1,
        class_name: "test".into(),
    };
    controller.open_app_windows(owner.clone())?;
    controller.resize_app_window(&owner, &token, 800, 600)?;
    let placed = backend.rect(7);

    for operation in 0..3 {
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let holding_controller = Arc::clone(&controller);
        let holding_owner = owner.clone();
        let holder = std::thread::spawn(move || {
            holding_controller
                .open_app_windows_if(holding_owner, || {
                    locked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    false
                })
                .unwrap()
        });
        locked_rx.recv()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_controller = Arc::clone(&controller);
        let worker_owner = owner.clone();
        let worker_token = token.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            match operation {
                0 => !worker_controller
                    .open_app_windows_if(("other".into(), 1), || {
                        !worker_cancelled.load(Ordering::Acquire)
                    })
                    .unwrap(),
                1 => worker_controller
                    .resize_app_window_if(&worker_owner, &worker_token, 400, 300, || {
                        !worker_cancelled.load(Ordering::Acquire)
                    })
                    .unwrap()
                    .is_none(),
                _ => worker_controller
                    .restore_app_window_if(&worker_owner, &worker_token, || {
                        !worker_cancelled.load(Ordering::Acquire)
                    })
                    .unwrap()
                    .is_none(),
            }
        });
        ready_rx.recv()?;
        cancelled.store(true, Ordering::Release);
        release_tx.send(())?;
        assert!(!holder.join().unwrap());
        assert!(worker.join().unwrap());
        assert_eq!(backend.rect(7), placed);
        assert_eq!(controller.active_record_count(), 1);
    }
    Ok(())
}

struct FakeWindowBackend {
    windows: Mutex<BTreeMap<u64, WindowState>>,
}

impl FakeWindowBackend {
    fn single(id: u64, rect: WindowRect) -> Arc<Self> {
        let mut windows = BTreeMap::new();
        windows.insert(
            id,
            WindowState {
                pid: 9001,
                rect,
                maximized: false,
                minimized: false,
            },
        );
        Arc::new(Self {
            windows: Mutex::new(windows),
        })
    }

    fn rect(&self, id: u64) -> WindowRect {
        self.windows.lock().unwrap().get(&id).unwrap().rect
    }
}

impl WindowFitBackend for FakeWindowBackend {
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(self.windows.lock().unwrap().keys().next().copied())
    }

    fn window_state(&self, id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(self.windows.lock().unwrap().get(&id).copied())
    }

    fn set_rect(&self, id: u64, rect: WindowRect) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.rect = rect;
        }
        Ok(())
    }

    fn restore_normal(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            (s.maximized, s.minimized) = (false, false);
        }
        Ok(())
    }

    fn set_maximized(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.maximized = true;
        }
        Ok(())
    }

    fn set_minimized(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.minimized = true;
        }
        Ok(())
    }

    fn send_zoom_steps(&self, _id: u64, _delta: i32) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 验证共享账本路径解析：生产默认用户/服务目录合流 `%ProgramData%\nnDesk\host`，不可写回退，隔离目录独立。
#[test]
fn shared_viewport_ledger_path_merges_default_roots_and_isolates_custom_dirs() -> TestResult {
    let user_def = Path::new(r"C:\Users\alice\.nndesk");
    let svc_def = Path::new(r"C:\ProgramData\nnDesk\host");
    let iso_dir = Path::new(r"C:\Temp\isolated-test");

    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(Path::new("c:/users/alice/.nndesk/")),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        svc_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(svc_def),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        svc_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(user_def),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            false,
        )?,
        user_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(iso_dir),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        iso_dir.join("viewport_ledger.json")
    );
    Ok(())
}

/// 用子进程独立指定可写的临时 ProgramData，复现已装服务的机器上隔离账本误写真实服务目录的问题。
#[cfg(windows)]
#[test]
fn isolated_handoff_does_not_write_to_available_service_dir() -> TestResult {
    const CHILD: &str = "NNDESK_TEST_ISOLATED_HANDOFF_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir()?;
        let service = root.path().join("nnDesk").join("host");
        fs::create_dir_all(&service)?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "isolated_handoff_does_not_write_to_available_service_dir",
            ])
            .env(CHILD, "1")
            .env("ProgramData", root.path())
            .env_remove("NNDESK_CONFIG_ROOT")
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(fs::read_dir(service)?.next().is_none());
        return Ok(());
    }

    let isolated = tempfile::tempdir()?;
    let primary = isolated.path().join("viewport_ledger.json");
    let backend = FakeWindowBackend::single(7, WindowRect::new(60, 60, 1600, 960));
    let ctrl = HostViewportFitController::with_backend_and_path(backend, primary.clone());
    ctrl.apply(MobileViewportFitParams {
        enabled: true,
        canvas_width_pt: 412,
        canvas_height_pt: 915,
        device_pixel_ratio_x100: 100,
        is_tablet: false,
        font_zoom_delta: 0,
        force_restore_all: false,
    })?;
    assert_eq!(
        ctrl.begin_service_handoff(OwnerKind::HostService, None)?,
        Some(primary)
    );
    Ok(())
}

/// 验证首次装服务时的镜像交接落盘、取消交接清理镜像、服务态无闪回接手与 `MacPowerControl` 对称注入。
#[test]
fn first_time_service_handoff_mirrors_to_shared_path_and_cleans_up_on_cancel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let user_ledger = dir.path().join("user_dir").join("viewport_ledger.json");
    let shared_dir = dir.path().join("shared_service_host");
    fs::create_dir_all(&shared_dir)?;
    let mirror_path = shared_dir.join("viewport_ledger.json");

    let orig = WindowRect::new(60, 60, 1600, 960);
    let backend = FakeWindowBackend::single(7, orig);
    let user_ctrl = HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::UserWorker,
        user_ledger,
        Duration::from_millis(20),
    )
    .with_handoff_mirror_path(mirror_path.clone());

    let params = MobileViewportFitParams {
        enabled: true,
        canvas_width_pt: 412,
        canvas_height_pt: 915,
        device_pixel_ratio_x100: 100,
        is_tablet: false,
        font_zoom_delta: 0,
        force_restore_all: false,
    };
    assert!(user_ctrl.apply(params)?.active);
    assert_eq!(user_ctrl.active_record_count(), 1);
    assert_eq!(backend.rect(7).width, 412);

    // 首次交接：原子镜像落盘至共享路径，且用户态随后断连绝不闪回。
    assert_eq!(
        user_ctrl.begin_service_handoff(OwnerKind::HostService, Some(10_000))?,
        Some(mirror_path.clone())
    );
    assert!(mirror_path.exists());
    assert_eq!(
        user_ctrl.on_session_disconnected(true, None)?,
        DisconnectOutcome::Nothing
    );
    assert_eq!(backend.rect(7).width, 412);

    // 取消交接：未接手的镜像文件同步清理，重新发起交接后由服务态接手。
    user_ctrl.cancel_service_handoff()?;
    assert!(!mirror_path.exists());
    assert_eq!(
        user_ctrl.begin_service_handoff(OwnerKind::HostService, Some(10_000))?,
        Some(mirror_path.clone())
    );

    let service_ctrl = Arc::new(HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::HostService,
        mirror_path.clone(),
        Duration::from_millis(20),
    ));
    assert_eq!(service_ctrl.startup_self_heal()?.adopted, 1);
    assert_eq!(service_ctrl.active_record_count(), 1);
    assert_eq!(backend.rect(7).width, 412);

    let mac = MacPowerControl::new().with_viewport_fit_controller(Arc::clone(&service_ctrl));
    assert_eq!(mac.viewport_fit_controller().active_record_count(), 1);
    Ok(())
}
