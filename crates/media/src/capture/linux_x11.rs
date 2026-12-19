//! Linux X11 原生屏幕与硬件光标采集器（基于纯 Rust `x11rb`：XRandR + XShm + XFixes）。
//!
//! 关键工程防坑设计：
//! - XShm 共享内存段在 `shmat` + `shm::attach().check()` 成功后立即调用 `shmctl(IPC_RMID)`，
//!   由内核引用计数保障进程异常退出也不泄漏 SysV SHM 段；
//! - 通过 `x11rb` 线缆协议原生解码 `XFixesGetCursorImage` 的 `Vec<u32>` ARGB 像素，彻底免疫
//!   64 位 Xlib `c_long` 像素位宽陷阱；
//! - 静态帧比对与 `CursorStateTracker` 增量去重配合，无变化时返回 `CaptureOutcome::Unchanged` 实现 0fps 节能。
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

/// 枚举当前 X11 会话的所有已连接物理/虚拟显示器（基于 XRandR 1.3+，无输出时回退根窗口尺寸）。
pub fn enumerate_x11_displays() -> Result<Vec<DisplayInfo>, AppError> {
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|err| AppError::Media(format!("连接 X11 显示服务器失败：{err}")))?;
    enumerate_displays_on_connection(&conn, screen_num)
}

/// 在已建立的 `x11rb` 连接上枚举全部活跃 XRandR 显示器拓扑。
fn enumerate_displays_on_connection(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Vec<DisplayInfo>, AppError> {
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| AppError::Media(format!("X11 屏幕索引 {screen_num} 不存在")))?;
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

/// 根据 XRandR `ModeInfo` 像素时钟与总扫描周期计算显示器刷新率（Hz）。
fn compute_mode_refresh_hz(mode: &randr::ModeInfo) -> u16 {
    let denom = u64::from(mode.htotal).saturating_mul(u64::from(mode.vtotal));
    if denom == 0 || mode.dot_clock == 0 {
        return 60;
    }
    let hz = ((u64::from(mode.dot_clock) + (denom / 2)) / denom).clamp(24, 360);
    hz as u16
}

/// XShm 共享内存段 RAII 句柄：创建并附着到 X 服务器后立即 `IPC_RMID`，析构时安全解除附着与映射。
struct X11ShmSegment {
    seg_id: shm::Seg,
    mapped_ptr: *mut u8,
    byte_len: usize,
}

// SAFETY: `X11ShmSegment` 独占该共享内存映射指针并仅由拥有它的 `X11ScreenCapturer` 访问。
unsafe impl Send for X11ShmSegment {}

impl X11ShmSegment {
    /// 分配并附着足以容纳 `byte_len` 字节的 SysV 共享内存段，完成后立即执行 `IPC_RMID` 防止泄漏。
    fn create(conn: &RustConnection, byte_len: usize) -> Result<Self, AppError> {
        if byte_len == 0 {
            return Err(AppError::Media("XShm 共享内存尺寸不能为 0".to_owned()));
        }

        // SAFETY: 标准 POSIX SysV 共享内存分配，使用私有键与 0o600 最小权限。
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, byte_len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err(AppError::Media(format!(
                "shmget({byte_len}) 失败：{}",
                std::io::Error::last_os_error()
            )));
        }

        // SAFETY: 映射刚创建的共享内存段到本进程只读/读写地址空间。
        let mapped = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if mapped == (-1isize) as *mut c_void {
            let os_err = std::io::Error::last_os_error();
            // SAFETY: 映射失败立即销毁段。
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
            }
            return Err(AppError::Media(format!("shmat 失败：{os_err}")));
        }

        let seg_id = match conn.generate_id() {
            Ok(id) => id,
            Err(err) => {
                // SAFETY: 清理已映射段与段 ID。
                unsafe {
                    libc::shmdt(mapped);
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                }
                return Err(AppError::Media(format!("分配 XShm Seg ID 失败：{err}")));
            }
        };

        let attach_res = conn
            .shm_attach(seg_id, shmid as u32, false)
            .map_err(x11rb::errors::ReplyError::from)
            .and_then(|cookie| cookie.check());

        // 无论 X 服务器附着成功与否，均立即标记 IPC_RMID：
        // 成功时双端均已附着，内核会在双端 detach 或任意一端崩溃时自动回收；
        // 失败时立即彻底释放内核 SHM 资源，零泄漏。
        // SAFETY: `shmid` 为本函数刚创建的有效 SysV SHM 标识。
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        if let Err(err) = attach_res {
            // SAFETY: X 服务器附着失败，解除本进程映射。
            unsafe {
                libc::shmdt(mapped);
            }
            return Err(AppError::Media(format!("xcb_shm_attach 失败：{err}")));
        }

        Ok(Self {
            seg_id,
            mapped_ptr: mapped.cast::<u8>(),
            byte_len,
        })
    }

    /// 返回当前共享内存映射的只读字节切片。
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `mapped_ptr` 在 `Self` 存活期内有效且长度严格等于 `byte_len`。
        unsafe { std::slice::from_raw_parts(self.mapped_ptr, self.byte_len) }
    }

    /// 显式从 X 服务器解绑并解除本进程映射。
    fn detach_from(mut self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg_id);
        let _ = conn.flush();
        if !self.mapped_ptr.is_null() {
            // SAFETY: `mapped_ptr` 由 `shmat` 返回且仅解绑一次。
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
            // SAFETY: 防御性兜底解除本进程内存映射；连接关闭时 X 服务器端自动 detach。
            unsafe {
                libc::shmdt(self.mapped_ptr.cast::<c_void>());
            }
            self.mapped_ptr = ptr::null_mut();
        }
    }
}

