//! M5 Session 0 安全持久化 `--terminal-helper` 守护、防 `SYSTEM` 提权门禁、
//! UAC/锁屏跨 `--worker` 重建终端存活及看门狗虚拟屏/默认麦克风恢复集成测试。
//!
//! @author kongweiguang

#[cfg(windows)]
#[path = "suites/m5_named_pipe_ipc.rs"]
mod m5_named_pipe_ipc;

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::{AudioDeviceBrief, VirtualDisplayMode};
use nndesk_host::{
    HostRunMode, Session0Supervisor, SupervisorConfig, TerminalHelperSpawner, TerminalPipeManifest,
    build_terminal_pipe_sddl, is_non_system_interactive_user_sid, parse_cli_args,
};
use nndesk_infrastructure::{
    DesktopKind, InfraError, ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend,
    WINDOWS_DEFAULT_DESKTOP,
};
use tokio_util::sync::CancellationToken;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

#[derive(Default)]
struct CountingVddAndMic {
    vdd_restores: AtomicUsize,
    mic_restores: AtomicUsize,
}

impl VirtualDisplayPort for CountingVddAndMic {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            slot: 0,
            mode: VirtualDisplayMode::Extend,
            token: "vdd-m5".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.vdd_restores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl AudioEndpointPort for CountingVddAndMic {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn activate_virtual_mic_as_default(
        &self,
        _preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        Ok(None)
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        self.mic_restores.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

struct MockProcess {
    pid: u32,
    session_id: u32,
    desktop: String,
    alive: Arc<AtomicBool>,
    terminates: Arc<AtomicUsize>,
}

impl ManagedWorkerProcess for MockProcess {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn session_id(&self) -> u32 {
        self.session_id
    }

    fn desktop(&self) -> &str {
        &self.desktop
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn terminate(&mut self, _deadline: Duration) -> Result<(), InfraError> {
        self.alive.store(false, Ordering::SeqCst);
        self.terminates.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MockSessionBackend {
    snapshot: Mutex<SessionSnapshot>,
    next_pid: AtomicU32,
    worker_spawns: AtomicUsize,
    latest_worker_alive: Mutex<Option<Arc<AtomicBool>>>,
}

impl MockSessionBackend {
    fn new(initial: SessionSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(initial),
            next_pid: AtomicU32::new(2000),
            worker_spawns: AtomicUsize::new(0),
            latest_worker_alive: Mutex::new(None),
        }
    }

    fn set_snapshot(&self, next: SessionSnapshot) {
        *self.snapshot.lock().unwrap_or_else(|p| p.into_inner()) = next;
    }

    fn crash_active_worker(&self) {
        if let Some(alive) = self
            .latest_worker_alive
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            alive.store(false, Ordering::SeqCst);
        }
    }
}

impl SessionSupervisorBackend for MockSessionBackend {
    fn query_session(&self) -> SessionSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError> {
        self.worker_spawns.fetch_add(1, Ordering::SeqCst);
        let alive = Arc::new(AtomicBool::new(true));
        *self
            .latest_worker_alive
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&alive));
        Ok(Box::new(MockProcess {
            pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
            session_id,
            desktop: desktop.to_owned(),
            alive,
            terminates: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

struct MockTerminalHelperSpawner {
    logged_in_sid: Mutex<Option<String>>,
    spawns: AtomicUsize,
    terminates: Arc<AtomicUsize>,
}

impl MockTerminalHelperSpawner {
    fn new(initial_sid: Option<&str>) -> Self {
        Self {
            logged_in_sid: Mutex::new(initial_sid.map(str::to_owned)),
            spawns: AtomicUsize::new(0),
            terminates: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn set_logged_in_sid(&self, sid: Option<&str>) {
        *self.logged_in_sid.lock().unwrap_or_else(|p| p.into_inner()) = sid.map(str::to_owned);
    }
}

impl TerminalHelperSpawner for MockTerminalHelperSpawner {
    fn query_logged_in_user_sid(&self, _session_id: u32) -> Option<String> {
        let raw = self
            .logged_in_sid
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        is_non_system_interactive_user_sid(&raw).then_some(raw)
    }

    fn spawn_terminal_helper(
        &self,
        session_id: u32,
        user_sid: &str,
        _pipe_name: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, AppError> {
        if !is_non_system_interactive_user_sid(user_sid) {
            return Err(AppError::PermissionDenied("blocked privilege sid".into()));
        }
        self.spawns.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(MockProcess {
            pid: 9900 + session_id,
            session_id,
            desktop: WINDOWS_DEFAULT_DESKTOP.to_owned(),
            alive: Arc::new(AtomicBool::new(true)),
            terminates: Arc::clone(&self.terminates),
        }))
    }
}

/// 验证 CLI `--terminal-helper` 参数解析与 SID/SDDL 防 `SYSTEM` 提权门禁。
#[test]
fn session0_sid_and_sddl_gate_blocks_system_and_service_escalation() -> TestResult {
    let parsed = parse_cli_args([
        "--terminal-helper",
        "--session-id",
        "2",
        "--terminal-pipe",
        r"\\.\pipe\nndesk-term-test",
        "--user-sid",
        "S-1-5-21-100-200-300-1001",
    ])?;
    assert_eq!(
        parsed.mode,
        HostRunMode::RunTerminalHelper {
            session_id: 2,
            pipe_name: r"\\.\pipe\nndesk-term-test".to_owned(),
            user_sid: "S-1-5-21-100-200-300-1001".to_owned(),
        }
    );

    let forbidden = [
        "S-1-5-18",
        "s-1-5-18",
        "S-1-5-19",
        "S-1-5-20",
        "S-1-1-0",
        "S-1-5-32-544",
        "S-1-5-80-12345",
        "S-1-5-90-0-1",
        "S-1-5-96-0-1",
        "S-1-5-21-100-200-300-1001)(A;;GA;;;WD",
        "",
    ];
    for bad in forbidden {
        assert!(
            !is_non_system_interactive_user_sid(bad),
            "必须拦截高危或非法 SID: {bad}"
        );
        assert!(build_terminal_pipe_sddl(bad).is_err());
    }

    // CLI 传 SYSTEM SID 也必须在参数解析层直接拦截！
    assert!(
        parse_cli_args([
            "--terminal-helper",
            "--session-id",
            "1",
            "--terminal-pipe",
            r"\\.\pipe\nndesk-bad",
            "--user-sid",
            "S-1-5-18",
        ])
        .is_err()
    );

    let valid = "S-1-5-21-24819283-99182736-11223344-1001";
    assert!(is_non_system_interactive_user_sid(valid));
    assert_eq!(
        build_terminal_pipe_sddl(valid)?,
        format!("D:P(A;;GA;;;SY)(A;;GA;;;{valid})")
    );
    Ok(())
}

/// 验证 `Session0Supervisor`：
/// 1) 锁屏无用户或 `S-1-5-18` (`SYSTEM`) 时绝不派生 `--terminal-helper`；
/// 2) 真实用户登录后派生 `--terminal-helper`，弹 UAC/锁屏触发 `--worker` 桌面切换重建时保持终端存活；
/// 3) `--worker` 崩溃时同时回滚虚拟显示器与默认麦克风端点，用户注销时立即回收 `--terminal-helper`。
#[tokio::test]
async fn supervisor_preserves_terminal_helper_across_uac_restarts_blocks_system_and_restores_mic()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let guards = Arc::new(CountingVddAndMic::default());
    let backend = Arc::new(MockSessionBackend::new(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::SecureWinlogon,
        session_locked: true,
    }));
    let helper_spawner = Arc::new(MockTerminalHelperSpawner::new(Some("S-1-5-18")));
    let supervisor = Session0Supervisor::new(
        Arc::clone(&backend) as Arc<dyn SessionSupervisorBackend>,
        Arc::clone(&guards) as Arc<dyn VirtualDisplayPort>,
        SupervisorConfig {
            poll_interval: Duration::from_millis(25),
            worker_stop_timeout: Duration::from_millis(200),
            initial_restart_backoff: Duration::from_millis(20),
            max_restart_backoff: Duration::from_millis(80),
            shutdown_budget: Duration::from_secs(1),
        },
    )
    .with_audio_endpoint(Arc::clone(&guards) as Arc<dyn AudioEndpointPort>)
    .with_terminal_helper(
        Arc::clone(&helper_spawner) as Arc<dyn TerminalHelperSpawner>,
        tmp.path().to_path_buf(),
    );

    let wake = supervisor.wake_handle();
    let cancel = CancellationToken::new();
    let sup_cancel = cancel.clone();
    let sup_task = tokio::spawn(async move { supervisor.run(sup_cancel).await });

    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(helper_spawner.spawns.load(Ordering::SeqCst), 0);
    assert!(TerminalPipeManifest::read_validated(tmp.path(), 1).is_none());

    let user_sid = "S-1-5-21-1111-2222-3333-1001";
    helper_spawner.set_logged_in_sid(Some(user_sid));
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    });
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(helper_spawner.spawns.load(Ordering::SeqCst), 1);
    assert!(TerminalPipeManifest::read_validated(tmp.path(), 1).is_some());

    // 弹 UAC 安全桌面 -> 返回 Default：--worker 与 --terminal-helper 均保持常驻不断线、绝不被杀死！
    let spawns_before_uac = backend.worker_spawns.load(Ordering::SeqCst);
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::SecureWinlogon,
        session_locked: false,
    });
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(70)).await;
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    });
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(
        backend.worker_spawns.load(Ordering::SeqCst),
        spawns_before_uac
    );
    assert_eq!(helper_spawner.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(helper_spawner.terminates.load(Ordering::SeqCst), 0);

    // 模拟 --worker 异常崩溃：监管器必须同步还原虚拟屏与默认麦克风。
    let vdd_before = guards.vdd_restores.load(Ordering::SeqCst);
    let mic_before = guards.mic_restores.load(Ordering::SeqCst);
    backend.crash_active_worker();
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(guards.vdd_restores.load(Ordering::SeqCst) > vdd_before);
    assert!(guards.mic_restores.load(Ordering::SeqCst) > mic_before);

    // 用户注销：立即回收 --terminal-helper 并清理管道清单。
    helper_spawner.set_logged_in_sid(None);
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(helper_spawner.terminates.load(Ordering::SeqCst), 1);
    assert!(TerminalPipeManifest::read_validated(tmp.path(), 1).is_none());

    cancel.cancel();
    sup_task.await??;
    Ok(())
}

/// 验证 terminal-helper 依赖的用户环境块与工作目录诚实指向真实用户而非 `systemprofile`，
/// 且锁屏态查询失败（Unknown）不得被当成已解锁放行。
#[test]
fn terminal_helper_user_environment_rejects_systemprofile_and_unknown_lock_state() {
    use nndesk_infrastructure::platform::{
        win_session::{SessionLockState, parse_session_lock_state},
        win_user_process::{
            UserEnvironmentSnapshot, ensure_session_unlocked_for_launch,
            resolve_user_working_directory, validate_user_environment,
        },
    };

    let good = UserEnvironmentSnapshot::from_entries(vec![
        ("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned()),
        (
            "APPDATA".to_owned(),
            r"C:\Users\alice\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Users\alice\AppData\Local".to_owned(),
        ),
        (
            "TEMP".to_owned(),
            r"C:\Users\alice\AppData\Local\Temp".to_owned(),
        ),
    ]);
    assert!(validate_user_environment(&good).is_ok());
    assert_eq!(
        resolve_user_working_directory(
            None,
            std::path::Path::new(r"C:\Windows\System32\cmd.exe"),
            &good,
        )
        .expect("真实用户目录兜底工作目录"),
        std::path::PathBuf::from(r"C:\Users\alice")
    );

    let bad = UserEnvironmentSnapshot::from_entries(vec![
        (
            "USERPROFILE".to_owned(),
            r"C:\Windows\System32\config\systemprofile".to_owned(),
        ),
        (
            "APPDATA".to_owned(),
            r"C:\Windows\System32\config\systemprofile\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Windows\System32\config\systemprofile\AppData\Local".to_owned(),
        ),
    ]);
    assert!(validate_user_environment(&bad).is_err());

    assert_eq!(parse_session_lock_state(0, 0), SessionLockState::Unknown);
    assert!(ensure_session_unlocked_for_launch(SessionLockState::Unknown).is_err());
    assert!(ensure_session_unlocked_for_launch(SessionLockState::Unlocked).is_ok());
}
