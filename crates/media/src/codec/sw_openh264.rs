//! 基于 `openh264 0.9.10` 的低延迟 H.264 软件编码器与解码器兜底实现，
//! 在硬件加速不可用、初始化失败或无 GPU 环境下提供稳定可靠的无缝回退。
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

/// OpenH264 仅码率变化时触发重建的最小时间冷却窗口（2 秒），防止 250ms ABR 轮询引发 IDR 风暴。
pub const OPENH264_REBUILD_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// OpenH264 仅码率变化时触发重建的相对码率增加阈值（25%），抑制 ABR 上探造成的 IDR 风暴。
pub const OPENH264_REBUILD_BITRATE_RATIO_PERCENT: u64 = 25;

/// 判断 OpenH264 软编码器在给定新配置与距上次重建耗时下是否应当重建底层实例：
/// - 分辨率或帧率变化时必须立即重建；
/// - 冷却未满时不因码率变化重建；冷却满后，任意归一化降码率都必须收敛；
/// - 升码率仍要求相对增幅 ≥25%，码率不变则不重建，避免 ABR 上探造成 IDR 风暴。
///
/// 约束：比较前先按生产码率契约归一双方 kbps，避免 0/越界配置误判相对变化。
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

/// 判断两个配置在 OpenH264 实际消费的维度上是否已经等价。
///
/// 只比较分辨率、帧率和归一化码率，忽略该后端不消费的色度等字段；用于在不重建时安全清理
/// 已无意义的 pending，同时避免 0/32/64 kbps 等同地板配置反复触发无效重建。
fn openh264_configs_equivalent(current: &EncoderConfig, next: &EncoderConfig) -> bool {
    current.width == next.width
        && current.height == next.height
        && current.target_fps == next.target_fps
        && clamp_encoder_bitrate_kbps(current.bitrate_kbps)
            == clamp_encoder_bitrate_kbps(next.bitrate_kbps)
}

/// 基于 OpenH264 的低延迟软件 H.264 编码器，复用内部 I420 暂存缓冲以消除稳态每帧堆分配。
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
    /// 冷却窗口内最新的码率配置；编码循环满 2s 后统一冲刷，避免降码率请求被直接丢弃。
    pending_config: Option<EncoderConfig>,
}

impl OpenH264Encoder {
    /// 以低延迟实时屏幕共享参数创建 OpenH264 软编码器。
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

    /// 返回当前已生效的底层编码器配置快照（仅在实际重建后更新，确保累计码率偏移准确收敛）。
    pub fn active_config(&self) -> &EncoderConfig {
        &self.config
    }

    /// 返回当前记录的 H.264 档次提示。
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// 返回该编码器自创建以来的底层实例化总次数（初始为 1），供诊断与外置回归测试校验防抖逻辑。
    pub fn rebuild_count(&self) -> u64 {
        self.rebuild_count
    }

    /// 返回冷却窗口内等待生效的最新配置；没有延期请求时返回 `None`。
    pub fn pending_config(&self) -> Option<&EncoderConfig> {
        self.pending_config.as_ref()
    }

    /// 在指定单调时间戳 `now` 下执行防抖重配：形状变化立即重建，码率变化在冷却内仅登记最新值。
    ///
    /// 设计取舍：跳过重建、升码率防抖拒绝及底层构建失败都保留最新 pending，确保降码率请求最终收敛；
    /// 只有实际重建成功，或新配置按 OpenH264 消费维度归一化后已与当前配置等价时才清除 pending。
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

    /// 在编码线程的单调时间戳下冲刷延期配置；冷却未满时保留 pending，满 2s 后重新评估最新值。
    ///
    /// 约束：克隆而非提前 take pending，配合 `reconfigure_at` 的保留语义，使防抖拒绝和构建失败
    /// 都不会丢失请求；成功重建或归一化等价时才由该函数清除 pending。
    pub fn flush_pending_reconfigure_at(&mut self, now: Instant) -> Result<bool, AppError> {
        if now.saturating_duration_since(self.last_rebuild_at) < OPENH264_REBUILD_MIN_INTERVAL {
            return Ok(false);
        }
        let Some(cfg) = self.pending_config.clone() else {
            return Ok(false);
        };
        self.reconfigure_at(&cfg, now)
    }

