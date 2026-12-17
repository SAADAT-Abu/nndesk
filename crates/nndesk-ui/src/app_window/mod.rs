//! 独立远程应用窗口：只绑定单一窗口流，不继承桌面会话的显示器与全局控制能力。
//! @author kongweiguang

pub mod bridge;
mod canvas;
mod input;
mod menu;
mod overlays;
mod render;
mod resize;
pub mod state;
mod topbar;

use std::{rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    Bounds, Context, FocusHandle, Pixels, RenderImage, ScrollHandle, Subscription, Task, Window,
};
use nndesk_application::ports::media::DecodedFrame;

use crate::{InputBridge, VideoFrameStore};
pub use bridge::{AppWindowInputEvent, StandaloneAppWindowBridge};
pub use resize::ResizeSync;
pub use state::*;
pub use topbar::decode_app_icon_png;

pub struct StandaloneAppWindowView {
    interaction: WindowInteraction,
    focus: FocusHandle,
    keyboard: InputBridge,
    pressed: Vec<gpui_kit::MouseButton>,
    frames: VideoFrameStore,
    icon: Option<Arc<RenderImage>>,
    selection: usize,
    scroll: ScrollHandle,
    viewport: Option<(Bounds<Pixels>, f32, bool)>,
    resize: ResizeSync,
    preview: Option<Task<()>>,
    commit: Option<Task<()>>,
    first_frame_timer: Option<Task<()>>,
    first_frame_timed_out: bool,
    activation_hint_visible: bool,
    activation_hint_timer: Option<Task<()>>,
    on_close: Option<Box<dyn FnOnce()>>,
    _subscriptions: Vec<Subscription>,
}

