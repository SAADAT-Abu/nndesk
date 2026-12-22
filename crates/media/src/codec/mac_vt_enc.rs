//! macOS native VideoToolbox hardware low-latency video encoder (H.264 / HEVC, supporting 4:2:0,
//! 4:4:4 and 10-bit):
//! the CPU `CapturedFrame` compatibility entry (implementing the `VideoEncoder` port), sharing the
//! Apple Silicon 2.4x speedup config of `mac_vt_session`,
//! and exporting `mac_vt_zero_copy`, the zero-copy hardware encode module that takes
//! `CVPixelBufferRef` `IOSurface` directly.
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

#[path = "mac_vt_session.rs"]
pub(crate) mod mac_vt_session;
#[path = "mac_vt_zero_copy.rs"]
pub mod mac_vt_zero_copy;

use std::{
    ffi::c_void,
    ptr,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, info, warn};

pub use mac_vt_zero_copy::{MacVtZeroCopyEncoder, ZeroCopyEncodedOutput, ZeroCopyEncoderWakeFn};

use self::mac_vt_session::{
    VtCompressionSessionGuard, apply_vt_rate_and_fps, build_configured_vt_session,
    build_force_keyframe_options, validate_vt_encoder_config,
};
use crate::codec::{
    annex_b::ParameterSetCache,
    mac_vt_ffi::{
        CM_TIME_INVALID, CfDictBuilder, CmSampleBufferRef, OsStatus, cm_time_make,
        create_pixel_buffer_from_frame, mac_vt_sample::decode_vt_encoded_sample_to_annex_b,
        vt_compression_session_complete_frames, vt_compression_session_encode_frame,
    },
    mac_vt_policy::VtEncodeSeqGate,
};

/// Synchronous wait cap for the single-frame encode callback, so a driver fault cannot make the
/// encode thread wait forever.
const VT_ENCODE_TIMEOUT: Duration = Duration::from_secs(1);

/// Synchronization state carrier between the encode output callback and the thread calling
/// `encode()`.
struct EncodeCallbackInner {
    seq_gate: VtEncodeSeqGate,
    ready: bool,
    failed: bool,
    error_detail: Option<String>,
    idr_out: bool,
    need_idr: bool,
    annexb: Vec<u8>,
    last_format_ptr: usize,
}

struct EncodeCallbackState {
    mutex: Mutex<EncodeCallbackInner>,
    cv: Condvar,
}

impl EncodeCallbackState {
    /// Creates the in-flight callback synchronization state for a single frame.
    fn new() -> Self {
        Self {
            mutex: Mutex::new(EncodeCallbackInner {
                seq_gate: VtEncodeSeqGate::new(),
                ready: false,
                failed: false,
                error_detail: None,
                idr_out: false,
                need_idr: false,
                annexb: Vec::with_capacity(256 * 1024),
                last_format_ptr: 0,
            }),
            cv: Condvar::new(),
        }
    }
}

/// macOS VideoToolbox hardware video encoder (implementing the generic `VideoEncoder` port).
/// Field order ensures `session` is dropped before `callback_state` (`Invalidate` stops callbacks
/// first, then the state is released).
pub struct MacVtEncoder {
    session: Option<VtCompressionSessionGuard>,
    callback_state: Box<EncodeCallbackState>,
    codec: VideoCodecKind,
    config: EncoderConfig,
    low_latency_active: bool,
    flush_each_frame: bool,
    using_hardware: bool,
    constrained_baseline: bool,
    is_hdr10: bool,
    actual_chroma_444: bool,
    frame_index: u64,
    force_next_keyframe: bool,
    yuv_scratch: Vec<u8>,
    param_cache: ParameterSetCache,
}

// SAFETY: `MacVtEncoder` is operated exclusively by a single encode thread, and the callback shared
// state is fully protected by `Mutex + Condvar`.
unsafe impl Send for MacVtEncoder {}

impl MacVtEncoder {
    /// Creates and initializes the macOS VideoToolbox hardware encoder (supporting H.264 / HEVC and
    /// HEVC 4:4:4).
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// The H.264 profile is decided before the session is created, avoiding rebuilding the hardware
    /// session after initialization and making profile failures invisible.
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        validate_vt_encoder_config(codec, &config)?;

