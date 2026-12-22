//! Linux X11 native screen and hardware cursor capturer (based on pure Rust `x11rb`: XRandR +
//! XShm + XFixes).
//!
//! Key engineering pitfall avoidance:
//! - the XShm shared memory segment calls `shmctl(IPC_RMID)` immediately after `shmat` +
//!   `shm::attach().check()` succeed,
//!   so kernel reference counting guarantees the SysV SHM segment does not leak even if the process
//!   exits abnormally;
//! - the `Vec<u32>` ARGB pixels of `XFixesGetCursorImage` are decoded natively through the `x11rb`
//!   wire protocol, fully immune to
//!   the 64-bit Xlib `c_long` pixel width trap;
//! - static frame comparison combined with `CursorStateTracker` delta dedup returns
//!   `CaptureOutcome::Unchanged` when nothing changed, saving power at 0fps.
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use nndesk_protocol::CursorShapeUpdate;
use tracing::{debug, info, warn};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{self, ConnectionExt as RandrConnectionExt},
        shm::{self, ConnectionExt as ShmConnectionExt},
        xfixes::{self, ConnectionExt as XfixesConnectionExt},
        xproto::{ConnectionExt as XprotoConnectionExt, ImageFormat, Window},
    },
    rust_connection::RustConnection,
};

use crate::{
    capture::cursor::{compute_cursor_shape_id, merge_cursor_info_updates},
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
};

/// Enumerates every connected physical/virtual display of the current X11 session (based on XRandR
/// 1.3+, falling back to the root window size without outputs).
pub fn enumerate_x11_displays() -> Result<Vec<DisplayInfo>, AppError> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|err| {
        AppError::Media(format!(
            "Failed to connect to the X11 display server: {err}"
        ))
    })?;
    enumerate_displays_on_connection(&conn, screen_num)
}

/// Enumerates the full active XRandR display topology on an established `x11rb` connection.
fn enumerate_displays_on_connection(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Vec<DisplayInfo>, AppError> {
    let screen =
        conn.setup().roots.get(screen_num).ok_or_else(|| {
            AppError::Media(format!("X11 screen index {screen_num} does not exist"))
        })?;
    let root = screen.root;

    let mut displays = Vec::new();
    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.output)
        .unwrap_or(0);

    let resources_opt = conn
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|r| (r.config_timestamp, r.outputs, r.modes))
        .or_else(|| {
            conn.randr_get_screen_resources(root)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|r| (r.config_timestamp, r.outputs, r.modes))
        });

    if let Some((config_timestamp, outputs, modes)) = resources_opt {
        for (idx, &output) in outputs.iter().enumerate() {
            let Ok(out_cookie) = conn.randr_get_output_info(output, config_timestamp) else {
                continue;
            };
            let Ok(out_info) = out_cookie.reply() else {
                continue;
            };
            if out_info.connection != randr::Connection::CONNECTED || out_info.crtc == 0 {
                continue;
            }
            let Ok(crtc_cookie) = conn.randr_get_crtc_info(out_info.crtc, config_timestamp) else {
                continue;
            };
            let Ok(crtc_info) = crtc_cookie.reply() else {
                continue;
            };
            if crtc_info.width == 0 || crtc_info.height == 0 {
                continue;
            }

            let refresh_hz = modes
                .iter()
                .find(|m| m.id == crtc_info.mode)
                .map_or(60, compute_mode_refresh_hz);
            let name = String::from_utf8_lossy(&out_info.name).trim().to_owned();
            let display_name = if name.is_empty() {
                format!("X11-Display-{}", idx + 1)
            } else {
                name
            };

            let model_name = crate::capture::normalize_monitor_model_name(&display_name);
            displays.push(DisplayInfo {
                id: u16::try_from(displays.len()).unwrap_or(u16::MAX),
                name: display_name,
                model_name,
                width: u32::from(crtc_info.width),
                height: u32::from(crtc_info.height),
                refresh_hz,
                x: i32::from(crtc_info.x),
                y: i32::from(crtc_info.y),
                is_primary: output == primary_output,
                is_virtual: false,
                scale_percent: 100,
                dpi_scale_percent: 100,
            });
        }
    }

    if displays.is_empty() {
        displays.push(DisplayInfo {
            id: 0,
            name: format!("X11-Screen-{screen_num}"),
            model_name: None,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        });
    } else if !displays.iter().any(|d| d.is_primary) {
        displays[0].is_primary = true;
    }

    Ok(displays)
}

