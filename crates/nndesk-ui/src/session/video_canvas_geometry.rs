//! 远程桌面画布的 DPI 感知 1:1 几何缩放、归一化坐标映射、高精度滚轮换算与 0ms 光标绘制边界纯函数。
//!
//! 拆离自 `session/video_canvas.rs` 以保持单文件 `< 500` 行高内聚，作为绘制、鼠标命中与硬件光标叠加的单一几何真值。
//!
//! @author kongweiguang

use gpui_kit::ScrollDelta;
use nndesk_application::{NormalizedCoord, ReliableInputEvent};

/// 触控板/高精度像素滚动换算为 1 个标准滚轮刻度（120 微步）的逻辑像素基准。
pub const WHEEL_PIXELS_PER_NOTCH: f32 = 40.0;
/// 协议高精度滚轮模式（`high_resolution = true`）下每个标准刻度对应的微步数。
pub const WHEEL_MICRO_STEPS_PER_NOTCH: f32 = 120.0;

/// 画布缩放模式：自适应窗口等比缩放或 DPI 校正后的 1:1 物理像素尺寸。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScaleMode {
    #[default]
    Fit,
    NativeOneToOne,
}

/// 远程画布与远端分辨率的单一几何真值，绘制、鼠标命中与 0ms 光标叠加共享同一份快照。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportGeometry {
    container_width: f32,
    container_height: f32,
    remote_width: u32,
    remote_height: u32,
    scale_factor: f32,
    image_bounds: (f32, f32, f32, f32),
}

impl ViewportGeometry {
    /// 按 1.0 缩放倍率计算画布图像边界（保持既有调用向后兼容）。
    pub fn new(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        mode: ScaleMode,
    ) -> Self {
        Self::new_with_scale_factor(
            container_width,
            container_height,
            remote_width,
            remote_height,
            mode,
            1.0,
        )
    }

    /// 结合窗口 `scale_factor` 计算画布图像边界；1:1 模式按物理像素 1:1 换算为逻辑尺寸，杜绝 HiDPI/Retina 放大发糊。
    pub fn new_with_scale_factor(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        mode: ScaleMode,
        scale_factor: f32,
    ) -> Self {
        let sf = sanitize_scale_factor(scale_factor);
        let fit = mode == ScaleMode::Fit;
        Self {
            container_width,
            container_height,
            remote_width,
            remote_height,
            scale_factor: sf,
            image_bounds: Self::compute_image_bounds_with_scale(
                container_width,
                container_height,
                remote_width,
                remote_height,
                fit,
                sf,
            ),
        }
    }

    /// 按 1.0 缩放倍率计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界。
    pub fn compute_image_bounds(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        fit: bool,
    ) -> (f32, f32, f32, f32) {
        Self::compute_image_bounds_with_scale(
            container_width,
            container_height,
            remote_width,
            remote_height,
            fit,
            1.0,
        )
    }

