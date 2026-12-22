//! 远程桌面会话窗口 `Render` 与底层光标/钩子状态同步实现。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, IntoElement, Render, Window, deferred, div, prelude::*, px};
use nndesk_domain::{CursorMode, SessionPhase};

use crate::{
    session::{
        DEFERRED_PRIORITY_MODAL, DEFERRED_PRIORITY_TOAST, RemoteSessionView,
        capabilities::{BannerTone, should_refresh_local_display_spec},
        control_center, fullscreen_hud,
        lifecycle::resolve_window_local_display_spec,
        overlays::{
            self, render_offered_files_bar, render_phase_overlay, render_power_confirm_overlay,
            render_uac_warning_bar,
        },
        port_forward_modal,
        telemetry_hud::{self, should_render_telemetry_hud},
        topbar,
        video_canvas::{self, ViewportGeometry},
    },
    theme::ThemeTokens,
};

/// 判定无本地遮挡菜单时按 `Esc` 键是否应立即触发取消连接或关闭失败会话：
/// - 建链握手中四阶段返回 `Some("用户按 Esc 取消连接")`；
/// - `SessionPhase::Failed` 或携带异常原因的 `SessionPhase::Closed` 返回 `Some("用户按 Esc 关闭失败会话")`；
/// - 正常推流、自动重连或无错空闲态返回 `None`，绝不误断正常远控会话。
pub const fn resolve_escape_disconnect_reason(
    phase: SessionPhase,
    has_last_error: bool,
) -> Option<&'static str> {
    match phase {
        SessionPhase::ResolvingPeer
        | SessionPhase::ConnectingTransport
        | SessionPhase::Authenticating
        | SessionPhase::NegotiatingStream => Some("User pressed Esc to cancel the connection"),
        SessionPhase::Failed => Some("User pressed Esc to close the failed session"),
        SessionPhase::Closed if has_last_error => {
            Some("User pressed Esc to close the failed session")
        }
        _ => None,
    }
}

impl RemoteSessionView {
    /// 判断画布当前是否处于可激活系统键盘钩子与游戏相对锁鼠的活跃聚焦控制态（要求 OS 窗口处于激活前台）。
    pub(crate) fn is_canvas_input_active(&self, window: &Window) -> bool {
        self.can_control_remote()
            && !self.has_blocking_overlay()
            && window.is_window_active()
            && self.focus_handle.is_focused(window)
    }

    /// 将当前画布活跃状态同步到底层 OS 键盘钩子与游戏相对锁鼠桥接，仅在状态变化时下发避免抖动。
    pub(crate) fn sync_os_input_hooks(&mut self, window: &Window) {
        let canvas_active = self.is_canvas_input_active(window);
        let hook_state = (canvas_active, self.capture_system_combos);
        if self.last_hook_state != Some(hook_state) {
            self.last_hook_state = Some(hook_state);
            self.bridge
                .set_keyboard_hook_state(canvas_active, self.capture_system_combos);
        }
        let pointer_lock =
            canvas_active && self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked;
        if self.last_pointer_lock_state != Some(pointer_lock) {
            self.last_pointer_lock_state = Some(pointer_lock);
            self.bridge.set_pointer_lock_active(pointer_lock);
        }
    }

    /// 强制解除底层 OS 系统键盘钩子与指针锁定（失焦、断线或视图销毁时调用，彻底防止钩子泄漏）。
    pub(crate) fn reset_os_input_hooks(&mut self) {
        let off_hook = (false, self.capture_system_combos);
        if self.last_hook_state != Some(off_hook) {
            self.last_hook_state = Some(off_hook);
            self.bridge
                .set_keyboard_hook_state(false, self.capture_system_combos);
        }
        if self.last_pointer_lock_state != Some(false) {
            self.last_pointer_lock_state = Some(false);
            self.bridge.set_pointer_lock_active(false);
        }
    }