/// Computes the display refresh rate (Hz) from the XRandR `ModeInfo` pixel clock and total scan
/// period.
fn compute_mode_refresh_hz(mode: &randr::ModeInfo) -> u16 {
    let denom = u64::from(mode.htotal).saturating_mul(u64::from(mode.vtotal));
    if denom == 0 || mode.dot_clock == 0 {
        return 60;
    }
    let hz = ((u64::from(mode.dot_clock) + (denom / 2)) / denom).clamp(24, 360);
    hz as u16
}

/// RAII handle of an XShm shared memory segment: marked `IPC_RMID` right after creation and
/// attachment to the X server, safely detached and unmapped on drop.
struct X11ShmSegment {
    seg_id: shm::Seg,
    mapped_ptr: *mut u8,
    byte_len: usize,
}

// SAFETY: `X11ShmSegment` exclusively owns the shared memory mapping pointer, accessed only by the
// `X11ScreenCapturer` that owns it.
unsafe impl Send for X11ShmSegment {}

impl X11ShmSegment {
    /// Allocates and attaches a SysV shared memory segment big enough for `byte_len` bytes, running
    /// `IPC_RMID` right afterwards to prevent leaks.
    fn create(conn: &RustConnection, byte_len: usize) -> Result<Self, AppError> {
        if byte_len == 0 {
            return Err(AppError::Media(
                "The XShm shared memory size cannot be 0".to_owned(),
            ));
        }

        // SAFETY: standard POSIX SysV shared memory allocation, using a private key and minimal
        // 0o600 permissions.
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, byte_len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err(AppError::Media(format!(
                "shmget({byte_len}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // SAFETY: maps the newly created shared memory segment into this process's
        // read-only/read-write address space.
        let mapped = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if mapped == (-1isize) as *mut c_void {
            let os_err = std::io::Error::last_os_error();
            // SAFETY: the segment is destroyed immediately if mapping fails.
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
            }
            return Err(AppError::Media(format!("shmat failed: {os_err}")));
        }

        let seg_id = match conn.generate_id() {
            Ok(id) => id,
            Err(err) => {
                // SAFETY: cleans up the mapped segment and segment ID.
                unsafe {
                    libc::shmdt(mapped);
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                }
                return Err(AppError::Media(format!(
                    "Failed to allocate the XShm Seg ID: {err}"
                )));
            }
        };

        let attach_res = conn
            .shm_attach(seg_id, shmid as u32, false)
            .map_err(x11rb::errors::ReplyError::from)
            .and_then(|cookie| cookie.check());

        // Whether or not the X server attach succeeds, IPC_RMID is marked immediately:
        // on success both sides are attached, and the kernel reclaims it automatically when both
        // detach or either side crashes;
        // on failure the kernel SHM resources are released completely at once, with zero leaks.
        // SAFETY: `shmid` is a valid SysV SHM identifier just created by this function.
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        if let Err(err) = attach_res {
            // SAFETY: the X server attach failed, so this process's mapping is removed.
            unsafe {
                libc::shmdt(mapped);
            }
            return Err(AppError::Media(format!("xcb_shm_attach failed: {err}")));
        }

        Ok(Self {
            seg_id,
            mapped_ptr: mapped.cast::<u8>(),
            byte_len,
        })
    }

    /// Returns a read-only byte slice of the current shared memory mapping.
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `mapped_ptr` is valid for the lifetime of `Self` and its length is exactly
        // `byte_len`.
        unsafe { std::slice::from_raw_parts(self.mapped_ptr, self.byte_len) }
    }

    /// Explicitly detaches from the X server and removes this process's mapping.
    fn detach_from(mut self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg_id);
        let _ = conn.flush();
        if !self.mapped_ptr.is_null() {
            // SAFETY: `mapped_ptr` was returned by `shmat` and is detached only once.
            unsafe {
                libc::shmdt(self.mapped_ptr.cast::<c_void>());
            }
            self.mapped_ptr = ptr::null_mut();
        }
    }
}

