//! Single source of truth for virtual display driver family classification, GDI active monitor
//! filtering and DXGI two-pass output enumeration admission.
//!
//! Background and root-cause constraints:
//! - PnP hardware instance IDs of physical laptop panels and external monitors (e.g.
//!   `DISPLAY\BOE0A5F\4&1a2b3idd&0&UID265988`,
//!   `MONITOR\SDD2240\...`, `MONITOR\MTT1400\...`) often happen to contain short substrings like
//!   `idd`, `vdd`, `sdd`, `mtt`;
//! - this module is the one global source of truth across `nndesk-domain` / `nndesk-media` /
//!   `nndesk-infrastructure`,
//!   and must never do broad 3-letter substring matching on hardware `device_id`; it only matches
//!   known virtual display driver family signatures and explicit virtual display descriptions
//!   exactly;
//! - it also encapsulates GDI `DISPLAY_DEVICE_ACTIVE` active monitor filtering and the DXGI Pass 0
//!   (hardware) + Pass 1 (software-flagged virtual displays)
//!   two-pass enumeration ordering and dedup algorithm, eliminating `display_id` mismatches between
//!   the capture side and the resolution/DPI control side.
//!
//! @author kongweiguang

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// PCI Vendor ID of the Microsoft Basic Render Driver.
pub const MS_BASIC_RENDER_VENDOR_ID: u32 = 0x1414;

/// PCI Device ID of the Microsoft Basic Render Driver.
pub const MS_BASIC_RENDER_DEVICE_ID: u32 = 0x008C;

/// Win32 GDI `DISPLAY_DEVICE_ACTIVE` state bit (`0x0000_0001`), marking a monitor entry that is
/// actually online and lit.
pub const DISPLAY_MONITOR_ACTIVE_FLAG: u32 = 0x0000_0001;

/// Recognized common virtual display driver families.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDriverKind {
    NndeskIdd,
    SudoVda,
    GameViewerVdd,
    IddSampleOrMttVdd,
    ParsecVdd,
    OrayVdd,
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// Returns the readable driver family name for user-facing messages.
    ///
    /// Design constraint: kept consistent with the driver health diagnostics and settings page
    /// picker text.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::SudoVda => "SudoVDA Virtual Display (SudoMaker)",
            Self::GameViewerVdd => "GameViewer / UU Remote Virtual Display",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::OrayVdd => "Oray / ToDesk Virtual Display",
            Self::ThirdPartyVirtualDisplay => {
                "Third-party virtual display driver (Amyuni/Spacedesk)"
            }
        }
    }

    /// Returns the stable driver family identifier shared by persistence and the UI dropdown
    /// picker.
    ///
    /// Design constraint: once released, the serialized key name must not change, keeping older
    /// config files forward compatible.
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::NndeskIdd => "nndesk_idd",
            Self::SudoVda => "sudo_vda",
            Self::IddSampleOrMttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::GameViewerVdd => "gameviewer_vdd",
            Self::OrayVdd => "oray_vdd",
            Self::ThirdPartyVirtualDisplay => "third_party_vdd",
        }
    }

    /// Returns whether this driver family matches a user preference selector (supports stable ID,
    /// protocol ID or Chinese/English display name keywords).
    ///
    /// Design trade-off: an empty string and `"auto"` both mean automatic selection, returning
    /// `false` here and leaving it to the default priority ordering.
    pub fn matches_selector(self, selector: &str) -> bool {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return false;
        }
        let own_display = self.display_name().to_ascii_lowercase();
        if self.stable_id() == lower || own_display.contains(&lower) || lower.contains(&own_display)
        {
            return true;
        }
        match self {
            Self::NndeskIdd => lower.contains("nndesk"),
            Self::SudoVda => lower.contains("sudo"),
            Self::IddSampleOrMttVdd => {
                lower.contains("mtt")
                    || lower.contains("iddsample")
                    || lower.contains("mikethetech")
            }
            Self::ParsecVdd => lower.contains("parsec"),
            Self::GameViewerVdd => lower.contains("gameviewer") || lower.contains("uu"),
            Self::OrayVdd => {
                lower.contains("oray") || lower.contains("todesk") || lower.contains("sunlogin")
            }
            Self::ThirdPartyVirtualDisplay => {
                lower == "amyuni_usbmmidd_v2"
                    || lower.contains("amyuni")
                    || lower.contains("usbmmidd")
                    || lower.contains("spacedesk")
            }
        }
    }

    /// Returns the driver's automatic selection priority (lower value means higher priority).
    ///
    /// Design trade-off: `SudoVda` ranks after `NndeskIdd` and before `IddSampleOrMttVdd`,
    /// so when a host has several virtual display drivers the native dynamic resolution protocol is
    /// used first.
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::NndeskIdd => 0,
            Self::SudoVda => 1,
            Self::IddSampleOrMttVdd => 2,
            Self::ParsecVdd => 3,
            Self::GameViewerVdd => 4,
            Self::OrayVdd => 5,
            Self::ThirdPartyVirtualDisplay => 6,
        }
    }
}

