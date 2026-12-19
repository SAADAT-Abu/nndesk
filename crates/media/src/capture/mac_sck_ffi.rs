//! macOS ScreenCaptureKit C ABI 桥接声明、多显示器物理/逻辑枚举与全局防窥排除窗口控制子模块（`mac_sck` 私有子模块）。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DisplayInfo},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth};

use crate::{
    capture::display_identity::{is_mac_virtual_display, mac_display_name},
    codec::{
        mac_vt_ffi::{
            K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444V,
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, SendCvPixelBuffer,
        },
        mac_vt_policy::resolve_downscale_dimensions,
    },
};

const MAX_MAC_DISPLAYS: usize = 32;
const DISPLAY_NAME_CAP: usize = 128;
/// 原生配置已提交但结果不确定：必须隔离采样并显式恢复，不能按普通超时重试。
pub(super) const SCK_CURSOR_CONFIG_INDETERMINATE: i32 = -5;

/// macOS 零拷贝采集帧：直接持有 `+1` 引用计数的 `IOSurface` `CVPixelBufferRef` 与对齐后的光标坐标。
#[derive(Clone)]
pub struct MacZeroCopyFrame {
    pub pixel_buffer: SendCvPixelBuffer,
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub pixel_format_fourcc: u32,
    pub capture_timestamp_us: u64,
    pub filter_epoch: u64,
    pub cursor: Option<CursorInfo>,
}

/// macOS 零拷贝采集结果枚举（与 `CaptureOutcome` / `GpuCaptureOutcome` 对称）。
pub enum MacZeroCopyOutcome {
    Frame(MacZeroCopyFrame),
    Unchanged,
    AccessLost,
}

/// 按协商色度与位深推导 ScreenCaptureKit 零拷贝首选像素格式 FourCC。
pub(super) const fn select_sck_pixel_format(chroma: ChromaSubsampling, depth: ColorDepth) -> u32 {
    if matches!(depth, ColorDepth::Bit10) {
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
    } else if matches!(chroma, ChromaSubsampling::Yuv444) {
        K_CV_PIXEL_FORMAT_TYPE_444V
    } else {
        K_CV_PIXEL_FORMAT_TYPE_420V
    }
}

/// 与 `mac_sck_bridge_common.h` 中 `NNDeskMacDisplayInfo` 精确对齐的 C ABI 显示器结构体。
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NativeMacDisplayInfo {
    pub cg_display_id: u32,
    /// 驱动厂商号：由 C 侧 `CGDisplayVendorNumber` 填入，供采集层精确识别自有虚拟屏。
    pub vendor_id: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub refresh_hz: u16,
    pub scale_percent: u16,
    pub is_primary: u8,
    pub is_virtual: u8,
    pub name: [c_char; DISPLAY_NAME_CAP],
}

impl Default for NativeMacDisplayInfo {
    fn default() -> Self {
        Self {
            cg_display_id: 0,
            vendor_id: 0,
            pixel_width: 0,
            pixel_height: 0,
            logical_x: 0,
            logical_y: 0,
            logical_width: 0,
            logical_height: 0,
            refresh_hz: 60,
            scale_percent: 100,
            is_primary: 0,
            is_virtual: 0,
            name: [0; DISPLAY_NAME_CAP],
        }
    }
}

/// 与 `mac_sck_bridge_common.h` 中 `NNDeskSckFrameResult` 字节对齐的单帧零拷贝交付结果。
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NativeSckFrameResult {
    pub pixel_buffer: *mut c_void,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub pixel_format: u32,
    pub display_hz: u16,
    pub cursor_visible: u8,
    pub reserved: u8,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub capture_timestamp_us: u64,
    pub filter_epoch: u64,
}

impl Default for NativeSckFrameResult {
    fn default() -> Self {
        Self {
            pixel_buffer: ptr::null_mut(),
            width: 0,
            height: 0,
            source_width: 0,
            source_height: 0,
            pixel_format: 0,
            display_hz: 60,
            cursor_visible: 1,
            reserved: 0,
            cursor_x: 0,
            cursor_y: 0,
            capture_timestamp_us: 0,
            filter_epoch: 0,
        }
    }
}

