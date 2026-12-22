//! macOS VideoToolbox `IOSurface` zero-copy async pipeline hardware video encoder
//! (`MacVtZeroCopyEncoder`):
//! takes the `CVPixelBufferRef` (`420v` / `444v` / `P010` / `BGRA`) produced by ScreenCaptureKit or
//! the Metal area-average downscaler directly,
//! with zero CPU pixel reads or writes throughout; supports the `in_flight <= 2` async pipeline
//! with `JitEncodeScheduler` EWMA real-time engine time sampling,
//! `"HEVC_Main444_AutoLevel"` 4:4:4 encoding and fallback, `"ThroughputMode" = 5`,
//! `PrioritizeEncodingSpeedOverQuality`
//! and `AllowOpenGOP = false`.
//!
//! @author kongweiguang

#[path = "mac_vt_zero_copy_cb.rs"]
mod cb;

use std::{ffi::c_void, ptr, sync::Mutex, time::Instant};

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint},
};
use nndesk_domain::VideoCodecKind;
use tracing::info;

use cb::{
    AsyncZeroCopyInner, AsyncZeroCopyShared, InFlightFrameRecord, vt_zero_copy_output_callback,
};
pub use cb::{ZeroCopyEncodedOutput, ZeroCopyEncoderWakeFn};

use super::mac_vt_session::{
    VtCompressionSessionGuard, apply_vt_rate_and_fps, build_configured_vt_session,
    build_force_keyframe_options, validate_vt_encoder_config,
};
use crate::codec::{
    annex_b::ParameterSetCache,
    mac_vt_ffi::{
        CM_TIME_INVALID, CfDictBuilder, CvPixelBufferRef, OsStatus, cm_time_make,
        cv_pixel_buffer_get_height, cv_pixel_buffer_get_width,
        vt_compression_session_complete_frames, vt_compression_session_encode_frame,
    },
    mac_vt_policy::{JitSubmitDecision, VT_INVALID_SESSION_ERR},
};

/// macOS `CVPixelBufferRef` `IOSurface` zero-copy hardware encoder (`session` must be dropped
/// before `shared`).
pub struct MacVtZeroCopyEncoder {
    session: Option<VtCompressionSessionGuard>,
    shared: Box<AsyncZeroCopyShared>,
    codec: VideoCodecKind,
    config: EncoderConfig,
    constrained_baseline: bool,
    low_latency_active: bool,
    flush_each_frame: bool,
    is_hdr10: bool,
    actual_chroma_444: bool,
    using_hardware: bool,
    last_pts_us: i64,
    param_cache: ParameterSetCache,
}

// SAFETY: `MacVtZeroCopyEncoder` is operated exclusively by a single dedicated encode thread, and
// cross-thread callback state is fully protected by `Mutex`.
unsafe impl Send for MacVtZeroCopyEncoder {}

impl MacVtZeroCopyEncoder {
    /// Creates the zero-copy VideoToolbox hardware encoder and binds an optional async completion
    /// wakeup callback.
    pub fn new(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_hint: H264ProfileHint,
        waker: Option<ZeroCopyEncoderWakeFn>,
    ) -> Result<Self, AppError> {
        validate_vt_encoder_config(codec, &config)?;
        let mut enc = Self {
            session: None,
            shared: Box::new(AsyncZeroCopyShared {
                clock_origin: Instant::now(),
                mutex: Mutex::new(AsyncZeroCopyInner::new()),
                waker,
            }),
            codec,
            config,
            constrained_baseline: h264_hint == H264ProfileHint::ConstrainedBaseline,
            low_latency_active: false,
            flush_each_frame: false,
            is_hdr10: false,
            actual_chroma_444: false,
            using_hardware: false,
            last_pts_us: 0,
            param_cache: ParameterSetCache::new(),
        };
        enc.rebuild_session()?;
        Ok(enc)
    }

    /// Returns the video codec currently being encoded.
    pub const fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// Returns the currently configured target size `(width, height)`.
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Returns whether the current hardware session really runs in `HEVC_Main444_AutoLevel` 4:4:4
    /// mode.
    pub const fn is_chroma_444_active(&self) -> bool {
        self.actual_chroma_444
    }

    /// Returns whether the VideoToolbox session actually uses a hardware encoder (lenient EnableHW
    /// may land in a software implementation).
    pub const fn is_hardware(&self) -> bool {
        self.using_hardware
    }

    /// Returns the chroma and bit depth the session actually negotiated, for the composition root
    /// to write the authoritative effective format instead of reusing the requested values.
    pub fn negotiated_config(&self) -> EncoderConfig {
        let mut cfg = self.config.clone();
        cfg.chroma = if self.actual_chroma_444 {
            nndesk_domain::ChromaSubsampling::Yuv444
        } else {
            nndesk_domain::ChromaSubsampling::Yuv420
        };
        cfg.color_depth = if self.is_hdr10 {
            nndesk_domain::ColorDepth::Bit10
        } else {
            nndesk_domain::ColorDepth::Bit8
        };
        cfg
    }

