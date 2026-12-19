//! 主控端实时会话帧槽、单连接多屏独立分窗（`per_display_slots`）、光标形状与系统控制回执管理子模块：
//! - 主窗口与每个拆出的副屏窗口各自绑定独立的深度=1 `AtomicLatestFrameSlot<DecodedFrame>` 与 `Notify` 唤醒源，
//!   在同一条 `LiveViewerSession` 内按 `VideoFrameHeader.display_id` 零干扰分流渲染，绝不新建第二条连接。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    CursorPresentationUpdate, CursorShapeUpdate, CursorStreamScope, DisplayModeDescriptor,
    InstalledAppDescriptor, ViewerCursorCoordinator,
    ports::media::{DecodedFrame, PixelFormat},
};
use nndesk_media::AtomicLatestFrameSlot;
pub use nndesk_ui::bridge::ViewerCursorSnapshot;
use nndesk_ui::{AckOutcome, SystemControlAck, TrackedSystemControlAck};
use tokio::sync::{Notify, oneshot};

use super::{LiveViewerSession, MAX_PENDING_CONTROL_ACKS};

impl LiveViewerSession {
    /// 在新连接代次时重置光标协调器：清空所有流状态、待迁移队列与形状缓存，
    /// 防止旧代次的呈现迁移在重连后污染新连接的单光标渲染裁决。
    ///
    /// 已呈现帧序号随 `ViewerCursorCoordinator::reset_for_connection` 一并清空（Wave 3A），
    /// 旧代次的帧号（如 50,000）绝不能提前满足新代次迁移的 `effective_from_frame_seq = 1` 门限。
    pub(crate) fn reset_cursor_coordinator_for_connection(
        &self,
        generation: nndesk_domain::SessionGeneration,
    ) {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_for_connection(generation.0);
        // 同步清空旧有的会话级光标形状缓存，避免旧代次位图经遗留路径泄漏到新连接。
        *self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        // 清空各显示器光标脏版本号，新代次从零重新计数。
        self.per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        // P1-05/P1-04：连接代次重置同时清空已调和迁移记账、请求基线与已观察绑定，
        // 新连接从零开始接受新迁移。
        *self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = super::CursorModeReconciliationState::default();
    }

    /// 返回指定显示器的最新光标状态快照，供窗口泵轮询后推送给 UI 层。
    pub fn cursor_snapshot_for_display(&self, display_id: u16) -> ViewerCursorSnapshot {
        let coordinator = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        ViewerCursorSnapshot {
            capture_mode: coordinator.effective_capture_mode(display_id),
            confirmed_presentation: coordinator.confirmed_presentation(display_id),
            remote_visible: coordinator.remote_visibility(display_id),
            remote_position_norm: coordinator.remote_position_norm(display_id),
            active_shape: coordinator.current_shape(display_id),
            fallback_reason: coordinator.fallback_reason(display_id),
            generation: coordinator.connection_generation(),
        }
    }

    /// 返回光标协调器的只读引用守卫，供控制接收泵喂入现代/旧版光标消息。
    pub(crate) fn cursor_coordinator(&self) -> std::sync::MutexGuard<'_, ViewerCursorCoordinator> {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 移除指定显示器的全部光标迁移、位置、可见性与形状缓存（退订/切屏时调用）。
    pub fn clear_cursor_display(&self, display_id: u16) {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_display(display_id);
    }

    /// 仅执行协调器提交并取回精确 `CommittedCursorPresentation`（不调用调和回调）。
    ///
    /// 生产提交与调和在协调器锁外解耦，异步回调可能延迟；本方法还原
    /// “提交已发生、调和回调尚未到达”的交错窗口，并由 `apply_cursor_presentation_update`
    /// 与回归测试共用。
    pub fn commit_cursor_presentation_update(
        &self,
        update: CursorPresentationUpdate,
    ) -> Option<nndesk_application::CommittedCursorPresentation> {
        let display_id = match &update.stream {
            CursorStreamScope::Display { display_id, .. } => *display_id,
            CursorStreamScope::AppWindow { stream_slot, .. } => *stream_slot,
        };
        // P1-01：使用 .._committed API，仅当本次调用真实提交迁移时返回 Some(committed)。
        let (accepted, committed) = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .on_presentation_changed_committed(update, None);
        if !accepted {
            return None;
        }
        self.bump_cursor_revision(display_id);
        self.notify_display_window(display_id);
        committed
    }