impl Drop for X11ShmSegment {
    fn drop(&mut self) {
        if !self.mapped_ptr.is_null() {
            // SAFETY: defensive fallback removing this process's memory mapping; the X server side
            // detaches automatically when the connection closes.
            unsafe {
                libc::shmdt(self.mapped_ptr.cast::<c_void>());
            }
            self.mapped_ptr = ptr::null_mut();
        }
    }
}

/// Linux X11 native screen capturer based on `x11rb` (XRandR + XShm + XFixes).
pub struct X11ScreenCapturer {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    displays: Vec<DisplayInfo>,
    selected_idx: usize,
    pool: FrameBufferPool,
    shm_supported: bool,
    xfixes_supported: bool,
    shm_seg: Option<X11ShmSegment>,
    last_frame_bytes: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    last_cursor_serial: Option<u32>,
    pending_cursor: Option<CursorInfo>,
    cursor_capture_mode: CursorCaptureMode,
}

impl X11ScreenCapturer {
    /// Initializes the X11 screen capturer, auto-probing the XShm and XFixes extensions and locking
    /// the target display (`None` for the primary).
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(|err| {
            AppError::Media(format!(
                "Failed to connect to the X11 display server: {err}"
            ))
        })?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| AppError::Media(format!("Invalid X11 screen index {screen_num}")))?
            .root;

        let displays = enumerate_displays_on_connection(&conn, screen_num)?;
        let selected_idx = select_display_index(&displays, display_id);

        let shm_supported = conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let xfixes_supported = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let mut capturer = Self {
            conn,
            screen_num,
            root,
            displays,
            selected_idx,
            pool,
            shm_supported,
            xfixes_supported,
            shm_seg: None,
            last_frame_bytes: Vec::new(),
            cursor_tracker: CursorStateTracker::new(),
            last_cursor_serial: None,
            pending_cursor: None,
            cursor_capture_mode: CursorCaptureMode::Separate,
        };
        capturer.rebuild_shm_segment();
        info!(
            display_count = capturer.displays.len(),
            selected = capturer.displays[capturer.selected_idx].name,
            shm_supported,
            xfixes_supported,
            "Linux X11 (x11rb) 屏幕采集器已就绪"
        );
        Ok(capturer)
    }

    /// Rebuilds the XShm shared memory segment for the currently selected display size; falls back
    /// automatically to the `GetImage` compatibility path on failure.
    fn rebuild_shm_segment(&mut self) {
        if let Some(old) = self.shm_seg.take() {
            old.detach_from(&self.conn);
        }
        if !self.shm_supported {
            return;
        }
        let disp = &self.displays[self.selected_idx];
        let Some(byte_len) = (disp.width as usize)
            .checked_mul(disp.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        match X11ShmSegment::create(&self.conn, byte_len) {
            Ok(seg) => {
                debug!(
                    width = disp.width,
                    height = disp.height,
                    byte_len,
                    "已建立 XShm 零拷贝采屏共享内存段"
                );
                self.shm_seg = Some(seg);
            }
            Err(err) => {
                warn!("XShm 共享内存初始化失败，自动降级至 XProto GetImage：{err}");
                self.shm_supported = false;
            }
        }
    }

    /// Returns the current real cursor mode; X11 video never embeds the cursor, supporting only
    /// separate metadata or full exclusion.
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// Hot switches XFixes cursor metadata; an `Embedded` request degrades to `Separate`, and
    /// exclusion clears all old state.
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let actual = if mode == CursorCaptureMode::Excluded {
            CursorCaptureMode::Excluded
        } else {
            CursorCaptureMode::Separate
        };
        if self.cursor_capture_mode != actual {
            self.cursor_tracker.reset();
            self.last_cursor_serial = None;
            self.pending_cursor = None;
        }
        self.cursor_capture_mode = actual;
        Ok(actual)
    }

    /// Captures the XFixes native 32-bit ARGB cursor and runs position/shape fingerprint delta
    /// dedup through `CursorStateTracker`.
    fn capture_cursor_delta(&mut self, disp: &DisplayInfo) -> Option<CursorInfo> {
        if !self.xfixes_supported || self.cursor_capture_mode == CursorCaptureMode::Excluded {
            return None;
        }
        let reply = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;

        let rel_x = i32::from(reply.x) - disp.x;
        let rel_y = i32::from(reply.y) - disp.y;
        let has_pixels = usize::from(reply.width)
            .checked_mul(usize::from(reply.height))
            .is_some_and(|count| count > 0 && reply.cursor_image.len() >= count);
        let visible = has_pixels
            && rel_x >= 0
            && rel_y >= 0
            && rel_x < disp.width as i32
            && rel_y < disp.height as i32;

        let shape_update = if self.last_cursor_serial != Some(reply.cursor_serial) {
            self.last_cursor_serial = Some(reply.cursor_serial);
            convert_xfixes_argb_to_shape(&reply, visible)
        } else {
            None
        };

        let raw = CursorInfo {
            x: rel_x.clamp(0, disp.width.saturating_sub(1) as i32),
            y: rel_y.clamp(0, disp.height.saturating_sub(1) as i32),
            visible,
            shape_update,
        };
        self.cursor_tracker.filter_delta(raw)
    }

    /// Runs one XShm or GetImage grab, returning the raw 32bpp pixel slice length and writing into
    /// the pooled buffer.
    fn grab_bgra_into(&mut self, disp: &DisplayInfo) -> Result<Vec<u8>, AppError> {
        let x = i16::try_from(disp.x).unwrap_or(0);
        let y = i16::try_from(disp.y).unwrap_or(0);
        let w = u16::try_from(disp.width).map_err(|_| {
            AppError::Media(format!(
                "Display width {} exceeds the X11 u16 limit",
                disp.width
            ))
        })?;
        let h = u16::try_from(disp.height).map_err(|_| {
            AppError::Media(format!(
                "Display height {} exceeds the X11 u16 limit",
                disp.height
            ))
        })?;
        let expected_len = (disp.width as usize)
            .checked_mul(disp.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                AppError::Media("X11 frame size multiplication overflowed".to_owned())
            })?;

        let mut pooled = self.pool.acquire_sized(expected_len);
        let dst = pooled.as_vec_mut();

        if let Some(seg) = &self.shm_seg {
            let reply = self
                .conn
                .shm_get_image(
                    self.root,
                    x,
                    y,
                    w,
                    h,
                    !0u32,
                    u8::from(ImageFormat::Z_PIXMAP),
                    seg.seg_id,
                    0,
                )
                .map_err(|err| {
                    AppError::Media(format!("Failed to send the XShmGetImage request: {err}"))
                })?
                .reply()
                .map_err(|err| {
                    AppError::Media(format!(
                        "Failed to receive the XShmGetImage response: {err}"
                    ))
                })?;

            let src = seg.as_slice();
            if src.len() < expected_len {
                return Err(AppError::Media(format!(
                    "The XShm buffer is too short: expected {expected_len}, actual {}",
                    src.len()
                )));
            }
            copy_x11_zpixmap_to_bgra(src, dst, reply.depth);
        } else {
            let reply = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, !0u32)
                .map_err(|err| AppError::Media(format!("Failed to send XProto GetImage: {err}")))?
                .reply()
                .map_err(|err| {
                    AppError::Media(format!(
                        "Failed to receive the XProto GetImage response: {err}"
                    ))
                })?;

            if reply.data.len() < expected_len {
                return Err(AppError::Media(format!(
                    "X11 GetImage returned too little data: expected {expected_len}, actual {}",
                    reply.data.len()
                )));
            }
            copy_x11_zpixmap_to_bgra(&reply.data, dst, reply.depth);
        }

        Ok(pooled.into_vec())
    }
}

