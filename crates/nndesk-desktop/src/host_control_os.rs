//! 桌面内嵌被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器：
//! - 将全部可能阻塞的 Win32/IddCx/OS 系统控制统一下沉至 `tokio::spawn` + 6 秒超时 + `spawn_blocking`；
//! - 支持多槽位 `AttachVirtualDisplay` / `DetachVirtualDisplay` / `RequestVirtualDisplay` / `RestoreDisplays`，
//!   轮询真实 DXGI 显示器清单对齐 `display_id` 并广播最新 `DisplayTopology`。
//!
//! @author kongweiguang

#[path = "host_control_elevation.rs"]
mod elevation;
#[path = "host_control_topology.rs"]
mod topology;

pub use elevation::{
    AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL, AUTO_SWITCH_QUIC_FLUSH_DELAY,
    PHYSICAL_DISPLAY_FALLBACK_USER_HINT, execute_input_elevation_with,
    finalize_elevation_success_with, is_physical_display_mode_mismatch,
};
pub(crate) use elevation::{
    spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_request_input_elevation_op,
    spawn_set_display_scale_op,
};

use std::{collections::HashSet, sync::Arc, time::Duration};

use nndesk_application::{
    AppError, ControlMessage, SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN,
    SecurityCommandOutcome, SecurityCompensationOutcome, SystemControlKind,
    compensate_privacy_mode_to_prior_mode, compensate_security_command_if_revoked_with_ticket,
    host::host_orchestrator::PendingDisplayAttach, register_security_command,
    revoke_security_commands_for_owner, run_security_command,
};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use tracing::warn;

use topology::{
    apply_runner_and_broadcast_topology, enumerate_displays_blocking, poll_dxgi_virtual_display,
    switch_runner_and_broadcast_topology,
};

use crate::host_control::{
    ControlRxContext, HostPowerSessionGuard, TrackedSystemAckRequest, restore_power_guard_bounded,
    send_system_control_ack, send_system_control_ack_tracked,
};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 在阻塞线程池中有界执行同步 OS 调用，统一收敛业务错误、任务异常与 6 秒超时。
pub(crate) async fn run_blocking_bounded<T, F>(op_label: &'static str, op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    match tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, tokio::task::spawn_blocking(op)).await {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => Err(format!("{op_label}执行超时（6s）")),
    }
}

/// 在独立后台任务中有界执行单项 OS 控制并在成功后更新守卫脏标记。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    spawn_system_ack_op_inner(ctx, kind, None, op_label, op, on_success);
}

/// 安全命令元数据：合并目标、请求序号、标签与 owner，统一凭证生命周期入口。
struct SecurityControlOpMeta {
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    owner: String,
}

