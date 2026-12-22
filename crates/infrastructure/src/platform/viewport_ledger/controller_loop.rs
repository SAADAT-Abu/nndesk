//! `HostViewportFitController` 的后台定时轮询驱动（250~500ms 焦点跟踪与 `poll`）及跨进程共享账本路径解析。
//!
//! 设计要点：
//! - 使用 `(Mutex<bool>, Condvar)` 作为可瞬时唤醒的停止信号：`Drop` 或 `begin_service_handoff` 停止轮询线程
//!   在 `< 1ms` 内退出，绝不卡顿退出或交接路径；
//! - 当账本无活跃记录且无待触发截止时刻，或进入交接冻结态时，后台轮询线程自动优雅退出，空载零线程零 CPU；
//! - Windows 下优先将账本落盘于用户态与 `LocalSystem` 服务态共享且已配置 ACL 的 `%ProgramData%\nnDesk\host`
//!   （当该目录已存在且当前进程可写时），解决用户态/服务态账本路径分裂导致的 `HostServiceTakeover` 闪回问题。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_application::ports::system::MobileViewportFitParams;

use super::{
    LedgerConfig, LedgerOwner, OwnerKind, RecoveryReport, ViewportLedger, WindowFitBackend,
    WindowRect, create_window_fit_backend,
};
use crate::{
    error::InfraError,
    paths::DataDirLayout,
    platform::win_display_mode::{
        PhysicalDpiRestoreReport, recover_physical_display_dpi_on_startup,
    },
};

/// 默认活动窗口就地自适应账本文件名（位于配置数据目录下）。
pub const VIEWPORT_LEDGER_FILENAME: &str = "viewport_ledger.json";

const MIN_FIT_WIDTH: i32 = 360;
const MIN_FIT_HEIGHT: i32 = 480;
const MAX_FIT_WIDTH: i32 = 3840;
const MAX_FIT_HEIGHT: i32 = 2160;

/// 返回配置根目录下活动窗口就地自适应账本文件的完整路径。
pub fn viewport_ledger_path(config_root: &Path) -> PathBuf {
    config_root.join(VIEWPORT_LEDGER_FILENAME)
}

/// 根据移动端画布参数与当前窗口起点计算目标落位矩形（macOS 保持逻辑 pt，Windows 按设备像素比换算物理 px）。
pub fn compute_mobile_target_rect(
    origin_x: i32,
    origin_y: i32,
    params: &MobileViewportFitParams,
    scale_by_dpr: bool,
) -> WindowRect {
    let dpr_x100 = u64::from(params.device_pixel_ratio_x100.clamp(100, 400));
    let scale = |pt: u32| -> i32 {
        let raw = if scale_by_dpr {
            (u64::from(pt).saturating_mul(dpr_x100) + 50) / 100
        } else {
            u64::from(pt)
        };
        raw.min(i32::MAX as u64) as i32
    };
    WindowRect {
        x: origin_x,
        y: origin_y,
        width: scale(params.canvas_width_pt).clamp(MIN_FIT_WIDTH, MAX_FIT_WIDTH),
        height: scale(params.canvas_height_pt).clamp(MIN_FIT_HEIGHT, MAX_FIT_HEIGHT),
    }
}

/// 冷启动扫描并自愈崩溃残留的活动窗口账本；若账本文件不存在，零系统窗口 API 调用直接返回空报告。
pub fn recover_viewport_ledger_on_startup(
    ledger_path: &Path,
    owner_kind: OwnerKind,
) -> Result<RecoveryReport, InfraError> {
    if !ledger_path.exists() {
        return Ok(RecoveryReport::default());
    }
    let backend = create_window_fit_backend();
    let owner = LedgerOwner::new(owner_kind, format!("startup-heal-{}", std::process::id()));
    let started = ViewportLedger::start(
        ledger_path,
        owner,
        LedgerConfig::for_current_platform(),
        backend.as_ref(),
        current_unix_ms(),
    )?;
    Ok(started.report)
}

/// 冷启动一站式自愈入口：同时恢复崩溃遗留的物理屏系统 DPI 缩放与活动窗口自适应账本（两者互不阻断）。
pub fn recover_host_display_and_viewport_on_startup(
    config_root: &Path,
    owner_kind: OwnerKind,
) -> Result<(PhysicalDpiRestoreReport, RecoveryReport), InfraError> {
    let dpi_res = recover_physical_display_dpi_on_startup(config_root);
    let ledger_path = resolve_shared_viewport_ledger_path(Some(config_root))?;
    let viewport_res = recover_viewport_ledger_on_startup(&ledger_path, owner_kind);
    Ok((dpi_res?, viewport_res?))
}

/// 后台焦点跟踪与账本到期轮询默认间隔（300ms，位于 250~500ms 区间，兼顾 1.5s 防抖精度与低 CPU 开销）。
pub const VIEWPORT_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// 供 `HostViewportFitController` 与后台轮询线程共享的核心运行态。
pub(super) struct ControllerShared {
    pub(super) backend: Arc<dyn WindowFitBackend>,
    pub(super) ledger: Mutex<Option<ViewportLedger>>,
    pub(super) poll_interval: Duration,
    stop_signal: (Mutex<bool>, Condvar),
}

