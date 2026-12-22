//! 控制中心画质参数纯模型：`BitrateChoice`（`1~500 Mbps`）、连续滑块松手提交判定与真彩/HDR 硬件互斥仲裁。
//!
//! 拆离自 `control_center_quality.rs` 以保持单文件 `<500` 行高内聚且便于纯状态单测直接复用。
//!
//! @author kongweiguang

use nndesk_domain::{ChromaSubsampling, ColorDepth, QualityPreset, StreamProfile, VideoCodecKind};

/// 码率档位显式选择状态：与帧率、色度采样、位深解耦，确保切换其他画质项时不破坏「自动」高亮。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BitrateChoice {
    /// 自动（ABR 自适应码率，默认上限 45 Mbps）
    #[default]
    Auto,
    /// 固定档位预设（kbps：`30_000` 高码率 / `14_000` 均衡 / `8_000` 流畅）
    Preset(u32),
    /// 手动自定义码率（kbps：`1_000..=500_000`，对应 `1..=500 Mbps`）
    Custom(u32),
}

impl BitrateChoice {
    /// 自定义码率滑块下限（Mbps）。
    pub const MIN_CUSTOM_MBPS: u32 = 1;
    /// 自定义码率滑块上限（Mbps）。
    pub const MAX_CUSTOM_MBPS: u32 = 500;
    /// 自动档位默认码率上限（kbps），与 `StreamProfile::balanced()` 保持一致。
    pub const AUTO_MAX_KBPS: u32 = 45_000;
    /// 高码率档位（30 Mbps = 30,000 kbps）。
    pub const ORIGINAL_KBPS: u32 = 30_000;
    /// 均衡档位（14 Mbps = 14,000 kbps）。
    pub const ULTRA_HD_KBPS: u32 = 14_000;
    /// 流畅档位（8 Mbps = 8,000 kbps）。
    pub const HD_KBPS: u32 = 8_000;
    /// 步进快捷微调增量（Mbps）。
    pub const CUSTOM_STEP_MBPS: i32 = 5;

    /// 返回当前选择对应的码率上限（kbps）。
    pub const fn max_bitrate_kbps(self) -> u32 {
        match self {
            Self::Auto => Self::AUTO_MAX_KBPS,
            Self::Preset(kbps) | Self::Custom(kbps) => kbps,
        }
    }

    /// 返回与当前码率上限匹配的保底最低码率（kbps）。
    pub const fn min_bitrate_kbps(self) -> u32 {
        let max = self.max_bitrate_kbps();
        let sixth = max / 6;
        if sixth < 512 { 512 } else { sixth }
    }

    /// 返回当前档位对应的整数 Mbps 展示值（钳制在 `1..=500`）。
    pub const fn display_mbps(self) -> u32 {
        let mbps = self.max_bitrate_kbps() / 1_000;
        if mbps < Self::MIN_CUSTOM_MBPS {
            Self::MIN_CUSTOM_MBPS
        } else if mbps > Self::MAX_CUSTOM_MBPS {
            Self::MAX_CUSTOM_MBPS
        } else {
            mbps
        }
    }

    /// 按给定 Mbps 增量步进自定义码率，并安全钳制在 `1..=500 Mbps` 范围内。
    pub fn step_custom(self, delta_mbps: i32) -> Self {
        let base = self.display_mbps() as i32;
        let next = (base + delta_mbps)
            .clamp(Self::MIN_CUSTOM_MBPS as i32, Self::MAX_CUSTOM_MBPS as i32)
            as u32;
        Self::Custom(next * 1_000)
    }

    /// 将当前码率档位写入目标 `StreamProfile`。
    pub fn apply_to_profile(self, profile: &mut StreamProfile) {
        profile.max_bitrate_kbps = self.max_bitrate_kbps();
        profile.min_bitrate_kbps = self.min_bitrate_kbps();
        profile.quality_preset = match self {
            Self::Auto => QualityPreset::Balanced,
            Self::Preset(_) | Self::Custom(_) => QualityPreset::Custom,
        };
    }

