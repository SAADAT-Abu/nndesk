//! Low-latency H.264 software encoder and decoder fallback based on `openh264 0.9.10`,
//! providing a stable, reliable seamless fallback when hardware acceleration is unavailable,
//! initialization fails, or there is no GPU.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, DecodedFrame, EncodedFrame, EncodedPacketMeta, EncoderConfig,
        H264ProfileHint, PixelFormat, VideoDecoder, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use openh264::{
    OpenH264API, Timestamp,
    decoder::{Decoder, DecoderConfig, Flush},
    encoder::{
        BitRate, Complexity, Encoder, EncoderConfig as Oh264Config, FrameRate, FrameType,
        IntraFramePeriod, RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
    },
    formats::{YUVSlices, YUVSource},
};

use crate::{
    codec::{annex_b::ParameterSetCache, clamp_encoder_bitrate_bps, clamp_encoder_bitrate_kbps},
    color::{
        ColorSpace, I420Layout, Nv12Layout, bgra_to_i420_into, i420_planes_to_bgra_into,
        nv12_to_i420_into,
    },
};

/// Minimum time cooldown window (2 seconds) before a bitrate-only change triggers an OpenH264
/// rebuild, preventing IDR storms from 250ms ABR polling.
pub const OPENH264_REBUILD_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// Relative bitrate increase threshold (25%) for a bitrate-only change to trigger an OpenH264
/// rebuild, suppressing IDR storms from ABR probing upward.
pub const OPENH264_REBUILD_BITRATE_RATIO_PERCENT: u64 = 25;

/// Decides whether the OpenH264 software encoder should rebuild its underlying instance given the
/// new config and time since the last rebuild:
/// - a resolution or frame rate change must rebuild immediately;
/// - before the cooldown ends a bitrate change does not rebuild; after it ends any normalized
///   bitrate decrease must converge;
/// - a bitrate increase still requires a relative gain of >=25%, and an unchanged bitrate does not
///   rebuild, avoiding IDR storms from ABR probing upward.
///
/// Constraint: both kbps values are normalized by the production bitrate contract before comparing,
/// so 0/out-of-range configs do not misjudge the relative change.
pub fn should_rebuild_openh264(
    current: &EncoderConfig,
    next: &EncoderConfig,
    elapsed_since_rebuild: Duration,
) -> bool {
    if current.width != next.width
        || current.height != next.height
        || current.target_fps != next.target_fps
    {
        return true;
    }
    if elapsed_since_rebuild < OPENH264_REBUILD_MIN_INTERVAL {
        return false;
    }
    let cur_kbps = u64::from(clamp_encoder_bitrate_kbps(current.bitrate_kbps));
    let next_kbps = u64::from(clamp_encoder_bitrate_kbps(next.bitrate_kbps));
    if next_kbps < cur_kbps {
        return true;
    }
    if next_kbps > cur_kbps {
        let diff_kbps = next_kbps - cur_kbps;
        return diff_kbps.saturating_mul(100)
            >= cur_kbps.saturating_mul(OPENH264_REBUILD_BITRATE_RATIO_PERCENT);
    }
    false
}

/// Returns whether two configs are already equivalent in the dimensions OpenH264 actually consumes.
///
/// Only resolution, frame rate and normalized bitrate are compared, ignoring fields this backend
/// does not consume such as chroma; used to safely clear
/// a meaningless pending config when not rebuilding, while preventing floor-equivalent configs like
/// 0/32/64 kbps from repeatedly triggering pointless rebuilds.
fn openh264_configs_equivalent(current: &EncoderConfig, next: &EncoderConfig) -> bool {
    current.width == next.width
        && current.height == next.height
        && current.target_fps == next.target_fps
        && clamp_encoder_bitrate_kbps(current.bitrate_kbps)
            == clamp_encoder_bitrate_kbps(next.bitrate_kbps)
}

