//! Cross-platform keyboard/mouse input injection abstraction, exact multi-display virtual desktop
//! coordinate mapping, scancode decoding and cursor state dedup tracker.
//!
//! @author kongweiguang

#[cfg(target_os = "linux")]
pub mod linux_portal;
#[cfg(target_os = "linux")]
pub mod linux_uinput;
#[cfg(target_os = "linux")]
pub mod linux_xtest;
pub mod mac_cgevent;
pub mod stub;
#[cfg(windows)]
pub(crate) mod win_desktop_attach;
#[cfg(windows)]
pub mod win_sendinput;
#[cfg(windows)]
pub mod win_sendinput_worker;
#[cfg(windows)]
pub mod win_window_input;

/// `dwExtraInfo` magic marker of NNDesk self-injected keyboard/mouse events (`"NNDS"` =
/// `0x4E4E_4453`),
/// letting local low-level keyboard/mouse hooks (such as Windows `WH_KEYBOARD_LL`) recognize and
/// pass this process's injected events, preventing hook loopback.
pub use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DisplayInfo, InputInjector},
};
use nndesk_protocol::CursorShapeUpdate;

/// A single display's rect within the OS virtual desktop coordinate system (supporting extended
/// displays to the left/top with negative coordinates).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl DesktopRect {
    /// Builds the desktop rect from `DisplayInfo`.
    pub const fn from_display(info: &DisplayInfo) -> Self {
        Self {
            left: info.x,
            top: info.y,
            width: info.width,
            height: info.height,
        }
    }
}

/// The bounds of the whole OS virtual desktop (matching Win32 `SM_XVIRTUALSCREEN` /
/// `SM_YVIRTUALSCREEN` / width/height).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Checks whether the combined bounding rect of the multi-display topology cached by the input
/// injector exactly matches the OS live virtual desktop bounds.
///
/// Root-cause fix: when a virtual display (such as MttVDD) silently falls back in resolution (such
/// as 3456x2234 falling back to 1920x1080) or the user
/// changes the resolution in system settings, the live
/// `GetSystemMetrics(SM_CXVIRTUALSCREEN/SM_CYVIRTUALSCREEN)` changes immediately,
/// and if the injector's cached `DisplayInfo` was not synced this function inevitably returns
/// `false`, driving a transparent on-demand self-healing refresh.
pub fn cached_topology_matches_virtual_desktop(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    vdesk: VirtualDesktopBounds,
) -> bool {
    if displays.is_empty() || vdesk.width == 0 || vdesk.height == 0 {
        return false;
    }
    let mut min_left = i64::MAX;
    let mut min_top = i64::MAX;
    let mut max_right = i64::MIN;
    let mut max_bottom = i64::MIN;
    for rect in displays.values() {
        if rect.width == 0 || rect.height == 0 {
            return false;
        }
        let left = i64::from(rect.left);
        let top = i64::from(rect.top);
        let right = left + i64::from(rect.width);
        let bottom = top + i64::from(rect.height);
        min_left = min_left.min(left);
        min_top = min_top.min(top);
        max_right = max_right.max(right);
        max_bottom = max_bottom.max(bottom);
    }
    min_left == i64::from(vdesk.left)
        && min_top == i64::from(vdesk.top)
        && (max_right - min_left) == i64::from(vdesk.width)
        && (max_bottom - min_top) == i64::from(vdesk.height)
}

