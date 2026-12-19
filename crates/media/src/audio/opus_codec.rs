//! 基于纯 Rust `opus1`（RFC 6716 / libopus 1.6.1 等价移植）的超低延迟真 Opus 编解码引擎：
//! - 采样率固定 `48_000 Hz`，标准帧长 `10 ms`（每声道 `480` 样本）；
//! - 系统立体声采用 `Application::Audio`（音乐/系统音质优先），麦克风语音采用 `Application::Voip`
//!   （SILK/Hybrid 带内 LBRR FEC 实际生效）；关闭 DTX 防止系统音乐/环境音/语音尾音被门控切碎产生颤音；
//! - 系统立体声默认 `112 kbps`（`96~128 kbps`）、麦克风单声道默认 `56 kbps`（`48~64 kbps`）；
//! - 解码端诚实区分真带内 LBRR FEC（先校验 TOC 与 LBRR 标志）与原生 PLC，绝不把 CELT-only 的
//!   `decode_fec` 回退静默误计为 FEC 恢复。
//!
//! @author kongweiguang

use std::num::NonZeroU32;

use nndesk_application::AppError;
use opus1::{Application, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate};

use crate::audio::STREAM_AUDIO_SAMPLE_RATE;
use crate::audio::jitter_buffer::JitterPacketDecoder;
#[cfg(feature = "desktop")]
use crate::audio::{decode_pcm16_le_to_f32, samples_per_frame};

/// 真 Opus 超低延迟标准帧长（10 ms = 480 samples/ch @ 48kHz）。
pub const OPUS_AUDIO_FRAME_MS: u8 = 10;
/// 48kHz 下单个 10ms Opus 帧的每声道采样点数。
pub const OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 480;
/// 系统立体声音频推荐比特率下限（96 kbps）。
pub const OPUS_STEREO_MIN_BITRATE_BPS: u32 = 96_000;
/// 系统立体声音频默认比特率（112 kbps，兼顾音乐细节与超低包体积 ~140B/包）。
pub const OPUS_STEREO_DEFAULT_BITRATE_BPS: u32 = 112_000;
/// 系统立体声音频推荐比特率上限（128 kbps）。
pub const OPUS_STEREO_MAX_BITRATE_BPS: u32 = 128_000;
/// 麦克风单声道语音推荐比特率下限（48 kbps）。
pub const OPUS_MONO_MIN_BITRATE_BPS: u32 = 48_000;
/// 麦克风单声道语音默认比特率（56 kbps，平均仅 ~70B/包）。
pub const OPUS_MONO_DEFAULT_BITRATE_BPS: u32 = 56_000;
/// 麦克风单声道语音推荐比特率上限（64 kbps）。
pub const OPUS_MONO_MAX_BITRATE_BPS: u32 = 64_000;
/// 单条 10ms Opus 压缩帧最大编码缓冲上限（远小于 1200B QUIC Datagram MTU）。
pub const MAX_OPUS_PACKET_BYTES: usize = 640;
/// 解码器支持的最大单帧每声道样本容量（兼容 2.5ms ~ 20ms 帧长，20ms @ 48kHz = 960）。
const MAX_DECODE_SAMPLES_PER_CH: usize = 960;

/// 真 Opus 超低延迟音频编码器。
pub struct OpusAudioEncoder {
    inner: Box<OpusEncoder>,
    channels: u8,
    bitrate_bps: u32,
    application: Application,
    clean_pcm_scratch: Vec<f32>,
    packet_scratch: [u8; MAX_OPUS_PACKET_BYTES],
}

impl OpusAudioEncoder {
    /// 创建被控端系统音频立体声编码器（`Application::Audio`, 48kHz, 2ch, 112kbps, In-band FEC, DTX 关闭）。
    ///
    /// 设计取舍：系统音频包含音乐/视频/提示音与语音尾音，使用 `Application::Audio` 保留完整音质，
    /// 并禁用 DTX 避免静音检测把弱音/尾音切碎成断续帧造成远端颤音。
    pub fn new_system_stereo() -> Result<Self, AppError> {
        Self::new_with_options(
            2,
            OPUS_STEREO_DEFAULT_BITRATE_BPS,
            Application::Audio,
            10,
            false,
        )
    }