/// Identifies the virtual display driver family exactly from the adapter/monitor description
/// `device_string` and the hardware `device_id`.
///
/// Design and safety constraints:
/// - never match short broad substrings such as `"idd"`, `"vdd"`, `"sdd"`, `"mtt"`, `"virtual"` on
///   `device_id`,
///   so physical displays containing incidental hex fragments or three-letter panel vendor codes
///   (e.g. a `2240x1400` laptop panel) are never misreported as a super display;
/// - generic virtual display phrases (`"virtual display"` / `"virtual monitor"`) are only matched
///   in the readable `device_string`.
pub fn classify_virtual_driver(
    device_string: &str,
    device_id: &str,
) -> Option<VirtualDisplayDriverKind> {
    let desc = device_string.trim().to_ascii_lowercase();
    let hw_id = device_id.trim().to_ascii_lowercase();
    let has_either = |needle: &str| desc.contains(needle) || hw_id.contains(needle);

    if has_either("nndesk") && (has_either("virtual") || has_either("idd")) {
        return Some(VirtualDisplayDriverKind::NndeskIdd);
    }
    if has_either("gameviewer") || has_either("uuremote") || has_either("uu remote") {
        return Some(VirtualDisplayDriverKind::GameViewerVdd);
    }
    if has_either("parsec virtual display")
        || has_either("parsecvda")
        || hw_id.contains("parsec\\vda")
        || desc.contains("parsec vdd")
        || desc.contains("parsec idd")
        || hw_id.contains("parsec_vdd")
    {
        return Some(VirtualDisplayDriverKind::ParsecVdd);
    }
    if has_either("oray") || has_either("sunlogin") || has_either("todesk") {
        return Some(VirtualDisplayDriverKind::OrayVdd);
    }
    if has_either("sudomaker") || has_either("sudovda") {
        return Some(VirtualDisplayDriverKind::SudoVda);
    }
    if has_either("iddsampledriver")
        || has_either("mttvdd")
        || has_either("mikethetech")
        || desc.contains("vdd by mtt")
        || has_either("virtual display driver")
        || has_either("indirect display")
    {
        return Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    }
    if has_either("spacedesk")
        || has_either("amyuni")
        || has_either("usbmmidd")
        || desc.contains("virtual display")
        || desc.contains("virtual monitor")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// Returns whether a DXGI adapter is the plain `Microsoft Basic Render Driver` fallback software
/// rasterizer (rather than an IddCx virtual display adapter).
///
/// Design: some IddCx indirect display drivers carry `DXGI_ADAPTER_FLAG_SOFTWARE`, but their
/// description has a clear virtual display signature;
/// it is classified as the basic software renderer only when the PCI ID is exactly `0x1414:0x008C`
/// and the description matches no known virtual display driver.
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    vendor_id == MS_BASIC_RENDER_VENDOR_ID
        && device_id == MS_BASIC_RENDER_DEVICE_ID
        && classify_virtual_driver(adapter_desc, "").is_none()
}

