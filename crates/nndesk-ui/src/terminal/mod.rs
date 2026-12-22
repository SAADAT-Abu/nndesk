//! 原生 GPUI 持久化远程终端根视图：多会话页签（最多 5 个）、`TerminalScreenGrid` 流式渲染、
//! 光标闪烁（遵循减动效偏好）、滚屏回溯、鼠标拖拽选区复制、剪贴板粘贴与行列自适应回调。
//!
//! 严禁依赖任何平台 PTY、子进程或异步网络运行时，仅面向 `TerminalSessionBridge` 协作。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{
    Bounds, Context, Entity, FocusHandle, IntoElement, KeyDownEvent, Pixels, Render, Subscription,
    Window,
    component::input::{InputEvent, InputState},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_application::{
    DEFAULT_SCROLLBACK_LINES, MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalOutputChunk,
    TerminalScreenGrid, TerminalSessionInfo,
};

use crate::{
    session::{capabilities::BannerTone, input_bridge::REMOTE_TERMINAL_KEY_CONTEXT},
    theme::{ThemeTokens, is_motion_allowed},
};

mod actions;
mod bridge;
mod canvas;
mod topbar;

pub use bridge::{
    InMemoryTerminalBridge, TerminalSessionBridge, compute_terminal_grid_dimensions,
    encode_terminal_keystroke,
};
use canvas::render_terminal_canvas;
use topbar::render_topbar;

/// 兼容别名：供桌面宿主按 `RemoteTerminalView` 或 `TerminalView` 引用。
pub type RemoteTerminalView = TerminalView;

/// 终端网格内的二维起止文本选区。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSelection {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl TerminalSelection {
    /// 返回按阅读先后顺序归一化后的 `((r0, c0), (r1, c1))`。
    pub fn normalized(self) -> ((u16, u16), (u16, u16)) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    /// 判断给定 `(row, col)` 是否落在选区范围内。
    pub fn contains(self, row: u16, col: u16) -> bool {
        let ((r0, c0), (r1, c1)) = self.normalized();
        if row < r0 || row > r1 {
            return false;
        }
        if r0 == r1 {
            return col >= c0 && col <= c1;
        }
        if row == r0 {
            col >= c0
        } else if row == r1 {
            col <= c1
        } else {
            true
        }
    }

    /// 判断选区是否跨越了至少一个字符（避免单击误触发空选区复制）。
    pub fn is_non_empty(self) -> bool {
        self.start != self.end
    }
}

pub(crate) struct TerminalTabState {
    pub(crate) info: TerminalSessionInfo,
    pub(crate) grid: TerminalScreenGrid,
}

/// 原生 GPUI 持久化远程终端窗口视图。
pub struct TerminalView {
    pub(crate) device_name: String,
    pub(crate) bridge: Arc<dyn TerminalSessionBridge>,
    pub(crate) tabs: Vec<TerminalTabState>,
    pub(crate) active_tab: usize,
    pub(crate) remote_sessions_cache: Vec<TerminalSessionInfo>,
    pub(crate) viewport_dims: (u16, u16),
    pub(crate) canvas_bounds: Option<Bounds<Pixels>>,
    pub(crate) selection: Option<TerminalSelection>,
    pub(crate) dragging_selection: bool,
    pub(crate) cursor_blink_visible: bool,
    pub(crate) shell_menu_open: bool,
    pub(crate) renaming_session_id: Option<String>,
    pub(crate) rename_input: Entity<InputState>,
    pub(crate) banner_note: Option<(u64, BannerTone, String)>,
    pub(crate) banner_gen: u64,
    pub(crate) focus_handle: FocusHandle,
    _activation_sub: Subscription,
    _appearance_sub: Subscription,
    _rename_sub: Subscription,
}

