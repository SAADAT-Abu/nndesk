//! 远程桌面会话窗口的帧推送、光标更新、系统控制回执消费、快照同步与轻状态 Toast 生命周期管理。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

#[path = "lifecycle_snapshot_eq.rs"]
mod snapshot_eq;

use std::{sync::Arc, time::Instant};

use gpui_kit::Context;
use nndesk_application::{
    CursorShapeUpdate, MacKeyMapping, SystemControlKind, ViewerSessionSnapshot,
    ports::media::DecodedFrame,
};
use nndesk_domain::{AccessMode, SessionPhase};

pub(crate) use snapshot_eq::resolve_window_local_display_spec;
use snapshot_eq::viewer_snapshot_visibly_equal;

use crate::{
    bridge::SystemControlAck,
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::{
            BannerTone, ControlCapabilityDecision, CustomCursorGateInput,
            SYSTEM_CONTROL_ACK_TIMEOUT, SessionFeature, evaluate_custom_cursor_render,
            evaluate_feature_capability, sync_input_bridge_from_snapshot_with_overlay,
        },
        capture_policy::{CanvasCaptureInput, clear_all_session_overlays, resolve_canvas_capture},
        control_center_quality::BitrateChoice,
        display_resolution_model::{
            DisplayResolutionMode, commit_resolution_transition, rollback_resolution_transition,
            rollback_resolution_transition_if_expired, sync_baseline_display_resolutions,
        },
        topbar_tabs::{reconcile_session_slots, reconcile_snapshot_slots},
        uipi_elevation_model::is_passive_uipi_block_probe,
    },
};

/// 从当前协商原因列表中筛出此前未展示且本次重复出现的有效原因，保持首次出现顺序。
/// 编排器会把历史原因合并进新协商，只有这里按条去重才能避免重复弹出同一降级提示。
pub fn collect_unseen_adjustment_reasons(seen: &[String], current: &[String]) -> Vec<String> {
    let mut fresh = Vec::new();
    for reason in current {
        if !reason.trim().is_empty() && !seen.contains(reason) && !fresh.contains(reason) {
            fresh.push(reason.clone());
        }
    }
    fresh
}

/// 判定一次快照切换是否需要清空上一帧画布缓存：
/// - `Reconnecting` 及其间的 `ConnectingTransport` / `Authenticating` / `NegotiatingStream`
///   重连进度阶段始终保留最后一帧，避免自动重连链路上画面闪黑；
/// - 仅在进入 `Streaming` 且属于新流（换代或从非推流阶段跨入）时清空旧代残帧，
///   由调用方先应用快照再推入新代首帧，避免清除刚到位的新鲜画面。
pub const fn should_clear_frame_store_for_snapshot(
    generation_changed: bool,
    previous_phase: SessionPhase,
    next_phase: SessionPhase,
) -> bool {
    if !matches!(next_phase, SessionPhase::Streaming) {
        return false;
    }
    generation_changed || !matches!(previous_phase, SessionPhase::Streaming)
}

impl RemoteSessionView {
    /// 以零拷贝所有权方式推送最新解码 BGRA 帧到画布缓存，并返回共享 `Arc<RenderImage>` 供按需截屏复用。
    pub fn push_decoded_frame_owned(
        &mut self,
        frame: DecodedFrame,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui_pre::RenderImage>> {
        match self.frame_store.push_decoded_frame_owned(frame) {
            Ok(image) => {
                // 首帧到达立即取消 8s 延迟引导定时器并重置刷新在途态，避免首帧后残留任务或遮罩。
                self.clear_waiting_frame_overlay_state();
                self.restore_capture_after_waiting_overlay_hidden();
                cx.notify();
                Some(image)
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                None
            }
        }
    }

    /// 推送最新解码 BGRA 帧到画布缓存，旧帧自动排队等待下一帧 `window.drop_image(...)` 回收。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame, cx: &mut Context<Self>) {
        if let Err(err) = self.frame_store.push_decoded_frame(frame) {
            self.show_error_banner(err, cx);
            return;
        }
        self.clear_waiting_frame_overlay_state();
        self.restore_capture_after_waiting_overlay_hidden();
        cx.notify();
    }

    /// 首帧到达撤除等待覆盖层后立即按统一捕获策略恢复键盘捕获态，
    /// 不等待下一轮 240ms 快照轮询，避免首帧已出画但输入仍被短暂隔离。
    fn restore_capture_after_waiting_overlay_hidden(&mut self) {
        let should_capture = resolve_canvas_capture(CanvasCaptureInput::new(
            self.capture_system_combos,
            self.snapshot.phase == SessionPhase::Streaming,
            self.snapshot.access_mode == AccessMode::FullControl,
            self.has_blocking_overlay(),
        ));
        self.input_bridge.set_capturing(should_capture);
    }

