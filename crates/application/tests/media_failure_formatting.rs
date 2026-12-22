//! Regression tests for application-layer unified diagnostic formatting of host media pipeline
//! startup failures and duplicate prefix stripping.
//!
//! @author kongweiguang

use nndesk_application::{
    AppError, format_host_media_start_failure, is_graphics_capture_unsupported_reason,
    is_windows_access_denied_reason, strip_redundant_media_error_prefix,
};

/// Verifies that duplicated nested media error prefixes are fully stripped, so no concatenation
/// like "Host media pipeline failed to start: media pipeline error: ..." is produced.
#[test]
fn strip_redundant_media_error_prefix_cleans_nested_wrappers() {
    let nested = "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)";
    assert_eq!(
        strip_redundant_media_error_prefix(nested),
        "D3D11CreateDevice 失败 (0x887A0004)"
    );
    assert_eq!(
        strip_redundant_media_error_prefix("媒体管线错误：自定义编码异常"),
        "自定义编码异常"
    );
}

/// Verifies that the `0x887A0004` / `D3D11CreateDevice` error from Issue #2 is converted into a
/// clear readable explanation,
/// and that lock screen `0x80070005`, no active display output and ordinary errors are all
/// classified by a single source of truth.
#[test]
fn format_host_media_start_failure_classifies_known_root_causes() {
    let d3d_err = AppError::Media(
        "D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)".to_owned(),
    );
    assert!(is_graphics_capture_unsupported_reason(&d3d_err.to_string()));
    let formatted_d3d = format_host_media_start_failure(&d3d_err);
    assert!(formatted_d3d.contains("0x887A0004"));
    assert!(formatted_d3d.contains("graphics driver"));
    assert!(!formatted_d3d.contains("媒体管线错误："));
    assert!(!formatted_d3d.contains("Media pipeline error:"));

    let uac_err =
        AppError::Media("DuplicateOutput 失败：Access is denied. (0x80070005)".to_owned());
    assert!(is_windows_access_denied_reason(&uac_err.to_string()));
    let formatted_uac = format_host_media_start_failure(&uac_err);
    assert!(formatted_uac.contains("0x80070005"));
    assert!(formatted_uac.contains("Background system service"));

    let no_display = AppError::Media("未检测到任何活跃的桌面 DXGI 显示器".to_owned());
    let formatted_headless = format_host_media_start_failure(&no_display);
    assert!(formatted_headless.contains("virtual display"));

    let generic = AppError::Media("编码器队列已满".to_owned());
    let formatted_generic = format_host_media_start_failure(&generic);
    assert_eq!(
        formatted_generic,
        "The host media pipeline failed to start: 编码器队列已满"
    );
}

/// Verifies that English media errors from translated producers get the same prefix stripping and
/// root cause classification as the legacy Chinese ones.
#[test]
fn english_media_errors_are_stripped_and_classified() {
    assert_eq!(
        strip_redundant_media_error_prefix(
            "The host media pipeline failed to start: Media pipeline error: encoder queue full"
        ),
        "encoder queue full"
    );

    let no_display = AppError::Media("No active DXGI display output available".to_owned());
    assert!(format_host_media_start_failure(&no_display).contains("virtual display"));

    let secure_desktop = AppError::Media("capture blocked on the secure desktop".to_owned());
    assert!(is_windows_access_denied_reason(&secure_desktop.to_string()));
    assert!(format_host_media_start_failure(&secure_desktop).contains("0x80070005"));

    let generic = AppError::Media("encoder queue full".to_owned());
    assert_eq!(
        format_host_media_start_failure(&generic),
        "The host media pipeline failed to start: encoder queue full"
    );
}
