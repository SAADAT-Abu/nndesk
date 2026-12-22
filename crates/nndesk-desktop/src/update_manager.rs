//! NNDesk 桌面端应用内签名自更新管理器（`UpdateManager`）：
//! 负责编译期 Ed25519 公钥信任根校验、启动上次更新失败回显与残留清理、延迟静默检查、
//! 后台清单拉取与验签、可取消的流式下载进度上报、隔离安全解压以及原子替换重启调度。
//!
//! 设计约束：
//! - 严格不在任何 `.await` 点跨协程持有 `std::sync::Mutex` 锁；
//! - 更新公钥通过编译期 `option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64")` 注入，未注入时显式降级为
//!   `unavailable` 只读态，绝不伪造可用状态；
//! - 安装替换在后台阻塞线程中执行，失败时清空失效暂存载荷并切入 `UpdatePhase::Error` 反馈中文原因，绝不提前退出进程。
//!
//! @author kongweiguang

#[path = "update_manager_helpers.rs"]
mod helpers;
#[path = "update_manager_ops.rs"]
mod ops;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::Local;
use crossbeam_channel::Sender;
pub use helpers::{DownloadCancelHandle, apply_silent_check_release, is_silent_check_eligible};
use helpers::{
    MISSING_KEY_UNAVAILABLE_REASON, UpdateTrustConfig, build_initial_state, fetch_latest_release,
    phase_available,
};
use nndesk_application::{UpdatePhase, UpdateStatusSnapshot};
use nndesk_infrastructure::{
    take_last_update_failure_notice,
    updater::{
        CurrentInstallKind, OFFICIAL_RELEASES_PAGE_URL, PreparedUpdatePayload,
        VerifiedUpdateRelease, cleanup_stale_update_files, current_platform_key,
        detect_current_install_kind, open_url_in_browser,
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::runtime::WindowCommand;

/// 编译期注入官方 Ed25519 更新签名公钥（Base64 编码 32 字节）所使用的环境变量名。
pub const UPDATE_PUBLIC_KEY_ENV: &str = "NNDESK_UPDATE_PUBLIC_KEY_BASE64";

/// 应用启动后首次后台静默检查更新的避让延迟（5 秒），避免与首屏渲染争抢资源。
pub const STARTUP_SILENT_CHECK_DELAY: Duration = Duration::from_secs(5);
/// 桌面端长期常驻托盘/后台时的周期性静默检查间隔（6 小时）。
pub const PERIODIC_SILENT_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// 更新管理器内部状态机数据，仅在短临界区内读写，严禁跨 `.await` 持锁。
pub(super) struct UpdateManagerState {
    pub(super) snapshot: UpdateStatusSnapshot,
    pub(super) available_release: Option<VerifiedUpdateRelease>,
    pub(super) prepared_payload: Option<PreparedUpdatePayload>,
    pub(super) download_cancel: Option<Arc<DownloadCancelHandle>>,
    /// 启动维护消费 `last-update-error.txt` 后置位：阻止 5 秒后台静默检查覆写尚未被用户确认的一次性失败回显，
    /// 直至用户主动点击重试检查或发起下载时才清除。
    pub(super) preserve_startup_error: bool,
}

/// 桌面端应用内签名自更新管理器：向 `DesktopUiBridge` 提供纯同步查询与异步任务编排。
pub struct UpdateManager {
    pub(super) updates_root: PathBuf,
    pub(super) runtime_handle: tokio::runtime::Handle,
    pub(super) window_cmd_tx: Sender<WindowCommand>,
    current_version: String,
    pub(super) install_kind: CurrentInstallKind,
    trust_config: Option<UpdateTrustConfig>,
    background_cancel: CancellationToken,
    silent_loop_started: AtomicBool,
    pub(super) state: Mutex<UpdateManagerState>,
}

impl UpdateManager {
    /// 构造应用内更新管理器：探测运行态安装形态、解析编译期 Ed25519 公钥与平台键，
    /// 公钥未配置时进入不可用态，系统包管理器或只读挂载态进入只读提示态。
    pub fn new(
        updates_root: PathBuf,
        runtime_handle: tokio::runtime::Handle,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::new_with_public_key(
            updates_root,
            runtime_handle,
            window_cmd_tx,
            option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64"),
        )
    }

    /// 按显式传入的 Base64 Ed25519 公钥构造更新管理器，供编译期环境注入与确定性集成测试共用同一信任根初始化路径。
    pub fn new_with_public_key(
        updates_root: PathBuf,
        runtime_handle: tokio::runtime::Handle,
        window_cmd_tx: Sender<WindowCommand>,
        raw_public_key: Option<&str>,
    ) -> Arc<Self> {
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let install_kind = detect_current_install_kind();
        let (snapshot, trust_config) = build_initial_state(
            &current_version,
            raw_public_key,
            current_platform_key(),
            &install_kind,
        );
        Arc::new(Self {
            updates_root,
            runtime_handle,
            window_cmd_tx,
            current_version,
            install_kind,
            trust_config,
            background_cancel: CancellationToken::new(),
            silent_loop_started: AtomicBool::new(false),
            state: Mutex::new(UpdateManagerState {
                snapshot,
                available_release: None,
                prepared_payload: None,
                download_cancel: None,
                preserve_startup_error: false,
            }),
        })
    }

    /// 停止后台定时静默检查循环并取消在途更新包下载，供应用退出时无残留回收。
    pub fn shutdown(&self) {
        self.background_cancel.cancel();
        let _ = self.cancel_download();
    }

    /// 执行启动维护：
    /// 1. 优先一次性读取并消费 `last-update-error.txt`（在清理暂存目录之前执行），若存在上次更新失败原因（如 UAC 被取消），
    ///    立即切入 `UpdatePhase::Error` 并发送 `WindowCommand::RefreshConsoleSnapshots` 通知界面回显；
    /// 2. 清理历史 `.old` 备份与过期 `staging/`、`apply/` 暂存目录；
    /// 3. 不阻塞后续后台探测，在正式模式且已配置公钥时启动“延迟 5 秒首次静默检查 + 每 6 小时周期静默检查”循环。
    pub fn run_startup_maintenance(self: &Arc<Self>, enable_silent_check: bool) {
        if let Some(notice) = take_last_update_failure_notice(&self.updates_root) {
            warn!("The last self-update did not finish; showing the error again: {notice}");
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.prepared_payload = None;
                state.preserve_startup_error = true;
                state.snapshot.phase = UpdatePhase::Error { message: notice };
            }
            self.notify_console_refresh();
        }

        cleanup_stale_update_files(&self.updates_root, std::env::current_exe().ok().as_deref());

        if !enable_silent_check {
            return;
        }
        let Some(trust) = self.trust_config.clone() else {
            return;
        };
        if self.silent_loop_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let current_version = self.current_version.clone();
        self.spawn_silent_check_loop_with(
            STARTUP_SILENT_CHECK_DELAY,
            PERIODIC_SILENT_CHECK_INTERVAL,
            move || {
                let trust = trust.clone();
                let current_version = current_version.clone();
                async move { fetch_latest_release(&trust, &current_version).await }
            },
        );
    }

    /// 启动受 `CancellationToken` 管控的后台静默更新检查循环：
    /// 首次等待 `initial_delay` 后执行检查，随后按 `periodic_interval` 固定间隔睡眠重检（避免系统休眠唤醒后并发突发请求）。
    pub fn spawn_silent_check_loop_with<F, Fut>(
        self: &Arc<Self>,
        initial_delay: Duration,
        periodic_interval: Duration,
        mut fetcher: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Option<VerifiedUpdateRelease>, String>> + Send,
    {
        let manager = Arc::clone(self);
        let cancel = self.background_cancel.clone();
        self.runtime_handle.spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(initial_delay) => {}
            }
            manager.run_silent_check_iteration(&mut fetcher).await;

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(periodic_interval) => {}
                }
                manager.run_silent_check_iteration(&mut fetcher).await;
            }
        });
    }

    /// 执行单轮无打扰后台静默探测：不切入 `Checking` 闪烁界面，网络异常仅记日志不打扰用户，发现更高版本时通知界面刷新。
    async fn run_silent_check_iteration<F, Fut>(&self, fetcher: &mut F)
    where
        F: FnMut() -> Fut + Send,
        Fut: std::future::Future<Output = Result<Option<VerifiedUpdateRelease>, String>> + Send,
    {
        if self.background_cancel.is_cancelled() {
            return;
        }
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !state.snapshot.configured
                || state.preserve_startup_error
                || !is_silent_check_eligible(&state.snapshot.phase)
            {
                return;
            }
        }

        let fetched = tokio::select! {
            biased;
            () = self.background_cancel.cancelled() => return,
            res = fetcher() => res,
        };
        match fetched {
            Ok(Some(release)) => {
                if self.background_cancel.is_cancelled() {
                    return;
                }
                let release_ver = release.version.clone();
                let release_tag = release.release_tag.clone();
                let updated = {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let state = &mut *guard;
                    if state.preserve_startup_error {
                        false
                    } else {
                        apply_silent_check_release(
                            &mut state.snapshot.phase,
                            &mut state.available_release,
                            release,
                        )
                    }
                };
                if updated {
                    info!(
                        version = %release_ver,
                        release_tag = %release_tag,
                        "Background silent check found a new version"
                    );
                    self.notify_console_refresh();
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    "Background silent update check failed (keeping the state without disturbing the user): {err}"
                );
            }
        }
    }

    /// 返回当前更新状态只读快照，供设置页与主控制台徽标轮询渲染。
    pub fn status_snapshot(&self) -> UpdateStatusSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
    }

    /// 触发一次异步签名清单检查：防重入，命中新版本切入 `Available`，已是最新切入 `UpToDate`，失败切入 `Error`。
    pub fn check_for_updates(self: &Arc<Self>) -> Result<(), String> {
        let Some(trust) = self.trust_config.clone() else {
            return Err(self.unavailable_reason_or_default());
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Checking => return Ok(()),
                UpdatePhase::Downloading { .. } => {
                    return Err("Downloading the update package. Please wait for the download to finish or cancel it first".to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err(
                        "Installing the update and preparing to restart, please wait".to_owned(),
                    );
                }
                _ => {
                    state.preserve_startup_error = false;
                    state.snapshot.phase = UpdatePhase::Checking;
                    state.available_release = None;
                    state.prepared_payload = None;
                }
            }
        }

        let manager = Arc::clone(self);
        let cancel = self.background_cancel.clone();
        self.runtime_handle.spawn(async move {
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                res = fetch_latest_release(&trust, &manager.current_version) => res,
            };
            {
                let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                if !matches!(state.snapshot.phase, UpdatePhase::Checking) {
                    return;
                }
                match outcome {
                    Ok(Some(release)) => {
                        info!(
                            version = %release.version,
                            release_tag = %release.release_tag,
                            "The update check found a new version"
                        );
                        state.snapshot.phase = phase_available(&release);
                        state.available_release = Some(release);
                        state.prepared_payload = None;
                    }
                    Ok(None) => {
                        let checked_at = Local::now().format("%H:%M:%S").to_string();
                        state.available_release = None;
                        state.prepared_payload = None;
                        state.snapshot.phase = UpdatePhase::UpToDate { checked_at };
                    }
                    Err(message) => {
                        warn!("Failed to check for app updates: {message}");
                        state.snapshot.phase = UpdatePhase::Error { message };
                    }
                }
            }
            manager.notify_console_refresh();
        });
        Ok(())
    }

    /// 调用系统默认浏览器打开官方 GitHub Releases 页面作为手动更新兜底入口。
    pub fn open_releases_page(&self) -> Result<(), String> {
        open_url_in_browser(OFFICIAL_RELEASES_PAGE_URL).map_err(|err| err.to_string())
    }

    /// 推送主控制台状态快照刷新命令，使更新进度与阶段切换实时落到界面。
    pub(super) fn notify_console_refresh(&self) {
        let _ = self
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
    }

    /// 读取不可用态提示文案，确保未配置公钥或非支持平台时向 UI 返回明确中文说明。
    fn unavailable_reason_or_default(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| MISSING_KEY_UNAVAILABLE_REASON.to_owned())
    }
}
