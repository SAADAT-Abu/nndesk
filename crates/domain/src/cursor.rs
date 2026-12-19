//! 光标采集、展示与单光标渲染裁决：所有平台共享的纯领域契约。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::stream::CursorMode;

/// 视频中光标的采集形态；枚举顺序属于持久化与线缆契约，只许末尾追加。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorCaptureMode {
    /// 光标像素已烘焙进视频，不得再叠加同源光标。
    Embedded,
    /// 视频不含光标，另行传输形状、位置与可见性元数据。
    Separate,
    /// 视频不含光标，也没有可靠的光标元数据。
    #[default]
    Excluded,
}

/// 主控端最终使用的光标呈现方式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorPresentation {
    /// 显示查看方操作系统原生指针。
    #[default]
    NativeLocal,
    /// 隐藏原生指针，在本地指针位置绘制远端形状。
    LocalOverlay,
    /// 隐藏画布上的原生指针，在宿主权威坐标绘制远端形状。
    RemoteOverlay,
    /// 隐藏画布上的原生指针，仅使用视频内烘焙光标。
    EmbeddedVideo,
    /// 隐藏原生指针且不绘制叠加光标。
    Hidden,
}

/// 从首选呈现方式降级时记录的结构化原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorFallbackReason {
    BackendEmbeddedOnly,
    BackendSeparateOnly,
    NativeHideUnavailable,
    ShapeUnavailable,
    PrivacySuppressed,
    LegacyPeer,
}

/// 采集后端真实具备的光标能力，避免用平台名以外的猜测驱动渲染。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CursorBackendCapabilities {
    pub supports_embedded: bool,
    pub supports_separate_shape: bool,
    pub supports_excluded: bool,
}

impl CursorBackendCapabilities {
    /// 按采集后端短标签返回保守能力集；未知后端只声明光标排除能力。
    pub fn for_backend_label(label: &str) -> Self {
        match label {
            "SCK" | "PipeWire" => Self {
                supports_embedded: true,
                supports_separate_shape: false,
                supports_excluded: true,
            },
            "DXGI" | "X11" => Self {
                supports_embedded: false,
                supports_separate_shape: true,
                supports_excluded: true,
            },
            // `GDI`、`Stub` 及未知后端统一使用最保守的能力集。
            _ => Self {
                supports_embedded: false,
                supports_separate_shape: false,
                supports_excluded: true,
            },
        }
    }

    /// 返回旧版后端隐含的采集形态；未知标签返回 `None`，不得伪装成已知能力。
    pub fn legacy_capture_mode_for_backend(label: &str) -> Option<CursorCaptureMode> {
        match label {
            "SCK" | "PipeWire" => Some(CursorCaptureMode::Embedded),
            "DXGI" | "X11" => Some(CursorCaptureMode::Separate),
            "GDI" | "Stub" => Some(CursorCaptureMode::Excluded),
            _ => None,
        }
    }
}

/// 宿主采集与呈现协商结果，`fallback_reason` 只在真正降级时出现。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostCursorResolution {
    pub capture_mode: CursorCaptureMode,
    pub presentation: CursorPresentation,
    pub fallback_reason: Option<CursorFallbackReason>,
}

