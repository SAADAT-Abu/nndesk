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

use nndesk_application::{AppError, ControlMessage, SystemControlKind};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use tracing::warn;

use topology::{
    enumerate_displays_blocking, poll_dxgi_virtual_display, switch_runner_and_broadcast_topology,
};

use crate::host_control::{
    ControlRxContext, HostPowerSessionGuard, restore_power_guard_bounded, send_system_control_ack,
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
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.power_guard);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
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
    });
}

/// 异步派发 `SetPrivacyMode` 精细防窥模式控制。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlRxContext>, mode: PrivacyScreenMode) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        move || sys.set_privacy_mode(mode),
        move |guard| guard.mark_privacy_screen(active),
    );
}

/// 异步派发旧版 `RequestVirtualDisplay` 兼容请求。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_virtual_display_attach_task(
        ctx,
        width,
        height,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

/// 异步派发多槽位 `AttachVirtualDisplay`：挂载新虚拟屏、轮询真实 DXGI 编号并广播拓扑。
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
        width,
        height,
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

/// 在已持有 `ctx.display_op_lock` 的前提下执行虚拟显示器挂载、轮询对齐真实 DXGI `display_id` 并广播最新拓扑与指定 `ack_kind` 成功回执。
///
/// 设计原因与约束：
/// - 供显式挂载虚拟屏（`SystemControlKind::VirtualDisplay`）与物理分辨率超上限自动回退超级屏（`SystemControlKind::DisplayMode`）复用同一闭环；
/// - 调用方必须已获取 `ctx.display_op_lock`，内部严禁再次获取该锁以免发生非重入异步互斥锁死锁。
async fn attach_virtual_display_locked(
    ctx: &Arc<ControlRxContext>,
    width: u32,
    height: u32,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let prev_names: HashSet<String> = ctx
        .orchestrator
        .displays()
        .into_iter()
        .map(|d| d.name)
        .collect();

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

    let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
    let expected_device_name = ctx
        .orchestrator
        .session_virtual_displays(sid)
        .into_iter()
        .find(|h| h.display_id == handle_display_id)
        .and_then(|h| h.device_name().map(str::to_owned));
    let (real_dxgi_id, refreshed) = poll_dxgi_virtual_display(
        &prev_names,
        expected_device_name.as_deref(),
        handle_display_id,
        width,
        height,
    )
    .await;

    if real_dxgi_id != handle_display_id {
        let _ = ctx
            .orchestrator
            .rebind_virtual_display_id(sid, handle_display_id, real_dxgi_id);
        let mut inj_guard = ctx
            .injector_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner());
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

fn run_virtual_display_attach_task(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    req_msg: ControlMessage,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) = attach_virtual_display_locked(
            &ctx,
            width,
            height,
            req_msg,
            SystemControlKind::VirtualDisplay,
        )
        .await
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

/// 异步派发 `DetachVirtualDisplay`：先回收该屏从属编码器，再卸载指定虚拟屏并刷新拓扑。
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

        let refreshed = enumerate_displays_blocking().await;
        let next_active = ctx
            .orchestrator
            .active_display_id(sid)
            .filter(|id| refreshed.is_empty() || refreshed.iter().any(|d| d.id == *id))
            .or_else(|| {
                refreshed
                    .iter()
                    .find(|d| d.is_primary)
                    .or_else(|| refreshed.first())
                    .map(|d| d.id)
            });

        switch_runner_and_broadcast_topology(
            &ctx,
            next_active,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

/// 异步派发 `RestoreDisplays`：还原全部虚拟显示器与物理分辨率/DPI 缩放并广播拓扑。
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

        let refreshed = enumerate_displays_blocking().await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| ctx.orchestrator.active_display_id(sid).unwrap_or(0));

        switch_runner_and_broadcast_topology(
            &ctx,
            Some(target_display),
            refreshed,
            SystemControlKind::RestoreDisplays,
        )
        .await;
    });
}

/// 异步派发 `SetDisplayMode`：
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
                let refreshed = enumerate_displays_blocking().await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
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
                    width,
                    height,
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
