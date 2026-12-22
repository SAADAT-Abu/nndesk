//! Window capture and encoding share one thread, and device resources must not migrate across
//! windows.
//! The window encoder shares the same candidate fallback policy as the ordinary primary display,
//! and frame headers must carry the actual encoder type and real color flags.
//! @author kongweiguang

use crate::{
    capture::win_wgc::{WgcGpuFrame, WinWgcWindowCapturer},
    codec::{
        EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFactory,
        EncoderSelectionOverride, EncoderSelectionRequest, hw_guard, plan_encoder_candidates,
        probe_admission, win_mf_enc::MfHardwareEncoder, win_mf_enc_vram::VramEncoderBackend,
        win_nvenc_native::NvencNativeEncoder,
    },
};
use nndesk_application::{
    AppError, ShutdownDeadline, WindowCaptureOutcome as Outcome, WindowCaptureTarget,
    WindowCapturer, WindowDiscoveryPort,
    ports::media::{
        CapturedFrame, EncodedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint,
        VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Maximum number of automatic retries after a window media failure, avoiding an endless
/// once-per-second rebuild loop when hardware is unavailable for a long time.
pub const MAX_WINDOW_MEDIA_RETRIES: u8 = 2;

/// Returns whether a window media failure still allows one more retry under the backoff policy.
pub const fn window_media_retry_allowed(status: &WindowMediaStatus, failed_attempts: u8) -> bool {
    matches!(status, WindowMediaStatus::Failed) && failed_attempts < MAX_WINDOW_MEDIA_RETRIES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMediaStatus {
    Minimized,
    Closed,
    Denied,
    Failed,
    Resized(u32, u32),
}

pub struct WindowMediaSpec {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub target: WindowCaptureTarget,
    pub slot: u16,
    pub codec: VideoCodecKind,
    pub hardware: bool,
    pub vram: bool,
    pub config: EncoderConfig,
    /// The peer's H.264 profile requirement, which must be passed consistently at startup and on
    /// fallback to H.264.
    pub h264_profile_hint: H264ProfileHint,
    /// Set of codec standards the peer supports, used to trim fallback candidates.
    pub peer_supported_codecs: Vec<VideoCodecKind>,
    /// Candidate construction override injected only for tests/diagnostics; production must be
    /// `None`.
    pub encoder_override: Option<EncoderSelectionOverride>,
    pub send: Box<dyn Fn(EncodedFrame) -> bool + Send>,
    pub status: Box<dyn Fn(WindowMediaStatus) + Send>,
    pub allowed: Box<dyn Fn() -> bool + Send>,
}

struct Control {
    stop: AtomicBool,
    idr: AtomicBool,
    idle: AtomicBool,
    config: Mutex<EncoderConfig>,
}

pub struct WindowMediaRunner {
    control: Arc<Control>,
    worker: Option<JoinHandle<()>>,
}

impl WindowMediaRunner {
    /// Device initialization happens on a dedicated thread, and failure is reported only for the
    /// current binding without affecting other encoders on the connection.
    pub fn spawn(spec: WindowMediaSpec) -> Result<Self, AppError> {
        let control = Arc::new(Control {
            stop: false.into(),
            idr: true.into(),
            idle: false.into(),
            config: Mutex::new(spec.config.clone()),
        });
        let state = control.clone();
        let worker = thread::Builder::new()
            .name(format!("app-video-{}", spec.slot))
            .spawn(move || {
                let com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let status = run(&spec, &state).unwrap_or_else(|error| {
                    tracing::warn!(%error, "窗口编码失败");
                    WindowMediaStatus::Failed
                });
                if !state.stop.load(Ordering::Acquire) {
                    (spec.status)(status);
                }
                drop(spec);
                drop(com_scope);
            })
            .map_err(|error| AppError::Media(error.to_string()))?;
        Ok(Self {
            control,
            worker: Some(worker),
        })
    }

    /// Queries whether the worker thread has exited; an exited instance must not pose as a
    /// recoverable Runner through reconfigure.
    pub fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// Keeps only the latest budget, so stale backlogged ABR decisions cannot override the value
    /// after a hot switch.
    pub fn reconfigure(&self, config: EncoderConfig) {
        *self
            .control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = config;
    }

    /// The encoder can be woken to resend the cached frame even while still.
    pub fn request_idr(&self) {
        self.control.idr.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    /// The connection may only freeze ABR when every window is still.
    pub fn idle(&self) -> bool {
        self.control.idle.load(Ordering::Acquire)
    }

    /// Output is blocked first and then the pacer woken, detaching the thread on timeout to avoid
    /// waiting twice on drop.
    pub fn shutdown(&mut self) -> Result<(), AppError> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(());
        };
        self.control.stop.store(true, Ordering::Release);
        worker.thread().unpark();
        let result = super::join_with_deadline(
            &mut self.worker,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            "window encoder",
        );
        if result.is_err() {
            self.worker.take();
        }
        result
    }
}

impl Drop for WindowMediaRunner {
    /// Abnormal exits also revoke the send permit, preventing continuous background capture.
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::error!(%error, "窗口媒体回收失败");
        }
    }
}

