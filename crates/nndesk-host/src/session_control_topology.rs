//! 无头被控端 DXGI 虚拟屏轮询匹配、测试覆盖拓扑合成与 `DisplayTopology` 广播辅助（`session_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{collections::HashSet, time::Duration};

use nndesk_application::{ControlMessage, ports::media::DisplayInfo};
use nndesk_media::{CaptureFactory, capture::VirtualDisplaySettleTracker};
use nndesk_protocol::SystemControlKind;

use crate::{
    session_control::{ControlContext, send_system_control_ack},
    shared_peer::display_infos_to_descriptors,
};

const VIRTUAL_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const VIRTUAL_DISPLAY_POLL_MAX_STEPS: usize = 15;
const VIRTUAL_DISPLAY_SETTLE_STREAK: usize = 2;

/// 轮询 DXGI 显示器列表等待新挂载的虚拟显示器几何模式落稳（连续 2 轮尺寸/坐标一致）并解析其真实 `display_id`。
pub(super) async fn poll_dxgi_virtual_display(
    prev_names: &HashSet<String>,
    expected_device_name: Option<&str>,
    fallback_id: u16,
    target_w: u32,
    target_h: u32,
) -> (u16, Vec<DisplayInfo>) {
    let mut latest = Vec::new();
    let mut settle = VirtualDisplaySettleTracker::new(VIRTUAL_DISPLAY_SETTLE_STREAK);
    for step in 0..VIRTUAL_DISPLAY_POLL_MAX_STEPS {
        if step > 0 {
            tokio::time::sleep(VIRTUAL_DISPLAY_POLL_STEP).await;
        }
        latest = tokio::task::spawn_blocking(|| {
            CaptureFactory::enumerate_displays().unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        let found = find_activated_virtual_display(
            &latest,
            prev_names,
            expected_device_name,
            target_w,
            target_h,
        );
        if settle.observe(found)
            && let Some(settled) = found
        {
            return (settled.id, latest);
        }
    }
    // 轮询超时时仅允许命中预期设备名或本次新出现的虚拟屏，绝不回退到 `prev_names` 中已有的其他虚拟屏导致串槽。
    let resolved_id = latest
        .iter()
        .find(|d| expected_device_name.is_some_and(|dev| d.name.eq_ignore_ascii_case(dev)))
        .or_else(|| {
            latest
                .iter()
                .find(|d| d.is_virtual && !prev_names.contains(&d.name))
        })
        .or_else(|| {
            latest
                .iter()
                .find(|d| d.id == fallback_id && !prev_names.contains(&d.name))
        })
        .map(|d| d.id)
        .unwrap_or(fallback_id);
    (resolved_id, latest)
}

fn find_activated_virtual_display<'a>(
    displays: &'a [DisplayInfo],
    prev_names: &HashSet<String>,
    expected_device_name: Option<&str>,
    target_w: u32,
    target_h: u32,
) -> Option<&'a DisplayInfo> {
    if let Some(dev) = expected_device_name
        && let Some(by_dev) = displays.iter().find(|d| d.name.eq_ignore_ascii_case(dev))
    {
        return Some(by_dev);
    }
    if let Some(exact_new) = displays.iter().find(|d| {
        d.is_virtual && !prev_names.contains(&d.name) && d.width == target_w && d.height == target_h
    }) {
        return Some(exact_new);
    }
    if let Some(vdisp) = displays
        .iter()
        .find(|d| d.is_virtual && !prev_names.contains(&d.name))
    {
        return Some(vdisp);
    }
    displays.iter().find(|d| {
        !prev_names.contains(&d.name) && {
            let lower = d.name.to_ascii_lowercase();
            lower.contains("virtual")
                || lower.contains("idd")
                || lower.contains("nndesk")
                || lower.contains("parsec")
                || lower.contains("indirect")
        }
    })
}

pub(super) fn synthesize_virtual_display_list(
    base_displays: &[DisplayInfo],
    target_display: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) -> Vec<DisplayInfo> {
    let mut list = base_displays.to_vec();
    if make_primary {
        for item in &mut list {
            item.is_primary = false;
        }
    }
    let next_x = list
        .iter()
        .map(|d| d.x.saturating_add(d.width as i32))
        .max()
        .unwrap_or(0);
    list.retain(|d| d.id != target_display);
    list.push(DisplayInfo {
        id: target_display,
        name: format!("NNDesk Virtual Display #{target_display}"),
        model_name: Some("nnDesk Virtual".to_owned()),
        width,
        height,
        refresh_hz,
        x: next_x,
        y: 0,
        is_primary: make_primary,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    });
    list
}

pub(super) async fn enumerate_displays_or_override(ctx: &ControlContext) -> Vec<DisplayInfo> {
    match &ctx.deps.displays_override {
        Some(base) => base.clone(),
        None => {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        }
    }
}

pub(super) async fn apply_runner_and_broadcast_topology(
    ctx: &ControlContext,
    switch_to_display: Option<u16>,
    refreshed: Vec<DisplayInfo>,
) {
    if let Some(runner) = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        if let Some(display_id) = switch_to_display {
            let _ = runner.switch_display(display_id);
        }
        runner.request_idr();
    }
    if !refreshed.is_empty() {
        let active_ids: HashSet<u16> = refreshed.iter().map(|d| d.id).collect();
        ctx.subordinate_runners
            .prune_removed_displays(&active_ids)
            .await;
    }
    ctx.injector
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .update_displays(refreshed.clone());
    let descriptors = display_infos_to_descriptors(&refreshed);
    ctx.orchestrator.update_displays(descriptors.clone());
    let _ = ctx
        .webrtc_slot
        .send_control_prefer_p2p(&ctx.peer, &ControlMessage::DisplayTopology(descriptors))
        .await;
}

pub(super) async fn switch_runner_and_broadcast_topology(
    ctx: &ControlContext,
    switch_to_display: Option<u16>,
    refreshed: Vec<DisplayInfo>,
    ack_kind: SystemControlKind,
) {
    apply_runner_and_broadcast_topology(ctx, switch_to_display, refreshed).await;
    send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, ack_kind, true, None).await;
}