unsafe extern "C" {
    pub(super) fn nndesk_sck_is_available() -> bool;
    pub(super) fn nndesk_sck_enumerate_displays(
        out_displays: *mut NativeMacDisplayInfo,
        max_count: u32,
    ) -> u32;
    pub(super) fn nndesk_sck_create(
        cg_display_id: u32,
        target_width: u32,
        target_height: u32,
        fps: i32,
        pixel_format_fourcc: u32,
        shows_cursor: i32,
    ) -> *mut c_void;
    pub(super) fn nndesk_sck_set_shows_cursor(handle: *mut c_void, shows_cursor: i32) -> i32;
    pub(super) fn nndesk_sck_recover_cursor(handle: *mut c_void);
    pub(super) fn nndesk_sck_cursor_config_indeterminate(handle: *mut c_void) -> bool;
    pub(super) fn nndesk_sck_cursor_config_shows_cursor(handle: *mut c_void) -> bool;
    pub(super) fn nndesk_sck_cursor_config_epoch(handle: *mut c_void) -> u64;
    pub(super) fn nndesk_sck_start(handle: *mut c_void) -> i32;
    pub(super) fn nndesk_sck_update_config(
        handle: *mut c_void,
        width: u32,
        height: u32,
        fps: i32,
    ) -> i32;
    pub(super) fn nndesk_sck_set_excluded_windows(
        handle: *mut c_void,
        window_ids: *const u32,
        count: u32,
    ) -> u64;
    pub(super) fn nndesk_sck_set_global_excluded_windows(window_ids: *const u32, count: u32)
    -> u64;
    pub(super) fn nndesk_sck_get_active_filter_epoch(handle: *mut c_void) -> u64;
    pub(super) fn nndesk_sck_copy_latest_frame(
        handle: *mut c_void,
        timeout_ms: u32,
        out_result: *mut NativeSckFrameResult,
    ) -> i32;
    pub(super) fn nndesk_sck_destroy(handle: *mut c_void);
}

/// 内部显示器绑定：保存对外 `DisplayInfo` 与底层 `CGDirectDisplayID`。
#[derive(Clone, Debug)]
pub(super) struct MacDisplayBinding {
    pub info: DisplayInfo,
    pub cg_display_id: u32,
}

/// 检测当前 macOS 运行环境是否支持 ScreenCaptureKit（macOS 12.3+）。
pub fn is_sck_available() -> bool {
    // SAFETY: 纯版本只读查询。
    unsafe { nndesk_sck_is_available() }
}

/// 枚举当前 macOS 主机所有活跃显示器（`width`/`height` 为物理像素分辨率，`x`/`y` 为逻辑点原点）。
pub fn enumerate_macos_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_mac_display_bindings()
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// 全局设置所有活跃及未来新建 ScreenCaptureKit 采集流需排除的防窥窗 `CGWindowID` 列表，
/// 同步等待底层 `SCContentFilter` 生效并清空旧缓存帧后返回单调确认代数 `filter_epoch`。
pub fn set_global_excluded_windows(window_ids: &[u32]) -> Result<u64, AppError> {
    let ptr = if window_ids.is_empty() {
        ptr::null()
    } else {
        window_ids.as_ptr()
    };
    // SAFETY: `ptr` 与 `window_ids.len()` 边界匹配，C 侧立即拷贝数组。
    let epoch = unsafe { nndesk_sck_set_global_excluded_windows(ptr, window_ids.len() as u32) };
    if epoch == 0 {
        return Err(AppError::Media(
            "更新 macOS ScreenCaptureKit 全局防窥排除窗口过滤器失败".to_owned(),
        ));
    }
    Ok(epoch)
}

/// 在底层非空或空 `SCStream` 桥接句柄上应用防窥排除窗口列表并返回单调 `filter_epoch`。
pub(super) fn apply_handle_excluded_windows(
    handle: *mut c_void,
    window_ids: &[u32],
) -> Result<u64, AppError> {
    if handle.is_null() {
        return set_global_excluded_windows(window_ids);
    }
    let ptr = if window_ids.is_empty() {
        ptr::null()
    } else {
        window_ids.as_ptr()
    };
    // SAFETY: `handle` 由采集器独占持有且切片指针在调用期间有效。
    let epoch = unsafe { nndesk_sck_set_excluded_windows(handle, ptr, window_ids.len() as u32) };
    if epoch == 0 {
        return Err(AppError::Media(
            "更新 SCK 防窥排除窗口过滤器失败".to_owned(),
        ));
    }
    Ok(epoch)
}

/// 读取全局最新确认生效的防窥排除窗口代数 `filter_epoch`。
pub fn global_active_filter_epoch() -> u64 {
    // SAFETY: 传入空句柄时桥接层读取全局互斥保护的生效代数。
    unsafe { nndesk_sck_get_active_filter_epoch(ptr::null_mut()) }
}

/// 将底层 `nndesk_sck_start` 返回码映射为领域 `AppError`（区分 TCC `-3801` 权限拒绝与媒体流异常）。
pub(super) fn map_sck_start_error(start_rc: i32, cg_display_id: u32) -> AppError {
    match start_rc {
        -2 => AppError::PermissionDenied(
            "macOS 屏幕录制权限被拒绝（SCStreamErrorUserDeclined），请在「系统设置 -> 隐私与安全性 -> 屏幕录制」授权 nnDesk".to_owned(),
        ),
        -3 => AppError::Media(format!(
            "启动 ScreenCaptureKit 采集流超时（cg_display_id={cg_display_id}）"
        )),
        -1 => AppError::Media(format!(
            "ScreenCaptureKit 未找到目标显示器（cg_display_id={cg_display_id}）"
        )),
        other => AppError::Media(format!(
            "启动 ScreenCaptureKit 采集流失败（rc={other}, cg_display_id={cg_display_id}）"
        )),
    }
}