    /// 构造复用内部 `i420_scratch` 缓冲的 `YUVSlices` 输入视图（支持奇数采集分辨率零拷贝向偶数对齐裁剪）。
    fn prepare_i420_input(
        &mut self,
        frame: &CapturedFrame,
        target_w: u32,
        target_h: u32,
    ) -> Result<I420Layout, AppError> {
        if frame.width < target_w || frame.height < target_h {
            return Err(AppError::Media(format!(
                "OpenH264 输入帧尺寸 {}x{} 小于目标编码尺寸 {target_w}x{target_h}",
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
                        "OpenH264 I420 输入需正偶数尺寸，实际 {}x{}",
                        frame.width, frame.height
                    )));
                }
                if frame.data.len() < layout.total_len {
                    return Err(AppError::Media("输入 I420 帧长度不足".to_owned()));
                }
                self.i420_scratch.clear();
                self.i420_scratch
                    .extend_from_slice(&frame.data[..layout.total_len]);
            }
            other => {
                return Err(AppError::Media(format!(
                    "OpenH264 软编码暂不支持像素格式 {other:?}"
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
        // OpenH264 软编原生输出 Constrained Baseline 兼容码流，记录档次提示保持统一状态语义。
        self.h264_profile_hint = hint;
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    /// 编码前冲刷已到期的延期重配，再按当前帧尺寸执行常规输入转换与编码。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        self.flush_pending_reconfigure_at(started)?;
        if frame.width < 2 || frame.height < 2 {
            return Err(AppError::Media(format!(
                "OpenH264 输入帧分辨率过小：{}x{}",
                frame.width, frame.height
            )));
        }
        let target_w = frame.width & !1;
        let target_h = frame.height & !1;
        if target_w != self.config.width || target_h != self.config.height {
            // 分辨率重建必须继承尚未生效的 pending 码率，避免用旧 config 覆盖已经请求的降码率。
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
            .map_err(|err| AppError::Media(format!("OpenH264 编码失败：{err}")))?;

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

/// 基于 OpenH264 的低延迟软件 H.264 解码器，输出标准 BGRA8 画面供渲染层直接消费。
pub struct OpenH264Decoder {
    decoder: Decoder,
    color_space: ColorSpace,
}

impl OpenH264Decoder {
    /// 创建立即冲刷单帧的低延迟 OpenH264 解码器。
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
            .map_err(|err| AppError::Media(format!("OpenH264 解码失败：{err}")))?;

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

/// 按实时远控屏幕共享参数构建底层 OpenH264 编码器实例。
///
/// 采用 60 秒长 GOP（配合按需 `RequestIdr`）消除旧 2 秒周期 I 帧呼吸糊屏，并提升至 `Complexity::Medium`
/// 改善桌面文字锐度；`ScreenContentRealTime` 模式不支持 `adaptive_quantization`，保持关闭避免驱动告警。
/// 码率统一经生产契约 `clamp_encoder_bitrate_bps` 归一，尊重多屏共享低于 256 kbps 的分摊预算。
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
        .map_err(|err| AppError::Media(format!("初始化 OpenH264 编码器失败：{err}")))
}

/// 构建带 `Flush::Flush` 低延迟单帧输出模式的底层 OpenH264 解码器。
fn build_openh264_decoder() -> Result<Decoder, AppError> {
    let dec_cfg = DecoderConfig::new()
        .flush_after_decode(Flush::Flush)
        .debug(false);
    Decoder::with_api_config(OpenH264API::from_source(), dec_cfg)
        .map_err(|err| AppError::Media(format!("初始化 OpenH264 解码器失败：{err}")))
}
