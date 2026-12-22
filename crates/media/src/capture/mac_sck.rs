//! macOS native ScreenCaptureKit (`SCStream`) zero-copy screen capturer:
//! supports delivering `IOSurface`-backed `420v` / `444v` / `P010` / `32BGRA` `CVPixelBuffer`s
//! directly,
//! Metal two-plane area-average GPU downscaling (against blurry small Retina code text) with
//! proportional scaling of `CursorInfo` coordinates,
//! monotonic phase-accumulated frame decimation at 144Hz fractional frame rates to prevent halving
//! to 72fps, monotonic `filter_epoch` generation confirmation for the privacy curtain
//! `set_excluded_windows`,
//! and automatic `AccessLost` recovery with exponential backoff.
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

/// macOS ScreenCaptureKit screen capturer (supporting both zero-copy `IOSurface` passthrough and
/// the generic `ScreenCapturer` port).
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

// SAFETY: `MacSckScreenCapturer` is operated exclusively by a single capture thread, and the bridge
// layer synchronizes through `@synchronized` and a serial queue.
unsafe impl Send for MacSckScreenCapturer {}

/// Initialization parameter bundle of `MacSckScreenCapturer::build_unstarted`, avoiding positional
/// confusion among many parameters and satisfying the clippy gate.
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
    /// Creates a standard ScreenCaptureKit capturer (starting with native `420v` by default,
    /// compatible with `CaptureFactory`).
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

    /// Creates a zero-copy capturer with the target frame rate, chroma (`4:2:0` / `4:4:4`), bit
    /// depth and an optional target output resolution.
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
                "This macOS version is older than 12.3 and does not support ScreenCaptureKit screen capture".to_owned(),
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

    /// Returns the confirmed real cursor compositing mode; SCK does not extract a separate bitmap
    /// yet, so `Separate` honestly degrades to `Excluded`.
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_config_state.committed_mode()
    }

    /// Returns the Rust-side `cursor_config_indeterminate` projection, for the pipeline and
    /// structural regressions to confirm the isolation state.
    pub(crate) const fn cursor_config_indeterminate(&self) -> bool {
        self.cursor_config_state.is_indeterminate()
    }

    /// Takes the native recovery or handle replacement confirmation; the caller must use it to
    /// force the runner epoch forward and publish a fresh boundary.
    pub(crate) fn take_cursor_recovery_confirmation(&mut self) -> bool {
        self.cursor_config_state.take_recovery_confirmation()
    }

    /// Syncs the native isolation flag and epoch into the pure Rust state machine; a null handle
    /// produces no false confirmation.
    fn sync_cursor_config_state(&mut self) {
        let mode = self.cursor_capture_mode();
        self.sync_cursor_config_state_for_mode(mode);
    }

    /// Syncs native state by the target mode of this request, so the success callback cannot
    /// disagree with the mode Rust has committed.
    fn sync_cursor_config_state_for_mode(&mut self, mode: CursorCaptureMode) {
        if self.handle.is_null() {
            return;
        }
        // SAFETY: `handle` is owned exclusively by the current capture thread, and the native
        // method reads state under `@synchronized`.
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

    /// Requests native recovery asynchronously, avoiding a second synchronous wait stacked onto a
    /// command that already used up its 1500ms.
    fn request_cursor_recovery(&mut self) {
        let now = Instant::now();
        if self.last_cursor_recovery_attempt.is_some_and(|previous| {
            now.saturating_duration_since(previous) < Duration::from_millis(250)
        }) {
            return;
        }
        self.last_cursor_recovery_attempt = Some(now);
        if !self.handle.is_null() {
            // SAFETY: the native method only registers an async recovery task retaining self and
            // returns immediately, without waiting for a second deadline.
            unsafe { nndesk_sck_recover_cursor(self.handle) };
        }
    }

    /// Hot switches SCK cursor compositing; the indeterminate state never short-circuits as a
    /// no-op, and after a timeout it enters isolation immediately and registers async recovery.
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
        // SAFETY: `self.handle` is owned exclusively by the current capture thread, and the bridge
        // layer confirms the separate request within a bounded deadline.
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

    /// Returns the currently effective proportional downscale target resolution (`None` means
    /// native 1:1 following the source display's physical resolution).
    pub const fn desired_output_size(&self) -> Option<(u32, u32)> {
        self.desired_output_size
    }

    /// Hot updates the desired output size cap (`None` or not smaller than the current source
    /// physical size uses native 1:1), target frame rate and chroma format.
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
            // SAFETY: `self.handle` is valid.
            unsafe {
                let _ =
                    nndesk_sck_update_config(self.handle, sck_w, sck_h, i32::from(self.target_fps));
            }
        }
        Ok(())
    }

    /// Updates the list of privacy curtain `CGWindowID`s the current capture stream must exclude,
    /// returning the monotonic `filter_epoch` confirmed as effective underneath.
    pub fn set_excluded_windows(&mut self, window_ids: &[u32]) -> Result<u64, AppError> {
        self.excluded_windows = Some(window_ids.to_vec());
        apply_handle_excluded_windows(self.handle, window_ids)
    }

    /// Queries the privacy exclusion window generation `filter_epoch` already in effect for this
    /// instance.
    pub fn active_filter_epoch(&self) -> u64 {
        // SAFETY: when `self.handle` is null the global effective generation is returned.
        unsafe { nndesk_sck_get_active_filter_epoch(self.handle) }
    }

    /// Grabs the next zero-copy `IOSurface` `CVPixelBuffer` (with 144Hz phase decimation, Metal
    /// area-average downscaling and proportional cursor scaling).
    pub fn capture_zero_copy(&mut self, timeout_ms: u32) -> Result<MacZeroCopyOutcome, AppError> {
        if self.handle.is_null() {
            self.try_recover_stream()?;
            return Ok(MacZeroCopyOutcome::AccessLost);
        }
        self.sync_cursor_config_state();
        if !self.cursor_config_state.should_accept_sample() {
            // Uses AccessLost to clear the pipeline's still frame and pending encode slot, so the
            // Unchanged branch does not re-encode the cache from before isolation.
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
            // SAFETY: `self.handle` and the on-stack `res` are valid.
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
                    // With no new video sample only the cursor is refreshed, without creating
                    // motion frames or extra IDRs.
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

    /// Builds the initial state of a `MacSckScreenCapturer` whose underlying `SCStream` has not
    /// started yet.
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

    /// Computes the requested width and height passed to the underlying `SCStreamConfiguration`
    /// (passing `0` to capture native full size when Metal area-average downscaling is on).
    fn sck_stream_target_dimensions(&self) -> (u32, u32) {
        if self.preferred_fourcc == K_CV_PIXEL_FORMAT_TYPE_420V && self.metal_scaler.is_some() {
            (0, 0)
        } else {
            self.desired_output_size.unwrap_or((0, 0))
        }
    }

    /// Destroys the existing stream and starts a new `SCStream` for the given `CGDirectDisplayID`
    /// (restoring the instance-level exclusion window list automatically).
    fn start_stream_for_cg_display(&mut self, cg_display_id: u32) -> Result<(), AppError> {
        let committed_mode = self.cursor_capture_mode();
        self.stop_stream();
        let (sck_w, sck_h) = self.sck_stream_target_dimensions();
        // SAFETY: creates the Objective-C capture bridge instance, destroying it immediately if
        // starting fails.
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
                "Failed to create the ScreenCaptureKit capturer (cg_display_id={cg_display_id})"
            )));
        }
        // Every non-null native handle consumes a new generation; a failed handle must not make
        // later starts roll back the epoch space either.
        let handle_generation = self.cursor_config_state.allocate_handle_generation();
        if let Some(excluded) = &self.excluded_windows {
            let _ = apply_handle_excluded_windows(handle, excluded);
        }
        // SAFETY: `handle` is non-null and valid.
        let start_rc = unsafe { nndesk_sck_start(handle) };
        if start_rc != 0 {
            self.cursor_config_state.cancel_handle_allocation();
            // SAFETY: released immediately if starting fails.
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
            // If starting succeeds but the cursor mode is not confirmed it fails closed, destroying
            // the half-confirmed handle and waiting for a rebuild with a newer generation.
            self.stop_stream();
            self.cursor_config_state.cancel_handle_allocation();
            self.cursor_config_state.mark_indeterminate();
            return Err(err);
        }
        Ok(())
    }

    /// Checks the new handle's native cursor mode and epoch, then atomically switches Rust's handle
    /// generation confirmation space.
    fn confirm_started_cursor_handle(
        &mut self,
        handle_generation: u64,
        committed_mode: CursorCaptureMode,
    ) -> Result<(), AppError> {
        // SAFETY: the native start has completed before the call, and `self.handle` is owned
        // exclusively by the current capture thread and valid.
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
                "The start confirmation for ScreenCaptureKit handle generation {handle_generation} is stale"
            )));
        }
        Ok(())
    }

    /// On a stream interruption the capture stream is rebuilt with exponential backoff; on a TCC
    /// permission denial (`PermissionDenied`) it reports immediately instead of looping forever.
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

    /// Stops and destroys the underlying `SCStream` bridge handle.
    fn stop_stream(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is held exclusively by this instance.
            unsafe { nndesk_sck_destroy(self.handle) };
            self.handle = ptr::null_mut();
        }
    }
}