        let mut encoder = Self {
            session: None,
            callback_state: Box::new(EncodeCallbackState::new()),
            codec,
            config,
            low_latency_active: false,
            flush_each_frame: false,
            using_hardware: false,
            constrained_baseline: codec == VideoCodecKind::H264
                && profile_hint == H264ProfileHint::ConstrainedBaseline,
            is_hdr10: false,
            actual_chroma_444: false,
            frame_index: 0,
            force_next_keyframe: true,
            yuv_scratch: Vec::new(),
            param_cache: ParameterSetCache::new(),
        };
        encoder.rebuild_session()?;
        Ok(encoder)
    }

    /// Switches the H.264 Profile compatibility hint (Baseline when the peer only has OpenH264
    /// software decoding).
    pub fn set_constrained_baseline(&mut self, constrained_baseline: bool) -> Result<(), AppError> {
        if self.codec != VideoCodecKind::H264 || self.constrained_baseline == constrained_baseline {
            return Ok(());
        }
        self.constrained_baseline = constrained_baseline;
        self.rebuild_session()
    }

    /// Returns the human-readable display name of the hardware backend.
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "Apple VideoToolbox H.264 Hardware Encoder",
            VideoCodecKind::Hevc if self.actual_chroma_444 => {
                "Apple VideoToolbox HEVC 4:4:4 Hardware Encoder"
            }
            VideoCodecKind::Hevc => "Apple VideoToolbox HEVC Hardware Encoder",
            VideoCodecKind::Av1 => "Apple VideoToolbox AV1",
        }
    }

    /// Returns whether the current session runs in `EnableLowLatencyRateControl` mode.
    pub fn is_low_latency_active(&self) -> bool {
        self.low_latency_active
    }

    /// Returns whether the current session successfully activated `HEVC_Main444_AutoLevel` full
    /// chroma encoding.
    pub fn is_chroma_444_active(&self) -> bool {
        self.actual_chroma_444
    }

    /// Destroys the old session first, then creates a brand-new `VTCompressionSession` from the
    /// current config.
    fn rebuild_session(&mut self) -> Result<(), AppError> {
        self.session = None;
        self.param_cache.clear();
        self.force_next_keyframe = true;

        {
            let mut guard = self
                .callback_state
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.seq_gate.mark_session_rebuilt();
            guard.ready = false;
            guard.failed = false;
            guard.error_detail = None;
            guard.need_idr = false;
            guard.last_format_ptr = 0;
            guard.annexb.clear();
        }

        let refcon = (&raw mut *self.callback_state).cast::<c_void>();
        let configured = build_configured_vt_session(
            self.codec,
            &self.config,
            self.constrained_baseline,
            vt_encode_output_callback,
            refcon,
        )?;
        self.session = Some(configured.guard);
        self.low_latency_active = configured.low_latency_active;
        self.flush_each_frame = configured.flush_each_frame;
        self.using_hardware = configured.using_hardware;
        self.is_hdr10 = configured.is_hdr10;
        self.actual_chroma_444 = configured.actual_chroma_444;

        info!(
            codec = ?self.codec,
            width = self.config.width,
            height = self.config.height,
            fps = self.config.target_fps,
            bitrate_kbps = self.config.bitrate_kbps,
            low_latency = self.low_latency_active,
            chroma_444 = self.actual_chroma_444,
            hdr10 = self.is_hdr10,
            "Apple VideoToolbox 硬件编码器初始化完成"
        );
        Ok(())
    }
}