impl StandaloneAppWindowView {
    /// 每个实体独占焦点、纹理与关闭回调，组合根只需回推快照和有绑定标识的帧。
    pub fn new(
        snapshot: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let owner = window.window_handle();
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, app| {
            if let Some(entity) = weak.upgrade() {
                entity.update(app, |view, _| view.close(window));
            }
            true
        });
        let subscriptions = vec![
            cx.on_focus(&focus, window, |view, window, _| {
                view.interaction.set_focused(window.is_window_active());
            }),
            cx.on_blur(&focus, window, |view, _, cx| view.blur(cx)),
            cx.observe_window_activation(window, |view, window, cx| {
                if window.is_window_active() {
                    window.focus(&view.focus, cx);
                    let edge = !view.interaction.focused();
                    view.interaction.set_focused(true);
                    if edge && view.interaction.begin_activation() {
                        view.sync_activation_hint(cx);
                    }
                    cx.notify();
                } else {
                    view.blur(cx);
                }
            }),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
            cx.on_release(move |view, app| {
                view.interaction.close();
                if let Some(cleanup) = view.on_close.take() {
                    cleanup();
                }
                let mut images = view.frames.drain_all();
                images.extend(view.icon.take());
                if !images.is_empty() {
                    app.defer(move |app| {
                        if let Err(error) =
                            owner.update(app, |_, window, _| drop_images(window, images))
                        {
                            tracing::debug!(%error, "窗口已释放，图集由平台回收");
                        }
                    });
                }
            }),
        ];
        let icon = topbar::icon_image(snapshot.icon_png.as_deref());
        let mut interaction = WindowInteraction::new(snapshot, bridge);
        window.focus(&focus, cx);
        interaction.set_focused(window.is_window_active());
        let auto_activated = interaction.consume_auto_activation();
        let mut view = Self {
            interaction,
            focus,
            keyboard: InputBridge::new(),
            pressed: Vec::new(),
            frames: VideoFrameStore::default(),
            icon,
            selection: 0,
            scroll: ScrollHandle::new(),
            viewport: None,
            resize: ResizeSync::default(),
            preview: None,
            commit: None,
            first_frame_timer: None,
            first_frame_timed_out: false,
            activation_hint_visible: false,
            activation_hint_timer: None,
            on_close: None,
            _subscriptions: subscriptions,
        };
        view.start_first_frame_timer(cx);
        if auto_activated {
            view.sync_activation_hint(cx);
        }
        view
    }

    /// 每次绑定独立计时，撤销旧任务以免旧流超时覆盖新流。
    fn start_first_frame_timer(&mut self, cx: &mut Context<Self>) {
        self.first_frame_timer = None;
        self.first_frame_timed_out = false;
        if !self.interaction.streaming() {
            return;
        }
        let binding = self.interaction.snapshot.binding();
        self.first_frame_timer = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            if let Some(entity) = weak.upgrade() {
                entity.update(cx, |view, cx| {
                    if view.interaction.snapshot.binding() == binding && view.waiting_for_frame() {
                        view.first_frame_timed_out = true;
                        cx.notify();
                    }
                });
            }
        }));
    }

    /// 激活态短延迟后才展示轻提示，快速切换窗口保持画面安静无遮罩。
    fn sync_activation_hint(&mut self, cx: &mut Context<Self>) {
        if !self.interaction.activating() {
            self.activation_hint_timer = None;
            self.activation_hint_visible = false;
            return;
        }
        if self.activation_hint_visible || self.activation_hint_timer.is_some() {
            return;
        }
        let binding = self.interaction.snapshot.binding();
        self.activation_hint_timer = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            if let Some(entity) = weak.upgrade() {
                entity.update(cx, |view, cx| {
                    view.activation_hint_timer = None;
                    if view.interaction.snapshot.binding() == binding
                        && view.interaction.activating()
                    {
                        view.activation_hint_visible = true;
                        cx.notify();
                    }
                });
            }
        }));
    }

    /// 当前是否渲染底部紧凑软恢复胶囊：仅在本地激活且画面已绘制时出现。
    pub(super) fn soft_recovery_state(&self) -> Option<Option<AppWindowInputBlock>> {
        self.interaction
            .soft_recovery_block(self.waiting_for_frame(), self.activation_hint_visible)
    }

    /// 仅在软阻塞态提供键盘恢复动作，不在激活中重复触发。
    pub(super) fn soft_recovery_blocked(&self) -> Option<AppWindowInputBlock> {
        match self.soft_recovery_state() {
            Some(Some(block)) => Some(block),
            _ => None,
        }
    }

    /// 首帧实际绘制后才结束等待，避免解码完成但画布尚不可见。
    fn waiting_for_frame(&self) -> bool {
        self.interaction
            .presentation()
            .is_some_and(|frame| !frame.is_painted())
    }

    /// 组合根持有原生资源，所有本地关窗路径都应在 HWND 销毁前通知它。
    pub fn set_close_hook(&mut self, cleanup: impl FnOnce() + 'static) {
        self.on_close = Some(Box::new(cleanup));
    }

    /// 将原生键盘钩子目标与窗口捕获门禁绑定：仅在 `accepts_input()` 为真时允许底层接管物理键盘。
    pub fn set_capture_observer(&mut self, observer: impl Fn(bool) + 'static) {
        self.interaction.set_capture_observer(Rc::new(observer));
    }

    /// 首帧绘制完成后同步捕获观察者，确保新代次画面呈现后立即允许输入。
    pub(super) fn sync_capture_observer(&self) {
        self.interaction.sync_capture_observer();
    }

    /// 执行本地保留动作：菜单/全屏/关闭只影响本地窗口，不发往远端应用。
    pub fn handle_local_action(
        &mut self,
        action: StandaloneAppLocalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            StandaloneAppLocalAction::ToggleMenu => {
                if self.interaction.streaming() && !self.waiting_for_frame() {
                    self.toggle_menu(window, cx);
                }
            }
            StandaloneAppLocalAction::DetachWindow => {
                self.close(window);
                window.remove_window();
            }
            StandaloneAppLocalAction::ToggleFullscreen => {
                window.toggle_fullscreen();
                cx.notify();
            }
        }
    }

    /// 快照跨流或离开推流时立即清空视频，安全桌面和锁屏不得残留上一张画面。
    pub fn apply_snapshot(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.interaction.snapshot.icon_png != next.icon_png {
            drop_images(window, self.icon.take());
            self.icon = topbar::icon_image(next.icon_png.as_deref());
        }
        let leaving_ready = self.interaction.snapshot.control_state == AppWindowControlState::Ready
            && next.control_state != AppWindowControlState::Ready;
        if self.interaction.apply_snapshot(next) {
            self.reset_input();
            self.selection = 0;
            self.scroll = ScrollHandle::new();
            self.cancel_resize();
            drop_images(window, self.frames.drain_all());
            self.start_first_frame_timer(cx);
        } else if leaving_ready {
            self.reset_input();
        }
        self.sync_activation_hint(cx);
        if self.waiting_for_frame() && self.first_frame_timer.is_none() {
            self.start_first_frame_timer(cx);
        }
        cx.notify();
    }

    /// 更换桥接前释放旧绑定的按键，避免重连后释放事件误发给新窗口。
    pub fn replace_bridge(
        &mut self,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        window: &mut Window,
    ) {
        if self.interaction.replace_bridge(bridge) {
            self.first_frame_timer = None;
            self.first_frame_timed_out = false;
            self.activation_hint_timer = None;
            self.activation_hint_visible = false;
            self.reset_input();
            self.cancel_resize();
            drop_images(window, self.frames.drain_all());
        }
    }

    /// 消费解码帧所有权；旧槽位、旧代次及非推流帧均在上传 GPU 前丢弃。
    pub fn push_decoded_frame_owned(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        frame: DecodedFrame,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.interaction.streaming()
            || self.interaction.snapshot.binding() != (window_id, Some(stream_slot), generation)
        {
            return Ok(false);
        }
        self.frames.push_decoded_frame_owned(frame)?;
        cx.notify();
        Ok(true)
    }

    /// 在焦点交还本地前同时清除按键与鼠标配对记录。
    fn reset_input(&mut self) {
        self.keyboard = InputBridge::new();
        self.pressed.clear();
    }

    /// 系统切窗和实体失焦共用释放逻辑，不依赖下一次鼠标事件。
    fn blur(&mut self, cx: &mut Context<Self>) {
        self.interaction.set_focused(false);
        self.reset_input();
        cx.notify();
    }

    /// 原生窗口仍然可用时先释放纹理，再通知组合根执行本地解绑。
    pub fn close(&mut self, window: &mut Window) {
        self.cancel_resize();
        drop_images(window, self.frames.drain_all());
        drop_images(window, self.icon.take());
        self.interaction.close();
        if let Some(cleanup) = self.on_close.take() {
            cleanup();
        }
    }
}

/// 图集上传成功的帧需要显式驱逐，不能只释放 CPU 端引用。
fn drop_images(window: &mut Window, images: impl IntoIterator<Item = Arc<RenderImage>>) {
    for image in images {
        if let Err(error) = window.drop_image(image) {
            tracing::debug!(%error, "回收应用窗口纹理失败");
        }
    }
}