/// Resolves the target display rect together with the live virtual desktop bounds, so leftover
/// oversized/out-of-bounds cached sizes cannot cause mouse ratio drift.
///
/// Constraints:
/// - a diagnostics snapshot may hold only one known target, so the whole desktop after extending
///   displays must not be treated as that target;
/// - if the target display's cached rect exceeds the live `vdesk` bounds (for example still holding
///   the old 3456x2234 while a refresh has not finished),
///   width and height are clamped by the intersection with `vdesk`, preventing a 1.8x~2.06x linear
///   overflow drift in absolute mouse mapping.
pub fn resolve_display_rect_aligned(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    display_id: u16,
    vdesk: VirtualDesktopBounds,
) -> DesktopRect {
    let vdesk_rect = DesktopRect {
        left: vdesk.left,
        top: vdesk.top,
        width: vdesk.width,
        height: vdesk.height,
    };
    let raw = displays
        .get(&display_id)
        .copied()
        .or_else(|| primary_display_id.and_then(|id| displays.get(&id).copied()));
    let Some(rect) = raw else {
        return vdesk_rect;
    };
    let v_left = i64::from(vdesk.left);
    let v_top = i64::from(vdesk.top);
    let v_right = v_left + i64::from(vdesk.width);
    let v_bottom = v_top + i64::from(vdesk.height);
    let r_left = i64::from(rect.left);
    let r_top = i64::from(rect.top);
    let r_right = r_left + i64::from(rect.width);
    let r_bottom = r_top + i64::from(rect.height);
    if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
        return rect;
    }
    let clamped_left = r_left.clamp(v_left, v_right);
    let clamped_top = r_top.clamp(v_top, v_bottom);
    let clamped_right = r_right.clamp(clamped_left, v_right);
    let clamped_bottom = r_bottom.clamp(clamped_top, v_bottom);
    let clamped_w = (clamped_right - clamped_left) as u32;
    let clamped_h = (clamped_bottom - clamped_top) as u32;
    if clamped_w == 0 || clamped_h == 0 {
        return vdesk_rect;
    }
    DesktopRect {
        left: clamped_left as i32,
        top: clamped_top as i32,
        width: clamped_w,
        height: clamped_h,
    }
}

/// A single cached display's stable device name and desktop geometry, for checking late-arriving
/// positioned input by stable device identity.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedDisplayTarget {
    device_name: String,
    rect: Option<DesktopRect>,
}

/// Safe display topology cache for positioned input:
/// - broadcast snapshots only update geometry and diagnostics. A number that pointed at several
///   devices within a session has no usable input generation and must be isolated until reconnect;
/// - self-healing reconciliation (`reconcile_live_displays`) updates the rect of an existing
///   `display_id` in place strictly by stable `device_name`,
///   clearing the rect of an unplugged screen immediately while keeping the device name so the
///   original screen can recover, and setting `needs_resync` to tell the upper layer to rebroadcast
///   the topology;
/// - a single-display size refresh (`update_target_rect`) can correct that display's coordinates
///   immediately when the virtual desktop's total bounds are unchanged (such as a secondary display
///   shrinking in height);
/// - `resolve_input_target` returns `None` and sets `needs_resync` when the number is missing or
///   its device has disappeared, pausing this positioned input and never falling back to the
///   primary display.
#[derive(Clone, Debug, Default)]
pub struct DisplayInputTopologyCache {
    targets: std::collections::HashMap<u16, CachedDisplayTarget>,
    published_names: std::collections::HashMap<u16, Option<String>>,
    primary_display_id: Option<u16>,
    needs_resync: bool,
}