impl ControllerShared {
    /// 构造共享状态容器。
    pub(super) fn new(backend: Arc<dyn WindowFitBackend>, poll_interval: Duration) -> Self {
        Self {
            backend,
            ledger: Mutex::new(None),
            poll_interval: poll_interval.max(Duration::from_millis(10)),
            stop_signal: (Mutex::new(false), Condvar::new()),
        }
    }

    /// 清除停止标志，准备启动新一轮后台轮询。
    pub(super) fn reset_stop_signal(&self) {
        if let Ok(mut stopped) = self.stop_signal.0.lock() {
            *stopped = false;
        }
    }

    /// 置位停止标志并立即唤醒正在休眠等待的后台轮询线程。
    pub(super) fn trigger_stop(&self) {
        if let Ok(mut stopped) = self.stop_signal.0.lock() {
            *stopped = true;
        }
        self.stop_signal.1.notify_all();
    }

    /// 等待一个轮询周期；若期间收到停止信号则立即返回 `true`。
    fn wait_interval_or_stopped(&self) -> bool {
        let Ok(guard) = self.stop_signal.0.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        let Ok((guard, _)) = self.stop_signal.1.wait_timeout(guard, self.poll_interval) else {
            return true;
        };
        *guard
    }
}

/// 后台轮询线程句柄托管器（同一控制器最多存在一条活跃轮询线程）。
#[derive(Default)]
pub(super) struct PollerSlot {
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PollerSlot {
    /// 若后台轮询线程未运行或已退出，则拉起新线程周期性采集前台窗口并驱动 `ViewportLedger::poll`。
    pub(super) fn ensure_running(&self, shared: &Arc<ControllerShared>) {
        let Ok(mut slot) = self.thread.lock() else {
            return;
        };
        if let Some(existing) = slot.as_ref() {
            if !existing.is_finished() {
                return;
            }
            if let Some(finished) = slot.take() {
                let _ = finished.join();
            }
        }
        shared.reset_stop_signal();
        let worker_shared = Arc::clone(shared);
        match thread::Builder::new()
            .name("nndesk-viewport-poller".to_owned())
            .spawn(move || run_poller_loop(&worker_shared))
        {
            Ok(handle) => {
                *slot = Some(handle);
            }
            Err(err) => {
                tracing::warn!(error = %err, "启动视口自适应后台轮询线程失败");
            }
        }
    }

    /// 立即通知并回收后台轮询线程（用于交接冻结、主动退出或 `Drop`）。
    pub(super) fn stop(&self, shared: &ControllerShared) {
        shared.trigger_stop();
        if let Ok(mut slot) = self.thread.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
    }
}

/// 后台轮询主循环：每轮采集当前前台窗口更新 1.5s 切窗防抖，并驱动到期防抖/15s 断网宽限还原。
fn run_poller_loop(shared: &ControllerShared) {
    while !shared.wait_interval_or_stopped() {
        let (should_sample_fg, should_continue) = match shared.ledger.lock() {
            Ok(guard) => match guard.as_ref() {
                Some(ledger) if !ledger.is_handing_off() => {
                    let active = !ledger.app_restore_exhausted
                        && (!ledger.is_empty() || ledger.next_deadline_ms().is_some());
                    (
                        ledger.app_owner.is_none()
                            && ledger.app_restore.is_none()
                            && !ledger.is_in_disconnect_grace()
                            && !ledger.is_empty(),
                        active,
                    )
                }
                _ => (false, false),
            },
            Err(_) => return,
        };
        if !should_continue {
            return;
        }

        // 在互斥锁外读取前台窗口，避免 macOS AXUIElement 0.15s IPC 超时阻塞并发请求。
        let foreground = if should_sample_fg {
            shared.backend.foreground_window().ok().flatten()
        } else {
            None
        };

        let now_ms = current_unix_ms();
        let Ok(mut guard) = shared.ledger.lock() else {
            return;
        };
        let Some(ledger) = guard.as_mut() else {
            return;
        };
        if ledger.is_handing_off() {
            return;
        }
        if should_sample_fg
            && ledger.app_owner.is_none()
            && ledger.app_restore.is_none()
            && !ledger.is_in_disconnect_grace()
        {
            ledger.set_active_target(foreground, false, now_ms);
        }
        if let Err(err) = ledger.poll(shared.backend.as_ref(), now_ms) {
            tracing::warn!(error = %err, "视口账本后台 poll 还原失败");
        }
        if ledger.is_empty() && ledger.next_deadline_ms().is_none() {
            return;
        }
    }
}

/// 规范化路径以便跨平台大小写/斜杠不敏感比对（仅用于识别常规生产默认配置根目录与镜像路径去重）。
fn normalize_path_for_match(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let unified = stripped.replace('/', "\\");
    unified.trim_end_matches('\\').to_ascii_lowercase()
}

/// 判断两路径在忽略大小写、斜杠方向、`\\?\` 前缀与末尾分隔符后是否等价。
pub(super) fn paths_equivalent(a: &Path, b: &Path) -> bool {
    normalize_path_for_match(a) == normalize_path_for_match(b)
}

/// 纯函数式共享账本路径决策（支持全平台零副作用单元测试）：
/// - 若 `explicit_config_root` 非空且不等于默认用户目录或默认服务目录，则视为显式隔离目录（如测试临时目录），
///   直接落入 `explicit_config_root/viewport_ledger.json`，绝不污染全局目录；
/// - 否则在 `prefer_shared_service_dir && service_dir_writable` 成立时，统一解析至共享服务目录
///   `%ProgramData%\nnDesk\host\viewport_ledger.json`，保障用户态与 `LocalSystem` 服务态读写同一本账本；
/// - 共享目录尚未创建或不可写时，安全回退至 `explicit_config_root` / `env_override` / 默认目录。
pub fn resolve_shared_viewport_ledger_path_with_inputs(
    explicit_config_root: Option<&Path>,
    env_override: Option<&Path>,
    default_user_root: Option<&Path>,
    default_service_root: Option<&Path>,
    prefer_shared_service_dir: bool,
    service_dir_writable: bool,
) -> Result<PathBuf, InfraError> {
    let is_default_prod_root = |root: &Path| {
        default_user_root.is_some_and(|u| paths_equivalent(root, u))
            || default_service_root.is_some_and(|s| paths_equivalent(root, s))
    };

    if let Some(root) = explicit_config_root {
        if !is_default_prod_root(root) {
            return Ok(viewport_ledger_path(root));
        }
        if prefer_shared_service_dir
            && service_dir_writable
            && let Some(svc_root) = default_service_root
        {
            return Ok(viewport_ledger_path(svc_root));
        }
        return Ok(viewport_ledger_path(root));
    }

    if let Some(env_root) = env_override
        && !is_default_prod_root(env_root)
    {
        return Ok(viewport_ledger_path(env_root));
    }
    if prefer_shared_service_dir
        && service_dir_writable
        && let Some(svc_root) = default_service_root
    {
        return Ok(viewport_ledger_path(svc_root));
    }
    env_override
        .or(default_user_root)
        .or(default_service_root)
        .map(viewport_ledger_path)
        .ok_or_else(|| {
            InfraError::invalid_input(
                "viewport_ledger_path",
                "Cannot resolve the default directory of the active window fitting ledger; specify the config root directory explicitly",
            )
        })
}

/// 解析用户态与 Windows `HostService` 共享的受控账本落盘路径（P0-8 / `#118` 根因修复）：
/// - Windows 下若 `explicit_config_root` 为 `None`，或等于默认用户目录/默认服务目录，均视为常规生产态，
///   在 `%ProgramData%\nnDesk\host` 存在且可写时统一落入该共享路径，否则回退 `viewport_ledger_path(root)`；
/// - 唯有非默认的显式隔离目录（如单测临时目录或非默认 `NNDESK_CONFIG_ROOT`）才落入各自隔离路径。
pub fn resolve_shared_viewport_ledger_path(
    explicit_config_root: Option<&Path>,
) -> Result<PathBuf, InfraError> {
    let env_override = std::env::var_os(crate::paths::CONFIG_ROOT_ENV_VAR)
        .map(|raw| raw.to_string_lossy().trim().to_owned())
        .filter(|trimmed| !trimmed.is_empty())
        .map(PathBuf::from);
    let default_user_root =
        DataDirLayout::resolve_with_inputs(None, dirs::home_dir(), cfg!(debug_assertions))
            .ok()
            .map(|layout| layout.root().to_path_buf());
    let program_data = std::env::var_os("ProgramData");
    let default_service_root = DataDirLayout::resolve_windows_service_with_inputs(
        None,
        program_data.as_deref().and_then(|v| v.to_str()),
    )
    .ok()
    .map(|layout| layout.root().to_path_buf());
    // 先按路径判断是否需要共享，隔离目录连写权限探针也不应落入真实的服务目录。
    let resolve = |writable| {
        resolve_shared_viewport_ledger_path_with_inputs(
            explicit_config_root,
            env_override.as_deref(),
            default_user_root.as_deref(),
            default_service_root.as_deref(),
            cfg!(windows),
            writable,
        )
    };
    let candidate = resolve(true)?;
    #[cfg(windows)]
    if let Some(service) = default_service_root.as_deref()
        && candidate
            .parent()
            .is_some_and(|root| paths_equivalent(root, service))
        && !is_dir_writable(service)
    {
        return resolve(false);
    }
    Ok(candidate)
}

/// 检测目标目录是否存在且当前进程可写（用于判断用户态能否共享已配置 ACL 的服务数据目录）。
#[cfg(windows)]
pub(super) fn is_dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".viewport-acl-probe-{}.tmp", std::process::id()));
    match std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 获取当前 Unix 毫秒时间戳。
pub(super) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
