//! 屏幕采集层虚拟屏精确分类委托与 `DISPLAY_DEVICE_ACTIVE` 活跃子监视器过滤回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_domain::{DISPLAY_MONITOR_ACTIVE_FLAG, GdiMonitorRecord};
use nndesk_media::{
    capture::evaluate_output_virtual_and_fallback_label, is_microsoft_basic_render_adapter,
    is_virtual_display_device_string, should_include_dxgi_adapter_output,
};

/// 验证 `is_virtual_display_device_string` 已委托领域层精确分类，绝不把含短子串的物理 PnP 硬件 ID 或面板名误判为虚拟屏。
#[test]
fn capture_virtual_display_string_delegates_to_domain_without_short_token_false_positive() {
    assert!(is_virtual_display_device_string("NNDesk Virtual Display"));
    assert!(is_virtual_display_device_string("Virtual Display Driver"));
    assert!(is_virtual_display_device_string(
        "Parsec Virtual Display Adapter"
    ));
    assert!(is_virtual_display_device_string(
        "GameViewer Virtual Display"
    ));
    assert!(is_virtual_display_device_string(
        "SudoVDA Virtual Display Adapter"
    ));

    // 过去曾因含 "idd"/"vdd"/"sdd"/"mtt" 被误判为超级屏的真实物理面板/硬件 ID
    let physical_samples = [
        "DISPLAY\\BOE0A5F\\4&1a2b3idd&0&UID265988",
        "MONITOR\\LEN41A0\\4&2f9sdd01&0&UID8388688",
        "MONITOR\\MTT2240\\4&7c3vdd9a&0&UID265988",
        "Wide viewing angle & High density FlexView Display 2240x1400",
        "Intel(R) Iris(R) Xe Graphics",
        "Microsoft Basic Render Driver",
    ];
    for sample in physical_samples {
        assert!(
            !is_virtual_display_device_string(sample),
            "物理屏描述或硬件 ID `{sample}` 绝不能被判定为虚拟屏"
        );
    }
}

/// 根因回归：当 `mon_idx = 0` 残留非活跃（`StateFlags == 0`）的已断开虚拟监视器条目、
/// 而 `mon_idx = 1` 才是携带 `DISPLAY_DEVICE_ACTIVE (0x0000_0001)` 的真实活跃物理内屏（且硬件 ID 含 `idd`/`mtt`）时，
/// 必须精确判定 `is_virtual == false` 并提取活跃物理屏型号标签。
#[test]
fn evaluate_output_virtual_ignores_inactive_ghost_monitor_at_slot_zero() {
    let monitors = vec![
        GdiMonitorRecord {
            device_string: "Virtual Display Driver".to_owned(),
            device_id: "MONITOR\\MTT1337\\0000".to_owned(),
            state_flags: 0, // 未置 DISPLAY_DEVICE_ACTIVE 的死残留条目
        },
        GdiMonitorRecord {
            device_string: "Lenovo 2240x1400 IPS Panel".to_owned(),
            device_id: "MONITOR\\BOE0A5F\\4&1a2b3idd&0&UID265988".to_owned(),
            state_flags: DISPLAY_MONITOR_ACTIVE_FLAG,
        },
    ];
    let (is_virtual, fallback_label) = evaluate_output_virtual_and_fallback_label(
        "Intel(R) Iris(R) Xe Graphics",
        Some((
            "Intel(R) Iris(R) Xe Graphics",
            "PCI\\VEN_8086&DEV_A7A0&SUBSYS_380117AA",
        )),
        &monitors,
    );
    assert!(
        !is_virtual,
        "物理显卡 + 活跃物理内屏绝不能被槽位 0 的非活跃残留虚拟屏污染"
    );
    assert_eq!(
        fallback_label.as_deref(),
        Some("Lenovo 2240x1400 IPS Panel")
    );
}

/// 验证真实激活的 IddCx 虚拟屏（无论来自 GDI 适配器描述/ID 还是活跃子监视器条目）均能被准确识别为 `is_virtual == true`。
#[test]
fn evaluate_output_virtual_detects_active_iddcx_adapter_and_active_virtual_monitor() {
    // 场景 A：DXGI 显示为 Microsoft Basic Render Driver，但 GDI 适配器层为 MttVDD 虚拟显卡，子监视器为 Generic PnP Monitor
    let generic_active = vec![GdiMonitorRecord {
        device_string: "Generic PnP Monitor".to_owned(),
        device_id: "MONITOR\\MTT1337\\0001".to_owned(),
        state_flags: DISPLAY_MONITOR_ACTIVE_FLAG,
    }];
    let (is_virtual_a, label_a) = evaluate_output_virtual_and_fallback_label(
        "Microsoft Basic Render Driver",
        Some(("Virtual Display Driver", "ROOT\\MTTVDD\\0000")),
        &generic_active,
    );
    assert!(is_virtual_a);
    assert_eq!(label_a.as_deref(), Some("Microsoft Basic Render Driver"));

    // 场景 B：子监视器处于活跃态（StateFlags 含 DISPLAY_DEVICE_ACTIVE）且携带明确虚拟驱动特征
    let active_virtual_mon = vec![
        GdiMonitorRecord {
            device_string: "Generic PnP Monitor".to_owned(),
            device_id: "MONITOR\\OLD0001\\0000".to_owned(),
            state_flags: 0,
        },
        GdiMonitorRecord {
            device_string: "Parsec Virtual Display Adapter".to_owned(),
            device_id: "MONITOR\\PARSECVDA\\0002".to_owned(),
            state_flags: DISPLAY_MONITOR_ACTIVE_FLAG,
        },
    ];
    let (is_virtual_b, label_b) =
        evaluate_output_virtual_and_fallback_label("Some Adapter", None, &active_virtual_mon);
    assert!(is_virtual_b);
    assert_eq!(label_b.as_deref(), Some("Parsec Virtual Display Adapter"));

    // 场景 C：验证 Basic Render Driver 与 DXGI 输出纳入规则联动无误
    assert!(is_microsoft_basic_render_adapter(
        0x1414,
        0x008C,
        "Microsoft Basic Render Driver"
    ));
    assert!(!should_include_dxgi_adapter_output(
        0x1414,
        0x008C,
        2,
        "Microsoft Basic Render Driver",
        false,
        false,
        true
    ));
    assert!(should_include_dxgi_adapter_output(
        0x1414,
        0x008C,
        2,
        "Microsoft Basic Render Driver",
        true,
        false,
        true
    ));
}
