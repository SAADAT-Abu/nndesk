//! 远程桌面会话窗口的弹层开关、焦点归还、本地快捷键路由与安全电源/终端工具动作。
//!
//! 键鼠事件派发拆离在 `session/actions_input.rs`，画质/音频/安全控制拆离在 `session/actions_controls.rs`，
//! 多屏与虚拟屏拆离在 `session/actions_display.rs`。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Context, KeyDownEvent, Window};
use nndesk_application::RemotePowerAction;
use nndesk_domain::AccessMode;

use crate::session::{
    RemoteSessionView, TopbarPopover,
    capabilities::{BannerTone, SessionFeature},
    capture_policy::can_open_session_topbar_popovers,
    control_center::ControlCenterTab,
    input_bridge::LocalShortcutAction,
    video_canvas::ScaleMode,
};

/// 手动重连 UI 保险丝超时：略大于桥接侧 25s 有界重连截止时间，兜底保证按钮绝不永久转圈。
pub const RECONNECT_UI_GUARD_TIMEOUT: Duration = Duration::from_secs(30);

/// 手动重连 UI 保险丝超时后向用户展示的恢复提示文案。
pub const RECONNECT_UI_TIMEOUT_MESSAGE: &str =
    "Reconnection timed out. Please check the network and retry";

/// 消费桥接侧异步重连失败反馈：收到错误时必须清除在途标记，并返回待展示给用户的错误文案。
pub fn apply_reconnect_bridge_feedback(
    reconnect_in_flight: &mut bool,
    bridge_error: Option<String>,
) -> Option<String> {
    let error = bridge_error?;
    *reconnect_in_flight = false;
    Some(error)
}

/// 判定重连 UI 保险丝定时器是否应结束当前在途态：仅同一尝试且仍在途时生效，避免旧任务误清新重连。
pub const fn should_finish_reconnect_guard(
    attempt_matches: bool,
    generation_matches: bool,
    in_flight: bool,
) -> bool {
    attempt_matches && generation_matches && in_flight
}

impl RemoteSessionView {
    /// 切换控制中心弹出菜单开关并同步通知全屏悬浮栏保活、本地光标显隐与底层 OS 钩子状态。
    pub(crate) fn toggle_control_center(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.control_center.open {
            if let Some(window) = window {
                self.close_control_center_with_focus(window, cx);
            } else {
                self.close_control_center(cx);
            }
        } else {
            if !can_open_session_topbar_popovers(self.snapshot.phase) {
                return;
            }
            self.close_topbar_popovers();
            self.release_input_guard(cx);
            self.refresh_cached_audio_devices();
            self.control_center.open_menu();
            self.fullscreen_hud.set_menu_open(true);
            self.sync_local_cursor_visibility();
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            cx.notify();
        }
    }

    /// 刷新本地音频输出与输入设备列表缓存（打开控制中心时执行一次，避免 `render()` 热路径每帧枚举 COM/WASAPI）。
    pub(crate) fn refresh_cached_audio_devices(&mut self) {
        self.cached_audio_output_devices = self.bridge.audio_output_devices();
        self.cached_audio_input_devices = self.bridge.audio_input_devices();
    }

    /// 切换控制中心分段标签页，按需刷新目标分页依赖的显示模式或本地音频设备列表缓存。
    pub(crate) fn select_control_center_tab(
        &mut self,
        tab: ControlCenterTab,
        cx: &mut Context<Self>,
    ) {
        if self.control_center.select_tab(tab) {
            self.on_control_center_tab_changed(tab);
            cx.notify();
        }
    }

    /// 切换至目标分页时按需触发一次远端显示模式或本地音频设备列表刷新。
    pub(crate) fn on_control_center_tab_changed(&mut self, tab: ControlCenterTab) {
        match tab {
            ControlCenterTab::Display => self.request_display_modes_if_needed(),
            ControlCenterTab::Audio => self.refresh_cached_audio_devices(),
            _ => {}
        }
    }

    /// 关闭控制中心菜单及其二/三级子菜单（无窗口引用路径）。
    pub(crate) fn close_control_center(&mut self, cx: &mut Context<Self>) {
        self.control_center.close_menu();
        self.fullscreen_hud.set_menu_open(false);
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 关闭控制中心菜单、将键盘焦点安全归还远程画布并立即恢复键盘捕获与底层 OS 键鼠钩子。
    pub(crate) fn close_control_center_with_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center(cx);
        self.restore_canvas_capture_state(window, cx);
    }

