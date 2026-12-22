//! 远端平台能力判定、系统控制 Ack 状态机导出与本机物理屏规格/自适应分辨率解析。
//!
//! 全部能力判定与回执状态转换均保持为无 UI 依赖的纯函数/纯结构体，便于外置单元测试完整覆盖。
//!
//! @author kongweiguang

#[path = "permissions.rs"]
mod permissions;

use permissions::format_missing_permission_hint;
pub use permissions::localize_permission_label;

use nndesk_application::{
    HostPlatformCapabilities, ViewerSessionSnapshot, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{AccessMode, CursorMode, DeviceOs, SessionPhase};

use crate::{
    bridge::SessionCommandBridge,
    session::{
        capture_policy::{CanvasCaptureInput, resolve_canvas_capture},
        input_bridge::InputBridge,
        video_canvas::{ScaleMode, ViewportGeometry},
    },
};

pub use crate::session::ack_tracker::{
    AckOutcome, BannerTone, PendingControlOp, SYSTEM_CONTROL_ACK_TIMEOUT, SystemControlAckTracker,
    TrackedSystemControlAck,
};

/// 控制中心与安全快捷卡片受远端平台能力矩阵门控的功能分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SessionFeature {
    PrivacyScreen,
    LockRemoteInput,
    HostMute,
    VirtualDisplay,
    CtrlAltDel,
    SystemAudio,
    Clipboard,
    MicPassthrough,
    VoiceIntercom,
    DisplayModeSwitch,
    DisplayScaleSwitch,
    QuickLaunch,
    RemoteTerminal,
}

/// 单项远控功能的启用决策、右侧短状态标签与可读中文灰显原因。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlCapabilityDecision {
    pub enabled: bool,
    pub disabled_badge: Option<&'static str>,
    pub disabled_reason: Option<String>,
}

impl ControlCapabilityDecision {
    /// 构造可用状态决策。
    pub const fn allowed() -> Self {
        Self {
            enabled: true,
            disabled_badge: None,
            disabled_reason: None,
        }
    }

    /// 构造默认 `"不支持"` 短标签的禁用状态决策及面向用户的清晰中文原因。
    pub fn disabled(reason: impl Into<String>) -> Self {
        Self::disabled_with_badge("Not supported", reason)
    }

    /// 构造带自定义短标签（如 `"需虚拟屏驱动"`）的禁用状态决策与详细引导原因。
    pub fn disabled_with_badge(badge: &'static str, reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            disabled_badge: Some(badge),
            disabled_reason: Some(reason.into()),
        }
    }

    /// 返回置灰菜单行右侧展示的精炼原因标签（默认回退为 `"不支持"`）。
    pub fn badge_or_default(&self) -> &'static str {
        self.disabled_badge.unwrap_or("Not supported")
    }
}

/// 将 `DeviceOs` 格式化为面向终端用户的中文/通用系统名称。
pub const fn remote_os_display_name(os: Option<DeviceOs>) -> &'static str {
    match os {
        Some(DeviceOs::Windows) => "Windows",
        Some(DeviceOs::MacOs) => "macOS",
        Some(DeviceOs::Linux) => "Linux",
        Some(DeviceOs::Unknown) | None => "Current remote device",
    }
}

/// 解析界面实际生效的访问模式：本地观看覆盖优于快照中的授权模式，防止瞬态快照重新开启控制。
pub const fn resolve_effective_access_mode(
    snapshot_mode: AccessMode,
    local_view_only_override: bool,
) -> AccessMode {
    if local_view_only_override {
        AccessMode::ViewOnly
    } else {
        snapshot_mode
    }
}

