//! 远程桌面会话窗口的显示器切换、多屏分窗/合并、槽位虚拟屏一键增删、自适应窗口与缩放控制命令。
//!
//! 严格对齐 `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` 与 `MAX_TOTAL_DISPLAYS = 5` 配额边界，
//! 全部远端控制动作经由 `HostPlatformCapabilities` 门控并配合 8 秒 Ack 超时守护。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_application::ports::media::VirtualDisplaySpec;
use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS};

pub use crate::session::topbar::find_next_available_virtual_slot;

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{BannerTone, SessionFeature, compute_adaptive_resolution_target},
    capture_policy::can_restore_physical_displays,
    display_resolution_model::DisplayResolutionMode,
    video_canvas::ScaleMode,
};

/// 自适应当前窗口分辨率调整的防抖等待时长（350ms），避免拖拽缩放窗口时高频刷屏切分辨率。
const ADAPTIVE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(350);

impl RemoteSessionView {
    /// 统一校验显示器控制功能能力并在不支持时弹出明确中文提示，消除各命令入口重复样板代码。
    fn require_display_feature(
        &mut self,
        feature: SessionFeature,
        fallback: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let decision = self.feature_capability(feature);
        if decision.enabled {
            return true;
        }
        let reason = decision
            .disabled_reason
            .unwrap_or_else(|| fallback.to_owned());
        self.show_error_banner(reason, cx);
        false
    }

