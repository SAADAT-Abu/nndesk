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
const HEADLESS_DISPLAY_POLL_ATTEMPTS: usize = 15;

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
            .map_err(|err| AppError::Internal(format!("申请无头虚拟主屏任务异常：{err}")))??;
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

    /// 始终释放该会话对无头主虚拟屏的引用，并在持有 `deferred_reclaim_epoch` 锁时实时读取 `should_keep`：
    /// 彻底消除「末次会话释放」与「关闭常驻开关」并发交错时的竞态，同时支持宽限期内关后再开时自动取消回收。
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
                warn!(%session_id, "无头被控端释放虚拟主屏引用失败：{err}");
                return;
            }
        };
        let should_defer = {
            let mut deferred = self
                .deferred_reclaim_epoch
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if should_keep() {
                *deferred = Some(epoch);
                true
            } else {
                *deferred = None;
                false
            }
        };
        if should_defer {
            info!(
                %session_id,
                epoch,
                "已释放无头会话引用；因开启「断开远控后保留虚拟显示器」，暂缓回收空闲无头主虚拟屏"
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

    /// 派生带宽限期的无头主虚拟屏空闲回收任务，到期后二次核验常驻开关、活跃视频会话数与代际；
    /// 若宽限期内用户重新开启常驻开关，则取消回收并将 `epoch` 重新记回待回收槽位。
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
            "已调度无头被控端虚拟主屏延迟回收"
        );
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(grace) => {}
            }
            if should_keep() {
                if held_sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_empty()
                {
                    let mut deferred = deferred_reclaim_epoch
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if deferred.is_none() {
                        *deferred = Some(epoch);
                    }
                }
                debug!(
                    epoch,
                    "宽限期内用户重新开启「断开远控后保留虚拟显示器」，取消无头被控端虚拟主屏回收"
                );
                return;
            }
            let active_now = active_sessions_count();
            let res = tokio::task::spawn_blocking(move || {
                port.reclaim_headless_if_idle(epoch, active_now)
            })
            .await;
            match res {
                Ok(Ok(true)) => info!(epoch, "无头被控端自动虚拟主屏宽限期满且空闲，已自动回收"),
                Ok(Ok(false)) => {
                    debug!(epoch, active_now, "无头被控端延迟回收被重连或活跃会话取消")
                }
                Ok(Err(err)) => warn!(epoch, "无头被控端延迟回收虚拟主屏失败：{err}"),
                Err(err) => warn!(epoch, "无头被控端延迟回收阻塞任务异常：{err}"),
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

/// 等待刚挂载的无头主虚拟屏在系统采集枚举中可见，并刷新编排器与对端显示拓扑。
pub(crate) async fn wait_and_publish_headless_displays(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
    fallback_displays: &[DisplayInfo],
) -> Vec<DisplayInfo> {
    let mut latest = Vec::new();
    for step in 0..HEADLESS_DISPLAY_POLL_ATTEMPTS {
        if step > 0 {
            tokio::time::sleep(HEADLESS_DISPLAY_POLL_STEP).await;
        }
        if let Ok(found) = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays).await
            && let Ok(list) = found
            && !list.is_empty()
        {
            latest = list;
            break;
        }
    }
    if latest.is_empty() {
        return fallback_displays.to_vec();
    }
    let descriptors = display_infos_to_descriptors(&latest);
    orchestrator.update_displays(descriptors.clone());
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
    )
    .await;
    latest
}