enum Encoder {
    Gpu(VramEncoderBackend),
    Cpu(Box<dyn VideoEncoder>),
}

impl Encoder {
    fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Gpu(gpu) => gpu.kind(),
            Self::Cpu(cpu) => cpu.kind(),
        }
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Gpu(gpu) => gpu.reconfigure(cfg),
            Self::Cpu(cpu) => cpu.reconfigure(cfg),
        }
    }
}

enum Frame {
    Gpu(WgcGpuFrame),
    Cpu(CapturedFrame),
}

struct BuiltWindowEncoder {
    encoder: Encoder,
    effective: EffectiveVideoFormat,
}

/// Window candidate selector: advances in the shared policy order, releasing the old encoder before
/// requesting the next candidate when the VRAM path fails.
struct WindowEncoderPicker {
    candidates: Vec<EncoderCandidate>,
    cursor: usize,
    profile_hint: H264ProfileHint,
    override_ctor: Option<EncoderSelectionOverride>,
    allow_gpu: bool,
}

impl WindowEncoderPicker {
    fn new(spec: &WindowMediaSpec) -> Self {
        let request = EncoderSelectionRequest::new(
            spec.codec,
            spec.config.clone(),
            spec.hardware,
            spec.peer_supported_codecs.clone(),
            spec.h264_profile_hint,
        );
        Self {
            candidates: plan_encoder_candidates(&request),
            cursor: 0,
            profile_hint: spec.h264_profile_hint,
            override_ctor: spec.encoder_override.clone(),
            allow_gpu: spec.vram,
        }
    }