    /// 判断当前是否处于「自动」高亮态。
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 处理自定义码率滑块事件：拖动期间（`is_release = false`）仅返回预览 Mbps 不发信令，
/// 松手瞬间（`is_release = true`）且已启用自定义码率时才返回待下发的 `BitrateChoice::Custom`。
pub fn resolve_bitrate_slider_event(
    custom_enabled: bool,
    is_release: bool,
    raw_mbps: f32,
) -> (u32, Option<BitrateChoice>) {
    let clamped = if raw_mbps.is_finite() {
        (raw_mbps.round() as i64).clamp(
            i64::from(BitrateChoice::MIN_CUSTOM_MBPS),
            i64::from(BitrateChoice::MAX_CUSTOM_MBPS),
        ) as u32
    } else {
        30
    };
    let commit = (custom_enabled && is_release).then_some(BitrateChoice::Custom(clamped * 1_000));
    (clamped, commit)
}

/// 仲裁「真彩 4:4:4」与「10-bit HDR」硬件互斥联动关系，返回更新后的 `StreamProfile` 与明确中文 Toast 文案。
pub fn resolve_chroma_hdr_transition(
    current: &StreamProfile,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
    hw_mutually_exclusive: bool,
) -> (StreamProfile, String) {
    let mut next = current.clone();
    if let Some(chroma) = target_chroma {
        next.chroma = chroma;
        if chroma == ChromaSubsampling::Yuv444 {
            let mut switched_codec = false;
            let mut turned_off_hdr = false;
            if next.preferred_codec == VideoCodecKind::H264 {
                next.preferred_codec = VideoCodecKind::Hevc;
                switched_codec = true;
            }
            if hw_mutually_exclusive && next.color_depth == ColorDepth::Bit10 {
                next.color_depth = ColorDepth::Bit8;
                turned_off_hdr = true;
            }
            let note = match (turned_off_hdr, switched_codec) {
                (true, _) => "Sharp 4:4:4 enabled; it is mutually exclusive with 10-bit HDR in hardware, so HDR was turned off automatically".to_owned(),
                (false, true) => "Sharp 4:4:4 enabled; the encoder switched to HEVC automatically".to_owned(),
                (false, false) => "Switched to Sharp 4:4:4".to_owned(),
            };
            return (next, note);
        }
        return (next, "Switched to Standard 4:2:0".to_owned());
    }

    if let Some(enable_hdr) = target_hdr {
        next.color_depth = if enable_hdr {
            ColorDepth::Bit10
        } else {
            ColorDepth::Bit8
        };
        if !enable_hdr {
            return (next, "10-bit HDR turned off".to_owned());
        }
        let mut switched_codec = false;
        let mut downgraded_chroma = false;
        if next.preferred_codec == VideoCodecKind::H264 {
            next.preferred_codec = VideoCodecKind::Hevc;
            switched_codec = true;
        }
        if hw_mutually_exclusive && next.chroma == ChromaSubsampling::Yuv444 {
            next.chroma = ChromaSubsampling::Yuv420;
            downgraded_chroma = true;
        }
        let note = match (downgraded_chroma, switched_codec) {
            (true, _) => {
                "10-bit HDR enabled; it is mutually exclusive with Sharp 4:4:4 in hardware, so it switched back to Standard 4:2:0 automatically".to_owned()
            }
            (false, true) => "10-bit HDR enabled; the encoder switched to HEVC automatically".to_owned(),
            (false, false) => "10-bit HDR enabled".to_owned(),
        };
        return (next, note);
    }

    (next, "Quality config applied".to_owned())
}

/// 关闭「硬件编解码加速」处于软编解码模式时的能力限制统一提示文案。
pub const SOFTWARE_CODEC_LIMIT_NOTE: &str = "Software codec mode only supports H.264 Standard 4:2:0 (8-bit). Please enable “Hardware encoding acceleration” first";

/// 校验软编解码模式（`!hardware_codec_enabled`）下对 `HEVC`/`AV1`、`真彩 4:4:4` 或 `HDR` 的请求：
/// 若当前处于软编解码模式且请求超出 H.264 + YUV420 + 8-bit 能力范围，返回明确引导文案以拦截乐观假切换。
pub fn guard_software_codec_profile_change(
    hardware_codec_enabled: bool,
    target_codec: Option<VideoCodecKind>,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
) -> Option<&'static str> {
    if hardware_codec_enabled {
        return None;
    }
    let disallowed = matches!(
        target_codec,
        Some(VideoCodecKind::Hevc | VideoCodecKind::Av1)
    ) || target_chroma == Some(ChromaSubsampling::Yuv444)
        || target_hdr == Some(true);
    disallowed.then_some(SOFTWARE_CODEC_LIMIT_NOTE)
}
