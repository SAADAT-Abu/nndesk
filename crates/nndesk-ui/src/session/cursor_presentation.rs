//! 查看方单光标渲染裁决模块：将本地窗口状态与协调器下发的远端光标快照合并，
//! 通过领域层 `resolve_viewer_cursor_decision` 输出唯一的 `CursorRenderDecision`，
//! 强制保证「视频内嵌 + 原生光标 + 自定义叠加」三者最多一种生效，彻底杜绝双光标。
//!
//! @author kongweiguang

use nndesk_application::{
    CursorRenderDecision, ViewerCursorDecisionInput, resolve_viewer_cursor_decision,
};
use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};

use crate::bridge::ViewerCursorSnapshot;

/// 本地窗口与输入状态快照：由 `RemoteSessionView` 在每帧渲染前采集，
/// 与桥接轮询到的 `ViewerCursorSnapshot` 共同喂入领域层裁决函数。
#[derive(Clone, Copy, Debug)]
pub struct LocalCursorContext {
    /// 会话是否处于活跃推流阶段。
    pub is_streaming: bool,
    /// OS 窗口是否处于激活前台（真实窗口激活态，与 FullControl 无关）。
    pub window_active: bool,
    /// 本地指针是否位于有效视频绘制矩形内。
    pub pointer_in_video: bool,
    /// 本地指针是否悬停在本地 UI 浮层（全屏 HUD、控制中心、顶栏弹层、模态框、等待首帧）之上。
    pub pointer_over_local_ui: bool,
    /// 当前是否为只读观看模式。
    pub view_only: bool,
    /// 用户请求的光标模式。
    pub requested_mode: CursorMode,
    /// 本地平台是否支持可靠隐藏原生光标。
    pub native_hide_supported: bool,
    /// 最近一次原生光标隐藏是否已确认失败。
    pub native_hide_failed: bool,
    /// 游戏相对锁鼠是否处于激活态。
    pub pointer_lock_active: bool,
}

impl Default for LocalCursorContext {
    /// 返回安全的非活动窗口默认值，任何缺失状态都回退到原生本地指针。
    fn default() -> Self {
        Self {
            is_streaming: false,
            window_active: false,
            pointer_in_video: false,
            pointer_over_local_ui: false,
            view_only: false,
            requested_mode: CursorMode::DesktopLocal,
            native_hide_supported: false,
            native_hide_failed: false,
            pointer_lock_active: false,
        }
    }
}

/// 合并本地窗口上下文与远端光标快照，调用领域层纯函数输出唯一渲染决策。
///
/// 设计约束（单光标不变量）：
/// - `EmbeddedVideo`（如 macOS SCK、Wayland PipeWire）始终 `hide_native = true`、`overlay = None`，
///   与是否存在形状缓存无关，从源头杜绝「画面内烘焙光标 + 自定义叠加」双光标；
/// - `GameRelativeLocked` 或指针锁激活时隐藏原生光标且不绘制任何叠加；
/// - `Separate` 主机明确上报 `remote_cursor_visible == Some(false)` 时隐藏原生光标且不叠加，
///   绝不把本地 OS 光标重新弹出；
/// - 已知 `native_hide_failed == true` 时绝不返回任何自定义叠加，干净回退到 `NativeLocal`。
pub fn resolve_cursor_decision(
    local: &LocalCursorContext,
    remote: &ViewerCursorSnapshot,
) -> CursorRenderDecision {
    // 领域层已内置 view-only 独立观察语义（Stage 2A）：
    // 原生指针保留用于本地导航（hide_native=false），远端形状按宿主权威坐标观察叠加。
    // 本层只负责组装输入，不再叠加额外覆盖逻辑，避免与领域层不变量冲突。
    resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        is_streaming: local.is_streaming,
        window_active: local.window_active,
        pointer_in_video: local.pointer_in_video,
        pointer_over_local_ui: local.pointer_over_local_ui,
        view_only: local.view_only,
        requested_mode: local.requested_mode,
        effective_capture_mode: remote.capture_mode,
        remote_cursor_visible: remote.remote_visible,
        has_active_shape: remote.active_shape.is_some(),
        remote_position_norm: remote.remote_position_norm,
        native_hide_supported: local.native_hide_supported,
        native_hide_failed: local.native_hide_failed,
        pointer_lock_active: local.pointer_lock_active,
    })
}

/// 将降级原因格式化为面向用户的简洁中文状态提示；无降级时返回 `None`。
///
/// 仅在用户请求本地光标但被控端仅支持画面内嵌光标时给出非侵入式提示，
/// 避免在正常远端叠加路径下干扰用户。
pub fn format_cursor_fallback_note(
    requested_mode: CursorMode,
    fallback_reason: Option<CursorFallbackReason>,
    capture_mode: CursorCaptureMode,
) -> Option<&'static str> {
    match fallback_reason {
        Some(CursorFallbackReason::BackendEmbeddedOnly)
            if matches!(requested_mode, CursorMode::DesktopLocal | CursorMode::Smart) =>
        {
            Some(
                "This host only supports an in-video cursor; the remote cursor is used automatically",
            )
        }
        Some(CursorFallbackReason::NativeHideUnavailable)
            if capture_mode == CursorCaptureMode::Separate =>
        {
            Some(
                "This platform cannot hide the local cursor; fell back to the native system pointer",
            )
        }
        Some(CursorFallbackReason::ShapeUnavailable) => {
            Some("The host did not provide a cursor shape; fell back to the native system pointer")
        }
        Some(CursorFallbackReason::LegacyPeer) => {
            Some("The host version is older; cursor rendering was downgraded to compatibility mode")
        }
        _ => None,
    }
}

/// 判定当前决策是否需要在画布上绘制远端光标位图叠加层。
pub const fn decision_has_overlay(decision: &CursorRenderDecision) -> bool {
    decision.overlay.is_some()
}

/// 判定当前决策是否需要隐藏本地原生系统光标。
pub const fn decision_hides_native(decision: &CursorRenderDecision) -> bool {
    decision.hide_native
}

/// 返回决策对应的呈现方式，供控制中心状态展示与调试日志使用。
pub const fn decision_presentation(decision: &CursorRenderDecision) -> CursorPresentation {
    decision.presentation
}
