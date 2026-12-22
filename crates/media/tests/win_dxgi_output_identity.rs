//! Windows DXGI output identity selection regression tests: stable device names first, then
//! explicit numbers, never silently falling back from a stale number to the primary/first display.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]
#![cfg(all(feature = "desktop", windows))]

use nndesk_application::ports::media::DisplayInfo;
use nndesk_media::select_dxgi_output_index;

fn display(id: u16, name: &str, is_primary: bool) -> DisplayInfo {
    DisplayInfo {
        id,
        name: name.to_owned(),
        is_primary,
        ..DisplayInfo::default()
    }
}

/// Verifies a recorded output device name takes priority over number offsets: after a PnP reorder,
/// even if display_id changed it stays locked to the same physical output.
#[test]
fn stored_output_name_wins_over_explicit_and_primary_ids() {
    let outputs = vec![
        display(0, r"\\.\DISPLAY1", true),
        display(1, r"\\.\DISPLAY2", false),
        display(2, r"\\.\DISPLAY3", false),
    ];
    assert_eq!(
        select_dxgi_output_index(&outputs, Some(r"\\.\DISPLAY3"), Some(1)),
        Some(2),
        "有稳定设备名时必须忽略偏移后的显式编号，避免串采到 DISPLAY2"
    );
    assert_eq!(
        select_dxgi_output_index(&outputs, Some(r"\\.\display1"), Some(2)),
        Some(0),
        "设备名匹配必须大小写不敏感"
    );
}

/// Verifies selection by explicit number when there is no device name; when a stale number does not
/// exist it returns None, without wrongly falling back to the primary or first display.
#[test]
fn explicit_display_id_never_falls_back_to_primary_or_first_when_stale() {
    let outputs = vec![
        display(0, r"\\.\DISPLAY1", true),
        display(2, r"\\.\DISPLAY3", false),
    ];
    assert_eq!(
        select_dxgi_output_index(&outputs, None, Some(2)),
        Some(1),
        "无设备名时必须精确匹配显式 display_id"
    );
    assert_eq!(
        select_dxgi_output_index(&outputs, None, Some(9)),
        None,
        "陈旧显式 display_id 必须失败，禁止回落主屏/首屏"
    );
    assert_eq!(
        select_dxgi_output_index(&outputs, Some(r"\\.\DISPLAY9"), Some(2)),
        None,
        "已记录设备名失效时必须失败，不得退回可能被复用的显式编号"
    );
}

/// Verifies the primary display is chosen only when there is neither a device name nor an explicit
/// number (initialization default primary), then the first output.
#[test]
fn default_selection_prefers_primary_then_first_output() {
    let outputs = vec![
        display(3, r"\\.\DISPLAY4", false),
        display(1, r"\\.\DISPLAY2", true),
    ];
    assert_eq!(select_dxgi_output_index(&outputs, None, None), Some(1));
    let outputs_without_primary = vec![
        display(3, r"\\.\DISPLAY4", false),
        display(1, r"\\.\DISPLAY2", false),
    ];
    assert_eq!(
        select_dxgi_output_index(&outputs_without_primary, None, None),
        Some(0)
    );
    assert_eq!(select_dxgi_output_index(&[], None, None), None);
}
