//! Windows native GDI (`BitBlt` + persistent `CreateDIBSection`) degraded screen capture backend
//! and multi-display enumerator:
//! when the host is in an RDP session, a virtual machine, a basic display driver, or dual GPUs
//! across LUIDs make DXGI Desktop Duplication
//! unavailable (`0x887A0004`), it takes over desktop capture transparently, keeping remote control
//! displaying stably with low latency.
//!
//! Design and constraints:
//! - **Persistent DIBSection with zero repeated allocation**: reuses the memory DC and 32bpp
//!   top-down DIBSection at the same size, removing per-frame GDI object churn;
//! - **Collision-free vectorized still screen dedup**: compares exactly against the persistent
//!   `last_raw_frame` with SIMD-accelerated `memcmp`,
//!   removing serial hashing cost while detecting 1px subtle changes 100% of the time, returning
//!   `CaptureOutcome::Unchanged` when still to reuse keepalive and save power;
//! - **Single-pass alpha normalizing copy**: when the picture changes it writes into the pooled
//!   frame buffer in one pass setting `alpha = 0xFF` per 32-bit pixel, avoiding a second full-frame
//!   scan;
//! - **Dynamic resolution awareness**: periodically refreshes the current display's real
//!   coordinates and size cheaply, rebuilding the surface automatically and linking seamlessly with
//!   the encoder when the remote changes resolution;
//! - **No `CAPTUREBLT`**: avoids the classic Windows GDI `CAPTUREBLT` making the local hardware
//!   mouse flicker (the DWM desktop already composites regular windows).
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    mem::size_of,
    ptr, thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use tracing::debug;
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
            DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DeleteDC, DeleteObject,
            ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayDevicesW,
            EnumDisplaySettingsExW, GetDC, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
            MonitorFromRect, ReleaseDC, SRCCOPY, SelectObject,
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN},
        },
    },
    core::PCWSTR,
};

use crate::{
    capture::{
        normalize_display_scale_percent,
        win_desktop_wake::sync_current_thread_to_input_desktop,
        win_dxgi_enum::{enumerate_dxgi_displays, now_unix_micros, utf16_null_terminated},
    },
    frame_pool::FrameBufferPool,
};

/// Minimum sleep yield interval when a still frame has not changed, so GDI polling does not spin
/// and occupy the CPU.
const GDI_UNCHANGED_POLL_MIN_SLEEP: Duration = Duration::from_millis(8);
/// Maximum wait cap for still frame polling, so commands and cursor changes are answered promptly.
const GDI_UNCHANGED_POLL_MAX_SLEEP: Duration = Duration::from_millis(16);
/// Interval for periodically checking the target display's resolution and coordinate changes (a
/// microsecond-level read-only query, balancing responsiveness with zero cost).
const GDI_GEOMETRY_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Persistent 32bpp top-down DIBSection surface: zero repeated GDI handle allocation while the
/// resolution is unchanged, released precisely by RAII on exit.
struct PersistentDibSurface {
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl PersistentDibSurface {
    /// Creates a compatible memory DC and 32bpp top-down DIBSection matching the given even width
    /// and height (at least 2x2).
    fn create(screen_dc: HDC, width: u32, height: u32) -> Result<Self, AppError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        // SAFETY: creates the compatible memory DC and top-down 32bpp DIBSection from an already
        // validated `screen_dc`, with failure paths cleaned up strictly in pairs.
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                return Err(AppError::Media(
                    "GDI CreateCompatibleDC failed to create the memory context".to_owned(),
                ));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_raw: *mut c_void = ptr::null_mut();
            let dib = match CreateDIBSection(
                Some(screen_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_raw,
                None,
                0,
            ) {
                Ok(h) if !h.is_invalid() && !bits_raw.is_null() => h,
                Ok(h) => {
                    if !h.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(h.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(
                        "GDI CreateDIBSection returned a null bitmap".to_owned(),
                    ));
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(format!(
                        "GDI CreateDIBSection failed: {err}"
                    )));
                }
            };
            let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
            Ok(Self {
                mem_dc,
                dib,
                old_obj,
                bits_ptr: bits_raw.cast::<u8>(),
                width,
                height,
            })
        }
    }

    /// Returns the total byte count of the current DIBSection pixel buffer (`width * height * 4`).
    fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

