//! 热路径定长二进制视频帧头与端到端编解码耗时计算（零 serde 开销，零堆分配解析视频头）。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;

use crate::error::ProtocolError;

/// NNDesk QUIC TLS 1.3 ALPN 标识。
pub const PROTOCOL_ALPN: &[u8] = b"nndesk/1";
/// 独立应用不回退到桌面协议，旧主机在 TLS 层即拒绝。
pub const APP_PROTOCOL_ALPN: &[u8] = b"nndesk-app/1";
/// 当前协议主版本：v3 引入真 Opus 能力区分、显示器真实型号与系统 DPI、多虚拟屏槽位/多屏分窗订阅、
/// 28 字节带单帧编码耗时的视频帧头以及最多 5 个命名持久化终端会话契约。
/// 由于 `postcard` 为位置编码且 v2 裸 PCM16 曾误标 `supports_opus_audio = true`，显式升至 v3 彻底阻断新旧混连白噪声炸麦。
pub const PROTOCOL_VERSION: u16 = 3;
/// 视频 Uni-Stream 固定帧头字节数（28 字节大端编码，含 4 字节微秒级编码耗时）。
pub const VIDEO_FRAME_HEADER_SIZE: usize = 28;
/// 单帧视频编码载荷上限（32 MiB），防止恶意长度字段导致接收端无界分配。
pub const MAX_VIDEO_PAYLOAD_BYTES: u32 = 32 * 1024 * 1024;
/// 单条 QUIC Datagram 安全载荷上限（1200 字节），兼容常规网络 Path MTU。
pub const MAX_DATAGRAM_BYTES: usize = 1200;

const VALID_FRAME_FLAGS_MASK: u8 = FrameFlags::KEY_FRAME
    | FrameFlags::HDR10
    | FrameFlags::CHROMA_444
    | FrameFlags::END_OF_ACCESS_UNIT
    | FrameFlags::STILL_KEEPALIVE;

/// 视频帧标志位位掩码，支持组合关键帧、HDR10、4:4:4、访问单元结束与静态保活脉冲标记。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct FrameFlags(u8);

impl FrameFlags {
    pub const NONE: u8 = 0;
    pub const KEY_FRAME: u8 = 1 << 0;
    pub const HDR10: u8 = 1 << 1;
    pub const CHROMA_444: u8 = 1 << 2;
    pub const END_OF_ACCESS_UNIT: u8 = 1 << 3;
    /// 画面静止期 1~2fps 低体积保活重复 P 帧标记，指示 ABR 保持 `IdleHold` 不盲目推高码率。
    pub const STILL_KEEPALIVE: u8 = 1 << 4;

    /// 从原始字节构造标志位集合，严格拒绝包含未定义保留位的坏包。
    pub fn from_bits(bits: u8) -> Result<Self, ProtocolError> {
        if bits & !VALID_FRAME_FLAGS_MASK != 0 {
            return Err(ProtocolError::InvalidFlags { bits });
        }
        Ok(Self(bits))
    }

    /// 返回空标志集合。
    pub const fn empty() -> Self {
        Self(Self::NONE)
    }

    /// 返回原始字节位图。
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// 合并单个或多个已定义标志位。
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | (flag & VALID_FRAME_FLAGS_MASK))
    }

    /// 判断当前帧是否为 IDR 关键帧。
    pub const fn is_key_frame(self) -> bool {
        (self.0 & Self::KEY_FRAME) != 0
    }

    /// 判断当前帧是否携带 10-bit HDR10 色彩。
    pub const fn is_hdr10(self) -> bool {
        (self.0 & Self::HDR10) != 0
    }

    /// 判断当前帧是否采用 YUV 4:4:4 真彩编码。
    pub const fn is_chroma_444(self) -> bool {
        (self.0 & Self::CHROMA_444) != 0
    }

    /// 判断当前包是否为完整访问单元结尾。
    pub const fn is_end_of_access_unit(self) -> bool {
        (self.0 & Self::END_OF_ACCESS_UNIT) != 0
    }

    /// 判断当前帧是否为画面静止期的低体积保活重复帧。
    pub const fn is_still_keepalive(self) -> bool {
        (self.0 & Self::STILL_KEEPALIVE) != 0
    }
}

/// 线缆视频编解码器单字节标识，隔离外部线缆编号与领域枚举定义顺序。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WireVideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl WireVideoCodec {
    /// 将单字节线缆编码解析为强类型编解码器，拒绝未知值。
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::Av1),
            other => Err(ProtocolError::InvalidTag {
                kind: "video_codec",
                tag: other,
            }),
        }
    }

    /// 转换为领域层 `VideoCodecKind`。
    pub const fn into_domain(self) -> VideoCodecKind {
        match self {
            Self::H264 => VideoCodecKind::H264,
            Self::Hevc => VideoCodecKind::Hevc,
            Self::Av1 => VideoCodecKind::Av1,
        }
    }

    /// 从领域层 `VideoCodecKind` 映射为稳定线缆字节。
    pub const fn from_domain(kind: VideoCodecKind) -> Self {
        match kind {
            VideoCodecKind::H264 => Self::H264,
            VideoCodecKind::Hevc => Self::Hevc,
            VideoCodecKind::Av1 => Self::Av1,
        }
    }
}

