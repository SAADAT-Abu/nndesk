//! 已建链等待远端首帧进度覆盖层（`overlays` 子模块）：
//! - `0~8s` 平静等待态仅展示轻量旋转指示与「正在等待远端画面…」，保留断开出口；
//! - 超过 `8s` 仍无首帧时展开 2 条短句排障指引，提供主操作「重新请求画面」与次操作「重新连接」；
//! - 高权限请求在途时保留按钮并置为禁用加载态，避免按钮消失造成操作位置跳动。
//!
//! 纯状态模型与动作派发独立于 GPUI 视图，便于外置测试锁死首帧前/超时后/首帧到达三态与动作接线。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{
    AnyElement, Context, FontWeight, Keystroke,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::IdrReason;
use nndesk_domain::SessionPhase;

use crate::{
    bridge::SessionCommandBridge,
    session::{
        RemoteSessionView, capture_policy::is_waiting_first_frame_blocking_input,
        overlays::UIPI_ELEVATION_ACTION_LABEL,
    },
    theme::ThemeTokens,
};

/// 从建立加密连接进入等待首帧到展开排障指引的延迟阈值。
pub const WAITING_FIRST_FRAME_DELAYED_AFTER: Duration = Duration::from_secs(8);

/// 原地「重新请求画面」的按钮冷却时间：等待超时无首帧后自动恢复可点击，防止按钮永久锁死。
pub const WAITING_REFRESH_COOLDOWN: Duration = Duration::from_secs(3);

/// 等待首帧卡片的极简主标题。
pub const WAITING_FIRST_FRAME_CALM_COPY: &str = "Waiting for the remote video…";

/// 延迟等待态的 2 条可扫读排障指引；与 `WAITING_FIRST_FRAME_COPY` 共用同一语义真值。
pub const WAITING_FIRST_FRAME_GUIDANCE: [&str; 2] = [
    "When the remote is locked, screen-off or on the secure desktop, video appears automatically after unlocking",
    "Windows lock screen control requires enabling the “Background system service” in “Settings → General” on the host",
];

/// 延迟等待态的完整排障引导文案（保留供文案契约与测试引用）。
pub const WAITING_FIRST_FRAME_COPY: &str = "When the remote is locked, screen-off or on the secure desktop, video appears automatically after unlocking; Windows lock screen control requires enabling the “Background system service” in “Settings → General” on the host.";

/// 延迟等待态主操作按钮文案：原地补发 IDR，不中断当前加密连接。
pub const WAITING_REQUEST_FRAME_LABEL: &str = "Request video again";

/// 延迟等待态主操作按钮在途加载文案。
pub const WAITING_REQUEST_FRAME_PENDING_LABEL: &str = "Requesting video…";

/// 延迟等待态次操作按钮文案：干净重连当前会话。
pub const WAITING_RECONNECT_LABEL: &str = "Reconnect";

/// 延迟等待态次操作按钮在途加载文案。
pub const WAITING_RECONNECT_PENDING_LABEL: &str = "Reconnecting…";

/// 高权限请求在途时按钮保留占位并展示的加载文案（与 UAC 提示条统一）。
pub const WAITING_REQUEST_ELEVATION_PENDING_LABEL: &str = "Requesting…";

/// 用户在等待首帧期间主动断开的统一原因文本。
pub const WAITING_FIRST_FRAME_DISCONNECT_REASON: &str =
    "User disconnected while waiting for the first frame";

/// 判定刷新冷却回调是否应清除在途标记：代次过期或已提前清除时不得影响新会话状态。
pub const fn should_reset_waiting_refresh_cooldown(
    generation_matches: bool,
    in_flight: bool,
) -> bool {
    generation_matches && in_flight
}

/// 等待首帧覆盖层三态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitingFrameStage {
    /// 已收到首帧或离开推流阶段：覆盖层立即隐藏并停止计时任务。
    Hidden,
    /// 已建链平静等待期：仅展示平静等待指示与断开出口。
    Calm,
    /// 已建链超过延迟阈值仍无首帧：展示排障引导与恢复操作。
    Delayed,
}

impl WaitingFrameStage {
    /// 根据当前阶段、首帧是否已渲染与已等待时长解析当前展示态。
    ///
    /// 纯函数单一真值：首帧渲染完成或离开 `Streaming` 立即返回 `Hidden`，不受旧延迟标记污染。
    pub fn resolve(phase: SessionPhase, has_first_frame: bool, waited: Duration) -> Self {
        if phase != SessionPhase::Streaming || has_first_frame {
            Self::Hidden
        } else if waited >= WAITING_FIRST_FRAME_DELAYED_AFTER {
            Self::Delayed
        } else {
            Self::Calm
        }
    }
}

