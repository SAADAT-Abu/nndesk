//! `HostPowerControlPort::apply_mobile_viewport_fit` 到 `ViewportLedger` 的线程安全组合桥接。
//!
//! 覆盖 P0-7 / P0-8 / P0-9 全部生命周期闭环：
//! - 后台 300ms 焦点跟踪与 `poll()` 定时驱动，使 1.5s 切窗防抖与 15s 断网宽限期在生产环境真正生效；
//! - `on_session_disconnected(active_client_exit, grace_ms)` 严格区分「网络闪断进 15s 宽限期」与
//!   「客户端主动关闭立即还原」，`on_session_reconnected()` 在宽限期内无感取消还原；
//! - 支持按 `OwnerKind::UserWorker` / `OwnerKind::HostService` 构造及 `begin_service_handoff` /
//!   `cancel_service_handoff`，配合共享受控账本路径消除 `HostServiceTakeover` 窗口闪回；
//! - 提供 `startup_self_heal`、`recover_viewport_ledger_on_startup` 与
//!   `recover_host_display_and_viewport_on_startup` 冷启动崩溃自愈入口。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::system::{MobileViewportFitOutcome, MobileViewportFitParams},
};

pub use super::controller_loop::{
    VIEWPORT_LEDGER_FILENAME, VIEWPORT_POLL_INTERVAL, compute_mobile_target_rect,
    recover_host_display_and_viewport_on_startup, recover_viewport_ledger_on_startup,
    resolve_shared_viewport_ledger_path, resolve_shared_viewport_ledger_path_with_inputs,
    viewport_ledger_path,
};
use super::{
    DEFAULT_DISCONNECT_GRACE_MS, DEFAULT_HANDOFF_TTL_MS, DisconnectOutcome, FitOutcome, FitRequest,
    LedgerConfig, LedgerOwner, OwnerKind, RecoveryReport, RestoreOutcome, ViewportLedger,
    WindowFitBackend, ZOOM_STEP_MAX, ZOOM_STEP_MIN,
    controller_loop::{ControllerShared, PollerSlot, current_unix_ms, paths_equivalent},
    create_window_fit_backend, store,
};
use crate::{error::InfraError, storage::atomic::atomic_write_file};

#[path = "app_windows.rs"]
mod app_windows;

/// 面向 `HostPowerControlPort` 与双被控组合根的线程安全活动窗口自适应控制器。
pub struct HostViewportFitController {
    owner_kind: OwnerKind,
    ledger_path: Option<PathBuf>,
    handoff_mirror_override: Option<PathBuf>,
    mirrored_handoff: Mutex<Option<PathBuf>>,
    shared: Arc<ControllerShared>,
    poller: PollerSlot,
}

impl Default for HostViewportFitController {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HostViewportFitController {
    /// 销毁控制器前瞬时停止后台轮询线程，避免遗留后台线程持有账本锁。
    fn drop(&mut self) {
        self.poller.stop(&self.shared);
    }
}

impl HostViewportFitController {
    /// 构造默认用户态宿主机视口自适应控制器（惰性解析共享账本路径）。
    pub fn new() -> Self {
        Self::for_owner(OwnerKind::UserWorker, None)
    }

    /// 按显式持有者身份（`OwnerKind::UserWorker` / `OwnerKind::HostService`）与可选账本路径构造控制器。
    pub fn for_owner(owner_kind: OwnerKind, ledger_path: Option<PathBuf>) -> Self {
        Self {
            owner_kind,
            ledger_path,
            handoff_mirror_override: None,
            mirrored_handoff: Mutex::new(None),
            shared: Arc::new(ControllerShared::new(
                create_window_fit_backend(),
                VIEWPORT_POLL_INTERVAL,
            )),
            poller: PollerSlot::default(),
        }
    }

    /// 使用注入的窗口后端与账本路径构造，供纯内存隔离测试使用。
    pub fn with_backend_and_path(backend: Arc<dyn WindowFitBackend>, ledger_path: PathBuf) -> Self {
        Self::with_backend_and_options(
            backend,
            OwnerKind::UserWorker,
            ledger_path,
            VIEWPORT_POLL_INTERVAL,
        )
    }

