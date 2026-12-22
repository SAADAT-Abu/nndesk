//! Single-window BGRA compositing, where every intersection computation uses only the valid content
//! area rather than encoder padding.
//! @author kongweiguang

use nndesk_application::{
    DiscoveredWindow, DiscoveredWindowKind, DiscoveredWindowRect as Rect, WindowInstanceToken,
};

/// Limited to the D3D11 single texture cap, so abnormal window sizes cannot cause integer
/// wraparound or unbounded allocation.
pub fn aligned_size(width: i32, height: i32) -> Option<(u32, u32)> {
    let even = |size: i32| (1..=16384).contains(&size).then(|| (size as u32 + 1) & !1);
    Some((even(width)?, even(height)?))
}

/// Strongly owned transients and weak visual overlays can both be composited for display; input
/// authorization does not reuse this visual criterion.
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

/// Offsets the source origin of popups at negative coordinates; the CPU and GPU share exactly the
/// same byte offsets and row pitch.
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

/// Input and output are both stored tightly at even sizes; a truncated buffer is rejected whole,
/// avoiding half-frame modification.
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

    /// Native handles are only used within paths verified by the host token.
    pub(crate) fn hwnd(token: &WindowInstanceToken) -> HWND {
        HWND(token.handle.0 as usize as *mut _)
    }

    /// Printing uses the full outer frame, while WGC uses the DWM origin without the invisible
    /// resize border.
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

    /// Each time only the given HWND is asked to repaint into a blank memory DC; the identity is
    /// verified before and after the call, refusing pixels produced by a race.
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

    /// The owner may change between scanning and printing, so stale ownership must not take effect
    /// across windows.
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

    /// Overlays from back to front; popups that cannot be verified again are simply omitted, never
    /// widening the capture area.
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
