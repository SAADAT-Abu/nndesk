//! 主控端视频流/控制流统一终止协调子模块：
//! - 用户主动断开（`closed_by_user` / 会话取消）绝不登记视频 EOF 失败卡；
//! - 视频 EOF 与控制流 `SessionClosing` 竞争时给控制流原因短暂收敛窗口，保证显式原因优先；
//! - 服务托管切换触发非破坏自动重连，与普通失败的单飞收尾共用同一幂等入口。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, ViewerSessionSnapshot};
use nndesk_domain::SessionGeneration;
use nndesk_media::ViewerMediaRunner;
use nndesk_transport::VideoRecvEvent;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{
    control::{spawn_service_takeover_auto_reconnect, teardown_viewer_pipelines},
    video_stream_termination_reason,
};
use crate::viewer_session::LiveViewerSession;

/// 视频流先于控制流发现 EOF 时的短暂收敛窗口，让控制流显式 `SessionClosing` 原因与服务托管标记先落共享状态。
const VIDEO_TERMINATION_GRACE: Duration = Duration::from_millis(120);

/// 视频流与控制流共享的会话终止协调器：集中管理首因优先级、服务托管重连与本地断开防误报。
pub(super) struct ViewerTerminationCoordinator {
    session: Arc<LiveViewerSession>,
    generation: SessionGeneration,
    runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    cancel: CancellationToken,
    auto_reconnect_on_service_takeover: AtomicBool,
    control_reason: Mutex<Option<String>>,
    control_reason_notify: Notify,
    handled: AtomicBool,
    teardown_started: AtomicBool,
}

impl ViewerTerminationCoordinator {
    /// 为单代次管线创建共享终止协调器。
    pub(super) fn new(
        session: Arc<LiveViewerSession>,
        generation: SessionGeneration,
        runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
        secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            session,
            generation,
            runner_arc,
            secondary_decoders,
            cancel,
            auto_reconnect_on_service_takeover: AtomicBool::new(false),
            control_reason: Mutex::new(None),
            control_reason_notify: Notify::new(),
            handled: AtomicBool::new(false),
            teardown_started: AtomicBool::new(false),
        }
    }

    /// 标记控制流已确认服务托管切换，后续收尾走非破坏自动重连而非失败卡片。
    pub(super) fn mark_service_takeover_auto_reconnect(&self) {
        self.auto_reconnect_on_service_takeover
            .store(true, Ordering::Release);
    }

    /// 记录控制流收到的权威关闭原因并唤醒等待收敛的视频流任务；先到原因优先保留。
    fn note_control_closing(&self, reason: String) {
        let mut slot = self
            .control_reason
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
        drop(slot);
        self.control_reason_notify.notify_waiters();
    }

    /// 读取控制流当前已记录的关闭原因副本。
    fn control_reason(&self) -> Option<String> {
        self.control_reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 判断当前是否已由用户主动断开或外部本地取消：此路径不得再产生远端 EOF 失败卡。
    ///
    /// 设计约束：统一收尾自身会取消共享管线取消令牌来停止解码线程，因此一旦进入收尾阶段，
    /// 该令牌的取消不再代表用户行为；只保留 `closed_by_user` 作为收尾期间用户点击断开的权威信号。
    fn is_user_aborted(&self) -> bool {
        self.session.closed_by_user.load(Ordering::Acquire)
            || (!self.teardown_started.load(Ordering::Acquire) && self.cancel.is_cancelled())
    }

    /// 统一执行一次性管线收尾并决定进入服务托管重连还是登记首因失败：
    /// - 同一协调器只允许首个真实终止执行收尾，后到通道不重复回收或覆写根因；
    /// - 控制流原因优先于视频流泛化 EOF（由调用方在收敛窗口后传入最终原因）；
    /// - 服务托管切换且用户未关闭时清除失败标记、进入 `Reconnecting` 并启动后台有界重连。
    pub(super) async fn finish_remote_termination(
        &self,
        reason: String,
    ) -> Option<ViewerSessionSnapshot> {
        if self.is_user_aborted() || self.handled.swap(true, Ordering::AcqRel) {
            return None;
        }
        self.teardown_started.store(true, Ordering::Release);
        let closed = teardown_viewer_pipelines(
            &self.session,
            self.generation,
            &reason,
            &self.runner_arc,
            &self.secondary_decoders,
            &self.cancel,
        )
        .await?;
        // 收尾包含有界阻塞关闭解码线程的等待窗口；用户可能在此期间点击断开并置位 closed_by_user，
        // 必须在进入服务托管重连或登记远端失败卡前复检，防止把主动断开误报为 Failed EOF。
        if self.is_user_aborted() {
            return None;
        }
        if self
            .auto_reconnect_on_service_takeover
            .load(Ordering::Acquire)
        {
            self.session
                .service_takeover_reconnecting
                .store(true, Ordering::Release);
            self.session.notify_all_session_windows();
            spawn_service_takeover_auto_reconnect(Arc::clone(&self.session), closed.generation);
        } else if self
            .session
            .record_remote_failure_once(closed.generation, reason)
        {
            self.session.notify_all_session_windows();
        }
        Some(closed)
    }

    /// 处理控制流终止：记录控制流权威原因后按统一平台收尾；用户主动关闭或本地取消失败时静默跳过。
    pub(super) async fn handle_control_termination(
        &self,
        reason: String,
    ) -> Option<ViewerSessionSnapshot> {
        self.note_control_closing(reason.clone());
        if self.is_user_aborted() {
            return None;
        }
        self.finish_remote_termination(reason).await
    }

    /// 处理视频流意外结束/传输错误：短暂等待控制流关闭原因或服务托管收敛，
    /// 控制流权威原因优先；等待期间收到本地取消或用户关闭则直接返回且不登记失败。
    pub(super) async fn handle_video_stream_end(
        self: &Arc<Self>,
        result: Result<Option<VideoRecvEvent>, AppError>,
    ) -> Option<ViewerSessionSnapshot> {
        let video_reason = video_stream_termination_reason(&result)?;
        if self.is_user_aborted() {
            return None;
        }
        if self.control_reason().is_none() && !self.cancel.is_cancelled() {
            let notified = self.control_reason_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let grace = tokio::time::sleep(VIDEO_TERMINATION_GRACE);
            tokio::pin!(grace);
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return None,
                _ = &mut notified => {}
                _ = &mut grace => {}
            }
        }
        if self.is_user_aborted() {
            return None;
        }
        let reason = self.control_reason().unwrap_or(video_reason);
        warn!(%reason, "The controller video receive channel ended early; moving to unified termination and service recovery decisions");
        self.finish_remote_termination(reason).await
    }
}
