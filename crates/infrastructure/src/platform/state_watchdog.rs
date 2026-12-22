//! 跨平台进程强杀毫秒级系统状态自愈看门狗（`--state-watchdog <parent_pid> <state_dir>`）。
//! Windows 用 `OpenProcess(SYNCHRONIZE) + WaitForMultipleObjects`，Unix 用父子匿名管道 `EOF` + `kill(pid, 0)`；
//! 宿主崩溃或被强杀时毫秒级唤醒还原光标、三级保底点亮物理屏并还原 macOS ColorSync Gamma。
//!
//! @author kongweiguang

#[path = "state_watchdog_os.rs"]
mod state_watchdog_os;

use std::{
    collections::BTreeSet,
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Mutex, OnceLock},
};

use serde::{Deserialize, Serialize};
use state_watchdog_os::{
    WatchdogChildHandle, execute_idempotent_emergency_heal_with,
    restore_os_cursor_and_gamma_unconditionally, signal_clean_disarm_and_reap,
    spawn_watchdog_child, wait_for_parent_death_or_disarm,
};

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 命令行首参标志：将当前二进制切换为超轻量父进程状态自愈看门狗模式。
pub const STATE_WATCHDOG_CLI_FLAG: &str = "--state-watchdog";

/// 跨进程状态看门狗持久化清单文件名（位于 `<state_dir>/state_watchdog.json`）。
pub const STATE_WATCHDOG_MANIFEST_FILENAME: &str = "state_watchdog.json";

/// 需要跨进程强杀守护的会话级全局状态类别。
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize)]
pub enum WatchdogGuardReason {
    /// Windows 通过 CCD 关断物理显示器输出信号（`PrivacyTakeover` / `SuperScreenExclusive`）。
    WindowsCcdDisplayOff,
    /// Windows 软件黑幕布模式下通过 `MagShowSystemCursor(FALSE)` 全局隐藏了物理光标。
    WindowsSystemCursorHidden,
    /// macOS 通过 `CGSetDisplayTransferByTable` 将物理屏 Gamma LUT 置零或后台隐藏了光标。
    MacGammaOrCursorHidden,
    /// 供跨进程集成测试验证真实强杀唤醒自愈而无需触碰宿主机物理屏幕/鼠标的安全探针原因。
    SimulatedGlobalMutationProbe,
}

/// 持久化在 `<state_dir>/state_watchdog.json` 的看门狗守护清单。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StateWatchdogManifest {
    pub parent_pid: u32,
    pub active_reasons: BTreeSet<WatchdogGuardReason>,
}

/// 解析后的 `--state-watchdog <parent_pid> <state_dir>` 命令行参数值对象。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateWatchdogCliArgs {
    pub parent_pid: u32,
    pub state_dir: PathBuf,
}

/// 计算指定状态根目录下看门狗持久化清单文件的完整路径。
pub fn state_watchdog_manifest_path(state_dir: &Path) -> PathBuf {
    state_dir.join(STATE_WATCHDOG_MANIFEST_FILENAME)
}

/// 构造统一的 `state_watchdog` 系统控制错误对象。
fn wd_err(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "state_watchdog",
        reason: reason.into(),
    }
}

/// 纯函数解析命令行参数切片是否匹配 `<exe> --state-watchdog <parent_pid> <state_dir>`。
pub fn parse_state_watchdog_args<I, S>(args: I) -> Option<StateWatchdogCliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let (_exe, flag) = (it.next()?, it.next()?);
    if flag.as_ref() != STATE_WATCHDOG_CLI_FLAG {
        return None;
    }
    let parent_pid = it
        .next()?
        .as_ref()
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&p| p > 0)?;
    let dir_raw = it.next()?;
    let dir = dir_raw.as_ref().trim();
    (!dir.is_empty()).then(|| StateWatchdogCliArgs {
        parent_pid,
        state_dir: PathBuf::from(dir),
    })
}

/// 供 `nndesk-desktop` / `nndesk-host` 的 `main.rs` 首行调用的早退入口：
/// - 命中 `--state-watchdog <parent_pid> <state_dir>` 时立即阻塞监控父进程并在强杀时执行毫秒级自愈，返回 `Some(ExitCode::SUCCESS)`；
/// - 常规启动时零开销返回 `None`。
pub fn maybe_run_state_watchdog_from_args() -> Option<ExitCode> {
    let parsed = parse_state_watchdog_args(env::args())?;
    run_watchdog_child_blocking(parsed.parent_pid, &parsed.state_dir);
    Some(ExitCode::SUCCESS)
}

