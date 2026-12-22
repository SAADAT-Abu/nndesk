//! Cross-platform regression tests for normalizing macOS virtual display capture identity:
//! capture enumeration must use the real `CGDirectDisplayID` (`cgdisplay:{id}`) to recognize
//! NNDesk's own `CGVirtualDisplay` exactly,
//! ordinary physical displays (built-in and external) keep their names and identities unchanged,
//! and host identity matching does not degrade into guessing by index or "external means virtual".
//!
//! This file has no platform `cfg` gates, compiling and running 100% on Windows / Linux / macOS.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::{
    SessionTopologySyncState,
    ports::media::{DisplayInfo, VirtualDisplayHandle},
};
use nndesk_media::capture::display_identity::{
    MAC_DISPLAY_DEVICE_PREFIX, MAC_VIRTUAL_DISPLAY_VENDOR_ID, is_mac_virtual_display,
    mac_display_name, parse_mac_virtual_display_name,
};

/// A real `CGDirectDisplayID` (treated as the 32-bit number `CGVirtualDisplay` assigned) used for
/// identity round trip verification.
const VIRTUAL_CG_ID: u32 = 0x2B2B_0001;

/// Only the driver vendor ID can identify a virtual display, and ordinary graphics card/panel
/// vendor IDs must never be treated as virtual displays.
#[test]
fn only_driver_vendor_id_marks_a_display_virtual() {
    // Contract anchor: must match the vendorID `nndesk-infrastructure` writes when creating the
    // `CGVirtualDisplay`;
    // the two sides depend in opposite directions and cannot share the constant, so changing this
    // value must be synced with the driver side.
    assert_eq!(MAC_VIRTUAL_DISPLAY_VENDOR_ID, 0x4E4E);
    assert!(is_mac_virtual_display(MAC_VIRTUAL_DISPLAY_VENDOR_ID));
    for vendor in [
        0x0000_0000, // 未知厂商
        0x6100_0002, // Apple 内建面板
        0x756E_6B6E, // 无显示器时的系统占位屏
        0x10DE,      // NVIDIA
        0x8086,      // Intel
    ] {
        assert!(
            !is_mac_virtual_display(vendor),
            "厂商号 {vendor:#x} 不是虚拟屏驱动，必须保持物理屏身份"
        );
    }
}

/// A virtual display's identity name is made from the real CG number, physical display
/// (built-in/external) names are kept as-is, and ordinary displays look unchanged.
#[test]
fn virtual_display_name_uses_cg_id_while_physical_names_stay_unchanged() {
    assert_eq!(
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 2"),
        format!("{MAC_DISPLAY_DEVICE_PREFIX}{VIRTUAL_CG_ID}")
    );
    assert_eq!(
        mac_display_name(724_033_411, false, "External Display 2"),
        "External Display 2"
    );
    assert_eq!(
        mac_display_name(1, false, "Built-in Display"),
        "Built-in Display"
    );
    // Changes in enumeration order of the same virtual display do not affect identity: the name is
    // decided only by the CG number.
    assert_eq!(
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 9"),
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 1")
    );
}

/// The identity name must parse back to the same CG number, rejecting index-style or compound
/// tokens, so fuzzy matching cannot cross displays.
#[test]
fn virtual_display_name_round_trips_and_rejects_guessed_forms() {
    let identity = mac_display_name(VIRTUAL_CG_ID, true, "External Display 1");
    assert_eq!(
        parse_mac_virtual_display_name(&identity),
        Some(VIRTUAL_CG_ID)
    );
    for rejected in [
        "External Display 1",
        "Built-in Display",
        "cgdisplay:virtual:65537",
        "cgdisplay:",
        "cgdisplay:00",
        "cgdisplay:0",
        "cgdisplay:0x2b2b0001",
        "cgdisplay 2",
        "",
    ] {
        assert_eq!(
            parse_mac_virtual_display_name(rejected),
            None,
            "`{rejected}` 不能作为虚拟屏设备身份"
        );
    }
}

/// Host identity matching regression: the virtual display name the capture side publishes must
/// match the driver handle token exactly,
/// and a real external display (`External Display N`) is neither claimed as a new virtual display
/// nor blocks confirming the single candidate.
#[test]
fn host_identity_match_accepts_cg_identity_and_ignores_physical_externals() {
    let physical_external = DisplayInfo {
        id: 1,
        name: "External Display 2".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
        ..DisplayInfo::default()
    };
    let virtual_screen = DisplayInfo {
        id: 3,
        name: mac_display_name(VIRTUAL_CG_ID, true, "External Display 3"),
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
        ..DisplayInfo::default()
    };
    let displays = vec![physical_external.clone(), virtual_screen.clone()];
    let handle = VirtualDisplayHandle::new(1, format!("slot=0;device={}", virtual_screen.name));
    assert_eq!(handle.device_name(), Some(virtual_screen.name.as_str()));

    let previous = std::collections::HashSet::new();
    let matched =
        SessionTopologySyncState::attachment_target(&displays, &previous, handle.device_name())
            .expect("按 CG 身份必须能定位到唯一虚拟屏");
    assert_eq!(matched.id, virtual_screen.id);
    assert!(matched.is_virtual);

    // Without a device name only the single newly added virtual display can be claimed, and
    // physical external displays never take part as candidates.
    assert_eq!(
        SessionTopologySyncState::attachment_target(
            &[physical_external, virtual_screen.clone()],
            &previous,
            None
        )
        .map(|display| display.id),
        Some(virtual_screen.id)
    );
    // When only already published virtual displays remain in the system, they cannot be claimed
    // again as a "newly added virtual display".
    assert!(
        SessionTopologySyncState::attachment_target(
            std::slice::from_ref(&virtual_screen),
            &std::collections::HashSet::from([virtual_screen.name.clone()]),
            None
        )
        .is_none()
    );
}