/// 根据远端 `HostInfo` 下发的 `remote_os` 与 `remote_capabilities` 判定单项功能是否可用。
///
/// 在 `capabilities` 尚未到达（例如旧版本被控端）时返回可用，避免误封；
/// 一旦收到明确能力矩阵，严格按真实能力灰显并给出明确可读中文说明。
pub fn evaluate_feature_capability(
    feature: SessionFeature,
    remote_os: Option<DeviceOs>,
    capabilities: Option<&HostPlatformCapabilities>,
) -> ControlCapabilityDecision {
    let Some(caps) = capabilities else {
        return ControlCapabilityDecision::allowed();
    };
    let os_name = remote_os_display_name(remote_os);
    let missing_hint = format_missing_permission_hint(feature, caps);

    match feature {
        SessionFeature::PrivacyScreen if !caps.supports_privacy_screen => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support the privacy black screen yet{missing_hint}"
            ))
        }
        SessionFeature::LockRemoteInput if !caps.supports_lock_input => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support locking the local keyboard & mouse yet{missing_hint}"
            ))
        }
        SessionFeature::HostMute if !caps.supports_host_mute => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support remote speaker mute yet{missing_hint}"
            ))
        }
        SessionFeature::VirtualDisplay if !caps.supports_virtual_display => {
            if remote_os == Some(DeviceOs::Windows) {
                ControlCapabilityDecision::disabled_with_badge(
                    "Virtual display driver needed",
                    "The Windows host has no signed IddCx virtual display driver installed. Install it with one click in “Settings → Drivers” on the host to enable dedicated and extended virtual displays",
                )
            } else {
                ControlCapabilityDecision::disabled(format!(
                    "{os_name} hosts do not support virtual displays and dedicated virtual displays yet{missing_hint}"
                ))
            }
        }
        SessionFeature::CtrlAltDel if !caps.supports_ctrl_alt_del => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support the Ctrl+Alt+Del secure key combination"
            ))
        }
        SessionFeature::SystemAudio if !caps.supports_system_audio => {
            ControlCapabilityDecision::disabled(format!(
                "System audio capture is not ready on the {os_name} host{missing_hint}"
            ))
        }
        SessionFeature::Clipboard if !caps.supports_clipboard => {
            ControlCapabilityDecision::disabled(format!(
                "The {os_name} host has not enabled two-way clipboard sync"
            ))
        }
        SessionFeature::MicPassthrough if !caps.supports_mic_passthrough => {
            if remote_os == Some(DeviceOs::Windows) {
                ControlCapabilityDecision::disabled_with_badge(
                    "Virtual sound card needed",
                    format!(
                        "The {os_name} host has no virtual microphone sound card configured. Configure it in “Settings → Drivers” on the host to enable it{missing_hint}"
                    ),
                )
            } else {
                ControlCapabilityDecision::disabled(format!(
                    "{os_name} hosts do not support virtual microphone passthrough yet{missing_hint}"
                ))
            }
        }
        SessionFeature::VoiceIntercom if !caps.supports_voice_intercom => {
            ControlCapabilityDecision::disabled(format!(
                "The {os_name} host detected no usable speaker output device, so voice chat is not supported{missing_hint}"
            ))
        }
        SessionFeature::DisplayModeSwitch if !caps.supports_display_mode_switch => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support changing the display resolution dynamically yet{missing_hint}"
            ))
        }
        SessionFeature::DisplayScaleSwitch if !caps.supports_display_scale_switch => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support adjusting the system scaling dynamically yet{missing_hint}"
            ))
        }
        SessionFeature::QuickLaunch if !caps.supports_quick_launch => {
            ControlCapabilityDecision::disabled(format!(
                "{os_name} hosts do not support remote quick launch apps yet{missing_hint}"
            ))
        }
        SessionFeature::RemoteTerminal if !caps.supports_remote_terminal => {
            ControlCapabilityDecision::disabled(format!(
                "The {os_name} host has not enabled the persistent remote terminal yet{missing_hint}"
            ))
        }
        _ => ControlCapabilityDecision::allowed(),
    }
}

/// 计算「自适应当前窗口」模式下目标远端物理像素分辨率（偶数钳制、最小 640×480、变化阈值 >= 16px）。
pub fn compute_adaptive_resolution_target(
    logical_width: f32,
    logical_height: f32,
    scale_factor: f32,
    previous: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if !logical_width.is_finite()
        || !logical_height.is_finite()
        || logical_width <= 0.0
        || logical_height <= 0.0
    {
        return None;
    }
    let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let raw_w = (logical_width * sf).round().clamp(640.0, 7680.0) as u32;
    let raw_h = (logical_height * sf).round().clamp(480.0, 4320.0) as u32;
    let even_w = (raw_w & !1).max(640);
    let even_h = (raw_h & !1).max(480);

    if let Some((prev_w, prev_h)) = previous
        && even_w.abs_diff(prev_w) < 16
        && even_h.abs_diff(prev_h) < 16
    {
        return None;
    }
    Some((even_w, even_h))
}

/// 解析本机物理显示器规格：优先消费桥接注入的真实显示器规格，其次由窗口逻辑尺寸 × DPI 倍率推算，
/// 彻底替换历史硬编码的 `2560×1440@144Hz`。
pub fn resolve_local_display_spec(
    bridge_spec: Option<VirtualDisplaySpec>,
    display_logical_size: Option<(f32, f32)>,
    scale_factor: f32,
    refresh_hz: Option<u16>,
) -> VirtualDisplaySpec {
    if let Some(spec) = bridge_spec
        && spec.width >= 640
        && spec.height >= 480
    {
        return VirtualDisplaySpec::super_screen(
            spec.width,
            spec.height,
            spec.refresh_hz.clamp(30, 360),
        );
    }

    let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let (width, height) = display_logical_size
        .and_then(|(w, h)| {
            if w.is_finite() && h.is_finite() && w >= 320.0 && h >= 240.0 {
                let pw = (w * sf).round().clamp(640.0, 7680.0) as u32;
                let ph = (h * sf).round().clamp(480.0, 4320.0) as u32;
                Some((pw, ph))
            } else {
                None
            }
        })
        .unwrap_or((1920, 1080));

    let hz = refresh_hz.unwrap_or(60).clamp(30, 360);
    VirtualDisplaySpec::super_screen(width, height, hz)
}