    /// 应用一条来自控制面的光标呈现迁移更新：协调器锁内提交并取回精确
    /// `CommittedCursorPresentation`，锁外递增脏版本、通知窗口并调用
    /// `reconcile_committed_cursor_presentation`。
    ///
    /// 控制泵与回归测试共用同一入口，确保提交/调和语义完全一致。
    /// 返回本次是否触发了会话级 `cursor_mode` 调和。
    pub fn apply_cursor_presentation_update(&self, update: CursorPresentationUpdate) -> bool {
        let Some(committed) = self.commit_cursor_presentation_update(update) else {
            return false;
        };
        if self.reconcile_committed_cursor_presentation(&committed) {
            // 模式被宿主回滚：唤醒所有窗口重新评估指针锁与原生光标显隐。
            self.notify_all_session_windows();
            return true;
        }
        false
    }

    /// 记录指定显示器最近一次已呈现的视频帧序号，并返回协调器是否因帧门限提交而产生状态变化。
    ///
    /// 设计约束：必须在 UI 真正绘制该帧后调用，确保排队的光标呈现迁移恰好在线缆帧边界提交。
    /// 帧序号直接推进 `ViewerCursorCoordinator` 内部水位（Wave 3A），与控制泵共享同一把锁，
    /// 彻底消除独立 mutex 导致的 lost-wakeup 竞态。
    ///
    /// P1-01：使用 Wave 5A 的 `on_frame_presented_committed`，当挂起的迁移在本次帧呈现
    /// 真正提升提交时返回精确的 `CommittedCursorPresentation`，与控制消息到达路径共用
    /// 同一个 `reconcile_committed_cursor_presentation` 调和入口——确保「等待未来帧」的
    /// 宿主回滚在帧真正到达时耐久调和 `profile.cursor_mode`，释放指针锁。
    pub fn record_frame_presented_for_display(
        &self,
        display_id: u16,
        presented_frame_seq: u64,
    ) -> bool {
        let committed = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .on_frame_presented_committed(display_id, presented_frame_seq);
        let Some(committed) = committed else {
            return false;
        };
        // 帧门限提交了呈现迁移：递增脏版本号驱动窗口立即重绘。
        self.bump_cursor_revision(display_id);
        self.notify_display_window(display_id);
        // P1-01：与控制消息到达路径共用同一个调和入口，确保帧到达路径也能耐久调和。
        if self.reconcile_committed_cursor_presentation(&committed) {
            self.notify_all_session_windows();
        }
        true
    }

    /// 递增指定显示器的光标脏版本号并返回新值。
    ///
    /// 每次接受 `CursorPresentationChanged` / `CursorState` / 旧版 `CursorShape` /
    /// 帧门限提交 / `PeerCapabilitiesExt` 更新时调用，驱动窗口泵零延迟重绘。
    pub fn bump_cursor_revision(&self, display_id: u16) -> u64 {
        let mut guard = self
            .per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let next = guard.get(&display_id).copied().unwrap_or(0).wrapping_add(1);
        guard.insert(display_id, next);
        next
    }

    /// 读取指定显示器当前的光标脏版本号（从未变化时返回 0）。
    pub fn cursor_revision_for_display(&self, display_id: u16) -> u64 {
        self.per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .copied()
            .unwrap_or(0)
    }

    /// 唤醒指定显示器关联的会话窗口（主窗或独立副屏窗），供光标状态变化时零延迟重绘。
    pub fn notify_display_window(&self, display_id: u16) {
        let active_display_id = self.orchestrator.snapshot().active_display_id;
        if active_display_id == Some(display_id) {
            self.ui_wakeup.notify_one();
        }
        if let Some(wakeup) = self
            .per_display_wakeups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()
        {
            wakeup.notify_one();
        }
    }

