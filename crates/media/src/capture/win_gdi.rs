//! Windows 原生 GDI (`BitBlt` + 持久化 `CreateDIBSection`) 屏幕采集降级后端与多屏枚举器：
//! 当宿主机处于 RDP 会话、虚拟机、基础显示驱动或双显卡跨 LUID 导致 DXGI Desktop Duplication
//! 不可用（`0x887A0004`）时，透明接管桌面采集，确保远控稳定低延迟出画。
//!
//! 设计原因与约束：
//! - **持久化 DIBSection 零重复分配**：同尺寸复用内存 DC 与 32bpp 顶向下 DIBSection，消除每帧 GDI 对象抖动；
//! - **零碰撞向量化静屏去重**：通过持久化 `last_raw_frame` 直接执行 SIMD 加速 `memcmp` 精确比对，
//!   既消除串行哈希开销又 100% 检出 1px 细微变化，静止时返回 `CaptureOutcome::Unchanged` 复用保活节能；
//! - **单遍 Alpha 归一化复制**：画面变化时单遍按 32-bit 像素置 `alpha = 0xFF` 写入池化帧缓冲，避免二次全帧扫描；
//! - **动态分辨率热感知**：定期轻量刷新当前显示器的真实坐标与宽高，远端改分辨率时自动重建表面并无缝联动编码器；
//! - **不加 `CAPTUREBLT`**：避免 Windows 经典 GDI `CAPTUREBLT` 导致本机硬件鼠标闪烁（DWM 桌面已合成常规窗口）。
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

/// 静止帧无变化时的最小休眠让出间隔，避免 GDI 轮询空转占用 CPU。
const GDI_UNCHANGED_POLL_MIN_SLEEP: Duration = Duration::from_millis(8);
/// 静止帧轮询最大等待上限，确保指令与光标变化及时响应。
const GDI_UNCHANGED_POLL_MAX_SLEEP: Duration = Duration::from_millis(16);
/// 周期性校验目标显示器分辨率与坐标变化的时间间隔（微秒级只读查询，兼顾实时性与零开销）。
const GDI_GEOMETRY_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// 持久化 32bpp 顶向下 DIBSection 表面：在分辨率未变时零重复分配 GDI 句柄，退出时 RAII 精确释放。
struct PersistentDibSurface {
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl PersistentDibSurface {
    /// 创建匹配给定偶数宽高（至少 2×2）的兼容内存 DC 与 32bpp 顶向下 DIBSection。
    fn create(screen_dc: HDC, width: u32, height: u32) -> Result<Self, AppError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        // SAFETY: 使用已验证有效的 `screen_dc` 创建兼容内存 DC 与顶向下 32bpp DIBSection，失败路径严格成对清理。
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                return Err(AppError::Media(
                    "GDI CreateCompatibleDC 创建内存上下文失败".to_owned(),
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
                        "GDI CreateDIBSection 返回空位图".to_owned(),
                    ));
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(format!("GDI CreateDIBSection 失败：{err}")));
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