impl Drop for MacSckScreenCapturer {
    /// Ensures the underlying `SCStream` handle is stopped and released on drop.
    fn drop(&mut self) {
        self.stop_stream();
    }
}

impl ScreenCapturer for MacSckScreenCapturer {
    /// Enumerates every active macOS display on the current host.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_macos_displays()
    }

    /// Switches the target capture display, clearing the old display's fixed downscale size and
    /// resetting the 144Hz phase accumulator so proportions are not distorted across displays.
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let bindings = collect_mac_display_bindings();
        let target = bindings
            .iter()
            .find(|e| e.info.id == display_id)
            .ok_or_else(|| {
                AppError::Media(format!(
                    "The target macOS display id={display_id} was not found"
                ))
            })?;
        self.selected_display_id = display_id;
        self.desired_output_size = None;
        self.pacer
            .reconfigure(self.target_fps, target.info.refresh_hz.max(1));
        self.start_stream_for_cg_display(target.cg_display_id)
    }

    /// Grabs the next frame and reads it back into a CPU `CapturedFrame` as needed (the
    /// compatibility path of the generic non-zero-copy port).
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        match self.capture_zero_copy(timeout_ms)? {
            MacZeroCopyOutcome::Frame(zc) => Ok(CaptureOutcome::Frame(
                readback_pixel_buffer_to_captured_frame(&self.pool, zc)?,
            )),
            MacZeroCopyOutcome::Unchanged => Ok(CaptureOutcome::Unchanged),
            MacZeroCopyOutcome::AccessLost => Ok(CaptureOutcome::AccessLost),
        }
    }

    /// Takes the latest aligned cursor delta cached on ticks skipped by 144Hz decimation.
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.pending_cursor.take()
    }

    /// Returns the ScreenCaptureKit capture backend diagnostic short label `"SCK"`.
    fn backend_label(&self) -> Option<&'static str> {
        Some("SCK")
    }

    /// Returns the cursor compositing mode confirmed by the native bridge.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        MacSckScreenCapturer::cursor_capture_mode(self)
    }

    /// Hot switches cursor compositing; `Separate` explicitly degrades to `Excluded` because SCK
    /// bitmap extraction is missing.
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        MacSckScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}