/// 隐私屏/物理输入锁专用安全命令执行器：凭证约束、超时撤销、迟到副作用立即补偿。
fn spawn_security_control_op<F, M, C>(
    ctx: Arc<ControlRxContext>,
    meta: SecurityControlOpMeta,
    op: F,
    on_success: M,
    compensate: C,
) where
    F: FnOnce(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
    C: Fn(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError>
        + Send
        + Sync
        + 'static,
{
    let SecurityControlOpMeta {
        kind,
        request_seq,
        op_label,
        owner,
    } = meta;
    let canonical_target = match kind {
        SystemControlKind::PrivacyScreen => SECURITY_RESOURCE_PRIVACY_SCREEN,
        SystemControlKind::LockRemoteInput => SECURITY_RESOURCE_INPUT_LOCK,
        _ => op_label,
    };
    let credential = register_security_command(&owner, canonical_target, OS_CONTROL_OP_TIMEOUT);
    let credential_for_cancel = credential.clone();
    let compensate_arc: Arc<nndesk_application::SecurityCompensationCallback> =
        Arc::new(compensate);
    let compensate_worker = Arc::clone(&compensate_arc);
    let compensate_outer = Arc::clone(&compensate_arc);
    tokio::spawn(async move {
        let outcome = run_security_command(credential, OS_CONTROL_OP_TIMEOUT, op, move |ticket| {
            compensate_worker(ticket)
        })
        .await;
        let (accepted, detail) = match outcome {
            SecurityCommandOutcome::Applied => {
                if ctx.cancel_ctrl.is_cancelled() {
                    let _ = credential_for_cancel.cancel("会话已断开");
                    revoke_security_commands_for_owner(&owner);
                    let compensation_outcome = {
                        let credential_for_comp = credential_for_cancel.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = compensate_security_command_if_revoked_with_ticket(
                                &credential_for_comp,
                                |ticket| compensate_outer(ticket),
                            );
                            credential_for_comp.mark_finished();
                            result
                        })
                        .await
                        .unwrap_or_else(|err| {
                            SecurityCompensationOutcome::Failed(format!(
                                "补偿阻塞任务异常终止：{err}"
                            ))
                        })
                    };
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    let detail = match compensation_outcome {
                        SecurityCompensationOutcome::Applied => {
                            "会话已断开，安全命令已撤销并触发补偿恢复".to_owned()
                        }
                        SecurityCompensationOutcome::SkippedSuperseded => {
                            "会话已断开且已有更新代次承接，已跳过陈旧补偿恢复".to_owned()
                        }
                        SecurityCompensationOutcome::Failed(err) => {
                            format!("会话已断开，安全命令已撤销且补偿恢复失败：{err}")
                        }
                    };
                    (false, Some(detail))
                } else {
                    on_success(&ctx.power_guard);
                    (true, None)
                }
            }
            SecurityCommandOutcome::Failed(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                (false, Some(reason))
            }
            SecurityCommandOutcome::AbortedBeforeEffect => (
                false,
                Some(format!("{op_label}在产生系统副作用前已超时/撤销，未执行")),
            ),
            SecurityCommandOutcome::RevokedAfterEffect {
                op_error,
                compensation_error,
            } => {
                warn!(
                    session_id = %ctx.session_id,
                    action = ?kind,
                    op_error = op_error.as_deref().unwrap_or(""),
                    compensation_error = compensation_error.as_deref().unwrap_or(""),
                    "{op_label}调用后凭证已撤销，已触发补偿恢复"
                );
                let detail = match (op_error, compensation_error) {
                    (_, Some(comp)) => format!("安全命令已撤销，且补偿恢复失败：{comp}"),
                    (Some(op), None) => format!("安全命令已撤销且原操作失败：{op}"),
                    (None, None) => "安全命令已撤销，迟到副作用已补偿恢复".to_owned(),
                };
                (false, Some(detail))
            }
            SecurityCommandOutcome::TimedOut => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}执行超时，已撤销命令凭证");
                (
                    false,
                    Some(format!(
                        "{op_label}执行超时（6s），已撤销凭证并禁止迟到生效"
                    )),
                )
            }
        };
        match request_seq {
            Some(seq) => {
                send_system_control_ack_tracked(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    &ctx.system_control,
                    &ctx.proactive_push_mailbox,
                    &ctx.security_ack_tx_lock,
                    TrackedSystemAckRequest {
                        action: kind,
                        owner: Some(&owner),
                        request_seq: seq,
                        accepted,
                        detail,
                    },
                )
                .await;
            }
            None => {
                send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, kind, accepted, detail)
                    .await;
            }
        }
    });
}

/// 统一系统控制回执任务：旧消息维持无序号回执，带序号请求回传账本真实状态。
fn spawn_system_ack_op_inner<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.power_guard);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                match request_seq {
                    Some(seq) => {
                        send_system_control_ack_tracked(
                            &ctx.peer_ctrl,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: true,
                                detail: None,
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, kind, true, None)
                            .await;
                    }
                }
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                match request_seq {
                    Some(seq) => {
                        send_system_control_ack_tracked(
                            &ctx.peer_ctrl,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: false,
                                detail: Some(reason),
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(
                            &ctx.peer_ctrl,
                            &ctx.webrtc_slot,
                            kind,
                            false,
                            Some(reason),
                        )
                        .await;
                    }
                }
            }
        }
    });
}

/// 旧版布尔开关独立保留 `set_privacy_screen` 语义与独立凭证生命周期，避免改变既有后端审计序列。
pub(crate) fn spawn_privacy_screen_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "开关远端防窥黑屏",
            owner,
        },
        move |ticket| sys.set_privacy_screen_with_ticket(enabled, ticket),
        move |guard| guard.mark_privacy_screen(enabled),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 异步派发 `PrivacyScreen` / `SetPrivacyMode` 精细防窥模式控制（独立凭证生命周期）。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlRxContext>, mode: PrivacyScreenMode) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "切换远端防窥模式",
            owner,
        },
        move |ticket| sys.set_privacy_mode_with_ticket(mode, ticket),
        move |guard| guard.mark_privacy_screen(active),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 带请求序号的精细防窥模式控制，回执携带真实生效模式供主控端对账。
pub(crate) fn spawn_tracked_privacy_mode_op(
    ctx: Arc<ControlRxContext>,
    mode: PrivacyScreenMode,
    request_seq: u64,
) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: Some(request_seq),
            op_label: "切换远端防窥模式",
            owner,
        },
        move |ticket| sys.set_privacy_mode_with_ticket(mode, ticket),
        move |guard| guard.mark_privacy_screen(active),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 旧版物理键鼠锁定请求（独立凭证生命周期与 owner 隔离）。
