//! 无头被控端物理屏分辨率、DPI 缩放与已安装应用目录后台操作（`session_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::ControlMessage;
use nndesk_infrastructure::PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE;
use nndesk_protocol::SystemControlKind;
use tracing::warn;

use super::{
    PHYSICAL_DISPLAY_FALLBACK_USER_HINT, attach_virtual_display_locked, run_blocking_bounded,
    topology::{enumerate_displays_or_override, switch_runner_and_broadcast_topology},
};
use crate::session_control::{
    ControlContext, restore_system_control_bounded, send_system_control_ack,
};

/// 异步枚举指定显示器的可用分辨率档位并经 P2P 优先控制通道回发 `DisplayModesList`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let modes = run_blocking_bounded("Enumerate display resolution presets", move || {
            control.list_display_modes(display_id)
        })
        .await
        .unwrap_or_default();
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(
                &ctx.peer,
                &ControlMessage::DisplayModesList { display_id, modes },
            )
            .await;
    });
}

/// 模式变更完成后固定枚举基线，避免异步查询期间的关屏被旧快照覆盖。
async fn commit_physical_display_mutation<F>(
    ctx: &ControlContext,
    display_id: u16,
    ack_kind: SystemControlKind,
    patch_override: F,
) where
    F: FnOnce(&mut nndesk_application::ports::media::DisplayInfo),
{
    ctx.control_state
        .display_mode_modified
        .store(true, Ordering::SeqCst);
    if ctx.cancel.is_cancelled() {
        restore_system_control_bounded(
            Arc::clone(&ctx.system_control),
            Arc::clone(&ctx.control_state),
            true,
        )
        .await;
        return;
    }
    let base_gen = ctx.orchestrator.displays_with_generation().0;
    let mut refreshed = enumerate_displays_or_override(ctx).await;
    if ctx.deps.displays_override.is_some()
        && let Some(item) = refreshed.iter_mut().find(|d| d.id == display_id)
    {
        patch_override(item);
    }
    switch_runner_and_broadcast_topology(ctx, base_gen, refreshed, ack_kind).await;
}

/// 异步派发 `SetDisplayMode`：遇物理屏上限（`physical_display_mode_mismatch`）时自动无感回退独占超级屏；
/// 若未启用虚拟屏驱动导致回退不可用，返回干净中文指引，杜绝向用户裸露 `physical_display_mode_mismatch`。
pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("Adjust the resolution", move || {
            control.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                commit_physical_display_mutation(
                    &ctx,
                    display_id,
                    SystemControlKind::DisplayMode,
                    |item| {
                        item.width = width;
                        item.height = height;
                        item.refresh_hz = refresh_hz;
                    },
                )
                .await;
            }
            Err(reason) if reason.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE) => {
                let target_is_virtual = ctx
                    .orchestrator
                    .displays()
                    .into_iter()
                    .find(|d| d.id == display_id)
                    .is_some_and(|d| d.is_virtual);
                if target_is_virtual {
                    send_system_control_ack(
                        &ctx.peer,
                        &ctx.webrtc_slot,
                        SystemControlKind::DisplayMode,
                        false,
                        Some(format!(
                            "The current virtual display does not support {width}×{height}. Please choose from the resolution presets the virtual display supports"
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
                    warn!(session_id = %ctx.session_id, width, height, "The automatic fallback dedicated super display is unavailable: {fallback_err}");
                    let fallback_lower = fallback_err.to_lowercase();
                    let detail = if fallback_err.contains("正在使用虚拟屏")
                        || fallback_err.contains("冲突")
                        || fallback_lower.contains("virtual display in use")
                        || fallback_lower.contains("conflict")
                        || fallback_lower.contains("used by another active")
                    {
                        fallback_err
                    } else {
                        PHYSICAL_DISPLAY_FALLBACK_USER_HINT.to_owned()
                    };
                    send_system_control_ack(
                        &ctx.peer,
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
                    &ctx.peer,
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

/// 异步执行系统 DPI 缩放修改并等待 Windows 完成通知落盘后刷新显示器拓扑广播。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("Adjust the system scaling", move || {
            control.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                tokio::time::sleep(Duration::from_millis(120)).await;
                commit_physical_display_mutation(
                    &ctx,
                    display_id,
                    SystemControlKind::DisplayScale,
                    |item| {
                        item.scale_percent = scale_percent;
                        item.dpi_scale_percent = scale_percent;
                    },
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步枚举已安装应用并经 P2P 优先控制通道回发 `InstalledAppsList`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let apps = run_blocking_bounded("Enumerate installed apps", move || {
            control.list_installed_apps()
        })
        .await
        .unwrap_or_default();
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer, &ControlMessage::InstalledAppsList { apps })
            .await;
    });
}
