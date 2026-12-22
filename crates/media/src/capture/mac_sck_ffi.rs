//! macOS ScreenCaptureKit C ABI bridge declarations, multi-display physical/logical enumeration and
//! global privacy exclusion window control submodule (a private submodule of `mac_sck`).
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
/// The native config was committed but the result is indeterminate: sampling must be isolated and
/// recovered explicitly, not retried like an ordinary timeout.
pub(super) const SCK_CURSOR_CONFIG_INDETERMINATE: i32 = -5;

/// macOS zero-copy capture frame: directly holds a `+1` retained `IOSurface` `CVPixelBufferRef` and
/// the aligned cursor coordinates.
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

/// macOS zero-copy capture result enum (symmetric with `CaptureOutcome` / `GpuCaptureOutcome`).
pub enum MacZeroCopyOutcome {
    Frame(MacZeroCopyFrame),
    Unchanged,
    AccessLost,
}

/// Derives the preferred ScreenCaptureKit zero-copy pixel format FourCC from the negotiated chroma
/// and bit depth.
pub(super) const fn select_sck_pixel_format(chroma: ChromaSubsampling, depth: ColorDepth) -> u32 {
    if matches!(depth, ColorDepth::Bit10) {
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
    } else if matches!(chroma, ChromaSubsampling::Yuv444) {
        K_CV_PIXEL_FORMAT_TYPE_444V
    } else {
        K_CV_PIXEL_FORMAT_TYPE_420V
    }
}

/// C ABI display struct aligned exactly with `NNDeskMacDisplayInfo` in `mac_sck_bridge_common.h`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NativeMacDisplayInfo {
    pub cg_display_id: u32,
    /// Driver vendor number: filled in by the C side from `CGDisplayVendorNumber`, letting the
    /// capture layer precisely recognize its own virtual displays.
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

/// Single frame zero-copy delivery result byte-aligned with `NNDeskSckFrameResult` in
/// `mac_sck_bridge_common.h`.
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

/// Internal display binding: stores the public `DisplayInfo` and the underlying
/// `CGDirectDisplayID`.
#[derive(Clone, Debug)]
pub(super) struct MacDisplayBinding {
    pub info: DisplayInfo,
    pub cg_display_id: u32,
}

/// Detects whether the current macOS runtime supports ScreenCaptureKit (macOS 12.3+).
pub fn is_sck_available() -> bool {
    // SAFETY: a pure read-only version query.
    unsafe { nndesk_sck_is_available() }
}

/// Enumerates every active display on the current macOS host (`width`/`height` are physical pixel
/// resolution, `x`/`y` the logical point origin).
pub fn enumerate_macos_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_mac_display_bindings()
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// Globally sets the list of privacy curtain `CGWindowID`s that every active and future
/// ScreenCaptureKit capture stream must exclude,
/// waiting synchronously for the underlying `SCContentFilter` to take effect and old cached frames
/// to be cleared, then returning the monotonic confirmation generation `filter_epoch`.
pub fn set_global_excluded_windows(window_ids: &[u32]) -> Result<u64, AppError> {
    let ptr = if window_ids.is_empty() {
        ptr::null()
    } else {
        window_ids.as_ptr()
    };
    // SAFETY: `ptr` matches the bounds of `window_ids.len()`, and the C side copies the array
    // immediately.
    let epoch = unsafe { nndesk_sck_set_global_excluded_windows(ptr, window_ids.len() as u32) };
    if epoch == 0 {
        return Err(AppError::Media(
            "Failed to update the macOS ScreenCaptureKit global privacy exclusion window filter"
                .to_owned(),
        ));
    }
    Ok(epoch)
}

/// Applies the privacy exclusion window list on an underlying non-null or null `SCStream` bridge
/// handle and returns the monotonic `filter_epoch`.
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
    // SAFETY: `handle` is held exclusively by the capturer, and the slice pointer is valid during
    // the call.
    let epoch = unsafe { nndesk_sck_set_excluded_windows(handle, ptr, window_ids.len() as u32) };
    if epoch == 0 {
        return Err(AppError::Media(
            "Failed to update the SCK privacy exclusion window filter".to_owned(),
        ));
    }
    Ok(epoch)
}