impl DisplayInputTopologyCache {
    /// Both broadcast paths call this before sending. Failure, retransmission and a successful
    /// local send cannot rule out old input, so a conflict is recorded as an irreversible None.
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.targets.clear();
        self.primary_display_id = None;
        self.needs_resync |= displays.is_empty();
        for info in &displays {
            let binding = self
                .published_names
                .entry(info.id)
                .or_insert_with(|| Some(info.name.clone()));
            if binding.as_ref().is_some_and(|name| {
                !name.eq_ignore_ascii_case(&info.name) || !unique_display(&displays, info)
            }) {
                *binding = None;
                self.needs_resync = true;
            }
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.targets.insert(
                info.id,
                CachedDisplayTarget {
                    device_name: info.name.clone(),
                    rect: Some(DesktopRect::from_display(info)),
                },
            );
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.targets.keys().copied().min();
        }
    }

    /// Live enumeration can only change the availability of published devices, never adding or
    /// removing bindings. After a brief missed enumeration only a same-named unique original
    /// display can recover.
    pub fn reconcile_live_displays(&mut self, live_displays: &[DisplayInfo]) {
        self.needs_resync |= live_displays.len() != self.targets.len();
        let mut primary = None;
        for (&old_id, cached) in &mut self.targets {
            let matched = live_displays
                .iter()
                .find(|display| display.name.eq_ignore_ascii_case(&cached.device_name))
                .filter(|display| unique_display(live_displays, display));
            let rect = matched.map(DesktopRect::from_display);
            self.needs_resync |=
                cached.rect != rect || matched.is_none_or(|live| live.id != old_id);
            cached.rect = rect;
            if matched.is_some_and(|live| live.is_primary) {
                primary = Some(old_id);
            }
        }
        self.primary_display_id = primary.or_else(|| {
            self.targets
                .iter()
                .filter_map(|(&id, entry)| entry.rect.map(|_| id))
                .min()
        });
    }

    /// Single-display geometry may only update online targets; an offline binding must pass full
    /// unique identity verification before being re-enabled.
    pub fn update_target_rect(&mut self, display_id: u16, live_rect: DesktopRect) -> bool {
        let Some(rect) = self
            .targets
            .get_mut(&display_id)
            .and_then(|entry| entry.rect.as_mut())
        else {
            return false;
        };
        if live_rect.width == 0 || live_rect.height == 0 || *rect == live_rect {
            return false;
        }
        *rect = live_rect;
        self.needs_resync = true;
        true
    }

    /// Looks up the stable device name of the given `display_id` (for the fast single-display
    /// `EnumDisplaySettingsExW` check).
    pub fn device_name(&self, display_id: u16) -> Option<&str> {
        self.targets
            .get(&display_id)
            .map(|entry| entry.device_name.as_str())
            .filter(|name| !name.trim().is_empty())
    }

    /// A number that already had an identity conflict cannot recover through repeated probing, so
    /// every move does not re-trigger resync.
    fn ambiguous(&self, display_id: u16) -> bool {
        self.published_names
            .get(&display_id)
            .is_some_and(Option::is_none)
    }

    /// Only returns online rects, so callers do not mistake offline identity records for valid
    /// geometry.
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.targets.get(&display_id).and_then(|entry| entry.rect)
    }

    /// Returns the currently resolved primary display number.
    pub fn primary_display_id(&self) -> Option<u16> {
        self.primary_display_id
    }

    /// Returns whether it is currently marked as needing the upper layer to re-enumerate and
    /// broadcast the latest `DisplayTopology`.
    pub fn needs_resync(&self) -> bool {
        self.needs_resync
    }

    /// Consumes and resets the `needs_resync` flag.
    pub fn take_needs_resync(&mut self) -> bool {
        std::mem::replace(&mut self.needs_resync, false)
    }

    /// Offline devices keep their identity but cannot take part in the combined desktop bounds
    /// computation.
    pub fn rects_map(&self) -> std::collections::HashMap<u16, DesktopRect> {
        self.targets
            .iter()
            .filter_map(|(&id, entry)| entry.rect.map(|rect| (id, rect)))
            .collect()
    }

    /// Returns whether the current cached combined bounds match the live virtual desktop.
    pub fn matches_virtual_desktop(&self, vdesk: VirtualDesktopBounds) -> bool {
        cached_topology_matches_virtual_desktop(&self.rects_map(), vdesk)
    }

    /// The cache may hold only a subset of online devices, so a single display cannot be inferred
    /// from it. When a rect is out of bounds it waits for re-verification, so clipping cannot
    /// change the coordinate ratio.
    pub fn resolve_input_target(
        &mut self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> Option<DesktopRect> {
        if self.ambiguous(display_id) {
            return None;
        }
        let Some(rect) = self.display_rect(display_id) else {
            self.needs_resync = true;
            return None;
        };
        if rect.width <= 1 || rect.height <= 1 {
            self.needs_resync = true;
            return None;
        }
        let v_left = i64::from(vdesk.left);
        let v_top = i64::from(vdesk.top);
        let v_right = v_left + i64::from(vdesk.width);
        let v_bottom = v_top + i64::from(vdesk.height);
        let r_left = i64::from(rect.left);
        let r_top = i64::from(rect.top);
        let r_right = r_left + i64::from(rect.width);
        let r_bottom = r_top + i64::from(rect.height);
        if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
            return Some(rect);
        }
        self.needs_resync = true;
        None
    }
}

