//! 桌面内嵌被控端无头主机自动虚拟主屏与 15 秒延迟回收协同控制器（`host_service` 子模块）。
//!
//! 设计原因与约束：
//! - 严禁在未鉴权探测阶段挂载虚拟屏：仅在 `HostSessionOrchestrator::handle_incoming_peer` 鉴权通过后的视频会话
//!   且宿主无任何活跃物理/虚拟显示器时调用 `SystemVirtualDisplayPort::acquire_headless_session`；
//! - 末个持有无头虚拟屏引用的会话断开或启动失败时，仅释放引用并按 `HEADLESS_RECLAIM_GRACE`（15s）启动延迟回收；
//! - 宽限期满后再次原子读取当前活跃会话数并调用 `reclaim_headless_if_idle(epoch, active_now)`，避免断线重连闪断误拆屏。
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

/// 管理无头自动虚拟主屏在认证会话生命周期内的按需挂载与 15 秒宽限延迟回收。
pub struct HeadlessDisplayCoordinator {
    port: StdMutex<Option<Arc<SystemVirtualDisplayPort>>>,
    held_sessions: Arc<StdMutex<HashSet<SessionId>>>,
    deferred_reclaim_epoch: Arc<StdMutex<Option<u64>>>,
    reclaim_grace: Duration,
}

impl Default for HeadlessDisplayCoordinator {
    /// 构造默认使用 `HEADLESS_RECLAIM_GRACE`（15 秒）宽限期的无头虚拟屏协调器。
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessDisplayCoordinator {
    /// 构造无头虚拟屏协调器（默认宽限期 `HEADLESS_RECLAIM_GRACE = 15s`）。
    pub fn new() -> Self {
        Self {
            port: StdMutex::new(None),
            held_sessions: Arc::new(StdMutex::new(HashSet::new())),
            deferred_reclaim_epoch: Arc::new(StdMutex::new(None)),
            reclaim_grace: HEADLESS_RECLAIM_GRACE,
        }
    }

    /// 构造自定义回收宽限期的协调器（供外置集成测试无等待验证延迟回收与重连防抖）。
    pub fn with_reclaim_grace(reclaim_grace: Duration) -> Self {
        Self {
            port: StdMutex::new(None),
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

    /// 绑定具象 `SystemVirtualDisplayPort` 实例以启用无头自动插屏与延迟回收。
    pub fn set_port(&self, port: Arc<SystemVirtualDisplayPort>) {
        *self.port.lock().unwrap_or_else(|p| p.into_inner()) = Some(port);
    }

    /// 获取当前绑定的 `SystemVirtualDisplayPort` 副本。
    pub fn port(&self) -> Option<Arc<SystemVirtualDisplayPort>> {
        self.port.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 仅在入站会话鉴权通过后调用：若本机无活跃显示器则自动申请/复用无头虚拟主屏并登记会话所有权。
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
        let Some(port) = self.port() else {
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

    /// 认证会话断开或媒体启动失败时释放其无头虚拟屏引用；末个引用归零后启动 `reclaim_grace` 延迟核验回收。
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
        let Some(port) = self.port() else {
            return;
        };
        let epoch = match port.release_headless_session() {
            Ok(Some(epoch)) => epoch,
            Ok(None) => return,
            Err(err) => {
                warn!(%session_id, "Failed to release the headless automatic virtual display reference: {err}");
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
        let Some(port) = self.port() else {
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
            "Scheduled deferred reclaim of the headless virtual primary display"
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
                    "The user turned “Keep virtual displays after remote control disconnects” back on during the grace period; cancelled reclaiming the headless virtual primary display"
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
                    "The headless automatic virtual primary display grace period expired with no active sessions; reclaimed automatically"
                ),
                Ok(Ok(false)) => {
                    debug!(
                        epoch,
                        active_now,
                        "Deferred reclaim of the headless virtual display was cancelled by a new session or generation"
                    )
                }
                Ok(Err(err)) => warn!(
                    epoch,
                    "Deferred reclaim of the headless automatic virtual primary display failed: {err}"
                ),
                Err(err) => warn!(
                    epoch,
                    "The blocking task for deferred reclaim of the headless automatic virtual primary display failed: {err}"
                ),
            }
        });
    }

    /// 清空全部已登记无头会话引用（整机停机时调用，配合上层 `restore_all` 回收）。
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

/// 在无头虚拟主屏刚挂载完成后于有界等待窗口内轮询系统枚举出真实可见显示器，
/// 刷新编排器并向主控端推送最新拓扑；超时仍无可用显示器时返回清晰可读错误供上层回收引用并关闭会话。
pub(crate) async fn wait_and_publish_headless_displays(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
) -> Result<Vec<DisplayInfo>, AppError> {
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
        return Err(AppError::Media(
            "The virtual display was started, but the system did not detect a usable screen in the expected time. Please check the virtual display driver status and retry"
                .to_owned(),
        ));
    }
    let descriptors = display_infos_to_descriptors(&latest);
    orchestrator.update_displays(descriptors.clone());
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
    )
    .await;
    Ok(latest)
}

/// 仅在入站视频会话鉴权通过后核验是否存在活跃显示器；若为无头主机则自动挂载虚拟主屏并同步拓扑。
pub(super) async fn prepare_headless_display_after_auth(
    coordinator: &HeadlessDisplayCoordinator,
    orchestrator: &HostSessionOrchestrator,
    record: &mut nndesk_application::HostSessionRecord,
    effective_deps: &mut super::HostRuntimeDeps,
    peer: &dyn PeerTransport,
) -> Result<(), AppError> {
    if !effective_deps.displays.is_empty() {
        return Ok(());
    }
    let live_before = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    if !live_before.is_empty() {
        effective_deps.displays = live_before;
        return Ok(());
    }
    match coordinator
        .ensure_display_after_auth(
            record.session_id,
            record.negotiated.width,
            record.negotiated.height,
            record.negotiated.target_fps,
            false,
        )
        .await
    {
        Ok(true) => {
            let latest = wait_and_publish_headless_displays(orchestrator, peer).await?;
            let first = latest.first().ok_or_else(|| {
                AppError::Media("No usable display was enumerated after mounting the headless virtual primary display".to_owned())
            })?;
            record.negotiated.display_id = first.id;
            effective_deps.displays = latest;
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(err) => Err(map_headless_mount_failure(&err)),
    }
}

/// 将无头桌面主屏挂载失败投影为面向主控端的清晰提示，避免把内部“鉴权后”时序词写入错误而误导用户；
/// 同时剥离内层“媒体管线错误：”前缀，防止经上层统一格式化后出现重复嵌套错误前缀。
pub fn map_headless_mount_failure(err: &AppError) -> AppError {
    let raw = err.to_string();
    let detail = nndesk_application::strip_redundant_media_error_prefix(&raw);
    AppError::Media(format!(
        "The headless desktop host failed to mount the virtual primary display automatically: {detail}"
    ))
}