pub(crate) fn spawn_lock_remote_input_op(ctx: Arc<ControlRxContext>, locked: bool) {
    let sys = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_sys = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: None,
            op_label: "切换远端物理键鼠锁定状态",
            owner,
        },
        move |ticket| sys.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |guard| guard.mark_input_locked(locked),
        move |ticket| {
            comp_sys.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

/// 带请求序号的物理键鼠锁定请求（独立凭证生命周期与 owner 隔离）。
pub(crate) fn spawn_tracked_lock_remote_input_op(
    ctx: Arc<ControlRxContext>,
    locked: bool,
    request_seq: u64,
) {
    let sys = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_sys = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: Some(request_seq),
            op_label: "切换远端物理键鼠锁定状态",
            owner,
        },
        move |ticket| sys.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |guard| guard.mark_input_locked(locked),
        move |ticket| {
            comp_sys.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

/// 旧版请求与多槽请求共享设备身份校验，不再按分辨率猜测新屏归属。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_virtual_display_attach_task(
        ctx,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

/// 多槽位请求只通过控制消息传递尺寸，设备识别遵循挂载句柄。
pub(crate) fn spawn_attach_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u32,
    mode: VirtualDisplayMode,
) {
    run_virtual_display_attach_task(
        ctx,
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

/// 挂载只执行一次，枚举期间代际变化时仅对同一槽位和令牌重新探测，避免重复创建设备或发送回执。
///
/// 设计原因与约束：
/// - 供显式挂载虚拟屏（`SystemControlKind::VirtualDisplay`）与物理分辨率超上限自动回退超级屏（`SystemControlKind::DisplayMode`）复用同一闭环；
/// - 调用方必须已获取 `ctx.display_op_lock`，内部严禁再次获取该锁以免发生非重入异步互斥锁死锁；
/// - 最终未被系统确认时按挂载前快照定向回收本次新增句柄，避免驱动已建屏却持续探测不到目标时累积占槽。
async fn attach_virtual_display_locked(
    ctx: &Arc<ControlRxContext>,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let prev_names: HashSet<String> = ctx
        .orchestrator
        .displays()
        .into_iter()
        .map(|d| d.name)
        .collect();
    // 本次尝试的确认状态：提交成功后即使后续缺屏/送达失败也不再允许回滚。
    let mut attempt = PendingDisplayAttach::begin(&ctx.orchestrator, ctx.session_id);

    let orch = Arc::clone(&ctx.orchestrator);
    let inj = Arc::clone(&ctx.injector_for_ctrl);
    let sid = ctx.session_id;
    run_blocking_bounded("挂载虚拟显示器", move || {
        let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
        orch.handle_control_message(sid, &req_msg, &mut **inj_guard)
    })
    .await?;

    if ctx.cancel_ctrl.is_cancelled() {
        return Ok(());
    }

    let Some((mut base_gen, mut handle)) = ctx.orchestrator.active_display_attachment(sid) else {
        rollback_attach_attempt(ctx, &attempt).await;
        return Err("未找到当前会话的虚拟屏".into());
    };
    for _ in 0..2 {
        let observed = tokio::select! {
            _ = ctx.cancel_ctrl.cancelled() => return Ok(()),
            observed = poll_dxgi_virtual_display(&ctx.orchestrator, &prev_names, handle.device_name()) => observed,
        };

        if let Some((real_dxgi_id, refreshed)) = observed {
            let outcome = apply_runner_and_broadcast_topology(
                ctx,
                base_gen,
                ack_kind,
                refreshed,
                Some((&handle, real_dxgi_id)),
            )
            .await;
            // 提交即确认身份：后半程（切屏/发送）失败不得让回滚拆掉已确认设备。
            attempt.observe_commit(outcome.committed);
            if outcome.delivered {
                send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, ack_kind, true, None)
                    .await;
                return Ok(());
            }
        }
        if ctx.cancel_ctrl.is_cancelled() || !ctx.orchestrator.is_session_active(sid) {
            return Ok(());
        }
        let Some((generation, current)) = ctx.orchestrator.active_display_attachment(sid) else {
            break;
        };
        if current.slot != handle.slot
            || current.token != handle.token
            || current.mode != handle.mode
        {
            break;
        }
        base_gen = generation;
        handle = current;
    }
    rollback_attach_attempt(ctx, &attempt).await;
    Err("虚拟屏尚未完成同步，请刷新显示器列表".into())
}

/// 挂载最终未被系统确认时，按本次新增句柄定向回收并交还原主流；已确认的尝试直接跳过。
///
/// 设计原因：驱动已建屏但枚举始终看不到目标时，临时号会持续占着会话主流与槽位，客户端重试会累积占槽。
/// 回收只覆盖“挂载前快照之外新增且仍未进入拓扑”的唯一屏幕，已确认设备（含被重排编号）、后来选中的屏、
/// 被替换句柄与其他会话均不受影响；驱动卸载失败只记录告警并保留句柄，作为还原/断线清理的重试依据，
/// 绝不把清理失败或本次送达失败升级成会话错误，也不把失败包装成成功。
async fn rollback_attach_attempt(ctx: &Arc<ControlRxContext>, attempt: &PendingDisplayAttach) {
    let attempt = attempt.clone();
    let orch = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let result = run_blocking_bounded("回收未确认虚拟屏", move || {
        attempt.rollback(&orch, sid)
    })
    .await;
    if let Err(error) = result {
        warn!(
            session_id = %sid,
            "未确认虚拟屏定向回收失败，已保留句柄等待还原重试：{error}"
        );
    }
}

/// 保持挂载与轮询串行，只有整个操作失败才发一次失败回执。
fn run_virtual_display_attach_task(ctx: Arc<ControlRxContext>, req_msg: ControlMessage) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) =
            attach_virtual_display_locked(&ctx, req_msg, SystemControlKind::VirtualDisplay).await
        {
            warn!(session_id = %ctx.session_id, "挂载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
        }
    });
}