    /// 按窗口 `scale_factor` 计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界。
    ///
    /// - Fit 模式：保持宽高比并居中显示（左右或上下留黑边）；
    /// - 1:1 模式：将远端物理像素除以 `scale_factor` 换算为逻辑像素（小图居中、大图从 `(0, 0)` 起平移），
    ///   确保 150%/200% DPI 与 macOS Retina 2× 下点对点锐利显示。
    pub fn compute_image_bounds_with_scale(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        fit: bool,
        scale_factor: f32,
    ) -> (f32, f32, f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
            || remote_width == 0
            || remote_height == 0
        {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let sf = f64::from(sanitize_scale_factor(scale_factor));
        let cw = f64::from(container_width);
        let ch = f64::from(container_height);
        let rw = f64::from(remote_width);
        let rh = f64::from(remote_height);
        let scale = if fit {
            (cw / rw).min(ch / rh)
        } else {
            1.0 / sf
        };
        let width = rw * scale;
        let height = rh * scale;
        let origin_x = (cw - width) / 2.0;
        let origin_y = (ch - height) / 2.0;
        (
            (if fit { origin_x } else { origin_x.max(0.0) }) as f32,
            (if fit { origin_y } else { origin_y.max(0.0) }) as f32,
            width as f32,
            height as f32,
        )
    }

    /// 按 1.0 缩放倍率钳制 1:1 原始像素模式下的滚动偏移。
    pub fn clamp_native_scroll(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        Self::clamp_native_scroll_with_scale(
            container_width,
            container_height,
            remote_width,
            remote_height,
            1.0,
            scroll,
        )
    }

    /// 结合窗口 `scale_factor` 钳制 1:1 物理像素模式下的逻辑滚动偏移，非法 NaN 或无溢出时归零。
    pub fn clamp_native_scroll_with_scale(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        scale_factor: f32,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
        {
            return (0.0, 0.0);
        }
        let sf = sanitize_scale_factor(scale_factor);
        let logical_w = remote_width as f32 / sf;
        let logical_h = remote_height as f32 / sf;
        let clamp = |value: f32, max_overflow: f32| {
            if value.is_finite() {
                value.clamp(0.0, max_overflow.max(0.0))
            } else {
                0.0
            }
        };
        (
            clamp(scroll.0, logical_w - container_width),
            clamp(scroll.1, logical_h - container_height),
        )
    }

    /// 叠加 1:1 原始尺寸下的平移滚动偏移，保证绘制边界、鼠标命中与硬件光标边界严格一致。
    pub fn with_native_scroll(mut self, scroll: (f32, f32)) -> Self {
        let clamped = Self::clamp_native_scroll_with_scale(
            self.container_width,
            self.container_height,
            self.remote_width,
            self.remote_height,
            self.scale_factor,
            scroll,
        );
        self.image_bounds.0 -= clamped.0;
        self.image_bounds.1 -= clamped.1;
        self
    }

    /// 返回当前几何快照的绘制边界 `(origin_x, origin_y, width, height)`。
    pub const fn image_bounds(&self) -> (f32, f32, f32, f32) {
        self.image_bounds
    }

    /// 返回当前几何快照关联的远端画面分辨率 `(width, height)`。
    pub const fn remote_resolution(&self) -> (u32, u32) {
        (self.remote_width, self.remote_height)
    }

    /// 返回当前几何快照采用的窗口 DPI 缩放倍率。
    pub const fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// 返回每个远端像素在画布上的逻辑渲染比例 `(scale_x, scale_y)`，供硬件光标按同比例缩放。
    pub fn display_scale(&self) -> (f32, f32) {
        if self.remote_width == 0 || self.remote_height == 0 {
            return (0.0, 0.0);
        }
        (
            self.image_bounds.2 / self.remote_width as f32,
            self.image_bounds.3 / self.remote_height as f32,
        )
    }

    /// 将画布局部坐标映射为远端显示器整数像素坐标；先在 `f64` 中乘后除避免 1:1 坐标舍入偏一像素。
    pub fn map_to_remote_pixel(&self, local_x: f32, local_y: f32) -> Option<(u32, u32)> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        let max_x = self.remote_width.saturating_sub(1);
        let max_y = self.remote_height.saturating_sub(1);
        let px_x = ((rel_x * f64::from(self.remote_width) / w).floor() as u32).min(max_x);
        let px_y = ((rel_y * f64::from(self.remote_height) / h).floor() as u32).min(max_y);
        Some((px_x, px_y))
    }

    /// 将画布局部坐标映射为协议层归一化坐标 `NormalizedCoord`（`0..=65535`）；黑边外返回 `None`。
    pub fn map_to_normalized(&self, local_x: f32, local_y: f32) -> Option<NormalizedCoord> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        Some(NormalizedCoord::from_unit_f32(
            (rel_x / w) as f32,
            (rel_y / h) as f32,
        ))
    }

    /// 计算画布局部坐标在有效视频绘制矩形内的相对位置与宽高，落在黑边或画布外返回 `None`。
    fn map_relative(&self, local_x: f32, local_y: f32) -> Option<(f64, f64, f64, f64)> {
        let (origin_x, origin_y, width, height) = self.image_bounds;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || width <= 0.0
            || height <= 0.0
            || local_x < 0.0
            || local_y < 0.0
            || local_x >= self.container_width
            || local_y >= self.container_height
        {
            return None;
        }
        let rel_x = f64::from(local_x) - f64::from(origin_x);
        let rel_y = f64::from(local_y) - f64::from(origin_y);
        let w = f64::from(width);
        let h = f64::from(height);
        if rel_x < 0.0 || rel_y < 0.0 || rel_x >= w || rel_y >= h {
            return None;
        }
        Some((rel_x, rel_y, w, h))
    }
}

