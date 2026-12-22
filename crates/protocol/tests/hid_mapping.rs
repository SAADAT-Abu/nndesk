//! Tests for the USB HID Usage Page 0x07 cross-platform keyboard hub two-way mapping, special key
//! handling and reversible modifier remapping.
//!
//! @author kongweiguang

use std::collections::HashSet;

use nndesk_domain::DeviceOs;
use nndesk_protocol::{
    ModifierFlags,
    hid::{
        HID_KEY_TABLE, LINUX_EVDEV_TO_X11_OFFSET, MacKeyMapping, MacKeyboardLayout,
        MacModifierTarget, ModifierMappingPolicy, evdev_to_x11_keycode, hid_to_key_name,
        hid_to_linux_evdev, hid_to_mac_keycode, hid_to_mac_keycode_for_layout, hid_to_win_scancode,
        hid_to_x11_keycode, key_name_to_hid, linux_evdev_to_hid, mac_keycode_to_hid,
        mac_keycode_to_hid_for_layout, resolve_hid_usage, usage, win_scancode_to_hid,
        x11_keycode_to_evdev, x11_keycode_to_hid,
    },
};

#[test]
fn hid_table_meets_coverage_and_uniqueness_invariants() {
    assert!(
        HID_KEY_TABLE.len() >= 110,
        "HID 常量映射表应至少覆盖 110 键，当前仅 {} 键",
        HID_KEY_TABLE.len()
    );

    let mut seen_hid = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut seen_win = HashSet::new();
    let mut seen_linux = HashSet::new();
    let mut seen_mac_canonical = HashSet::new();

    for entry in HID_KEY_TABLE {
        assert!(
            seen_hid.insert(entry.hid),
            "重复的 USB HID Usage ID: 0x{:02X}",
            entry.hid
        );
        assert!(
            seen_names.insert(entry.canonical_name),
            "重复的规范键名: {}",
            entry.canonical_name
        );
        if let Some(w) = entry.win
            && w.code != 0
        {
            assert!(
                seen_win.insert((w.code, w.extended)),
                "重复的 Windows Set-1 扫描码: code=0x{:02X}, extended={}",
                w.code,
                w.extended
            );
        }
        if let Some(evdev) = entry.linux_evdev {
            assert!(
                seen_linux.insert(evdev),
                "重复的 Linux evdev 键码: {evdev} (hid=0x{:02X})",
                entry.hid
            );
        }
        if entry.mac_reverse_canonical
            && let Some(mac) = entry.mac_ansi
        {
            assert!(
                seen_mac_canonical.insert(mac),
                "重复的 macOS 规范 CGKeyCode: 0x{mac:02X} (hid=0x{:02X})",
                entry.hid
            );
        }
    }
}

#[test]
fn hid_table_roundtrips_across_key_names_windows_macos_linux_and_x11() {
    for entry in HID_KEY_TABLE {
        assert_eq!(hid_to_key_name(entry.hid), Some(entry.canonical_name));
        assert_eq!(key_name_to_hid(entry.canonical_name), Some(entry.hid));

        if let Some(w) = entry.win {
            assert_eq!(hid_to_win_scancode(entry.hid), Some(w));
            if w.code != 0 {
                let wire = w.to_wire_scancode();
                assert_eq!(
                    win_scancode_to_hid(wire),
                    Some(entry.hid),
                    "Windows 扫描码 0x{wire:04X} 未能反查回 HID 0x{:02X}",
                    entry.hid
                );
            }
        }

        if let Some(mac) = entry.mac_ansi {
            assert_eq!(hid_to_mac_keycode(entry.hid), Some(mac));
            if entry.mac_reverse_canonical {
                assert_eq!(
                    mac_keycode_to_hid(mac),
                    Some(entry.hid),
                    "macOS CGKeyCode 0x{mac:02X} 未能反查回 HID 0x{:02X}",
                    entry.hid
                );
            }
        }

        if let Some(evdev) = entry.linux_evdev {
            assert_eq!(hid_to_linux_evdev(entry.hid), Some(evdev));
            assert_eq!(linux_evdev_to_hid(evdev), Some(entry.hid));

            let x11 = evdev_to_x11_keycode(evdev);
            assert_eq!(x11, evdev + LINUX_EVDEV_TO_X11_OFFSET);
            assert_eq!(hid_to_x11_keycode(entry.hid), Some(x11));
            assert_eq!(x11_keycode_to_evdev(x11), Some(evdev));
            assert_eq!(x11_keycode_to_hid(x11), Some(entry.hid));
        }
    }

    // An X11 keycode below 8 must safely return None, never underflowing an unsigned value
    for low in 0..LINUX_EVDEV_TO_X11_OFFSET {
        assert_eq!(x11_keycode_to_evdev(low), None);
        assert_eq!(x11_keycode_to_hid(low), None);
    }
}

