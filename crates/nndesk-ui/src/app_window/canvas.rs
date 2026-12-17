//! 以完整视频帧为坐标系，不假设远端标题栏高度。
//! @author kongweiguang

use std::sync::atomic::Ordering;

use gpui_kit::{
    AnyElement, Bounds, Context, Corners, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, canvas, div, point, prelude::*, px, size,
};
use nndesk_application::{KeyState, NormalizedCoord, ReliableInputEvent};

use super::{AppWindowInputEvent, CanvasPressOutcome, StandaloneAppWindowView};
use crate::{
    ScaleMode, ThemeTokens, ViewportGeometry, map_mouse_button, map_scroll_delta_to_wheel,
};

/// 绘制和命中使用解码帧的实际宽高比，避免远端尺寸快照领先视频时误点。
fn geometry(bounds: Bounds<Pixels>, resolution: (u32, u32), scale: f32) -> ViewportGeometry {
    ViewportGeometry::new_with_scale_factor(
        bounds.size.width.into(),
        bounds.size.height.into(),
        resolution.0,
        resolution.1,
        ScaleMode::Fit,
        scale,
    )
}

impl StandaloneAppWindowView {
    /// 标题栏和信箱黑边都不属于远端窗口，不把越界坐标夹到最近边缘。
    fn map(&self, position: Point<Pixels>) -> Option<NormalizedCoord> {
        if !self.interaction.accepts_input() {
            return None;
        }
        let (bounds, scale, _) = self.viewport?;
        geometry(bounds, self.frames.resolution(), scale).map_to_normalized(
            (position.x - bounds.origin.x).into(),
            (position.y - bounds.origin.y).into(),
        )
    }

    /// 只有在图像中按下的按钮才配对释放，拖出图像时仅清理，不伪造点击位置。
    fn mouse_up(&mut self, event: &MouseUpEvent) {
        if !self.pressed.contains(&event.button) {
            return;
        }
        self.pressed.retain(|button| *button != event.button);
        if let Some(pos) = self.map(event.position) {
            self.interaction.send_input(AppWindowInputEvent::Button {
                pos,
                button: map_mouse_button(event.button),
                state: KeyState::Released,
            });
        } else {
            self.reset_input();
            self.interaction.release();
        }
    }
}

/// 预绘制只采集本地布局；实际 paint 成功后才允许本代次的首次输入和纹理回收。
pub(super) fn render(
    view: &StandaloneAppWindowView,
    theme: ThemeTokens,
    cx: &mut Context<StandaloneAppWindowView>,
) -> AnyElement {
    let weak = cx.weak_entity();
    let paint_weak = cx.weak_entity();
    let previous = view.viewport;
    let resolution = view.frames.resolution();
    let frame = view
        .frames
        .current_image_with_flag()
        .zip(view.interaction.presentation());
    let drawing = canvas(
        move |bounds, window, app| {
            let viewport = (bounds, window.scale_factor(), window.is_maximized());
            if previous != Some(viewport) {
                app.defer(move |app| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(app, |view, cx| view.measure(viewport, cx));
                    }
                });
            }
        },
        move |bounds, (), window, app| {
            let Some(((image, painted), presentation)) = frame else {
                return;
            };
            let (left, top, width, height) =
                geometry(bounds, resolution, window.scale_factor()).image_bounds();
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let rect = Bounds::new(
                point(bounds.origin.x + px(left), bounds.origin.y + px(top)),
                size(px(width), px(height)),
            );
            match window.paint_image(bounds, rect, Corners::default(), image, 0, false) {
                Ok(()) => {
                    painted.store(true, Ordering::Release);
                    if !presentation.is_painted() {
                        app.defer(move |app| {
                            if let Some(entity) = paint_weak.upgrade() {
                                entity.update(app, |view, cx| {
                                    if view.interaction.presentation().is_some_and(|current| {
                                        current.same_generation(&presentation)
                                    }) {
                                        presentation.mark_painted();
                                        view.first_frame_timer = None;
                                        view.sync_capture_observer();
                                        cx.notify();
                                    }
                                });
                            }
                        });
                    }
                }
                Err(error) => tracing::warn!(%error, "独立应用画面绘制失败"),
            }
        },
    )
    .absolute()
    .inset_0();
    let mut area = div()
        .id("standalone-canvas")
        .absolute()
        .inset_0()
        .overflow_hidden()
        .bg(theme.hero_canvas_bg)
        .child(drawing)
        .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, _| {
            if let Some(pos) = view.map(event.position) {
                view.interaction
                    .send_input(AppWindowInputEvent::Pointer { pos });
            }
        }))
        .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
            if let Some(pos) = view.map(event.position)
                && let Some(ReliableInputEvent::MouseWheel {
                    delta_x,
                    delta_y,
                    high_resolution,
                }) = map_scroll_delta_to_wheel(event.delta)
            {
                view.interaction.send_input(AppWindowInputEvent::Wheel {
                    pos,
                    delta_x,
                    delta_y,
                    high_resolution,
                });
                cx.stop_propagation();
            }
        }));
    for button in MouseButton::all() {
        area = area
            .on_mouse_down(
                button,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    window.focus(&view.focus, cx);
                    let painted = view
                        .interaction
                        .presentation()
                        .is_some_and(|presentation| presentation.is_painted());
                    let pos = view.map(event.position);
                    match view.interaction.canvas_press(
                        pos,
                        map_mouse_button(event.button),
                        painted,
                        window.is_window_active(),
                    ) {
                        CanvasPressOutcome::Sent => {
                            view.pressed.push(event.button);
                        }
                        CanvasPressOutcome::Activate => {
                            view.sync_activation_hint(cx);
                            cx.notify();
                        }
                        CanvasPressOutcome::Consumed => {}
                    }
                }),
            )
            .on_mouse_up(
                button,
                cx.listener(|view, event: &MouseUpEvent, _, _| view.mouse_up(event)),
            )
            .on_mouse_up_out(
                button,
                cx.listener(|view, event: &MouseUpEvent, _, _| view.mouse_up(event)),
            );
    }
    area.into_any_element()
}