/// 判定是否允许在画布上叠加 0ms 远端硬件光标所需的无窗口纯状态参数。
#[derive(Clone, Copy, Debug)]
pub struct CustomCursorGateInput {
    pub supports_local_cursor_hiding: bool,
    pub is_streaming: bool,
    pub cursor_mode: CursorMode,
    pub cursor_overlay_active: bool,
    pub has_blocking_overlay: bool,
    pub canvas_size: Option<(f32, f32)>,
    pub pointer_canvas: Option<(f32, f32)>,
    pub remote_resolution: (u32, u32),
    pub scale_mode: ScaleMode,
    pub window_scale_factor: f32,
    pub native_scroll: (f32, f32),
}

/// 判定当前会话状态是否应叠加 0ms 远端硬件光标并隐藏冗余本地系统光标。
///
/// 首要守卫：当宿主机不支持可靠隐藏本地系统光标（`supports_local_cursor_hiding == false`）时，
/// 即使收到 `CursorShapeUpdate` 且指针位于画布有效区域内也必须返回 `false`，彻底杜绝双光标。
pub fn evaluate_custom_cursor_render(input: CustomCursorGateInput) -> bool {
    if !input.supports_local_cursor_hiding
        || !input.is_streaming
        || !matches!(
            input.cursor_mode,
            CursorMode::DesktopLocal | CursorMode::Smart
        )
        || !input.cursor_overlay_active
        || input.has_blocking_overlay
    {
        return false;
    }
    let (Some((width, height)), Some(pointer)) = (input.canvas_size, input.pointer_canvas) else {
        return false;
    };
    let geometry = ViewportGeometry::new_with_scale_factor(
        width,
        height,
        input.remote_resolution.0,
        input.remote_resolution.1,
        input.scale_mode,
        input.window_scale_factor,
    );
    let geometry = if input.scale_mode == ScaleMode::NativeOneToOne {
        geometry.with_native_scroll(input.native_scroll)
    } else {
        geometry
    };
    geometry.map_to_normalized(pointer.0, pointer.1).is_some()
}

/// 将最新会话快照与桥接当前的 `MacKeyMapping` 热同步至 `InputBridge`（无阻断浮层兼容入口）。
///
/// 供既有外部测试兼容调用；会话运行期请统一调用 `sync_input_bridge_from_snapshot_with_overlay`。
pub fn sync_input_bridge_from_snapshot(
    input_bridge: &mut InputBridge,
    bridge: &dyn SessionCommandBridge,
    snapshot: &ViewerSessionSnapshot,
    effective_access_mode: AccessMode,
    capture_system_combos: bool,
) {
    sync_input_bridge_from_snapshot_with_overlay(
        input_bridge,
        bridge,
        snapshot,
        effective_access_mode,
        capture_system_combos,
        false,
    );
}

/// 将最新会话快照与桥接当前的 `MacKeyMapping` 热同步至 `InputBridge`，
/// 并复用 `capture_policy::resolve_canvas_capture` 唯一真值判定捕获态，
/// 确保任何阻断浮层打开期间定时快照轮询绝不会将 `input_bridge.capturing` 静默翻回 `true`。
pub fn sync_input_bridge_from_snapshot_with_overlay(
    input_bridge: &mut InputBridge,
    bridge: &dyn SessionCommandBridge,
    snapshot: &ViewerSessionSnapshot,
    effective_access_mode: AccessMode,
    capture_system_combos: bool,
    has_blocking_overlay: bool,
) {
    input_bridge.set_remote_os(snapshot.remote_os);
    input_bridge.set_mac_key_mapping(bridge.mac_key_mapping());
    // 钩子捕获路径复用同一次策略推导，避免 Windows→macOS 的 `Ctrl↔Command` 只对画布输入生效。
    bridge.set_hook_modifier_policy(input_bridge.modifier_policy());
    let should_capture = resolve_canvas_capture(CanvasCaptureInput::new(
        capture_system_combos,
        snapshot.phase == SessionPhase::Streaming,
        effective_access_mode == AccessMode::FullControl,
        has_blocking_overlay,
    ));
    input_bridge.set_capturing(should_capture);
}

/// 判定窗口 DPI 缩放因子是否发生超过阈值的变化，避免 60/144fps `render()` 热路径每帧枚举显示器。
pub fn should_refresh_local_display_spec(
    previous_scale_factor: f32,
    current_scale_factor: f32,
) -> bool {
    (previous_scale_factor - current_scale_factor).abs() > 0.001
}
