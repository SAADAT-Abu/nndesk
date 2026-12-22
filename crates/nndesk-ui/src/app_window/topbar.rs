//! 超薄应用标题栏；除窗口身份外只保留一个菜单入口与系统三键。
//! @author kongweiguang

use gpui_kit::Role;
use std::{io::Cursor, sync::Arc};

use gpui_kit::{
    AnyElement, Context, FontWeight, RenderImage, Window,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div, img,
    prelude::*,
    px,
};
use image::{ImageFormat, ImageReader, RgbaImage};

use super::StandaloneAppWindowView;
use crate::{
    ThemeTokens, current_local_os, session_topbar_budget,
    theme::ui_surface::{native_window_controls, visible_window_control_count},
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 两种窗口图标共用 PNG 限额，避免小型远端元数据触发超大像素分配。
pub fn decode_app_icon_png(png: &[u8]) -> Result<RgbaImage, String> {
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map(|image| image.into_rgba8())
        .map_err(|error| format!("Failed to decode the app icon: {error}"))
}

/// 仅在 PNG 变化时解码为 GPUI 的 BGRA 纹理，异常时让标题栏走矢量回退。
pub(super) fn icon_image(png: Option<&[u8]>) -> Option<Arc<RenderImage>> {
    let mut pixels = match decode_app_icon_png(png?) {
        Ok(image) => image,
        Err(error) => {
            tracing::debug!(%error, "Using the default app icon");
            return None;
        }
    };
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// 沿用平台标题栏安全区，长标题仅在拖动区内省略，不挤压窗口控制键；
/// 整条标题栏作为外层 `WindowDragRegion`，应用图标、标题、设备名、边距与空白伸展区均可拖，
/// 菜单入口精确 `.titlebar_interactive()` 阻断冒泡与命中抢占，菜单浮层打开时阻断拖动保护右侧菜单按钮。
pub(super) fn render(
    view: &StandaloneAppWindowView,
    window: &Window,
    theme: ThemeTokens,
    cx: &mut Context<StandaloneAppWindowView>,
) -> AnyElement {
    let metrics = theme.metrics;
    let budget = session_topbar_budget(
        current_local_os(),
        metrics.window_control_width.into(),
        visible_window_control_count(window),
    );
    let snapshot = &view.interaction.snapshot;
    let title = if snapshot.window_title.trim().is_empty() {
        &snapshot.app_name
    } else {
        &snapshot.window_title
    };
    let edge = metrics.panel_padding;
    let icon = match &view.icon {
        Some(image) => img(image.clone()).size(edge).into_any_element(),
        None => Icon::new(IconName::AppWindow).size(edge).into_any_element(),
    };
    WindowDragRegion::new("standalone-app-topbar")
        .overlay_blocked(view.interaction.menu_open)
        .flex()
        .items_center()
        .flex_shrink_0()
        .h(metrics.session_topbar_height)
        .pl(px(budget.left_inset_px))
        .bg(theme.surface)
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .id("standalone-app-topbar-drag")
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .h_full()
                .items_center()
                .gap(metrics.gap_sm)
                .child(div().flex_shrink_0().size(edge).child(icon))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(title.clone()),
                )
                .when(!snapshot.device_name.is_empty(), |row| {
                    row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted)
                            .child(format!("· {}", snapshot.device_name)),
                    )
                }),
        )
        .when(
            view.interaction.streaming() && !view.waiting_for_frame(),
            |bar| {
                bar.child(
                    div()
                        .id("app-menu")
                        .role(Role::Button)
                        .aria_label("More actions")
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .size(metrics.control_height_sm)
                        .mx(metrics.gap_sm)
                        .rounded(theme.radius_sm)
                        .cursor_pointer()
                        .hover(move |style| style.bg(theme.hover))
                        .when(view.interaction.menu_open, |button| {
                            button.bg(theme.selected)
                        })
                        .tooltip(|window, cx| {
                            Tooltip::new("More actions (Ctrl+Alt+M)").build(window, cx)
                        })
                        .titlebar_interactive()
                        .on_click(cx.listener(|view, _, window, cx| view.toggle_menu(window, cx)))
                        .child(Icon::new(IconName::Ellipsis).size(metrics.icon_size)),
                )
            },
        )
        .child(native_window_controls(
            "standalone",
            metrics.session_topbar_height,
            window,
            theme,
        ))
        .into_any_element()
}
