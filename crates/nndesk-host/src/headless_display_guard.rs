//! 无头被控端（`nndesk-host`）无物理屏自动虚拟主屏挂载与 15 秒延迟回收协调器。
//!
//! 设计原因与约束：
//! - 严格遵守先鉴权后挂屏红线：仅在 `HostSessionOrchestrator::handle_incoming_peer` 鉴权通过后的视频会话
//!   且当前无任何活跃显示器（且未设置 `displays_override`）时调用 `acquire_headless_session`；
//! - 末个引用会话断开或启动失败时，调用 `release_headless_session` 并在 `HEADLESS_RECLAIM_GRACE`（15s）后
//!   二次原子核验 `active_sessions == 0`，仅当仍空闲且无重连新代际时才精准卸载 `HeadlessPrimary` 虚拟屏。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, HostSessionOrchestrator,
    ports::{media::DisplayInfo, transport::PeerTransport},
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{HEADLESS_RECLAIM_GRACE, SystemVirtualDisplayPort};
use nndesk_media::CaptureFactory;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::shared_peer::display_infos_to_descriptors;

const HEADLESS_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const HEADLESS_DISPLAY_POLL_ATTEMPTS: usize = 30;

/// 将无头被控端主屏挂载失败投影为面向主控端的清晰提示，避免把内部“鉴权后”时序词写入错误而误导用户；
/// 同时剥离内层“媒体管线错误：”前缀，防止经上层统一格式化后出现重复嵌套错误前缀。
pub fn map_headless_mount_failure(err: &AppError) -> AppError {
    let raw = err.to_string();
    let detail = nndesk_application::strip_redundant_media_error_prefix(&raw);
    AppError::Media(format!(
        "The headless host failed to mount the virtual primary display automatically: {detail}"
    ))
}

/// 管理无头被控端在认证会话生命周期内的无头主虚拟屏按需申请与 15 秒延迟回收。
pub struct HeadlessDisplayGuard {
    port: Option<Arc<SystemVirtualDisplayPort>>,
    held_sessions: Arc<StdMutex<HashSet<SessionId>>>,
    deferred_reclaim_epoch: Arc<StdMutex<Option<u64>>>,
    reclaim_grace: Duration,
}

impl HeadlessDisplayGuard {
    /// 使用默认 15 秒宽限期（`HEADLESS_RECLAIM_GRACE`）构造无头虚拟屏生命周期守卫。
    pub fn new(port: Option<Arc<SystemVirtualDisplayPort>>) -> Self {
        Self {
            port,
            held_sessions: Arc::new(StdMutex::new(HashSet::new())),
            deferred_reclaim_epoch: Arc::new(StdMutex::new(None)),
            reclaim_grace: HEADLESS_RECLAIM_GRACE,
        }
    }

    /// 使用自定义回收宽限期构造无头虚拟屏生命周期守卫（供外置测试毫秒级验证宽限期与重连防抖）。
    pub fn with_reclaim_grace(
        port: Option<Arc<SystemVirtualDisplayPort>>,
        reclaim_grace: Duration,
    ) -> Self {
        Self {
            port,
            held_sessions: Arc::new(StdMutex::new(HashSet::new())),
            deferred_reclaim_epoch: Arc::new(StdMutex::new(None)),
            reclaim_grace,
        }
    }