impl Drop for PersistentDibSurface {
    fn drop(&mut self) {
        // SAFETY: restores the old bitmap object first in reverse GDI handle dependency order, then
        // destroys the DIB and memory DC.
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// Screen DC RAII release guard, guaranteeing `ReleaseDC(None, dc)` is called on every exit branch.
struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: releases in a pair the desktop device context obtained by `GetDC(None)`.
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

/// Reads the actual effective DPI scale percentage of a given display rect through
/// `MonitorFromRect` + `GetDpiForMonitor`.
fn query_gdi_rect_scale_percent(x: i32, y: i32, width: u32, height: u32) -> u16 {
    let rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width as i32),
        bottom: y.saturating_add(height as i32),
    };
    // SAFETY: a read-only query of the monitor handle covering the given desktop rect and its
    // effective DPI.
    unsafe {
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        if monitor.0.is_null() {
            return 100;
        }
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            let raw = ((u64::from(dpi_x) * 100 + 48) / 96) as u32;
            normalize_display_scale_percent(raw)
        } else {
            100
        }
    }
}

/// Queries the display's current live `(x, y, width, height)` cheaply by GDI device name (such as
/// `\\.\DISPLAY1`), returning `None` on failure.
fn query_gdi_device_geometry(device_name: &str) -> Option<(i32, i32, u32, u32)> {
    if !device_name.starts_with(r"\\.\") {
        return None;
    }
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide` is NUL-terminated and `mode.dmSize` is initialized.
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !ok || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: after `EnumDisplaySettingsExW` succeeds `Anonymous2.dmPosition` is a valid coordinate
    // field.
    let (x, y) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmPosition.x,
            mode.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    Some((x, y, mode.dmPelsWidth, mode.dmPelsHeight))
}

/// Enumerates every display currently attached to the desktop through pure Win32 GDI
/// (`EnumDisplayDevicesW` + `EnumDisplaySettingsExW`).
///
/// Design: when the host has no active DXGI outputs (such as some RDP/plain basic display
/// driver/GPU-less virtual machines),
/// it can still accurately get multi-display coordinates, physical resolution, refresh rate and DPI
/// scale, as the fallback for `CaptureFactory::enumerate_displays()`.
pub fn enumerate_gdi_displays() -> Vec<DisplayInfo> {
    const MAX_GDI_DEVICES: u32 = 64;
    let mut displays = Vec::new();
    let mut next_id = 0u16;

    for dev_idx in 0..MAX_GDI_DEVICES {
        let mut dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dev.cb` is initialized exactly to the struct size, enumerating system display
        // devices read-only.
        let ok = unsafe { EnumDisplayDevicesW(None, dev_idx, &mut dev, 0).as_bool() };
        if !ok {
            break;
        }
        if (dev.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) == 0 {
            continue;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dev.DeviceName` is NUL-terminated and `mode.dmSize` is initialized.
        let has_mode = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(dev.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !has_mode || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
            continue;
        }
        let name = utf16_null_terminated(&dev.DeviceName);
        let device_string = utf16_null_terminated(&dev.DeviceString);
        let device_id = utf16_null_terminated(&dev.DeviceID);
        let is_virtual =
            nndesk_domain::classify_virtual_driver(&device_string, &device_id).is_some();
        let is_primary = (dev.StateFlags.0 & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let refresh_hz =
            if mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
                mode.dmDisplayFrequency as u16
            } else {
                60
            };
        // SAFETY: `Anonymous2.dmPosition` of the `DEVMODEW` anonymous union is valid after
        // `EnumDisplaySettingsExW` succeeds.
        let (x, y) = unsafe {
            (
                mode.Anonymous1.Anonymous2.dmPosition.x,
                mode.Anonymous1.Anonymous2.dmPosition.y,
            )
        };
        let scale_percent = query_gdi_rect_scale_percent(x, y, mode.dmPelsWidth, mode.dmPelsHeight);
        displays.push(DisplayInfo {
            id: next_id,
            name: if name.is_empty() {
                format!("Display {}", next_id + 1)
            } else {
                name
            },
            model_name: None,
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_hz,
            x,
            y,
            is_primary,
            is_virtual,
            scale_percent,
            dpi_scale_percent: scale_percent,
        });
        next_id = next_id.saturating_add(1);
    }

    if displays.is_empty() {
        // In extremely restricted sessions it builds a fallback display descriptor from the primary
        // display's system metrics, so `BitBlt` can still be tried.
        // SAFETY: a read-only query of the primary display's pixel width and height.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if w > 0 && h > 0 {
            let scale_percent = query_gdi_rect_scale_percent(0, 0, w as u32, h as u32);
            displays.push(DisplayInfo {
                id: 0,
                name: "Display 1".to_owned(),
                model_name: None,
                width: w as u32,
                height: h as u32,
                refresh_hz: 60,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: false,
                scale_percent,
                dpi_scale_percent: scale_percent,
            });
        }
    }
    displays
}

/// Combines DXGI (preferring to keep the exact EDID model and DPI scale) with pure GDI to enumerate
/// the currently usable display list.
fn resolve_available_displays() -> Vec<DisplayInfo> {
    if let Ok(dxgi) = enumerate_dxgi_displays()
        && !dxgi.is_empty()
    {
        return dxgi;
    }
    enumerate_gdi_displays()
}

/// Copies a 32bpp BGRA source buffer into the target buffer in one pass, setting each pixel's alpha
/// channel to `0xFF`, removing a second full-frame memory traversal.
fn copy_bgra_opaque_single_pass(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len());
    let (src_px, _) = src[..len].as_chunks::<4>();
    let (dst_px, _) = dst[..len].as_chunks_mut::<4>();
    for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
        *d = [s[0], s[1], s[2], 0xFF];
    }
}

/// Windows native GDI (`BitBlt`) degraded screen capturer.
pub struct WinGdiScreenCapturer {
    pool: FrameBufferPool,
    selected_display: DisplayInfo,
    surface: Option<PersistentDibSurface>,
    last_raw_frame: Vec<u8>,
    last_geometry_check_at: Instant,
}

// SAFETY: `WinGdiScreenCapturer` is held exclusively by a single dedicated capture OS thread, and
// GDI handles are never shared across threads.
unsafe impl Send for WinGdiScreenCapturer {}

impl WinGdiScreenCapturer {
    /// Creates the degraded GDI screen capturer bound to the given display (`None` means the
    /// primary display).
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        let displays = resolve_available_displays();
        let selected_display = match display_id {
            Some(id) => displays
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| AppError::NotFound(format!("GDI display #{id} not found")))?,
            None => displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .cloned()
                .ok_or_else(|| AppError::Media("No usable Windows display detected".to_owned()))?,
        };
        debug!(
            display_id = selected_display.id,
            width = selected_display.width,
            height = selected_display.height,
            "已初始化 Windows GDI 降级屏幕采集器"
        );
        Ok(Self {
            pool,
            selected_display,
            surface: None,
            last_raw_frame: Vec::new(),
            last_geometry_check_at: Instant::now(),
        })
    }

    /// Refreshes the live coordinates and resolution of the currently bound display cheaply,
    /// clearing the old surface and still screen cache automatically when the remote changes
    /// resolution.
    fn refresh_selected_geometry_if_due(&mut self, force: bool) {
        if !force && self.last_geometry_check_at.elapsed() < GDI_GEOMETRY_REFRESH_INTERVAL {
            return;
        }
        self.last_geometry_check_at = Instant::now();
        let updated = query_gdi_device_geometry(&self.selected_display.name).or_else(|| {
            resolve_available_displays()
                .into_iter()
                .find(|d| d.id == self.selected_display.id)
                .map(|d| (d.x, d.y, d.width, d.height))
        });
        if let Some((x, y, width, height)) = updated
            && (self.selected_display.x != x
                || self.selected_display.y != y
                || self.selected_display.width != width
                || self.selected_display.height != height)
        {
            debug!(
                display_id = self.selected_display.id,
                old_w = self.selected_display.width,
                old_h = self.selected_display.height,
                new_w = width,
                new_h = height,
                "GDI 采集器感知到显示器几何变化，自动重建 DIBSection 表面"
            );
            self.selected_display.x = x;
            self.selected_display.y = y;
            self.selected_display.width = width;
            self.selected_display.height = height;
            self.surface = None;
            self.last_raw_frame.clear();
        }
    }

    /// Ensures a persistent DIBSection matching the target size exists, rebuilding it safely when
    /// the size changes.
    fn ensure_surface(
        &mut self,
        screen_dc: HDC,
        width: u32,
        height: u32,
    ) -> Result<&PersistentDibSurface, AppError> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let needs_rebuild = self
            .surface
            .as_ref()
            .is_none_or(|s| s.width != w || s.height != h);
        if needs_rebuild {
            self.surface = None;
            self.surface = Some(PersistentDibSurface::create(screen_dc, w, h)?);
            self.last_raw_frame.clear();
        }
        self.surface.as_ref().ok_or_else(|| {
            AppError::Media("The GDI DIBSection cache is not initialized".to_owned())
        })
    }
}

impl ScreenCapturer for WinGdiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(resolve_available_displays())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let displays = resolve_available_displays();
        let next = displays
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| AppError::NotFound(format!("GDI display #{display_id} not found")))?;
        self.selected_display = next;
        self.surface = None;
        self.last_raw_frame.clear();
        self.last_geometry_check_at = Instant::now();
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        self.refresh_selected_geometry_if_due(false);

        // SAFETY: obtains the whole virtual desktop device context read-only, with `ScreenDcGuard`
        // ensuring it is released.
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }
        let _dc_guard = ScreenDcGuard(screen_dc);

        let src_x = self.selected_display.x;
        let src_y = self.selected_display.y;
        let width = (self.selected_display.width & !1).max(2);
        let height = (self.selected_display.height & !1).max(2);
        let display_id = self.selected_display.id;

        let (mem_dc, bits_ptr, total_bytes, actual_w, actual_h) = {
            let surf = self.ensure_surface(screen_dc, width, height)?;
            (
                surf.mem_dc,
                surf.bits_ptr,
                surf.byte_len(),
                surf.width,
                surf.height,
            )
        };

        // SAFETY: `screen_dc` and `mem_dc` are both valid, and the DIBSection size matches the
        // copied size exactly.
        let blt_ok = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                actual_w as i32,
                actual_h as i32,
                Some(screen_dc),
                src_x,
                src_y,
                SRCCOPY,
            )
            .is_ok()
        };
        if !blt_ok {
            self.refresh_selected_geometry_if_due(true);
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }

        // SAFETY: `bits_ptr` points at `total_bytes` of valid 32bpp top-down DIB pixels, alive
        // until `self.surface` is released.
        let src_slice = unsafe { std::slice::from_raw_parts(bits_ptr, total_bytes) };
        if self.last_raw_frame.len() == total_bytes && self.last_raw_frame.as_slice() == src_slice {
            let sleep_ms = u64::from(timeout_ms).clamp(
                GDI_UNCHANGED_POLL_MIN_SLEEP.as_millis() as u64,
                GDI_UNCHANGED_POLL_MAX_SLEEP.as_millis() as u64,
            );
            thread::sleep(Duration::from_millis(sleep_ms));
            return Ok(CaptureOutcome::Unchanged);
        }

        if self.last_raw_frame.len() != total_bytes {
            self.last_raw_frame.resize(total_bytes, 0);
        }
        self.last_raw_frame.copy_from_slice(src_slice);

        let mut pooled = self.pool.acquire_sized(total_bytes);
        copy_bgra_opaque_single_pass(src_slice, &mut pooled.as_vec_mut()[..total_bytes]);

        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id,
            width: actual_w,
            height: actual_h,
            stride: actual_w.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data: pooled.into_vec(),
            cursor: None,
        }))
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("GDI")
    }

    /// GDI provides no reliable separate cursor shape and hotspot, so it always honestly reports
    /// `Excluded`.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// Every request converges to the `Excluded` that GDI actually has, without claiming a false
    /// Separate capability.
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(CursorCaptureMode::Excluded)
    }
}