/// OpenH264-based low-latency software H.264 encoder, reusing an internal I420 scratch buffer to
/// remove per-frame heap allocation in steady state.
pub struct OpenH264Encoder {
    encoder: Encoder,
    config: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    color_space: ColorSpace,
    i420_scratch: Vec<u8>,
    force_next_keyframe: bool,
    param_cache: ParameterSetCache,
    last_rebuild_at: Instant,
    rebuild_count: u64,
    /// The latest bitrate config within the cooldown window; the encode loop flushes it once 2s
    /// have passed, so bitrate decrease requests are not dropped.
    pending_config: Option<EncoderConfig>,
}

impl OpenH264Encoder {
    /// Creates the OpenH264 software encoder with low-latency real-time screen sharing parameters.
    pub fn new(config: EncoderConfig) -> Result<Self, AppError> {
        let encoder = build_openh264_encoder(&config)?;
        Ok(Self {
            encoder,
            config,
            h264_profile_hint: H264ProfileHint::ConstrainedBaseline,
            color_space: ColorSpace::Bt709Limited,
            i420_scratch: Vec::new(),
            force_next_keyframe: true,
            param_cache: ParameterSetCache::new(),
            last_rebuild_at: Instant::now(),
            rebuild_count: 1,
            pending_config: None,
        })
    }

    /// Returns a snapshot of the underlying encoder config currently in effect (updated only after
    /// an actual rebuild, so the accumulated bitrate offset converges accurately).
    pub fn active_config(&self) -> &EncoderConfig {
        &self.config
    }

    /// Returns the currently recorded H.264 profile hint.
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// Returns the total number of underlying instantiations since this encoder was created
    /// (initially 1), for diagnostics and external regression tests checking the debounce logic.
    pub fn rebuild_count(&self) -> u64 {
        self.rebuild_count
    }

    /// Returns the latest config waiting to take effect within the cooldown window; returns `None`
    /// when no deferred request exists.
    pub fn pending_config(&self) -> Option<&EncoderConfig> {
        self.pending_config.as_ref()
    }

    /// Runs the debounced reconfiguration at monotonic timestamp `now`: shape changes rebuild
    /// immediately, while bitrate changes within the cooldown only record the latest value.
    ///
    /// Trade-off: skipped rebuilds, debounced rejections of bitrate increases and underlying build
    /// failures all keep the latest pending, ensuring bitrate decrease requests eventually
    /// converge;
    /// pending is cleared only after a successful actual rebuild, or when the new config is already
    /// equivalent to the current one after normalizing by OpenH264's consumed dimensions.
    pub fn reconfigure_at(&mut self, cfg: &EncoderConfig, now: Instant) -> Result<bool, AppError> {
        let elapsed = now.saturating_duration_since(self.last_rebuild_at);
        let shape_changed = self.config.width != cfg.width
            || self.config.height != cfg.height
            || self.config.target_fps != cfg.target_fps;
        if openh264_configs_equivalent(&self.config, cfg) {
            self.pending_config = None;
            return Ok(false);
        }
        if !shape_changed && elapsed < OPENH264_REBUILD_MIN_INTERVAL {
            self.pending_config = Some(cfg.clone());
            return Ok(false);
        }
        if !should_rebuild_openh264(&self.config, cfg, elapsed) {
            self.pending_config = Some(cfg.clone());
            return Ok(false);
        }
        self.pending_config = Some(cfg.clone());
        let encoder = build_openh264_encoder(cfg)?;
        self.encoder = encoder;
        self.config = cfg.clone();
        self.pending_config = None;
        self.force_next_keyframe = true;
        self.param_cache.clear();
        self.last_rebuild_at = now;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
        Ok(true)
    }

    /// Flushes the deferred config at the encode thread's monotonic timestamp; before the cooldown
    /// ends pending is kept, and after 2s the latest value is re-evaluated.
    ///
    /// Constraint: pending is cloned rather than taken early, matching the keep semantics of
    /// `reconfigure_at`, so neither debounced rejections nor build failures
    /// lose the request; this function clears pending only on a successful rebuild or normalized
    /// equivalence.
    pub fn flush_pending_reconfigure_at(&mut self, now: Instant) -> Result<bool, AppError> {
        if now.saturating_duration_since(self.last_rebuild_at) < OPENH264_REBUILD_MIN_INTERVAL {
            return Ok(false);
        }
        let Some(cfg) = self.pending_config.clone() else {
            return Ok(false);
        };
        self.reconfigure_at(&cfg, now)
    }