    /// Returns the next available window encoder; every failure releases the requested resources
    /// before trying the next candidate.
    fn next(
        &mut self,
        config: &EncoderConfig,
        allow_gpu: bool,
    ) -> Result<BuiltWindowEncoder, AppError> {
        let mut last_error = None;
        while self.cursor < self.candidates.len() {
            let mut candidate = self.candidates[self.cursor].clone();
            self.cursor += 1;
            // Resolution and frame rate/bitrate come from the latest hot reconfiguration, while the
            // color format keeps the candidate chain's normalized result.
            candidate.config.width = (config.width & !1).max(2);
            candidate.config.height = (config.height & !1).max(2);
            candidate.config.target_fps = config.target_fps.max(1);
            candidate.config.bitrate_kbps = config.bitrate_kbps.max(1);

            if candidate.backend == EncoderBackendChoice::Hardware
                && allow_gpu
                && self.allow_gpu
                && self.override_ctor.is_none()
                && let Some(built) = build_gpu_encoder(&candidate, self.profile_hint)
            {
                return Ok(built);
            }

            let built = match &self.override_ctor {
                Some(ctor) => ctor(&candidate),
                None => match candidate.backend {
                    EncoderBackendChoice::Hardware => {
                        EncoderFactory::create_hardware(candidate.codec, candidate.config.clone())
                    }
                    EncoderBackendChoice::OpenH264Software => {
                        EncoderFactory::create_software_h264(candidate.config.clone())
                    }
                },
            };
            match built {
                Ok((backend, mut encoder)) => {
                    let wants_hw = candidate.backend == EncoderBackendChoice::Hardware;
                    let hw_ok = if wants_hw {
                        backend.is_hardware() && encoder.is_hardware()
                    } else {
                        !backend.is_hardware() && !encoder.is_hardware()
                    };
                    if encoder.kind() != candidate.codec || !hw_ok {
                        tracing::warn!(
                            requested = ?candidate.codec,
                            produced = ?encoder.kind(),
                            backend = ?backend,
                            is_hardware = encoder.is_hardware(),
                            "窗口候选编码器类型或硬软属性不符，释放后继续下一候选"
                        );
                        drop(encoder);
                        continue;
                    }
                    if candidate.codec == VideoCodecKind::H264 {
                        encoder.set_h264_profile_hint(self.profile_hint);
                    }
                    let mut effective =
                        EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
                    effective.hw_accelerated = backend.is_hardware() && encoder.is_hardware();
                    return Ok(BuiltWindowEncoder {
                        encoder: Encoder::Cpu(encoder),
                        effective,
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        codec = ?candidate.codec,
                        backend = ?candidate.backend,
                        "窗口编码器候选失败，尝试下一候选：{err}"
                    );
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            AppError::Media(format!(
                "No usable {:?} encoder for the window; all mutually supported candidates are exhausted",
                config.color_depth
            ))
        }))
    }
}

/// Unified construction order of the single-app window GPU path: native NVENC is only tried when
/// the global shield, codec admission and DLL availability all allow it,
/// and when not admitted or construction fails it falls back independently to the MF hardware
/// encoder, never dropping the MF path because native refused.
pub fn try_build_window_gpu_backend<T>(
    codec: VideoCodecKind,
    native_admitter: impl FnOnce(VideoCodecKind) -> bool,
    create_native: impl FnOnce() -> Option<T>,
    create_mf: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if native_admitter(codec)
        && let Some(native) = create_native()
    {
        return Some(native);
    }
    create_mf()
}

/// Tries to build the VRAM zero-copy hardware backend; on failure the caller continues with the
/// CPU-input hardware candidate of the same codec.
fn build_gpu_encoder(
    candidate: &EncoderCandidate,
    profile_hint: H264ProfileHint,
) -> Option<BuiltWindowEncoder> {
    if !hw_guard::is_hardware_codec_allowed()
        || !matches!(candidate.codec, VideoCodecKind::H264 | VideoCodecKind::Hevc)
    {
        return None;
    }
    let mut effective = EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
    effective.hw_accelerated = true;
    try_build_window_gpu_backend(
        candidate.codec,
        probe_admission::should_try_native_nvenc,
        || {
            probe_admission::try_create_native_nvenc_if_admitted(candidate.codec, || {
                NvencNativeEncoder::new_with_profile_hint(
                    candidate.codec,
                    candidate.config.clone(),
                    profile_hint,
                )
            })
            .and_then(Result::ok)
            .map(|native| BuiltWindowEncoder {
                encoder: Encoder::Gpu(VramEncoderBackend::NativeNvenc(Box::new(native))),
                effective,
            })
        },
        || {
            MfHardwareEncoder::new_with_profile_hint(
                candidate.codec,
                candidate.config.clone(),
                profile_hint,
            )
            .ok()
            .filter(|media| media.supports_vram_input())
            .map(|media| BuiltWindowEncoder {
                encoder: Encoder::Gpu(VramEncoderBackend::Mf(Box::new(media))),
                effective,
            })
        },
    )
}

/// Builds the video frame header the window actually sends: the codec matches the actual encoder
/// exactly, and H.264 never outputs HDR/4:4:4 flags.
pub fn window_video_frame_header(
    sequence: u64,
    timestamp: u64,
    slot: u16,
    codec: VideoCodecKind,
    effective: &EffectiveVideoFormat,
    meta: EncodedPacketMeta,
    payload_len: u32,
) -> VideoFrameHeader {
    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if meta.is_keyframe {
        flags = flags.with(FrameFlags::KEY_FRAME);
    }
    if codec == VideoCodecKind::Hevc {
        if meta.is_hdr10 && effective.color_depth == ColorDepth::Bit10 {
            flags = flags.with(FrameFlags::HDR10);
        }
        if meta.is_chroma_444 && effective.chroma == ChromaSubsampling::Yuv444 {
            flags = flags.with(FrameFlags::CHROMA_444);
        }
    }
    VideoFrameHeader::new(
        sequence,
        timestamp,
        slot,
        WireVideoCodec::from_domain(codec),
        flags,
        payload_len,
    )
    .with_encode_time_us(meta.encode_time_us)
}

/// Test-only CPU candidate selection entry: verifies the shared policy for the window fallback
/// chain and frame header consistency without starting WGC.
#[cfg(windows)]
pub fn select_window_encoder_cpu(
    spec: &WindowMediaSpec,
) -> Result<(EffectiveVideoFormat, Box<dyn VideoEncoder>), AppError> {
    let mut picker = WindowEncoderPicker::new(spec);
    picker.allow_gpu = false;
    let built = picker.next(&spec.config, false)?;
    let encoder: Box<dyn VideoEncoder> = match built.encoder {
        Encoder::Gpu(gpu) => Box::new(gpu),
        Encoder::Cpu(cpu) => cpu,
    };
    Ok((built.effective, encoder))
}

/// Unifies the lifecycle signals of both frame lease kinds; device loss never turns into screen
/// capture.
fn capture<Raw>(
    outcome: Outcome<Raw>,
    wrap: impl FnOnce(Raw) -> Frame,
) -> Result<Option<Frame>, WindowMediaStatus> {
    match outcome {
        Outcome::Frame(frame) => Ok(Some(wrap(frame))),
        Outcome::Timeout => Ok(None),
        Outcome::WindowMinimized => Err(WindowMediaStatus::Minimized),
        Outcome::WindowClosed => Err(WindowMediaStatus::Closed),
        Outcome::AccessDeniedOrUac => Err(WindowMediaStatus::Denied),
        Outcome::NeedsRecreate => Err(WindowMediaStatus::Failed),
    }
}

/// Builds the WGC capturer matching the current encoder's GPU sharing requirement; when replacing
/// the encoder the old capturer is released first.
fn create_capturer(
    spec: &WindowMediaSpec,
    encoder: &Encoder,
) -> Result<WinWgcWindowCapturer, AppError> {
    let device = match encoder {
        Encoder::Gpu(gpu) => gpu.d3d11_device().cloned(),
        Encoder::Cpu(_) => None,
    };
    let mut capturer = WinWgcWindowCapturer::new(spec.discovery.clone(), device);
    let media_error =
        |error: nndesk_application::WindowCaptureError| AppError::Media(error.to_string());
    capturer.attach(spec.target.clone()).map_err(media_error)?;
    Ok(capturer)
}

/// Releases the old encoder and capturer before installing the next candidate, so hardware session
/// slots are returned before being requested.
fn replace_encoder(
    spec: &WindowMediaSpec,
    picker: &mut WindowEncoderPicker,
    encoder: &mut Option<Encoder>,
    capturer: &mut Option<WinWgcWindowCapturer>,
    config: &EncoderConfig,
    allow_gpu: bool,
    last: &mut Option<Frame>,
) -> Result<EffectiveVideoFormat, AppError> {
    encoder.take();
    capturer.take();
    // After the old and new encoder input domains change, old textures/CPU frames are never reused,
    // and the new capturer's first frame must be awaited.
    *last = None;
    let built = picker.next(config, allow_gpu)?;
    let new_capturer = create_capturer(spec, &built.encoder)?;
    *encoder = Some(built.encoder);
    *capturer = Some(new_capturer);
    Ok(built.effective)
}

/// Each binding accepts only one physical size, and a new size can only enter the video queue after
/// the orchestrator reassigns the slot.
fn run(spec: &WindowMediaSpec, control: &Control) -> Result<WindowMediaStatus, AppError> {
    let mut picker = WindowEncoderPicker::new(spec);
    let initial = picker.next(&spec.config, true)?;
    let mut encoder = Some(initial.encoder);
    let mut effective = initial.effective;
    let mut capturer = Some(create_capturer(
        spec,
        encoder.as_ref().expect("窗口编码器刚安装"),
    )?);
    let mut last: Option<Frame> = None;

    // The initial VRAM encoder depends on GPU sharing; when the capturer does not support it, the
    // hardware session is released first, then it falls back to the CPU-input hardware candidate of
    // the same codec.
    if matches!(encoder.as_ref(), Some(Encoder::Gpu(_)))
        && capturer
            .as_ref()
            .is_some_and(|cap| !cap.supports_gpu_sharing())
    {
        encoder.take();
        capturer.take();
        picker.allow_gpu = false;
        picker.cursor = 0;
        let built = picker.next(&spec.config, false).map_err(|err| {
            AppError::Media(format!(
                "Window GPU sharing is unavailable and the CPU encoding fallback failed: {err}"
            ))
        })?;
        effective = built.effective;
        capturer = Some(create_capturer(spec, &built.encoder)?);
        encoder = Some(built.encoder);
    }

    let mut current = spec.config.clone();
    // The current config persists the format actually in effect, and later ABR/Resize must not
    // write a rejected 4:4:4/10-bit back into the encoder.
    current.chroma = effective.chroma;
    current.color_depth = effective.color_depth;
    let mut sequence = 0u64;
    let mut last_change = Instant::now();
    let mut next = Instant::now();
    let mut consecutive_encode_errors = 0u32;
    let mut consecutive_empty_outputs = 0u32;

    while !control.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next && !control.idr.load(Ordering::Acquire) {
            thread::park_timeout(next - now);
            continue;
        }
        if !(spec.allowed)() {
            return Ok(WindowMediaStatus::Denied);
        }
        let mut desired = control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // Normalizes a hot reconfiguration request to the encode format currently in effect, while
        // keeping the new budget/size/frame rate.
        desired.chroma = effective.chroma;
        desired.color_depth = effective.color_depth;
        if desired != current {
            let reconfigured = encoder
                .as_mut()
                .expect("窗口编码器有效")
                .reconfigure(&desired)
                .is_ok();
            if reconfigured {
                current = desired;
                consecutive_encode_errors = 0;
            } else {
                tracing::warn!("窗口编码器热重配失败，切换至下一候选");
                match replace_encoder(
                    spec,
                    &mut picker,
                    &mut encoder,
                    &mut capturer,
                    &desired,
                    true,
                    &mut last,
                ) {
                    Ok(next_effective) => {
                        effective = next_effective;
                        current = desired;
                        current.chroma = effective.chroma;
                        current.color_depth = effective.color_depth;
                        consecutive_empty_outputs = 0;
                        consecutive_encode_errors = 0;
                        control.idr.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        tracing::warn!("窗口编码器热重配失败且候选已耗尽：{err}");
                        return Ok(WindowMediaStatus::Failed);
                    }
                }
            }
        }
        next = now + Duration::from_secs_f64(1.0 / f64::from(current.target_fps.max(1)));
        let active = encoder.as_ref().expect("窗口编码器有效");
        let active_is_gpu = matches!(active, Encoder::Gpu(_));
        let result = match active_is_gpu {
            true => capture(
                capturer
                    .as_mut()
                    .expect("窗口采集器有效")
                    .capture_next_gpu(16)
                    .map_err(|error| AppError::Media(error.to_string()))?,
                Frame::Gpu,
            ),
            false => capture(
                capturer
                    .as_mut()
                    .expect("窗口采集器有效")
                    .capture_next(16)
                    .map_err(|error| AppError::Media(error.to_string()))?,
                Frame::Cpu,
            ),
        };
        let frame = match result {
            Ok(frame) => frame,
            Err(status) => return Ok(status),
        };
        let force = control.idr.swap(false, Ordering::AcqRel);
        let changed = match (&last, &frame) {
            (_, None) => false,
            (Some(Frame::Cpu(old)), Some(Frame::Cpu(new))) => old.data != new.data,
            (Some(Frame::Gpu(_)), Some(Frame::Gpu(_))) => true,
            _ => true,
        };
        if changed {
            last_change = now;
            last = frame;
        }
        control.idle.store(
            last_change.elapsed() >= Duration::from_millis(500),
            Ordering::Release,
        );
        if !changed && !force {
            continue;
        }
        let Some(frame) = &last else {
            control.idr.store(force, Ordering::Release);
            continue;
        };
        let (width, height, timestamp) = match frame {
            Frame::Cpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
            Frame::Gpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
        };
        if (width, height) != (current.width, current.height) {
            return Ok(WindowMediaStatus::Resized(width, height));
        }
        let mut payload = Vec::new();
        let active = encoder.as_mut().expect("窗口编码器有效");
        let meta = match (active, frame, force) {
            (Encoder::Gpu(gpu), Frame::Gpu(raw), force) => {
                if force {
                    gpu.request_keyframe();
                }
                gpu.encode_d3d11_texture(raw.texture(), timestamp, &mut payload)
            }
            (Encoder::Cpu(cpu), Frame::Cpu(raw), force) => {
                if force {
                    cpu.request_keyframe();
                }
                cpu.encode(raw, &mut payload)
            }
            _ => {
                return Err(AppError::Media(
                    "The window capture frame type does not match the current encoder".to_owned(),
                ));
            }
        };
        let meta = match meta {
            Ok(meta) if !payload.is_empty() => {
                consecutive_encode_errors = 0;
                consecutive_empty_outputs = 0;
                meta
            }
            Ok(_) => {
                // An MFT async output timeout returns an empty Ok packet; continuously accepting
                // input without usable output for a long time is treated as a silent hang.
                consecutive_empty_outputs = consecutive_empty_outputs.saturating_add(1);
                if consecutive_empty_outputs >= 3 {
                    match replace_encoder(
                        spec,
                        &mut picker,
                        &mut encoder,
                        &mut capturer,
                        &current,
                        false,
                        &mut last,
                    ) {
                        Ok(next_effective) => {
                            effective = next_effective;
                            current.chroma = effective.chroma;
                            current.color_depth = effective.color_depth;
                            consecutive_empty_outputs = 0;
                            control.idr.store(true, Ordering::Release);
                            continue;
                        }
                        Err(switch_err) => {
                            tracing::warn!("窗口编码器连续无输出且候选耗尽：{switch_err}");
                            return Ok(WindowMediaStatus::Failed);
                        }
                    }
                }
                control.idr.store(true, Ordering::Release);
                continue;
            }
            Err(err) => {
                consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                tracing::warn!(
                    errors = consecutive_encode_errors,
                    "窗口单帧编码失败：{err}"
                );
                if consecutive_encode_errors >= super::DECODER_REBUILD_ERROR_THRESHOLD {
                    match replace_encoder(
                        spec,
                        &mut picker,
                        &mut encoder,
                        &mut capturer,
                        &current,
                        false,
                        &mut last,
                    ) {
                        Ok(next_effective) => {
                            effective = next_effective;
                            current.chroma = effective.chroma;
                            current.color_depth = effective.color_depth;
                            consecutive_empty_outputs = 0;
                            consecutive_encode_errors = 0;
                            control.idr.store(true, Ordering::Release);
                            continue;
                        }
                        Err(switch_err) => {
                            tracing::warn!("窗口编码器候选已耗尽：{switch_err}");
                            return Ok(WindowMediaStatus::Failed);
                        }
                    }
                }
                control.idr.store(true, Ordering::Release);
                continue;
            }
        };
        if control.stop.load(Ordering::Acquire) {
            continue;
        }
        // A lock screen or secure desktop switch may happen between encode completion and
        // enqueueing, so authorization must be rechecked right at the door without delivering stale
        // frames.
        if !(spec.allowed)() {
            return Ok(WindowMediaStatus::Denied);
        }
        let active_kind = encoder.as_ref().expect("窗口编码器有效").kind();
        let header = window_video_frame_header(
            sequence,
            timestamp,
            spec.slot,
            active_kind,
            &effective,
            meta,
            payload.len() as u32,
        );
        sequence = sequence.saturating_add(1);
        if !(spec.send)(EncodedFrame { header, payload }) {
            control.idr.store(true, Ordering::Release);
        }
    }
    Ok(WindowMediaStatus::Closed)
}