    /// 消费来自 Plane 0 的 `CursorShapeUpdate`（RGBA32 + 热点），更新 0ms 本地硬件光标叠加层。
    pub fn push_cursor_shape(&mut self, update: &CursorShapeUpdate, cx: &mut Context<Self>) {
        if let Err(err) = self.cursor_overlay.apply_update(update) {
            self.show_error_banner(err, cx);
            return;
        }
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 回执消费前区分挂载与独占屏，避免挂载误提交并行的分辨率切换。拓扑先到则用最新快照完成绑定。
    ///
    /// 设计原因与约束：
    /// - `InputElevationRequired` 经由 `uipi_elevation.consume_ack` 过滤被动 `SendInput / UIPI` 阻断探测包，
    ///   杜绝远端等待确认 UAC 期间鼠标移动 1px 误消费在途标志或误弹红色失败 Toast；
    /// - `DisplayMode` 与 `VirtualDisplay` 回执成功时提交目标模式至最新活跃屏，拒绝时立即精确回滚至切换前模式；
    /// - 收到 `displays_restored` 时重置分辨率模式至 `FollowRemote` 并标记待下一帧物理拓扑到达时刷新基线分辨率。
    pub fn apply_system_control_ack(&mut self, ack: SystemControlAck, cx: &mut Context<Self>) {
        let before = self.control_ack_snapshot();
        let exclusive_ack = matches!(ack.action, SystemControlKind::VirtualDisplay)
            && before.pending_virtual_display.is_some()
            && before.pending_attach.is_none();
        let outcome = if matches!(
            ack.action,
            SystemControlKind::InputElevationRequired
                | SystemControlKind::EnableHostService
                | SystemControlKind::HostServiceTakeover
        ) {
            if ack.accepted {
                self.uac_secure_desktop_warning = false;
                self.uac_warning_dismissed = false;
            } else if is_passive_uipi_block_probe(&ack) {
                self.set_uac_secure_desktop_warning(true, cx);
            }
            self.uipi_elevation.consume_ack(&ack)
        } else {
            self.with_control_ack(|state| state.apply_ack(&ack))
        };
        if exclusive_ack || matches!(ack.action, SystemControlKind::DisplayMode) {
            if ack.accepted {
                let active_id = self.snapshot.active_display_id.unwrap_or(0);
                commit_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.pending_resolution_transition,
                    active_id,
                );
            } else {
                let _ = rollback_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.adaptive_window_resolution,
                    &mut self.last_adaptive_target,
                    &mut self.pending_resolution_transition,
                );
            }
        }
        if outcome.virtual_display_accepted {
            // 与后台 ACK 生产者共用同一 tracker 互斥锁，仅原子更新虚拟屏槽位相关字段，
            // 绝不再用旧快照整份写回而覆盖并发的安全模式/输入锁权威状态。
            let attached = {
                let mut state = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
                reconcile_session_slots(
                    &self.snapshot.displays,
                    &mut self.virtual_display_slots,
                    &mut state,
                )
            };
            if attached {
                self.show_banner_note("虚拟屏已创建", cx);
                return;
            }
            if let Some(preset) = self.pending_virtual_display_preset.take() {
                self.resolution_preset = preset;
            }
        } else if matches!(
            ack.action,
            SystemControlKind::VirtualDisplay
                | SystemControlKind::AttachVirtualDisplay
                | SystemControlKind::DetachVirtualDisplay
        ) {
            self.pending_virtual_display_preset = None;
        }
        if outcome.displays_restored {
            self.resolution_preset = ResolutionPreset::Auto;
            self.pending_virtual_display_preset = None;
            self.virtual_display_slots.clear();
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.pending_resolution_transition = None;
            self.display_resolution_modes.clear();
            self.refresh_baseline_on_next_snapshot = true;
        }
        if !outcome.message.trim().is_empty() {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        } else {
            cx.notify();
        }
    }

    /// 批量拉取并应用桥接队列中待处理的 `SystemControlAck` 回执，巡检 8 秒分辨率回滚与 30 秒提权超时。
    pub fn drain_and_apply_system_control_acks(&mut self, cx: &mut Context<Self>) {
        let tracked_protocol = self.bridge.supports_tracked_system_control();
        self.with_control_ack(|state| state.set_tracked_protocol(tracked_protocol));
        let polled_acks = self.bridge.poll_system_control_acks();
        for ack in polled_acks {
            self.apply_system_control_ack(ack, cx);
        }
        // 安全回执已由会话级状态机唯一提交；窗口仅读取不可变反馈结果，不再二次 apply。
        for outcome in self.bridge.poll_security_control_feedback() {
            if !outcome.message.trim().is_empty() {
                self.show_banner_with_tone(outcome.tone, outcome.message, cx);
            }
        }
        self.expire_stale_pending_acks(cx);
        let now = Instant::now();
        if rollback_resolution_transition_if_expired(
            &mut self.display_resolution_modes,
            &mut self.adaptive_window_resolution,
            &mut self.last_adaptive_target,
            &mut self.pending_resolution_transition,
            now,
            SYSTEM_CONTROL_ACK_TIMEOUT,
        ) {
            cx.notify();
        }
        if let Some(outcome) = self.uipi_elevation.expire_if_timed_out(now) {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        }
    }

    /// 热更新会话的跨平台 macOS 修饰键映射配置。
    pub fn set_mac_key_mapping(&mut self, mapping: MacKeyMapping) {
        self.input_bridge.set_mac_key_mapping(mapping);
    }

    /// 返回当前会话生效的跨平台 macOS 修饰键映射配置。
    pub const fn mac_key_mapping(&self) -> MacKeyMapping {
        self.input_bridge.mac_key_mapping()
    }

    /// 按当前快照的 `remote_os` 与 `remote_capabilities` 判定指定功能是否支持。
    pub fn feature_capability(&self, feature: SessionFeature) -> ControlCapabilityDecision {
        evaluate_feature_capability(
            feature,
            self.snapshot.remote_os,
            self.snapshot.remote_capabilities.as_ref(),
        )
    }

    /// 先撤销已失效的在途挂载，并在替换快照前按设备名迁移已确认槽位，避免拔屏后复用旧编号。
    ///
    /// 设计约束（GPU/CPU 节能）：
    /// - 仅在快照视觉字段（阶段、分辨率、遥测有效展示位、端口规则、设备名或整秒计时）实际发生变化时调用 `cx.notify()`，
    ///   杜绝 240ms 空闲轮询持续触发 GPUI Metal/DX12 重绘；仅在离开推流、进入终态或换代时清理全屏交互。
    pub fn apply_snapshot(&mut self, next: ViewerSessionSnapshot, cx: &mut Context<Self>) {
        let mut ui_changed = false;
        let reconnect_error = {
            let bridge_error = self.bridge.take_reconnect_error();
            let error = super::actions::apply_reconnect_bridge_feedback(
                &mut self.reconnect_in_flight,
                bridge_error,
            );
            if error.is_some() {
                self.reconnect_guard_timer = None;
                ui_changed = true;
            }
            error
        };
        let gen_changed = next.generation != self.snapshot.generation;
        let previous_phase = self.snapshot.phase;
        let next_phase = next.phase;
        let left_streaming =
            self.snapshot.phase == SessionPhase::Streaming && next.phase != SessionPhase::Streaming;
        if gen_changed
            || left_streaming
            || (next.phase.is_terminal() && !self.snapshot.phase.is_terminal())
        {
            self.with_control_ack(|ack| {
                ack.clear_virtual_display();
                ack.pending_restore_displays = None;
            });
            self.pending_virtual_display_preset = None;
            self.fullscreen_hud.reset_interaction();
            if self.fullscreen_hud.is_active() && self.control_center.open {
                self.close_control_center(cx);
            }
        }
        if should_clear_frame_store_for_snapshot(gen_changed, previous_phase, next_phase) {
            self.frame_store.clear();
            ui_changed = true;
        }
        if gen_changed || left_streaming {
            self.manual_p2p_upgrade_pending = None;
            self.manual_p2p_upgrade_saw_probing = false;
            self.reset_os_input_hooks();
            self.release_input_guard(cx);
            ui_changed = true;
        }
        if gen_changed {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            // 新代次重置等待计时；画面缓存由 `should_clear_frame_store_for_snapshot` 决定是否保留（重连态保留最后一帧）。
            self.clear_waiting_frame_overlay_state();
            // 安全状态机由会话在启动接收泵前唯一重置，窗口层不再各自 reset 造成竞态。
            self.bitrate_choice = BitrateChoice::Auto;
            self.custom_bitrate_enabled = false;
            self.custom_bitrate_preview_mbps = 30;
            self.game_mode_active = false;
            self.pre_game_profile = None;
            self.resolution_preset = ResolutionPreset::Auto;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.baseline_display_resolutions.clear();
            self.refresh_baseline_on_next_snapshot = false;
            self.display_resolution_modes.clear();
            self.pending_resolution_transition = None;
            self.display_modes_requested_for = None;
            self.virtual_display_slots.clear();
            self.local_view_only_override = false;
            self.uac_secure_desktop_warning = false;
            self.uac_warning_dismissed = false;
            self.uipi_elevation.reset();
            self.link_diag.reset_report();
            self.dismissed_file_offer_id = None;
            self.saving_offered_files = false;
            self.last_negotiation_reasons.clear();
            clear_all_session_overlays(
                &mut self.control_center,
                &mut self.fullscreen_hud,
                &mut self.active_topbar_popover,
                &mut self.pending_power_confirm,
                &mut self.port_forward_modal_open,
                &mut self.port_forward_error,
            );
            ui_changed = true;
        } else if next.phase.is_terminal() {
            if clear_all_session_overlays(
                &mut self.control_center,
                &mut self.fullscreen_hud,
                &mut self.active_topbar_popover,
                &mut self.pending_power_confirm,
                &mut self.port_forward_modal_open,
                &mut self.port_forward_error,
            ) {
                ui_changed = true;
            }
            if self.frozen_elapsed_secs.is_none() {
                self.frozen_elapsed_secs = Some(self.started_at.elapsed().as_secs());
                ui_changed = true;
            }
        } else if self.frozen_elapsed_secs.is_some() {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            ui_changed = true;
        }
        if self.granted_access_mode != next.access_mode {
            self.granted_access_mode = next.access_mode;
            ui_changed = true;
        }
        if (next.phase != self.snapshot.phase || gen_changed) && self.reconnect_in_flight {
            self.reconnect_in_flight = false;
            self.reconnect_guard_timer = None;
            ui_changed = true;
        }
        let path_banner = if next.phase == SessionPhase::Streaming && !gen_changed {
            super::path_feedback::path_banner(
                &self.snapshot.telemetry,
                &next.telemetry,
                self.force_relay_enabled || next.force_relay,
                &mut self.manual_p2p_upgrade_pending,
                &mut self.manual_p2p_upgrade_saw_probing,
                Instant::now(),
            )
        } else {
            None
        };
        let relay_error = self.bridge.take_force_relay_error();
        if relay_error.is_some()
            || self.force_relay_pending == Some(next.force_relay)
            || next.phase.is_terminal()
        {
            self.force_relay_pending = None;
        }
        if self.force_relay_pending.is_none() && self.force_relay_enabled != next.force_relay {
            self.force_relay_enabled = next.force_relay;
            ui_changed = true;
        }
        if let Some(host_name) = next.remote_host_name.as_deref()
            && !host_name.is_empty()
            && self.device_name != host_name
            && (nndesk_application::is_placeholder_device_name(&self.device_name)
                || self.device_name == self.snapshot.target_endpoint.short_label())
        {
            self.device_name = host_name.to_owned();
            ui_changed = true;
        }
        // 按单条原因去重：编排器会合并历史原因，只要出现新的有效降级原因才弹出提示，
        // 避免同一降级在后续遥测/重协商更新时重复刷屏。
        let adjustment_toast = next.negotiated.as_ref().and_then(|neg| {
            let new_reasons = collect_unseen_adjustment_reasons(
                &self.last_negotiation_reasons,
                &neg.adjustment_reasons,
            );
            if new_reasons.is_empty() {
                None
            } else {
                Some((neg.adjustment_reasons.clone(), new_reasons))
            }
        });
        let prev_active_id = self.snapshot.active_display_id.unwrap_or(0);
        let mut effective_next = next;
        if self.local_view_only_override {
            effective_next.access_mode = AccessMode::ViewOnly;
        }
        if !viewer_snapshot_visibly_equal(&self.snapshot, &effective_next) {
            ui_changed = true;
        }
        let attached = {
            let mut state = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
            reconcile_snapshot_slots(
                &self.snapshot.displays,
                &effective_next.displays,
                &mut self.virtual_display_slots,
                &mut state,
            )
        };
        self.snapshot = effective_next;
        let next_active_id = self.snapshot.active_display_id.unwrap_or(0);
        // 仅当确实存在在途分辨率切换（例如超物理上限自动回退独占虚拟屏产生新 `display_id`）时才迁移旧屏模式，
        // 避免用户普通点击顶栏切到新建扩展虚拟屏时偷走物理屏显式分辨率记录。
        if next_active_id != prev_active_id
            && self.pending_resolution_transition.is_some()
            && !self.display_resolution_modes.contains_key(&next_active_id)
            && let Some(new_disp) = self
                .snapshot
                .displays
                .iter()
                .find(|d| d.id == next_active_id)
            && new_disp.is_virtual
            && let Some(prev_mode) = self.display_resolution_modes.remove(&prev_active_id)
            && matches!(
                prev_mode,
                DisplayResolutionMode::FollowLocal | DisplayResolutionMode::Custom { .. }
            )
        {
            self.display_resolution_modes
                .insert(next_active_id, prev_mode);
            ui_changed = true;
        }
        let saw_physical = sync_baseline_display_resolutions(
            &mut self.baseline_display_resolutions,
            &self.snapshot.displays,
            self.refresh_baseline_on_next_snapshot,
        );
        if self.refresh_baseline_on_next_snapshot && saw_physical {
            self.refresh_baseline_on_next_snapshot = false;
        }
        if attached {
            self.show_banner_note("虚拟屏已创建", cx);
        }
        let has_blocking_overlay = self.has_blocking_overlay();
        sync_input_bridge_from_snapshot_with_overlay(
            &mut self.input_bridge,
            self.bridge.as_ref(),
            &self.snapshot,
            self.snapshot.access_mode,
            self.capture_system_combos,
            has_blocking_overlay,
        );
        if self.port_forward_modal_open {
            let next_rules = self.bridge.port_forward_rules();
            if next_rules != self.port_forward_rules {
                self.port_forward_rules = next_rules;
                ui_changed = true;
            }
        }
        self.sync_local_cursor_visibility();
        let current_elapsed = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        if self.last_notified_elapsed_secs != Some(current_elapsed) {
            self.last_notified_elapsed_secs = Some(current_elapsed);
            ui_changed = true;
        }
        if self.sync_waiting_first_frame_timer(cx) {
            ui_changed = true;
        }
        if let Some((all_reasons, reasons)) = adjustment_toast {
            self.last_negotiation_reasons = all_reasons;
            self.show_banner_with_tone(BannerTone::Info, reasons.join("；"), cx);
        } else if ui_changed {
            cx.notify();
        }
        if let Some(error) = reconnect_error {
            self.show_error_banner(error, cx);
        } else if let Some(error) = relay_error {
            self.show_error_banner(error, cx);
        } else if let Some(note) = path_banner {
            self.show_banner_with_tone(BannerTone::Info, note, cx);
        }
    }

    /// 返回当前会话是否处于活跃推流阶段。
    pub fn is_streaming(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
    }

    /// 返回当前是否允许向远端注入键鼠输入（仅推流中且为完全控制模式）。
    pub fn can_control_remote(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
            && self.snapshot.access_mode == AccessMode::FullControl
    }

    /// 返回当前画布是否存在遮挡型本地菜单、确认弹窗或等待首帧覆盖层。
    pub(crate) fn has_blocking_overlay(&self) -> bool {
        self.control_center.open
            || self.active_topbar_popover.is_some()
            || self.has_modal_dialog()
            || self.is_waiting_first_frame_overlay_visible()
    }

    /// 返回当前是否打开了模态对话框（危险电源确认框或端口映射弹窗），用于严格隔离非 `Esc` 本地快捷键。
    pub(crate) fn has_modal_dialog(&self) -> bool {
        self.pending_power_confirm.is_some() || self.port_forward_modal_open
    }

    /// 本地浮栏遮住画布时交还系统光标，即使底层画布尚未收到离开事件。
    pub fn should_render_custom_cursor(&self) -> bool {
        if self.fullscreen_hud.is_pointer_over_bar() || !self.bridge.supports_local_cursor_hiding()
        {
            return false;
        }
        evaluate_custom_cursor_render(CustomCursorGateInput {
            supports_local_cursor_hiding: true,
            is_streaming: self.is_streaming(),
            cursor_mode: self.snapshot.profile.cursor_mode,
            cursor_overlay_active: self.cursor_overlay.is_active(),
            has_blocking_overlay: self.has_blocking_overlay(),
            canvas_size: self
                .canvas_bounds
                .map(|b| (f32::from(b.size.width), f32::from(b.size.height))),
            pointer_canvas: self.local_pointer_canvas,
            remote_resolution: self.effective_resolution(),
            scale_mode: self.scale_mode,
            window_scale_factor: self.window_scale_factor,
            native_scroll: self.native_scroll,
        })
    }
}
