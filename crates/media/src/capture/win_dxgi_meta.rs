//! Windows DXGI Desktop Duplication 脏区矩形与硬件光标位置/位图形状增量提取辅助子模块。
//!
//! @author kongweiguang

use std::mem::size_of;

use nndesk_application::ports::media::{CursorInfo, DirtyRect, DisplayInfo};
use nndesk_protocol::CursorShapeUpdate;
use windows::Win32::{
    Foundation::RECT,
    Graphics::Dxgi::{
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIOutputDuplication,
    },
};

use crate::capture::{
    cursor::{
        CursorVisibilityCheckInput, convert_color_pointer_to_rgba,
        convert_masked_color_pointer_to_rgba, convert_monochrome_pointer_to_rgba,
        merge_cursor_info_updates, pointer_origin_to_hotspot,
        resolve_cursor_visibility_with_os_check,
    },
    rotation::{DisplayRotation, rotate_dirty_rect},
    win_dxgi_enum::query_os_cursor_snapshot,
};

/// 硬件指针位图格式转换函数签名（供颜色/单色/掩码三类指针统一分派）。
type PointerConverterFn = fn(&[u8], u32, u32, u32, u16, u16, bool) -> Option<CursorShapeUpdate>;

/// DXGI 脏区与硬件光标增量提取器（复用内部暂存缓冲消除每帧堆分配）。
pub(crate) struct DxgiMetadataExtractor {
    dirty_rect_buf: Vec<RECT>,
    pointer_shape_buf: Vec<u8>,
    last_cursor_visible: bool,
    last_cursor_pos: (i32, i32),
    last_shape_id: Option<u64>,
    last_shape: Option<CursorShapeUpdate>,
    last_pointer_hotspot: (i32, i32),
    cursor_capture_enabled: bool,
    force_shape_resync: bool,
    pending_cursor: Option<CursorInfo>,
}

impl DxgiMetadataExtractor {
    /// 创建带预分配缓冲区的 DXGI 帧元数据提取器。
    pub(crate) fn new() -> Self {
        Self {
            dirty_rect_buf: Vec::with_capacity(64),
            pointer_shape_buf: Vec::with_capacity(32 * 32 * 4),
            last_cursor_visible: false,
            last_cursor_pos: (0, 0),
            last_shape_id: None,
            last_shape: None,
            last_pointer_hotspot: (0, 0),
            cursor_capture_enabled: true,
            force_shape_resync: false,
            pending_cursor: None,
        }
    }

    /// 切屏或重建桌面复制会话时重置旧显示器形状、热点与位置历史。
    pub(crate) fn reset_for_display_change(&mut self) {
        self.last_cursor_visible = false;
        self.last_cursor_pos = (0, 0);
        self.last_shape_id = None;
        self.last_shape = None;
        self.last_pointer_hotspot = (0, 0);
        self.force_shape_resync = false;
        self.pending_cursor = None;
    }

    /// 启用或抑制光标元数据；重新启用时强制同步一次缓存形状，Excluded 期间不产生任何观察。
    pub(crate) fn set_cursor_capture_enabled(&mut self, enabled: bool) {
        if self.cursor_capture_enabled == enabled {
            return;
        }
        self.force_shape_resync = enabled;
        self.last_shape_id = None;
        self.cursor_capture_enabled = enabled;
        self.pending_cursor = None;
        if !enabled {
            self.last_cursor_visible = false;
        }
    }

