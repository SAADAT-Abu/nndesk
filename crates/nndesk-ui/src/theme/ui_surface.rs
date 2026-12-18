//! 共享表面几何、徽标、空态与原生窗口控制封装，纯展示层且不持有业务状态。
//!
//! @author kongweiguang

use std::sync::{Arc, OnceLock};

use gpui_kit::{
    AnyElement, Div, FontWeight, Hsla, Image, ImageFormat, ObjectFit, SharedString, Window,
    assets::IconName, component::Icon, div, img, prelude::*, px,
};
use nndesk_domain::DeviceOs;

use crate::session::input_bridge::current_local_os;
use crate::theme::ThemeTokens;

pub use crate::theme::window_controls::native_window_controls;

/// 内嵌的 2B 陶瓷白·苹果蓝高分辨率品牌图标（256×256 透明底 PNG，编译期打入二进制，零运行期路径依赖）。
const BRAND_LOGO_PNG_BYTES: &[u8] = include_bytes!("../../../../resources/icons/nndesk-256.png");

/// 返回内嵌 2B 陶瓷白·苹果蓝品牌图标的原始 PNG 字节，便于单测校验分辨率与透明通道。
pub fn brand_logo_png_bytes() -> &'static [u8] {
    BRAND_LOGO_PNG_BYTES
}

/// 返回全局复用的品牌图标 `Arc<Image>`，确保同一图标只解码并上传一次 GPU 纹理图集。
pub fn brand_logo_image() -> Arc<Image> {
    static LOGO: OnceLock<Arc<Image>> = OnceLock::new();
    LOGO.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            BRAND_LOGO_PNG_BYTES.to_vec(),
        ))
    })
    .clone()
}

/// 构造统一圆角与细边框的内容面板卡片（对应原型 `.panel-card`）。
pub fn panel_card(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .p(theme.metrics.panel_padding)
        .gap(px(14.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .text_color(theme.foreground)
}

/// 构造带右侧次级说明的区块标题行（对应原型 `.section-title`）。
pub fn section_header(
    theme: ThemeTokens,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .min_w_0()
        .gap(theme.metrics.gap)
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(subtitle, |row, subtitle| {
            row.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child(subtitle),
            )
        })
}

/// 渲染 NNDesk 2B 陶瓷白·苹果蓝品牌图标（内嵌 256×256 透明底 PNG，高 DPI 下边缘平滑锐利）。
///
/// 在主控台 `22px` 与会话顶栏 `20px` 尺寸下复用全局缓存 `Arc<Image>`，浅/深标题栏边缘均干净协调。
pub fn brand_mark(size_px: f32) -> Div {
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            img(brand_logo_image())
                .w(px(size_px))
                .h(px(size_px))
                .object_fit(ObjectFit::Contain),
        )
}