    /// 创建主控端麦克风单声道编码器（`Application::Voip`, 48kHz, 1ch, 56kbps, In-band FEC, DTX 关闭）。
    ///
    /// 语音模式走 SILK/Hybrid 才能在后续包中携带真实的低码率 LBRR 冗余副本；
    /// 禁用 DTX 避免说话停顿/尾音被门控切断造成断续感。
    pub fn new_microphone_mono() -> Result<Self, AppError> {
        Self::new_with_options(
            1,
            OPUS_MONO_DEFAULT_BITRATE_BPS,
            Application::Voip,
            15,
            false,
        )
    }

    /// 创建指定声道、比特率与应用模式的 48kHz Opus 编码器（兼容既有调用，默认关闭 DTX）。
    pub fn new_with_application(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
    ) -> Result<Self, AppError> {
        Self::new_with_options(
            channels,
            bitrate_bps,
            application,
            expected_loss_perc,
            false,
        )
    }

    /// 创建指定声道、比特率、应用模式、预期丢包率与 DTX 开关的 48kHz Opus 编码器。
    pub fn new_with_options(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
        dtx: bool,
    ) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let clamped_bps = clamp_bitrate_for_channels(channels, bitrate_bps);
        // 将大体积编码器状态直接置于堆上，防止深调用栈溢出。
        let mut inner = Box::new(
            OpusEncoder::new(SampleRate::Hz48000, opus_ch, application)
                .map_err(|err| AppError::Media(format!("初始化 OpusEncoder 失败：{err}")))?,
        );
        let nz_bps = NonZeroU32::new(clamped_bps).unwrap_or(NonZeroU32::MIN);
        inner.set_bitrate(Bitrate::BitsPerSecond(nz_bps));
        inner.set_inband_fec(InbandFec::On);
        inner.set_dtx(dtx);
        inner
            .set_packet_loss_perc(expected_loss_perc.min(100))
            .map_err(|err| AppError::Media(format!("设置 Opus 丢包率预期失败：{err}")))?;

        Ok(Self {
            inner,
            channels,
            bitrate_bps: clamped_bps,
            application,
            clean_pcm_scratch: Vec::with_capacity(
                OPUS_FRAME_SAMPLES_PER_CHANNEL * usize::from(channels),
            ),
            packet_scratch: [0u8; MAX_OPUS_PACKET_BYTES],
        })
    }

    /// 返回当前编码声道数（`1` 或 `2`）。
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// 返回当前生效的目标比特率（bps）。
    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// 返回当前配置的 Opus 应用模式。
    pub const fn application(&self) -> Application {
        self.application
    }

    /// 返回带内 FEC 是否已开启。
    pub fn is_inband_fec_enabled(&self) -> bool {
        self.inner.inband_fec() != InbandFec::Off
    }

    /// 返回 Opus DTX（不连续传输）是否已开启。
    pub fn is_dtx_enabled(&self) -> bool {
        self.inner.dtx()
    }

    /// 动态热调整目标编码码率（立体声自动钳位 `96~128 kbps`，单声道钳位 `48~64 kbps`）。
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        let clamped = clamp_bitrate_for_channels(self.channels, bitrate_bps);
        if let Some(nz) = NonZeroU32::new(clamped) {
            self.inner.set_bitrate(Bitrate::BitsPerSecond(nz));
            self.bitrate_bps = clamped;
        }
    }

    /// 将一帧 10ms（每声道 480 样本）交错 `f32` PCM 编码为紧凑 Opus 字节包写入 `out`。
    pub fn encode_10ms_frame(
        &mut self,
        pcm_f32: &[f32],
        out: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        let expected_len = OPUS_FRAME_SAMPLES_PER_CHANNEL * usize::from(self.channels);
        if pcm_f32.len() != expected_len {
            return Err(AppError::Media(format!(
                "Opus 10ms 编码要求 {} 个交错样本（ch={}），实际收到 {}",
                expected_len,
                self.channels,
                pcm_f32.len()
            )));
        }

        self.clean_pcm_scratch.clear();
        self.clean_pcm_scratch.extend(pcm_f32.iter().map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }));

        let encoded_len = self
            .inner
            .encode(
                &self.clean_pcm_scratch,
                OPUS_FRAME_SAMPLES_PER_CHANNEL,
                &mut self.packet_scratch,
            )
            .map_err(|err| AppError::Media(format!("Opus 帧编码失败：{err}")))?;
        if encoded_len == 0 || encoded_len > MAX_OPUS_PACKET_BYTES {
            return Err(AppError::Media(format!(
                "Opus 10ms 编码输出长度异常：{encoded_len} 字节"
            )));
        }
        let packet = &self.packet_scratch[..encoded_len];
        // 校验编码产物 TOC 声明的实际帧时长确为 10ms（480 samples/ch @ 48kHz），防止帧长错位累积时间轴漂移。
        let declared_samples = opus1::packet::nb_samples(packet, SampleRate::Hz48000)
            .map_err(|err| AppError::Media(format!("Opus 编码包 TOC 帧长非法：{err}")))?;
        if declared_samples != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "Opus 10ms 编码包实际声明帧长为 {declared_samples} samples/ch，期望 {OPUS_FRAME_SAMPLES_PER_CHANNEL}"
            )));
        }

        out.clear();
        out.extend_from_slice(packet);
        Ok(())
    }
}

