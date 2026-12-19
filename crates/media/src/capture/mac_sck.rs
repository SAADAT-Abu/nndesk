//! macOS 原生 ScreenCaptureKit（`SCStream`）零拷贝屏幕采集器：
//! 支持直接交付 `IOSurface` 支撑的 `420v` / `444v` / `P010` / `32BGRA` `CVPixelBuffer`、
//! Metal 双平面面积平均 GPU 缩小（抗 Retina 代码小字发虚）并同步等比缩放 `CursorInfo` 坐标、
//! 144Hz 分数帧率单调相位累加抽帧防 72fps 折半、防窥幕布 `set_excluded_windows` 单调 `filter_epoch` 代数确认，
//! 以及 `AccessLost` 指数退避自动恢复。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

#[path = "mac_sck_ffi.rs"]
mod ffi;
#[path = "mac_sck_readback.rs"]
mod readback;

use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, CursorInfo, DisplayInfo, ScreenCapturer},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, CursorCaptureMode};
use tracing::{info, warn};

pub use self::ffi::{
    MacZeroCopyFrame, MacZeroCopyOutcome, enumerate_macos_displays, global_active_filter_epoch,
    is_sck_available, set_global_excluded_windows,
};
use self::{
    ffi::{
        NativeSckFrameResult, SCK_CURSOR_CONFIG_INDETERMINATE, apply_handle_excluded_windows,
        collect_mac_display_bindings, map_sck_cursor_error, map_sck_start_error,
        nndesk_sck_copy_latest_frame, nndesk_sck_create, nndesk_sck_cursor_config_epoch,
        nndesk_sck_cursor_config_indeterminate, nndesk_sck_cursor_config_shows_cursor,
        nndesk_sck_destroy, nndesk_sck_get_active_filter_epoch, nndesk_sck_recover_cursor,
        nndesk_sck_set_shows_cursor, nndesk_sck_start, nndesk_sck_update_config,
        resolve_desired_for_display, select_initial_display, select_recovery_display,
        select_sck_pixel_format,
    },
    readback::{MetalAreaDownscaler, readback_pixel_buffer_to_captured_frame},
};
use crate::{
    capture::sck_cursor_state::SckCursorConfigState,
    codec::{
        mac_vt_ffi::{K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, SendCvPixelBuffer},
        mac_vt_policy::{
            FractionalFramePacer, compute_metal_area_grid_taps, resolve_downscale_dimensions,
            resolve_effective_frame_dimensions, scale_cursor_info_for_frame,
        },
    },
    frame_pool::FrameBufferPool,
};

const DEFAULT_CAPTURE_FPS: u16 = 60;
const SCK_REBUILD_INITIAL_BACKOFF_MS: u64 = 250;
const SCK_REBUILD_MAX_BACKOFF_MS: u64 = 2_000;

/// macOS ScreenCaptureKit 屏幕采集器（同时支持零拷贝 `IOSurface` 直通与 `ScreenCapturer` 通用端口）。
pub struct MacSckScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    selected_cg_display_id: u32,
    target_fps: u16,
    preferred_fourcc: u32,
    desired_output_size: Option<(u32, u32)>,
    excluded_windows: Option<Vec<u32>>,
    metal_scaler: Option<MetalAreaDownscaler>,
    pacer: FractionalFramePacer,
    clock_origin: Instant,
    pending_cursor: Option<CursorInfo>,
    last_output_size: Option<(u32, u32)>,
    cursor_config_state: SckCursorConfigState,
    handle: *mut c_void,
    last_cursor_recovery_attempt: Option<Instant>,
    last_rebuild_attempt: Option<Instant>,
    rebuild_backoff_ms: u64,
}

// SAFETY: `MacSckScreenCapturer` 由单一采集线程独占操作，桥接层通过 `@synchronized` 与串行队列同步。
unsafe impl Send for MacSckScreenCapturer {}