/// 供无返回值 `fn main()` 组合根一行接入的便捷入口：命中 `--state-watchdog` 时执行完自愈后直接以状态码 0 退出。
pub fn run_state_watchdog_and_exit_if_matched() {
    if maybe_run_state_watchdog_from_args().is_some() {
        std::process::exit(0);
    }
}

/// 宿主侧按需拉起与引用计数管理 `--state-watchdog` 守护子进程的线程安全控制器。
pub struct StateWatchdogController {
    executable_override: Option<PathBuf>,
    state_dir: PathBuf,
    inner: Mutex<ControllerInner>,
}

#[derive(Default)]
struct ControllerInner {
    active_reasons: BTreeSet<WatchdogGuardReason>,
    running_child: Option<WatchdogChildHandle>,
}

static GLOBAL_WATCHDOG: OnceLock<Mutex<Option<StateWatchdogController>>> = OnceLock::new();

impl StateWatchdogController {
    /// 使用指定状态目录与当前进程自身可执行文件构造看门狗控制器。
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            executable_override: None,
            state_dir,
            inner: Mutex::new(ControllerInner::default()),
        }
    }

    /// 显式指定看门狗子进程可执行文件路径与状态目录（供跨进程强杀集成测试精确注入）。
    pub fn with_executable_and_dir(executable: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            executable_override: Some(executable),
            state_dir,
            inner: Mutex::new(ControllerInner::default()),
        }
    }

    /// 登记一项即将生效的会话级全局状态修改：先原子落盘 `state_watchdog.json`，再按需拉起 `--state-watchdog` 守护子进程。
    pub fn arm_reason(&self, reason: WatchdogGuardReason) -> Result<(), InfraError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| wd_err("The controller lock is poisoned"))?;
        guard.active_reasons.insert(reason);
        save_watchdog_manifest(
            &self.state_dir,
            &StateWatchdogManifest {
                parent_pid: std::process::id(),
                active_reasons: guard.active_reasons.clone(),
            },
        )?;
        if guard
            .running_child
            .as_mut()
            .is_some_and(|h| matches!(h.child.try_wait(), Ok(Some(_)) | Err(_)))
        {
            guard.running_child = None;
        }
        if guard.running_child.is_none() {
            let exe = match &self.executable_override {
                Some(p) => p.clone(),
                None => env::current_exe()
                    .map_err(|e| InfraError::storage_io("Reading the binary path", e))?,
            };
            guard.running_child = Some(spawn_watchdog_child(&exe, &self.state_dir)?);
        }
        Ok(())
    }

    /// 解除一项已正常还原的全局状态；当全部原因清空时，先原子删除 `state_watchdog.json` 再优雅通知看门狗子进程静默退出。
    pub fn disarm_reason(&self, reason: WatchdogGuardReason) -> Result<(), InfraError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| wd_err("The controller lock is poisoned"))?;
        guard.active_reasons.remove(&reason);
        if guard.active_reasons.is_empty() {
            remove_watchdog_manifest(&self.state_dir)?;
            if let Some(mut handle) = guard.running_child.take() {
                signal_clean_disarm_and_reap(&mut handle);
            }
            return Ok(());
        }
        save_watchdog_manifest(
            &self.state_dir,
            &StateWatchdogManifest {
                parent_pid: std::process::id(),
                active_reasons: guard.active_reasons.clone(),
            },
        )
    }

    /// 查询当前处于激活受保护态的原因集合快照。
    pub fn active_reasons(&self) -> BTreeSet<WatchdogGuardReason> {
        self.inner
            .lock()
            .map(|g| g.active_reasons.clone())
            .unwrap_or_default()
    }
}

/// 为进程全局默认状态看门狗绑定自定义状态目录（组合根初始化时可选调用）。
pub fn configure_global_state_watchdog_dir(state_dir: PathBuf) {
    let slot = GLOBAL_WATCHDOG.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(StateWatchdogController::new(state_dir));
    }
}

/// 在进程全局默认看门狗上激活指定保护原因（若未显式绑定目录则自动解析 `DataDirLayout::resolve_default`）。
pub fn arm_global_state_watchdog(reason: WatchdogGuardReason) -> Result<(), InfraError> {
    with_global_watchdog(|ctrl| ctrl.arm_reason(reason))
}

/// 在进程全局默认看门狗上解除指定保护原因。
pub fn disarm_global_state_watchdog(reason: WatchdogGuardReason) -> Result<(), InfraError> {
    with_global_watchdog(|ctrl| ctrl.disarm_reason(reason))
}