    /// Builds the `YUVSlices` input view reusing the internal `i420_scratch` buffer (supporting
    /// zero-copy cropping of odd capture resolutions to even alignment).
    fn prepare_i420_input(
        &mut self,
        frame: &CapturedFrame,
        target_w: u32,
        target_h: u32,
    ) -> Result<I420Layout, AppError> {
        if frame.width < target_w || frame.height < target_h {
            return Err(AppError::Media(format!(
                "The OpenH264 input frame size {}x{} is smaller than the target encoding size {target_w}x{target_h}",
                frame.width, frame.height
            )));
        }
        let layout = I420Layout::packed(target_w, target_h)?;
        match frame.pixel_format {
            PixelFormat::Bgra8 => {
                bgra_to_i420_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    self.color_space,
                    &mut self.i420_scratch,
                )?;
            }
            PixelFormat::Nv12 => {
                let nv12_layout =
                    Nv12Layout::with_strides(target_w, target_h, frame.stride, frame.stride)?;
                nv12_to_i420_into(&frame.data, nv12_layout, layout, &mut self.i420_scratch)?;
            }
            PixelFormat::I420 => {
                if frame.width != target_w || frame.height != target_h {
                    return Err(AppError::Media(format!(
                        "OpenH264 I420 input needs positive even dimensions, actual {}x{}",
                        frame.width, frame.height
                    )));
                }
                if frame.data.len() < layout.total_len {
                    return Err(AppError::Media(
                        "The input I420 frame is too short".to_owned(),
                    ));
                }
                self.i420_scratch.clear();
                self.i420_scratch
                    .extend_from_slice(&frame.data[..layout.total_len]);
            }
            other => {
                return Err(AppError::Media(format!(
                    "OpenH264 software encoding does not support pixel format {other:?} yet"
                )));
            }
        }
        Ok(layout)
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        let _ = self.reconfigure_at(cfg, Instant::now())?;
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        // OpenH264 software encoding natively outputs a Constrained Baseline compatible bitstream,
        // and the profile hint is recorded to keep the state semantics uniform.
        self.h264_profile_hint = hint;
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    /// Flushes due deferred reconfigurations before encoding, then runs the normal input conversion
    /// and encode at the current frame size.
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        self.flush_pending_reconfigure_at(started)?;
        if frame.width < 2 || frame.height < 2 {
            return Err(AppError::Media(format!(
                "The OpenH264 input frame resolution is too small: {}x{}",
                frame.width, frame.height
            )));
        }
        let target_w = frame.width & !1;
        let target_h = frame.height & !1;
        if target_w != self.config.width || target_h != self.config.height {
            // A resolution rebuild must inherit the pending bitrate not yet in effect, so the old
            // config cannot overwrite an already requested bitrate decrease.
            let mut next_cfg = self.pending_config.as_ref().unwrap_or(&self.config).clone();
            next_cfg.width = target_w;
            next_cfg.height = target_h;
            self.pending_config = Some(next_cfg.clone());
            let encoder = build_openh264_encoder(&next_cfg)?;
            self.encoder = encoder;
            self.config = next_cfg;
            self.pending_config = None;
            self.param_cache.clear();
            self.force_next_keyframe = true;
            self.last_rebuild_at = started;
            self.rebuild_count = self.rebuild_count.saturating_add(1);
        }
        let layout = self.prepare_i420_input(frame, target_w, target_h)?;

        if self.force_next_keyframe {
            self.encoder.force_intra_frame();
            self.force_next_keyframe = false;
        }

        let (y, rest) = self.i420_scratch.split_at(layout.y_len);
        let (u, v) = rest.split_at(layout.u_len);
        let yuv = YUVSlices::new(
            (y, u, &v[..layout.v_len]),
            (layout.width as usize, layout.height as usize),
            (
                layout.y_stride as usize,
                layout.u_stride as usize,
                layout.v_stride as usize,
            ),
        );
        let timestamp = Timestamp::from_millis(frame.capture_timestamp_us / 1000);
        let bitstream = self
            .encoder
            .encode_at(&yuv, timestamp)
            .map_err(|err| AppError::Media(format!("OpenH264 encoding failed: {err}")))?;

