//! 独立双栏文件传输窗口视图：左栏本机浏览、右栏远端浏览、底部 `220px` 传输列表与自绘无框标题栏。
//!
//! 严禁在界面层直接访问 `std::fs` 或网络，全部本机/远端列目录、新建目录与上传下载任务均通过 `UiAppBridge` 解耦执行。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use gpui_kit::{
    AnyElement, Context, Entity, FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton,
    Render, Subscription, Window,
    component::input::{InputEvent, InputState},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::ThemePreference;
use nndesk_domain::{DeviceId, TransferDirection, TransferId, TransferState};

use crate::{
    bridge::{RemoteFsEntry, TransferProgressItem, UiAppBridge},
    console::NoticeKind,
    session::input_bridge::current_local_os,
    theme::{
        ActiveThemePreferences, ThemeTokens, apply_theme_preference,
        ui_surface::{
            brand_mark, console_titlebar_budget, native_window_controls,
            visible_window_control_count,
        },
    },
    window_drag::WindowDragRegion,
};

mod actions;
pub mod pane;
mod pane_table;
pub mod queue;
pub mod state;

pub use state::{FilePaneSide, FilePaneState};

/// 独立双栏文件传输窗口根视图，面向 `UiAppBridge` 维护本机/远端目录状态与底部传输队列快照。
pub struct FileTransferView {
    pub(crate) device_id: DeviceId,
    pub(crate) device_name: String,
    pub(crate) local_hostname: String,
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) theme_prefs: ActiveThemePreferences,
    pub(crate) local_pane: FilePaneState,
    pub(crate) remote_pane: FilePaneState,
    pub(crate) local_roots: Vec<RemoteFsEntry>,
    pub(crate) remote_roots: Vec<RemoteFsEntry>,
    pub(crate) local_quick_jump_open: bool,
    pub(crate) remote_quick_jump_open: bool,
    pub(crate) local_new_folder_input: Entity<InputState>,
    pub(crate) remote_new_folder_input: Entity<InputState>,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) confirming_cancel_transfer: Option<TransferId>,
    pub(crate) confirming_cancel_all: bool,
    pub(crate) seen_completed_transfers: HashSet<TransferId>,
    pub(crate) notice: Option<(u64, NoticeKind, String)>,
    pub(crate) notice_generation: u64,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) pending_root_focus: bool,
    _appearance_sub: Subscription,
    _input_subs: Vec<Subscription>,
}

impl FileTransferView {
    /// 创建独立双栏文件传输窗口，应用主控制台同步的主题偏好、聚焦根焦点句柄并立即加载本机与远端「此电脑」根视图。
    pub fn new(
        device_id: DeviceId,
        device_name: String,
        bridge: Arc<dyn UiAppBridge>,
        theme_prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        apply_theme_preference(
            theme_prefs.preference,
            theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );

        let local_hostname = bridge.local_hostname();
        let transfers = bridge.transfers();
        let seen_completed_transfers: HashSet<TransferId> = transfers
            .iter()
            .filter(|item| item.task.state == TransferState::Completed)
            .map(|item| item.task.id)
            .collect();

        let local_new_folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Enter a new folder name"));
        let remote_new_folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Enter a new remote folder name"));

        let local_mkdir_sub = cx.subscribe_in(
            &local_new_folder_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_new_folder(FilePaneSide::Local, cx);
                }
            },
        );
        let remote_mkdir_sub = cx.subscribe_in(
            &remote_new_folder_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_new_folder(FilePaneSide::Remote, cx);
                }
            },
        );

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

        let mut view = Self {
            device_id,
            device_name,
            local_hostname,
            bridge,
            theme_prefs,
            local_pane: FilePaneState::new(),
            remote_pane: FilePaneState::new(),
            local_roots: Vec::new(),
            remote_roots: Vec::new(),
            local_quick_jump_open: false,
            remote_quick_jump_open: false,
            local_new_folder_input,
            remote_new_folder_input,
            transfers,
            confirming_cancel_transfer: None,
            confirming_cancel_all: false,
            seen_completed_transfers,
            notice: None,
            notice_generation: 0,
            focus_handle,
            pending_root_focus: false,
            _appearance_sub: appearance_sub,
            _input_subs: vec![local_mkdir_sub, remote_mkdir_sub],
        };

        view.navigate_to(FilePaneSide::Local, String::new(), false, cx);
        view.navigate_to(FilePaneSide::Remote, String::new(), false, cx);
        view.start_transfer_poll_loop(cx);
        view
    }

    /// 响应主控制台主题或减动效偏好变化，保持独立文件传输窗口明暗视觉一致。
    pub fn sync_theme(
        &mut self,
        prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = prefs;
        apply_theme_preference(
            prefs.preference,
            prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        cx.notify();
    }

    /// 从 `UiAppBridge` 刷新底部传输任务队列快照；若检测到新完成的传输任务则自动刷新目标侧非根目录。
    pub fn refresh_transfers(&mut self, cx: &mut Context<Self>) {
        let next = self.bridge.transfers();
        self.apply_transfer_snapshot(next, cx);
    }

    /// 应用最新传输任务快照：记录新进入 `Completed` 态的任务并自动刷新对应目标侧（上传刷远端、下载刷本机）非根目录。
    pub(crate) fn apply_transfer_snapshot(
        &mut self,
        next: Vec<TransferProgressItem>,
        cx: &mut Context<Self>,
    ) {
        let mut refresh_local = false;
        let mut refresh_remote = false;
        for item in &next {
            if item.task.state == TransferState::Completed
                && self.seen_completed_transfers.insert(item.task.id)
            {
                match item.task.direction {
                    TransferDirection::Upload => refresh_remote = true,
                    TransferDirection::Download => refresh_local = true,
                }
            }
        }

        let changed = next != self.transfers;
        if changed {
            self.transfers = next;
        }

        let mut refreshed = false;
        if refresh_remote && !self.remote_pane.is_at_root() {
            self.refresh_pane(FilePaneSide::Remote, cx);
            refreshed = true;
        }
        if refresh_local && !self.local_pane.is_at_root() {
            self.refresh_pane(FilePaneSide::Local, cx);
            refreshed = true;
        }

        if changed && !refreshed {
            cx.notify();
        }
    }

    /// 启动轻量级定时轮询以实时刷新传输进度条与速率，窗口销毁后通过弱引用自动停止。
    fn start_transfer_poll_loop(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(450))
                    .await;
                let alive = this
                    .update(cx, |view, cx| {
                        view.refresh_transfers(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }
}

/// 渲染独立文件传输窗口的 `40px` 自定义无框标题栏（对齐主控台风格与跨平台红绿灯/三键预算）：
/// 整条标题栏作为外层 `WindowDragRegion`，品牌、空白与边距均可拖；原生三键各自精确 `.occlude()` 保留点击，
/// 快捷跳转遮罩打开时通过 `overlay_blocked` 阻断拖动防止穿透。
fn render_titlebar(view: &FileTransferView, theme: ThemeTokens, window: &Window) -> AnyElement {
    let height = theme.metrics.titlebar_height;
    let overlay_blocked = view.local_quick_jump_open || view.remote_quick_jump_open;
    let budget = console_titlebar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );

    WindowDragRegion::new("file-transfer-titlebar")
        .overlay_blocked(overlay_blocked)
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.background)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("file-transfer-titlebar-brand")
                .flex()
                .items_center()
                .gap(px(9.0))
                .h_full()
                .flex_shrink_0()
                .child(brand_mark(20.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(format!("File transfer · {}", view.device_name)),
                ),
        )
        .child(
            div()
                .id("file-transfer-titlebar-drag-space")
                .flex_1()
                .min_w(px(48.0))
                .h_full(),
        )
        .when(budget.show_right_window_controls, |bar| {
            bar.child(native_window_controls(
                "file-transfer-win-ctrl",
                height,
                window,
                theme,
            ))
        })
        .into_any_element()
}