/// Decides whether a single desktop-attached DXGI output belongs in the active display topology
/// sequence.
///
/// Design trade-offs:
/// 1. IddCx virtual display adapters with `DXGI_ADAPTER_FLAG_SOFTWARE` are allowed as candidates
///    (scanned in Pass 1);
/// 2. dedupe strictly by lowercase GDI `DeviceName` (e.g. `\\.\display1`), so the same desktop
///    output is not claimed by both a hardware and a software adapter;
/// 3. skip a redundant entry only when another active output already exists and the current adapter
///    is a non-virtual plain `Microsoft Basic Render Driver`,
///    while keeping Basic Display as the sole primary display on GPU-less virtual machines.
pub fn should_include_dxgi_adapter_output(
    vendor_id: u32,
    device_id: u32,
    _adapter_flags: u32,
    adapter_desc: &str,
    is_virtual_output: bool,
    already_claimed_device_name: bool,
    has_other_active_outputs: bool,
) -> bool {
    if already_claimed_device_name {
        return false;
    }
    if is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
        && !is_virtual_output
        && has_other_active_outputs
    {
        return false;
    }
    true
}

/// Snapshot record of one child monitor enumerated by GDI `EnumDisplayDevicesW(lpDevice, mon_idx,
/// ...)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdiMonitorRecord {
    pub device_string: String,
    pub device_id: String,
    pub state_flags: u32,
}

impl GdiMonitorRecord {
    /// Returns whether this monitor entry has the `DISPLAY_DEVICE_ACTIVE` (`0x0000_0001`)
    /// active/lit flag.
    pub const fn is_active(&self) -> bool {
        (self.state_flags & DISPLAY_MONITOR_ACTIVE_FLAG) != 0
    }
}

/// Filters the actually active monitor records from the child monitor entries enumerated under a
/// display output (scanning at most the first 16 slots).
///
/// Design and constraints:
/// - under the same `\\.\DISPLAYx`, Windows often leaves stale disconnected or uninstalled virtual
///   monitor entries at `mon_idx = 0` (no `ACTIVE` bit in `StateFlags`),
///   while the physical display that is actually lit sits at a later `mon_idx` with
///   `DISPLAY_DEVICE_ACTIVE`;
/// - so only entries with `is_active() == true` may be used, preventing dead inactive entries from
///   mislabelling a physical display as virtual.
pub fn select_active_gdi_monitor(monitors: &[GdiMonitorRecord]) -> Option<&GdiMonitorRecord> {
    monitors.iter().take(16).find(|record| record.is_active())
}

/// Raw metadata of a single desktop-attached output consumed by the DXGI two-pass ordering and
/// dedup algorithm.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxgiRawOutputMeta {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub adapter_flags: u32,
    pub adapter_desc: String,
    pub is_software_adapter: bool,
    pub is_virtual_output: bool,
}

/// Builds the active DXGI display output `DeviceName` sequence using exactly the same two-pass
/// rules as `win_dxgi_enum`.
///
/// Ordering and dedup contract:
/// - Pass 0 (`is_software_adapter == false`): includes all physical/hardware-rendered active
///   outputs in adapter and output enumeration order, keeping stable `0..k` numbering;
/// - Pass 1 (`is_software_adapter == true`): includes software-flagged IddCx virtual display
///   outputs, excludes the plain
///   `Microsoft Basic Render Driver (0x1414:0x008C)` when other outputs exist, and dedupes globally
///   by lowercase `DeviceName`, so capture and resolution switching stay 1:1 aligned.
pub fn select_two_pass_dxgi_device_names(raw_outputs: &[DxgiRawOutputMeta]) -> Vec<String> {
    let mut names = Vec::new();
    let mut claimed = HashSet::<String>::new();
    for software_pass in [false, true] {
        for item in raw_outputs {
            if item.is_software_adapter != software_pass {
                continue;
            }
            let key = item.device_name.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if should_include_dxgi_adapter_output(
                item.vendor_id,
                item.device_id,
                item.adapter_flags,
                &item.adapter_desc,
                item.is_virtual_output,
                claimed.contains(&key),
                !names.is_empty(),
            ) {
                claimed.insert(key);
                names.push(item.device_name.clone());
            }
        }
    }
    names
}