/// 根据请求模式、观看权限、后端能力与隐私状态计算宿主侧目标形态。
///
/// 隐私态只有在能够改用 `Excluded` 并保留可用本地指针时才记录 `PrivacySuppressed`；
/// 后端没有可行替代时保留原交互路径，避免把“隐私降级”变成“完全没有光标”。
pub fn resolve_host_cursor_capture(
    requested: CursorMode,
    view_only: bool,
    caps: CursorBackendCapabilities,
    privacy_active: bool,
) -> HostCursorResolution {
    let mut resolution = match requested {
        CursorMode::GameRelativeLocked => {
            if caps.supports_excluded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::Hidden,
                    fallback_reason: None,
                }
            } else if caps.supports_separate_shape {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Separate,
                    presentation: CursorPresentation::Hidden,
                    fallback_reason: None,
                }
            } else if caps.supports_embedded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Embedded,
                    presentation: CursorPresentation::EmbeddedVideo,
                    fallback_reason: Some(CursorFallbackReason::BackendEmbeddedOnly),
                }
            } else {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::Hidden,
                    fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
                }
            }
        }
        _ if view_only => {
            if caps.supports_separate_shape {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Separate,
                    presentation: CursorPresentation::RemoteOverlay,
                    fallback_reason: None,
                }
            } else if caps.supports_embedded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Embedded,
                    presentation: CursorPresentation::EmbeddedVideo,
                    fallback_reason: Some(CursorFallbackReason::BackendEmbeddedOnly),
                }
            } else {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::NativeLocal,
                    fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
                }
            }
        }
        CursorMode::RemoteRendered => {
            if caps.supports_embedded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Embedded,
                    presentation: CursorPresentation::EmbeddedVideo,
                    fallback_reason: None,
                }
            } else if caps.supports_separate_shape {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Separate,
                    presentation: CursorPresentation::RemoteOverlay,
                    fallback_reason: Some(CursorFallbackReason::BackendSeparateOnly),
                }
            } else {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::NativeLocal,
                    fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
                }
            }
        }
        CursorMode::DesktopLocal | CursorMode::Smart => {
            if caps.supports_separate_shape {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Separate,
                    presentation: CursorPresentation::LocalOverlay,
                    fallback_reason: None,
                }
            } else if caps.supports_excluded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::NativeLocal,
                    fallback_reason: None,
                }
            } else if caps.supports_embedded {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Embedded,
                    presentation: CursorPresentation::EmbeddedVideo,
                    fallback_reason: Some(CursorFallbackReason::BackendEmbeddedOnly),
                }
            } else {
                HostCursorResolution {
                    capture_mode: CursorCaptureMode::Excluded,
                    presentation: CursorPresentation::NativeLocal,
                    fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
                }
            }
        }
    };

    if privacy_active
        && resolution.capture_mode != CursorCaptureMode::Excluded
        && caps.supports_excluded
    {
        resolution = HostCursorResolution {
            capture_mode: CursorCaptureMode::Excluded,
            presentation: if requested == CursorMode::GameRelativeLocked {
                CursorPresentation::Hidden
            } else {
                CursorPresentation::NativeLocal
            },
            fallback_reason: Some(CursorFallbackReason::PrivacySuppressed),
        };
    }
    resolution
}

/// 叠加光标的位置来源，归一化坐标使用 `0..=65535`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CursorOverlayPlacement {
    LocalPointer,
    RemoteNormalized { x_norm: u16, y_norm: u16 },
}

/// 查看方渲染指令。
///
/// FullControl 下调用方必须原子执行 `hide_native` 与 `overlay`，保证指针替换最多一种光标可见；
/// view-only 是观察叠加，允许原生导航指针与宿主权威远端光标同时可见，但绝不隐藏原生指针。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorRenderDecision {
    pub presentation: CursorPresentation,
    pub hide_native: bool,
    pub overlay: Option<CursorOverlayPlacement>,
}

/// 查看方渲染所需的本地窗口状态与宿主最新光标状态快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ViewerCursorDecisionInput {
    pub is_streaming: bool,
    pub window_active: bool,
    pub pointer_in_video: bool,
    pub pointer_over_local_ui: bool,
    pub view_only: bool,
    pub requested_mode: CursorMode,
    pub effective_capture_mode: CursorCaptureMode,
    pub remote_cursor_visible: Option<bool>,
    pub has_active_shape: bool,
    pub remote_position_norm: Option<(u16, u16)>,
    pub native_hide_supported: bool,
    /// 采用失败显式建模：隐藏请求尚未确认不等于失败，但已知失败时绝不绘制自定义叠加。
    pub native_hide_failed: bool,
    pub pointer_lock_active: bool,
}

impl Default for ViewerCursorDecisionInput {
    /// 返回安全的非活动窗口默认值，任何缺失状态都回退到原生本地指针。
    fn default() -> Self {
        Self {
            is_streaming: false,
            window_active: false,
            pointer_in_video: false,
            pointer_over_local_ui: false,
            view_only: false,
            requested_mode: CursorMode::DesktopLocal,
            effective_capture_mode: CursorCaptureMode::Excluded,
            remote_cursor_visible: None,
            has_active_shape: false,
            remote_position_norm: None,
            native_hide_supported: false,
            native_hide_failed: false,
            pointer_lock_active: false,
        }
    }
}