    /// 返回当前 DIBSection 像素缓冲区总字节数（`width * height * 4`）。
    fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

impl Drop for PersistentDibSurface {
    fn drop(&mut self) {
        // SAFETY: 按 GDI 句柄依赖逆序先恢复旧位图对象，再销毁 DIB 与内存 DC。
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// 屏幕 DC RAII 释放守卫，保证任意分支退出均调用 `ReleaseDC(None, dc)`。
struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `GetDC(None)` 获取的桌面设备上下文。
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

/// 通过 `MonitorFromRect` + `GetDpiForMonitor` 读取给定显示器矩形的实际有效 DPI 缩放百分比。
fn query_gdi_rect_scale_percent(x: i32, y: i32, width: u32, height: u32) -> u16 {
    let rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width as i32),
        bottom: y.saturating_add(height as i32),
    };
    // SAFETY: 只读查询覆盖指定桌面矩形的监视器句柄与有效 DPI。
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

/// 按 GDI 设备名（如 `\\.\DISPLAY1`）轻量查询该显示器当前实时 `(x, y, width, height)`，失败返回 `None`。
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
    // SAFETY: `wide` 以 NUL 结尾且 `mode.dmSize` 已初始化。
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
    // SAFETY: `EnumDisplaySettingsExW` 成功后 `Anonymous2.dmPosition` 为有效坐标字段。
    let (x, y) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmPosition.x,
            mode.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    Some((x, y, mode.dmPelsWidth, mode.dmPelsHeight))
}

/// 通过纯 Win32 GDI (`EnumDisplayDevicesW` + `EnumDisplaySettingsExW`) 枚举当前所有附着桌面的显示器。
///
/// 设计原因：当宿主机无 DXGI 活跃输出（如部分 RDP/纯基础显示驱动/无 GPU 虚拟机）时，
/// 仍能准确获取多屏坐标、物理分辨率、刷新率与 DPI 缩放比，兜底 `CaptureFactory::enumerate_displays()`。
pub fn enumerate_gdi_displays() -> Vec<DisplayInfo> {
    const MAX_GDI_DEVICES: u32 = 64;
    let mut displays = Vec::new();
    let mut next_id = 0u16;

    for dev_idx in 0..MAX_GDI_DEVICES {
        let mut dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dev.cb` 已按结构体大小精确初始化，只读枚举系统显示设备。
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
        // SAFETY: `dev.DeviceName` 以 NUL 结尾，`mode.dmSize` 已初始化。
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
        // SAFETY: `DEVMODEW` 匿名联合体在 `EnumDisplaySettingsExW` 成功后 `Anonymous2.dmPosition` 有效。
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
                format!("显示屏 {}", next_id + 1)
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
        // 极端受限会话下用主屏系统度量构造兜底显示器描述符，保证仍可尝试 `BitBlt`。
        // SAFETY: 只读查询主显示器像素宽高。
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if w > 0 && h > 0 {
            let scale_percent = query_gdi_rect_scale_percent(0, 0, w as u32, h as u32);
            displays.push(DisplayInfo {
                id: 0,
                name: "显示屏 1".to_owned(),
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

/// 结合 DXGI（优先保留精确 EDID 型号与 DPI 缩放）与纯 GDI 枚举当前可用显示器列表。
fn resolve_available_displays() -> Vec<DisplayInfo> {
    if let Ok(dxgi) = enumerate_dxgi_displays()
        && !dxgi.is_empty()
    {
        return dxgi;
    }
    enumerate_gdi_displays()
}

/// 单遍将 32bpp BGRA 源缓冲拷贝至目标缓冲并将每像素 Alpha 通道统一置为 `0xFF`，消除二次全帧内存遍历。
fn copy_bgra_opaque_single_pass(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len());
    let (src_px, _) = src[..len].as_chunks::<4>();
    let (dst_px, _) = dst[..len].as_chunks_mut::<4>();
    for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
        *d = [s[0], s[1], s[2], 0xFF];
    }
}

/// Windows 原生 GDI (`BitBlt`) 降级屏幕采集器。
pub struct WinGdiScreenCapturer {
    pool: FrameBufferPool,
    selected_display: DisplayInfo,
    surface: Option<PersistentDibSurface>,
    last_raw_frame: Vec<u8>,
    last_geometry_check_at: Instant,
}

// SAFETY: `WinGdiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，不在多线程间共享 GDI 句柄。
unsafe impl Send for WinGdiScreenCapturer {}

impl WinGdiScreenCapturer {
    /// 创建并绑定指定显示器（`None` 表示主显示器）的 GDI 降级屏幕采集器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        let displays = resolve_available_displays();
        let selected_display = match display_id {
            Some(id) => displays
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{id}")))?,
            None => displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .cloned()
                .ok_or_else(|| AppError::Media("未检测到任何可用的 Windows 显示器".to_owned()))?,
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

    /// 轻量刷新当前绑定显示器的实时坐标与分辨率，远端改分辨率时自动清理旧表面与静屏缓存。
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

    /// 确保已存在匹配目标尺寸的持久化 DIBSection，尺寸变化时安全重建。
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
        self.surface
            .as_ref()
            .ok_or_else(|| AppError::Media("GDI DIBSection 缓存未初始化".to_owned()))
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
            .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{display_id}")))?;
        self.selected_display = next;
        self.surface = None;
        self.last_raw_frame.clear();
        self.last_geometry_check_at = Instant::now();
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        self.refresh_selected_geometry_if_due(false);

        // SAFETY: 只读获取整个虚拟桌面设备上下文，并由 `ScreenDcGuard` 确保释放。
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

        // SAFETY: `screen_dc` 与 `mem_dc` 均有效且 DIBSection 尺寸与拷入尺寸完全一致。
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

        // SAFETY: `bits_ptr` 指向 `total_bytes` 有效 32bpp 顶向下 DIB 像素，存活至 `self.surface` 释放。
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

    /// GDI 不提供可靠的独立光标形状与热点，始终诚实报告 `Excluded`。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// 所有请求都收敛到 GDI 实际具备的 `Excluded`，不产生虚假的 Separate 能力。
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(CursorCaptureMode::Excluded)
    }
}