    /// 返回当前仍持有无头主虚拟屏引用的会话数量（供诊断与回归测试断言引用归零）。
    pub fn held_session_count(&self) -> usize {
        self.held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 仅在入站会话鉴权通过后调用：若无活跃显示器则自动挂载/复用无头主虚拟屏并记录该会话所有权。
    pub async fn ensure_display_after_auth(
        &self,
        session_id: SessionId,
        width: u32,
        height: u32,
        refresh_hz: u16,
        has_active_displays: bool,
    ) -> Result<bool, AppError> {
        if has_active_displays {
            return Ok(false);
        }
        let Some(port) = self.port.clone() else {
            return Ok(false);
        };
        let w = width.clamp(640, 3840);
        let h = height.clamp(480, 2160);
        let hz = refresh_hz.clamp(30, 120);
        let acquired = tokio::task::spawn_blocking(move || port.acquire_headless_session(w, h, hz))
            .await
            .map_err(|err| {
                AppError::Internal(format!(
                    "The task requesting the headless virtual primary display failed: {err}"
                ))
            })??;
        if acquired.is_some() {
            *self
                .deferred_reclaim_epoch
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            self.held_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 认证会话退出或媒体启动失败时释放引用；末个会话归零后调度 `reclaim_grace` 延迟二次原子核验回收。
    pub fn release_session_and_schedule_reclaim<F>(
        &self,
        session_id: SessionId,
        cancel: CancellationToken,
        active_sessions_count: F,
    ) where
        F: Fn() -> usize + Send + Sync + 'static,
    {
        self.release_session_with_policy(session_id, false, cancel, active_sessions_count);
    }

    /// 始终释放该会话对无头主虚拟屏的引用，再按 `keep_on_disconnect` 单独决定是否延迟回收：
    /// 开启常驻时仅记录空闲代际 `epoch` 供后续关闭开关时回收，绝不泄漏会话引用。
    pub fn release_session_with_policy<F>(
        &self,
        session_id: SessionId,
        keep_on_disconnect: bool,
        cancel: CancellationToken,
        active_sessions_count: F,
    ) where
        F: Fn() -> usize + Send + Sync + 'static,
    {
        self.release_session_with_keep_probe(
            session_id,
            move || keep_on_disconnect,
            cancel,
            active_sessions_count,
        );
    }

    /// 先释放端口引用，再与到期任务共用代际检查，避免晚返回的旧会话覆盖快速重连后的回收凭据。
    pub fn release_session_with_keep_probe<F, K>(
        &self,
        session_id: SessionId,
        should_keep: K,
        cancel: CancellationToken,
        active_sessions_count: F,
    ) where
        F: Fn() -> usize + Send + Sync + 'static,
        K: Fn() -> bool + Send + Sync + 'static,
    {
        let removed = self
            .held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        if !removed {
            return;
        }
        let Some(port) = self.port.clone() else {
            return;
        };
        let epoch = match port.release_headless_session() {
            Ok(Some(epoch)) => epoch,
            Ok(None) => return,
            Err(err) => {
                warn!(%session_id, "The headless host failed to release the virtual primary display reference: {err}");
                return;
            }
        };
        if Self::defer_reclaim_if_kept(&self.deferred_reclaim_epoch, epoch, &should_keep) {
            info!(
                %session_id,
                epoch,
                "Released the headless session reference; because “Keep virtual displays after remote control disconnects” is on, reclaiming the idle headless primary virtual display is deferred"
            );
            return;
        }
        self.spawn_reclaim_task(port, epoch, cancel, active_sessions_count, should_keep);
    }

    /// 用户关闭「断开远控后保留虚拟显示器」开关时调用：若存在已归零但此前暂缓回收的空闲无头主虚拟屏，则启动延迟核验回收。
    pub fn schedule_deferred_reclaim_if_idle<F, K>(
        &self,
        cancel: CancellationToken,
        active_sessions_count: F,
        should_keep: K,
    ) -> bool
    where
        F: Fn() -> usize + Send + Sync + 'static,
        K: Fn() -> bool + Send + Sync + 'static,
    {
        if !self
            .held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
        {
            return false;
        }
        let epoch = {
            let mut deferred = self
                .deferred_reclaim_epoch
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if should_keep() {
                return false;
            }
            deferred.take()
        };
        let Some(epoch) = epoch else {
            return false;
        };
        let Some(port) = self.port.clone() else {
            return false;
        };
        self.spawn_reclaim_task(port, epoch, cancel, active_sessions_count, should_keep);
        true
    }

    /// 与关闭常驻的调度共用槽位锁，避免读取开关后、回填前发生取空。端口计数可回绕，
    /// 按半区间比较代际，使迟到的释放或定时器既不能覆盖也不能清除更新的凭据。
    fn defer_reclaim_if_kept(
        slot: &StdMutex<Option<u64>>,
        epoch: u64,
        should_keep: &impl Fn() -> bool,
    ) -> bool {
        let mut deferred = slot.lock().unwrap_or_else(|p| p.into_inner());
        let keep = should_keep();
        if deferred.is_none_or(|pending| epoch.wrapping_sub(pending).cast_signed() >= 0) {
            *deferred = keep.then_some(epoch);
        }
        keep
    }

    /// 到期时已有持屏会话说明发生了重连。先释放会话锁再核验常驻，避免嵌套持锁或跨异步回收持锁。
    fn spawn_reclaim_task<F, K>(
        &self,
        port: Arc<SystemVirtualDisplayPort>,
        epoch: u64,
        cancel: CancellationToken,
        active_sessions_count: F,
        should_keep: K,
    ) where
        F: Fn() -> usize + Send + Sync + 'static,
        K: Fn() -> bool + Send + Sync + 'static,
    {
        let grace = self.reclaim_grace;
        let held_sessions = Arc::clone(&self.held_sessions);
        let deferred_reclaim_epoch = Arc::clone(&self.deferred_reclaim_epoch);
        debug!(
            epoch,
            grace_secs = grace.as_secs(),
            "Scheduled the delayed reclaim of the headless host virtual primary display"
        );
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(grace) => {}
            }
            if !held_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            {
                return;
            }
            if Self::defer_reclaim_if_kept(&deferred_reclaim_epoch, epoch, &should_keep) {
                debug!(
                    epoch,
                    "The user turned on “Keep the virtual display after remote control disconnects” during the grace period; cancelling the headless host virtual primary display reclaim"
                );
                return;
            }
            let active_now = active_sessions_count();
            let res = tokio::task::spawn_blocking(move || {
                port.reclaim_headless_if_idle(epoch, active_now)
            })
            .await;
            match res {
                Ok(Ok(true)) => info!(
                    epoch,
                    "The headless host automatic virtual primary display was idle when the grace period ended and was reclaimed automatically"
                ),
                Ok(Ok(false)) => {
                    debug!(
                        epoch,
                        active_now,
                        "The headless host delayed reclaim was cancelled by a reconnect/active session, or kept by the only-display anti-black-screen protection"
                    )
                }
                Ok(Err(err)) => warn!(
                    epoch,
                    "The headless host failed to reclaim the virtual primary display after the delay: {err}"
                ),
                Err(err) => warn!(
                    epoch,
                    "The headless host delayed reclaim blocking task failed: {err}"
                ),
            }
        });
    }

