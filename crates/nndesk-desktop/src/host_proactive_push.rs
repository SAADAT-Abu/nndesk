//! 桌面内嵌被控端主动安全状态推送邮箱：仅在能力协商支持带序号回执且会话有效时发送，
//! 队列拥塞时保留最新权威状态并退避重试，绝不以过期快照覆盖新事件。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{ControlMessage, SystemControlKind};
use nndesk_domain::PrivacyScreenMode;
use nndesk_protocol::FEAT_SYSTEM_CONTROL_TRACKED_ACK;
use tokio::{sync::Notify, task::JoinHandle};

use super::ControlRxContext as ControlContext;

#[cfg(test)]
#[path = "../tests/units/proactive_security_mailbox.rs"]
mod mailbox_tests;

const PUSH_RETRY_BACKOFF: Duration = Duration::from_millis(100);

/// 一次权威安全状态快照（主动推送不依赖在途请求序号）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProactiveSecuritySnapshot {
    pub(super) effective_privacy_mode: PrivacyScreenMode,
    pub(super) input_locked: bool,
    pub(super) privacy_recovery_pending: bool,
    pub(super) input_lock_recovery_pending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingPush {
    snapshot: ProactiveSecuritySnapshot,
    privacy_sent: bool,
    input_sent: bool,
    privacy_generation: u64,
    input_lock_generation: u64,
}

/// 会话级最新状态邮箱：隐私屏与物理输入锁各自维护独立脏/已服务代次，
/// 真正采样/入队仍由发射互斥锁串行执行，单项 ACK 绝不清理另一项待补发推送。
#[derive(Clone, Default)]
pub(crate) struct ProactiveSecurityMailbox {
    pending: Arc<Mutex<Option<PendingPush>>>,
    privacy_dirty_generation: Arc<std::sync::atomic::AtomicU64>,
    privacy_served_generation: Arc<std::sync::atomic::AtomicU64>,
    input_lock_dirty_generation: Arc<std::sync::atomic::AtomicU64>,
    input_lock_served_generation: Arc<std::sync::atomic::AtomicU64>,
    notify: Arc<Notify>,
}

impl ProactiveSecurityMailbox {
    /// 主动事件（本地紧急退出/恢复完成）可能同时改变隐私屏与输入锁：
    /// 同时推进两项脏代次并唤醒发射任务，不在锁外提前采样。
    pub(super) fn request_sample(&self) {
        self.privacy_dirty_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.input_lock_dirty_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.notify.notify_one();
    }

    /// 读取指定 action 当前事件脏代次；正常 ACK 在采样前捕获对应项，成功后仅清除该项旧代次。
    pub(super) fn sample_generation_for(&self, action: SystemControlKind) -> u64 {
        match action {
            SystemControlKind::PrivacyScreen => self
                .privacy_dirty_generation
                .load(std::sync::atomic::Ordering::Acquire),
            SystemControlKind::LockRemoteInput => self
                .input_lock_dirty_generation
                .load(std::sync::atomic::Ordering::Acquire),
            _ => 0,
        }
    }