    /// 统一互斥切换任意顶栏弹出层（安全状态 / 网络详情 / 显示器选择器 / 页签右键菜单）：
    /// - 再次点击同一触发器时收起并完整归还画布焦点与键鼠钩子；
    /// - 切换到其他弹层时自动互斥替换旧顶栏弹层与控制中心，并安全释放远端修饰键防止卡键。
    pub(crate) fn toggle_topbar_popover(
        &mut self,
        target: TopbarPopover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_topbar_popover == Some(target) {
            self.active_topbar_popover = None;
            self.restore_canvas_capture_state(window, cx);
        } else {
            if !can_open_session_topbar_popovers(self.snapshot.phase) {
                return;
            }
            self.active_topbar_popover = Some(target);
            self.close_control_center(cx);
            self.release_input_guard(cx);
            self.sync_os_input_hooks(window);
            cx.notify();
        }
    }

    /// 开关顶栏多屏页签右键上下文菜单。
    pub(crate) fn open_tab_context_menu(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_topbar_popover(TopbarPopover::TabContext(display_id), window, cx);
    }

    /// 统一开关顶栏显示器选择器浮层。
    pub(crate) fn toggle_display_picker_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_topbar_popover(TopbarPopover::DisplayPicker, window, cx);
    }

    /// 统一开关顶栏安全状态浮层。
    pub(crate) fn toggle_security_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_topbar_popover(TopbarPopover::Security, window, cx);
    }

    /// 统一开关顶栏信号格「网络与画面详情」浮层。
    pub(crate) fn toggle_network_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_topbar_popover(TopbarPopover::NetworkStats, window, cx);
    }

    /// 从失败/中断覆盖层触发单次防重入重连请求，并挂载带尝试序号与代次守卫的有界 UI 保险丝。
    pub(crate) fn trigger_reconnect_from_overlay(&mut self, cx: &mut Context<Self>) {
        if self.reconnect_in_flight {
            return;
        }
        self.reconnect_in_flight = true;
        self.reconnect_attempt_id = self.reconnect_attempt_id.wrapping_add(1);
        let attempt_id = self.reconnect_attempt_id;
        self.reconnect_guard_timer = None;
        cx.notify();
        if let Err(err) = self.bridge.reconnect() {
            self.reconnect_in_flight = false;
            self.show_error_banner(err, cx);
            return;
        }
        let generation = self.snapshot.generation;
        self.reconnect_guard_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(RECONNECT_UI_GUARD_TIMEOUT)
                .await;
            let _ = this.update(cx, |view, cx| {
                if !should_finish_reconnect_guard(
                    view.reconnect_attempt_id == attempt_id,
                    view.snapshot.generation == generation,
                    view.reconnect_in_flight,
                ) {
                    return;
                }
                view.reconnect_in_flight = false;
                view.reconnect_guard_timer = None;
                view.show_error_banner(RECONNECT_UI_TIMEOUT_MESSAGE, cx);
            });
        }));
    }

    /// 鼠标与快捷键共享同一原生请求入口；合并在途请求，由窗口确认后的渲染帧统一切换布局。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .fullscreen_hud
            .request_toggle(window.is_fullscreen(), std::time::Instant::now())
        {
            return;
        }
        self.close_topbar_popovers();
        self.close_control_center(cx);
        window.toggle_fullscreen();
        self.restore_canvas_capture_state(window, cx);
    }

    /// 切换「隐藏全屏顶部提示条」开关（对应 `Ctrl+Alt+G` 与工具页）。
    pub(crate) fn toggle_hide_fullscreen_strip(&mut self, cx: &mut Context<Self>) {
        let hidden = self.fullscreen_hud.toggle_hide_trigger_strip();
        self.show_banner_note(
            if hidden {
                "Hid the full-screen top bar (move to the top edge or press the shortcut to show it again)"
            } else {
                "Showing the full-screen top bar again"
            },
            cx,
        );
    }

    /// 打开绑定当前会话的独立原生 GPUI 远程终端窗口（对应 `Ctrl+Alt+T` 与工具菜单）；
    /// 成功打开新窗时释放钩子避免跨窗抢夺光标，能力不足或桥接失败时完整归还画布焦点与键鼠捕获态。
    pub(crate) fn open_remote_terminal_window(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let decision = self.feature_capability(SessionFeature::RemoteTerminal);
        if !decision.enabled {
            if let Some(window) = window {
                self.close_control_center_with_focus(window, cx);
            } else {
                self.close_control_center(cx);
            }
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    "The remote host has not enabled the remote terminal yet".to_owned()
                }),
                cx,
            );
            return;
        }
        match self.bridge.open_remote_terminal() {
            Ok(()) => {
                self.close_control_center(cx);
                self.reset_os_input_hooks();
                self.show_banner_note("Opened the persistent remote terminal window", cx);
            }
            Err(err) => {
                if let Some(window) = window {
                    self.close_control_center_with_focus(window, cx);
                } else {
                    self.close_control_center(cx);
                }
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 从控制中心外设菜单跳转打开主控台「设置 → 键盘」快捷键页；
    /// 成功跳转时释放钩子避免跨窗抢夺光标，桥接失败时恢复画布焦点与键鼠捕获态。
    pub(crate) fn open_shortcut_settings_from_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.open_shortcut_settings() {
            Ok(()) => {
                self.close_control_center(cx);
                self.reset_os_input_hooks();
                self.show_banner_note("Opened the console shortcut settings page", cx);
            }
            Err(err) => {
                self.close_control_center_with_focus(window, cx);
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 切换画布缩放模式、归零 1:1 滚动偏移并关闭控制中心归还焦点。
    pub(crate) fn set_scale_mode(
        &mut self,
        mode: ScaleMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.scale_mode = mode;
        self.native_scroll = (0.0, 0.0);
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
    }

    /// 在完全控制模式与观看模式间安全切换；被控端仅授予观看权限时拒绝客户端越权升级。
    pub(crate) fn toggle_view_only_mode(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.granted_access_mode == AccessMode::ViewOnly {
            self.show_error_banner("The host limited this session to view only, so it cannot switch back to control mode", cx);
            return;
        }
        if self.snapshot.access_mode == AccessMode::FullControl {
            self.release_input_guard(cx);
            self.local_view_only_override = true;
            self.snapshot.access_mode = AccessMode::ViewOnly;
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note(
                "View-only mode enabled (remote keyboard and mouse input blocked)",
                cx,
            );
        } else {
            self.local_view_only_override = false;
            self.snapshot.access_mode = self.granted_access_mode;
            self.input_bridge
                .set_capturing(self.capture_system_combos && self.is_streaming());
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note("Exited view-only mode; full control restored", cx);
        }
    }

    /// 切换「发送系统快捷键到被控端」开关。
    pub(crate) fn toggle_capture_system_combos(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.capture_system_combos = !self.capture_system_combos;
        if !self.capture_system_combos {
            self.release_input_guard(cx);
        } else if self.can_control_remote() {
            self.input_bridge.set_capturing(true);
        }
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
        self.show_banner_note(
            if self.capture_system_combos {
                "Sending system shortcuts to the host enabled"
            } else {
                "Sending system shortcuts to the host disabled"
            },
            cx,
        );
    }

    /// 显隐右下角性能监控浮窗 (HUD)。
    pub(crate) fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.hud_visible = !self.hud_visible;
        cx.notify();
    }

    /// 打开危险电源动作（重启 / 关机）二次确认弹层并立即收起顶栏/控制中心弹层、暂停远端输入钩子。
    pub(crate) fn open_power_confirm(
        &mut self,
        action: RemotePowerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_topbar_popovers();
        self.close_control_center(cx);
        self.release_input_guard(cx);
        self.pending_power_confirm = Some(action);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 向远端发送安全组合键 `Ctrl+Alt+Del`。
    pub(crate) fn send_ctrl_alt_del(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        let decision = self.feature_capability(SessionFeature::CtrlAltDel);
        if !decision.enabled {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    "The remote does not support the Ctrl+Alt+Del secure key combination".to_owned()
                }),
                cx,
            );
            return;
        }
        match self
            .bridge
            .send_power_action(RemotePowerAction::SendCtrlAltDel)
        {
            Ok(()) => self.show_banner_with_tone(
                BannerTone::Info,
                "Sent the Ctrl+Alt+Del secure key combination request, waiting for the host to confirm…",
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 发送已经过二次确认的电源动作，完整恢复画布焦点、键盘捕获与 OS 钩子并等待被控端 `SystemControlAck` 反馈。
    pub(crate) fn execute_confirmed_power_action(
        &mut self,
        action: RemotePowerAction,
        pending_msg: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_power_confirm = None;
        self.restore_canvas_capture_state(window, cx);
        match self.bridge.send_power_action(action) {
            Ok(()) => self.show_banner_with_tone(BannerTone::Info, pending_msg, cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 处理拖拽到本地画布指定归一化落点 `(display_id, x_norm, y_norm)` 的文件上传请求。
    pub(crate) fn handle_dropped_files_at(
        &mut self,
        paths: Vec<String>,
        drop_target: Option<(u16, u16, u16)>,
        cx: &mut Context<Self>,
    ) {
        let count = paths.len();
        match self.bridge.upload_dropped_files_at(paths, drop_target) {
            Ok(()) => self.show_banner_note(
                format!("Added {count} dragged files to the transfer queue"),
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 原子触发断开会话并可选执行断开前自动锁屏，同时彻底释放顶栏弹层、OS 键鼠钩子与本地光标隐藏状态。
    pub(crate) fn disconnect_session(&mut self, _reason: &str, cx: &mut Context<Self>) {
        // 主动断开立即取消等待首帧定时器与重连保险丝，避免会话关闭后旧任务仍尝试唤醒视图。
        self.clear_waiting_frame_overlay_state();
        self.reconnect_in_flight = false;
        self.reconnect_guard_timer = None;
        self.close_topbar_popovers();
        self.local_pointer_canvas = None;
        self.sync_local_cursor_visibility();
        self.reset_os_input_hooks();
        self.release_input_guard(cx);
        let lock_before_disconnect = self.lock_on_disconnect && self.can_control_remote();
        if let Err(err) = self
            .bridge
            .disconnect_with_auto_lock(lock_before_disconnect)
        {
            self.show_error_banner(err, cx);
        }
    }

    /// 控制中心展开时的轻量键盘导航：支持 `←`/`→` 与数字键 `1`~`5` 切换 5 个分段标签页及 `Esc` 收起。
    pub(crate) fn handle_control_center_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let m = event.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return false;
        }
        match event.keystroke.key.to_ascii_lowercase().as_str() {
            "escape" | "esc" => {
                let _ = self.dismiss_top_overlay_on_escape(window, cx);
            }
            "left" | "arrowleft" => {
                if self.control_center.step_tab(-1) {
                    let tab = self.control_center.active_tab;
                    self.on_control_center_tab_changed(tab);
                    cx.notify();
                }
            }
            "right" | "arrowright" => {
                if self.control_center.step_tab(1) {
                    let tab = self.control_center.active_tab;
                    self.on_control_center_tab_changed(tab);
                    cx.notify();
                }
            }
            "1" => self.select_control_center_tab(ControlCenterTab::Quality, cx),
            "2" => self.select_control_center_tab(ControlCenterTab::Display, cx),
            "3" => self.select_control_center_tab(ControlCenterTab::Audio, cx),
            "4" => self.select_control_center_tab(ControlCenterTab::Security, cx),
            "5" => self.select_control_center_tab(ControlCenterTab::Tools, cx),
            _ => return false,
        }
        cx.stop_propagation();
        window.prevent_default();
        true
    }

    /// 执行已拦截的最高优先级本地保留组合键动作。
    pub(crate) fn execute_local_shortcut(
        &mut self,
        action: LocalShortcutAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            LocalShortcutAction::ToggleFullscreen => self.toggle_fullscreen(window, cx),
            LocalShortcutAction::PrevDisplay => self.switch_prev_display(cx),
            LocalShortcutAction::NextDisplay => self.switch_next_display(cx),
            LocalShortcutAction::ToggleControlCenter => {
                self.toggle_control_center(Some(window), cx)
            }
            LocalShortcutAction::ToggleCursorMode => {
                self.toggle_game_pointer_lock(Some(window), cx)
            }
            LocalShortcutAction::ToggleHideFullscreenStrip => self.toggle_hide_fullscreen_strip(cx),
            LocalShortcutAction::ToggleTelemetryHud => self.toggle_telemetry_hud(cx),
            LocalShortcutAction::SendCtrlAltDel => self.send_ctrl_alt_del(Some(window), cx),
            LocalShortcutAction::ToggleMiniWindow => self.toggle_mini_window_mode(window, cx),
            LocalShortcutAction::OpenRemoteTerminal => {
                self.open_remote_terminal_window(Some(window), cx)
            }
            LocalShortcutAction::ToggleViewOnly => self.toggle_view_only_mode(Some(window), cx),
        }
    }
}
