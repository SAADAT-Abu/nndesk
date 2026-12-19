//! 光标呈现协商与状态同步线缆类型：按流绑定隔离 epoch、形状和归一化位置。
//!
//! @author kongweiguang

use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};
use serde::{Deserialize, Serialize};

/// 单侧光标位图边长上限，防止畸形载荷放大内存与渲染纹理。
pub const MAX_CURSOR_DIMENSION: u16 = 256;
/// 最大 RGBA32 光标载荷字节数（256 × 256 × 4）。
pub const MAX_CURSOR_RGBA_BYTES: usize = 256 * 256 * 4;

/// 光标所属媒体流及连续绑定代次，防止切屏、重绑后旧状态污染新流。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorStreamScope {
    Display {
        display_id: u16,
        binding_generation: u64,
    },
    AppWindow {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
    },
}

/// 宿主光标采集/呈现迁移通知；查看方须等到指定视频帧呈现后再切换。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorPresentationUpdate {
    pub stream: CursorStreamScope,
    pub epoch: u64,
    pub requested_mode: CursorMode,
    pub capture_mode: CursorCaptureMode,
    pub effective_mode: CursorPresentation,
    pub effective_from_frame_seq: u64,
    pub fallback_reason: Option<CursorFallbackReason>,
}

/// 独立传输的 RGBA32 光标形状与热点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorBitmap {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Vec<u8>,
}

impl CursorBitmap {
    /// 校验边长、热点和精确 RGBA 字节数，拒绝越界渲染及畸形超大纹理。
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_CURSOR_DIMENSION
            || self.height > MAX_CURSOR_DIMENSION
        {
            return Err(format!(
                "光标边长必须在 1..={MAX_CURSOR_DIMENSION} 内：{}x{}",
                self.width, self.height
            ));
        }
        if self.hotspot_x >= self.width || self.hotspot_y >= self.height {
            return Err("光标热点越出位图边界".to_owned());
        }
        let expected = usize::from(self.width) * usize::from(self.height) * 4;
        if self.rgba_pixels.len() != expected {
            return Err(format!(
                "光标 RGBA 像素长度不匹配：期望 {expected}，实际 {}",
                self.rgba_pixels.len()
            ));
        }
        Ok(())
    }
}

/// 某一流、某一 epoch 内的光标位置、可见性与可选形状增量。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorStateUpdate {
    pub stream: CursorStreamScope,
    pub epoch: u64,
    pub sequence: u64,
    pub visible: bool,
    pub x_norm: u16,
    pub y_norm: u16,
    pub shape_id: u64,
    pub shape: Option<CursorBitmap>,
}

impl CursorStateUpdate {
    /// 仅在携带新位图时校验形状，位置-only 增量不重复传输像素。
    pub fn validate(&self) -> Result<(), String> {
        match &self.shape {
            Some(shape) => shape.validate(),
            None => Ok(()),
        }
    }
}