/// 等待首帧覆盖层的可测试展示模型（直接由三态派生全部视觉决策，避免平行布尔字段漂移）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitingFrameOverlayModel {
    pub stage: WaitingFrameStage,
}

impl WaitingFrameOverlayModel {
    /// 由当前会话状态解析展示模型。
    pub fn resolve(phase: SessionPhase, has_first_frame: bool, waited: Duration) -> Self {
        Self {
            stage: WaitingFrameStage::resolve(phase, has_first_frame, waited),
        }
    }

    /// 当前是否处于延迟恢复态。
    pub const fn is_delayed(&self) -> bool {
        matches!(self.stage, WaitingFrameStage::Delayed)
    }

    /// 当前覆盖层是否应当可见。
    pub const fn is_visible(&self) -> bool {
        !matches!(self.stage, WaitingFrameStage::Hidden)
    }
}

/// 等待首帧覆盖层可见期间的本地键盘路由决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitingOverlayKeyAction {
    /// `Esc`：使用统一原因干净断开当前等待会话。
    Disconnect,
    /// 延迟恢复态 `Enter`：触发主操作「重新请求画面」。
    RequestFrame,
    /// `Tab` / `Shift+Tab`：不拦截，允许焦点在等待卡片按钮间正常遍历。
    AllowFocusTraversal,
    /// 其余按键或非延迟态 `Enter`：严格阻断，绝不透传远端主机或锁屏。
    BlockRemote,
}

/// 解析等待首帧覆盖层可见期间按键路由：
/// 远端尚未出画时键盘不得泄漏到远端；仅开放本地 `Esc` 断开、延迟态 `Enter` 刷新与 `Tab` 焦点遍历。
pub fn resolve_waiting_overlay_key_action(
    stage: WaitingFrameStage,
    keystroke: &Keystroke,
    is_held: bool,
) -> WaitingOverlayKeyAction {
    let key = keystroke.key.to_ascii_lowercase();
    let modifiers = keystroke.modifiers;
    let plain_modifiers =
        !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.function;
    if plain_modifiers && !is_held && matches!(key.as_str(), "escape" | "esc") {
        return WaitingOverlayKeyAction::Disconnect;
    }
    if plain_modifiers
        && !is_held
        && matches!(key.as_str(), "enter" | "return")
        && stage == WaitingFrameStage::Delayed
    {
        return WaitingOverlayKeyAction::RequestFrame;
    }
    if plain_modifiers && key == "tab" {
        return WaitingOverlayKeyAction::AllowFocusTraversal;
    }
    WaitingOverlayKeyAction::BlockRemote
}

/// 等待首帧覆盖层可触发的恢复动作（纯值，供渲染回调与外置测试共享）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitingFrameRecoveryAction {
    RequestFrame,
    Reconnect,
    RequestElevation,
    Disconnect,
}

/// 将等待首帧覆盖层动作分派到当前会话桥接：
/// - `RequestFrame` 仅补发 `ManualRefresh` 的 `RequestIdr`，不触碰会话生命周期；
/// - `Reconnect` 走桥接的有界安全重连；
/// - `Disconnect` 使用统一断开原因；
/// - `RequestElevation` 触发既有高权限控制请求。
pub fn dispatch_waiting_frame_recovery_action(
    action: WaitingFrameRecoveryAction,
    bridge: &dyn SessionCommandBridge,
) -> Result<(), String> {
    match action {
        WaitingFrameRecoveryAction::RequestFrame => bridge.request_idr(IdrReason::ManualRefresh),
        WaitingFrameRecoveryAction::Reconnect => bridge.reconnect(),
        WaitingFrameRecoveryAction::RequestElevation => bridge.request_input_elevation(),
        WaitingFrameRecoveryAction::Disconnect => {
            bridge.disconnect(WAITING_FIRST_FRAME_DISCONNECT_REASON)
        }
    }
}

/// 判定等待首帧覆盖层是否展示「启用高权限控制」按钮：
/// 仅当远端为 Windows 且处于完全控制权限时展示；在途请求期间按钮保留为禁用加载态而非消失。
pub const fn should_show_waiting_frame_elevation_button(
    remote_os: Option<nndesk_domain::DeviceOs>,
    access_mode: nndesk_domain::AccessMode,
    _elevation_pending: bool,
) -> bool {
    matches!(remote_os, Some(nndesk_domain::DeviceOs::Windows))
        && matches!(access_mode, nndesk_domain::AccessMode::FullControl)
}