    /// 取出当前累积待发送的光标增量；排除模式下同时清理可能残留的旧状态。
    pub(crate) fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        if !self.cursor_capture_enabled {
            self.pending_cursor = None;
            return None;
        }
        self.pending_cursor.take()
    }

    /// 结合 Win32 `GetCursorInfo` 实时快照裁决光标在当前显示器内的真实可见性与相对坐标。
    fn check_cursor_visibility(
        &self,
        mouse_updated: bool,
        dxgi_visible: bool,
        dxgi_pos: (i32, i32),
        display_info: &DisplayInfo,
    ) -> Option<(bool, (i32, i32))> {
        let os_cursor = query_os_cursor_snapshot().map(|s| (s.showing, s.screen_x, s.screen_y));
        resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
            mouse_updated,
            dxgi_visible,
            dxgi_pos,
            os_cursor,
            display_origin: (display_info.x, display_info.y),
            display_size: (display_info.width, display_info.height),
            prev_visible: self.last_cursor_visible,
            prev_pos: self.last_cursor_pos,
        })
    }

    /// 合并最新光标状态到待发增量槽；显隐变化或模式恢复必须携带形状身份，不能被形状去重吞掉。
    fn push_cursor_delta(
        &mut self,
        visible: bool,
        pos: (i32, i32),
        shape_update: Option<CursorShapeUpdate>,
    ) {
        let visibility_changed = self.last_cursor_visible != visible;
        let needs_shape = visibility_changed || self.force_shape_resync;
        let mut shape_update = shape_update;
        if shape_update.is_none() && needs_shape {
            shape_update = self.last_shape.clone();
        }
        if let Some(shape) = &mut shape_update {
            shape.visible = visible;
            self.last_shape_id = Some(shape.shape_id);
            self.last_shape = Some(shape.clone());
            self.force_shape_resync = false;
        }
        (self.last_cursor_visible, self.last_cursor_pos) = (visible, pos);
        let latest = CursorInfo {
            x: pos.0,
            y: pos.1,
            visible,
            shape_update,
        };
        self.pending_cursor = Some(merge_cursor_info_updates(
            self.pending_cursor.take(),
            latest,
        ));
    }

    /// `WAIT_TIMEOUT` 时轻量轮询 Win32 `GetCursorInfo` 光标增量。
    pub(crate) fn poll_os_cursor_on_timeout(&mut self, display_info: &DisplayInfo) {
        if !self.cursor_capture_enabled {
            self.pending_cursor = None;
            return;
        }
        if let Some((visible, rel_pos)) = self.check_cursor_visibility(
            false,
            self.last_cursor_visible,
            self.last_cursor_pos,
            display_info,
        ) {
            self.push_cursor_delta(visible, rel_pos, None);
        }
    }

    /// 提取当前帧硬件光标位置、可见性及形状增量。
    pub(crate) fn update_cursor(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        display_info: &DisplayInfo,
    ) {
        if !self.cursor_capture_enabled {
            self.pending_cursor = None;
            return;
        }
        // 先读取同帧形状以获得原始热点，再把 DXGI 位图左上角原点归一化为 Win32 热点坐标。
        let shape = (info.PointerShapeBufferSize != 0)
            .then(|| self.extract_pointer_shape(duplication, info))
            .flatten();
        let pointer_origin = (
            info.PointerPosition.Position.x,
            info.PointerPosition.Position.y,
        );
        let hotspot_pos = pointer_origin_to_hotspot(pointer_origin, self.last_pointer_hotspot);
        let pos_delta = self.check_cursor_visibility(
            info.LastMouseUpdateTime != 0,
            info.PointerPosition.Visible.as_bool(),
            hotspot_pos,
            display_info,
        );
        if pos_delta.is_none() && shape.is_none() {
            return;
        }
        let (vis, pos) = pos_delta.unwrap_or((self.last_cursor_visible, self.last_cursor_pos));
        self.push_cursor_delta(vis, pos, shape);
    }

    /// 从当前 DXGI 帧读取硬件光标原始位图并转换为去重后的 RGBA 形状增量。
    fn extract_pointer_shape(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Option<CursorShapeUpdate> {
        let size = info.PointerShapeBufferSize as usize;
        if self.pointer_shape_buf.len() < size {
            self.pointer_shape_buf.resize(size, 0);
        }
        let (mut req_size, mut si) = (0u32, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
        // SAFETY: 仅在持有当前帧期间调用 `GetFramePointerShape`，缓冲区长度充足。
        unsafe {
            duplication
                .GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    self.pointer_shape_buf.as_mut_ptr().cast(),
                    &mut req_size,
                    &mut si,
                )
                .ok()?;
        }
        let hx = u16::try_from(si.HotSpot.x.max(0)).unwrap_or(0);
        let hy = u16::try_from(si.HotSpot.y.max(0)).unwrap_or(0);
        // 光标坐标矫正必须使用驱动原始热点，不能使用 XOR Halo 外扩后 +1 的协议位图热点。
        self.last_pointer_hotspot = (i32::from(hx), i32::from(hy));
        let raw = &self.pointer_shape_buf[..size.min(req_size as usize)];
        let converter: PointerConverterFn = match si.Type {
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                convert_color_pointer_to_rgba
            }
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                convert_monochrome_pointer_to_rgba
            }
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                convert_masked_color_pointer_to_rgba
            }
            _ => return None,
        };
        let converted = converter(
            raw,
            si.Width,
            si.Height,
            si.Pitch,
            hx,
            hy,
            self.last_cursor_visible,
        )?;
        let changed = self.last_shape_id != Some(converted.shape_id);
        self.last_shape_id = Some(converted.shape_id);
        self.last_shape = Some(converted.clone());
        changed.then_some(converted)
    }

    /// 提取原始桌面坐标中的脏区，并统一变换到 upright 帧坐标。
    ///
    /// 裁剪始终使用旋转前宽高，避免竖屏下把横向源矩形误裁到交换后的目标边界。
    pub(crate) fn extract_dirty_rects(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        width: u32,
        height: u32,
        rotation: DisplayRotation,
    ) -> Vec<DirtyRect> {
        let total_meta = info.TotalMetadataBufferSize as usize;
        if total_meta == 0 {
            return Vec::new();
        }
        let rect_size = size_of::<RECT>();
        let needed_rects = total_meta.div_ceil(rect_size).max(1);
        if self.dirty_rect_buf.len() < needed_rects {
            self.dirty_rect_buf.resize(needed_rects, RECT::default());
        }
        let mut required_bytes = 0u32;
        let buf_bytes = (self.dirty_rect_buf.len() * rect_size) as u32;
        // SAFETY: 仅在 `AcquireNextFrame` 持有帧期间查询脏区。
        let res = unsafe {
            duplication.GetFrameDirtyRects(
                buf_bytes,
                self.dirty_rect_buf.as_mut_ptr(),
                &mut required_bytes,
            )
        };
        if res.is_err() || required_bytes == 0 {
            return Vec::new();
        }
        let count = (required_bytes as usize) / rect_size;
        self.dirty_rect_buf[..count.min(self.dirty_rect_buf.len())]
            .iter()
            .filter_map(|r| {
                let (x0, y0) = (r.left.max(0) as u32, r.top.max(0) as u32);
                let (x1, y1) = (
                    (r.right.max(0) as u32).min(width),
                    (r.bottom.max(0) as u32).min(height),
                );
                (x1 > x0 && y1 > y0)
                    .then(|| DirtyRect {
                        x: x0,
                        y: y0,
                        width: x1 - x0,
                        height: y1 - y0,
                    })
                    .and_then(|rect| rotate_dirty_rect(rect, width, height, rotation))
            })
            .collect()
    }
}