/// Empty names, duplicate names or duplicate numbers cannot be used for unique addressing, so
/// picking the first display by enumeration order is forbidden.
fn unique_display(displays: &[DisplayInfo], target: &DisplayInfo) -> bool {
    !target.name.trim().is_empty()
        && displays
            .iter()
            .filter(|display| {
                display.id == target.id || display.name.eq_ignore_ascii_case(&target.name)
            })
            .count()
            == 1
}

/// Maps normalized absolute coordinates within the target display (`0..=65535`) exactly to whole
/// virtual desktop absolute coordinates (`0..=65535`),
/// fully handling any multi-display arrangement (including displays with negative coordinates to
/// the left of or above the primary).
pub fn map_normalized_to_virtual_desktop(
    display: DesktopRect,
    virtual_desktop: VirtualDesktopBounds,
    x_norm: u16,
    y_norm: u16,
) -> (i32, i32) {
    if display.width <= 1
        || display.height <= 1
        || virtual_desktop.width <= 1
        || virtual_desktop.height <= 1
    {
        return (i32::from(x_norm), i32::from(y_norm));
    }
    let px = f64::from(display.left)
        + (f64::from(x_norm) / f64::from(u16::MAX)) * f64::from(display.width - 1);
    let py = f64::from(display.top)
        + (f64::from(y_norm) / f64::from(u16::MAX)) * f64::from(display.height - 1);

    let vx = (((px - f64::from(virtual_desktop.left)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.width - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    let vy = (((py - f64::from(virtual_desktop.top)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.height - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    (vx, vy)
}

/// Resolved hardware scancode and extended key flag (for `SendInput`
/// `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HardwareScancode {
    pub code: u16,
    pub extended: bool,
}

/// Resolves the `scancode` passed from the protocol layer (handling `0xE0xx` / `0xE1xx` extended
/// prefixes with a fallback for common USB HID Usages).
pub fn decode_hardware_scancode(scancode: u32, hid_usage: Option<u16>) -> Option<HardwareScancode> {
    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(HardwareScancode {
                code: low,
                extended,
            });
        }
    }
    hid_usage.and_then(hid_usage_to_ps2_scancode)
}

/// Maps common USB HID Keyboard Usage IDs (Usage Page 0x07) to Windows PS/2 Set-1 scancodes.
pub const fn hid_usage_to_ps2_scancode(usage: u16) -> Option<HardwareScancode> {
    let (code, extended) = match usage {
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // -
        0x2E => (0x0D, false), // =
        0x2F => (0x1A, false), // [
        0x30 => (0x1B, false), // ]
        0x31 => (0x2B, false), // \
        0x33 => (0x27, false), // ;
        0x34 => (0x28, false), // '
        0x35 => (0x29, false), // `
        0x36 => (0x33, false), // ,
        0x37 => (0x34, false), // .
        0x38 => (0x35, false), // /
        0x39 => (0x3A, false), // CapsLock
        0x3A => (0x3B, false), // F1
        0x3B => (0x3C, false), // F2
        0x3C => (0x3D, false), // F3
        0x3D => (0x3E, false), // F4
        0x3E => (0x3F, false), // F5
        0x3F => (0x40, false), // F6
        0x40 => (0x41, false), // F7
        0x41 => (0x42, false), // F8
        0x42 => (0x43, false), // F9
        0x43 => (0x44, false), // F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12
        0x46 => (0x37, true),  // PrintScreen
        0x47 => (0x46, false), // ScrollLock
        0x48 => (0x45, false), // Pause
        0x49 => (0x52, true),  // Insert
        0x4A => (0x47, true),  // Home
        0x4B => (0x49, true),  // PageUp
        0x4C => (0x53, true),  // Delete
        0x4D => (0x4F, true),  // End
        0x4E => (0x51, true),  // PageDown
        0x4F => (0x4D, true),  // Right
        0x50 => (0x4B, true),  // Left
        0x51 => (0x50, true),  // Down
        0x52 => (0x48, true),  // Up
        0x53 => (0x45, true),  // NumLock
        0x54 => (0x35, true),  // NumpadDivide
        0x55 => (0x37, false), // NumpadMultiply
        0x56 => (0x4A, false), // NumpadSubtract
        0x57 => (0x4E, false), // NumpadAdd
        0x58 => (0x1C, true),  // NumpadEnter
        0x59 => (0x4F, false), // Numpad1
        0x5A => (0x50, false), // Numpad2
        0x5B => (0x51, false), // Numpad3
        0x5C => (0x4B, false), // Numpad4
        0x5D => (0x4C, false), // Numpad5
        0x5E => (0x4D, false), // Numpad6
        0x5F => (0x47, false), // Numpad7
        0x60 => (0x48, false), // Numpad8
        0x61 => (0x49, false), // Numpad9
        0x62 => (0x52, false), // Numpad0
        0x63 => (0x53, false), // NumpadDecimal
        0x64 => (0x56, false), // IntlBackslash
        0x65 => (0x5D, true),  // ContextMenu
        0x67 => (0x59, false), // NumpadEqual
        0x68 => (0x64, false), // F13
        0x69 => (0x65, false), // F14
        0x6A => (0x66, false), // F15
        0x6B => (0x67, false), // F16
        0x6C => (0x68, false), // F17
        0x6D => (0x69, false), // F18
        0x6E => (0x6A, false), // F19
        0x6F => (0x6B, false), // F20
        0x70 => (0x6C, false), // F21
        0x71 => (0x6D, false), // F22
        0x72 => (0x6E, false), // F23
        0x73 => (0x76, false), // F24
        0x7F => (0x20, true),  // AudioVolumeMute
        0x80 => (0x30, true),  // AudioVolumeUp
        0x81 => (0x2E, true),  // AudioVolumeDown
        0x85 => (0x7E, false), // NumpadComma
        0x87 => (0x73, false), // IntlRo
        0x89 => (0x7D, false), // IntlYen
        0xE0 => (0x1D, false), // Left Control
        0xE1 => (0x2A, false), // Left Shift
        0xE2 => (0x38, false), // Left Alt
        0xE3 => (0x5B, true),  // Left Win/Meta
        0xE4 => (0x1D, true),  // Right Control
        0xE5 => (0x36, false), // Right Shift
        0xE6 => (0x38, true),  // Right Alt
        0xE7 => (0x5C, true),  // Right Win/Meta
        _ => return None,
    };
    Some(HardwareScancode { code, extended })
}

/// Cursor state tracking deduplicator: filters out fully repeated position/visibility/shape
/// reports, reducing pointless Plane 0 broadcasts.
#[derive(Clone, Debug, Default)]
pub struct CursorStateTracker {
    last_pos: Option<(i32, i32)>,
    last_visible: Option<bool>,
    last_shape_id: Option<u64>,
    last_shape: Option<CursorShapeUpdate>,
}

impl CursorStateTracker {
    /// Creates a blank cursor tracking deduplicator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Filters fully repeated state, but visibility changes are independent of shape dedup;
    /// hiding/restoring the same shape sends back the cached bitmap with the correct visibility
    /// flag.
    pub fn filter_delta(&mut self, mut info: CursorInfo) -> Option<CursorInfo> {
        let pos_changed = self.last_pos != Some((info.x, info.y));
        let vis_changed = self.last_visible != Some(info.visible);
        let shape_changed = info
            .shape_update
            .as_ref()
            .is_some_and(|shape| self.last_shape_id != Some(shape.shape_id));

        if !pos_changed && !vis_changed && !shape_changed {
            return None;
        }
        if vis_changed {
            if info.shape_update.is_none() {
                info.shape_update = self.last_shape.clone();
            }
            if let Some(shape) = &mut info.shape_update {
                shape.visible = info.visible;
            }
        } else if !shape_changed {
            // Pure position updates do not retransmit a bitmap already delivered.
            info.shape_update = None;
        }
        if let Some(shape) = &info.shape_update {
            self.last_shape_id = Some(shape.shape_id);
            self.last_shape = Some(shape.clone());
        }
        self.last_pos = Some((info.x, info.y));
        self.last_visible = Some(info.visible);
        Some(info)
    }

    /// Resets the history cache, forcing a sync of the current cursor for a new session or display
    /// switch.
    pub fn reset(&mut self) {
        self.last_pos = None;
        self.last_visible = None;
        self.last_shape_id = None;
        self.last_shape = None;
    }
}

/// Input injector factory: builds the native `InputInjector` for the current platform (Windows
/// `SendInput` / macOS `CGEvent` / Linux Wayland Portal or uinput / X11 XTest).
pub struct InputInjectorFactory;

impl InputInjectorFactory {
    /// Builds the keyboard/mouse input injector from the given display topology.
    pub fn create(displays: Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(
                win_sendinput::WinSendInputInjector::with_shared_worker(displays),
            ))
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(mac_cgevent::MacCgEventInjector::new(displays)))
        }
        #[cfg(target_os = "linux")]
        {
            use crate::capture::linux_session::{
                LinuxDisplayBackend, detect_current_linux_display_backend,
            };

            match detect_current_linux_display_backend().map_err(AppError::Media)? {
                LinuxDisplayBackend::Wayland => {
                    if linux_uinput::is_uinput_accessible() {
                        match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                            Ok(injector) => return Ok(Box::new(injector)),
                            Err(err) => {
                                tracing::warn!(
                                    "Linux /dev/uinput 初始化失败，自动回退 Wayland RemoteDesktop Portal：{err}"
                                );
                            }
                        }
                    }
                    let injector =
                        linux_portal::WaylandPortalInjector::from_active_session(displays)?;
                    Ok(Box::new(injector))
                }
                LinuxDisplayBackend::X11 => {
                    let injector = linux_xtest::X11XTestInjector::new(displays)?;
                    Ok(Box::new(injector))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = displays;
            Ok(Box::new(stub::StubInputInjector::new(
                "This platform has no native keyboard and mouse input injector yet",
            )))
        }
    }

    /// Concrete injector construction entry for the production Windows path: always binds the
    /// process-shared WinSendInputWorker,
    /// letting the composition root and regression tests verify that SendInput and BlockInput run
    /// on the same thread.
    #[cfg(windows)]
    pub fn create_windows_sendinput_injector(
        displays: Vec<DisplayInfo>,
    ) -> Result<win_sendinput::WinSendInputInjector, AppError> {
        Ok(win_sendinput::WinSendInputInjector::with_shared_worker(
            displays,
        ))
    }

    /// Builds the input injector bound to an established Wayland Portal combined session:
    /// if the current process has `/dev/uinput` permission the prompt-free kernel injection is
    /// enabled first, otherwise the same `RemoteDesktop` session handle is reused.
    #[cfg(target_os = "linux")]
    pub fn create_for_wayland_session(
        session: std::sync::Arc<crate::capture::linux_wayland::WaylandPortalSharedSession>,
        displays: Vec<DisplayInfo>,
    ) -> Result<Box<dyn InputInjector>, AppError> {
        if linux_uinput::is_uinput_accessible() {
            match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                Ok(injector) => return Ok(Box::new(injector)),
                Err(err) => {
                    tracing::warn!(
                        "Linux /dev/uinput 初始化失败，自动复用 Wayland Portal 联合会话：{err}"
                    );
                }
            }
        }
        let injector = linux_portal::WaylandPortalInjector::from_shared_session(session, displays)?;
        Ok(Box::new(injector))
    }
}
