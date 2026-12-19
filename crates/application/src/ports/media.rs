//! 媒体与输入输出端口 Trait：屏幕采集、硬软视频编解码、音频采集播放、键鼠注入与多槽位虚拟显示器。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_domain::{
    AudioDeviceBrief, ChromaSubsampling, ColorDepth, CursorCaptureMode, VideoCodecKind,
    VirtualDisplayMode,
};
use nndesk_protocol::{
    CursorBitmap, CursorShapeUpdate, DisplayDescriptor, ReliableInputEvent, VideoFrameHeader,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// 本机可采集物理或虚拟显示器信息（包含 EDID 真实显示器型号与系统 DPI 缩放百分比）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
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

impl Default for DisplayInfo {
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

impl DisplayInfo {
    /// 返回生效的系统 DPI 缩放比例（优先读取 `dpi_scale_percent`，未设置时回退 `scale_percent` 或 `100`）。
    pub fn effective_dpi_scale_percent(&self) -> u16 {
        if self.dpi_scale_percent > 0 {
            self.dpi_scale_percent
        } else if self.scale_percent > 0 {
            self.scale_percent
        } else {
            100
        }
    }

    /// 转换为协议层 `DisplayDescriptor` 以便直接通过 `ControlMessage::DisplayTopology` 广播。
    pub fn to_descriptor(&self) -> DisplayDescriptor {
        let dpi = self.effective_dpi_scale_percent();
        DisplayDescriptor {
            id: self.id,
            name: self.name.clone(),
            model_name: self.model_name.clone(),
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            x: self.x,
            y: self.y,
            is_primary: self.is_primary,
            is_virtual: self.is_virtual,
            scale_percent: if self.scale_percent > 0 {
                self.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }

    /// 从协议层 `DisplayDescriptor` 还原应用层 `DisplayInfo`。
    pub fn from_descriptor(desc: &DisplayDescriptor) -> Self {
        let dpi = desc.effective_dpi_scale_percent();
        Self {
            id: desc.id,
            name: desc.name.clone(),
            model_name: desc.model_name.clone(),
            width: desc.width,
            height: desc.height,
            refresh_hz: desc.refresh_hz,
            x: desc.x,
            y: desc.y,
            is_primary: desc.is_primary,
            is_virtual: desc.is_virtual,
            scale_percent: if desc.scale_percent > 0 {
                desc.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }
}

/// 采集与解码帧的像素存储格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8,
    Nv12,
    P010,
    Yuv444,
    I420,
}

/// 屏幕变化脏区矩形（供部分更新编码与渲染优化）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 采集侧最新光标元信息，用于 0ms 本地硬件光标叠加。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorInfo {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_update: Option<CursorShapeUpdate>,
}

/// 将显示器内像素坐标映射到 `0..=65535`，负值、越界及零尺寸均安全夹紧。
///
/// 使用 `extent - 1` 作为分母与现有输入反向映射一致，整数四舍五入避免浮点 DPI 漂移。
pub fn normalize_cursor_coord(coord: i32, extent: u32) -> u16 {
    if extent <= 1 || coord <= 0 {
        return 0;
    }
    let max_coord = extent - 1;
    if coord as u32 >= max_coord {
        return u16::MAX;
    }
    let numerator = coord as u64 * u64::from(u16::MAX) + u64::from(max_coord / 2);
    (numerator / u64::from(max_coord)) as u16
}

/// 新光标管线的零拷贝观测快照；旧 `CursorInfo` 保持原样供既有适配器继续编译。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorObservation {
    pub x_norm: u16,
    pub y_norm: u16,
    pub visible: bool,
    pub shape_id: u64,
    pub shape: Option<Arc<CursorBitmap>>,
    /// 仅记录采集侧观察；协商状态变更必须经 `HostCursorCoordinator::commit_capture_mode` 推进 epoch。
    pub capture_mode: Option<CursorCaptureMode>,
}

/// 单帧屏幕采集结果（CPU 缓冲区或 GPU 句柄索引由具体适配层承载）。
#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub data: Vec<u8>,
    pub cursor: Option<CursorInfo>,
}

/// 非阻塞/短超时抓取屏幕的三种显式结果，静态画面返回 `Unchanged` 以进入低频保活态。
#[derive(Clone, Debug)]
pub enum CaptureOutcome {
    Frame(CapturedFrame),
    Unchanged,
    /// DXGI 遇到安全桌面/UAC/分辨率切换等导致桌面句柄失效，提示管线立即重建采集器。
    AccessLost,
}

/// 跨适配器共享自注入标识，使输入钩子也能过滤窗口缩放按键。
pub const NNDESK_INJECTED_EXTRA_INFO: usize = 0x4E4E_4453;

/// 视频编码器热重配参数。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub bitrate_kbps: u32,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub intra_refresh: bool,
}

/// H.264 编码档次协商提示：当对端仅具备 OpenH264 软解等受限解码器时切换 `ConstrainedBaseline`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum H264ProfileHint {
    #[default]
    High,
    ConstrainedBaseline,
}