impl TerminalView {
    /// 恢复持久会话并订阅窗口激活，在用户切回终端时立即补回焦点，无需等待光标闪烁重绘。
    pub fn new(
        device_name: impl Into<String>,
        bridge: Arc<dyn TerminalSessionBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("Session name"));
        let rename_sub = cx.subscribe_in(
            &rename_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                let should_commit = match event {
                    InputEvent::PressEnter { .. } => !crate::is_ime_composing(input, window, cx),
                    InputEvent::Blur => true,
                    _ => false,
                };
                if should_commit {
                    view.commit_or_cancel_rename(window, cx);
                }
            },
        );
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| cx.notify());
        let activation_sub = cx.observe_window_activation(window, Self::restore_terminal_focus);

        let initial_dims = (28u16, 100u16);
        let mut view = Self {
            device_name: device_name.into(),
            bridge,
            tabs: Vec::new(),
            active_tab: 0,
            remote_sessions_cache: Vec::new(),
            viewport_dims: initial_dims,
            canvas_bounds: None,
            selection: None,
            dragging_selection: false,
            cursor_blink_visible: true,
            shell_menu_open: false,
            renaming_session_id: None,
            rename_input,
            banner_note: None,
            banner_gen: 0,
            focus_handle,
            _activation_sub: activation_sub,
            _appearance_sub: appearance_sub,
            _rename_sub: rename_sub,
        };
        view.bootstrap_initial_sessions(cx);
        view.start_background_loops(cx);
        view
    }

    /// 重命名与菜单使用本地键位，只有普通终端输入态才参与焦点恢复及 PTY 透传。
    fn terminal_passthrough(&self) -> bool {
        !should_consume_terminal_escape(self.renaming_session_id.is_some(), self.shell_menu_open)
    }

    /// 激活回调与重绘共用补位条件，仅在前台窗口无焦点时接收首次按键。
    fn restore_terminal_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_passthrough() && window.is_window_active() && window.focused(cx).is_none()
        {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// 供桌面宿主直接推送远端 `SessionsListed` 会话列表更新。
    pub fn sync_sessions(&mut self, sessions: Vec<TerminalSessionInfo>, cx: &mut Context<Self>) {
        self.remote_sessions_cache = sessions;
        cx.notify();
    }

    /// 供桌面宿主直接推送远端 `Stdout`（含 `is_replay` 历史回放）字节流。
    pub fn push_stdout(
        &mut self,
        session_id: &str,
        is_replay: bool,
        data: &[u8],
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.info.session_id == session_id)
        {
            if is_replay {
                tab.grid.reset();
            }
            tab.grid.feed_bytes(data);
            cx.notify();
        }
    }

    /// 供桌面宿主通知指定终端子进程已退出。
    pub fn mark_session_exited(
        &mut self,
        session_id: &str,
        exit_code: i32,
        reason: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.info.session_id == session_id)
        {
            tab.info.alive = false;
            let suffix = reason.map(|r| format!(" ({r})")).unwrap_or_default();
            let msg = format!(
                "\r\n\x1b[33m[Process exited with status code {exit_code}{suffix}]\x1b[0m\r\n"
            );
            tab.grid.feed_bytes(msg.as_bytes());
            cx.notify();
        }
    }

    /// 初始化时优先恢复远端存活的持久化会话，为空时自动开启首个会话。
    fn bootstrap_initial_sessions(&mut self, cx: &mut Context<Self>) {
        if let Ok(existing) = self.bridge.list_sessions() {
            self.remote_sessions_cache = existing.clone();
            for info in existing
                .into_iter()
                .filter(|s| s.alive)
                .take(MAX_PERSISTENT_TERMINAL_SESSIONS)
            {
                let (rows, cols) = self.viewport_dims;
                if let Ok((attached, replay)) =
                    self.bridge.attach_session(&info.session_id, rows, cols)
                {
                    let mut grid = TerminalScreenGrid::new(rows, cols, DEFAULT_SCROLLBACK_LINES);
                    if !replay.is_empty() {
                        grid.feed_bytes(&replay);
                    }
                    self.tabs.push(TerminalTabState {
                        info: attached,
                        grid,
                    });
                }
            }
        }
        if self.tabs.is_empty() {
            // 传入 `None` 交由被控端按宿主操作系统自动探测默认 Shell（Windows -> PowerShell，macOS/Linux -> $SHELL/zsh/bash）。
            self.open_new_session(None, None, cx);
        }
        self.drain_polled_events(cx);
    }

    /// 启动 32ms 非阻塞输出拉取与 530ms 光标闪烁协程。
    fn start_background_loops(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(32))
                    .await;
                let alive = this
                    .update(cx, |view, cx| view.drain_polled_events(cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let alive = this
                    .update(cx, |view, cx| {
                        let next_vis = if is_motion_allowed(cx) {
                            !view.cursor_blink_visible
                        } else {
                            true
                        };
                        if view.cursor_blink_visible != next_vis {
                            view.cursor_blink_visible = next_vis;
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// 消费 `bridge.poll_events()` 返回的全部输出与退出块。
    pub(crate) fn drain_polled_events(&mut self, cx: &mut Context<Self>) {
        let events = self.bridge.poll_events();
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                TerminalOutputChunk::Stdout {
                    session_id,
                    is_replay,
                    data,
                } => self.push_stdout(&session_id, is_replay, &data, cx),
                TerminalOutputChunk::Exited {
                    session_id,
                    exit_code,
                    reason,
                } => self.mark_session_exited(&session_id, exit_code, reason, cx),
            }
        }
    }
}

/// 判定远程终端窗口在收到 `Esc` 时是否应由本地浮层/重命名状态消费（避免误向远端 PTY 发送 `\x1b`）。
pub const fn should_consume_terminal_escape(renaming: bool, shell_menu_open: bool) -> bool {
    renaming || shell_menu_open
}

impl Render for TerminalView {
    /// 仅在终端可透传且活动窗口没有焦点时补位，使首次 Tab 到达 PTY，并尊重本地编辑与菜单焦点。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        self.restore_terminal_focus(window, cx);
        div()
            .id("nndesk-terminal-window")
            .track_focus(&self.focus_handle)
            .when(self.terminal_passthrough(), |el| {
                el.key_context(REMOTE_TERMINAL_KEY_CONTEXT)
            })
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.term_bg)
            .text_color(theme.term_fg)
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.to_ascii_lowercase();
                let is_esc = matches!(key.as_str(), "escape" | "esc");
                if !view.terminal_passthrough() {
                    if is_esc {
                        if view.renaming_session_id.take().is_some() {
                            window.focus(&view.focus_handle, cx);
                        } else if view.shell_menu_open {
                            view.shell_menu_open = false;
                            window.focus(&view.focus_handle, cx);
                        }
                        cx.notify();
                        cx.stop_propagation();
                        window.prevent_default();
                    } else if view.renaming_session_id.is_some() {
                        return;
                    } else {
                        cx.stop_propagation();
                        window.prevent_default();
                        return;
                    }
                    return;
                }
                let m = ev.keystroke.modifiers;
                let clipboard_shortcut = (m.control || m.platform) && !m.alt;
                if clipboard_shortcut && key == "c" && (view.copy_active_selection(cx) || m.shift) {
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
                if clipboard_shortcut && key == "v" {
                    view.paste_from_clipboard(cx);
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
                if let Some(bytes) = encode_terminal_keystroke(&ev.keystroke) {
                    view.send_bytes_to_active(bytes, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }))
            .child(render_topbar(self, theme, window, cx))
            .child(render_terminal_canvas(self, theme, cx))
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
                            .bottom(px(14.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(crate::theme::ui_surface::toast_pill(
                                theme, icon, bg, fg, border, text,
                            )),
                    )
                    .with_priority(10),
                )
            })
    }
}