/// Reads the global latest confirmed privacy exclusion window generation `filter_epoch`.
pub fn global_active_filter_epoch() -> u64 {
    // SAFETY: when a null handle is passed the bridge layer reads the effective generation
    // protected by the global mutex.
    unsafe { nndesk_sck_get_active_filter_epoch(ptr::null_mut()) }
}

/// Maps the underlying `nndesk_sck_start` return code to a domain `AppError` (telling a TCC `-3801`
/// permission denial from media stream failures).
pub(super) fn map_sck_start_error(start_rc: i32, cg_display_id: u32) -> AppError {
    match start_rc {
        -2 => AppError::PermissionDenied(
            "The macOS screen recording permission was denied (SCStreamErrorUserDeclined). Grant nnDesk access in “System Settings -> Privacy & Security -> Screen Recording”".to_owned(),
        ),
        -3 => AppError::Media(format!(
            "Starting the ScreenCaptureKit capture stream timed out (cg_display_id={cg_display_id})"
        )),
        -1 => AppError::Media(format!(
            "ScreenCaptureKit did not find the target display (cg_display_id={cg_display_id})"
        )),
        other => AppError::Media(format!(
            "Failed to start the ScreenCaptureKit capture stream (rc={other}, cg_display_id={cg_display_id})"
        )),
    }
}

/// Keeps the native return code of a cursor config request as a structured error, so a 1500ms
/// timeout is not misreported as a generic media failure.
pub(super) fn map_sck_cursor_error(rc: i32) -> AppError {
    match rc {
        -2 | -3801 => {
            AppError::PermissionDenied(format!("The macOS screen recording permission refused updating the cursor composition mode (rc={rc})"))
        }
        SCK_CURSOR_CONFIG_INDETERMINATE => AppError::InvalidState(
            "The ScreenCaptureKit cursor config result is uncertain; sampling is isolated and waiting for an explicit recovery".to_owned(),
        ),
        -3 => AppError::Timeout("Updating the ScreenCaptureKit cursor composition mode timed out (1500ms)".to_owned()),
        -4 => AppError::InvalidState(
            "The ScreenCaptureKit cursor config has no active stream, or the request was superseded by a newer config".to_owned(),
        ),
        other => AppError::Media(format!(
            "Failed to update the ScreenCaptureKit cursor composition mode (rc={other})"
        )),
    }
}

/// Resolves the proportional downscale size against the currently selected display's live physical
/// pixel size (returns `None` when the cap covers the source size, keeping native 1:1 dynamic
/// following).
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

/// Chooses the initial capture display from the binding list by explicit `display_id` or primary
/// display priority.
pub(super) fn select_initial_display(
    bindings: &[MacDisplayBinding],
    display_id: Option<u16>,
) -> Result<&MacDisplayBinding, AppError> {
    match display_id {
        Some(id) => bindings
            .iter()
            .find(|entry| entry.info.id == id)
            .ok_or_else(|| {
                AppError::Media(format!("The specified macOS display id={id} was not found"))
            }),
        None => Ok(bindings
            .iter()
            .find(|entry| entry.info.is_primary)
            .unwrap_or(&bindings[0])),
    }
}

/// Locates the target display in the order `cg_display_id -> display_id -> primary -> first` during
/// automatic recovery from a stream interruption.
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

/// Enumerates and builds the stable `display_id -> CGDirectDisplayID` mapping table.
pub(super) fn collect_mac_display_bindings() -> Vec<MacDisplayBinding> {
    let mut raw = [NativeMacDisplayInfo::default(); MAX_MAC_DISPLAYS];
    // SAFETY: the buffer capacity matches `MAX_MAC_DISPLAYS`.
    let count = unsafe { nndesk_sck_enumerate_displays(raw.as_mut_ptr(), MAX_MAC_DISPLAYS as u32) };
    let usable = (count as usize).min(MAX_MAC_DISPLAYS);
    let mut bindings = Vec::with_capacity(usable);

    for (idx, item) in raw.iter().take(usable).enumerate() {
        // SAFETY: the bridge layer guarantees `item.name` ends with `\0`.
        let name = unsafe { CStr::from_ptr(item.name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let system_name = if name.is_empty() {
            format!("macOS Display {}", idx + 1)
        } else {
            name
        };
        // Virtual displays are judged only by the driver vendor number, and their names use the
        // real `CGDirectDisplayID` to align with the driver handle token;
        // physical displays (including ordinary external displays) keep the original system name
        // and physical identity, so ordinary displays look the same.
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