impl Render for FileTransferView {
    /// 组装无框标题栏、左右等分双栏文件浏览器、底部 `220px` 传输列表、快捷跳转点击遮罩与底部轻提示条。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_root_focus {
            self.pending_root_focus = false;
            window.focus(&self.focus_handle, cx);
        }
        let theme = ThemeTokens::current(window, cx);
        let quick_jump_open = self.local_quick_jump_open || self.remote_quick_jump_open;

        div()
            .id("nndesk-file-transfer-window")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_click(cx.listener(|view, _, _, cx| {
                view.close_quick_jump(cx);
            }))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                if matches!(key.as_str(), "escape" | "esc") {
                    let mut handled = true;
                    if view.local_quick_jump_open || view.remote_quick_jump_open {
                        view.close_quick_jump(cx);
                    } else if view.confirming_cancel_transfer.take().is_some()
                        || std::mem::take(&mut view.confirming_cancel_all)
                    {
                        cx.notify();
                    } else if view.local_pane.creating_folder
                        && !view.local_pane.creating_folder_busy
                    {
                        view.local_pane.creating_folder = false;
                        cx.notify();
                    } else if view.remote_pane.creating_folder
                        && !view.remote_pane.creating_folder_busy
                    {
                        view.remote_pane.creating_folder = false;
                        cx.notify();
                    } else {
                        handled = false;
                    }
                    if handled {
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }
            }))
            .child(render_titlebar(self, theme, window))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(pane::render_file_pane(self, FilePaneSide::Local, theme, cx))
                    .child(pane::render_file_pane(
                        self,
                        FilePaneSide::Remote,
                        theme,
                        cx,
                    )),
            )
            .child(queue::render_transfer_queue(self, theme, cx))
            .when(quick_jump_open, |root| {
                root.child(
                    div()
                        .id("ft-quick-jump-dismiss-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|view, _, window, cx| {
                                view.close_quick_jump(cx);
                                window.focus(&view.focus_handle, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.close_quick_jump(cx);
                            window.focus(&view.focus_handle, cx);
                            cx.stop_propagation();
                        })),
                )
            })
            .when_some(self.notice.clone(), |root, (_, kind, text)| {
                let border_color = match kind {
                    NoticeKind::Info => theme.border_strong,
                    NoticeKind::Success => theme.success,
                    NoticeKind::Error => theme.danger,
                };
                root.child(
                    div()
                        .absolute()
                        .bottom(px(16.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(14.0))
                                .py(px(7.0))
                                .rounded_full()
                                .border_1()
                                .border_color(border_color)
                                .bg(theme.success_pill_bg)
                                .text_color(theme.primary_foreground)
                                .text_size(theme.text_xs)
                                .shadow_lg()
                                .child(text),
                        ),
                )
            })
    }
}
