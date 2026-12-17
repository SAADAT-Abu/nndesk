//! Windows DXGI 输出身份选择回归测试：优先稳定设备名，其次显式编号，绝不把陈旧编号静默回落到主屏/首屏。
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

/// 验证已记录输出设备名优先于编号偏移：PnP 重排后即使 display_id 变了仍锁定同一物理输出。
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

/// 验证没有设备名时按显式编号选择；陈旧编号不存在时返回 None，不错误回落到主屏或首屏。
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

/// 验证既无设备名也无显式编号（初始化默认主屏）时才选择主屏，其次首个输出。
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