/// 单帧编码完成后的元数据摘要。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedPacketMeta {
    pub is_keyframe: bool,
    pub encode_time_us: u32,
    pub is_hdr10: bool,
    pub is_chroma_444: bool,
}

/// 送往解码器的单帧编码数据包。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

/// 解码器输出的可呈现帧。
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub decode_time_us: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub data: Vec<u8>,
}

/// 真 Opus / PCM 音频帧载体。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioFrame {
    pub seq: u32,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
    pub payload: Vec<u8>,
}

/// 虚拟显示器（扩展虚拟屏槽位或独占超级屏）创建规格。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplaySpec {
    pub slot: u8,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub make_primary: bool,
    pub mode: VirtualDisplayMode,
}

impl Default for VirtualDisplaySpec {
    fn default() -> Self {
        Self {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }
}

impl VirtualDisplaySpec {
    /// 构造指定槽位（`0..3`）的扩展虚拟显示器规格。
    pub const fn extend(slot: u8, width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot,
            width,
            height,
            refresh_hz,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }

    /// 构造独占超级屏规格（作为主桌面接管渲染）。
    pub const fn super_screen(width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot: 0,
            width,
            height,
            refresh_hz,
            make_primary: true,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        }
    }
}

/// 已激活虚拟显示器的还原句柄，携带槽位与工作模式以便单独拔除或崩溃看门狗精确恢复物理拓扑。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayHandle {
    pub display_id: u16,
    pub slot: u8,
    pub mode: VirtualDisplayMode,
    pub token: String,
}

impl VirtualDisplayHandle {
    /// 使用默认扩展槽位 0 构造虚拟显示器句柄，兼容轻量实现与测试替身。
    pub fn new(display_id: u16, token: impl Into<String>) -> Self {
        Self {
            display_id,
            slot: 0,
            mode: VirtualDisplayMode::Extend,
            token: token.into(),
        }
    }

    /// 按明确槽位与工作模式构造虚拟显示器句柄。
    pub fn with_slot_mode(
        display_id: u16,
        slot: u8,
        mode: VirtualDisplayMode,
        token: impl Into<String>,
    ) -> Self {
        Self {
            display_id,
            slot,
            mode,
            token: token.into(),
        }
    }

    /// 从句柄复合令牌（如 `slot=0;device=\\.\DISPLAY2`）中提取底层显示设备名。
    ///
    /// 设计意图：跨 Windows DXGI/GDI 与 macOS 拓扑刷新时，`display_id` 会随系统活跃输出列表动态重排，
    /// 通过稳定的设备名令牌可在编排层自动对齐真实 `display_id`，防止拔除虚拟屏时出现误报「未找到」。
    pub fn device_name(&self) -> Option<&str> {
        let trimmed = self.token.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(dev) = trimmed
            .split(';')
            .find_map(|segment| segment.trim().strip_prefix("device=").map(str::trim))
        {
            return (!dev.is_empty()).then_some(dev);
        }
        (!trimmed.starts_with("slot=")).then_some(trimmed)
    }
}

