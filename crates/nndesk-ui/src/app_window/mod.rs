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

#[derive(Clone, Copy)]
struct PressedMouse {
    button: gpui_kit::MouseButton,
    pos: nndesk_application::NormalizedCoord,
}

pub struct StandaloneAppWindowView {
    interaction: WindowInteraction,
    focus: FocusHandle,
    keyboard: InputBridge,
    pressed: Vec<PressedMouse>,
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
    /// P0-01：供组合根在 replace_bridge 前检测同一逻辑窗口实例的普通几何/DPI 重绑，
    /// 避免跨 crate 访问私有字段。
    pub fn is_same_window_rebind(&self, next: &StandaloneAppWindowSnapshot) -> bool {
        self.interaction.snapshot.is_same_window_rebind(next)
    }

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
            // P1-06 根因修复：使用 on_focus_out 替代 on_blur。
            // 旧实现 on_blur 在焦点从根视图移到壳内子控件（如"继续控制"胶囊按钮）时也会触发，
            // 导致 set_focused(false) + reset_input() 使胶囊在鼠标按下瞬间消失、点击失效。
            // on_focus_out 仅在焦点真正离开整个应用壳（根视图及全部后代控件）时触发，
            // 壳内焦点切换不视为失焦。
            cx.on_focus_out(&focus, window, |view, _event, _, cx| view.blur(cx)),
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
                            tracing::debug!(%error, "Window released; the atlas is reclaimed by the platform");
                        }
                    });
                }
            }),
        ];
        let icon = topbar::icon_image(snapshot.icon_png.as_deref());
        let mut interaction = WindowInteraction::new(snapshot, bridge);
        window.focus(&focus, cx);
        interaction.set_focused(window.is_window_active());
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
        if view.interaction.consume_auto_activation() {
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

    /// 原子提交桥接和快照，再按正交副作用清理输入、纹理与计时器。
    /// 新首帧计时先安装，自动激活才消费标记并请求新桥，同步回调不会抢先或丢失计时器。
    fn apply_binding_inner(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) {
        if self.interaction.snapshot.icon_png != next.icon_png {
            drop_images(window, self.icon.take());
            self.icon = topbar::icon_image(next.icon_png.as_deref());
        }
        let transition = self.interaction.apply_binding_deferred(
            next,
            bridge,
            force_input_reset,
            force_presentation_reset,
        );
        if transition.input_reset {
            self.reset_input();
        }
        if transition.presentation_reset {
            self.selection = 0;
            self.scroll = ScrollHandle::new();
            self.cancel_resize();
            drop_images(window, self.frames.drain_all());
            self.first_frame_timer = None;
            self.first_frame_timed_out = false;
            self.activation_hint_timer = None;
            self.activation_hint_visible = false;
        }
        if self.waiting_for_frame() && self.first_frame_timer.is_none() {
            self.start_first_frame_timer(cx);
        }
        if transition.auto_activation {
            let _ = self.interaction.consume_auto_activation();
        }
        self.sync_activation_hint(cx);
        cx.notify();
    }

    /// 以当前桥更新快照，保留给状态测试和现有组合根调用。
    pub fn apply_snapshot(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.interaction.bridge.clone();
        self.apply_binding_inner(next, bridge, window, cx, false, false);
    }

    /// 组合根专用原子入口：桥接、快照与呈现门禁在同一次视图更新中提交。
    pub fn apply_binding(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_binding_inner(next, bridge, window, cx, false, false);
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
            tracing::debug!(%error, "Failed to reclaim the app window texture");
        }
    }
}