/// 计算查看方渲染指令，分别强制 FullControl 指针替换与 view-only 观察叠加的不变量。
///
/// FullControl 保证：`embedded_visible + native_visible + overlay_visible <= 1`，
/// 任何 `hide_native == false` 或原生隐藏失败时都禁止自定义叠加。view-only 则是独立观察语义：
/// 原生指针继续用于本地导航，同时允许在宿主权威坐标绘制远端光标，但绝不使用本地指针替代叠加。
pub fn resolve_viewer_cursor_decision(input: ViewerCursorDecisionInput) -> CursorRenderDecision {
    let native = CursorRenderDecision {
        presentation: CursorPresentation::NativeLocal,
        hide_native: false,
        overlay: None,
    };
    if !input.is_streaming || !input.window_active || input.pointer_over_local_ui {
        return native;
    }

    // 观看模式没有远端输入所有权：本地原生指针始终保留，远端形状只按宿主权威坐标观察。
    // 该分支故意不在画布内也生效，观察者可以移动本地鼠标浏览窗口而不影响远端光标。
    if input.view_only {
        if input.effective_capture_mode == CursorCaptureMode::Separate
            && input.remote_cursor_visible == Some(false)
        {
            return CursorRenderDecision {
                presentation: CursorPresentation::Hidden,
                hide_native: false,
                overlay: None,
            };
        }
        if input.effective_capture_mode == CursorCaptureMode::Separate
            && input.has_active_shape
            && input.remote_cursor_visible != Some(false)
            && let Some((x_norm, y_norm)) = input.remote_position_norm
        {
            return CursorRenderDecision {
                presentation: CursorPresentation::RemoteOverlay,
                hide_native: false,
                overlay: Some(CursorOverlayPlacement::RemoteNormalized { x_norm, y_norm }),
            };
        }
        return native;
    }

    if !input.pointer_in_video && !input.pointer_lock_active {
        return native;
    }
    if input.requested_mode == CursorMode::GameRelativeLocked || input.pointer_lock_active {
        return CursorRenderDecision {
            presentation: CursorPresentation::Hidden,
            hide_native: input.native_hide_supported,
            overlay: None,
        };
    }

    if input.effective_capture_mode == CursorCaptureMode::Embedded {
        return CursorRenderDecision {
            presentation: CursorPresentation::EmbeddedVideo,
            hide_native: input.native_hide_supported,
            overlay: None,
        };
    }

    if input.effective_capture_mode == CursorCaptureMode::Separate
        && input.remote_cursor_visible == Some(false)
    {
        return CursorRenderDecision {
            presentation: CursorPresentation::Hidden,
            hide_native: input.native_hide_supported,
            overlay: None,
        };
    }

    let can_overlay = input.native_hide_supported && !input.native_hide_failed;
    let decision = match input.requested_mode {
        CursorMode::RemoteRendered
            if input.effective_capture_mode == CursorCaptureMode::Separate =>
        {
            if input.has_active_shape && can_overlay {
                let overlay = input
                    .remote_position_norm
                    .map_or(CursorOverlayPlacement::LocalPointer, |(x_norm, y_norm)| {
                        CursorOverlayPlacement::RemoteNormalized { x_norm, y_norm }
                    });
                let presentation = if input.remote_position_norm.is_some() {
                    CursorPresentation::RemoteOverlay
                } else {
                    CursorPresentation::LocalOverlay
                };
                CursorRenderDecision {
                    presentation,
                    hide_native: true,
                    overlay: Some(overlay),
                }
            } else {
                native
            }
        }
        CursorMode::DesktopLocal | CursorMode::Smart
            if matches!(
                input.effective_capture_mode,
                CursorCaptureMode::Separate | CursorCaptureMode::Excluded
            ) =>
        {
            if input.effective_capture_mode == CursorCaptureMode::Separate
                && input.has_active_shape
                && can_overlay
            {
                CursorRenderDecision {
                    presentation: CursorPresentation::LocalOverlay,
                    hide_native: true,
                    overlay: Some(CursorOverlayPlacement::LocalPointer),
                }
            } else {
                native
            }
        }
        _ => native,
    };

    // FullControl 最后一道闸门：视图模式已在上方独立返回，此处绝不允许未隐藏原生指针时叠加。
    if decision.overlay.is_some() && (!decision.hide_native || input.native_hide_failed) {
        native
    } else {
        decision
    }
}
