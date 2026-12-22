//! Cross-platform testable display identity normalization: maps OS enumeration results into stable
//! device identities the host can match precisely.
//!
//! Design: virtual display driver handles and capture enumeration are two completely separate
//! paths, and the host orchestration layer can only align driver handles to system display numbers
//! through real device identities (not enumeration order or temporary numbers). The macOS capture
//! side used to write names as
//! `External Display N` with `is_virtual` always 0, while `CGVirtualDisplay` handles carry the real
//! `CGDirectDisplayID` (`cgdisplay:{id}`), so the two could never match and identity confirmation
//! after mounting a virtual display always failed.
//! Guessing the other way is not acceptable either: guessing by order or "every external display is
//! virtual" would mislabel real external displays as virtual and break the physical display
//! topology.
//!
//! Trade-off: the module is independent of `cfg`; the platform check (`CGDisplayVendorNumber`)
//! stays on the macOS capture side, while the real
//! naming and decision rules live here, so the virtual display identity logic can be
//! regression-tested on Windows/Linux.
//!
//! @author kongweiguang

/// EDID vendor number described by NNDesk's `CGVirtualDisplay`.
///
/// It must match exactly the `MAC_VIRTUAL_DISPLAY_VENDOR_ID` written by `nndesk-infrastructure`
/// when creating virtual displays:
/// the capture side recognizes "virtual displays created by this app" only by it, and other
/// external and built-in displays keep their physical identity. The media layer cannot depend on
/// infrastructure (the dependency goes the other way), so an equal-valued constant is kept here
/// instead of a cross-layer reference.
pub const MAC_VIRTUAL_DISPLAY_VENDOR_ID: u32 = 0x4E4E;

/// macOS virtual display device identity prefix; it must match the driver handle token
/// `slot={slot};device=cgdisplay:{id}` exactly.
pub const MAC_DISPLAY_DEVICE_PREFIX: &str = "cgdisplay:";

/// Virtual displays are recognized only by the driver vendor identifier, so ordinary external or
/// built-in displays are not marked virtual and their physical presentation broken.
pub const fn is_mac_virtual_display(vendor_id: u32) -> bool {
    vendor_id == MAC_VIRTUAL_DISPLAY_VENDOR_ID
}

/// Generates the display name the capture side publishes.
///
/// Virtual displays use the real `CGDirectDisplayID` as their identity (from the same source as the
/// driver handle token, guaranteeing an exact match),
/// while physical displays keep the system name as-is, keeping the UI presentation of ordinary
/// displays identical to past behaviour.
pub fn mac_display_name(cg_display_id: u32, is_virtual: bool, system_name: &str) -> String {
    if is_virtual {
        format!("{MAC_DISPLAY_DEVICE_PREFIX}{cg_display_id}")
    } else {
        system_name.to_owned()
    }
}

/// Parses a virtual display identity name back into a `CGDirectDisplayID`.
///
/// Accepts only normalized decimal, refusing composite tokens like `cgdisplay:virtual:{id}` or
/// forms with leading zeros,
/// and also refusing `0` (CoreGraphics uses 0 for invalid/creation failed), so identity matching
/// never degrades into a fuzzy "contains some number" match.
pub fn parse_mac_virtual_display_name(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix(MAC_DISPLAY_DEVICE_PREFIX)?;
    let id = suffix.parse::<u32>().ok()?;
    (id != 0 && id.to_string() == suffix).then_some(id)
}