    /// Returns the current in-flight frame count and the JIT second-frame submit timing verdict.
    pub fn poll_jit_submission(&self) -> JitSubmitDecision {
        let now_us = self.shared.now_mono_us();
        self.shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jit
            .poll_submission(now_us)
    }

    /// Returns the number of frames currently in flight inside VideoToolbox.
    pub fn in_flight_count(&self) -> u8 {
        self.shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jit
            .in_flight()
    }

    /// Marks the next frame to be force-encoded as an IDR keyframe with full parameter sets (a
    /// generation counter guarantees automatic retry when the frame is dropped).
    pub fn request_keyframe(&self) {
        let mut guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_key_gen = guard.force_key_gen.wrapping_add(1).max(1);
    }

    /// Returns whether a pending forced IDR keyframe request not yet submitted for hardware
    /// encoding exists (used to exempt IDRs during backpressure so they never deadlock).
    pub fn has_pending_keyframe_request(&self) -> bool {
        let guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_key_gen != guard.satisfied_key_gen
            && guard.force_key_gen != guard.in_flight_key_gen
    }

    /// Hot reconfigures bitrate, frame rate or resolution dynamically: bitrate/frame rate-only
    /// changes update in place without interruption, while shape changes tear down the old before
    /// building the new.
    pub fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        validate_vt_encoder_config(self.codec, cfg)?;
        let shape_changed = cfg.width != self.config.width
            || cfg.height != self.config.height
            || cfg.chroma != self.config.chroma
            || cfg.color_depth != self.config.color_depth;
        let prev_kbps = self.config.bitrate_kbps;
        self.config = cfg.clone();