/// `MacSckScreenCapturer::build_unstarted` 初始化参数包，避免多参数位置混淆并满足 clippy 门禁。
struct SckInitSpec {
    pool: FrameBufferPool,
    selected_display_id: u16,
    selected_cg_display_id: u32,
    target_fps: u16,
    refresh_hz: u16,
    preferred_fourcc: u32,
    desired_output_size: Option<(u32, u32)>,
    metal_scaler: Option<MetalAreaDownscaler>,
}

impl MacSckScreenCapturer {
    /// 创建标准 ScreenCaptureKit 采集器（默认以原生 `420v` 启动，兼容 `CaptureFactory`）。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_zero_copy(
            display_id,
            DEFAULT_CAPTURE_FPS,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
            None,
            pool,
        )
    }

    /// 按目标帧率、色度（`4:2:0` / `4:4:4`）、位深与可选目标输出分辨率创建零拷贝采集器。
    pub fn new_zero_copy(
        display_id: Option<u16>,
        target_fps: u16,
        chroma: ChromaSubsampling,
        color_depth: ColorDepth,
        desired_output_size: Option<(u32, u32)>,
        pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        if !is_sck_available() {
            return Err(AppError::Media(
                "当前 macOS 版本低于 12.3，不支持 ScreenCaptureKit 屏幕采集".to_owned(),
            ));
        }

        let preferred_fourcc = select_sck_pixel_format(chroma, color_depth);
        let metal_scaler = MetalAreaDownscaler::try_new();
        let bindings = collect_mac_display_bindings();
        let clamped_fps = target_fps.clamp(10, 240);

        if bindings.is_empty() {
            warn!("macOS 启动采屏暂未检测到活跃显示器，以延迟自动恢复态启动");
            return Ok(Self::build_unstarted(SckInitSpec {
                pool,
                selected_display_id: display_id.unwrap_or(0),
                selected_cg_display_id: 0,
                target_fps: clamped_fps,
                refresh_hz: 60,
                preferred_fourcc,
                desired_output_size,
                metal_scaler,
            }));
        }

        let selected = select_initial_display(&bindings, display_id)?;
        let init_fps = if target_fps == DEFAULT_CAPTURE_FPS {
            selected
                .info
                .refresh_hz
                .clamp(30, 144)
                .max(DEFAULT_CAPTURE_FPS)
        } else {
            clamped_fps
        };
        let resolved_desired = desired_output_size.and_then(|(lw, lh)| {
            resolve_downscale_dimensions(selected.info.width, selected.info.height, lw, lh)
        });

        let mut capturer = Self::build_unstarted(SckInitSpec {
            pool,
            selected_display_id: selected.info.id,
            selected_cg_display_id: selected.cg_display_id,
            target_fps: init_fps,
            refresh_hz: selected.info.refresh_hz,
            preferred_fourcc,
            desired_output_size: resolved_desired,
            metal_scaler,
        });
        match capturer.start_stream_for_cg_display(selected.cg_display_id) {
            Ok(()) => {
                info!(
                    display_id = selected.info.id,
                    cg_display_id = selected.cg_display_id,
                    width = selected.info.width,
                    height = selected.info.height,
                    fps = capturer.target_fps,
                    fourcc = format_args!("0x{preferred_fourcc:08X}"),
                    "macOS ScreenCaptureKit 零拷贝采集流已启动"
                );
                Ok(capturer)
            }
            Err(err @ AppError::PermissionDenied(_)) => Err(err),
            Err(err) => {
                warn!("macOS SCK 初始启动遇到瞬态异常，转入延迟自动恢复态：{err}");
                Ok(capturer)
            }
        }
    }

    /// 返回已确认的真实光标合成形态；SCK 暂不提取独立位图，因此 `Separate` 诚实降级为 `Excluded`。
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_config_state.committed_mode()
    }

    /// 返回 Rust 侧 `cursor_config_indeterminate` 投影，供管线和结构回归确认隔离状态。
    pub(crate) const fn cursor_config_indeterminate(&self) -> bool {
        self.cursor_config_state.is_indeterminate()
    }

    /// 取出原生恢复或句柄替换确认；调用方必须据此强制推进 runner epoch 并发布 fresh boundary。
    pub(crate) fn take_cursor_recovery_confirmation(&mut self) -> bool {
        self.cursor_config_state.take_recovery_confirmation()
    }

    /// 将原生隔离标志和 epoch 同步进纯 Rust 状态机；空句柄不产生虚假确认。
    fn sync_cursor_config_state(&mut self) {
        let mode = self.cursor_capture_mode();
        self.sync_cursor_config_state_for_mode(mode);
    }

    /// 按本次请求的目标形态同步原生状态，避免成功回调与 Rust 已提交形态不一致。
    fn sync_cursor_config_state_for_mode(&mut self, mode: CursorCaptureMode) {
        if self.handle.is_null() {
            return;
        }
        // SAFETY: `handle` 由当前采集线程独占，原生方法内部使用 `@synchronized` 读取状态。
        let (indeterminate, epoch) = unsafe {
            (
                nndesk_sck_cursor_config_indeterminate(self.handle),
                nndesk_sck_cursor_config_epoch(self.handle),
            )
        };
        let handle_generation = self.cursor_config_state.handle_generation();
        self.cursor_config_state.sync_native_for_handle(
            handle_generation,
            mode,
            indeterminate,
            epoch,
        );
    }

    /// 异步请求原生恢复，避免在已经耗尽 1500ms 的命令内叠加第二次同步等待。
    fn request_cursor_recovery(&mut self) {
        let now = Instant::now();
        if self.last_cursor_recovery_attempt.is_some_and(|previous| {
            now.saturating_duration_since(previous) < Duration::from_millis(250)
        }) {
            return;
        }
        self.last_cursor_recovery_attempt = Some(now);
        if !self.handle.is_null() {
            // SAFETY: 原生方法只登记保留 self 的异步恢复任务，立即返回，不等待第二个期限。
            unsafe { nndesk_sck_recover_cursor(self.handle) };
        }
    }

    /// 热切换 SCK 光标合成；不确定态绝不无操作短路，超时后立即进入隔离并登记异步恢复。
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let requested = if mode == CursorCaptureMode::Embedded {
            CursorCaptureMode::Embedded
        } else {
            CursorCaptureMode::Excluded
        };
        self.sync_cursor_config_state();
        if self.cursor_config_state.should_short_circuit(requested) {
            return Ok(self.cursor_capture_mode());
        }
        if self.handle.is_null() {
            if self.cursor_config_indeterminate() {
                self.request_cursor_recovery();
                return Err(map_sck_cursor_error(SCK_CURSOR_CONFIG_INDETERMINATE));
            }
            self.cursor_config_state.confirm_detached(requested);
            self.pending_cursor = None;
            return Ok(requested);
        }

        let shows_cursor = i32::from(requested == CursorCaptureMode::Embedded);
        // SAFETY: `self.handle` 由当前采集线程独占，桥接层在有界期限内确认独立请求。
        let rc = unsafe { nndesk_sck_set_shows_cursor(self.handle, shows_cursor) };
        match rc {
            0 => {
                self.sync_cursor_config_state_for_mode(requested);
                if self.cursor_config_indeterminate() {
                    self.request_cursor_recovery();
                    return Err(map_sck_cursor_error(SCK_CURSOR_CONFIG_INDETERMINATE));
                }
                self.pending_cursor = None;
                Ok(requested)
            }
            SCK_CURSOR_CONFIG_INDETERMINATE => {
                self.cursor_config_state.mark_indeterminate();
                self.request_cursor_recovery();
                Err(map_sck_cursor_error(rc))
            }
            _ => Err(map_sck_cursor_error(rc)),
        }
    }

    /// 返回当前生效的等比缩小目标分辨率（`None` 表示原生 1:1 跟随源显示器物理分辨率）。
    pub const fn desired_output_size(&self) -> Option<(u32, u32)> {
        self.desired_output_size
    }

    /// 热更新期望输出尺寸上限（`None` 或不小于当前源物理尺寸时走原生 1:1）、目标帧率与色度格式。
    pub fn reconfigure_stream(
        &mut self,
        desired_output_size: Option<(u32, u32)>,
        target_fps: u16,
        chroma: ChromaSubsampling,
        color_depth: ColorDepth,
    ) -> Result<(), AppError> {
        let next_fourcc = select_sck_pixel_format(chroma, color_depth);
        self.desired_output_size = resolve_desired_for_display(
            self.selected_cg_display_id,
            self.selected_display_id,
            desired_output_size,
        );
        self.target_fps = target_fps.clamp(10, 240);

        if next_fourcc != self.preferred_fourcc {
            self.preferred_fourcc = next_fourcc;
            if self.selected_cg_display_id != 0 {
                return self.start_stream_for_cg_display(self.selected_cg_display_id);
            }
            return Ok(());
        }

        if !self.handle.is_null() {
            let (sck_w, sck_h) = self.sck_stream_target_dimensions();
            // SAFETY: `self.handle` 有效。
            unsafe {
                let _ =
                    nndesk_sck_update_config(self.handle, sck_w, sck_h, i32::from(self.target_fps));
            }
        }
        Ok(())
    }

    /// 更新当前采集流需排除的防窥窗 `CGWindowID` 列表，返回底层生效确认的单调 `filter_epoch`。
    pub fn set_excluded_windows(&mut self, window_ids: &[u32]) -> Result<u64, AppError> {
        self.excluded_windows = Some(window_ids.to_vec());
        apply_handle_excluded_windows(self.handle, window_ids)
    }

    /// 查询当前实例已生效的防窥排除窗口代数 `filter_epoch`。
    pub fn active_filter_epoch(&self) -> u64 {
        // SAFETY: `self.handle` 为空时返回全局生效代数。
        unsafe { nndesk_sck_get_active_filter_epoch(self.handle) }
    }

    /// 抓取下一帧零拷贝 `IOSurface` `CVPixelBuffer`（含 144Hz 相位抽帧、Metal 面积平均缩小与光标等比缩放）。
    pub fn capture_zero_copy(&mut self, timeout_ms: u32) -> Result<MacZeroCopyOutcome, AppError> {
        if self.handle.is_null() {
            self.try_recover_stream()?;
            return Ok(MacZeroCopyOutcome::AccessLost);
        }
        self.sync_cursor_config_state();
        if !self.cursor_config_state.should_accept_sample() {
            // 用 AccessLost 清空管线静帧与待编槽，避免 Unchanged 分支重编隔离前的缓存。
            self.pending_cursor = None;
            self.request_cursor_recovery();
            return Ok(MacZeroCopyOutcome::AccessLost);
        }

        let start = Instant::now();
        let budget = Duration::from_millis(u64::from(timeout_ms));
        loop {
            let remaining_ms = budget
                .checked_sub(start.elapsed())
                .map_or(0, |d| d.as_millis().min(u128::from(u32::MAX)) as u32);
            let mut res = NativeSckFrameResult::default();
            // SAFETY: `self.handle` 与栈上 `res` 有效。
            let code = unsafe { nndesk_sck_copy_latest_frame(self.handle, remaining_ms, &mut res) };
            match code {
                1 => {
                    let Some(mut pb) = SendCvPixelBuffer::from_owned(res.pixel_buffer) else {
                        return Ok(MacZeroCopyOutcome::Unchanged);
                    };
                    if res.width == 0 || res.height == 0 {
                        return Ok(MacZeroCopyOutcome::Unchanged);
                    }
                    let src_w = res.source_width.max(res.width);
                    let src_h = res.source_height.max(res.height);
                    let raw_cursor = CursorInfo {
                        x: res.cursor_x,
                        y: res.cursor_y,
                        visible: res.cursor_visible != 0,
                        shape_update: None,
                    };

                    let can_metal = (res.pixel_format == K_CV_PIXEL_FORMAT_TYPE_420V
                        || res.pixel_format == K_CV_PIXEL_FORMAT_TYPE_420F)
                        && self.metal_scaler.is_some();
                    let (eff_w, eff_h) = resolve_effective_frame_dimensions(
                        res.width,
                        res.height,
                        self.desired_output_size,
                        can_metal,
                    );

                    self.pacer
                        .reconfigure(self.target_fps, res.display_hz.max(1));
                    let mono_us = self.clock_origin.elapsed().as_micros() as u64;
                    if !self.pacer.should_accept(mono_us) {
                        drop(pb);
                        let (out_w, out_h) = self.last_output_size.unwrap_or((eff_w, eff_h));
                        self.pending_cursor = Some(scale_cursor_info_for_frame(
                            raw_cursor, src_w, src_h, out_w, out_h,
                        ));
                        if start.elapsed() >= budget {
                            return Ok(MacZeroCopyOutcome::Unchanged);
                        }
                        continue;
                    }

                    let (mut out_w, mut out_h) = (res.width, res.height);
                    if (eff_w, eff_h) != (res.width, res.height)
                        && let Some(scaler) = &self.metal_scaler
                    {
                        let taps = compute_metal_area_grid_taps(res.width, eff_w);
                        if let Some(scaled_pb) = scaler.scale_420v(&pb, eff_w, eff_h, taps) {
                            pb = scaled_pb;
                            out_w = eff_w;
                            out_h = eff_h;
                        }
                    }

                    let aligned_cursor =
                        scale_cursor_info_for_frame(raw_cursor, src_w, src_h, out_w, out_h);
                    self.pending_cursor = None;
                    self.last_output_size = Some((out_w, out_h));

                    return Ok(MacZeroCopyOutcome::Frame(MacZeroCopyFrame {
                        pixel_buffer: pb,
                        display_id: self.selected_display_id,
                        width: out_w,
                        height: out_h,
                        pixel_format_fourcc: res.pixel_format,
                        capture_timestamp_us: res.capture_timestamp_us,
                        filter_epoch: res.filter_epoch,
                        cursor: Some(aligned_cursor),
                    }));
                }
                0 => {
                    // 无新视频样本时仅刷新光标，不制造运动帧或额外 IDR。
                    let raw_cursor = CursorInfo {
                        x: res.cursor_x,
                        y: res.cursor_y,
                        visible: res.cursor_visible != 0,
                        shape_update: None,
                    };
                    let src_w = res.source_width.max(1);
                    let src_h = res.source_height.max(1);
                    let (out_w, out_h) = self.last_output_size.unwrap_or((src_w, src_h));
                    self.pending_cursor = Some(scale_cursor_info_for_frame(
                        raw_cursor, src_w, src_h, out_w, out_h,
                    ));
                    return Ok(MacZeroCopyOutcome::Unchanged);
                }
                SCK_CURSOR_CONFIG_INDETERMINATE => {
                    self.cursor_config_state.mark_indeterminate();
                    self.pending_cursor = None;
                    self.request_cursor_recovery();
                    return Ok(MacZeroCopyOutcome::AccessLost);
                }
                _ => {
                    warn!("ScreenCaptureKit 采集流中断（code={code}），触发退避自动重建");
                    self.try_recover_stream()?;
                    return Ok(MacZeroCopyOutcome::AccessLost);
                }
            }
        }
    }

    /// 构造尚未启动底层 `SCStream` 的 `MacSckScreenCapturer` 初始状态。
    fn build_unstarted(spec: SckInitSpec) -> Self {
        let SckInitSpec {
            pool,
            selected_display_id,
            selected_cg_display_id,
            target_fps,
            refresh_hz,
            preferred_fourcc,
            desired_output_size,
            metal_scaler,
        } = spec;
        Self {
            pool,
            selected_display_id,
            selected_cg_display_id,
            target_fps,
            preferred_fourcc,
            desired_output_size,
            excluded_windows: None,
            metal_scaler,
            pacer: FractionalFramePacer::new(target_fps, refresh_hz),
            clock_origin: Instant::now(),
            pending_cursor: None,
            last_output_size: None,
            cursor_config_state: SckCursorConfigState::new(CursorCaptureMode::Excluded),
            handle: ptr::null_mut(),
            last_cursor_recovery_attempt: None,
            last_rebuild_attempt: None,
            rebuild_backoff_ms: SCK_REBUILD_INITIAL_BACKOFF_MS,
        }
    }

    /// 计算传给底层 `SCStreamConfiguration` 的请求宽高（启用 Metal 面积平均缩小时传 `0` 采集原生全尺寸）。
    fn sck_stream_target_dimensions(&self) -> (u32, u32) {
        if self.preferred_fourcc == K_CV_PIXEL_FORMAT_TYPE_420V && self.metal_scaler.is_some() {
            (0, 0)
        } else {
            self.desired_output_size.unwrap_or((0, 0))
        }
    }

    /// 销毁既有流并为指定 `CGDirectDisplayID` 启动新 `SCStream`（自动恢复实例级排除窗口列表）。
    fn start_stream_for_cg_display(&mut self, cg_display_id: u32) -> Result<(), AppError> {
        let committed_mode = self.cursor_capture_mode();
        self.stop_stream();
        let (sck_w, sck_h) = self.sck_stream_target_dimensions();
        // SAFETY: 创建 Objective-C 采集桥接实例，启动失败立即销毁。
        let handle = unsafe {
            nndesk_sck_create(
                cg_display_id,
                sck_w,
                sck_h,
                i32::from(self.target_fps),
                self.preferred_fourcc,
                i32::from(committed_mode == CursorCaptureMode::Embedded),
            )
        };
        if handle.is_null() {
            return Err(AppError::Media(format!(
                "创建 ScreenCaptureKit 采集器失败（cg_display_id={cg_display_id}）"
            )));
        }
        // 每个非空原生句柄都消耗新代次；失败句柄也不得让后续启动回退 epoch 空间。
        let handle_generation = self.cursor_config_state.allocate_handle_generation();
        if let Some(excluded) = &self.excluded_windows {
            let _ = apply_handle_excluded_windows(handle, excluded);
        }
        // SAFETY: `handle` 非空且有效。
        let start_rc = unsafe { nndesk_sck_start(handle) };
        if start_rc != 0 {
            self.cursor_config_state.cancel_handle_allocation();
            // SAFETY: 启动失败立即释放。
            unsafe { nndesk_sck_destroy(handle) };
            return Err(map_sck_start_error(start_rc, cg_display_id));
        }
        self.handle = handle;
        self.selected_cg_display_id = cg_display_id;
        self.pacer.reset_phase();
        self.pending_cursor = None;
        self.last_output_size = None;
        self.last_rebuild_attempt = None;
        self.rebuild_backoff_ms = SCK_REBUILD_INITIAL_BACKOFF_MS;
        if let Err(err) = self.confirm_started_cursor_handle(handle_generation, committed_mode) {
            // 启动成功但光标形态未确认时 fail-closed，销毁半确认句柄并等待更新代次的重建。
            self.stop_stream();
            self.cursor_config_state.cancel_handle_allocation();
            self.cursor_config_state.mark_indeterminate();
            return Err(err);
        }
        Ok(())
    }

    /// 核对新句柄的原生光标形态与 epoch，再原子切换 Rust 的句柄代次确认空间。
    fn confirm_started_cursor_handle(
        &mut self,
        handle_generation: u64,
        committed_mode: CursorCaptureMode,
    ) -> Result<(), AppError> {
        // SAFETY: 调用前已完成原生启动，`self.handle` 在当前采集线程独占且有效。
        let (indeterminate, native_epoch, shows_cursor) = unsafe {
            (
                nndesk_sck_cursor_config_indeterminate(self.handle),
                nndesk_sck_cursor_config_epoch(self.handle),
                nndesk_sck_cursor_config_shows_cursor(self.handle),
            )
        };
        let native_mode = if shows_cursor {
            CursorCaptureMode::Embedded
        } else {
            CursorCaptureMode::Excluded
        };
        if indeterminate || native_mode != committed_mode {
            return Err(map_sck_cursor_error(SCK_CURSOR_CONFIG_INDETERMINATE));
        }
        if !self.cursor_config_state.on_handle_replaced(
            handle_generation,
            native_epoch,
            committed_mode,
        ) {
            return Err(AppError::InvalidState(format!(
                "ScreenCaptureKit 句柄代次 {handle_generation} 的启动确认已陈旧"
            )));
        }
        Ok(())
    }

    /// 收到流中断时按指数退避重建采集流；命中 TCC 权限拒绝（`PermissionDenied`）时立即上报不死循环。
    fn try_recover_stream(&mut self) -> Result<(), AppError> {
        let now = Instant::now();
        if let Some(prev) = self.last_rebuild_attempt
            && now.saturating_duration_since(prev) < Duration::from_millis(self.rebuild_backoff_ms)
        {
            return Ok(());
        }
        self.last_rebuild_attempt = Some(now);
        self.stop_stream();

        let bindings = collect_mac_display_bindings();
        let Some(target) = select_recovery_display(
            &bindings,
            self.selected_cg_display_id,
            self.selected_display_id,
        ) else {
            self.rebuild_backoff_ms = (self.rebuild_backoff_ms * 2).min(SCK_REBUILD_MAX_BACKOFF_MS);
            return Ok(());
        };

        self.selected_display_id = target.info.id;
        match self.start_stream_for_cg_display(target.cg_display_id) {
            Ok(()) => Ok(()),
            Err(err @ AppError::PermissionDenied(_)) => Err(err),
            Err(err) => {
                self.rebuild_backoff_ms =
                    (self.rebuild_backoff_ms * 2).min(SCK_REBUILD_MAX_BACKOFF_MS);
                warn!(
                    backoff_ms = self.rebuild_backoff_ms,
                    "SCK 自动重建失败，稍后重试：{err}"
                );
                Ok(())
            }
        }
    }

    /// 停止并销毁底层 `SCStream` 桥接句柄。
    fn stop_stream(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` 由本实例独占持有。
            unsafe { nndesk_sck_destroy(self.handle) };
            self.handle = ptr::null_mut();
        }
    }
}

impl Drop for MacSckScreenCapturer {
    /// 析构时确保停止并释放底层 `SCStream` 句柄。
    fn drop(&mut self) {
        self.stop_stream();
    }
}

impl ScreenCapturer for MacSckScreenCapturer {
    /// 枚举当前主机所有活跃 macOS 显示器。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_macos_displays()
    }

    /// 切换目标采集显示器，清除旧屏固定缩小尺寸并重置 144Hz 相位累加器防止跨屏比例变形。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let bindings = collect_mac_display_bindings();
        let target = bindings
            .iter()
            .find(|e| e.info.id == display_id)
            .ok_or_else(|| AppError::Media(format!("未找到目标 macOS 显示器 id={display_id}")))?;
        self.selected_display_id = display_id;
        self.desired_output_size = None;
        self.pacer
            .reconfigure(self.target_fps, target.info.refresh_hz.max(1));
        self.start_stream_for_cg_display(target.cg_display_id)
    }

    /// 抓取下一帧并按需读回为 CPU `CapturedFrame`（通用非零拷贝端口兼容路径）。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        match self.capture_zero_copy(timeout_ms)? {
            MacZeroCopyOutcome::Frame(zc) => Ok(CaptureOutcome::Frame(
                readback_pixel_buffer_to_captured_frame(&self.pool, zc)?,
            )),
            MacZeroCopyOutcome::Unchanged => Ok(CaptureOutcome::Unchanged),
            MacZeroCopyOutcome::AccessLost => Ok(CaptureOutcome::AccessLost),
        }
    }

    /// 取出 144Hz 抽帧跳过拍缓存的最新对齐光标增量。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.pending_cursor.take()
    }

    /// 返回 ScreenCaptureKit 采集后端诊断短标签 `"SCK"`。
    fn backend_label(&self) -> Option<&'static str> {
        Some("SCK")
    }

    /// 返回原生桥接已确认的光标合成形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        MacSckScreenCapturer::cursor_capture_mode(self)
    }

    /// 热切换光标合成；`Separate` 因缺少 SCK 位图提取而明确降级为 `Excluded`。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        MacSckScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}