impl VideoEncoder for MacVtEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.using_hardware
    }

    fn negotiated_config(&self) -> Option<EncoderConfig> {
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
        Some(cfg)
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(AppError::Media(format!(
                "Invalid encoding resolution: {}x{}",
                cfg.width, cfg.height
            )));
        }
        let needs_rebuild = cfg.width != self.config.width
            || cfg.height != self.config.height
            || cfg.color_depth != self.config.color_depth
            || cfg.chroma != self.config.chroma;
        let prev_kbps = self.config.bitrate_kbps;
        self.config = cfg.clone();

        if needs_rebuild || self.session.is_none() {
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

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        let want_baseline = hint == H264ProfileHint::ConstrainedBaseline;
        if let Err(err) = self.set_constrained_baseline(want_baseline) {
            warn!(?hint, "切换 VideoToolbox H.264 Profile 失败：{err}");
        }
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        if frame.width != self.config.width || frame.height != self.config.height {
            let mut resized = self.config.clone();
            resized.width = frame.width;
            resized.height = frame.height;
            self.reconfigure(&resized)?;
        } else {
            let needs_rebuild = self
                .callback_state
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .seq_gate
                .needs_session_rebuild();
            if needs_rebuild || self.session.is_none() {
                self.rebuild_session()?;
            }
        }

        let start = Instant::now();
        let pixel_buffer = create_pixel_buffer_from_frame(
            frame,
            self.is_hdr10,
            self.actual_chroma_444,
            &mut self.yuv_scratch,
        )?;

        let mut force_idr = self.force_next_keyframe;
        let encode_seq = {
            let mut guard = self
                .callback_state
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.need_idr {
                force_idr = true;
            }
            guard.ready = false;
            guard.failed = false;
            guard.error_detail = None;
            guard.idr_out = false;
            guard.annexb.clear();
            guard.seq_gate.begin_frame()
        };

        let frame_options = build_force_keyframe_options(force_idr)?;

        let raw_session = self
            .session
            .as_ref()
            .ok_or_else(|| {
                AppError::Media(
                    "The VideoToolbox encoding session is not initialized yet".to_owned(),
                )
            })?
            .raw;
        let fps = i32::from(self.config.target_fps.max(1));
        // SAFETY: `cm_time_make` is a pure value constructor, and `encode_seq` is only an opaque
        // sequence token.
        let pts = unsafe { cm_time_make(self.frame_index as i64, fps) };
        self.frame_index = self.frame_index.wrapping_add(1);

        // SAFETY: `raw_session` and `pixel_buffer` are valid during the call.
        let encode_status = unsafe {
            let st = vt_compression_session_encode_frame(
                raw_session,
                pixel_buffer.as_mut_ptr(),
                pts,
                CM_TIME_INVALID,
                frame_options
                    .as_ref()
                    .map_or(ptr::null(), CfDictBuilder::as_dict),
                encode_seq as *mut c_void,
                ptr::null_mut(),
            );
            if st == 0 && self.flush_each_frame {
                let _ = vt_compression_session_complete_frames(raw_session, pts);
            }
            st
        };
        drop(frame_options);
        drop(pixel_buffer);

        if encode_status != 0 {
            self.callback_state
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .seq_gate
                .on_timeout();
            if let Some(session) = self.session.as_mut() {
                session.skip_complete_on_drop = true;
            }
            self.session = None;
            return Err(AppError::Media(format!(
                "VTCompressionSessionEncodeFrame failed: OSStatus={encode_status}"
            )));
        }

        let guard = self
            .callback_state
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut guard, timeout) = self
            .callback_state
            .cv
            .wait_timeout_while(guard, VT_ENCODE_TIMEOUT, |st| !st.ready)
            .unwrap_or_else(|p| p.into_inner());
        if timeout.timed_out() && !guard.ready {
            guard.seq_gate.on_timeout();
            drop(guard);
            if let Some(session) = self.session.as_mut() {
                session.skip_complete_on_drop = true;
            }
            self.session = None;
            warn!(
                encode_seq,
                "VideoToolbox 编码输出回调超时（>1s），已销毁失效会话"
            );
            return Err(AppError::Media(
                "The VideoToolbox encoding output callback timed out (>1s)".to_owned(),
            ));
        }

        if guard.failed {
            let detail = guard
                .error_detail
                .clone()
                .unwrap_or_else(|| "Unknown VideoToolbox encoding callback error".to_owned());
            let should_recreate = detail.contains("-12903");
            if should_recreate {
                guard.seq_gate.on_timeout();
                guard.need_idr = true;
            }
            drop(guard);
            if should_recreate {
                if let Some(session) = self.session.as_mut() {
                    session.skip_complete_on_drop = true;
                }
                self.session = None;
                self.force_next_keyframe = true;
            }
            return Err(AppError::Media(detail));
        }

        out.extend_from_slice(&guard.annexb);
        let idr_out = guard.idr_out;
        if idr_out {
            guard.need_idr = false;
            self.force_next_keyframe = false;
        }
        drop(guard);

        let summary = self.param_cache.inspect_and_update(self.codec, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(self.codec, summary, out);

        Ok(EncodedPacketMeta {
            is_keyframe: idr_out || summary.has_idr,
            encode_time_us: start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.is_hdr10,
            is_chroma_444: self.actual_chroma_444,
        })
    }
}

/// VideoToolbox C encode output callback: checks the monotonic `encode_seq` to filter late old
/// frames and converts to Annex-B.
unsafe extern "C" fn vt_encode_output_callback(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    let callback_seq = source_frame_ref_con as usize;
    // SAFETY: `output_callback_ref_con` points at the heap-stable address of
    // `MacVtEncoder::callback_state`.
    let state = unsafe { &*output_callback_ref_con.cast::<EncodeCallbackState>() };
    let mut guard = state.mutex.lock().unwrap_or_else(|p| p.into_inner());
    if !guard.seq_gate.accept_callback(callback_seq) {
        debug!(callback_seq, "丢弃迟到旧帧编码回调");
        return;
    }
    guard.ready = true;
    guard.failed = true;
    guard.annexb.clear();

    let mut annexb = std::mem::take(&mut guard.annexb);
    let res = decode_vt_encoded_sample_to_annex_b(status, info_flags, sample_buffer, &mut annexb);
    guard.annexb = annexb;
    match res {
        Ok((is_sync, fmt_addr)) => {
            if !is_sync && guard.last_format_ptr != 0 && fmt_addr != guard.last_format_ptr {
                guard.need_idr = true;
            }
            guard.last_format_ptr = fmt_addr;
            guard.idr_out = is_sync;
            guard.failed = false;
            guard.error_detail = None;
        }
        Err(err) => {
            guard.annexb.clear();
            guard.error_detail = Some(err.to_string());
        }
    }
    drop(guard);
    state.cv.notify_one();
}