#[test]
fn special_keys_iso_layout_modifiers_and_aliases_map_accurately() {
    // Special semantics of Pause/Break and PrintScreen / NumLock / ContextMenu
    let pause = hid_to_win_scancode(usage::PAUSE).expect("pause win");
    assert_eq!(pause.vk_fallback, Some(0x13));
    assert_eq!(win_scancode_to_hid(0xE11D), Some(usage::PAUSE));
    assert_eq!(win_scancode_to_hid(0xE145), Some(usage::PAUSE));
    assert_eq!(hid_to_mac_keycode(usage::PAUSE), Some(0x71)); // F15

    let prtsc = hid_to_win_scancode(usage::PRINT_SCREEN).expect("printscreen win");
    assert!(prtsc.extended);
    assert_eq!(prtsc.code, 0x37);
    assert_eq!(prtsc.vk_fallback, Some(0x2C));
    assert_eq!(hid_to_mac_keycode(usage::PRINT_SCREEN), Some(0x69)); // F13

    let numlock = hid_to_win_scancode(usage::NUM_LOCK).expect("numlock win");
    assert!(numlock.extended);
    assert_eq!(numlock.code, 0x45);
    assert_eq!(numlock.vk_fallback, Some(0x90));
    assert_eq!(hid_to_mac_keycode(usage::NUM_LOCK), Some(0x47)); // Clear

    let ctx = hid_to_win_scancode(usage::CONTEXT_MENU).expect("contextmenu win");
    assert!(ctx.extended);
    assert_eq!(ctx.code, 0x5D);
    assert_eq!(hid_to_linux_evdev(usage::CONTEXT_MENU), Some(127));

    // Precise distinction and two-way restoration of 0x0A / 0x32 on macOS ANSI and ISO keyboards
    assert_eq!(
        hid_to_mac_keycode_for_layout(usage::GRAVE, MacKeyboardLayout::Ansi),
        Some(0x32)
    );
    assert_eq!(
        hid_to_mac_keycode_for_layout(usage::INTL_BACKSLASH, MacKeyboardLayout::Ansi),
        Some(0x0A)
    );
    assert_eq!(
        hid_to_mac_keycode_for_layout(usage::GRAVE, MacKeyboardLayout::Iso),
        Some(0x0A)
    );
    assert_eq!(
        hid_to_mac_keycode_for_layout(usage::INTL_BACKSLASH, MacKeyboardLayout::Iso),
        Some(0x32)
    );
    assert_eq!(
        mac_keycode_to_hid_for_layout(0x0A, MacKeyboardLayout::Iso),
        Some(usage::GRAVE)
    );
    assert_eq!(
        mac_keycode_to_hid_for_layout(0x32, MacKeyboardLayout::Iso),
        Some(usage::INTL_BACKSLASH)
    );

    // Canonical reverse lookup of F13/F14/F15/Help
    assert_eq!(mac_keycode_to_hid(0x69), Some(usage::F13));
    assert_eq!(mac_keycode_to_hid(0x6B), Some(usage::F14));
    assert_eq!(mac_keycode_to_hid(0x71), Some(usage::F15));
    assert_eq!(mac_keycode_to_hid(0x72), Some(usage::HELP));
    assert_eq!(hid_to_mac_keycode(usage::INSERT), Some(0x72));

    // Full coverage of left/right modifiers 0xE0..=0xE7 without mixing up left and right
    let modifiers = [
        (usage::CONTROL_LEFT, 0x001Du32, 0x3Bu16, 29u16),
        (usage::SHIFT_LEFT, 0x002Au32, 0x38u16, 42u16),
        (usage::ALT_LEFT, 0x0038u32, 0x3Au16, 56u16),
        (usage::META_LEFT, 0xE05Bu32, 0x37u16, 125u16),
        (usage::CONTROL_RIGHT, 0xE01Du32, 0x3Eu16, 97u16),
        (usage::SHIFT_RIGHT, 0x0036u32, 0x3Cu16, 54u16),
        (usage::ALT_RIGHT, 0xE038u32, 0x3Du16, 100u16),
        (usage::META_RIGHT, 0xE05Cu32, 0x36u16, 126u16),
    ];
    for (hid, win_wire, mac_kc, linux_kc) in modifiers {
        assert_eq!(
            hid_to_win_scancode(hid).map(nndesk_protocol::hid::WinScancode::to_wire_scancode),
            Some(win_wire)
        );
        assert_eq!(win_scancode_to_hid(win_wire), Some(hid));
        assert_eq!(hid_to_mac_keycode(hid), Some(mac_kc));
        assert_eq!(mac_keycode_to_hid(mac_kc), Some(hid));
        assert_eq!(hid_to_linux_evdev(hid), Some(linux_kc));
        assert_eq!(linux_evdev_to_hid(linux_kc), Some(hid));
    }

    // Common GPUI/W3C aliases and resolve_hid_usage priority checks
    assert_eq!(key_name_to_hid("ESC"), Some(usage::ESCAPE));
    assert_eq!(key_name_to_hid("Return"), Some(usage::ENTER));
    assert_eq!(key_name_to_hid("ArrowLeft"), Some(usage::ARROW_LEFT));
    assert_eq!(key_name_to_hid(" "), Some(usage::SPACE));
    assert_eq!(key_name_to_hid("Break"), Some(usage::PAUSE));
    assert_eq!(key_name_to_hid("Clear"), Some(usage::NUM_LOCK));
    assert_eq!(key_name_to_hid("KP_Enter"), Some(usage::NUMPAD_ENTER));
    assert_eq!(resolve_hid_usage(0x001E, Some(usage::Z)), Some(usage::Z));
    assert_eq!(resolve_hid_usage(0x001E, None), Some(usage::A));
    assert_eq!(resolve_hid_usage(0x001E, Some(0)), Some(usage::A));
}

