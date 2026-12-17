//! macOS VideoToolbox `IOSurface` 零拷贝异步流水硬件视频编码器（`MacVtZeroCopyEncoder`）：
//! 直接接收 ScreenCaptureKit 或 Metal 面积平均缩小器产出的 `CVPixelBufferRef`（`420v` / `444v` / `P010` / `BGRA`），
//! 全程零 CPU 像素读写；支持 `in_flight <= 2` 异步流水与 `JitEncodeScheduler` EWMA 实时引擎耗时采样、
//! `"HEVC_Main444_AutoLevel"` 4:4:4 编码与回退、`"ThroughputMode" = 5`、`PrioritizeEncodingSpeedOverQuality`
//! 以及 `AllowOpenGOP = false`。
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

/// macOS `CVPixelBufferRef` `IOSurface` 零拷贝硬件编码器（`session` 必在 `shared` 前析构）。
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

// SAFETY: `MacVtZeroCopyEncoder` 由单一专用编码线程独占操作，跨线程回调状态完全受 `Mutex` 保护。
unsafe impl Send for MacVtZeroCopyEncoder {}

impl MacVtZeroCopyEncoder {
    /// 创建零拷贝 VideoToolbox 硬件编码器并绑定可选异步完成唤醒回调。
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

    /// 返回当前编码的视频标准类型。
    pub const fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// 返回当前配置的目标宽高 `(width, height)`。
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// 返回当前硬件会话是否真实运行在 `HEVC_Main444_AutoLevel` 4:4:4 模式。
    pub const fn is_chroma_444_active(&self) -> bool {
        self.actual_chroma_444
    }

    /// 返回 VideoToolbox 会话实际是否使用硬件编码器（宽松 EnableHW 可能落入软件实现）。
    pub const fn is_hardware(&self) -> bool {
        self.using_hardware
    }

    /// 返回会话实际协商落地的色度与色深，供组合根写入权威生效格式而非沿用请求值。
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

    /// 返回当前在途帧数与 JIT 第二帧投递时机裁决结果。
    pub fn poll_jit_submission(&self) -> JitSubmitDecision {
        let now_us = self.shared.now_mono_us();
        self.shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jit
            .poll_submission(now_us)
    }

    /// 返回当前 VideoToolbox 内部在途帧数量。
    pub fn in_flight_count(&self) -> u8 {
        self.shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jit
            .in_flight()
    }

    /// 标记下一帧强制编码带完整参数集的 IDR 关键帧（世代计数器保证丢帧时自动重试）。
    pub fn request_keyframe(&self) {
        let mut guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_key_gen = guard.force_key_gen.wrapping_add(1).max(1);
    }

    /// 返回当前是否存在尚未提交硬件编码的待满足强制 IDR 关键帧请求（用于背压期间豁免 IDR 绝不死锁）。
    pub fn has_pending_keyframe_request(&self) -> bool {
        let guard = self.shared.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_key_gen != guard.satisfied_key_gen
            && guard.force_key_gen != guard.in_flight_key_gen
    }

    /// 动态热重配码率、帧率或分辨率：仅码率/帧率变化时零中断原地更新，形状变化时先拆旧再建新。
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

    /// 先销毁旧 `VTCompressionSession` 排空回调，再创建全新硬件编码会话。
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

    /// 直接将 `IOSurface` 支撑的 `CVPixelBufferRef` 零拷贝异步提交至 `VTCompressionSessionEncodeFrame`。
    ///
    /// # Safety
    /// 调用方须保证非空的 `pixel_buffer` 指向有效的 CoreVideo `CVPixelBuffer` 对象并在本调用返回前保持存活。
    pub unsafe fn submit_pixel_buffer(
        &mut self,
        pixel_buffer: CvPixelBufferRef,
        display_id: u16,
        capture_timestamp_us: u64,
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        if pixel_buffer.is_null() {
            return Err(AppError::Media(
                "零拷贝送编 CVPixelBufferRef 为空".to_owned(),
            ));
        }
        // SAFETY: `pixel_buffer` 由调用方持有有效引用。
        let (pb_w, pb_h) = unsafe {
            (
                cv_pixel_buffer_get_width(pixel_buffer) as u32,
                cv_pixel_buffer_get_height(pixel_buffer) as u32,
            )
        };
        if pb_w == 0 || pb_h == 0 {
            return Err(AppError::Media("零拷贝 CVPixelBuffer 宽高为 0".to_owned()));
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
        // SAFETY: 以微秒刻度构造严格单调递增 `CMTime`。
        let pts = unsafe { cm_time_make(pts_us, 1_000_000) };

        let raw_session = self
            .session
            .as_ref()
            .ok_or_else(|| AppError::Media("零拷贝 VideoToolbox 会话未初始化".to_owned()))?
            .raw;

        // SAFETY: VideoToolbox 在内部对 `pixel_buffer` 自动 `CFRetain` 直至硬件编码完成。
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
                "零拷贝 VTCompressionSessionEncodeFrame 失败：OSStatus={st}"
            )));
        }
        Ok(())
    }

    /// 在 `VTCompressionSessionEncodeFrame` 同步提交失败时回滚在途状态并按需标记失效会话。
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

    /// 拉取所有已完成的异步编码帧并补齐 IDR 内联参数集。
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
                        "VideoToolbox 零拷贝异步回调错误：OSStatus={status}"
                    ))));
                }
            }
        }
        results
    }
}