    /// 绑定主观察显示器的最新解码帧槽，并将新帧落槽回调接入 `ui_wakeup`。
    pub(crate) fn bind_latest_slot(&self, slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>) {
        let wakeup = Arc::clone(&self.ui_wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup.notify_one();
        })));
        *self.latest_slot.lock().unwrap_or_else(|p| p.into_inner()) = slot;
        self.ui_wakeup.notify_one();
    }

    /// 为单连接拆出的副屏 `display_id` 准备或读取专属 `(帧槽, UI 唤醒句柄)`。
    pub fn ensure_display_slot(
        &self,
        display_id: u16,
    ) -> (Arc<AtomicLatestFrameSlot<DecodedFrame>>, Arc<Notify>) {
        let wakeup = {
            let mut wakeups = self
                .per_display_wakeups
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(
                wakeups
                    .entry(display_id)
                    .or_insert_with(|| Arc::new(Notify::new())),
            )
        };
        let slot = {
            let mut slots = self
                .per_display_slots
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(slots.entry(display_id).or_insert_with(|| {
                let s = Arc::new(AtomicLatestFrameSlot::new());
                let w = Arc::clone(&wakeup);
                s.set_wakeup_callback(Some(Arc::new(move || {
                    w.notify_one();
                })));
                s
            }))
        };
        (slot, wakeup)
    }

    /// 当独立副屏解码运行器启动或重建后，将其输出帧槽绑定到 `per_display_slots[display_id]` 并挂载专属唤醒器。
    pub(crate) fn bind_display_slot(
        &self,
        display_id: u16,
        slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    ) {
        let wakeup = {
            let mut wakeups = self
                .per_display_wakeups
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(
                wakeups
                    .entry(display_id)
                    .or_insert_with(|| Arc::new(Notify::new())),
            )
        };
        let wakeup_cb = Arc::clone(&wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup_cb.notify_one();
        })));
        self.per_display_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, slot);
        wakeup.notify_one();
    }

    /// 返回主会话窗事件驱动 UI 渲染唤醒句柄。
    pub fn ui_wakeup(&self) -> Arc<Notify> {
        Arc::clone(&self.ui_wakeup)
    }

    /// 返回指定副屏窗口专属的事件驱动 UI 渲染唤醒句柄。
    pub fn display_ui_wakeup(&self, display_id: u16) -> Arc<Notify> {
        self.ensure_display_slot(display_id).1
    }

    /// 返回当前已拆分为独立副屏窗口的远端 `display_id` 升序列表。
    pub fn detached_display_ids(&self) -> Vec<u16> {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// 判断指定 `display_id` 当前是否已被拆分为独立副屏窗口。
    pub fn is_display_detached(&self, display_id: u16) -> bool {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&display_id)
    }

    /// 零拷贝拉取主窗口最新一帧已解码 BGRA 画面供 GPUI 渲染接管。
    pub fn take_latest_decoded_frame_for_render(&self) -> Option<DecodedFrame> {
        let slot = self
            .latest_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let frame = slot.take_latest()?;
        if frame.width > 0 && frame.height > 0 {
            self.actual_width.store(frame.width, Ordering::Relaxed);
            self.actual_height.store(frame.height, Ordering::Relaxed);
        }
        Some(frame)
    }

    /// 零拷贝拉取指定拆出副屏窗口的最新已解码 BGRA 画面。
    pub fn take_latest_decoded_frame_for_display(&self, display_id: u16) -> Option<DecodedFrame> {
        let slot = self
            .per_display_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()?;
        slot.take_latest()
    }

    /// 记录主画布最近一次渲染的 `Arc<RenderImage>` 句柄（按需截屏零拷贝读取）。
    pub fn record_rendered_image(&self, image: Arc<gpui_pre::RenderImage>) {
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(image);
    }

    /// 记录指定副屏画布最近一次渲染的 `Arc<RenderImage>` 句柄。
    pub fn record_rendered_image_for_display(
        &self,
        display_id: u16,
        image: Arc<gpui_pre::RenderImage>,
    ) {
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, image);
    }

    /// 非阻塞拉取主窗口最新一帧已解码画面并缓存末帧副本（供无窗口测试使用）。
    pub fn take_latest_decoded_frame(&self) -> Option<DecodedFrame> {
        let frame = self.take_latest_decoded_frame_for_render()?;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(frame.clone());
        Some(frame)
    }

    /// 返回主窗口或指定副屏最近一帧画面快照（用于控制中心“截屏”导出真实 PNG）。
    pub fn last_frame_snapshot_for(
        &self,
        secondary_display_id: Option<u16>,
    ) -> Option<DecodedFrame> {
        if let Some(display_id) = secondary_display_id {
            let image_opt = self
                .per_display_rendered_images
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&display_id)
                .cloned();
            if let Some(frame) = image_opt.and_then(|img| decode_render_image_to_frame(&img)) {
                return Some(frame);
            }
        }
        self.last_frame_snapshot()
    }

    /// 返回主窗口最近一帧画面快照。
    pub fn last_frame_snapshot(&self) -> Option<DecodedFrame> {
        let rendered_image = self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(frame) = rendered_image.and_then(|img| decode_render_image_to_frame(&img)) {
            return Some(frame);
        }
        self.last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 读取远端最近下发的光标形状增量快照。
    pub fn latest_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 记录远端下发的光标形状增量、递增单调版本号并唤醒主窗口及所有独立副屏窗口。
    pub fn record_cursor_shape(&self, shape: CursorShapeUpdate) {
        *self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape.clone());
        *self
            .pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape);
        self.cursor_shape_seq.fetch_add(1, Ordering::AcqRel);
        self.notify_all_session_windows();
    }

    /// 消费一次尚未推入主窗口渲染层的最新光标形状更新（单窗口兼容入口）。
    pub fn take_pending_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 无损按单调版本号拉取最新光标形状更新（供主窗与全部独立副屏窗各自独立消费，互不窃取）。
    pub fn cursor_shape_since(&self, last_seen_seq: u64) -> Option<(u64, CursorShapeUpdate)> {
        let cur = self.cursor_shape_seq.load(Ordering::Acquire);
        if cur <= last_seen_seq {
            return None;
        }
        let shape = self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some((cur, shape))
    }

    /// 原子消费一次显式 UI 快照强制刷新请求（如端口映射徽章变更、流协商更新或显示器拓扑刷新）。
    pub fn take_force_ui_refresh(&self) -> bool {
        self.force_ui_refresh.swap(false, Ordering::AcqRel)
    }

    /// 标记需要立即同步会话快照并唤醒主窗口与所有已拆出副屏窗口的 UI 渲染协程（0ms 响应）。
    pub fn notify_all_session_windows(&self) {
        self.force_ui_refresh.store(true, Ordering::Release);
        self.ui_wakeup.notify_one();
        let wakeups: Vec<Arc<Notify>> = self
            .per_display_wakeups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for w in wakeups {
            w.notify_one();
        }
    }

    /// 安全动作由会话级状态机统一单次消费，不再进入多窗口共享的无序号回执队列。
    const fn is_security_control_action(action: nndesk_application::SystemControlKind) -> bool {
        matches!(
            action,
            nndesk_application::SystemControlKind::PrivacyScreen
                | nndesk_application::SystemControlKind::LockRemoteInput
        )
    }

    /// 发布一条已由会话唯一消费的安全回执结果：空文案表示重复或过期回执，不污染反馈队列。
    fn publish_security_feedback(&self, outcome: AckOutcome) {
        if outcome.message.is_empty() {
            return;
        }
        let mut guard = self
            .security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let seq = self.security_feedback_seq.load(Ordering::Relaxed) + 1;
        if guard.len() >= MAX_PENDING_CONTROL_ACKS {
            guard.pop_front();
        }
        guard.push_back((seq, outcome));
        self.security_feedback_seq.store(seq, Ordering::Release);
    }

    /// 处理被控端旧版无序号回执：安全动作在会话级单次消费，其余动作继续进入有界窗口队列。
    pub fn push_system_control_ack(&self, ack: SystemControlAck) {
        if Self::is_security_control_action(ack.action) {
            let outcome = self
                .control_ack_tracker
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .apply_ack(&ack);
            self.publish_security_feedback(outcome);
            self.notify_all_session_windows();
            return;
        }
        self.push_system_control_ack_entry(ack);
    }

    /// 处理带序号回执：由会话共享状态机按序号单次提交权威状态与恢复责任，再发布不可变反馈。
    pub fn push_tracked_system_control_ack(&self, ack: TrackedSystemControlAck) {
        let outcome = self
            .control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_tracked_ack(&ack);
        self.publish_security_feedback(outcome);
        self.notify_all_session_windows();
    }

    /// 本地发送失败立即按原 `request_seq` 走权威失败回执，撤销在途挂起而不等待 8 秒超时。
    pub fn push_local_tracked_send_failure(
        &self,
        action: nndesk_application::SystemControlKind,
        request_seq: u64,
        detail: &str,
    ) {
        let outcome = self
            .control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_local_tracked_send_failure(action, request_seq, detail);
        self.publish_security_feedback(outcome);
        self.notify_all_session_windows();
    }

    /// 新会话代次/重连时在会话级统一重置安全状态机与回执队列，避免各窗口各自重置造成竞态。
    pub fn reset_security_control_session(&self) {
        self.control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_for_new_session();
        self.security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.notify_all_session_windows();
    }

    /// 无损读取 `after_seq` 之后会话唯一消费的安全回执反馈，供任意窗口展示同一不可变结果。
    pub fn security_feedback_since(&self, after_seq: u64) -> (u64, Vec<AckOutcome>) {
        let guard = self
            .security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut newest = after_seq;
        let mut out = Vec::new();
        for (seq, outcome) in guard.iter() {
            if *seq > after_seq {
                newest = newest.max(*seq);
                out.push(outcome.clone());
            }
        }
        (newest, out)
    }

    /// 返回会话级安全反馈最新序号，供桥接窗口初始化本地游标。
    pub fn latest_security_feedback_seq(&self) -> u64 {
        self.security_feedback_seq.load(Ordering::Acquire)
    }

    /// 序列化非安全旧版回执入队，保持序号分配与队列发布原子性。
    fn push_system_control_ack_entry(&self, ack: SystemControlAck) {
        let mut guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let seq = self.ack_next_seq.load(Ordering::Relaxed) + 1;
        if guard.len() >= MAX_PENDING_CONTROL_ACKS {
            guard.pop_front();
        }
        guard.push_back((seq, ack));
        self.ack_next_seq.store(seq, Ordering::Release);
        drop(guard);
        self.notify_all_session_windows();
    }

    /// 返回当前已入队的最新 `SystemControlAck` 单调序号（供多窗独立游标初始化与快速判脏）。
    pub fn latest_system_control_ack_seq(&self) -> u64 {
        self.ack_next_seq.load(Ordering::Acquire)
    }

    /// 无损拉取所有序号大于 `after_seq` 的 `SystemControlAck` 回执（主窗与各副屏窗互不抢占）。
    pub fn system_control_acks_since(&self, after_seq: u64) -> (u64, Vec<SystemControlAck>) {
        let guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut newest = after_seq;
        let mut out = Vec::new();
        for (seq, ack) in guard.iter() {
            if *seq > after_seq {
                newest = newest.max(*seq);
                out.push(ack.clone());
            }
        }
        (newest, out)
    }

    /// 兼容旧接口：带序号回执已由会话级状态机单次消费并从窗口队列剥离，窗口侧不再二次消费。
    pub fn tracked_system_control_acks_since(
        &self,
        after_seq: u64,
    ) -> (u64, Vec<TrackedSystemControlAck>) {
        (after_seq, Vec::new())
    }

    /// 原子排空自上次轮询以来收到的全部 `SystemControlAck` 回执（单窗口兼容与测试入口）。
    pub fn drain_system_control_acks(&self) -> Vec<SystemControlAck> {
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .map(|(_, ack)| ack)
            .collect()
    }

    /// 兼容旧接口：带序号回执不落入多窗共享队列，返回空集防止调用方绕过单次消费语义。
    pub fn drain_tracked_system_control_acks(&self) -> Vec<TrackedSystemControlAck> {
        Vec::new()
    }

    /// 检查当前是否存在尚未被 UI 消费的 `SystemControlAck` 回执。
    pub fn has_pending_system_control_acks(&self) -> bool {
        !self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
            || !self
                .security_feedback
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
    }

    /// 写入被控端返回的指定显示器可选分辨率档位缓存。
    pub fn update_display_modes(&self, display_id: u16, modes: Vec<DisplayModeDescriptor>) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, modes);
    }

    /// 读取已缓存的指定远端显示器可选分辨率与刷新率列表。
    pub fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()
            .unwrap_or_default()
    }

    /// 旧端响应也更新统一缓存，兼容既有一次性等待接口。
    pub fn update_installed_apps(&self, apps: Vec<InstalledAppDescriptor>) {
        self.catalog.publish(apps);
        self.notify_app_waiters();
    }

    /// 保留英文名、运行态和窗口标题，旧调用者只看到投影。
    pub fn update_apps_catalog_v2(&self, apps: Vec<nndesk_application::AppCatalogEntryV2>) {
        self.catalog.publish(apps);
        self.notify_app_waiters();
    }

    /// 直接读取完整目录，避免从旧视图反推运行状态。
    pub fn cached_apps_catalog_v2(
        &self,
    ) -> Vec<nndesk_application::ports::system::RemoteAppCatalogEntry> {
        self.catalog.cached()
    }

    /// 两种响应都能唤醒旧接口，已取消的订阅不影响其他消费者。
    fn notify_app_waiters(&self) {
        let waiters: Vec<_> = self
            .installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for tx in waiters {
            let _ = tx.send(self.cached_installed_apps());
        }
    }

    /// 在旧接口边界降维，避免同时维护两份可能失配的缓存。
    pub fn cached_installed_apps(&self) -> Vec<InstalledAppDescriptor> {
        self.catalog.cached().into_iter().map(Into::into).collect()
    }

    /// 注册一次等待下一条 `ControlMessage::InstalledAppsList` 到达的单次通知接收端。
    pub fn register_installed_apps_waiter(&self) -> oneshot::Receiver<Vec<InstalledAppDescriptor>> {
        let (tx, rx) = oneshot::channel();
        self.installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(tx);
        rx
    }

    /// 登记一次远端静音/取消静音在途请求并乐观更新本地展示态。
    pub(crate) fn begin_host_mute_request(&self, muted: bool) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.pending.push_back(muted);
        self.host_muted.store(muted, Ordering::Relaxed);
    }

    /// 应用远端 `MuteHostAudio` 权威回执，失败时精确回滚至上次确认态。
    pub fn apply_host_mute_ack(&self, accepted: bool) -> bool {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let requested = tracker.pending.pop_front();
        if accepted {
            tracker.confirmed =
                requested.unwrap_or_else(|| self.host_muted.load(Ordering::Relaxed));
        }
        let effective = tracker.pending.back().copied().unwrap_or(tracker.confirmed);
        self.host_muted.store(effective, Ordering::Relaxed);
        effective
    }

    /// 重置远端静音状态与在途请求队列。
    pub(crate) fn reset_host_mute_state(&self) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.confirmed = false;
        tracker.pending.clear();
        self.host_muted.store(false, Ordering::Relaxed);
    }

    /// 读取当前会话对外展示的对端设备名称（线程安全只读快照）。
    pub fn device_name(&self) -> String {
        self.device_name
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 更新当前会话对外展示的设备名称；当名称实际发生变化时返回 `true`。
    pub fn update_device_name(&self, next: String) -> bool {
        let cleaned: String = next.trim().chars().take(64).collect();
        if cleaned.is_empty() {
            return false;
        }
        let mut guard = self.device_name.write().unwrap_or_else(|p| p.into_inner());
        if *guard == cleaned {
            return false;
        }
        *guard = cleaned;
        true
    }

    /// 注册收到远端真实计算机名（`HostInfo.host_name`）时的自愈钩子。
    pub fn set_on_remote_host_name(&self, hook: super::RemoteHostNameHook) {
        *self
            .on_remote_host_name
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 处理远端下发的 `HostInfo.host_name`：若当前会话标题仍为占位名或短码则即时自愈，并触发外部设备簿自愈钩子。
    pub(crate) fn notify_remote_host_name(
        &self,
        remote_os: Option<nndesk_domain::DeviceOs>,
        raw_host_name: &str,
    ) {
        let trimmed = raw_host_name.trim();
        if nndesk_application::is_placeholder_device_name(trimmed) {
            return;
        }
        let clean_name: String = trimmed.chars().take(64).collect();
        let target_endpoint = self.orchestrator.snapshot().target_endpoint;
        let cur = self.device_name();
        if (nndesk_application::is_placeholder_device_name(&cur)
            || cur == target_endpoint.short_label())
            && self.update_device_name(clean_name.clone())
        {
            self.notify_all_session_windows();
        }
        let hook = self
            .on_remote_host_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(target_endpoint, remote_os, clean_name);
        }
    }
}

/// 从 GPUI `RenderImage` 按需导出 `DecodedFrame` 像素快照。
fn decode_render_image_to_frame(image: &gpui_pre::RenderImage) -> Option<DecodedFrame> {
    let bytes = image.as_bytes(0)?;
    let sz = image.size(0);
    let width = u32::try_from(sz.width.0).unwrap_or(0);
    let height = u32::try_from(sz.height.0).unwrap_or(0);
    if width == 0 || height == 0 {
        return None;
    }
    Some(DecodedFrame {
        frame_seq: 0,
        capture_timestamp_us: 0,
        decode_time_us: 0,
        width,
        height,
        stride: width.saturating_mul(4),
        pixel_format: PixelFormat::Bgra8,
        data: bytes.to_vec(),
    })
}