    /// 清空全部已登记无头会话引用（整机停机时调用）。
    pub fn clear_all(&self) {
        self.held_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .deferred_reclaim_epoch
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// 构造无头虚拟主屏等待超时的面向用户可读错误，供上层释放引用并向主控端发送 `SessionClosing`。
fn headless_display_wait_failure() -> AppError {
    AppError::Media(
        "The virtual display was started, but the system did not detect a usable screen in the expected time. Please check the virtual display driver status and retry"
            .to_owned(),
    )
}

/// 在有界尝试预算内轮询显示器枚举，任何一次枚举到非空列表即返回；
/// 分离纯轮询逻辑使超时文案、尝试次数与成功/失败路径可独立回归验证。
async fn poll_headless_displays_until<F>(
    attempts: usize,
    step: Duration,
    enumerate: F,
) -> Result<Vec<DisplayInfo>, AppError>
where
    F: Fn() -> Result<Vec<DisplayInfo>, AppError> + Send + Sync + 'static,
{
    let enumerate = Arc::new(enumerate);
    for attempt in 0..attempts {
        if attempt > 0 {
            tokio::time::sleep(step).await;
        }
        let probe = Arc::clone(&enumerate);
        if let Ok(found) = tokio::task::spawn_blocking(move || probe()).await
            && let Ok(list) = found
            && !list.is_empty()
        {
            return Ok(list);
        }
    }
    Err(headless_display_wait_failure())
}

/// 在无头虚拟主屏刚挂载完成后于有界等待窗口内轮询系统枚举出真实可见显示器，
/// 刷新编排器并向主控端推送最新拓扑；超时仍无可用显示器时返回可读错误供上层回收引用并关闭会话。
pub(crate) async fn wait_and_publish_headless_displays(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
) -> Result<Vec<DisplayInfo>, AppError> {
    let latest = poll_headless_displays_until(
        HEADLESS_DISPLAY_POLL_ATTEMPTS,
        HEADLESS_DISPLAY_POLL_STEP,
        CaptureFactory::enumerate_displays,
    )
    .await?;
    let descriptors = display_infos_to_descriptors(&latest);
    orchestrator.update_displays(descriptors.clone());
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
    )
    .await;
    Ok(latest)
}

#[cfg(test)]
#[path = "../tests/suites/headless_display_guard_unit.rs"]
mod unit_tests;
