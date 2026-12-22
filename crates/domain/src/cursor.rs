//! Cursor capture, presentation and single-cursor rendering decisions: a pure domain contract
//! shared by all platforms.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::stream::CursorMode;

/// How the cursor is captured in the video; variant order is part of the persistence and wire
/// contract, append only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorCaptureMode {
    /// Cursor pixels are baked into the video; never overlay a cursor from the same source.
    Embedded,
    /// The video has no cursor; shape, position and visibility metadata are sent separately.
    Separate,
    /// The video has no cursor and there is no reliable cursor metadata.
    #[default]
    Excluded,
}

/// The cursor presentation the viewer ends up using.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorPresentation {
    /// Show the viewer operating system's native pointer.
    #[default]
    NativeLocal,
    /// Hide the native pointer and draw the remote shape at the local pointer position.
    LocalOverlay,
    /// Hide the native pointer over the canvas and draw the remote shape at host-authoritative
    /// coordinates.
    RemoteOverlay,
    /// Hide the native pointer over the canvas and rely only on the cursor baked into the video.
    EmbeddedVideo,
    /// Hide the native pointer and draw no overlay cursor.
    Hidden,
}

/// Structured reason recorded when falling back from the preferred presentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorFallbackReason {
    BackendEmbeddedOnly,
    BackendSeparateOnly,
    NativeHideUnavailable,
    ShapeUnavailable,
    PrivacySuppressed,
    LegacyPeer,
}

/// Cursor capabilities the capture backend really has, so rendering is not driven by guesses beyond
/// the platform name.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CursorBackendCapabilities {
    pub supports_embedded: bool,
    pub supports_separate_shape: bool,
    pub supports_excluded: bool,
}

impl CursorBackendCapabilities {
    /// Returns a conservative capability set for a capture backend short label; unknown backends
    /// only declare cursor exclusion.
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
            // `GDI`, `Stub` and unknown backends all use the most conservative capability set.
            _ => Self {
                supports_embedded: false,
                supports_separate_shape: false,
                supports_excluded: true,
            },
        }
    }

    /// Returns the capture mode implied by a legacy backend; unknown labels return `None` and never
    /// masquerade as known capabilities.
    pub fn legacy_capture_mode_for_backend(label: &str) -> Option<CursorCaptureMode> {
        match label {
            "SCK" | "PipeWire" => Some(CursorCaptureMode::Embedded),
            "DXGI" | "X11" => Some(CursorCaptureMode::Separate),
            "GDI" | "Stub" => Some(CursorCaptureMode::Excluded),
            _ => None,
        }
    }
}

/// Host capture and presentation negotiation result; `fallback_reason` only appears on a real
/// fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostCursorResolution {
    pub capture_mode: CursorCaptureMode,
    pub presentation: CursorPresentation,
    pub fallback_reason: Option<CursorFallbackReason>,
}

/// Computes the host-side target mode from the requested mode, view permission, backend
/// capabilities and privacy state.
///
/// Privacy state records `PrivacySuppressed` only when it can switch to `Excluded` and keep a
/// usable local pointer;
/// when the backend has no viable alternative the original interaction path is kept, so "privacy
/// fallback" never becomes "no cursor at all".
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

/// Source of the overlay cursor position; normalized coordinates use `0..=65535`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CursorOverlayPlacement {
    LocalPointer,
    RemoteNormalized { x_norm: u16, y_norm: u16 },
}

/// Viewer rendering instruction.
///
/// Under FullControl the caller must apply `hide_native` and `overlay` atomically, so pointer
/// replacement shows at most one cursor;
/// view-only is an observation overlay: the native navigation pointer and the host-authoritative
/// remote cursor may both be visible, but the native pointer is never hidden.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorRenderDecision {
    pub presentation: CursorPresentation,
    pub hide_native: bool,
    pub overlay: Option<CursorOverlayPlacement>,
}

/// Snapshot of the local window state and the host's latest cursor state needed for viewer
/// rendering.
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
    /// Failure is modelled explicitly: an unconfirmed hide request is not a failure, but a known
    /// failure never draws a custom overlay.
    pub native_hide_failed: bool,
    pub pointer_lock_active: bool,
}

impl Default for ViewerCursorDecisionInput {
    /// Returns a safe inactive-window default; any missing state falls back to the native local
    /// pointer.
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

/// Computes the viewer rendering instruction, enforcing the FullControl pointer-replacement and
/// view-only observation-overlay invariants separately.
///
/// FullControl guarantee: `embedded_visible + native_visible + overlay_visible <= 1`;
/// any `hide_native == false` or failed native hide forbids a custom overlay. View-only has its own
/// observation semantics:
/// the native pointer stays for local navigation while the remote cursor may be drawn at
/// host-authoritative coordinates, never replacing the local pointer.
pub fn resolve_viewer_cursor_decision(input: ViewerCursorDecisionInput) -> CursorRenderDecision {
    let native = CursorRenderDecision {
        presentation: CursorPresentation::NativeLocal,
        hide_native: false,
        overlay: None,
    };
    if !input.is_streaming || !input.window_active || input.pointer_over_local_ui {
        return native;
    }

    // View mode has no remote input ownership: the local native pointer always stays, and the
    // remote shape is only observed at host-authoritative coordinates.
    // This branch deliberately applies outside the canvas too, so an observer can move the local
    // mouse around the window without affecting the remote cursor.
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

    // Final FullControl gate: view mode already returned above; an overlay is never allowed while
    // the native pointer is not hidden.
    if decision.overlay.is_some() && (!decision.hide_native || input.native_hide_failed) {
        native
    } else {
        decision
    }
}