/// 将光标配置请求的原生返回码保留为结构化错误，避免 1500ms 超时被误报为通用媒体失败。
pub(super) fn map_sck_cursor_error(rc: i32) -> AppError {
    match rc {
        -2 | -3801 => {
            AppError::PermissionDenied(format!("macOS 屏幕录制权限拒绝更新光标合成形态（rc={rc}）"))
        }
        SCK_CURSOR_CONFIG_INDETERMINATE => AppError::InvalidState(
            "ScreenCaptureKit 光标配置结果不确定，采样已隔离并等待显式恢复".to_owned(),
        ),
        -3 => AppError::Timeout("更新 ScreenCaptureKit 光标合成形态超时（1500ms）".to_owned()),
        -4 => AppError::InvalidState(
            "ScreenCaptureKit 光标配置没有活动流，或请求已被更新的配置取代".to_owned(),
        ),
        other => AppError::Media(format!(
            "更新 ScreenCaptureKit 光标合成形态失败（rc={other}）"
        )),
    }
}

/// 对照当前选中显示器的实时物理像素宽高解析等比缩小尺寸（上限覆盖源尺寸时返回 `None` 保持原生 1:1 动态跟随）。
pub(super) fn resolve_desired_for_display(
    selected_cg_display_id: u32,
    selected_display_id: u16,
    limit: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let (lw, lh) = limit?;
    let bindings = collect_mac_display_bindings();
    let active = bindings
        .iter()
        .find(|e| selected_cg_display_id != 0 && e.cg_display_id == selected_cg_display_id)
        .or_else(|| bindings.iter().find(|e| e.info.id == selected_display_id));
    match active {
        Some(d) => resolve_downscale_dimensions(d.info.width, d.info.height, lw, lh),
        None if lw >= 2 && lh >= 2 => Some((lw & !1, lh & !1)),
        None => None,
    }
}

/// 按显式 `display_id` 或主显示器优先级从绑定列表中选择初始采集显示器。
pub(super) fn select_initial_display(
    bindings: &[MacDisplayBinding],
    display_id: Option<u16>,
) -> Result<&MacDisplayBinding, AppError> {
    match display_id {
        Some(id) => bindings
            .iter()
            .find(|entry| entry.info.id == id)
            .ok_or_else(|| AppError::Media(format!("未找到指定的 macOS 显示器 id={id}"))),
        None => Ok(bindings
            .iter()
            .find(|entry| entry.info.is_primary)
            .unwrap_or(&bindings[0])),
    }
}

/// 在流中断自动恢复时按 `cg_display_id -> display_id -> primary -> first` 顺序定位目标显示器。
pub(super) fn select_recovery_display(
    bindings: &[MacDisplayBinding],
    cg_display_id: u32,
    display_id: u16,
) -> Option<&MacDisplayBinding> {
    bindings
        .iter()
        .find(|e| e.cg_display_id == cg_display_id)
        .or_else(|| bindings.iter().find(|e| e.info.id == display_id))
        .or_else(|| bindings.iter().find(|e| e.info.is_primary))
        .or_else(|| bindings.first())
}

/// 枚举并构建 `display_id -> CGDirectDisplayID` 稳定映射表。
pub(super) fn collect_mac_display_bindings() -> Vec<MacDisplayBinding> {
    let mut raw = [NativeMacDisplayInfo::default(); MAX_MAC_DISPLAYS];
    // SAFETY: 缓冲区容量与 `MAX_MAC_DISPLAYS` 一致。
    let count = unsafe { nndesk_sck_enumerate_displays(raw.as_mut_ptr(), MAX_MAC_DISPLAYS as u32) };
    let usable = (count as usize).min(MAX_MAC_DISPLAYS);
    let mut bindings = Vec::with_capacity(usable);

    for (idx, item) in raw.iter().take(usable).enumerate() {
        // SAFETY: 桥接层保证 `item.name` 以 `\0` 结尾。
        let name = unsafe { CStr::from_ptr(item.name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let system_name = if name.is_empty() {
            format!("macOS Display {}", idx + 1)
        } else {
            name
        };
        // 虚拟屏只按驱动厂商号判定，名称改用真实 `CGDirectDisplayID` 与驱动句柄令牌对齐；
        // 物理屏（含普通外接屏）保持原系统名称与物理身份，普通屏呈现不变。
        let is_virtual = is_mac_virtual_display(item.vendor_id) || item.is_virtual != 0;
        let display_name = mac_display_name(item.cg_display_id, is_virtual, &system_name);
        let model_name = crate::capture::normalize_monitor_model_name(&display_name);
        let scale_percent = item.scale_percent.max(100);
        bindings.push(MacDisplayBinding {
            info: DisplayInfo {
                id: idx as u16,
                name: display_name,
                model_name,
                width: item.pixel_width.max(1),
                height: item.pixel_height.max(1),
                refresh_hz: item.refresh_hz.max(1),
                x: item.logical_x,
                y: item.logical_y,
                is_primary: item.is_primary != 0,
                is_virtual,
                scale_percent,
                dpi_scale_percent: scale_percent,
            },
            cg_display_id: item.cg_display_id,
        });
    }
    bindings
}