/// 卸载本身会推进代际，因此在卸载之后、异步枚举之前取得基线。
pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;

        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let sid = ctx.session_id;
        if let Err(reason) = run_blocking_bounded("卸载指定虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(
                sid,
                &ControlMessage::DetachVirtualDisplay { display_id },
                &mut **inj_guard,
            )
        })
        .await
        {
            warn!(session_id = %sid, display_id, "卸载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::DetachVirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

/// 还原完成才取得代际，避免旧枚举反向覆盖其他会话的更新。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let power_guard = ctx.power_guard.clone();
        let sid = ctx.session_id;
        if let Err(reason) =
            run_blocking_bounded("还原远端显示器拓扑与分辨率缩放", move || {
                let vdisp_res = {
                    let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
                    orch.handle_control_message(
                        sid,
                        &ControlMessage::RestoreDisplays,
                        &mut **inj_guard,
                    )
                };
                let phys_res = power_guard.restore_display_settings_now();
                vdisp_res.and(phys_res)
            })
            .await
        {
            warn!(session_id = %sid, "还原远端显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::RestoreDisplays,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::RestoreDisplays,
        )
        .await;
    });
}

/// 模式变更成功后才确定异步枚举的代际，拒绝其间已失效的显示器快照。
/// - 物理屏支持目标模式时直接切换并标记 `power_guard` 以便断开时复原；
/// - 遇到物理屏上限/任意尺寸不匹配（`physical_display_mode_mismatch`）时，自动无感回退挂载独占超级屏承载目标分辨率；
/// - 若被控端尚未安装虚拟屏驱动导致超级屏回退亦失败，返回干净人性化的中文引导，绝不向用户裸露 `physical_display_mode_mismatch` 内部码。
pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整显示器分辨率", move || {
            sys.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                let base_gen = ctx.orchestrator.displays_with_generation().0;
                let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    base_gen,
                    refreshed,
                    SystemControlKind::DisplayMode,
                )
                .await;
            }
            Err(reason) if is_physical_display_mode_mismatch(&reason) => {
                // 若当前目标本身已是虚拟屏/超级屏，严禁触发 `make_primary: true` 覆盖式回退以免拆毁扩展虚拟屏或造成物理屏反复闪烁。
                let target_is_virtual = ctx
                    .orchestrator
                    .displays()
                    .into_iter()
                    .find(|d| d.id == display_id)
                    .is_some_and(|d| d.is_virtual);
                if target_is_virtual {
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        &ctx.webrtc_slot,
                        SystemControlKind::DisplayMode,
                        false,
                        Some(format!(
                            "当前虚拟显示器暂不支持 {width}×{height}，请在虚拟屏支持的分辨率档位中选择"
                        )),
                    )
                    .await;
                    return;
                }
                let fallback_msg = ControlMessage::RequestVirtualDisplay {
                    width,
                    height,
                    refresh_hz: if refresh_hz == 0 { 60 } else { refresh_hz },
                    make_primary: true,
                };
                if let Err(fallback_err) = attach_virtual_display_locked(
                    &ctx,
                    fallback_msg,
                    SystemControlKind::DisplayMode,
                )
                .await
                {
                    warn!(
                        session_id = %ctx.session_id,
                        display_id,
                        width,
                        height,
                        refresh_hz,
                        "物理屏不支持请求分辨率且自动回退独占超级屏不可用：{fallback_err}"
                    );
                    let detail = if fallback_err.contains("正在使用虚拟屏")
                        || fallback_err.contains("冲突")
                    {
                        fallback_err
                    } else {
                        PHYSICAL_DISPLAY_FALLBACK_USER_HINT.to_owned()
                    };
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        &ctx.webrtc_slot,
                        SystemControlKind::DisplayMode,
                        false,
                        Some(detail),
                    )
                    .await;
                }
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}
