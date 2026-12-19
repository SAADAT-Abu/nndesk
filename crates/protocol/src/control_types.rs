//! Plane 0 控制消息的既有辅助值类型（鉴权方式、能力矩阵、显示器拓扑、光标、剪贴板与系统控制回执）。
//!
//! 自 `control.rs` 原样迁出以控制单文件规模；类型定义、字段与顺序与迁出前逐字一致，`postcard` 线缆格式零变化。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, DeviceOs, VideoCodecKind,
};
use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

/// 远控会话支持的鉴权方式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AuthMethod {
    TemporaryPin,
    UnattendedPassword,
    TrustedPeerKey,
}

/// 编解码、真 Opus 音频与音频端点能力声明，用于建链时求交集及 4:4:4 / HDR10 互斥仲裁。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecCapabilities {
    pub supported_codecs: Vec<VideoCodecKind>,
    pub supports_yuv444: bool,
    pub supports_hdr10: bool,
    /// 声明硬件编解码器是否存在「真彩 4:4:4」与「10-bit HDR10」互斥约束（NVENC/AMF/QSV 常见）。
    pub yuv444_hdr_mutually_exclusive: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u16,
    pub supports_virtual_display: bool,
    pub supports_opus_audio: bool,
    /// v3 真 RFC 6716 Opus 压缩音频能力标志（彻底区分旧版裸 PCM16，仅在双端均为 `true` 时开启真 Opus）。
    pub supports_true_opus: bool,
    /// 对端仅具备 OpenH264 软解等受限解码器时置 `true`，指示编码端自动回落 Constrained Baseline。
    pub prefers_constrained_baseline: bool,
    /// 宿主机可用播放输出设备列表。
    pub audio_output_devices: Vec<AudioDeviceBrief>,
    /// 宿主机可用麦克风/虚拟声卡输入设备列表。
    pub audio_input_devices: Vec<AudioDeviceBrief>,
}

impl CodecCapabilities {
    /// 返回通用基线能力（H.264/HEVC 4:2:0 8-bit 1080p60 + 真 Opus 支持），用于默认构建与测试基准。
    pub fn baseline() -> Self {
        Self {
            supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            supports_yuv444: false,
            supports_hdr10: false,
            yuv444_hdr_mutually_exclusive: true,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            supports_virtual_display: false,
            supports_opus_audio: true,
            supports_true_opus: true,
            prefers_constrained_baseline: false,
            audio_output_devices: Vec::new(),
            audio_input_devices: Vec::new(),
        }
    }
}

impl Default for CodecCapabilities {
    fn default() -> Self {
        Self::baseline()
    }
}

/// 被控端操作系统平台能力与缺失权限声明，供主控端按真实能力控制工具栏与权限提示。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostPlatformCapabilities {
    pub supports_privacy_screen: bool,
    pub supports_lock_input: bool,
    pub supports_host_mute: bool,
    pub supports_virtual_display: bool,
    pub supports_ctrl_alt_del: bool,
    pub supports_system_audio: bool,
    pub supports_clipboard: bool,
    /// 仅代表被控端具备成对可用的虚拟麦克风渲染与录音端点，支持虚拟麦克风直通注入（不包含物理扬声器公放）。
    #[serde(default)]
    pub supports_mic_passthrough: bool,
    /// 代表被控端具备可用的扬声器播放端点，支持通过被控端扬声器进行语音对讲。
    #[serde(default)]
    pub supports_voice_intercom: bool,
    #[serde(default)]
    pub supports_display_mode_switch: bool,
    #[serde(default)]
    pub supports_display_scale_switch: bool,
    #[serde(default)]
    pub supports_quick_launch: bool,
    #[serde(default)]
    pub supports_remote_terminal: bool,
    pub missing_permissions: Vec<String>,
}

/// 远端显示器支持的可选分辨率与刷新率档位描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct DisplayModeDescriptor {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
}

/// 被控端可快速启动的已安装桌面应用描述。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InstalledAppDescriptor {
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub icon_key: Option<String>,
}

/// 客户端握手首包，携带协议版本、设备信息、能力矩阵与期望控制模式。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandshakeHello {
    pub protocol_version: u16,
    pub client_name: String,
    pub os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub requested_mode: AccessMode,
}

/// 客户端针对服务端随机 `nonce` 提交的鉴权证明。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuthProof {
    pub method: AuthMethod,
    pub proof_bytes: Vec<u8>,
    pub client_nonce: [u8; 16],
}

/// 双方协商确认后的最终串流参数（附带硬件互斥或能力降级的可读中文原因列表）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamNegotiation {
    pub selected_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub initial_bitrate_kbps: u32,
    pub display_id: u16,
    pub audio_enabled: bool,
    pub true_opus_enabled: bool,
    /// 若请求的 4:4:4 / HDR10 / 高刷因硬件互斥或对端能力限制被调整，此处记录明确中文说明供 UI Toast 提示。
    pub adjustment_reasons: Vec<String>,
}