impl RemoteSessionView {
    /// 当前是否显示等待首帧覆盖层（`Streaming` 且尚无首帧）。
    pub(crate) fn is_waiting_first_frame_overlay_visible(&self) -> bool {
        is_waiting_first_frame_blocking_input(
            self.snapshot.phase == SessionPhase::Streaming,
            self.frame_store.current_image().is_some(),
        )
    }

    /// 解析当前等待首帧覆盖层模型：结合首帧缓存在场与视图维护的等待起始/延迟态。
    pub(crate) fn waiting_frame_overlay_model(&self) -> WaitingFrameOverlayModel {
        let waited = if self.waiting_frame_delayed {
            WAITING_FIRST_FRAME_DELAYED_AFTER
        } else {
            self.waiting_frame_started_at
                .map_or(Duration::ZERO, |started| started.elapsed())
        };
        WaitingFrameOverlayModel::resolve(
            self.snapshot.phase,
            self.frame_store.current_image().is_some(),
            waited,
        )
    }

    /// 清空等待首帧计时任务与刷新反馈标记：首帧到达、断开或代次切换时立即撤销旧定时器，
    /// 避免旧会话任务继续运行或在首帧后重复触发重绘。
    pub(crate) fn clear_waiting_frame_overlay_state(&mut self) {
        self.waiting_frame_timer = None;
        self.waiting_refresh_timer = None;
        self.waiting_frame_started_at = None;
        self.waiting_frame_delayed = false;
        self.waiting_refresh_in_flight = false;
    }

    /// 同步等待首帧计时任务：仅在 `Streaming` 且尚无首帧时启动单个携带代次守卫的定时器，
    /// 满延迟阈值后把视图切换为延迟恢复态；首帧到达或离开推流即丢弃任务句柄取消调度。
    /// 返回状态是否发生变化，供调用方决定是否 `cx.notify()`。
    pub(crate) fn sync_waiting_first_frame_timer(&mut self, cx: &mut Context<Self>) -> bool {
        let waiting = self.is_waiting_first_frame_overlay_visible();
        if !waiting {
            let changed = self.waiting_frame_timer.is_some()
                || self.waiting_frame_started_at.is_some()
                || self.waiting_frame_delayed
                || self.waiting_refresh_in_flight
                || self.waiting_refresh_timer.is_some();
            self.clear_waiting_frame_overlay_state();
            return changed;
        }
        let mut changed = false;
        if self.waiting_frame_started_at.is_none() {
            self.waiting_frame_started_at = Some(std::time::Instant::now());
            changed = true;
        }
        if !self.waiting_frame_delayed && self.waiting_frame_timer.is_none() {
            let started = self
                .waiting_frame_started_at
                .unwrap_or_else(std::time::Instant::now);
            let remaining = WAITING_FIRST_FRAME_DELAYED_AFTER.saturating_sub(started.elapsed());
            let generation = self.snapshot.generation;
            self.waiting_frame_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(remaining).await;
                let _ = this.update(cx, |view, cx| {
                    // 旧代次回调不得清除新代次已登记的定时器句柄，必须先校验代次再清空。
                    if view.snapshot.generation != generation {
                        return;
                    }
                    view.waiting_frame_timer = None;
                    if view.is_waiting_first_frame_overlay_visible() && !view.waiting_frame_delayed
                    {
                        view.waiting_frame_delayed = true;
                        cx.notify();
                    }
                });
            }));
            changed = true;
        }
        changed
    }

    /// 延迟等待态主操作：向当前活跃会话原地补发一次 `ManualRefresh` 的 `RequestIdr`，
    /// 不拆除加密连接或解码线程；成功立即进入按钮在途反馈并启动冷却定时器，
    /// 若冷却结束仍未收到首帧则恢复按钮可点击并重绘。
    pub(crate) fn request_waiting_frame_refresh(&mut self, cx: &mut Context<Self>) {
        if self.waiting_refresh_in_flight {
            return;
        }
        match dispatch_waiting_frame_recovery_action(
            WaitingFrameRecoveryAction::RequestFrame,
            self.bridge.as_ref(),
        ) {
            Ok(()) => {
                self.waiting_refresh_in_flight = true;
                self.waiting_refresh_timer = None;
                let generation = self.snapshot.generation;
                self.waiting_refresh_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(WAITING_REFRESH_COOLDOWN)
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        // 旧代次冷却回调只能清理自身句柄，绝不得清掉新代次的在途定时器。
                        if view.snapshot.generation != generation {
                            return;
                        }
                        view.waiting_refresh_timer = None;
                        if should_reset_waiting_refresh_cooldown(
                            true,
                            view.waiting_refresh_in_flight,
                        ) {
                            view.waiting_refresh_in_flight = false;
                            cx.notify();
                        }
                    });
                }));
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}

