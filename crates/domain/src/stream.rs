//! 串流画质档位、编码格式、色度位深、光标权限模式与端到端实时遥测快照值对象。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// 串流最低允许码率下限（256 kbps）。
pub const MIN_STREAM_BITRATE_KBPS: u32 = 256;

/// 按活跃流数均分连接预算；仅极低码率时保留编码下限，零仍表示未设置目标。
pub fn display_bitrate_kbps(total: u32, streams: usize) -> u32 {
    if total == 0 {
        return 0;
    }
    let count = u32::try_from(streams.max(1)).unwrap_or(u32::MAX);
    (total / count).max(MIN_STREAM_BITRATE_KBPS)
}

/// 只有全部活跃屏幕都静止才能冻结 ABR，副屏独自运动时仍需跟踪拥塞。
pub fn all_displays_idle(primary: bool, mut others: impl Iterator<Item = bool>) -> bool {
    primary && others.all(|idle| idle)
}

/// 串流最高允许码率上限（500 Mbps = 500,000 kbps），对齐控制中心 `1~500 Mbps` 自定义码率滑块。
pub const MAX_STREAM_BITRATE_KBPS: u32 = 500_000;
/// 被控端允许手动挂载的扩展虚拟显示器最大槽位数（3 块）。
pub const MAX_EXTEND_VIRTUAL_DISPLAYS: usize = 3;
/// 被控端物理显示器与扩展虚拟显示器合计允许的最大屏幕总数（5 块）。
pub const MAX_TOTAL_DISPLAYS: usize = 5;

/// 虚拟显示器挂载工作模式：支持多块扩展虚拟屏并存或独占超级屏切换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayMode {
    /// 作为扩展副屏挂载至独立槽位（不屏蔽既有物理屏或其他虚拟屏槽位）。
    #[default]
    Extend,
    /// 独占「超级屏」模式：作为主桌面接管渲染，退出或断连时精确还原原物理显示器拓扑。
    SuperScreenExclusive,
}

/// 宿主机系统音频输入/输出设备摘要，供能力握手与控制中心热切换设备使用。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AudioDeviceBrief {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual: bool,
}

/// 视频编解码器类型，按硬件加速优先、通用软解兜底策略协商。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VideoCodecKind {
    H264,
    Hevc,
    Av1,
}

/// 色度抽样格式：`Yuv444` 专治代码与文档小号红蓝字发虚，不支持硬件时优雅回退 `Yuv420`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ChromaSubsampling {
    Yuv420,
    Yuv444,
}

/// 色彩位深：`Bit10` 用于 HDR10 与高色深画面。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ColorDepth {
    Bit8,
    Bit10,
}

/// 被控端防窥模式：优先采用 `WDA_EXCLUDEFROMCAPTURE` 全屏隐私黑幕（瞬时可逆、不触发 Modern Standby、不阻塞采屏）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PrivacyScreenMode {
    #[default]
    Off,
    /// 在被控端所有物理屏幕上铺设防捕获全屏隐私幕布，物理肉眼见黑幕而远控画面保持流畅。
    BlackoutCurtain,
    /// 尝试关闭被控端物理显示器电源（部分 Modern Standby 机型或远端输入可能唤醒屏幕）。
    MonitorPowerOff,
}

/// 光标交互模式：对齐控制中心「智能鼠标 / 主控端鼠标 / 被控端鼠标」三态及游戏相对锁鼠模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorMode {
    /// 智能鼠标：低延迟与常规光标走本地 0ms 叠加，特殊系统光标自适应无缝切换。
    Smart,
    /// 使用主控端本地硬件光标 0ms 叠加渲染。
    #[default]
    DesktopLocal,
    /// 使用被控端画面内合成渲染光标。
    RemoteRendered,
    /// 游戏相对锁鼠模式：隐藏并回中系统光标，透传原始硬件位移增量 `(dx, dy)`。
    GameRelativeLocked,
}

/// 远控会话操作权限级别，`ViewOnly` 强制屏蔽一切远端键鼠注入。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AccessMode {
    FullControl,
    ViewOnly,
}

/// 预设画质档位，映射到推荐帧率、码率上限与色度模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum QualityPreset {
    UltraHdr,
    OfficeTrueColor,
    Balanced,
    LowLatencyGame,
    Custom,
}

/// 实时网络传输路径类型，用于顶栏信号格与性能 HUD 如实展示。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransportPathKind {
    #[default]
    Connecting,
    DirectLan,
    DirectWan,
    Relay,
}

/// 远程桌面串流参数配置，支持运行中热切换且无需断开重连。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamProfile {
    pub quality_preset: QualityPreset,
    pub target_fps: u16,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub preferred_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub cursor_mode: CursorMode,
    pub audio_enabled: bool,
    pub clipboard_sync: bool,
}