/// 基于 `x11rb`（XRandR + XShm + XFixes）的 Linux X11 原生屏幕采集器。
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
    /// 初始化 X11 屏幕采集器，自动探测 XShm 与 XFixes 扩展并锁定目标显示器（`None` 为主屏）。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|err| AppError::Media(format!("连接 X11 显示服务器失败：{err}")))?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| AppError::Media(format!("X11 屏幕索引 {screen_num} 无效")))?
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

    /// 根据当前选中显示器尺寸重建 XShm 共享内存段；失败时自动退回 `GetImage` 兼容路径。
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

    /// 返回当前真实光标形态；X11 视频不内嵌光标，只支持独立元数据或完全排除。
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// 热切换 XFixes 光标元数据；`Embedded` 请求降级为 `Separate`，排除时清空所有旧状态。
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

    /// 采集 XFixes 原生 32 位 ARGB 光标并经由 `CursorStateTracker` 执行位置/形状指纹增量去重。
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

    /// 执行一次 XShm 或 GetImage 抓取，返回原始 32bpp 像素切片长度并写入池化缓冲。
    fn grab_bgra_into(&mut self, disp: &DisplayInfo) -> Result<Vec<u8>, AppError> {
        let x = i16::try_from(disp.x).unwrap_or(0);
        let y = i16::try_from(disp.y).unwrap_or(0);
        let w = u16::try_from(disp.width)
            .map_err(|_| AppError::Media(format!("显示器宽度 {} 超出 X11 u16 上限", disp.width)))?;
        let h = u16::try_from(disp.height).map_err(|_| {
            AppError::Media(format!("显示器高度 {} 超出 X11 u16 上限", disp.height))
        })?;
        let expected_len = (disp.width as usize)
            .checked_mul(disp.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| AppError::Media("X11 帧尺寸乘法溢出".to_owned()))?;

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
                .map_err(|err| AppError::Media(format!("发送 XShmGetImage 请求失败：{err}")))?
                .reply()
                .map_err(|err| AppError::Media(format!("接收 XShmGetImage 响应失败：{err}")))?;

            let src = seg.as_slice();
            if src.len() < expected_len {
                return Err(AppError::Media(format!(
                    "XShm 缓冲区长度不足：期望 {expected_len}，实际 {}",
                    src.len()
                )));
            }
            copy_x11_zpixmap_to_bgra(src, dst, reply.depth);
        } else {
            let reply = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, !0u32)
                .map_err(|err| AppError::Media(format!("发送 XProto GetImage 失败：{err}")))?
                .reply()
                .map_err(|err| AppError::Media(format!("接收 XProto GetImage 响应失败：{err}")))?;

            if reply.data.len() < expected_len {
                return Err(AppError::Media(format!(
                    "X11 GetImage 返回数据不足：期望 {expected_len}，实际 {}",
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
                // 分辨率切换或 RandR 重排时 XShmGetImage 可能返回 BadMatch，返回 AccessLost 触发重建。
                warn!("X11 抓帧失败，通知管线触发采集重建：{err}");
                return Ok(CaptureOutcome::AccessLost);
            }
        };
        let cursor = self.capture_cursor_delta(&disp);

        let pixels_unchanged = self.last_frame_bytes == data;
        if pixels_unchanged {
            // 纯光标运动只进入待取槽，绝不把未变化桌面包装成新视频帧触发全帧编码。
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

    /// 取出静帧期间累积的光标更新，不触发任何视频帧编码。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.take_pending_cursor_update()
    }

    /// 返回 X11 采集后端诊断短标签。
    fn backend_label(&self) -> Option<&'static str> {
        Some("X11")
    }

    /// 返回 XFixes 元数据的真实采集形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        X11ScreenCapturer::cursor_capture_mode(self)
    }

    /// 热切换 XFixes 元数据并返回真实降级结果。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        X11ScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}

/// 固有待取槽实现，供 trait 转发时避免方法递归。
impl X11ScreenCapturer {
    /// 取出静帧期间累积的最新光标状态；Excluded 模式不保留或返回任何元数据。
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

/// 按请求 ID 解析目标显示器索引，缺省优先主屏，兜底第 0 块屏幕。
fn select_display_index(displays: &[DisplayInfo], display_id: Option<u16>) -> usize {
    if let Some(target_id) = display_id
        && let Some(idx) = displays.iter().position(|d| d.id == target_id)
    {
        return idx;
    }
    displays.iter().position(|d| d.is_primary).unwrap_or(0)
}

/// 将 X11 24/32-bit `ZPixmap`（小端 `BGRx`/`BGRA`）拷贝到输出缓冲，并在 24-bit 深度时强制补齐 `Alpha = 0xFF`。
fn copy_x11_zpixmap_to_bgra(src: &[u8], dst: &mut [u8], depth: u8) {
    let len = dst.len().min(src.len());
    dst[..len].copy_from_slice(&src[..len]);
    if depth <= 24 {
        for px in dst[..len].as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
}

/// 将 `x11rb` XFixes 原生 `u32` ARGB 光标像素转换为协议层 RGBA32，并传播调用方计算的真实可见性。
/// 隐藏或越界时保留形状身份与像素供恢复时复用，但 `visible` 绝不硬编码为 `true`。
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

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