/// 渲染 `7px` 在线/离线状态圆点。
pub fn status_dot(theme: ThemeTokens, online: bool) -> Div {
    div()
        .w(px(7.0))
        .h(px(7.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(if online {
            theme.success_dot
        } else {
            theme.os_offline
        })
}

/// 渲染侧栏、设备清单与局域网列表的 `20px` 原创几何系统图标（Windows 四宫格 / macOS 极简显示器 / Linux 终端，离线态柔和灰）。
pub fn os_badge(theme: ThemeTokens, os: DeviceOs, online: bool) -> Div {
    let bg = if !online {
        theme.os_offline
    } else {
        match os {
            DeviceOs::Windows => theme.os_windows,
            DeviceOs::MacOs => theme.os_macos,
            DeviceOs::Linux => theme.os_linux,
            DeviceOs::Unknown => theme.muted,
        }
    };
    let fg = theme.primary_foreground;
    let glyph: AnyElement = match os {
        DeviceOs::Windows => {
            let pane = || div().w(px(4.5)).h(px(4.5)).rounded(px(1.0)).bg(fg);
            div()
                .flex()
                .flex_col()
                .gap(px(1.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(1.5))
                        .child(pane())
                        .child(pane()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(1.5))
                        .child(pane())
                        .child(pane()),
                )
                .into_any_element()
        }
        DeviceOs::MacOs => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w(px(12.0))
                    .h(px(8.5))
                    .rounded(px(1.8))
                    .border(px(1.4))
                    .border_color(fg),
            )
            .child(div().w(px(2.0)).h(px(1.5)).bg(fg))
            .child(div().w(px(6.5)).h(px(1.4)).rounded_full().bg(fg))
            .into_any_element(),
        DeviceOs::Linux => Icon::new(IconName::SquareTerminal)
            .size(px(12.0))
            .text_color(fg)
            .into_any_element(),
        DeviceOs::Unknown => Icon::new(IconName::Monitor)
            .size(px(11.5))
            .text_color(fg)
            .into_any_element(),
    };

    div()
        .w(px(20.0))
        .h(px(20.0))
        .flex_shrink_0()
        .rounded(px(5.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
}

/// 渲染轻量强调标签（如侧栏 `LAN` / `P2P` 或预设 `144Hz` / `4:4:4`）。
pub fn soft_tag(theme: ThemeTokens, text: impl Into<SharedString>) -> Div {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .bg(theme.accent_soft)
        .text_color(theme.accent)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// 渲染等宽轻元数据徽标（如 `Iroh Direct · 4 ms`、`NVENC HEVC 10-bit`）。
pub fn mono_meta_badge(theme: ThemeTokens, text: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.0))
        .py(px(2.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .font_family(ThemeTokens::mono_font_family())
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(text.into())
}

/// 渲染在线/离线状态胶囊（深色模式附细描边避免融进窗口底色，在线态保持高对比白字配绿点）。
pub fn status_pill(theme: ThemeTokens, online: bool, label: impl Into<SharedString>) -> Div {
    let (bg, fg) = theme.status_pill_colors(online);
    let border = if online {
        theme.success_pill_border
    } else {
        theme.border
    };
    div()
        .px(px(10.0))
        .py(px(3.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .child(status_dot(theme, online))
        .child(label.into())
}

/// 渲染结构化空态容器，用于无设备、无发现节点或无传输任务时清晰引导下一步。
pub fn empty_state(
    theme: ThemeTokens,
    icon: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap_sm)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.section_gap)
        .text_center()
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(theme.muted),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(detail, |box_el, detail| {
            box_el.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(detail),
            )
        })
}

/// macOS 系统原生红绿灯窗口控制区左侧预留宽度（逻辑像素）。
pub const MACOS_TRAFFIC_LIGHT_INSET_PX: f32 = 76.0;
/// 非 macOS 主控台标题栏默认左侧内边距（逻辑像素）。
pub const CONSOLE_TITLEBAR_LEFT_INSET_PX: f32 = 14.0;
/// 非 macOS 远程会话顶栏默认左侧内边距（逻辑像素）。
pub const SESSION_TOPBAR_LEFT_INSET_PX: f32 = 10.0;
/// 控制中心菜单右缘相对于右侧窗口控制区/窗口边缘的视觉留白（逻辑像素）。
pub const CONTROL_CENTER_RIGHT_MARGIN_PX: f32 = 10.0;

/// 跨平台标题栏/会话顶栏布局预算：统一描述左侧红绿灯避让、右侧原生三键显隐与右侧宽度占用。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitlebarLayoutBudget {
    pub left_inset_px: f32,
    pub right_edge_padding_px: f32,
    pub show_right_window_controls: bool,
    pub right_controls_width_px: f32,
}

/// 按目标平台与窗口按钮数计算通用标题栏布局预算（纯函数，便于跨平台单测验证）。
pub fn titlebar_layout_budget(
    os: DeviceOs,
    default_left_inset_px: f32,
    window_control_width_px: f32,
    control_button_count: usize,
) -> TitlebarLayoutBudget {
    if os == DeviceOs::MacOs {
        TitlebarLayoutBudget {
            left_inset_px: MACOS_TRAFFIC_LIGHT_INSET_PX,
            right_edge_padding_px: CONTROL_CENTER_RIGHT_MARGIN_PX,
            show_right_window_controls: false,
            right_controls_width_px: 0.0,
        }
    } else {
        // 无自绘三键时不保留右侧控制区宽度与分隔线，同时补回与 macOS 一致的右缘留白；
        // 典型场景是 Linux server-side decorations 已托管标题栏控制按钮。
        let show_controls = control_button_count > 0;
        TitlebarLayoutBudget {
            left_inset_px: default_left_inset_px,
            right_edge_padding_px: if show_controls {
                0.0
            } else {
                CONTROL_CENTER_RIGHT_MARGIN_PX
            },
            show_right_window_controls: show_controls,
            right_controls_width_px: if show_controls {
                window_control_width_px.max(0.0) * (control_button_count as f32)
            } else {
                0.0
            },
        }
    }
}

/// 计算主控台 `40px` 自定义标题栏的平台布局预算。
pub fn console_titlebar_budget(
    os: DeviceOs,
    window_control_width_px: f32,
    control_button_count: usize,
) -> TitlebarLayoutBudget {
    titlebar_layout_budget(
        os,
        CONSOLE_TITLEBAR_LEFT_INSET_PX,
        window_control_width_px,
        control_button_count,
    )
}

/// 计算远程桌面会话 `36px` 超薄顶栏的平台布局预算。
pub fn session_topbar_budget(
    os: DeviceOs,
    window_control_width_px: f32,
    control_button_count: usize,
) -> TitlebarLayoutBudget {
    titlebar_layout_budget(
        os,
        SESSION_TOPBAR_LEFT_INSET_PX,
        window_control_width_px,
        control_button_count,
    )
}

/// 计算控制中心弹出菜单的右锚点偏移（按实际右侧窗口控制区宽度动态计算，杜绝 macOS 菜单右偏）。
pub fn control_center_right_offset_px(
    os: DeviceOs,
    fullscreen: bool,
    window_control_width_px: f32,
    control_button_count: usize,
) -> f32 {
    if fullscreen {
        return 16.0;
    }
    let budget = session_topbar_budget(os, window_control_width_px, control_button_count);
    if budget.show_right_window_controls {
        budget.right_controls_width_px + CONTROL_CENTER_RIGHT_MARGIN_PX
    } else {
        budget.right_edge_padding_px
    }
}

/// 统计当前窗口实际展示的右侧系统控制按钮数量（最小化/最大化/关闭）：
/// 与 `native_window_controls` 的可见性判定共用单一真值源，Linux `Decorations::Server`
/// 与 macOS 下返回 `0`，让标题栏布局预算同步收起控制区与分隔线。
pub fn visible_window_control_count(window: &Window) -> usize {
    crate::theme::window_controls::visible_window_control_count_for(
        current_local_os(),
        window.window_decorations(),
        window.window_controls(),
    )
}

/// 渲染顶栏右侧细竖分隔线。
pub fn titlebar_separator(theme: ThemeTokens) -> Div {
    div()
        .w(px(1.0))
        .h(px(14.0))
        .mx(px(4.0))
        .flex_shrink_0()
        .bg(theme.border)
}

/// 渲染全局统一的语义浮层提示胶囊（带语义图标、清晰背景对比度与最大宽度防溢出）。
pub fn toast_pill(
    theme: ThemeTokens,
    icon: IconName,
    bg: Hsla,
    fg: Hsla,
    border: Hsla,
    text: impl Into<SharedString>,
) -> AnyElement {
    div()
        .max_w(px(520.0))
        .px(px(14.0))
        .py(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_xs)
        .shadow_lg()
        .flex()
        .items_center()
        .gap(px(7.0))
        .child(div().flex_shrink_0().child(Icon::new(icon).size(px(14.0))))
        .child(div().min_w_0().truncate().child(text.into()))
        .into_any_element()
}
