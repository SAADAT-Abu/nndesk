//! Windows DXGI Desktop Duplication helper submodule for extracting dirty rects and incremental
//! hardware cursor position/bitmap shape.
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

/// Signature of the hardware pointer bitmap format conversion function (for uniform dispatch of
/// color/monochrome/masked pointers).
type PointerConverterFn = fn(&[u8], u32, u32, u32, u16, u16, bool) -> Option<CursorShapeUpdate>;

/// DXGI dirty rect and incremental hardware cursor extractor (reuses internal scratch buffers to
/// remove per-frame heap allocation).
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
    /// Creates a DXGI frame metadata extractor with preallocated buffers.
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

    /// Resets the old display's shape, hotspot and position history when switching displays or
    /// rebuilding the desktop duplication session.
    pub(crate) fn reset_for_display_change(&mut self) {
        self.last_cursor_visible = false;
        self.last_cursor_pos = (0, 0);
        self.last_shape_id = None;
        self.last_shape = None;
        self.last_pointer_hotspot = (0, 0);
        self.force_shape_resync = false;
        self.pending_cursor = None;
    }

    /// Enables or suppresses cursor metadata; re-enabling forces one sync of the cached shape, and
    /// no observations are produced while Excluded.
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

    /// Takes the cursor delta currently accumulated for sending; in excluded mode it also clears
    /// any possibly leftover old state.
    pub(crate) fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        if !self.cursor_capture_enabled {
            self.pending_cursor = None;
            return None;
        }
        self.pending_cursor.take()
    }

    /// Uses the live Win32 `GetCursorInfo` snapshot to decide the cursor's real visibility and
    /// relative coordinates within the current display.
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

    /// Merges the latest cursor state into the pending delta slot; visibility changes or mode
    /// recovery must carry the shape identity and cannot be swallowed by shape dedup.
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

    /// Lightweight polling of Win32 `GetCursorInfo` cursor deltas on `WAIT_TIMEOUT`.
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

    /// Extracts the current frame's hardware cursor position, visibility and shape delta.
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
        // Reads the same frame's shape first to get the raw hotspot, then normalizes the top-left
        // origin of the DXGI bitmap to Win32 hotspot coordinates.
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

    /// Reads the raw hardware cursor bitmap from the current DXGI frame and converts it into a
    /// deduplicated RGBA shape delta.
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
        // SAFETY: `GetFramePointerShape` is only called while holding the current frame, with a
        // large enough buffer.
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
        // Cursor coordinate correction must use the driver's raw hotspot, not the protocol bitmap
        // hotspot offset +1 after the XOR halo expansion.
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

    /// Extracts dirty rects in raw desktop coordinates and transforms them uniformly into upright
    /// frame coordinates.
    ///
    /// Clipping always uses the pre-rotation width and height, so a landscape source rect is not
    /// clipped wrongly against the swapped target bounds on portrait displays.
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
        // SAFETY: dirty rects are only queried while `AcquireNextFrame` holds the frame.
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