/// 渲染等待首帧进度卡片：全阶段保持同一稳定卡片宽度，首帧到达由 `render_phase_overlay` 立即撤除。
pub(super) fn render_waiting_first_frame_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let model = view.waiting_frame_overlay_model();
    let delayed = model.is_delayed();
    let elevation_pending = view.uipi_elevation.is_pending();
    let show_elevation_btn = delayed
        && should_show_waiting_frame_elevation_button(
            view.snapshot.remote_os,
            view.snapshot.access_mode,
            elevation_pending,
        );
    let spinner_bg = if delayed {
        theme
            .warning
            .opacity(if theme.is_dark() { 0.16 } else { 0.10 })
    } else {
        theme.surface_subtle
    };
    let spinner_color = if delayed { theme.warning } else { theme.muted };

    let mut content = div().flex().flex_col().gap_3().p_5().child(
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2p5()
            .child(
                div()
                    .size_8()
                    .flex_shrink_0()
                    .rounded(theme.radius_ctrl)
                    .bg(spinner_bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().xsmall().color(spinner_color)),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(theme.text_heading)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(WAITING_FIRST_FRAME_CALM_COPY),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .truncate()
                            .child(format!("Target host: {}", view.device_name)),
                    ),
            ),
    );

    if delayed {
        content = content
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_subtle)
                    .px_3()
                    .py_2p5()
                    .children(WAITING_FIRST_FRAME_GUIDANCE.into_iter().map(|line| {
                        div()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .mt_1p5()
                                    .size_1()
                                    .rounded_full()
                                    .bg(theme.muted),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(line),
                            )
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("session-waiting-refresh")
                            .small()
                            .primary()
                            .disabled(view.waiting_refresh_in_flight)
                            .loading(view.waiting_refresh_in_flight)
                            .label(if view.waiting_refresh_in_flight {
                                WAITING_REQUEST_FRAME_PENDING_LABEL
                            } else {
                                WAITING_REQUEST_FRAME_LABEL
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.request_waiting_frame_refresh(cx);
                            })),
                    )
                    .child(
                        Button::new("session-waiting-reconnect")
                            .small()
                            .disabled(view.reconnect_in_flight)
                            .loading(view.reconnect_in_flight)
                            .label(if view.reconnect_in_flight {
                                WAITING_RECONNECT_PENDING_LABEL
                            } else {
                                WAITING_RECONNECT_LABEL
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.trigger_reconnect_from_overlay(cx);
                            })),
                    ),
            );
    }

    content = content.child(
        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_1()
            .child(div().flex().flex_wrap().items_center().gap_2().when(
                show_elevation_btn,
                |row| {
                    row.child(
                        Button::new("session-waiting-request-elevation")
                            .small()
                            .ghost()
                            .icon(IconName::Shield)
                            .disabled(elevation_pending)
                            .loading(elevation_pending)
                            .label(if elevation_pending {
                                WAITING_REQUEST_ELEVATION_PENDING_LABEL
                            } else {
                                UIPI_ELEVATION_ACTION_LABEL
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.request_remote_input_elevation(window, cx);
                            })),
                    )
                },
            ))
            .child(
                div().flex().items_center().gap_2().child(
                    Button::new("session-waiting-disconnect")
                        .small()
                        .ghost()
                        .label("Disconnect")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.disconnect_session(WAITING_FIRST_FRAME_DISCONNECT_REASON, cx);
                        })),
                ),
            ),
    );

    div()
        .id("session-waiting-first-frame-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p_4()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-waiting-card")
                .w(px(408.0))
                .max_w_full()
                .max_h_full()
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("session-waiting-card-scroll")
                        .min_h_0()
                        .max_h_full()
                        .overflow_y_scroll()
                        .rounded(theme.radius_panel)
                        .child(content),
                ),
        )
        .into_any_element()
}