    /// 使用完整注入参数（后端、持有者身份、账本路径与轮询间隔）构造，支持快周期定时回归测试。
    pub fn with_backend_and_options(
        backend: Arc<dyn WindowFitBackend>,
        owner_kind: OwnerKind,
        ledger_path: PathBuf,
        poll_interval: Duration,
    ) -> Self {
        Self {
            owner_kind,
            ledger_path: Some(ledger_path),
            handoff_mirror_override: None,
            mirrored_handoff: Mutex::new(None),
            shared: Arc::new(ControllerShared::new(backend, poll_interval)),
            poller: PollerSlot::default(),
        }
    }

    /// 显式指定提权交接镜像目标路径（用于离线隔离测试首次安装服务镜像落盘与取消回退）。
    pub fn with_handoff_mirror_path(mut self, mirror_path: PathBuf) -> Self {
        self.handoff_mirror_override = Some(mirror_path);
        self
    }

    /// 冷启动初始化与残留自愈：若磁盘存在崩溃残留则立即还原，若存在指向本身份的未过期交接则无闪回接手并启动轮询。
    pub fn startup_self_heal(&self) -> Result<RecoveryReport, InfraError> {
        let path = self.resolve_ledger_path()?;
        if !path.exists() {
            return Ok(RecoveryReport::default());
        }
        let now_ms = current_unix_ms();
        let owner = LedgerOwner::new(self.owner_kind, format!("host-{}", std::process::id()));
        let started = ViewportLedger::start(
            &path,
            owner,
            LedgerConfig::for_current_platform(),
            self.shared.backend.as_ref(),
            now_ms,
        )?;
        let need_poller = !started.ledger.is_empty();
        let report = started.report;
        let mut guard = self.lock_ledger("viewport_startup_self_heal")?;
        *guard = Some(started.ledger);
        drop(guard);
        if need_poller {
            self.poller.ensure_running(&self.shared);
        }
        Ok(report)
    }

    /// 执行移动端活动窗口就地自适应或全量还原，返回协议回执值对象；激活后自动拉起后台 300ms 焦点/到期轮询。
    pub fn apply(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        let now_ms = current_unix_ms();
        let mut guard = self
            .lock_ledger("mobile_viewport_fit")
            .map_err(AppError::from)?;
        self.ensure_started_locked(&mut guard, now_ms)
            .map_err(AppError::from)?;
        let ledger = guard.as_mut().ok_or_else(|| {
            AppError::from(InfraError::SystemControl {
                action: "mobile_viewport_fit",
                reason: "The viewport fitting ledger is not initialized".to_owned(),
            })
        })?;

        if params.force_restore_all || !params.enabled {
            if ledger.is_handing_off() {
                return Ok(MobileViewportFitOutcome {
                    active: false,
                    user_overridden: false,
                    detail: Some("The viewport ledger is being handed over to the elevated service; the flash-back restore was skipped".to_owned()),
                });
            }
            let report = ledger
                .restore_all(self.shared.backend.as_ref(), now_ms)
                .map_err(AppError::from)?;
            let restored = report.count(|outcome| matches!(outcome, RestoreOutcome::Restored));
            let failed = report.count(|outcome| matches!(outcome, RestoreOutcome::Failed(_)));
            let empty_after = ledger.is_empty();
            drop(guard);
            if empty_after {
                self.poller.stop(&self.shared);
            }
            let detail = if failed == 0 {
                Some(format!("Restored {restored} fitted windows"))
            } else {
                Some(format!("Some windows failed to restore ({failed})"))
            };
            return Ok(MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail,
            });
        }

        let Some(window_id) = self
            .shared
            .backend
            .foreground_window()
            .map_err(AppError::from)?
        else {
            return Ok(MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail: Some("There is no active foreground window to fit".to_owned()),
            });
        };
        let (origin_x, origin_y) = self
            .shared
            .backend
            .window_state(window_id)
            .map_err(AppError::from)?
            .map_or((0, 0), |s| (s.rect.x, s.rect.y));
        let target =
            compute_mobile_target_rect(origin_x, origin_y, &params, !cfg!(target_os = "macos"));
        let zoom_steps = if params.font_zoom_delta != 0 {
            let current = ledger
                .record(window_id)
                .map_or(0, |rec| rec.applied_zoom_steps);
            Some(
                current
                    .saturating_add(i32::from(params.font_zoom_delta))
                    .clamp(ZOOM_STEP_MIN, ZOOM_STEP_MAX),
            )
        } else {
            None
        };
        let outcome = ledger
            .fit_window(
                self.shared.backend.as_ref(),
                &FitRequest {
                    window_id,
                    target,
                    zoom_steps,
                },
                now_ms,
            )
            .map_err(AppError::from)?;
        let need_poller = !ledger.is_empty();
        drop(guard);
        if need_poller {
            self.poller.ensure_running(&self.shared);
        }