#[test]
fn modifier_mapping_policy_is_bidirectional_and_reversible_for_all_bijections() {
    let permutations = [
        MacKeyMapping {
            win_key: MacModifierTarget::Command,
            alt_key: MacModifierTarget::Option,
            ctrl_key: MacModifierTarget::Control,
        },
        MacKeyMapping::ctrl_command_swap(),
        MacKeyMapping {
            win_key: MacModifierTarget::Option,
            alt_key: MacModifierTarget::Command,
            ctrl_key: MacModifierTarget::Control,
        },
        MacKeyMapping {
            win_key: MacModifierTarget::Option,
            alt_key: MacModifierTarget::Control,
            ctrl_key: MacModifierTarget::Command,
        },
        MacKeyMapping {
            win_key: MacModifierTarget::Control,
            alt_key: MacModifierTarget::Command,
            ctrl_key: MacModifierTarget::Option,
        },
        MacKeyMapping {
            win_key: MacModifierTarget::Command,
            alt_key: MacModifierTarget::Control,
            ctrl_key: MacModifierTarget::Option,
        },
    ];

    let all_modifiers = [
        usage::CONTROL_LEFT,
        usage::SHIFT_LEFT,
        usage::ALT_LEFT,
        usage::META_LEFT,
        usage::CONTROL_RIGHT,
        usage::SHIFT_RIGHT,
        usage::ALT_RIGHT,
        usage::META_RIGHT,
    ];

    for mapping in permutations {
        assert!(mapping.is_bijective());
        let to_mac =
            ModifierMappingPolicy::for_os_pair(DeviceOs::Windows, DeviceOs::MacOs, mapping);
        let from_mac =
            ModifierMappingPolicy::for_os_pair(DeviceOs::MacOs, DeviceOs::Linux, mapping);
        assert_eq!(to_mac.inverse(), from_mac);

        for hid in all_modifiers {
            let mapped = to_mac.remap_hid_usage(hid);
            let roundtrip = from_mac.remap_hid_usage(mapped);
            assert_eq!(
                roundtrip, hid,
                "修饰键 0x{hid:02X} 在 {mapping:?} 下未可逆还原"
            );
        }
        // Non-modifier keys (such as A) stay unchanged
        assert_eq!(to_mac.remap_hid_usage(usage::A), usage::A);
        assert_eq!(from_mac.remap_hid_usage(usage::A), usage::A);

        // All 16 ModifierFlags combinations are fully reversible both ways
        for bits in 0u8..16 {
            let flags = ModifierFlags(bits);
            let mapped = to_mac.remap_modifier_flags(flags);
            let restored = from_mac.remap_modifier_flags(mapped);
            assert_eq!(restored, flags);
            assert_eq!(
                mapped.contains(ModifierFlags::SHIFT),
                flags.contains(ModifierFlags::SHIFT)
            );
        }
    }

    // Dedicated check of the Ctrl <-> Command swap preset (preserving left/right)
    let swap = ModifierMappingPolicy::ToMacOs(MacKeyMapping::ctrl_command_swap());
    assert_eq!(swap.remap_hid_usage(usage::CONTROL_LEFT), usage::META_LEFT);
    assert_eq!(
        swap.remap_hid_usage(usage::CONTROL_RIGHT),
        usage::META_RIGHT
    );
    assert_eq!(swap.remap_hid_usage(usage::META_LEFT), usage::CONTROL_LEFT);
    assert_eq!(
        swap.remap_hid_usage(usage::META_RIGHT),
        usage::CONTROL_RIGHT
    );
    assert_eq!(swap.remap_hid_usage(usage::ALT_LEFT), usage::ALT_LEFT);

    // Same-platform OS pairs return Identity
    assert_eq!(
        ModifierMappingPolicy::for_os_pair(
            DeviceOs::Windows,
            DeviceOs::Linux,
            MacKeyMapping::ctrl_command_swap()
        ),
        ModifierMappingPolicy::Identity
    );
    assert_eq!(
        ModifierMappingPolicy::for_os_pair(
            DeviceOs::MacOs,
            DeviceOs::MacOs,
            MacKeyMapping::ctrl_command_swap()
        ),
        ModifierMappingPolicy::Identity
    );

    // Non-bijective configs are detected accurately
    let non_bijective = MacKeyMapping {
        win_key: MacModifierTarget::Command,
        alt_key: MacModifierTarget::Command,
        ctrl_key: MacModifierTarget::Control,
    };
    assert!(!non_bijective.is_bijective());
}

