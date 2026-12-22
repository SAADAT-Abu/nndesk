//! Regression tests for the screen capture layer's delegation of exact virtual display
//! classification and `DISPLAY_DEVICE_ACTIVE` active child monitor filtering.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_domain::{DISPLAY_MONITOR_ACTIVE_FLAG, GdiMonitorRecord};
use nndesk_media::{
    capture::evaluate_output_virtual_and_fallback_label, is_microsoft_basic_render_adapter,
    is_virtual_display_device_string, should_include_dxgi_adapter_output,
};

/// Verifies `is_virtual_display_device_string` delegates to the domain layer's exact
/// classification, never misjudging physical PnP hardware IDs or panel names containing short
/// substrings as virtual displays.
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

    // Real physical panel/hardware IDs that were once misjudged as super displays because they
    // contained "idd"/"vdd"/"sdd"/"mtt"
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

/// Root-cause regression: when `mon_idx = 0` holds a leftover inactive (`StateFlags == 0`)
/// disconnected virtual monitor entry,
/// and `mon_idx = 1` is the real active physical internal display carrying
/// `DISPLAY_DEVICE_ACTIVE (0x0000_0001)` (with a hardware ID containing `idd`/`mtt`),
/// it must judge `is_virtual == false` exactly and extract the active physical display model label.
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

/// Verifies really activated IddCx virtual displays (whether from the GDI adapter description/ID or
/// an active child monitor entry) are accurately recognized as `is_virtual == true`.
#[test]
fn evaluate_output_virtual_detects_active_iddcx_adapter_and_active_virtual_monitor() {
    // Scenario A: DXGI shows the Microsoft Basic Render Driver, but the GDI adapter layer is the
    // MttVDD virtual graphics card, and the child monitor is a Generic PnP Monitor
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

    // Scenario B: the child monitor is active (StateFlags contains DISPLAY_DEVICE_ACTIVE) and
    // carries clear virtual driver traits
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

    // Scenario C: verifies the Basic Render Driver and the DXGI output inclusion rules work
    // together correctly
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