impl ScreenCapturer for X11ScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_displays_on_connection(&self.conn, self.screen_num)
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let fresh = enumerate_displays_on_connection(&self.conn, self.screen_num)?;
        self.displays = fresh;
        self.selected_idx = select_display_index(&self.displays, Some(display_id));
        self.last_frame_bytes.clear();
        self.cursor_tracker.reset();
        self.last_cursor_serial = None;
        self.pending_cursor = None;
        self.rebuild_shm_segment();
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let disp = self.displays[self.selected_idx].clone();
        let data = match self.grab_bgra_into(&disp) {
            Ok(buf) => buf,
            Err(err) => {
                // On a resolution switch or RandR rearrangement XShmGetImage may return BadMatch,
                // returning AccessLost to trigger a rebuild.
                warn!("X11 抓帧失败，通知管线触发采集重建：{err}");
                return Ok(CaptureOutcome::AccessLost);
            }
        };
        let cursor = self.capture_cursor_delta(&disp);

        let pixels_unchanged = self.last_frame_bytes == data;
        if pixels_unchanged {
            // Pure cursor motion only enters the pending slot, never wrapping an unchanged desktop
            // as a new video frame that triggers full frame encoding.
            if let Some(latest) = cursor {
                self.pending_cursor = Some(merge_cursor_info_updates(
                    self.pending_cursor.take(),
                    latest,
                ));
            }
            self.pool.recycle(data);
            let sleep_ms = u64::from(timeout_ms).min(16);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(CaptureOutcome::Unchanged);
        }

        self.last_frame_bytes.clear();
        self.last_frame_bytes.extend_from_slice(&data);
        let cursor = match (self.pending_cursor.take(), cursor) {
            (previous, Some(latest)) => Some(merge_cursor_info_updates(previous, latest)),
            (Some(previous), None) => Some(previous),
            (None, None) => None,
        };

        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: disp.id,
            width: disp.width,
            height: disp.height,
            stride: disp.width * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data,
            cursor,
        }))
    }

    /// Takes the cursor updates accumulated during still frames, without triggering any video frame
    /// encoding.
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.take_pending_cursor_update()
    }

    /// Returns the X11 capture backend diagnostic short label.
    fn backend_label(&self) -> Option<&'static str> {
        Some("X11")
    }

    /// Returns the real capture mode of the XFixes metadata.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        X11ScreenCapturer::cursor_capture_mode(self)
    }

    /// Hot switches XFixes metadata and returns the real degradation result.
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        X11ScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}

