//! 无头被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器。
//!
//! @author kongweiguang

#[path = "session_control_display_ops.rs"]
mod display_ops;
#[path = "session_control_topology.rs"]
mod topology;

pub(crate) use display_ops::{
    spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_set_display_mode_op,
    spawn_set_display_scale_op,
};

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, ControlMessage};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use nndesk_protocol::SystemControlKind;
use tokio::sync::Mutex as AsyncMutex;
use tracing::warn;

use topology::{
    apply_runner_and_broadcast_topology, enumerate_displays_or_override, poll_dxgi_virtual_display,
    switch_runner_and_broadcast_topology, synthesize_virtual_display_list,
};

use crate::session_control::{ControlContext, SessionControlState, send_system_control_ack};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 物理屏分辨率超限且未启用虚拟屏驱动时返回给主控端的人性化中文引导（严禁裸露内部英文标识）。
pub(super) const PHYSICAL_DISPLAY_FALLBACK_USER_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 在阻塞线程池中有界执行同步 OS 操作。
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

/// 在独立后台任务中有界执行单项宿主机 OS 控制动作并回发 `SystemControlAck`。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    on_success: M,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.control_state);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                        true,
                    )
                    .await;
                    return;
                }
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, false, Some(reason))
                    .await;
            }
        }
    });
}

pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlContext>, mode: PrivacyScreenMode) {
    let target_active = mode != PrivacyScreenMode::Off;
    let control = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        move |state| {
            state
                .privacy_screen_active
                .store(target_active, Ordering::SeqCst);
        },
        move || control.set_privacy_mode(mode),
    );
}

pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_attach_virtual_display_task(
        ctx,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

pub(crate) fn spawn_attach_virtual_display_op(
    ctx: Arc<ControlContext>,
    slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u32,
    mode: VirtualDisplayMode,
) {
    run_attach_virtual_display_task(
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

/// 在阻塞线程池中有界执行单条 `HostSessionOrchestrator::handle_control_message` 控制消息处理。
async fn handle_control_blocking(
    ctx: &ControlContext,
    op_label: &'static str,
    msg: ControlMessage,
) -> Result<(), String> {
    let orch = Arc::clone(&ctx.orchestrator);
    let inj = Arc::clone(&ctx.injector);
    let sid = ctx.session_id;
    run_blocking_bounded(op_label, move || {
        let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
        orch.handle_control_message(sid, &msg, &mut **inj_guard)
    })
    .await
}

/// 在已持有 `ctx.display_op_lock` 的前提下激活虚拟屏、对齐 DXGI `display_id` 并广播最新拓扑与指定 `ack_kind` 回执。
///
/// 设计原因与约束：供显式虚拟屏请求与 `SetDisplayMode` 超物理屏上限自动回退超级屏复用，调用方必须已持有 `display_op_lock`。
pub(super) async fn attach_virtual_display_locked(
    ctx: &Arc<ControlContext>,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let (width, height, refresh_hz, make_primary) = match &req_msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => (*width, *height, *refresh_hz, *make_primary),
        ControlMessage::AttachVirtualDisplay {
            width,
            height,
            refresh_hz,
            mode,
            ..
        } => (
            *width,
            *height,
            u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60),
            *mode == VirtualDisplayMode::SuperScreenExclusive,
        ),
        _ => (1920, 1080, 60, false),
    };
    let prev_names: HashSet<String> = ctx
        .orchestrator
        .displays()
        .into_iter()
        .map(|d| d.name)
        .collect();

    handle_control_blocking(ctx, "激活虚拟显示器", req_msg).await?;
    if ctx.cancel.is_cancelled() {
        return Ok(());
    }

    let sid = ctx.session_id;
    let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
    let expected_device_name = ctx
        .orchestrator
        .session_virtual_displays(sid)
        .into_iter()
        .find(|h| h.display_id == handle_display_id)
        .and_then(|h| h.device_name().map(str::to_owned));
    let (real_dxgi_id, refreshed) = match &ctx.deps.displays_override {
        Some(base_displays) => (
            handle_display_id,
            synthesize_virtual_display_list(
                base_displays,
                handle_display_id,
                width,
                height,
                refresh_hz,
                make_primary,
            ),
        ),
        None => {
            poll_dxgi_virtual_display(
                &prev_names,
                expected_device_name.as_deref(),
                handle_display_id,
                width,
                height,
            )
            .await
        }
    };

    if real_dxgi_id != handle_display_id {
        let _ = ctx
            .orchestrator
            .rebind_virtual_display_id(sid, handle_display_id, real_dxgi_id);
        let mut inj_guard = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
        let _ = ctx.orchestrator.handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay {
                display_id: real_dxgi_id,
            },
            &mut **inj_guard,
        );
    }

    switch_runner_and_broadcast_topology(ctx, Some(real_dxgi_id), refreshed, ack_kind).await;
    Ok(())
}

fn run_attach_virtual_display_task(ctx: Arc<ControlContext>, req_msg: ControlMessage) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) =
            attach_virtual_display_locked(&ctx, req_msg, SystemControlKind::VirtualDisplay).await
        {
            warn!(session_id = %ctx.session_id, "激活虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
        }
    });
}

pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        if let Err(reason) = handle_control_blocking(
            &ctx,
            "卸载虚拟显示器",
            ControlMessage::DetachVirtualDisplay { display_id },
        )
        .await
        {
            let kind = SystemControlKind::DetachVirtualDisplay;
            send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, false, Some(reason)).await;
            return;
        }

        let refreshed = enumerate_displays_or_override(&ctx).await;
        let next_active = ctx
            .orchestrator
            .active_display_id(ctx.session_id)
            .or_else(|| refreshed.first().map(|d| d.id));
        switch_runner_and_broadcast_topology(
            &ctx,
            next_active,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let virtual_res =
            handle_control_blocking(&ctx, "还原虚拟显示器", ControlMessage::RestoreDisplays).await;

        let control = Arc::clone(&ctx.system_control);
        let mode_res = run_blocking_bounded("还原物理分辨率与缩放设置", move || {
            control.restore_display_settings()
        })
        .await;

        let mut errors = Vec::new();
        if let Err(reason) = virtual_res {
            errors.push(reason);
        }
        if let Err(reason) = mode_res {
            errors.push(reason);
        } else {
            ctx.control_state
                .display_mode_modified
                .store(false, Ordering::SeqCst);
        }

        let refreshed = enumerate_displays_or_override(&ctx).await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| {
                ctx.orchestrator
                    .active_display_id(ctx.session_id)
                    .unwrap_or(0)
            });

        if errors.is_empty() {
            switch_runner_and_broadcast_topology(
                &ctx,
                Some(target_display),
                refreshed,
                SystemControlKind::RestoreDisplays,
            )
            .await;
            return;
        }
        if errors.len() < 2 {
            apply_runner_and_broadcast_topology(&ctx, Some(target_display), refreshed).await;
        }
        send_system_control_ack(
            &ctx.peer,
            &ctx.webrtc_slot,
            SystemControlKind::RestoreDisplays,
            false,
            Some(errors.join("；")),
        )
        .await;
    });
}

pub(crate) fn new_async_op_lock() -> AsyncMutex<()> {
    AsyncMutex::new(())
}