/// 请求远端立即编码 IDR 关键帧的触发原因，便于诊断丢包与切屏恢复时延。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum IdrReason {
    InitialSync,
    PacketLoss,
    DisplaySwitch,
    ManualRefresh,
    DecoderReset,
}

/// 远端物理或虚拟显示器拓扑描述（含 EDID 真实显示器型号与系统 DPI 缩放百分比）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    pub id: u16,
    pub name: String,
    #[serde(default)]
    pub model_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub scale_percent: u16,
    #[serde(default)]
    pub dpi_scale_percent: u16,
}

impl Default for DisplayDescriptor {
    fn default() -> Self {
        Self {
            id: 0,
            name: "显示屏 1".to_owned(),
            model_name: None,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }
    }
}

impl DisplayDescriptor {
    /// 返回生效的系统 DPI 缩放百分比（优先读取 `dpi_scale_percent`，未填时回退 `scale_percent` 或 `100`）。
    pub fn effective_dpi_scale_percent(&self) -> u16 {
        if self.dpi_scale_percent > 0 {
            self.dpi_scale_percent
        } else if self.scale_percent > 0 {
            self.scale_percent
        } else {
            100
        }
    }
}

/// 远端硬件光标形状与热点增量同步载荷，用于本地 0ms 光标叠加渲染。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorShapeUpdate {
    pub shape_id: u64,
    pub visible: bool,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Vec<u8>,
}

impl CursorShapeUpdate {
    /// 校验旧版光标尺寸、热点与 RGBA32 字节数，同时保留合法的空隐藏更新。
    ///
    /// 非零尺寸即使处于隐藏态也必须完整校验，便于缓存形状；零尺寸隐藏更新则禁止附带垃圾像素。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.width > crate::cursor::MAX_CURSOR_DIMENSION
            || self.height > crate::cursor::MAX_CURSOR_DIMENSION
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "光标边长超过上限 {}：{}x{}",
                    crate::cursor::MAX_CURSOR_DIMENSION,
                    self.width,
                    self.height
                ),
            });
        }
        if self.width > 0 || self.height > 0 {
            if self.hotspot_x >= self.width || self.hotspot_y >= self.height {
                return Err(ProtocolError::InvalidPayload {
                    reason: "光标热点越出位图边界".to_owned(),
                });
            }
            let expected = usize::from(self.width)
                .checked_mul(usize::from(self.height))
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| ProtocolError::InvalidPayload {
                    reason: "光标尺寸计算溢出".to_owned(),
                })?;
            if self.rgba_pixels.len() != expected {
                return Err(ProtocolError::InvalidPayload {
                    reason: format!(
                        "光标 RGBA 像素长度不匹配：期望 {expected}，实际 {}",
                        self.rgba_pixels.len()
                    ),
                });
            }
        } else if !self.visible && !self.rgba_pixels.is_empty() {
            return Err(ProtocolError::InvalidPayload {
                reason: "零尺寸隐藏光标不得附带像素".to_owned(),
            });
        }
        Ok(())
    }
}

/// 双向剪贴板同步内容。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

/// 远端系统电源与安全组合键动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemotePowerAction {
    LockScreen,
    SignOut,
    Restart,
    Shutdown,
    SendCtrlAltDel,
}

/// 系统控制指令分类，用于 `ControlMessage::SystemControlAck` 精确回执每项操作结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum SystemControlKind {
    PrivacyScreen,
    LockRemoteInput,
    MuteHostAudio,
    VirtualDisplay,
    AttachVirtualDisplay,
    DetachVirtualDisplay,
    RestoreDisplays,
    SubscribeDisplay,
    UnsubscribeDisplay,
    PowerAction(RemotePowerAction),
    MicPassthrough,
    DisplayMode,
    DisplayScale,
    ForceRelay,
    SelectAudioOutputDevice,
    SelectAudioInputDevice,
    ColorFormatMutualExclusion,
    LaunchApp,
    HardwareCodec,
    /// 切换被控端物理/默认扬声器语音对讲（与虚拟麦克风直通互斥）。
    VoiceIntercom,
    /// 被控端键鼠注入遭遇系统 UIPI 提权拦截（`accepted == false`）或已恢复正常（`accepted == true`）的被动状态通知。
    InputElevationRequired,
    /// 主动请求启用被控端高权限系统服务（`ControlMessage::RequestInputElevation`）的明确执行回执。
    EnableHostService,
    /// 被控端高权限系统服务已就绪、旧非服务桌面进程即将退出移交托管的显式通知（主控端据此进入无破坏自动重连）。
    HostServiceTakeover,
}