/// Inherent pending slot implementation, avoiding method recursion when forwarding from the trait.
impl X11ScreenCapturer {
    /// Takes the latest cursor state accumulated during still frames; Excluded mode keeps and
    /// returns no metadata.
    fn take_pending_cursor_update(&mut self) -> Option<CursorInfo> {
        if self.cursor_capture_mode == CursorCaptureMode::Excluded {
            self.pending_cursor = None;
            None
        } else {
            self.pending_cursor.take()
        }
    }
}

impl Drop for X11ScreenCapturer {
    fn drop(&mut self) {
        if let Some(seg) = self.shm_seg.take() {
            seg.detach_from(&self.conn);
        }
    }
}

/// Resolves the target display index by requested ID, preferring the primary by default and falling
/// back to screen 0.
fn select_display_index(displays: &[DisplayInfo], display_id: Option<u16>) -> usize {
    if let Some(target_id) = display_id
        && let Some(idx) = displays.iter().position(|d| d.id == target_id)
    {
        return idx;
    }
    displays.iter().position(|d| d.is_primary).unwrap_or(0)
}

/// Copies an X11 24/32-bit `ZPixmap` (little-endian `BGRx`/`BGRA`) into the output buffer, forcing
/// `Alpha = 0xFF` at 24-bit depth.
fn copy_x11_zpixmap_to_bgra(src: &[u8], dst: &mut [u8], depth: u8) {
    let len = dst.len().min(src.len());
    dst[..len].copy_from_slice(&src[..len]);
    if depth <= 24 {
        for px in dst[..len].as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
}

/// Converts `x11rb` XFixes native `u32` ARGB cursor pixels into protocol layer RGBA32, propagating
/// the real visibility computed by the caller.
/// When hidden or out of bounds the shape identity and pixels are kept for reuse on recovery, but
/// `visible` is never hard-coded to `true`.
pub fn convert_xfixes_argb_to_shape(
    reply: &xfixes::GetCursorImageReply,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = reply.width;
    let h = reply.height;
    let pixel_count = usize::from(w).checked_mul(usize::from(h))?;
    if pixel_count == 0 || reply.cursor_image.len() < pixel_count {
        return None;
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for &argb in &reply.cursor_image[..pixel_count] {
        let a = ((argb >> 24) & 0xFF) as u8;
        let r = ((argb >> 16) & 0xFF) as u8;
        let g = ((argb >> 8) & 0xFF) as u8;
        let b = (argb & 0xFF) as u8;
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    let shape_id = compute_cursor_shape_id(w, h, reply.xhot, reply.yhot, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x: reply.xhot,
        hotspot_y: reply.yhot,
        rgba_pixels: rgba,
    })
}

/// Returns the current UNIX timestamp in microseconds.
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