/// 校验并清理非法 DPI 缩放倍率，确保 `0`、负数或 `NaN` 不会导致除零或布局崩溃。
fn sanitize_scale_factor(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

/// 将 GPUI `ScrollDelta` 严格按协议 v2 契约转换为 `ReliableInputEvent::MouseWheel`：
/// - `ScrollDelta::Lines`：发送离散格数配合 `high_resolution: false`（绝不提前乘 120，根治 120×120 倍率 bug）；
/// - `ScrollDelta::Pixels`：按 `120 / 40 = 3` 比例转换为 `1/120` 精细微步配合 `high_resolution: true`。
pub fn map_scroll_delta_to_wheel(delta: ScrollDelta) -> Option<ReliableInputEvent> {
    let (delta_x, delta_y, high_resolution) = match delta {
        ScrollDelta::Lines(lines) => (
            round_nonzero_scroll(lines.x),
            round_nonzero_scroll(lines.y),
            false,
        ),
        ScrollDelta::Pixels(pixels) => {
            let ratio = WHEEL_MICRO_STEPS_PER_NOTCH / WHEEL_PIXELS_PER_NOTCH;
            (
                round_nonzero_scroll(f32::from(pixels.x) * ratio),
                round_nonzero_scroll(f32::from(pixels.y) * ratio),
                true,
            )
        }
    };
    if delta_x == 0 && delta_y == 0 {
        return None;
    }
    Some(ReliableInputEvent::MouseWheel {
        delta_x,
        delta_y,
        high_resolution,
    })
}

/// 将非零有限滚动增量舍入为 `i16`：微小非零移动保底 `±1` 不被截断吞掉，`NaN`/零值归零。
fn round_nonzero_scroll(value: f32) -> i16 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    let clamped = value
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    if clamped == 0 {
        if value.is_sign_positive() { 1 } else { -1 }
    } else {
        clamped
    }
}

/// 计算 0ms 远端硬件光标在画布局部坐标系中的绘制矩形 `(x, y, width, height)`。
///
/// 当指针落在黑边或画布外、或光标尺寸为空时返回 `None`，避免在非画面区域渲染悬浮伪光标。
pub fn compute_cursor_overlay_bounds(
    geometry: &ViewportGeometry,
    pointer_local: (f32, f32),
    cursor_width: u16,
    cursor_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Option<(f32, f32, f32, f32)> {
    if cursor_width == 0 || cursor_height == 0 {
        return None;
    }
    // 复用同一份几何真值验证指针落在有效远端桌面画面内
    geometry.map_to_normalized(pointer_local.0, pointer_local.1)?;
    compute_cursor_overlay_bounds_at(
        geometry,
        pointer_local,
        cursor_width,
        cursor_height,
        hotspot_x,
        hotspot_y,
    )
}

/// 在指定画布局部坐标处计算光标绘制矩形，不强制要求该坐标通过归一化映射校验。
///
/// 供 `RemoteOverlay` 路径使用：宿主权威归一化坐标经视口变换映射到画布后，
/// 可能因舍入落在图像边缘外 1px，仍应允许绘制以避免远端光标在边界闪烁消失。
pub fn compute_cursor_overlay_bounds_at(
    geometry: &ViewportGeometry,
    pointer_local: (f32, f32),
    cursor_width: u16,
    cursor_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Option<(f32, f32, f32, f32)> {
    if cursor_width == 0 || cursor_height == 0 {
        return None;
    }
    let (scale_x, scale_y) = geometry.display_scale();
    if scale_x <= 0.0 || scale_y <= 0.0 {
        return None;
    }
    let draw_w = f32::from(cursor_width) * scale_x;
    let draw_h = f32::from(cursor_height) * scale_y;
    let draw_x = pointer_local.0 - f32::from(hotspot_x) * scale_x;
    let draw_y = pointer_local.1 - f32::from(hotspot_y) * scale_y;
    Some((draw_x, draw_y, draw_w, draw_h))
}
