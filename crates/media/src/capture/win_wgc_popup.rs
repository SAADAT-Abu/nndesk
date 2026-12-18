//! 单窗口 BGRA 合成，所有相交计算只使用有效内容区而非编码器补边。
//! @author kongweiguang

use nndesk_application::{
    DiscoveredWindow, DiscoveredWindowKind, DiscoveredWindowRect as Rect, WindowInstanceToken,
};

/// 限制为 D3D11 单纹理上限，避免异常窗口尺寸引发整数回绕或无界分配。
pub fn aligned_size(width: i32, height: i32) -> Option<(u32, u32)> {
    let even = |size: i32| (1..=16384).contains(&size).then(|| (size as u32 + 1) & !1);
    Some((even(width)?, even(height)?))
}

/// 强归属瞬态和弱视觉浮层都可合成展示；输入授权不复用此视觉判据。
pub fn same_process_popup(parent: &WindowInstanceToken, popup: &DiscoveredWindow) -> bool {
    matches!(
        popup.kind,
        DiscoveredWindowKind::TransientPopup | DiscoveredWindowKind::WeaklyAssociatedOverlay
    ) && popup.parent_window_id.is_some()
        && popup.token.handle != parent.handle
        && popup.token.pid == parent.pid
        && popup.token.process_create_time_100ns == parent.process_create_time_100ns
        && !popup.minimized
}

pub(super) struct Patch {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    pub offset: usize,
    pub pitch: u32,
}

/// 错开负坐标弹窗的源起点；CPU 和 GPU 共享完全相同的字节偏移与行距。
pub(super) fn clip(parent: Rect, popup: Rect) -> Option<Patch> {
    aligned_size(parent.width, parent.height)?;
    let pitch = aligned_size(popup.width, popup.height)?.0 * 4;
    let axis = |origin: i32, size: i32, start: i32, len: i32| {
        let delta = i64::from(start) - i64::from(origin);
        let first = delta.max(0);
        let last = (delta + i64::from(len)).min(i64::from(size));
        (last > first).then(|| (first as u32, (first - delta) as u32, (last - first) as u32))
    };
    let (left, source_x, width) = axis(parent.x, parent.width, popup.x, popup.width)?;
    let (top, source_y, height) = axis(parent.y, parent.height, popup.y, popup.height)?;
    Some(Patch {
        left,
        top,
        width,
        height,
        pitch,
        offset: (source_y * pitch + source_x * 4) as usize,
    })
}

/// 输入输出均按偶数尺寸紧密存储；截断缓冲区整块拒绝，避免半帧修改。
pub fn composite(parent: Rect, output: &mut [u8], popup: Rect, pixels: &[u8]) -> bool {
    let Some(patch) = clip(parent, popup) else {
        return false;
    };
    let stride = (parent.width as u32 + 1) & !1;
    let bytes = patch.width as usize * 4;
    let destination = ((patch.top * stride + patch.left) * 4) as usize;
    let last = patch.height as usize - 1;
    if destination + last * stride as usize * 4 + bytes > output.len()
        || patch.offset + last * patch.pitch as usize + bytes > pixels.len()
    {
        return false;
    }
    for row in 0..=last {
        let dst = destination + row * stride as usize * 4;
        let src = patch.offset + row * patch.pitch as usize;
        output[dst..dst + bytes].copy_from_slice(&pixels[src..src + bytes]);
    }
    true
}

#[cfg(windows)]
pub(crate) mod native {
    use super::*;
    use nndesk_application::{
        WindowCaptureError as Error, WindowCaptureTarget, WindowDiscoveryPort,
    };
    use windows::Win32::{
        Foundation::{HWND, RECT},
        Graphics::{Dwm::*, Gdi::*},
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        UI::WindowsAndMessaging::*,
    };

    /// 原生句柄仅在通过宿主令牌核验的路径内使用。
    pub(crate) fn hwnd(token: &WindowInstanceToken) -> HWND {
        HWND(token.handle.0 as usize as *mut _)
    }