/// 查询全局看门狗指定保护原因当前是否已布防，供显影取消时保留既有光标/Gamma 保护责任。
pub fn is_global_state_watchdog_armed(reason: WatchdogGuardReason) -> bool {
    GLOBAL_WATCHDOG
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|guard| {
            guard
                .as_ref()
                .map(|controller| controller.active_reasons().contains(&reason))
        })
        .unwrap_or(false)
}

/// 冷启动二次幂等自愈入口：先原子摘除残留 `state_watchdog.json`，再防重入恢复系统光标、物理屏拓扑与 macOS Gamma。
pub fn recover_lingering_global_state_on_startup(state_dir: &Path) -> Result<bool, InfraError> {
    recover_lingering_global_state_with_custom_healer(state_dir, None)
}

/// 支持注入测试自定义还原钩子的冷启动自愈执行器（先移除清单再执行带 `AtomicBool` 防重入守卫的恢复）。
pub fn recover_lingering_global_state_with_custom_healer(
    state_dir: &Path,
    custom_healer: Option<&mut dyn FnMut()>,
) -> Result<bool, InfraError> {
    let is_custom = custom_healer.is_some();
    let manifest = load_watchdog_manifest(state_dir)?;
    let had_manifest = manifest.is_some();
    if let Some(ref m) = manifest {
        // 先移除磁盘清单再执行自愈，配合 HealReentrancyGuard 双重阻断重入递归。
        remove_watchdog_manifest(state_dir)?;
        execute_idempotent_emergency_heal_with(state_dir, &m.active_reasons, custom_healer);
    } else if !is_custom {
        restore_os_cursor_and_gamma_unconditionally();
    }
    Ok(had_manifest)
}

/// 看门狗子进程核心阻塞等待与唤醒自愈入口。
pub fn run_watchdog_child_blocking(parent_pid: u32, state_dir: &Path) {
    let clean_disarmed = wait_for_parent_death_or_disarm(parent_pid);
    if clean_disarmed && load_watchdog_manifest(state_dir).ok().flatten().is_none() {
        return;
    }
    let Some(manifest) = load_watchdog_manifest(state_dir).ok().flatten() else {
        return;
    };
    let _ = remove_watchdog_manifest(state_dir);
    if !manifest.active_reasons.is_empty() {
        execute_idempotent_emergency_heal_with(state_dir, &manifest.active_reasons, None);
    }
}

/// 获取或懒初始化进程全局看门狗控制器并在其上执行闭包。
fn with_global_watchdog(
    f: impl FnOnce(&StateWatchdogController) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let slot = GLOBAL_WATCHDOG.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| wd_err("The global state watchdog lock is poisoned"))?;
    if guard.is_none() {
        let root = DataDirLayout::resolve_default()
            .map(|d| d.root().to_path_buf())
            .unwrap_or_else(|_| env::temp_dir().join("nndesk-watchdog"));
        *guard = Some(StateWatchdogController::new(root));
    }
    guard.as_ref().map_or(Ok(()), f)
}

/// 从 `<state_dir>/state_watchdog.json` 读取持久化守护清单；文件不存在时返回 `Ok(None)`。
fn load_watchdog_manifest(state_dir: &Path) -> Result<Option<StateWatchdogManifest>, InfraError> {
    let path = state_watchdog_manifest_path(state_dir);
    ensure_regular_or_missing(&path)?;
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(InfraError::storage_io(
                "Reading the state watchdog manifest",
                err,
            ));
        }
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|e| wd_err(format!("Failed to parse the state watchdog manifest: {e}")))
}

/// 将看门狗守护清单原子写入 `<state_dir>/state_watchdog.json`。
pub fn save_watchdog_manifest(
    state_dir: &Path,
    manifest: &StateWatchdogManifest,
) -> Result<(), InfraError> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|e| {
        wd_err(format!(
            "Failed to serialize the state watchdog manifest: {e}"
        ))
    })?;
    atomic_write_file(&state_watchdog_manifest_path(state_dir), &bytes)
}

/// 幂等删除 `<state_dir>/state_watchdog.json` 守护清单文件。
fn remove_watchdog_manifest(state_dir: &Path) -> Result<(), InfraError> {
    let path = state_watchdog_manifest_path(state_dir);
    ensure_regular_or_missing(&path)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io(
            "Cleaning up the state watchdog manifest",
            err,
        )),
    }
}
