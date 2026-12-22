//! 本机被远控桌面置顶悬浮提示窗视图（`HostControlledBannerView`）：
//! 当主控制台最小化至托盘或被其他窗口遮挡时，在屏幕顶缘呈现极简可拖拽胶囊提示条：
//! 实时显示控制端设备名、等宽连接计时 `HH:MM:SS`、「详情」展开入口与一键「断开」按钮。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    ClickEvent, Context, FontWeight, IntoElement, MouseButton, Render, Subscription, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::{IncomingControllerSession, UiAppBridge},
    theme::{ActiveThemePreferences, ThemeTokens, apply_theme_preference},
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 格式化秒数为 `HH:MM:SS` 等宽时长文本。
pub fn format_duration_hms(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Windows 原生胶囊输入层提供的本地手势授权守卫；UI 只按手势代次取用令牌，不接触平台 API。
pub trait HostBannerLocalActionGuard: Send + Sync {
    /// 返回当前窗口尚未抬起的本地左键手势代次。
    fn active_local_press_generation(&self) -> Option<u64>;

    /// 消费与指定手势代次匹配的一次性详情/断开授权。
    fn take_action_authorization(&self, expected_generation: u64) -> bool;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BannerActionKind {
    Details,
    Disconnect,
}

/// 桌面置顶「本机被控中」悬浮胶囊窗根视图。
pub struct HostControlledBannerView {
    bridge: Arc<dyn UiAppBridge>,
    on_expand_console: Arc<dyn Fn() + Send + Sync>,
    /// 平台注入的本地安全动作守卫；非 Windows 为 None 并保留原有鼠标/键盘行为。
    local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>>,
    /// 鼠标按下时绑定按钮类型与本地手势代次，避免取消后跨按钮复用授权。
    armed_action: Option<(BannerActionKind, u64)>,
    controllers: Vec<IncomingControllerSession>,
    theme_prefs: ActiveThemePreferences,
    _appearance_sub: Subscription,
}

impl HostControlledBannerView {
    /// 创建胶囊视图并绑定系统主题外观订阅，同时接收平台提供的手势授权边界。
    pub fn new(
        bridge: Arc<dyn UiAppBridge>,
        on_expand_console: Arc<dyn Fn() + Send + Sync>,
        theme_prefs: ActiveThemePreferences,
        local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_theme_preference(
            theme_prefs.preference,
            theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        let controllers = bridge.incoming_controllers();
        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.theme_prefs.preference == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.theme_prefs.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });
        Self {
            bridge,
            on_expand_console,
            local_action_guard,
            armed_action: None,
            controllers,
            theme_prefs,
            _appearance_sub: appearance_sub,
        }
    }

    /// 按左键时记录该动作对应的当前手势代次；无活跃本地按下时清空旧武装状态。
    fn arm_local_action(&mut self, kind: BannerActionKind) {
        self.armed_action = self.local_action_guard.as_ref().and_then(|guard| {
            guard
                .active_local_press_generation()
                .map(|generation| (kind, generation))
        });
    }

    /// 有守卫时仅允许同一按钮的鼠标点击消费同代次授权，且先清除武装状态再判定。
    fn local_action_permitted(
        &mut self,
        event: &ClickEvent,
        expected_kind: BannerActionKind,
    ) -> bool {
        let Some(guard) = self.local_action_guard.as_ref() else {
            self.armed_action = None;
            return true;
        };
        let armed = self.armed_action.take();
        if !matches!(event, ClickEvent::Mouse(_)) {
            return false;
        }
        let Some((armed_kind, generation)) = armed else {
            return false;
        };
        armed_kind == expected_kind && guard.take_action_authorization(generation)
    }

    /// 刷新当前入站被控会话快照并重绘计时器。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.controllers = self.bridge.incoming_controllers();
        cx.notify();
    }

    /// 同步主控制台广播的主题变更。
    pub fn apply_theme(
        &mut self,
        preference: ThemePreference,
        reduce_motion: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = ActiveThemePreferences {
            preference,
            reduce_motion,
        };
        apply_theme_preference(preference, reduce_motion, window.appearance(), cx);
        cx.notify();
    }
}

impl Render for HostControlledBannerView {
    /// 渲染胶囊摘要与按钮；每个按钮先声明标题栏命中隔离，再注册手势绑定监听，
    /// 利用 GPUI 冒泡监听的逆序派发，在阻断冒泡前记录按钮类型与本地手势代次。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let count = self.controllers.len();
        let longest_secs = self
            .controllers
            .iter()
            .map(|item| item.connected_secs)
            .max()
            .unwrap_or(0);
        let summary = match self.controllers.first() {
            Some(first) if count > 1 => {
                format!("{} and {count} devices are controlling", first.client_name)
            }
            Some(first) => format!("Being controlled by {}", first.client_name),
            None => "Remote control of this computer has ended".to_owned(),
        };
        let expand_cb = Arc::clone(&self.on_expand_console);

        WindowDragRegion::new("nndesk-host-controlled-banner")
            .allow_double_click(false)
            .size_full()
            .px(px(12.0))
            .bg(theme.popup_surface)
            .border_1()
            .border_color(theme.accent)
            .rounded(theme.radius_panel)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("host-controlled-banner-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(theme.accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(theme.text_xs)
                            .text_color(theme.accent)
                            .child(format_duration_hms(longest_secs)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("host-banner-expand")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Maximize2)
                            .label("Details")
                            .titlebar_interactive()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _, _, _| {
                                    view.arm_local_action(BannerActionKind::Details)
                                }),
                            )
                            .on_click(cx.listener(move |view, event: &ClickEvent, _, _| {
                                if view.local_action_permitted(event, BannerActionKind::Details) {
                                    (expand_cb)();
                                }
                            })),
                    )
                    .child(
                        Button::new("host-banner-disconnect")
                            .danger()
                            .xsmall()
                            .label("Disconnect")
                            .titlebar_interactive()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _, _, _| {
                                    view.arm_local_action(BannerActionKind::Disconnect)
                                }),
                            )
                            .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
                                if !view.local_action_permitted(event, BannerActionKind::Disconnect)
                                {
                                    return;
                                }
                                let _ = view.bridge.disconnect_all_incoming_controllers();
                                view.controllers = view.bridge.incoming_controllers();
                                cx.notify();
                            })),
                    )
                    .child(
                        Icon::new(IconName::Shield)
                            .size(px(13.0))
                            .text_color(theme.accent),
                    ),
            )
    }
}