    /// 打印使用完整外框，WGC 使用去除不可见缩放边框的 DWM 原点。
    pub(crate) fn bounds(token: &WindowInstanceToken, extended: bool) -> Option<Rect> {
        let mut area = RECT::default();
        unsafe {
            if !extended
                || DwmGetWindowAttribute(
                    hwnd(token),
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&raw mut area).cast(),
                    size_of::<RECT>() as u32,
                )
                .is_err()
            {
                GetWindowRect(hwnd(token), &mut area).ok()?;
            }
        }
        Some(Rect {
            x: area.left,
            y: area.top,
            width: area.right.checked_sub(area.left)?,
            height: area.bottom.checked_sub(area.top)?,
        })
    }

    /// 每次只向空白内存 DC 请求指定 HWND 重绘；调用前后均验证身份，拒绝竞态产生的像素。
    pub(in crate::capture) fn print(
        discovery: &dyn WindowDiscoveryPort,
        token: &WindowInstanceToken,
    ) -> Option<(Rect, Vec<u8>)> {
        if !discovery.validate(token) || !unsafe { IsWindowVisible(hwnd(token)) }.as_bool() {
            return None;
        }
        let rect = bounds(token, false)?;
        let (width, height) = aligned_size(rect.width, rect.height)?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.width,
                biHeight: -rect.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data = vec![0; (width * height * 4) as usize];
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, bitmap.into());
            let valid = !old.is_invalid() && !bits.is_null() && discovery.validate(token);
            let row = rect.width as usize * 4;
            if valid {
                bits.write_bytes(0, row * rect.height as usize);
            }
            let printed = valid
                && PrintWindow(hwnd(token), dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
                && GdiFlush().as_bool();
            if printed {
                for line in 0..rect.height as usize {
                    let offset = line * width as usize * 4;
                    let output = &mut data[offset..offset + row];
                    std::ptr::copy_nonoverlapping(
                        bits.cast::<u8>().add(line * row),
                        output.as_mut_ptr(),
                        row,
                    );
                    for alpha in output.iter_mut().skip(3).step_by(4) {
                        *alpha = 255;
                    }
                }
            }
            if !old.is_invalid() {
                SelectObject(dc, old);
            }
            if !DeleteDC(dc).as_bool() {
                tracing::warn!("释放窗口内存 DC 失败");
            }
            if !DeleteObject(bitmap.into()).as_bool() {
                tracing::warn!("释放窗口位图失败");
            }
            if !printed {
                return None;
            }
        }
        (discovery.validate(token) && bounds(token, false)? == rect).then_some((rect, data))
    }

    /// 扫描与打印之间可能更换所有者，禁止陈旧的归属跨窗口生效。
    fn owner_matches(parent: &WindowInstanceToken, popup: &WindowInstanceToken) -> bool {
        use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, SetLastError};
        unsafe {
            SetLastError(ERROR_SUCCESS);
            match GetWindow(hwnd(popup), GW_OWNER) {
                Ok(owner) => owner == hwnd(parent),
                Err(_) => GetLastError() == ERROR_SUCCESS,
            }
        }
    }

    /// 从后往前覆盖；无法再次验证的弹窗直接省略，绝不扩大取像范围。
    pub(in crate::capture) fn overlays(
        discovery: &dyn WindowDiscoveryPort,
        target: &WindowCaptureTarget,
        parent: Rect,
        mut apply: impl FnMut(Rect, &[u8]),
    ) -> Result<(), Error> {
        if target.include_owned_popups {
            for popup in discovery.owned_popups(&target.token)?.into_iter().rev() {
                if same_process_popup(&target.token, &popup)
                    && owner_matches(&target.token, &popup.token)
                    && let Some(area) = bounds(&popup.token, false)
                    && clip(parent, area).is_some()
                    && let Some((rect, data)) = print(discovery, &popup.token)
                    && owner_matches(&target.token, &popup.token)
                {
                    apply(rect, &data);
                }
            }
        }
        Ok(())
    }
}