        out.clear();
        bitstream.write_vec(out);

        let summary = self
            .param_cache
            .inspect_and_update(VideoCodecKind::H264, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, out);
        let is_keyframe =
            matches!(bitstream.frame_type(), FrameType::IDR | FrameType::I) || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// OpenH264-based low-latency software H.264 decoder, outputting standard BGRA8 pictures for the
/// render layer to consume directly.
pub struct OpenH264Decoder {
    decoder: Decoder,
    color_space: ColorSpace,
}

impl OpenH264Decoder {
    /// Creates a low-latency OpenH264 decoder that flushes each frame immediately.
    pub fn new() -> Result<Self, AppError> {
        let decoder = build_openh264_decoder()?;
        Ok(Self {
            decoder,
            color_space: ColorSpace::Bt709Limited,
        })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        let decoded = self
            .decoder
            .decode(&packet.payload)
            .map_err(|err| AppError::Media(format!("OpenH264 decoding failed: {err}")))?;

        let Some(yuv) = decoded else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let layout = I420Layout::with_strides(
            width as u32,
            height as u32,
            y_stride as u32,
            u_stride as u32,
            v_stride as u32,
        )?;
        let bgra_stride = (width as u32) * 4;
        let mut bgra = Vec::with_capacity((bgra_stride as usize) * height);
        i420_planes_to_bgra_into(
            yuv.y(),
            yuv.u(),
            yuv.v(),
            layout,
            self.color_space,
            bgra_stride,
            &mut bgra,
        )?;

        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width: width as u32,
            height: height as u32,
            stride: bgra_stride,
            pixel_format: PixelFormat::Bgra8,
            data: bgra,
        }))
    }

    fn flush(&mut self) {
        let _ = self.decoder.flush_remaining();
        if let Ok(fresh) = build_openh264_decoder() {
            self.decoder = fresh;
        }
    }
}

/// Builds the underlying OpenH264 encoder instance with real-time remote control screen sharing
/// parameters.
///
/// Uses a 60-second long GOP (with on-demand `RequestIdr`) to remove the old 2-second periodic
/// I-frame breathing blur, and raises to `Complexity::Medium`
/// to improve desktop text sharpness; `ScreenContentRealTime` mode does not support
/// `adaptive_quantization`, so it stays off to avoid driver warnings.
/// The bitrate is normalized uniformly through the production contract `clamp_encoder_bitrate_bps`,
/// respecting split multi-display budgets below 256 kbps.
fn build_openh264_encoder(cfg: &EncoderConfig) -> Result<Encoder, AppError> {
    let bps = clamp_encoder_bitrate_bps(cfg.bitrate_kbps);
    let fps = f32::from(cfg.target_fps.clamp(1, 240));
    let oh_cfg = Oh264Config::new()
        .bitrate(BitRate::from_bps(bps))
        .max_frame_rate(FrameRate::from_hz(fps))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Medium)
        .adaptive_quantization(false)
        .background_detection(false)
        .skip_frames(false)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .intra_frame_period(IntraFramePeriod::from_num_frames(
            u32::from(cfg.target_fps.max(1))
                .saturating_mul(60)
                .max(3_600),
        ))
        .vui(VuiConfig::bt709())
        .debug(false);

    Encoder::with_api_config(OpenH264API::from_source(), oh_cfg)
        .map_err(|err| AppError::Media(format!("Failed to initialize the OpenH264 encoder: {err}")))
}

/// Builds the underlying OpenH264 decoder with the `Flush::Flush` low-latency single-frame output
/// mode.
fn build_openh264_decoder() -> Result<Decoder, AppError> {
    let dec_cfg = DecoderConfig::new()
        .flush_after_decode(Flush::Flush)
        .debug(false);
    Decoder::with_api_config(OpenH264API::from_source(), dec_cfg)
        .map_err(|err| AppError::Media(format!("Failed to initialize the OpenH264 decoder: {err}")))
}