    /// 在发射互斥锁内取出待发邮箱；若存在尚未采样的脏代次则按项重置进度并读取权威端口快照入队。
    fn take_or_sample<F>(&self, snapshot: F) -> Option<(PendingPush, (u64, u64))>
    where
        F: FnOnce() -> ProactiveSecuritySnapshot,
    {
        let privacy_dirty = self
            .privacy_dirty_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let input_lock_dirty = self
            .input_lock_dirty_generation
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some(mut pending) = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            if privacy_dirty > pending.privacy_generation {
                pending.privacy_generation = privacy_dirty;
                pending.privacy_sent = false;
            }
            if input_lock_dirty > pending.input_lock_generation {
                pending.input_lock_generation = input_lock_dirty;
                pending.input_sent = false;
            }
            if pending.privacy_sent && pending.input_sent {
                return None;
            }
            return Some((
                pending,
                (pending.privacy_generation, pending.input_lock_generation),
            ));
        }
        let privacy_served = self
            .privacy_served_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let input_lock_served = self
            .input_lock_served_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let need_privacy = privacy_dirty > privacy_served;
        let need_input_lock = input_lock_dirty > input_lock_served;
        if !need_privacy && !need_input_lock {
            return None;
        }
        Some((
            PendingPush {
                snapshot: snapshot(),
                privacy_sent: !need_privacy,
                input_sent: !need_input_lock,
                privacy_generation: privacy_dirty,
                input_lock_generation: input_lock_dirty,
            },
            (privacy_dirty, input_lock_dirty),
        ))
    }

    /// 主动推送发送成功后分别确认对应采样代次已覆盖；发送期间新到事件的代次仍保持未服务。
    fn confirm_sample_served(&self, generation: (u64, u64)) {
        self.privacy_served_generation
            .fetch_max(generation.0, std::sync::atomic::Ordering::AcqRel);
        self.input_lock_served_generation
            .fetch_max(generation.1, std::sync::atomic::Ordering::AcqRel);
    }

    fn retain_if_empty(&self, pending: PendingPush) {
        let mut guard = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            *guard = Some(pending);
        }
    }

    /// 正常带序号 ACK 成功发送后，同步刷新主动推送快照并仅清除对应 action 的旧脏代次，
    /// 绝不推进另一项 served 代次，确保同时发生的另一项主动推送仍完整补发。
    pub(super) fn acknowledge_tracked_ack(
        &self,
        action: SystemControlKind,
        snapshot: ProactiveSecuritySnapshot,
        observed_generation: u64,
    ) {
        match action {
            SystemControlKind::PrivacyScreen => {
                self.privacy_served_generation
                    .fetch_max(observed_generation, std::sync::atomic::Ordering::AcqRel);
            }
            SystemControlKind::LockRemoteInput => {
                self.input_lock_served_generation
                    .fetch_max(observed_generation, std::sync::atomic::Ordering::AcqRel);
            }
            _ => {}
        }
        let mut guard = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pending) = guard.as_mut() {
            if pending.snapshot != snapshot {
                pending.snapshot = snapshot;
                pending.privacy_sent = false;
                pending.input_sent = false;
            }
            match action {
                SystemControlKind::PrivacyScreen => {
                    pending.privacy_sent = true;
                    pending.privacy_generation =
                        pending.privacy_generation.max(observed_generation);
                }
                SystemControlKind::LockRemoteInput => {
                    pending.input_sent = true;
                    pending.input_lock_generation =
                        pending.input_lock_generation.max(observed_generation);
                }
                _ => {}
            }
        }
    }
}

/// 推送任务 RAII 守卫：控制接收任务退出时立即中止重试任务，避免残留推送。
pub(super) struct ProactivePushTaskGuard(JoinHandle<()>);