/// 屏幕采集端口（DXGI Desktop Duplication / ScreenCaptureKit / PipeWire / X11 等实现）。
pub trait ScreenCapturer: Send {
    /// 枚举当前主机所有物理与虚拟显示器。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError>;

    /// 切换目标采集显示器，热切换后下一帧应触发 IDR 同步。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError>;

    /// 非阻塞或带短超时抓取下一帧；无画面变化返回 `Ok(CaptureOutcome::Unchanged)`。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError>;

    /// 拉取在 `Unchanged` 仅光标变化周期中缓存的最新光标形状更新。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }

    /// 返回当前采集器实际生效的后端短标签（如 `"DXGI"` / `"GDI"` / `"SCK"`），供诊断与遥测诚实上报。
    fn backend_label(&self) -> Option<&'static str> {
        None
    }

    /// 返回采集器实际光标形态；旧适配器默认保守为无可靠元数据的 `Excluded`。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// 尝试热切换光标采集形态并返回真实值；旧适配器默认拒绝改变且不报错。
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(self.cursor_capture_mode())
    }
}

/// 视频编码器策略端口（Windows MF MFT / Native NVENC / VideoToolbox / OpenH264 等实现）。
pub trait VideoEncoder: Send {
    /// 返回编码器对应的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前编码器是否运行在 GPU 硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 热更新分辨率、帧率、码率或色度配置，尽可能不中断既有会话。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError>;

    /// 根据对端解码能力动态提示 H.264 档次约束。
    fn set_h264_profile_hint(&mut self, _hint: H264ProfileHint) {}

    /// 返回后端实际协商落地的编码配置；`None` 表示沿用候选规划配置。
    /// 设计原因：硬件编码器可能把 4:4:4/10-bit 静默降级为 NV12，上层必须以真实协商值为准。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        None
    }

    /// 标记下一帧强制输出带 VPS/SPS/PPS 的 IDR 关键帧，用于丢包恢复或切屏同步。
    fn request_keyframe(&mut self);

    /// 将单帧采集画面编码并写入调用方复用的 `out` 缓冲区，返回耗时与关键帧元数据。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError>;
}

/// 视频解码器策略端口（D3D11VA / VideoToolbox / VA-API / OpenH264 软解兜底）。
pub trait VideoDecoder: Send {
    /// 返回解码器支持的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前解码器是否运行在硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 解码单个视频帧；若当前输入为参考帧尚未齐备可返回 `Ok(None)`。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError>;

    /// 解码单个视频帧并优先复用调用方传入的 `dst_bgra` 帧缓冲区，避免硬件解码热路径每帧堆分配 8~33 MiB BGRA 缓冲；
    /// 若返回 `Ok(Some(frame))`，实现应将复用的缓冲区所有权移交至 `frame.data`；默认回退调用 `decode`。
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        let _ = dst_bgra;
        self.decode(packet)
    }

    /// 清空解码器内部参考帧缓冲，用于切屏或断线重连后立即接受新 IDR。
    fn flush(&mut self);

    /// 消费一次底层解码器内部上报的急需 IDR 关键帧恢复信号。
    fn take_idr_request(&mut self) -> bool {
        false
    }
}

/// 被控端系统音频采集端口（WASAPI Loopback 等，无输出设备时严禁静默回退采物理麦克风）。
pub trait AudioCapturer: Send {
    /// 返回采样率（典型为 48000 Hz）。
    fn sample_rate(&self) -> u32;

    /// 返回声道数（典型为 2）。
    fn channels(&self) -> u8;