        Ok(match outcome {
            FitOutcome::Fitted { settled } => MobileViewportFitOutcome {
                active: true,
                user_overridden: false,
                detail: Some(format!(
                    "Fitted the foreground window in place to {}x{}",
                    settled.width, settled.height
                )),
            },
            FitOutcome::YieldedToUser => MobileViewportFitOutcome {
                active: false,
                user_overridden: true,
                detail: Some("The host manually resized the window; geometry control was released automatically".to_owned()),
            },
            FitOutcome::WindowGone => MobileViewportFitOutcome {
                active: false,
                user_overridden: false,
                detail: Some("The target foreground window is closed".to_owned()),
            },
        })
    }

    /// 会话断开通知：
    /// - 若正处于 `HostServiceTakeover` 交接冻结态，静默跳过绝不闪回还原；
    /// - `active_client_exit == true`（收到 `SessionClosing` 主动退出）立即还原并停止轮询；
    /// - `active_client_exit == false`（网络闪断/后台切走）进入默认 15s 宽限期，并由后台轮询到期自动还原。
    pub fn on_session_disconnected(
        &self,
        active_client_exit: bool,
        grace_ms: Option<u64>,
    ) -> Result<DisconnectOutcome, InfraError> {
        let now_ms = current_unix_ms();
        let mut guard = self.lock_ledger("viewport_on_disconnect")?;
        let Some(ledger) = guard.as_mut() else {
            return Ok(DisconnectOutcome::Nothing);
        };
        if ledger.is_handing_off() {
            return Ok(DisconnectOutcome::Nothing);
        }
        let effective_grace = if active_client_exit {
            0
        } else {
            grace_ms.unwrap_or(DEFAULT_DISCONNECT_GRACE_MS)
        };
        let outcome =
            ledger.on_disconnect(self.shared.backend.as_ref(), now_ms, Some(effective_grace))?;
        let keep_polling = matches!(outcome, DisconnectOutcome::Scheduled { .. });
        drop(guard);
        if keep_polling {
            self.poller.ensure_running(&self.shared);
        } else {
            self.poller.stop(&self.shared);
        }
        Ok(outcome)
    }

    /// 宽限期内同一客户端重连恢复：取消 15s 断网宽限倒计时，无缝维持已适配窗口。
    pub fn on_session_reconnected(&self) -> Result<(), InfraError> {
        let mut guard = self.lock_ledger("viewport_on_reconnect")?;
        if let Some(ledger) = guard.as_mut()
            && !ledger.is_handing_off()
        {
            if ledger.app_owner.take().is_some() {
                ledger.restore_all(self.shared.backend.as_ref(), current_unix_ms())?;
            }
            ledger.on_reconnect();
        }
        Ok(())
    }

    /// 发起 `HostServiceTakeover` 跨进程所有权交接（用户态退出让位前调用）：
    /// 立即停止后台轮询并原子落盘交接标记，防止退出清理误触发窗口闪回还原；
    /// 若 Windows 下共享服务目录（如首次提权刚创建的 `%ProgramData%\nnDesk\host`）可写且与当前账本路径不同，
    /// 同步原子镜像写入一份交接账本文件到该共享路径，返回供服务态接手的目标路径。
    pub fn begin_service_handoff(
        &self,
        to: OwnerKind,
        ttl_ms: Option<u64>,
    ) -> Result<Option<PathBuf>, InfraError> {
        self.poller.stop(&self.shared);
        let now_ms = current_unix_ms();
        let mut guard = self.lock_ledger("viewport_begin_handoff")?;
        let Some(ledger) = guard.as_mut() else {
            return Ok(None);
        };
        if ledger.is_empty() {
            return Ok(None);
        }
        ledger.begin_handoff(to, now_ms, ttl_ms.unwrap_or(DEFAULT_HANDOFF_TTL_MS))?;
        let primary_path = ledger.path().to_path_buf();
        if let Some(mirror_path) = self.resolve_handoff_mirror_path(&primary_path) {
            let bytes = std::fs::read(&primary_path).map_err(|err| {
                InfraError::storage_io("Reading the viewport ledger pending mirror handover", err)
            })?;
            atomic_write_file(&mirror_path, &bytes)?;
            if let Ok(mut slot) = self.mirrored_handoff.lock() {
                *slot = Some(mirror_path.clone());
            }
            return Ok(Some(mirror_path));
        }
        Ok(Some(primary_path))
    }

    /// 若提权交接失败或被取消，解除冻结恢复当前持有者控制权，清理尚未被接手的镜像文件并重启后台轮询；
    /// 若发现镜像文件已被目标服务接手（`epoch` 递增或 `owner` 已变更），严禁解冻双写，直接安全退出。
    pub fn cancel_service_handoff(&self) -> Result<(), InfraError> {
        let now_ms = current_unix_ms();
        let mut guard = self.lock_ledger("viewport_cancel_handoff")?;
        let Some(ledger) = guard.as_mut() else {
            return Ok(());
        };
        let local_epoch = ledger.epoch();
        let local_owner = ledger.owner();
        let mirror_path = self.mirrored_handoff.lock().ok().and_then(|mut g| g.take());
        if let Some(ref mp) = mirror_path {
            if let Some(disk) = store::peek(mp)
                && (disk.epoch > local_epoch || disk.owner != *local_owner)
            {
                // 系统服务已正式接手镜像账本，用户进程保持退让绝不再启动轮询或覆盖窗口状态。
                return Ok(());
            }
            let _ = std::fs::remove_file(mp);
        }
        ledger.cancel_handoff(now_ms)?;
        let need_poller = !ledger.is_empty();
        drop(guard);
        if need_poller {
            self.poller.ensure_running(&self.shared);
        }
        Ok(())
    }

    /// 查询当前控制器是否处于交接冻结态。
    pub fn is_handing_off(&self) -> bool {
        self.shared
            .ledger
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(ViewportLedger::is_handing_off))
            .unwrap_or(false)
    }

    /// 查询当前账本待还原窗口数（用于诊断与测试断言）。
    pub fn active_record_count(&self) -> usize {
        self.shared
            .ledger
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|l| l.records().count()))
            .unwrap_or(0)
    }

    /// 获取账本互斥锁守卫。
    fn lock_ledger(
        &self,
        action: &'static str,
    ) -> Result<std::sync::MutexGuard<'_, Option<ViewportLedger>>, InfraError> {
        self.shared
            .ledger
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action,
                reason: "The viewport fitting ledger lock is poisoned".to_owned(),
            })
    }

    /// 在持锁前提下惰性启动 `ViewportLedger`。
    fn ensure_started_locked(
        &self,
        guard: &mut Option<ViewportLedger>,
        now_ms: u64,
    ) -> Result<(), InfraError> {
        if guard.is_none() {
            let path = self.resolve_ledger_path()?;
            let owner = LedgerOwner::new(self.owner_kind, format!("host-{}", std::process::id()));
            let started = ViewportLedger::start(
                &path,
                owner,
                LedgerConfig::for_current_platform(),
                self.shared.backend.as_ref(),
                now_ms,
            )?;
            *guard = Some(started.ledger);
        }
        Ok(())
    }

    /// 解析账本落盘路径（显式注入优先，否则解析跨进程共享受控路径）。
    fn resolve_ledger_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.ledger_path {
            return Ok(path.clone());
        }
        resolve_shared_viewport_ledger_path(None)
    }

    /// 交接时沿用主账本所在根目录的隔离规则，只有生产默认目录才能自动切换到新建的共享目录。
    fn resolve_handoff_mirror_path(&self, primary_path: &Path) -> Option<PathBuf> {
        if let Some(override_path) = &self.handoff_mirror_override {
            return (!paths_equivalent(override_path, primary_path)).then(|| override_path.clone());
        }
        #[cfg(windows)]
        {
            let root = primary_path.parent()?;
            let shared = resolve_shared_viewport_ledger_path(Some(root)).ok()?;
            (!paths_equivalent(shared.parent()?, root)).then_some(shared)
        }
        #[cfg(not(windows))]
        {
            let _ = primary_path;
            None
        }
    }
}