    /// 切换至指定显示器并通知底层编排器。
    pub(crate) fn select_display(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.switch_display(display_id) {
            Ok(()) => {
                self.snapshot.active_display_id = Some(display_id);
                self.display_modes_requested_for = None;
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 按方向偏移量轮询切换远端显示器（`forward = false` 切上一屏，`true` 切下一屏）。
    fn switch_display_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let len = self.snapshot.displays.len();
        if len <= 1 {
            self.show_banner_with_tone(
                BannerTone::Info,
                "Only one display was detected on the remote",
                cx,
            );
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let target_idx = if forward {
            (idx + 1) % len
        } else {
            (idx + len - 1) % len
        };
        let target_id = self.snapshot.displays[target_idx].id;
        self.select_display(target_id, cx);
    }

    /// 轮询切换到上一个可用远端显示器（对应 `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`）。
    pub(crate) fn switch_prev_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(false, cx);
    }

    /// 轮询切换到下一个可用远端显示器（对应 `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`）。
    pub(crate) fn switch_next_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(true, cx);
    }

    /// 将指定显示器页签拆分为共享同一底层连接的独立副屏窗口。
    pub(crate) fn detach_display_to_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.detach_display_window(display_id) {
            Ok(()) => self.show_banner_note(
                "Split this screen into a separate secondary display window",
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 将指定独立副屏窗口关闭并合并回主远控窗口页签。
    pub(crate) fn merge_display_to_main_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.merge_display_window(display_id) {
            Ok(()) => self.show_banner_note(
                "Merged the secondary display back into the main remote control window",
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 恢复会重置整份槽位映射，须等它结束才允许新建。重复操作时提示当前实际等待阶段。
    fn virtual_display_busy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(message) = self.control_ack_snapshot().virtual_display_wait_message() else {
            return false;
        };
        self.show_banner_with_tone(BannerTone::Info, message, cx);
        true
    }

    /// 仅在发送成功后登记槽位，使用本次同步调用开始时的快照排除未登记的已有屏幕。
    pub(crate) fn create_next_virtual_display(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dismiss_open_menus_with_focus(window, cx) {
            self.restore_canvas_capture_state(window, cx);
        }
        if !self.require_display_feature(
            SessionFeature::VirtualDisplay,
            "The remote does not support extended virtual displays",
            cx,
        ) {
            return;
        }
        if self.virtual_display_busy(cx) {
            return;
        }
        let displays = &self.snapshot.displays;
        let total_count = displays.len();
        if total_count >= MAX_TOTAL_DISPLAYS {
            self.show_error_banner(
                format!(
                    "The remote reached the display limit (at most {MAX_TOTAL_DISPLAYS} displays)"
                ),
                cx,
            );
            return;
        }
        let tracked_slots: Vec<u8> = self.virtual_display_slots.values().copied().collect();
        let Some(slot) =
            find_next_available_virtual_slot(displays, &tracked_slots, MAX_EXTEND_VIRTUAL_DISPLAYS)
        else {
            self.show_error_banner(
                format!("The extended virtual display limit was reached (at most {MAX_EXTEND_VIRTUAL_DISPLAYS}). Click × on a tab to remove an idle virtual display first"),
                cx,
            );
            return;
        };
        let spec = self.local_display_spec;
        match self.bridge.attach_virtual_display(
            slot,
            spec.width,
            spec.height,
            u32::from(spec.refresh_hz),
        ) {
            Ok(()) => {
                self.with_control_ack(|ack| {
                    ack.begin_virtual_attach_at(slot, displays, Instant::now());
                });
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!(
                        "Creating virtual display {} ({}×{} @ {}Hz), waiting for the host to confirm…",
                        slot + 1,
                        spec.width,
                        spec.height,
                        spec.refresh_hz
                    ),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 拔除与挂载共用回执计时，必须等前一次操作结束再发出。
    ///
    /// 设计约束：不在此处乐观移除 `virtual_display_slots` 记录，统一由 `apply_snapshot` 中的
    /// `reconcile_virtual_display_slots` 随远端真实拓扑回收槽位，防止拔除失败或超时后槽位映射丢失引发撞槽。
    pub(crate) fn detach_single_virtual_display(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        if self.virtual_display_busy(cx) {
            return;
        }
        match self.bridge.detach_virtual_display(display_id) {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_virtual_display());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    "Removing the selected virtual display, waiting for the host to confirm…",
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 打开「显示屏」子菜单时按需请求当前活跃显示器的真实可选分辨率列表。
    pub(crate) fn request_display_modes_if_needed(&mut self) {
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        if self.display_modes_requested_for == Some(active_id) {
            return;
        }
        if !self
            .feature_capability(SessionFeature::DisplayModeSwitch)
            .enabled
        {
            return;
        }
        if self.bridge.request_display_modes(active_id).is_ok() {
            self.display_modes_requested_for = Some(active_id);
        }
    }

    /// 启用「自适应当前窗口」分辨率模式并立即按当前画布物理尺寸向远端下发一次分辨率调整。
    pub(crate) fn enable_adaptive_window_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            "The remote does not support changing the resolution dynamically",
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        self.resolution_preset = ResolutionPreset::Auto;
        self.scale_mode = ScaleMode::Fit;
        self.native_scroll = (0.0, 0.0);

        if let Some(bounds) = self.canvas_bounds
            && let Some((target_w, target_h)) = compute_adaptive_resolution_target(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                self.window_scale_factor,
                None,
            )
        {
            let fps = self.snapshot.profile.target_fps;
            if self.send_display_mode_request(active_id, target_w, target_h, fps, cx) {
                self.record_pending_resolution_mode(
                    active_id,
                    DisplayResolutionMode::AdaptiveWindow,
                    cx,
                );
                self.last_adaptive_target = Some((target_w, target_h));
            }
        } else {
            self.adaptive_window_resolution = true;
            self.last_adaptive_target = None;
            self.display_resolution_modes
                .insert(active_id, DisplayResolutionMode::AdaptiveWindow);
            self.show_banner_note("Adaptive resolution to the current window enabled", cx);
        }
    }

    /// 画布物理尺寸变化超过阈值时，以 350ms 防抖将新尺寸同步至远端显示器。
    pub(crate) fn schedule_adaptive_window_resize(
        &mut self,
        logical_w: f32,
        logical_h: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if !self.adaptive_window_resolution || !self.is_streaming() {
            return;
        }
        let Some((target_w, target_h)) = compute_adaptive_resolution_target(
            logical_w,
            logical_h,
            scale_factor,
            self.last_adaptive_target,
        ) else {
            return;
        };
        self.adaptive_resize_generation = self.adaptive_resize_generation.wrapping_add(1);
        let generation = self.adaptive_resize_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(ADAPTIVE_RESIZE_DEBOUNCE)
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.adaptive_window_resolution
                    || view.adaptive_resize_generation != generation
                    || !view.is_streaming()
                {
                    return;
                }
                view.last_adaptive_target = Some((target_w, target_h));
                let active_id = view.snapshot.active_display_id.unwrap_or(0);
                let fps = view.snapshot.profile.target_fps;
                let _ = view.send_display_mode_request(active_id, target_w, target_h, fps, cx);
            });
        })
        .detach();
    }

    /// 切换为「跟随当前显示屏」：关闭自适应窗口模式并按本机物理屏规格调整远端分辨率。
    pub(crate) fn follow_local_display_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            "The remote does not support changing the resolution dynamically",
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        let spec = self.local_display_spec;
        if self.send_display_mode_request(active_id, spec.width, spec.height, spec.refresh_hz, cx) {
            self.record_pending_resolution_mode(active_id, DisplayResolutionMode::FollowLocal, cx);
        }
    }

    /// 跟随被控端也会恢复整份拓扑，取消被替代的虚拟屏预设，保留已确认的映射直到回执到达。
    pub(crate) fn follow_remote_native_resolution(&mut self, cx: &mut Context<Self>) {
        self.send_display_restore("Restoring the host's original resolution config…", cx);
    }

    /// 两个还原入口都在发送前拦截重复请求，允许还原打断挂载，但不能让重复回执跨越下次创建。
    fn send_display_restore(&mut self, message: &'static str, cx: &mut Context<Self>) {
        if self
            .control_ack_snapshot()
            .pending_restore_displays
            .is_some()
        {
            self.virtual_display_busy(cx);
            return;
        }
        match self.bridge.restore_physical_displays() {
            Ok(()) => {
                self.pending_virtual_display_preset = None;
                self.with_control_ack(|ack| ack.begin_restore_displays());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, message, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换至「其他分辨率」列表中的指定模式，并登记带回滚快照的自定义分辨率在途态。
    pub(crate) fn apply_remote_display_mode(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) {
        if self.send_display_mode_request(display_id, width, height, refresh_hz, cx) {
            self.record_pending_resolution_mode(
                display_id,
                DisplayResolutionMode::Custom { width, height },
                cx,
            );
        }
    }

    /// 下发远端显示器分辨率与刷新率切换请求，启动 8 秒 Ack 超时守护并返回是否成功发出。
    ///
    /// 设计原因：仅在桥接发送成功时才返回 `true` 供上层推进菜单选中模式，避免发送失败时 UI 乐观伪造勾选态。
    fn send_display_mode_request(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) -> bool {
        match self
            .bridge
            .set_display_mode(display_id, width, height, refresh_hz)
        {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_display_mode());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("Switching the resolution to {width} × {height}…"),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 调整远端指定显示器的系统 DPI 缩放比例（`100% – 300%`）。
    pub(crate) fn apply_remote_display_scale(
        &mut self,
        display_id: u16,
        scale_percent: u16,
        cx: &mut Context<Self>,
    ) {
        if !self.require_display_feature(
            SessionFeature::DisplayScaleSwitch,
            "The remote does not support adjusting the scaling",
            cx,
        ) {
            return;
        }
        match self.bridge.set_display_scale(display_id, scale_percent) {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_display_scale());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("Adjusting the remote scaling to {scale_percent}%…"),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 独占屏与扩展屏可能收到同类回执，不能并发覆盖在途槽位。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        pending_preset: Option<ResolutionPreset>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        if !self.require_display_feature(
            SessionFeature::VirtualDisplay,
            "The remote does not support dedicated virtual displays",
            cx,
        ) || self.virtual_display_busy(cx)
        {
            return false;
        }
        match self.bridge.request_virtual_display(spec) {
            Ok(()) => {
                let active_id = self.snapshot.active_display_id.unwrap_or(0);
                let target_mode = if spec.width == self.local_display_spec.width
                    && spec.height == self.local_display_spec.height
                {
                    DisplayResolutionMode::FollowLocal
                } else {
                    DisplayResolutionMode::Custom {
                        width: spec.width,
                        height: spec.height,
                    }
                };
                self.record_pending_resolution_mode(active_id, target_mode, cx);
                self.with_control_ack(|ack| ack.begin_virtual_display());
                self.pending_virtual_display_preset = pending_preset;
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!(
                        "Requesting a dedicated virtual display {}×{} @ {}Hz, waiting for the host to confirm…",
                        spec.width, spec.height, spec.refresh_hz
                    ),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 恢复物理拓扑允许打断挂载，发送成功后取消旧等待，已确认映射留待恢复回执清理。
    ///
    /// 设计约束：即便虚拟屏驱动能力探测异常返回不可用，只要当前拓扑中存在虚拟屏（`has_virtual == true`）
    /// 就必须放行恢复物理屏兜底分支，防止用户被困在虚拟屏状态。
    pub(crate) fn restore_physical_displays(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center_with_focus(window, cx);
        let has_virtual = self.snapshot.displays.iter().any(|d| d.is_virtual);
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !can_restore_physical_displays(decision.enabled, has_virtual) {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    "The remote does not support virtual display management".to_owned()
                }),
                cx,
            );
            return;
        }
        self.send_display_restore(
            "Restoring physical displays, waiting for the host to confirm…",
            cx,
        );
    }
}