        if shape_changed || self.session.is_none() {
            return self.rebuild_session();
        }
        if let Some(session) = &self.session {
            apply_vt_rate_and_fps(
                session.raw,
                self.codec,
                &self.config,
                Some(prev_kbps),
                self.low_latency_active,
            );
        }
        Ok(())
    }

    /// Destroys the old `VTCompressionSession` first to drain callbacks, then creates a brand-new
    /// hardware encode session.
    pub fn rebuild_session(&mut self) -> Result<(), AppError> {
        self.session = None;
        self.param_cache.clear();
        self.last_pts_us = 0;

        {
            let mut guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
            guard.session_epoch = guard.session_epoch.wrapping_add(1).max(1);
            guard.in_flight_records.clear();
            guard.jit.reset();
            guard.in_flight_key_gen = 0;
            guard.force_key_gen = guard.force_key_gen.wrapping_add(1).max(1);
            guard.last_format_ptr = 0;
            guard.invalid_session_flagged = false;
        }

        let refcon = (&raw mut *self.shared).cast::<c_void>();
        let configured = build_configured_vt_session(
            self.codec,
            &self.config,
            self.constrained_baseline,
            vt_zero_copy_output_callback,
            refcon,
        )?;
        self.session = Some(configured.guard);
        self.low_latency_active = configured.low_latency_active;
        self.flush_each_frame = configured.flush_each_frame;
        self.is_hdr10 = configured.is_hdr10;
        self.actual_chroma_444 = configured.actual_chroma_444;
        self.using_hardware = configured.using_hardware;

        info!(
            codec = ?self.codec,
            width = self.config.width,
            height = self.config.height,
            fps = self.config.target_fps,
            bitrate_kbps = self.config.bitrate_kbps,
            low_latency = self.low_latency_active,
            chroma_444 = self.actual_chroma_444,
            "macOS VideoToolbox IOSurface 零拷贝硬件编码会话就绪"
        );
        Ok(())
    }

    /// Submits an `IOSurface`-backed `CVPixelBufferRef` directly, zero-copy and async, to
    /// `VTCompressionSessionEncodeFrame`.
    ///
    /// # Safety
    /// The caller must guarantee the non-null `pixel_buffer` points at a valid CoreVideo
    /// `CVPixelBuffer` object kept alive until this call returns.
    pub unsafe fn submit_pixel_buffer(
        &mut self,
        pixel_buffer: CvPixelBufferRef,
        display_id: u16,
        capture_timestamp_us: u64,
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        if pixel_buffer.is_null() {
            return Err(AppError::Media(
                "The zero-copy encode CVPixelBufferRef is null".to_owned(),
            ));
        }
        // SAFETY: the caller holds a valid reference to `pixel_buffer`.
        let (pb_w, pb_h) = unsafe {
            (
                cv_pixel_buffer_get_width(pixel_buffer) as u32,
                cv_pixel_buffer_get_height(pixel_buffer) as u32,
            )
        };
        if pb_w == 0 || pb_h == 0 {
            return Err(AppError::Media(
                "The zero-copy CVPixelBuffer width or height is 0".to_owned(),
            ));
        }
        if pb_w != self.config.width || pb_h != self.config.height {
            let mut resized = self.config.clone();
            resized.width = pb_w;
            resized.height = pb_h;
            self.reconfigure(&resized)?;
        } else if self.session.is_none()
            || self
                .shared
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .invalid_session_flagged
        {
            self.rebuild_session()?;
        }

        let submit_mono_us = self.shared.now_mono_us();
        let (token, need_key) = {
            let mut guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
            if guard.jit.in_flight() >= 2 {
                return Ok(());
            }
            guard.next_token = guard.next_token.wrapping_add(1).max(1);
            let token = guard.next_token;
            let req_gen = guard.force_key_gen;
            let need_key = req_gen != guard.satisfied_key_gen && req_gen != guard.in_flight_key_gen;
            if need_key {
                guard.in_flight_key_gen = req_gen;
            }
            guard.jit.on_submitted(submit_mono_us);
            let epoch = guard.session_epoch;
            guard.in_flight_records.push_back(InFlightFrameRecord {
                token,
                session_epoch: epoch,
                display_id,
                capture_timestamp_us,
                is_keepalive,
                submit_mono_us,
                req_key_gen: req_gen,
                requested_key: need_key,
            });
            (token, need_key)
        };

        let frame_options = build_force_keyframe_options(need_key)?;
        let candidate_pts = (capture_timestamp_us.min(i64::MAX as u64)) as i64;
        let pts_us = if candidate_pts <= self.last_pts_us {
            self.last_pts_us.saturating_add(1_000)
        } else {
            candidate_pts
        };
        self.last_pts_us = pts_us;
        // SAFETY: builds a strictly monotonically increasing `CMTime` at microsecond scale.
        let pts = unsafe { cm_time_make(pts_us, 1_000_000) };

        let raw_session = self
            .session
            .as_ref()
            .ok_or_else(|| {
                AppError::Media("The zero-copy VideoToolbox session is not initialized".to_owned())
            })?
            .raw;

        // SAFETY: VideoToolbox internally `CFRetain`s `pixel_buffer` automatically until hardware
        // encoding finishes.
        let st = unsafe {
            let code = vt_compression_session_encode_frame(
                raw_session,
                pixel_buffer,
                pts,
                CM_TIME_INVALID,
                frame_options
                    .as_ref()
                    .map_or(ptr::null(), CfDictBuilder::as_dict),
                token as *mut c_void,
                ptr::null_mut(),
            );
            if code == 0 && self.flush_each_frame {
                let _ = vt_compression_session_complete_frames(raw_session, pts);
            }
            code
        };
        drop(frame_options);

        if st != 0 {
            self.rollback_failed_submit(token, st);
            return Err(AppError::Media(format!(
                "Zero-copy VTCompressionSessionEncodeFrame failed: OSStatus={st}"
            )));
        }
        Ok(())
    }

    /// Rolls back the in-flight state when the synchronous `VTCompressionSessionEncodeFrame` submit
    /// fails, marking the session invalid as needed.
    fn rollback_failed_submit(&mut self, token: usize, st: OsStatus) {
        let mut guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = guard
            .in_flight_records
            .iter()
            .position(|r| r.token == token)
            && let Some(removed) = guard.in_flight_records.remove(pos)
        {
            guard.jit.on_submit_failed();
            if removed.requested_key && guard.in_flight_key_gen == removed.req_key_gen {
                guard.in_flight_key_gen = 0;
            }
        }
        if st == VT_INVALID_SESSION_ERR {
            guard.invalid_session_flagged = true;
        }
        drop(guard);
        if st == VT_INVALID_SESSION_ERR {
            if let Some(s) = self.session.as_mut() {
                s.skip_complete_on_drop = true;
            }
            self.session = None;
        }
    }

    /// Pulls every completed async encoded frame and fills in IDR inline parameter sets.
    pub fn drain_completed_outputs(&mut self) -> Vec<Result<ZeroCopyEncodedOutput, AppError>> {
        let raw_items: Vec<Result<ZeroCopyEncodedOutput, OsStatus>> = self
            .shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .completed_outputs
            .drain(..)
            .collect();

        let mut results = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            match item {
                Ok(mut out_pkt) => {
                    let summary = self
                        .param_cache
                        .inspect_and_update(self.codec, &out_pkt.payload);
                    self.param_cache.ensure_parameter_sets_on_idr(
                        self.codec,
                        summary,
                        &mut out_pkt.payload,
                    );
                    out_pkt.meta.is_keyframe |= summary.has_idr;
                    out_pkt.meta.is_hdr10 = self.is_hdr10;
                    out_pkt.meta.is_chroma_444 = self.actual_chroma_444;
                    results.push(Ok(out_pkt));
                }
                Err(status) => {
                    if status == VT_INVALID_SESSION_ERR {
                        if let Some(s) = self.session.as_mut() {
                            s.skip_complete_on_drop = true;
                        }
                        self.session = None;
                    }
                    results.push(Err(AppError::Media(format!(
                        "VideoToolbox zero-copy async callback error: OSStatus={status}"
                    ))));
                }
            }
        }
        results
    }
}