    /// 抓取下一帧音频，超时无数据时返回 `Ok(None)`。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError>;

    /// 枚举可选的系统输出环回设备列表（默认返回空列表）。
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 热切换目标采集设备（`None` 表示系统默认输出设备）。
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// 主控端低延迟音频播放端口（真 Opus 解码 + 自适应 JitterBuffer + cpal 播放）。
pub trait AudioPlayer: Send {
    /// 提交一帧待播放音频。
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError>;

    /// 开关本地静音而不销毁音频设备。
    fn set_muted(&mut self, muted: bool);

    /// 设置播放音量（`0.0..=1.0`）。
    fn set_volume(&mut self, volume: f32);

    /// 枚举本地可用的音频输出设备列表。
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 热切换本地播放目标输出设备（`None` 表示系统默认输出设备）。
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// 被控端键鼠事件注入端口（SendInput 扫描码 + Unicode + Raw 相对鼠标）。
pub trait InputInjector: Send {
    /// 注入可靠通道送达的按键、点击、滚轮、Unicode 或修饰键全释放事件。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError>;

    /// 注入桌面模式下的归一化绝对鼠标移动。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError>;

    /// 注入游戏锁鼠模式下的未加速相对位移增量。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError>;

    /// 热更新被控端显示器拓扑（切屏、DPI 变更、虚拟显示器激活或物理恢复后同步坐标映射基准）。
    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}

    /// 消费并重置输入注入器在定位核验期间发出的「拓扑需要重新同步」标志（默认 `false`）。
    fn take_topology_resync_requested(&mut self) -> bool {
        false
    }

    /// 强制释放所有可能卡住的修饰键（Shift/Ctrl/Alt/Win）。
    fn release_all_modifiers(&mut self) -> Result<(), AppError>;

    /// 绑定桌面连接的唯一会话归属标识，供共享输入协调器区分并发桌面与单应用连接。
    fn set_input_owner_session(&mut self, _session_id: nndesk_domain::SessionId, _generation: u64) {
    }
}

/// 多槽位虚拟显示器（扩展虚拟屏与超级屏）生命周期管理端口。
pub trait VirtualDisplayPort: Send + Sync {
    /// 按客户端请求创建或更新虚拟显示器槽位。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError>;

    /// 按槽位挂载或热更新指定虚拟显示器（默认委托 `create_or_activate`）。
    fn attach_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.create_or_activate(spec)
    }

    /// 单独拔除并还原单个虚拟显示器槽位句柄（默认委托 `restore_physical_topology`）。
    fn detach_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restore_physical_topology(handle)
    }

    /// 兜底拔除尚未登记在当前会话槽位表中的孤儿/预存在虚拟显示器（如驱动默认屏或外部工具遗留屏）。
    ///
    /// 约束：仅在确认目标 `display_id` 不归属其他活跃会话且当前拓扑确实存在对应虚拟屏时调用；
    /// 默认返回 `AppError::NotFound` 以保持轻量测试替身的向后兼容。
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        _device_name: &str,
    ) -> Result<(), AppError> {
        Err(AppError::NotFound(format!(
            "未找到已激活的虚拟显示器 #{display_id}"
        )))
    }

    /// 还原指定虚拟显示器句柄并恢复原物理主屏拓扑。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError>;

    /// 紧急全量还原所有由 NNDesk 创建的虚拟显示器，防止异常断开导致用户物理屏黑屏。
    fn restore_all(&self) -> Result<(), AppError>;

    /// 取出自上次调用以来底层 PnP 重启产生的旧设备名到新设备名映射（默认为空，兼容轻量替身）。
    ///
    /// 设计原因：真实虚拟屏驱动重启后 `\\.\DISPLAY#` 会整体重排，编排器必须在下一次拓扑对齐前
    /// 先同步已存句柄令牌，否则旧名称会误匹配新拓扑或导致句柄长期停留在失效名称。
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}