impl Drop for ProactivePushTaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 启动唯一主动安全状态推送重试任务；只消费最新快照并按能力/会话有效性发送。
pub(super) fn spawn_proactive_security_push_worker(
    ctx: Arc<ControlContext>,
    mailbox: ProactiveSecurityMailbox,
) -> ProactivePushTaskGuard {
    ProactivePushTaskGuard(tokio::spawn(async move {
        loop {
            if ctx.cancel_ctrl.is_cancelled() {
                break;
            }
            let notified = mailbox.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let tx_guard = ctx.security_ack_tx_lock.lock().await;
            // 发射锁内完成采样与入队：正常 Tracked ACK 和主动推送采样/发送严格串行。
            let Some((mut pending, sample_generation)) =
                mailbox.take_or_sample(|| snapshot_from_port(ctx.system_control.as_ref()))
            else {
                drop(tx_guard);
                tokio::select! {
                    biased;
                    _ = ctx.cancel_ctrl.cancelled() => break,
                    _ = notified => continue,
                }
            };
            match try_send_pending(&ctx, &mut pending) {
                PushAttempt::Sent => {
                    mailbox.confirm_sample_served(sample_generation);
                    drop(tx_guard);
                    if ctx.cancel_ctrl.is_cancelled()
                        || !ctx.orchestrator.is_session_active(ctx.session_id)
                    {
                        break;
                    }
                }
                PushAttempt::SessionGone => {
                    drop(tx_guard);
                    break;
                }
                PushAttempt::Unsupported => {
                    // 明确已收到对端扩展能力且不支持 TrackedAck 时立即确认消化样本并静默等待，避免 10Hz 死循环空转。
                    mailbox.confirm_sample_served(sample_generation);
                    drop(tx_guard);
                    tokio::select! {
                        biased;
                        _ = ctx.cancel_ctrl.cancelled() => break,
                        _ = notified => {}
                    }
                }
                PushAttempt::CapsPending | PushAttempt::Congested => {
                    mailbox.retain_if_empty(pending);
                    drop(tx_guard);
                    let notified = mailbox.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    tokio::select! {
                        biased;
                        _ = ctx.cancel_ctrl.cancelled() => break,
                        _ = notified => {}
                        _ = tokio::time::sleep(PUSH_RETRY_BACKOFF) => {}
                    }
                }
            }
        }
    }))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PushAttempt {
    Sent,
    CapsPending,
    Unsupported,
    Congested,
    SessionGone,
}

fn try_send_pending(ctx: &ControlContext, pending: &mut PendingPush) -> PushAttempt {
    if ctx.cancel_ctrl.is_cancelled() {
        return PushAttempt::SessionGone;
    }
    if !ctx.orchestrator.is_session_active(ctx.session_id) {
        return PushAttempt::SessionGone;
    }
    let Some(caps) = ctx.orchestrator.peer_capabilities_ext(ctx.session_id) else {
        return PushAttempt::CapsPending;
    };
    if !caps.supports(FEAT_SYSTEM_CONTROL_TRACKED_ACK) {
        return PushAttempt::Unsupported;
    }
    // 每次真正发送前实时重采样权威端口状态；若状态已变则重置已发送阶段，
    // 确保拥塞补发不会把队列中的过期快照当成最新主控状态。
    let live_snapshot = snapshot_from_port(ctx.system_control.as_ref());
    if live_snapshot != pending.snapshot {
        pending.snapshot = live_snapshot;
        pending.privacy_sent = false;
        pending.input_sent = false;
    }
    let snapshot = pending.snapshot;
    if !pending.privacy_sent {
        let sent = ctx.webrtc_slot.try_enqueue_or_p2p(
            &ctx.peer_ctrl,
            ControlMessage::SystemControlAckTracked {
                action: SystemControlKind::PrivacyScreen,
                request_seq: 0,
                accepted: true,
                effective_privacy_mode: snapshot.effective_privacy_mode,
                input_locked: snapshot.input_locked,
                recovery_pending: snapshot.privacy_recovery_pending,
                detail: Some("Host privacy state pushed proactively".to_owned()),
            },
        );
        if !sent {
            return PushAttempt::Congested;
        }
        pending.privacy_sent = true;
    }
    if !pending.input_sent {
        let sent = ctx.webrtc_slot.try_enqueue_or_p2p(
            &ctx.peer_ctrl,
            ControlMessage::SystemControlAckTracked {
                action: SystemControlKind::LockRemoteInput,
                request_seq: 0,
                accepted: true,
                effective_privacy_mode: snapshot.effective_privacy_mode,
                input_locked: snapshot.input_locked,
                recovery_pending: snapshot.input_lock_recovery_pending,
                detail: Some("Host keyboard & mouse lock state pushed proactively".to_owned()),
            },
        );
        if !sent {
            return PushAttempt::Congested;
        }
        pending.input_sent = true;
    }
    PushAttempt::Sent
}

/// 从端口读取实时权威状态并构造推送快照。
pub(super) fn snapshot_from_port(
    port: &dyn nndesk_application::ports::system::HostPowerControlPort,
) -> ProactiveSecuritySnapshot {
    ProactiveSecuritySnapshot {
        effective_privacy_mode: port.effective_privacy_mode(),
        input_locked: port.input_lock_held(),
        privacy_recovery_pending: port.privacy_recovery_pending(),
        input_lock_recovery_pending: port.input_lock_recovery_pending(),
    }
}