/// 视频 Uni-Stream 固定 28 字节大端首部，热路径零堆分配编解码，随帧携带远端编码耗时以计算真实 `ms frm.`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoFrameHeader {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub display_id: u16,
    pub codec: u8,
    pub flags: u8,
    pub payload_len: u32,
    /// 被控端单帧编码耗时（微秒），与本地解码耗时相加即得不受跨机时钟偏差污染的真实 `frame_delay_ms`。
    pub encode_time_us: u32,
}

impl VideoFrameHeader {
    /// 基于强类型字段构造视频帧头（默认 `encode_time_us = 0`，可通过 `with_encode_time_us` 链式注入）。
    pub const fn new(
        frame_seq: u64,
        capture_timestamp_us: u64,
        display_id: u16,
        codec: WireVideoCodec,
        flags: FrameFlags,
        payload_len: u32,
    ) -> Self {
        Self {
            frame_seq,
            capture_timestamp_us,
            display_id,
            codec: codec as u8,
            flags: flags.bits(),
            payload_len,
            encode_time_us: 0,
        }
    }

    /// 链式写入被控端单帧编码微秒耗时，供主控端 HUD 计算端到端 `ms frm.`。
    pub const fn with_encode_time_us(mut self, encode_time_us: u32) -> Self {
        self.encode_time_us = encode_time_us;
        self
    }

    /// 校验帧头内部编码类型、标志位与载荷长度上限，发送与接收两侧共享同一不变量。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        WireVideoCodec::from_byte(self.codec)?;
        FrameFlags::from_bits(self.flags)?;
        if self.payload_len > MAX_VIDEO_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_VIDEO_PAYLOAD_BYTES as usize,
                actual: self.payload_len as usize,
            });
        }
        Ok(())
    }

    /// 返回强类型视频编解码器。
    pub fn codec_kind(&self) -> Result<VideoCodecKind, ProtocolError> {
        Ok(WireVideoCodec::from_byte(self.codec)?.into_domain())
    }

    /// 返回强类型帧标志位。
    pub fn frame_flags(&self) -> Result<FrameFlags, ProtocolError> {
        FrameFlags::from_bits(self.flags)
    }

    /// 将 28 字节帧头以大端序写入调用方提供的定长数组，避免任何堆分配。
    pub fn encode_into(
        &self,
        dst: &mut [u8; VIDEO_FRAME_HEADER_SIZE],
    ) -> Result<(), ProtocolError> {
        self.validate()?;
        dst[0..8].copy_from_slice(&self.frame_seq.to_be_bytes());
        dst[8..16].copy_from_slice(&self.capture_timestamp_us.to_be_bytes());
        dst[16..18].copy_from_slice(&self.display_id.to_be_bytes());
        dst[18] = self.codec;
        dst[19] = self.flags;
        dst[20..24].copy_from_slice(&self.payload_len.to_be_bytes());
        dst[24..28].copy_from_slice(&self.encode_time_us.to_be_bytes());
        Ok(())
    }

    /// 编码为栈上 28 字节数组，便于直接提交 QUIC `write_all`。
    pub fn to_bytes(&self) -> Result<[u8; VIDEO_FRAME_HEADER_SIZE], ProtocolError> {
        let mut buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// 从任意字节切片前 28 字节零分配解析视频帧头并校验所有约束。
    pub fn decode(src: &[u8]) -> Result<Self, ProtocolError> {
        if src.len() < VIDEO_FRAME_HEADER_SIZE {
            return Err(ProtocolError::BufferTooShort {
                expected: VIDEO_FRAME_HEADER_SIZE,
                actual: src.len(),
            });
        }
        let header = Self {
            frame_seq: u64::from_be_bytes(src[0..8].try_into().expect("8-byte slice")),
            capture_timestamp_us: u64::from_be_bytes(src[8..16].try_into().expect("8-byte slice")),
            display_id: u16::from_be_bytes(src[16..18].try_into().expect("2-byte slice")),
            codec: src[18],
            flags: src[19],
            payload_len: u32::from_be_bytes(src[20..24].try_into().expect("4-byte slice")),
            encode_time_us: u32::from_be_bytes(src[24..28].try_into().expect("4-byte slice")),
        };
        header.validate()?;
        Ok(header)
    }
}

/// 根据远端单帧编码耗时（微秒）与本地解码耗时（微秒）计算真实帧处理耗时 `frame_delay_ms` (`ms frm.`)。
pub fn compute_frame_delay_ms(encode_time_us: u32, decode_time_us: u32) -> f32 {
    (u64::from(encode_time_us).saturating_add(u64::from(decode_time_us)) as f32) / 1_000.0
}