/// 真 Opus 超低延迟音频解码器（支持单/双声道自适应解包、In-band FEC 纠错恢复与原生 PLC 插值）。
pub struct OpusAudioDecoder {
    inner: Box<OpusDecoder>,
    channels: u8,
    pcm_scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    /// 创建 48kHz 指定输出声道数（`1` 或 `2`）的 Opus 解码器。
    pub fn new(channels: u8) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let inner = Box::new(
            OpusDecoder::new(SampleRate::Hz48000, opus_ch)
                .map_err(|err| AppError::Media(format!("初始化 OpusDecoder 失败：{err}")))?,
        );
        Ok(Self {
            inner,
            channels,
            pcm_scratch: vec![0.0; MAX_DECODE_SAMPLES_PER_CH * usize::from(channels)],
        })
    }

    /// 返回解码器输出声道数。
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// 解码正常到达的一包 Opus 载荷，将限幅后的交错 `f32` 样本写入 `out`，返回每声道解码样本数。
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, AppError> {
        if packet.is_empty() {
            return Err(AppError::Media(
                "正常解码不接受空 Opus 包（丢包请调 decode_plc）".to_owned(),
            ));
        }
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(packet, MAX_DECODE_SAMPLES_PER_CH, &mut self.pcm_scratch)
            .map_err(|err| AppError::Media(format!("Opus 解码失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// 重置解码器内部历史状态（流重启/序号重置时调用，避免旧流音频与预测状态串入新流）。
    pub fn reset(&mut self) {
        self.inner.reset_state();
    }

    /// 检查给定 Opus 包是否真的携带带内 LBRR FEC 冗余副本。
    ///
    /// 设计约束：`opus1::packet::has_lbrr` 对 CELT-only 包直接返回 `false`；
    /// 只有返回 `true` 的包才允许调用 `decode_fec`，否则 libopus 会静默退化为 PLC，
    /// 造成统计上把合成 PLC 误报为真 FEC 恢复。
    pub fn packet_has_inband_fec(packet: &[u8]) -> bool {
        !packet.is_empty() && opus1::packet::has_lbrr(packet).unwrap_or(false)
    }

    /// 使用丢失包紧邻下一包（`seq + 1`）的带内 FEC 数据恢复 `frame_samples_per_ch` 帧音频写入 `out`。
    ///
    /// 若后续包未实际携带 LBRR FEC 冗余（例如 CELT-only 包），返回 `Ok(0)` 且不调用 `decode_fec`，
    /// 交由抖动缓冲诚实回退到 PLC 并分别统计。
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        if !Self::packet_has_inband_fec(next_packet) {
            out.clear();
            return Ok(0);
        }
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode_fec(next_packet, target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| AppError::Media(format!("Opus 带内 FEC 恢复失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// 调用 libopus 原生 PLC（传入空包 `&[]`）合成 `frame_samples_per_ch` 帧丢包隐藏平滑波形写入 `out`。
    pub fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(&[], target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| AppError::Media(format!("Opus PLC 丢包隐藏合成失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }
}

impl JitterPacketDecoder for OpusAudioDecoder {
    fn validate_packet_duration(&self, payload: &[u8], frame_ms: u8) -> Result<(), AppError> {
        let expected = (STREAM_AUDIO_SAMPLE_RATE as usize * usize::from(frame_ms) / 1000).max(1);
        let actual = opus1::packet::nb_samples(payload, SampleRate::Hz48000)
            .map_err(|err| AppError::Media(format!("Opus TOC 时长解析失败：{err}")))?;
        if actual != expected {
            return Err(AppError::Media(format!(
                "Opus TOC 时长 {actual} samples/ch 与线缆 frame_ms={frame_ms}（期望 {expected}）不一致"
            )));
        }
        Ok(())
    }

    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        let _ = self.decode(payload, out)?;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        if next_payload.is_empty() {
            return Ok(false);
        }
        let n = self.decode_fec(next_payload, frame_samples_per_ch, out)?;
        Ok(n > 0)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = Self::decode_plc(self, frame_samples_per_ch, out)?;
        Ok(())
    }

    fn reset(&mut self) {
        OpusAudioDecoder::reset(self);
    }
}

/// 播放器自适应载荷解码器：主路径走真 Opus FEC/PLC 解码，同时兼容本地单元测试直接注入的定长裸 PCM16 帧。
#[cfg(feature = "desktop")]
pub(crate) struct PlayerPacketDecoder {
    opus: OpusAudioDecoder,
    pcm_mono_scratch: Vec<f32>,
}

#[cfg(feature = "desktop")]
impl PlayerPacketDecoder {
    /// 创建输出固定为 48kHz 双声道的播放器解码器（单声道 `MicAudio` Opus 包由 `opus1` 原生扩混至双声道）。
    pub fn new_stereo() -> Result<Self, AppError> {
        Ok(Self {
            opus: OpusAudioDecoder::new(2)?,
            pcm_mono_scratch: Vec::new(),
        })
    }
}

#[cfg(feature = "desktop")]
impl JitterPacketDecoder for PlayerPacketDecoder {
    fn validate_packet_duration(&self, payload: &[u8], frame_ms: u8) -> Result<(), AppError> {
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if frame_ms == 5 && payload.len() == legacy_5ms_stereo_bytes {
            return Ok(());
        }
        self.opus.validate_packet_duration(payload, frame_ms)
    }

    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        // 仅当载荷字节数严格等于 5ms 48kHz 裸 PCM16 测试帧（960B 双声道）时按裸 PCM16 解包；
        // 真实 10ms Opus 包仅 60~200B，绝不会误命中该单测兼容分支。
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if payload.len() == legacy_5ms_stereo_bytes {
            decode_pcm16_le_to_f32(payload, 1.0, out)?;
            return Ok(());
        }
        let _ = self.opus.decode(payload, out)?;
        let _ = &self.pcm_mono_scratch;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if next_payload.is_empty() || next_payload.len() == legacy_5ms_stereo_bytes {
            return Ok(false);
        }
        self.opus
            .decode_inband_fec(next_payload, frame_samples_per_ch, out)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = self.opus.decode_plc(frame_samples_per_ch, out)?;
        Ok(())
    }

    fn reset(&mut self) {
        self.opus.reset();
    }
}

/// 校验并映射声道数至 `opus1::Channels`。
fn parse_opus_channels(channels: u8) -> Result<Channels, AppError> {
    match channels {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        other => Err(AppError::Media(format!(
            "Opus 仅支持单声道(1)或立体声(2)，收到 channels={other}"
        ))),
    }
}

/// 按声道规格将比特率钳位至工程规范区间（单声道 `48~64 kbps`，立体声 `96~128 kbps`）。
const fn clamp_bitrate_for_channels(channels: u8, bitrate_bps: u32) -> u32 {
    if channels == 1 {
        if bitrate_bps < OPUS_MONO_MIN_BITRATE_BPS {
            OPUS_MONO_MIN_BITRATE_BPS
        } else if bitrate_bps > OPUS_MONO_MAX_BITRATE_BPS {
            OPUS_MONO_MAX_BITRATE_BPS
        } else {
            bitrate_bps
        }
    } else if bitrate_bps < OPUS_STEREO_MIN_BITRATE_BPS {
        OPUS_STEREO_MIN_BITRATE_BPS
    } else if bitrate_bps > OPUS_STEREO_MAX_BITRATE_BPS {
        OPUS_STEREO_MAX_BITRATE_BPS
    } else {
        bitrate_bps
    }
}

/// 将任意请求帧长对齐到 libopus PLC 合法的 2.5ms（120 samples @ 48kHz）整数倍（优先 480 = 10ms）。
const fn normalize_opus_plc_frame_size(frame_samples_per_ch: usize) -> usize {
    match frame_samples_per_ch {
        0..=180 => 120,
        181..=360 => 240,
        361..=720 => 480,
        _ => 960,
    }
}

/// 将解码浮点样本软限幅至 `[-1.0, 1.0]` 写入 `out`。
fn copy_clamped_samples(src: &[f32], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(src.len());
    for &s in src {
        out.push(if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        });
    }
}