    /// 同步本地系统光标显隐状态：按权威 `CursorRenderDecision` 隐藏/恢复原生光标，
    /// 并将操作系统确认结果回写 `native_hide_failed`，已知失败时绝不绘制自定义叠加。
    ///
    /// 设计约束：隐藏请求必须得到 OS 确认才视为成功；确认失败时立即置位 `native_hide_failed`，
    /// 下一帧裁决将强制回退到 `NativeLocal`，彻底杜绝双光标共存。
    ///
    /// P2-01：将 UI 的桥接隐藏声明 (`local_cursor_hidden_claimed`) 与 OS 恢复重试
    /// 挂起 (`local_cursor_restore_pending`) 分离：
    /// - 隐藏路径：只要本视图尚未持有声明，就无条件调用 `set_local_cursor_hidden(true)`，
    ///   由桥接先作废任何挂起的恢复重试并建立真实声明；不会因上次恢复挂起而跳过隐藏，
    ///   避免在飞恢复任务完成后在嵌入式视频画面上揭开系统光标；
    /// - 释放路径：持有声明或恢复仍挂起时调用 `set_local_cursor_hidden(false)`，
    ///   本地声明位一律清零，恢复挂起位由真实 OS 确认结果决定。
    pub fn sync_local_cursor_visibility(&mut self) {
        let decision = self.resolve_cursor_render_decision();
        self.last_cursor_decision = decision;
        let should_hide = decision.hide_native;
        if should_hide {
            if !self.local_cursor_hidden_claimed {
                // 重新隐藏会先作废任何挂起的恢复重试，再建立新的真实声明；
                // 成功则清除恢复挂起标记。
                let confirmed = self.bridge.set_local_cursor_hidden(true);
                self.native_hide_failed = !confirmed;
                self.local_cursor_hidden_claimed = confirmed;
                self.local_cursor_restore_pending = false;
            }
        } else if self.local_cursor_hidden_claimed || self.local_cursor_restore_pending {
            // 释放路径：无论成功与否，本视图不再持有隐藏声明；
            // 仅当 OS 确认恢复成功才清除恢复挂起与 native_hide_failed。
            let restored = self.bridge.set_local_cursor_hidden(false);
            self.local_cursor_hidden_claimed = false;
            self.local_cursor_restore_pending = !restored;
            if restored {
                self.native_hide_failed = false;
            }
        }
    }

    /// 执行失焦/切换/断线防卡键守卫：清空本地追踪键并在可控制态仅发送一次 `ReleaseAllModifiers`。
    pub(crate) fn release_input_guard(&mut self, cx: &mut Context<Self>) {
        let can_send = self.can_control_remote();
        let events = self.input_bridge.on_focus_lost(self.snapshot.access_mode);
        if can_send {
            for event in events {
                let _ = self.bridge.send_reliable_input(event);
            }
        }
        cx.notify();
    }

    /// 启动携带代次守卫的 `2500ms` 全屏顶部悬浮栏自动淡出定时器。
    pub(crate) fn schedule_fullscreen_auto_hide(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(fullscreen_hud::FULLSCREEN_INITIAL_REVEAL_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.fullscreen_hud.on_initial_reveal_timeout(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 原生切换与本地切换共用入口；外部退出时收起菜单并归还捕获，外部进入时保活已打开的控制中心。
    fn sync_window_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let window_fullscreen = window.is_fullscreen();
        if let Some(generation) = self
            .fullscreen_hud
            .sync_with_window_fullscreen(window_fullscreen)
        {
            let closed_popover = self.close_topbar_popovers();
            if window_fullscreen {
                self.fullscreen_hud.set_menu_open(self.control_center.open);
                self.schedule_fullscreen_auto_hide(generation, cx);
            } else if self.control_center.open {
                self.close_control_center_with_focus(window, cx);
            }
            if closed_popover && !self.has_blocking_overlay() {
                self.restore_canvas_capture_state(window, cx);
            }
        }
    }
}

impl Render for RemoteSessionView {
    /// 按窗口报告的全屏、悬停与 DPI 同步布局；原生鼠标离窗即使未产生最后一次移动也须清除悬停。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_store.flush_retired(window);
        self.cursor_overlay.flush_retired(window);
        let current_scale_factor = window.scale_factor();
        if should_refresh_local_display_spec(self.window_scale_factor, current_scale_factor) {
            self.window_scale_factor = current_scale_factor;
            self.local_display_spec =
                resolve_window_local_display_spec(self.bridge.as_ref(), window, cx);
            if let Some(bounds) = self.canvas_bounds {
                let res = self.effective_resolution();
                self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    res.0,
                    res.1,
                    current_scale_factor,
                    self.native_scroll,
                );
            }
        }
        self.drain_and_apply_system_control_acks(cx);
        self.sync_window_fullscreen(window, cx);
        if !window.is_window_hovered() || self.has_modal_dialog() {
            self.fullscreen_hud.set_hovered(false);
        }
        if window.is_window_active() && window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);