impl StreamProfile {
    /// 返回默认均衡画质配置（60fps、HEVC 4:2:0 8-bit，最高 45 Mbps），
    /// 为 1440p/4K 局域网直连提供充足清晰度余量，公网/中继仍由 ABR 按链路自动收紧。
    pub fn balanced() -> Self {
        Self {
            quality_preset: QualityPreset::Balanced,
            target_fps: 60,
            min_bitrate_kbps: 2_000,
            max_bitrate_kbps: 45_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 返回超清办公真彩配置（60fps、HEVC 4:4:4），消除代码编辑器与文档小字色度模糊。
    pub fn office_true_color() -> Self {
        Self {
            quality_preset: QualityPreset::OfficeTrueColor,
            target_fps: 60,
            min_bitrate_kbps: 4_000,
            max_bitrate_kbps: 50_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 返回高刷游戏低延迟配置（144fps、游戏相对锁鼠、高码率上限）。
    pub fn high_refresh_game() -> Self {
        Self {
            quality_preset: QualityPreset::LowLatencyGame,
            target_fps: 144,
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 120_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::GameRelativeLocked,
            audio_enabled: true,
            clipboard_sync: false,
        }
    }

    /// 返回原画 10-bit HDR 配置，在支持的 GPU 上启用 P010 / HDR10 管线。
    pub fn ultra_hdr() -> Self {
        Self {
            quality_preset: QualityPreset::UltraHdr,
            target_fps: 120,
            min_bitrate_kbps: 10_000,
            max_bitrate_kbps: 150_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 校验帧率与码率区间合法，避免把非法参数直接交给硬件编码器导致初始化失败。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.target_fps == 0 || self.target_fps > 240 {
            return Err(DomainError::invalid_argument(
                "target_fps",
                "目标帧率必须在 1 到 240 Hz 之间",
            ));
        }
        if self.min_bitrate_kbps < MIN_STREAM_BITRATE_KBPS {
            return Err(DomainError::invalid_argument(
                "min_bitrate_kbps",
                "最低码率不能低于 256 kbps",
            ));
        }
        if self.max_bitrate_kbps < self.min_bitrate_kbps {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "最高码率不能低于最低码率",
            ));
        }
        if self.max_bitrate_kbps > MAX_STREAM_BITRATE_KBPS {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "最高码率不能超过 500000 kbps (500 Mbps)",
            ));
        }
        Ok(())
    }
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self::balanced()
    }
}

/// 后台 P2P 直连升级阶段，独立于当前承载媒体的路径，供 HUD 与手动重试入口使用。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum P2pUpgradePhase {
    #[default]
    Unavailable,
    Idle,
    Probing,
    UpgradedDirect,
    Cooldown,
}

/// 端到端实时遥测快照，直接驱动会话顶栏信号格、网络详情浮层与性能监控 HUD。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub e2e_est_ms: u32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodecKind>,
    pub hw_accelerated: bool,
    pub chroma: Option<ChromaSubsampling>,
    /// 实际生效的色深（来自已解码帧或修正后的协商；旧快照缺省时由协商回退推导）。
    #[serde(default)]
    pub color_depth: Option<ColorDepth>,
    /// 当前活跃传输路径上的对端（被控端）IP 地址或中继节点主机名（来自 QUIC 真实活跃路径）。
    #[serde(default)]
    pub remote_addr: Option<String>,
    /// 与当前传输路径域（LAN / WAN）匹配的本机（控制端）出口 IP 地址（来自本机 Iroh 端点实测地址）。
    #[serde(default)]
    pub local_addr: Option<String>,
    /// 本机（主控端）上行实测发送码率（kbps，来自 QUIC 路径统计），用于 HUD 双向带宽展示与诊断。
    #[serde(default)]
    pub tx_bitrate_kbps: u32,
    /// 相邻 RTT 样本一阶差分抖动（ms），驱动顶栏信号格与链路诊断抖动判定。
    #[serde(default)]
    pub jitter_ms: u32,
    /// 被控端是否使用硬件编码（来自 `PeerCapabilitiesExt`；旧版对端未上报时为 `None`，UI 不得猜测）。
    #[serde(default)]
    pub host_hw_encode: Option<bool>,
    /// 被控端屏幕采集后端（如 `DXGI` / `WGC` / `SCK` / `PipeWire`；旧版对端未上报时为 `None`）。
    #[serde(default)]
    pub capture_backend: Option<String>,
    #[serde(default)]
    pub p2p_upgrade_phase: P2pUpgradePhase,
    /// 仅记录本次采样的脱敏路径与升级状态，旧快照缺失时保留空值。
    #[serde(default)]
    pub p2p_diagnostics: String,
}

impl TelemetrySnapshot {
    /// 计算端到端单帧编解码总耗时（`ms frm.` = 远端编码毫秒 + 本地解码毫秒），屏蔽异常负数。
    pub fn frame_delay_ms(&self) -> f32 {
        let total = self.encode_ms.max(0.0) + self.decode_ms.max(0.0);
        if total.is_finite() { total } else { 0.0 }
    }
}