#[test]
fn fullwidth_and_cjk_ime_punctuation_map_to_physical_hid_keys() {
    let cases = [
        ("，", 0x36u16, 0x33u32), // Comma
        ("。", 0x37, 0x34),       // Period
        ("《", 0x36, 0x33),       // Shift+Comma
        ("〈", 0x36, 0x33),
        ("》", 0x37, 0x34), // Shift+Period
        ("〉", 0x37, 0x34),
        ("、", 0x31, 0x2B), // Backslash
        ("【", 0x2F, 0x1A), // BracketLeft
        ("「", 0x2F, 0x1A),
        ("『", 0x2F, 0x1A),
        ("〔", 0x2F, 0x1A),
        ("】", 0x30, 0x1B), // BracketRight
        ("」", 0x30, 0x1B),
        ("』", 0x30, 0x1B),
        ("〕", 0x30, 0x1B),
        ("；", 0x33, 0x27), // Semicolon
        ("：", 0x33, 0x27),
        ("‘", 0x34, 0x28), // Quote
        ("’", 0x34, 0x28),
        ("“", 0x34, 0x28),
        ("”", 0x34, 0x28),
        ("·", 0x35, 0x29), // Grave
        ("～", 0x35, 0x29),
        ("\u{301C}", 0x35, 0x29),
        ("？", 0x38, 0x35), // Slash
        ("／", 0x38, 0x35),
        ("！", 0x1E, 0x02), // 1
        ("￥", 0x21, 0x05), // 4
        ("……", 0x23, 0x07), // 6
        ("…", 0x23, 0x07),
        ("（", 0x26, 0x0A), // 9
        ("）", 0x27, 0x0B), // 0
        ("——", 0x2D, 0x0C), // -
        ("—", 0x2D, 0x0C),
        ("－", 0x2D, 0x0C),
        ("＝", 0x2E, 0x0D), // =
        ("＋", 0x2E, 0x0D),
        ("０", 0x27, 0x0B),
        ("Ａ", 0x04, 0x1E),
        ("ｚ", 0x1D, 0x2C),
        ("\u{3000}", 0x2C, 0x39), // Fullwidth Space
    ];

    for (key_name, expected_hid, expected_scancode) in cases {
        let hid = key_name_to_hid(key_name)
            .unwrap_or_else(|| panic!("中文/全角键 {key_name:?} 应解析为物理 HID Usage"));
        assert_eq!(hid, expected_hid, "键 {key_name:?} 的 HID 映射不匹配");
        let win_sc = hid_to_win_scancode(hid).expect("应存在对应 Windows Set-1 扫描码");
        assert_eq!(
            win_sc.to_wire_scancode(),
            expected_scancode,
            "键 {key_name:?} 的 Windows 扫描码不匹配"
        );
    }
}