        let theme = ThemeTokens::current(window, cx);
        let fullscreen = self.fullscreen_hud.is_active();
        let elapsed_text = self.formatted_elapsed();
        let viewport = window.viewport_size();
        let phase_overlay = render_phase_overlay(self, theme, cx);
        let show_hud = phase_overlay.is_none()
            && should_render_telemetry_hud(
                self.hud_visible,
                self.has_blocking_overlay(),
                f32::from(viewport.width),
                f32::from(viewport.height),
            );
        let reconnecting_attempt = match self.snapshot.phase {
            SessionPhase::Reconnecting { attempt } => Some(attempt),
            _ => None,
        };
        let show_uac_warning = self.should_show_uac_warning_bar();
        let offered_files = if phase_overlay.is_none() {
            self.visible_offered_files_summary()
        } else {
            None
        };
        let has_top_status_bars =
            show_uac_warning || reconnecting_attempt.is_some() || offered_files.is_some();

        div()
            .id("nndesk-session-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.hero_canvas_bg)
            .text_color(theme.foreground)
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.to_ascii_lowercase();
                    if matches!(key.as_str(), "escape" | "esc")
                        && view.dismiss_top_overlay_on_escape(window, cx)
                    {
                        cx.stop_propagation();
                        window.prevent_default();
                        return;
                    }
                    if view.is_waiting_first_frame_overlay_visible() {
                        let stage = view.waiting_frame_overlay_model().stage;
                        match overlays::resolve_waiting_overlay_key_action(
                            stage,
                            &event.keystroke,
                            event.is_held,
                        ) {
                            overlays::WaitingOverlayKeyAction::Disconnect => {
                                view.disconnect_session(
                                    overlays::WAITING_FIRST_FRAME_DISCONNECT_REASON,
                                    cx,
                                );
                                cx.stop_propagation();
                                window.prevent_default();
                            }
                            overlays::WaitingOverlayKeyAction::RequestFrame => {
                                view.request_waiting_frame_refresh(cx);
                                cx.stop_propagation();
                                window.prevent_default();
                            }
                            overlays::WaitingOverlayKeyAction::AllowFocusTraversal
                            | overlays::WaitingOverlayKeyAction::BlockRemote => {}
                        }
                        return;
                    }
                    if matches!(key.as_str(), "escape" | "esc") {
                        if let Some(reason) = resolve_escape_disconnect_reason(
                            view.snapshot.phase,
                            view.snapshot.last_error.is_some(),
                        ) {
                            view.disconnect_session(reason, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    } else if matches!(key.as_str(), "enter" | "return")
                        && !view.has_blocking_overlay()
                        && (view.snapshot.phase == SessionPhase::Failed
                            || (view.snapshot.phase == SessionPhase::Closed
                                && view.snapshot.last_error.is_some()))
                    {
                        view.trigger_reconnect_from_overlay(cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }),
            )
            .when(!fullscreen, |win| {
                win.child(topbar::render(self, theme, window, cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(video_canvas::render(self, current_scale_factor, theme, cx))
                    .when(show_hud, |vp| {
                        vp.child(telemetry_hud::render(
                            elapsed_text,
                            self.effective_resolution(),
                            &self.snapshot.telemetry,
                            theme,
                        ))
                    })
                    .when(has_top_status_bars, |vp| {
                        let max_bar_width =
                            px(720.0).min((viewport.width - px(24.0)).max(px(220.0)));
                        vp.child(
                            div()
                                .absolute()
                                .top(if fullscreen { px(48.0) } else { px(10.0) })
                                .left_0()
                                .right_0()
                                .px(px(12.0))
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.0))
                                .when(show_uac_warning, |stack| {
                                    stack.child(render_uac_warning_bar(
                                        self,
                                        max_bar_width,
                                        theme,
                                        cx,
                                    ))
                                })
                                .when_some(reconnecting_attempt, |stack, attempt| {
                                    stack.child(overlays::render_reconnecting_bar(
                                        attempt, theme, cx,
                                    ))
                                })
                                .when_some(offered_files, |stack, summary| {
                                    stack.child(render_offered_files_bar(
                                        self,
                                        summary,
                                        max_bar_width,
                                        theme,
                                        cx,
                                    ))
                                }),
                        )
                    })
                    .when_some(phase_overlay, |vp, overlay| vp.child(overlay)),
            )
            // 顶栏 4 类互斥弹层（安全/网络/切屏/页签右键）共享顶栏下方透明外点收起层：
            // `.occlude()` 只覆盖顶栏以下内容区，既阻止命中穿透到底层画布，又不遮挡顶栏按钮与
            // Windows 右上角原生窗口控制键；鼠标按下后停止冒泡并收起浮层，避免误启动窗口拖动。
            .when(
                self.active_topbar_popover.is_some() && !self.control_center.open,
                |win| {
                    win.child(
                        div()
                            .id("topbar-popover-backdrop")
                            .occlude()
                            .absolute()
                            .top(if fullscreen {
                                px(0.0)
                            } else {
                                theme.metrics.session_topbar_height
                            })
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .on_mouse_down(
                                gpui_kit::MouseButton::Left,
                                cx.listener(|view, _ev, window, cx| {
                                    view.active_topbar_popover = None;
                                    view.restore_canvas_capture_state(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_down(
                                gpui_kit::MouseButton::Right,
                                cx.listener(|view, _ev, window, cx| {
                                    view.active_topbar_popover = None;
                                    view.restore_canvas_capture_state(window, cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                },
            )
            // 控制中心遮罩层置于全屏顶部悬浮栏下方，确保点击全屏栏「固定 / 退出全屏」一步生效不被遮挡；
            // 控制中心面板本身经 `deferred(DEFERRED_PRIORITY_CC_MAIN)` 绘制于 y=44px 之下，互不重叠。
            .when(self.control_center.open, |win| {
                win.child(control_center::render(self, theme, window, cx))
            })
            .when(fullscreen, |win| {
                win.child(fullscreen_hud::render(self, theme, cx))
            })
            .when(self.port_forward_modal_open, |win| {
                win.child(
                    deferred(port_forward_modal::render(self, theme, window, cx))
                        .with_priority(DEFERRED_PRIORITY_MODAL),
                )
            })
            .when_some(self.pending_power_confirm, |win, action| {
                win.child(
                    deferred(render_power_confirm_overlay(self, action, theme, cx))
                        .with_priority(DEFERRED_PRIORITY_MODAL),
                )
            })
            .when_some(self.banner_note.clone(), |win, (_, tone, text)| {
                let (icon, bg, fg, border) = match tone {
                    BannerTone::Success => (
                        gpui_kit::assets::IconName::CircleCheck,
                        theme.success_pill_bg,
                        theme.primary_foreground,
                        theme.success_pill_border,
                    ),
                    BannerTone::Error => (
                        gpui_kit::assets::IconName::CircleAlert,
                        theme.danger,
                        theme.foreground_on(theme.danger),
                        theme.danger,
                    ),
                    BannerTone::Info => (
                        gpui_kit::assets::IconName::Info,
                        theme.popup_surface,
                        theme.foreground,
                        theme.border_strong,
                    ),
                };
                win.child(
                    deferred(
                        div()
                            .absolute()
                            .bottom(px(16.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(crate::theme::ui_surface::toast_pill(
                                theme, icon, bg, fg, border, text,
                            )),
                    )
                    .with_priority(DEFERRED_PRIORITY_TOAST),
                )
            })
    }
}
