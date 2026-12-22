//! macOS native `CGEvent` keyboard/mouse input injector plus a cross-platform pure
//! coordinate/Unicode chunking strategy:
//! - cross-platform pure function layer (no platform `cfg` gates): Retina logical point coordinate
//!   conversion, the double/triple click `clickState` state machine,
//!   authoritative `CGEventFlags` computation against pollution, scroll `Pixel`/`Line` and
//!   `Shift+Scroll` conversion,
//!   and a grapheme-cluster-aware Unicode chunker of at most 20 UTF-16 code units per event;
//! - macOS platform layer: pure Rust `extern "C"` thin FFI to `CoreGraphics`/`CoreFoundation`,
//!   consuming
//!   `nndesk_protocol::hid::hid_to_mac_keycode`, with full support for dragging `*MouseDragged`,
//!   middle/side buttons (button 2/3/4),
//!   CapsLock sync, relative mouse `kCGMouseEventDeltaX/Y`, `update_displays` and
//!   `release_all_modifiers`.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_protocol::{ModifierFlags, MouseButton, hid::usage};

#[path = "mac_cgevent_mouse.rs"]
mod mouse;
pub use mouse::*;

/// Safe per-event cap of `CGEventKeyboardSetUnicodeString` (Apple's official truncation boundary is
/// 20 `UniChar`s).
pub const MAX_CGEVENT_UTF16_UNITS: usize = 20;

/// Default macOS maximum double/triple click interval (500ms).
pub const DEFAULT_MAC_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum logical point displacement radius allowed for repeated clicks (double/triple click) (5.0
/// pt).
pub const DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT: f64 = 5.0;

/// Number of macOS scroll lines per discrete scroll notch.
pub const MAC_SCROLL_LINES_PER_NOTCH: i32 = 3;

/// Apple `CGEventFlags` authoritative modifier bit mask constants.
pub const CG_EVENT_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
pub const CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
pub const CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
pub const CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
pub const CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
pub const CG_EVENT_FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
pub const CG_EVENT_FLAG_SECONDARY_FN: u64 = 0x0080_0000;

/// Separate left/right modifier bit tracker:
/// - tracks Left/Right Shift/Control/Option/Command separately, so releasing left Shift keeps
///   `SHIFT` active while right Shift is still held;
/// - an ordinary non-modifier key does not blindly overwrite the physical pressed records; the
///   event's `ModifierFlags` are only used as a fallback when no physical key record exists;
///   an ordinary key's KeyUp only intersects to clean the fallback bits, so a late event cannot
///   restore modifiers that were already released.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacModifierTracker {
    left_shift: bool,
    right_shift: bool,
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_meta: bool,
    right_meta: bool,
    fallback_flags: ModifierFlags,
}

impl MacModifierTracker {
    /// Updates the modifier state for one keyboard event and returns the currently effective
    /// authoritative `ModifierFlags`.
    pub fn on_key_event(
        &mut self,
        hid: u16,
        pressed: bool,
        event_modifiers: ModifierFlags,
    ) -> ModifierFlags {
        let mut is_modifier = true;
        match hid {
            usage::SHIFT_LEFT => self.left_shift = pressed,
            usage::SHIFT_RIGHT => self.right_shift = pressed,
            usage::CONTROL_LEFT => self.left_ctrl = pressed,
            usage::CONTROL_RIGHT => self.right_ctrl = pressed,
            usage::ALT_LEFT => self.left_alt = pressed,
            usage::ALT_RIGHT => self.right_alt = pressed,
            usage::META_LEFT => self.left_meta = pressed,
            usage::META_RIGHT => self.right_meta = pressed,
            _ => is_modifier = false,
        }
        if is_modifier {
            self.fallback_flags = self.physical_flags();
        } else if pressed {
            self.fallback_flags = event_modifiers;
        } else {
            // An ordinary key's KeyUp may only clear fallback bits, never setting old modifiers
            // from a late event again.
            self.fallback_flags = ModifierFlags(self.fallback_flags.0 & event_modifiers.0);
        }
        self.effective_flags()
    }

    /// Returns the aggregate mask of modifiers currently physically held.
    pub fn physical_flags(&self) -> ModifierFlags {
        let mut mask = 0u8;
        if self.left_shift || self.right_shift {
            mask |= ModifierFlags::SHIFT;
        }
        if self.left_ctrl || self.right_ctrl {
            mask |= ModifierFlags::CTRL;
        }
        if self.left_alt || self.right_alt {
            mask |= ModifierFlags::ALT;
        }
        if self.left_meta || self.right_meta {
            mask |= ModifierFlags::META;
        }
        ModifierFlags(mask)
    }

    /// Returns the authoritative effective modifier bitmap: the union of the physical tracking bits
    /// and the event fallback bits (keeping the real physical held state unbroken first).
    pub fn effective_flags(&self) -> ModifierFlags {
        ModifierFlags(self.physical_flags().0 | self.fallback_flags.0)
    }

    /// Clears every modifier state (for `release_all_modifiers` and stuck key prevention on
    /// disconnect).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// A single display's rect bounds in the macOS global logical point (Quartz Points) coordinate
/// system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacLogicalDisplayRect {
    pub origin_x: f64,
    pub origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
}

impl MacLogicalDisplayRect {
    /// Restores the exact macOS logical point bounds from `DisplayInfo` (physical resolution +
    /// logical origin + `scale_percent`):
    /// for example a 2x Retina 2560x1600 (`scale_percent = 200`) is restored to 1280.0 x 800.0
    /// logical points.
    pub fn from_display_info(info: &DisplayInfo) -> Self {
        let scale = f64::from(info.scale_percent.max(100)) / 100.0;
        let logical_width = (f64::from(info.width.max(1)) / scale).max(1.0);
        let logical_height = (f64::from(info.height.max(1)) / scale).max(1.0);
        Self {
            origin_x: f64::from(info.x),
            origin_y: f64::from(info.y),
            logical_width,
            logical_height,
        }
    }
}

/// Maps normalized absolute coordinates within the target display (`0..=65535`) to the global
/// logical point coordinates a macOS `CGEvent` needs;
/// clamped strictly within `[origin, origin + max(0, logical_size - 1)]`, so Retina edges cannot
/// overflow and drift onto the adjacent screen.
pub fn map_normalized_to_mac_logical_point(
    display: MacLogicalDisplayRect,
    x_norm: u16,
    y_norm: u16,
) -> (f64, f64) {
    let span_x = (display.logical_width - 1.0).max(0.0);
    let span_y = (display.logical_height - 1.0).max(0.0);
    let u = f64::from(x_norm) / f64::from(u16::MAX);
    let v = f64::from(y_norm) / f64::from(u16::MAX);
    let x = (display.origin_x + u * span_x).clamp(display.origin_x, display.origin_x + span_x);
    let y = (display.origin_y + v * span_y).clamp(display.origin_y, display.origin_y + span_y);
    (x, y)
}

/// macOS mouse repeated click (single/double/triple) `kCGMouseEventClickState` tracker.
#[derive(Clone, Debug)]
pub struct MacClickStateTracker {
    interval: Duration,
    max_radius_pt: f64,
    last_button: Option<MouseButton>,
    last_time: Option<Instant>,
    last_pos: Option<(f64, f64)>,
    click_count: i64,
}

impl Default for MacClickStateTracker {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAC_DOUBLE_CLICK_INTERVAL,
            DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT,
        )
    }
}

impl MacClickStateTracker {
    /// Creates a repeated click tracker with the given double-click time window and logical point
    /// radius.
    pub fn new(interval: Duration, max_radius_pt: f64) -> Self {
        Self {
            interval,
            max_radius_pt: max_radius_pt.max(0.0),
            last_button: None,
            last_time: None,
            last_pos: None,
            click_count: 1,
        }
    }

    /// Updates on mouse down and returns the repeated click count (1/2/3...) to write into
    /// `kCGMouseEventClickState` this time.
    pub fn on_mouse_down(&mut self, button: MouseButton, pos: (f64, f64), now: Instant) -> i64 {
        let is_consecutive = self.last_button == Some(button)
            && self
                .last_time
                .is_some_and(|prev| now.saturating_duration_since(prev) <= self.interval)
            && self.last_pos.is_some_and(|(px, py)| {
                let dx = pos.0 - px;
                let dy = pos.1 - py;
                (dx * dx + dy * dy).sqrt() <= self.max_radius_pt
            });

        if is_consecutive {
            self.click_count = self.click_count.saturating_add(1);
        } else {
            self.click_count = 1;
        }
        self.last_button = Some(button);
        self.last_time = Some(now);
        self.last_pos = Some(pos);
        self.click_count
    }

    /// Returns the `clickState` paired with the most recent press of the same button, for symmetric
    /// backfill on `MouseUp`.
    pub fn current_click_state(&self, button: MouseButton) -> i64 {
        if self.last_button == Some(button) {
            self.click_count.max(1)
        } else {
            1
        }
    }

    /// Resets the repeated click state (for display switches or releasing all state).
    pub fn reset(&mut self) {
        self.last_button = None;
        self.last_time = None;
        self.last_pos = None;
        self.click_count = 1;
    }
}

/// Computes a clean `CGEventFlags` bitmap from the authoritative modifiers the remote control side
/// maintains, the CapsLock state and the target `CGKeyCode`:
/// it always overwrites the event flags explicitly, fully preventing macOS from polluting later
/// events with old modifier bits after the lock screen shortcut (Ctrl+Cmd+Q).
pub const fn build_authoritative_cg_flags(
    modifiers: ModifierFlags,
    caps_lock_on: bool,
    mac_keycode: Option<u16>,
) -> u64 {
    let mut flags = 0u64;
    if caps_lock_on {
        flags |= CG_EVENT_FLAG_ALPHA_SHIFT;
    }
    if modifiers.contains(ModifierFlags::SHIFT) {
        flags |= CG_EVENT_FLAG_SHIFT;
    }
    if modifiers.contains(ModifierFlags::CTRL) {
        flags |= CG_EVENT_FLAG_CONTROL;
    }
    if modifiers.contains(ModifierFlags::ALT) {
        flags |= CG_EVENT_FLAG_ALTERNATE;
    }
    if modifiers.contains(ModifierFlags::META) {
        flags |= CG_EVENT_FLAG_COMMAND;
    }
    if let Some(kc) = mac_keycode {
        if is_mac_function_or_nav_keycode(kc) {
            flags |= CG_EVENT_FLAG_SECONDARY_FN;
        }
        if is_mac_numpad_or_arrow_keycode(kc) {
            flags |= CG_EVENT_FLAG_NUMERIC_PAD;
        }
    }
    flags
}

/// Returns whether the given macOS `CGKeyCode` is a function/navigation key (such as F1-F20,
/// Home/End/PgUp/PgDn/ForwardDelete) that needs `SecondaryFn`.
const fn is_mac_function_or_nav_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x40 | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71..=0x7A
            | 0x7B..=0x7E
    )
}

/// Returns whether the given macOS `CGKeyCode` is a keypad or arrow key, which carries the
/// `NumericPad` flag per the macOS event spec.
const fn is_mac_numpad_or_arrow_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x41 | 0x43
            | 0x45
            | 0x47
            | 0x4B
            | 0x4C
            | 0x4E
            | 0x51..=0x59
            | 0x5B
            | 0x5C
            | 0x5F
            | 0x7B..=0x7E
    )
}

/// Scroll units of `CGEventCreateScrollWheelEvent2`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacScrollUnit {
    Pixel = 0,
    Line = 1,
}

/// macOS scroll event parameters after unit conversion and `Shift+Scroll` handling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacScrollAction {
    pub unit: MacScrollUnit,
    pub wheel_y: i32,
    pub wheel_x: i32,
    /// When `Shift+Scroll` becomes horizontal scrolling the `Shift` flag is stripped, preventing a
    /// double flip in terminals/browsers.
    pub clear_shift_flag: bool,
}

/// Computes the macOS `Pixel`/`Line` scroll step per the protocol `MouseWheel` contract, handling
/// `Shift+Scroll` horizontal scrolling:
/// - `high_resolution == false`: discrete scroll notches (`+/-1`), mapped to `Line` units (`3`
///   lines per notch);
/// - `high_resolution == true`: `1/120` fine microsteps, mapped to `Pixel` units keeping the
///   non-zero sign;
/// - with `Shift` held and only a vertical scroll amount present, it becomes horizontal scrolling
///   automatically and indicates clearing the `Shift` flag on this scroll event.
pub fn compute_mac_scroll_action(
    delta_x: i16,
    delta_y: i16,
    high_resolution: bool,
    shift_held: bool,
) -> Option<MacScrollAction> {
    if delta_x == 0 && delta_y == 0 {
        return None;
    }
    let (unit, mut wheel_x, mut wheel_y) = if high_resolution {
        (
            MacScrollUnit::Pixel,
            scale_high_res_wheel_to_pixels(delta_x),
            scale_high_res_wheel_to_pixels(delta_y),
        )
    } else {
        (
            MacScrollUnit::Line,
            i32::from(delta_x).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
            i32::from(delta_y).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
        )
    };

    let mut clear_shift_flag = false;
    if shift_held && wheel_x == 0 && wheel_y != 0 {
        wheel_x = wheel_y;
        wheel_y = 0;
        clear_shift_flag = true;
    }

    Some(MacScrollAction {
        unit,
        wheel_y,
        wheel_x,
        clear_shift_flag,
    })
}

/// Converts a `1/120` fine scroll delta into a pixel step, guaranteeing any non-zero microstep
/// produces at least a `+/-1` pixel response.
fn scale_high_res_wheel_to_pixels(delta: i16) -> i32 {
    if delta == 0 {
        return 0;
    }
    let scaled = (i32::from(delta) * 12) / 120;
    if scaled == 0 {
        if delta > 0 { 1 } else { -1 }
    } else {
        scaled
    }
}

/// Splits any UTF-8 text by extended grapheme clusters and packs it into several UTF-16 chunks,
/// each strictly satisfying `1 <= len <= 20` (the `CGEventKeyboardSetUnicodeString` cap), never
/// truncating a UTF-16 surrogate pair or a legal grapheme cluster.
pub fn chunk_unicode_for_cgevent(text: &str) -> Vec<Vec<u16>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();

    for cluster in split_grapheme_clusters(text) {
        let cluster_units: Vec<u16> = cluster.encode_utf16().collect();
        if cluster_units.is_empty() {
            continue;
        }
        if cluster_units.len() <= MAX_CGEVENT_UTF16_UNITS {
            if !current.is_empty() && current.len() + cluster_units.len() > MAX_CGEVENT_UTF16_UNITS
            {
                chunks.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&cluster_units);
        } else {
            // Extremely long combined grapheme clusters (>20 UTF-16 code units): flushes the
            // existing chunk first, then splits safely at whole `char` boundaries, never breaking
            // surrogate pairs.
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            for ch in cluster.chars() {
                let mut pair = [0u16; 2];
                let encoded = ch.encode_utf16(&mut pair);
                if !current.is_empty() && current.len() + encoded.len() > MAX_CGEVENT_UTF16_UNITS {
                    chunks.push(std::mem::take(&mut current));
                }
                current.extend_from_slice(encoded);
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Lightweight Unicode grapheme cluster splitter with zero external dependencies:
/// correctly keeps CRLF, combining diacritics, variation selectors, skin tone modifiers, ZWJ
/// composite Emoji (such as family/profession) and two-character flags intact.
pub fn split_grapheme_clusters(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut cluster_start = 0usize;
    let mut prev_char: Option<char> = None;
    let mut regional_run = 0usize;

    for (idx, ch) in text.char_indices() {
        let Some(prev) = prev_char else {
            cluster_start = idx;
            prev_char = Some(ch);
            regional_run = usize::from(is_regional_indicator(ch));
            continue;
        };

        let should_join = if prev == '\r' && ch == '\n' {
            true
        } else if prev == '\u{200D}' {
            // The character right after a ZWJ is merged into the same composite Emoji grapheme
            // cluster.
            true
        } else if ch == '\u{200D}' || is_extending_or_modifier(ch) {
            true
        } else {
            is_regional_indicator(prev)
                && is_regional_indicator(ch)
                && !regional_run.is_multiple_of(2)
        };

        if !should_join {
            result.push(&text[cluster_start..idx]);
            cluster_start = idx;
            regional_run = usize::from(is_regional_indicator(ch));
        } else if is_regional_indicator(ch) {
            regional_run += 1;
        } else {
            regional_run = 0;
        }
        prev_char = Some(ch);
    }

    if cluster_start < text.len() {
        result.push(&text[cluster_start..]);
    }
    result
}

/// Returns whether a character is a regional indicator (for pairing two-character flag Emoji).
const fn is_regional_indicator(ch: char) -> bool {
    matches!(ch as u32, 0x1F1E6..=0x1F1FF)
}

/// Returns whether a character is a combining mark, variation selector, keycap or Emoji skin tone
/// modifier that must attach to the preceding base character.
const fn is_extending_or_modifier(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        collections::{HashMap, HashSet},
        ffi::c_void,
        ptr,
        time::{Duration, Instant},
    };

    use nndesk_application::{
        AppError,
        ports::media::{DisplayInfo, InputInjector},
    };
    use nndesk_protocol::{
        KeyState, MacKeyboardLayout, ModifierFlags, MouseButton, ReliableInputEvent,
        hid::{hid_to_mac_keycode, hid_to_mac_keycode_for_layout, resolve_hid_usage, usage},
    };

    use super::{
        CG_EVENT_FLAG_SHIFT, MacLogicalDisplayRect, MacModifierTracker, MacMouseLifecycle,
        MouseEventKind, MouseEventPlan, build_authoritative_cg_flags, chunk_unicode_for_cgevent,
        compose_cg_flags, compute_mac_scroll_action, map_normalized_to_mac_logical_point,
    };

    type CfTypeRef = *const c_void;
    type CgEventSourceRef = *mut c_void;
    type CgEventRef = *mut c_void;

    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const NNDESK_EVENT_SOURCE_USER_DATA: i64 = 0x4E4E_4453; // "NNDS"

    // `CGEventType` enum constants
    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

    // `CGMouseButton` enum constants
    const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

    // `CGEventField` enum constants
    const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    const K_CG_MOUSE_EVENT_PRESSURE: u32 = 2;
    const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
    const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
    const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
    const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

    // All 8 left/right macOS modifier CGKeyCodes (for the fallback full release in
    // `release_all_modifiers`)
    const ALL_MAC_MODIFIER_KEYCODES: [u16; 8] = [
        0x38, // Left Shift
        0x3C, // Right Shift
        0x3B, // Left Control
        0x3E, // Right Control
        0x3A, // Left Option
        0x3D, // Right Option
        0x37, // Left Command
        0x36, // Right Command
    ];

    const K_VK_CAPS_LOCK: u16 = 0x39;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CgRect {
        origin: CgPoint,
        size: CgSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CFRelease"]
        fn cf_release(cf: CfTypeRef);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "AXIsProcessTrusted"]
        fn ax_is_process_trusted() -> bool;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CGGetActiveDisplayList"]
        fn cg_get_active_display_list(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        #[link_name = "CGMainDisplayID"]
        fn cg_main_display_id() -> u32;
        #[link_name = "CGDisplayBounds"]
        fn cg_display_bounds(display: u32) -> CgRect;
        #[link_name = "CGEventSourceCreate"]
        fn cg_event_source_create(state_id: i32) -> CgEventSourceRef;
        #[link_name = "CGEventSourceKeyState"]
        fn cg_event_source_key_state(state_id: i32, key: u16) -> bool;
        #[link_name = "CGEventCreate"]
        fn cg_event_create(source: CgEventSourceRef) -> CgEventRef;
        #[link_name = "CGEventGetLocation"]
        fn cg_event_get_location(event: CgEventRef) -> CgPoint;
        #[link_name = "CGEventGetFlags"]
        fn cg_event_get_flags(event: CgEventRef) -> u64;
        #[link_name = "CGEventCreateMouseEvent"]
        fn cg_event_create_mouse_event(
            source: CgEventSourceRef,
            mouse_type: u32,
            mouse_cursor_position: CgPoint,
            mouse_button: u32,
        ) -> CgEventRef;
        #[link_name = "CGEventCreateKeyboardEvent"]
        fn cg_event_create_keyboard_event(
            source: CgEventSourceRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CgEventRef;
        #[link_name = "CGEventCreateScrollWheelEvent2"]
        fn cg_event_create_scroll_wheel_event2(
            source: CgEventSourceRef,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CgEventRef;
        #[link_name = "CGEventSetFlags"]
        fn cg_event_set_flags(event: CgEventRef, flags: u64);
        #[link_name = "CGEventSetIntegerValueField"]
        fn cg_event_set_integer_value_field(event: CgEventRef, field: u32, value: i64);
        #[link_name = "CGEventSetDoubleValueField"]
        fn cg_event_set_double_value_field(event: CgEventRef, field: u32, value: f64);
        #[link_name = "CGEventKeyboardSetUnicodeString"]
        fn cg_event_keyboard_set_unicode_string(
            event: CgEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        #[link_name = "CGEventPost"]
        fn cg_event_post(tap: u32, event: CgEventRef);
    }

    /// Refresh period of the Accessibility permission cache (500ms), balancing zero cost for 500Hz
    /// mouse injection with taking effect within a second after authorization.
    const AX_TRUST_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

    /// macOS `CGEvent` keyboard/mouse injector: based on the unified USB HID 0x07 keycode hub, live
    /// `CGDisplayBounds` floating-point logical coordinates and an `AXIsProcessTrusted` permission
    /// guard.
    pub struct MacCgEventInjector {
        event_source: CgEventSourceRef,
        displays: HashMap<u16, MacLogicalDisplayRect>,
        primary_display_id: Option<u16>,
        keyboard_layout: MacKeyboardLayout,
        mouse_state: MacMouseLifecycle,
        pressed_keycodes: HashSet<u16>,
        modifier_tracker: MacModifierTracker,
        held_modifiers: ModifierFlags,
        caps_lock_on: bool,
        ax_trusted_cache: Option<(Instant, bool)>,
    }

    // SAFETY: `MacCgEventInjector` is held exclusively by a single input injection thread, and
    // `CGEventSourceRef` is a thread-safe CoreGraphics handle.
    unsafe impl Send for MacCgEventInjector {}

    impl MacCgEventInjector {
        /// Creates the macOS `CGEvent` keyboard/mouse injector from the initial display topology
        /// and syncs the initial CapsLock state.
        pub fn new(displays: Vec<DisplayInfo>) -> Self {
            // SAFETY: creates a combined session event source and reads the system's current
            // CapsLock state.
            let event_source =
                unsafe { cg_event_source_create(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
            let caps_lock_on = unsafe {
                cg_event_source_key_state(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_VK_CAPS_LOCK)
            };
            let main_bounds = query_main_display_logical_rect();
            let initial_cursor = (
                main_bounds.origin_x + main_bounds.logical_width * 0.5,
                main_bounds.origin_y + main_bounds.logical_height * 0.5,
            );

            let mut injector = Self {
                event_source,
                displays: HashMap::new(),
                primary_display_id: None,
                keyboard_layout: MacKeyboardLayout::Ansi,
                mouse_state: MacMouseLifecycle::new(initial_cursor),
                pressed_keycodes: HashSet::new(),
                modifier_tracker: MacModifierTracker::default(),
                held_modifiers: ModifierFlags::default(),
                caps_lock_on,
                ax_trusted_cache: None,
            };
            injector.apply_displays(displays);
            injector
        }

        /// Configures the physical keyboard ANSI / ISO layout (for telling `0x0A` and `0x32` apart
        /// precisely).
        pub fn set_keyboard_layout(&mut self, layout: MacKeyboardLayout) {
            self.keyboard_layout = layout;
        }

        /// Updates the internal display logical point topology cache: prefers matching the live
        /// CoreGraphics floating-point `CGDisplayBounds`,
        /// removing the 4~8pt bottom-right offset caused by deriving non-integer scale tiers on 4K
        /// / MacBook from the integer `scale_percent`.
        fn apply_displays(&mut self, displays: Vec<DisplayInfo>) {
            self.displays.clear();
            self.primary_display_id = None;
            let live_bounds = query_all_display_logical_rects();
            for info in displays {
                if info.is_primary {
                    self.primary_display_id = Some(info.id);
                }
                let exact_rect = live_bounds
                    .iter()
                    .find(|rect| {
                        (rect.origin_x - f64::from(info.x)).abs() <= 1.5
                            && (rect.origin_y - f64::from(info.y)).abs() <= 1.5
                    })
                    .copied()
                    .unwrap_or_else(|| MacLogicalDisplayRect::from_display_info(&info));
                self.displays.insert(info.id, exact_rect);
            }
            if self.primary_display_id.is_none() {
                self.primary_display_id = self.displays.keys().copied().min();
            }
        }

        /// Resolves the target display's logical point bounds, falling back to the primary display
        /// or a live `CGMainDisplayID` query when missing.
        fn resolve_display(&self, display_id: u16) -> MacLogicalDisplayRect {
            if let Some(rect) = self.displays.get(&display_id) {
                return *rect;
            }
            if let Some(primary) = self
                .primary_display_id
                .and_then(|id| self.displays.get(&id))
            {
                return *primary;
            }
            query_main_display_logical_rect()
        }

        /// Checks whether the current process has been granted macOS Accessibility authorization
        /// (with a 500ms cache, avoiding cost on high-frequency events).
        fn ensure_accessibility_trusted(&mut self) -> Result<(), AppError> {
            let now = Instant::now();
            let trusted = match self.ax_trusted_cache {
                Some((checked_at, cached))
                    if now.saturating_duration_since(checked_at) < AX_TRUST_RECHECK_INTERVAL =>
                {
                    cached
                }
                _ => {
                    // SAFETY: `AXIsProcessTrusted` is a read-only non-blocking system permission
                    // query.
                    let current = unsafe { ax_is_process_trusted() };
                    self.ax_trusted_cache = Some((now, current));
                    current
                }
            };
            if !trusted {
                return Err(AppError::PermissionDenied(
                    "macOS is missing the Accessibility permission, so keyboard and mouse events are silently dropped by the system. Check nnDesk in “System Settings -> Privacy & Security -> Accessibility”".to_owned(),
                ));
            }
            Ok(())
        }

        /// Posts the event to `kCGHIDEventTap` with the authoritative `CGEventFlags` and the NNDesk
        /// source marker, then releases it.
        /// Only the NonCoalesced bit of the system event is inherited; mouse/scroll force that bit,
        /// while keyboard keeps the original semantics.
        fn post_event(
            &mut self,
            event: CgEventRef,
            flags: u64,
            ensure_non_coalesced: bool,
        ) -> Result<(), AppError> {
            if event.is_null() {
                return Err(AppError::PermissionDenied(
                    "Failed to create CGEvent. Check the macOS Accessibility permission".to_owned(),
                ));
            }
            if let Err(err) = self.ensure_accessibility_trusted() {
                // SAFETY: the created `CGEventRef` must be released before returning early on
                // insufficient permission, preventing kernel handle leaks.
                unsafe { cf_release(event as CfTypeRef) };
                return Err(err);
            }
            // SAFETY: `event` is non-null and this function is responsible for the final
            // `CFRelease`; reading the flags does not transfer ownership.
            unsafe {
                let existing_flags = cg_event_get_flags(event);
                cg_event_set_flags(
                    event,
                    compose_cg_flags(flags, existing_flags, ensure_non_coalesced),
                );
                cg_event_set_integer_value_field(
                    event,
                    K_CG_EVENT_SOURCE_USER_DATA,
                    NNDESK_EVENT_SOURCE_USER_DATA,
                );
                cg_event_post(K_CG_HID_EVENT_TAP, event);
                cf_release(event as CfTypeRef);
            }
            Ok(())
        }

        /// Hands the motion plan generated by the pure state machine to the unified FFI executor,
        /// keeping the delta of relative moves.
        /// The permission precheck runs first, so an authorization failure does not leave internal
        /// coordinates already moved.
        fn send_mouse_motion(
            &mut self,
            pos: (f64, f64),
            delta: Option<(i32, i32)>,
        ) -> Result<(), AppError> {
            self.ensure_accessibility_trusted()?;
            let flags = build_authoritative_cg_flags(self.held_modifiers, self.caps_lock_on, None);
            let plan = self.mouse_state.plan_mouse_motion(pos, delta, flags);
            self.execute_mouse_plan(&plan)
        }

        /// On press the real cursor is sampled only once, and the state machine decides whether to
        /// add a Motion/Drag; release does not sample.
        /// The permission precheck comes before any lifecycle change, so a refused post does not
        /// leave a ghost pressed button.
        fn send_mouse_button(
            &mut self,
            button: MouseButton,
            pressed: bool,
            target_pos: Option<(f64, f64)>,
        ) -> Result<(), AppError> {
            self.ensure_accessibility_trusted()?;
            let flags = build_authoritative_cg_flags(self.held_modifiers, self.caps_lock_on, None);
            let plans = if pressed {
                let observed = self.query_observed_cursor_pos();
                self.mouse_state.plan_mouse_press(
                    button,
                    target_pos,
                    observed,
                    flags,
                    Instant::now(),
                )
            } else {
                self.mouse_state
                    .plan_mouse_release(button, target_pos, flags)
            };
            self.execute_mouse_plans(&plans)
        }

        /// Reads the real cursor position through a temporary CGEvent; on creation failure or
        /// non-finite coordinates it falls back, always releasing the handle.
        fn query_observed_cursor_pos(&self) -> (f64, f64) {
            // SAFETY: `CGEventCreate` accepts a null source, and the returned temporary event is
            // owned and released exclusively by this function.
            let event = unsafe { cg_event_create(ptr::null_mut()) };
            if event.is_null() {
                return self.mouse_state.cursor_pos();
            }
            // SAFETY: `event` is a valid temporary CGEvent, released immediately after reading the
            // coordinates.
            let point = unsafe {
                let point = cg_event_get_location(event);
                cf_release(event as CfTypeRef);
                point
            };
            if point.x.is_finite() && point.y.is_finite() {
                (point.x, point.y)
            } else {
                self.mouse_state.cursor_pos()
            }
        }

        /// Posts in plan order, continuing to Down/Up only after the earlier Motion/Drag succeed,
        /// keeping the original error on failure.
        fn execute_mouse_plans(&mut self, plans: &[MouseEventPlan]) -> Result<(), AppError> {
            for plan in plans {
                self.execute_mouse_plan(plan)?;
            }
            Ok(())
        }

        /// Writes every mouse field uniformly, so Down, Drag and Up cannot each miss
        /// numbering/pressure/clickState.
        fn execute_mouse_plan(&mut self, plan: &MouseEventPlan) -> Result<(), AppError> {
            let (event_type, cg_button) = mouse_event_type(plan);
            let pt = CgPoint {
                x: plan.pos.0,
                y: plan.pos.1,
            };
            // SAFETY: `event_source` may be null or a valid handle, and the returned event is
            // handed to `post_event` immediately for release.
            let event = unsafe {
                cg_event_create_mouse_event(self.event_source, event_type, pt, cg_button)
            };
            if event.is_null() {
                return Err(AppError::PermissionDenied(
                    "Failed to create the mouse CGEvent".to_owned(),
                ));
            }
            // SAFETY: `event` is non-null; every field value is generated by the pure state
            // machine, and it is released by `post_event` after posting.
            unsafe {
                cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_NUMBER, plan.event_number);
                cg_event_set_integer_value_field(
                    event,
                    K_CG_MOUSE_EVENT_CLICK_STATE,
                    plan.click_state,
                );
                cg_event_set_double_value_field(event, K_CG_MOUSE_EVENT_PRESSURE, plan.pressure);
                if let Some(number) = plan.button_number {
                    cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER, number);
                }
                if let Some((dx, dy)) = plan.delta {
                    cg_event_set_integer_value_field(
                        event,
                        K_CG_MOUSE_EVENT_DELTA_X,
                        i64::from(dx),
                    );
                    cg_event_set_integer_value_field(
                        event,
                        K_CG_MOUSE_EVENT_DELTA_Y,
                        i64::from(dy),
                    );
                }
            }
            self.post_event(event, plan.flags, true)
        }

        /// Sends a single keyboard press/release event with the authoritative `CGEventFlags`.
        fn send_keycode(&mut self, keycode: u16, pressed: bool) -> Result<(), AppError> {
            // SAFETY: builds the keyboard event and hands it to `post_event` for release.
            let event =
                unsafe { cg_event_create_keyboard_event(self.event_source, keycode, pressed) };
            let flags =
                build_authoritative_cg_flags(self.held_modifiers, self.caps_lock_on, Some(keycode));
            self.post_event(event, flags, false)
        }

        /// Injects UTF-8 text into the macOS keyboard stream by grapheme clusters, with each chunk
        /// <= 20 UTF-16 code units.
        fn send_unicode_text(&mut self, text: &str) -> Result<(), AppError> {
            for chunk in chunk_unicode_for_cgevent(text) {
                let flags =
                    build_authoritative_cg_flags(ModifierFlags::default(), self.caps_lock_on, None);
                // SAFETY: virtual keycode 0 with `CGEventKeyboardSetUnicodeString` sends pure
                // Unicode character events.
                let down = unsafe { cg_event_create_keyboard_event(self.event_source, 0, true) };
                if down.is_null() {
                    return Err(AppError::PermissionDenied(
                        "Failed to create the Unicode key-down CGEvent".to_owned(),
                    ));
                }
                unsafe {
                    cg_event_keyboard_set_unicode_string(down, chunk.len(), chunk.as_ptr());
                }
                self.post_event(down, flags, false)?;

                let up = unsafe { cg_event_create_keyboard_event(self.event_source, 0, false) };
                if up.is_null() {
                    return Err(AppError::PermissionDenied(
                        "Failed to create the Unicode key-up CGEvent".to_owned(),
                    ));
                }
                unsafe {
                    cg_event_keyboard_set_unicode_string(up, chunk.len(), chunk.as_ptr());
                }
                self.post_event(up, flags, false)?;
            }
            Ok(())
        }

        /// Updates the separate left/right authoritative modifier bitmap and the CapsLock sync
        /// state live from the pressed USB HID modifier key.
        fn sync_modifier_state(&mut self, hid: u16, pressed: bool, event_modifiers: ModifierFlags) {
            self.held_modifiers = self
                .modifier_tracker
                .on_key_event(hid, pressed, event_modifiers);

            if hid == usage::CAPS_LOCK && pressed {
                // SAFETY: syncs the system's real CapsLock hardware state before flipping the local
                // mirror, so the remote and local states do not invert.
                let current_sys = unsafe {
                    cg_event_source_key_state(
                        K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
                        K_VK_CAPS_LOCK,
                    )
                };
                self.caps_lock_on = !current_sys;
            }
        }
    }

    impl Drop for MacCgEventInjector {
        fn drop(&mut self) {
            let _ = self.release_all_modifiers();
            if !self.event_source.is_null() {
                // SAFETY: `self.event_source` was created by `CGEventSourceCreate` and is owned
                // exclusively by this instance.
                unsafe { cf_release(self.event_source as CfTypeRef) };
                self.event_source = ptr::null_mut();
            }
        }
    }

    impl InputInjector for MacCgEventInjector {
        fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
            match event {
                ReliableInputEvent::Key {
                    scancode,
                    hid_usage,
                    state,
                    modifiers,
                } => {
                    let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                        return Ok(());
                    };
                    let Some(mac_kc) = (match self.keyboard_layout {
                        MacKeyboardLayout::Ansi => hid_to_mac_keycode(hid),
                        layout => hid_to_mac_keycode_for_layout(hid, layout),
                    }) else {
                        return Ok(());
                    };
                    let pressed = *state == KeyState::Pressed;
                    // As with the mouse, it prechecks before updating the modifier and key tables,
                    // so an unposted Cmd cannot pollute later mouse flags.
                    self.ensure_accessibility_trusted()?;
                    self.sync_modifier_state(hid, pressed, *modifiers);
                    if pressed {
                        self.pressed_keycodes.insert(mac_kc);
                    } else {
                        self.pressed_keycodes.remove(&mac_kc);
                    }
                    self.send_keycode(mac_kc, pressed)
                }
                ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
                ReliableInputEvent::MouseButton {
                    button,
                    state,
                    display_id,
                    pos,
                } => {
                    let target_pos = (*pos).map(|coord| {
                        let display = self.resolve_display(*display_id);
                        map_normalized_to_mac_logical_point(display, coord.x, coord.y)
                    });
                    self.send_mouse_button(*button, *state == KeyState::Pressed, target_pos)
                }
                ReliableInputEvent::MouseWheel {
                    delta_x,
                    delta_y,
                    high_resolution,
                } => {
                    let shift_held = self.held_modifiers.contains(ModifierFlags::SHIFT);
                    let Some(action) =
                        compute_mac_scroll_action(*delta_x, *delta_y, *high_resolution, shift_held)
                    else {
                        return Ok(());
                    };
                    let wheel_count = if action.wheel_x != 0 { 2 } else { 1 };
                    // SAFETY: the non-variadic `CGEventCreateScrollWheelEvent2` is fully safe under
                    // both the arm64 and x86_64 ABIs.
                    let ev = unsafe {
                        cg_event_create_scroll_wheel_event2(
                            self.event_source,
                            action.unit as u32,
                            wheel_count,
                            action.wheel_y,
                            action.wheel_x,
                            0,
                        )
                    };
                    let mut flags =
                        build_authoritative_cg_flags(self.held_modifiers, self.caps_lock_on, None);
                    if action.clear_shift_flag {
                        flags &= !CG_EVENT_FLAG_SHIFT;
                    }
                    self.post_event(ev, flags, true)
                }
                ReliableInputEvent::ReleaseAllModifiers => self.release_all_modifiers(),
            }
        }

        fn inject_mouse_move(
            &mut self,
            display_id: u16,
            x_norm: u16,
            y_norm: u16,
        ) -> Result<(), AppError> {
            let display = self.resolve_display(display_id);
            let pos = map_normalized_to_mac_logical_point(display, x_norm, y_norm);
            self.send_mouse_motion(pos, None)
        }

        fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
            if dx == 0 && dy == 0 {
                return Ok(());
            }
            let bounds = self
                .primary_display_id
                .and_then(|id| self.displays.get(&id).copied())
                .unwrap_or_else(query_main_display_logical_rect);
            let cursor_pos = self.mouse_state.cursor_pos();
            let mut next_x = cursor_pos.0 + f64::from(dx);
            let mut next_y = cursor_pos.1 + f64::from(dy);

            // Near the 5% safe zone at the screen edge it bounces back to the screen center while
            // still writing the real delta, so FPS/Pointer Lock continuous rotation never hits a
            // wall.
            let margin = (bounds.logical_width.min(bounds.logical_height) * 0.05).max(32.0);
            let min_x = bounds.origin_x + margin;
            let max_x = bounds.origin_x + (bounds.logical_width - margin).max(0.0);
            let min_y = bounds.origin_y + margin;
            let max_y = bounds.origin_y + (bounds.logical_height - margin).max(0.0);
            if next_x < min_x || next_x > max_x || next_y < min_y || next_y > max_y {
                next_x = bounds.origin_x + bounds.logical_width * 0.5;
                next_y = bounds.origin_y + bounds.logical_height * 0.5;
            }
            let clamp_max_x = bounds.origin_x + (bounds.logical_width - 1.0).max(0.0);
            let clamp_max_y = bounds.origin_y + (bounds.logical_height - 1.0).max(0.0);
            let pos = (
                next_x.clamp(bounds.origin_x, clamp_max_x),
                next_y.clamp(bounds.origin_y, clamp_max_y),
            );
            self.send_mouse_motion(pos, Some((i32::from(dx), i32::from(dy))))
        }

        fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
            self.apply_displays(displays);
            self.mouse_state.reset_click_tracking();
        }

        fn release_all_modifiers(&mut self) -> Result<(), AppError> {
            // 1. first release every ordinary non-modifier key not yet released
            let held: Vec<u16> = self.pressed_keycodes.drain().collect();
            self.modifier_tracker.reset();
            self.held_modifiers = ModifierFlags::default();
            for kc in held {
                if !ALL_MAC_MODIFIER_KEYCODES.contains(&kc) {
                    let _ = self.send_keycode(kc, false);
                }
            }
            // 2. release all 8 left/right modifier keys uniformly (Shift / Control / Option /
            //    Command)
            for kc in ALL_MAC_MODIFIER_KEYCODES {
                let _ = self.send_keycode(kc, false);
            }
            // 3. save the Up identity of every held button first, then let the state machine clean
            //    up uniformly, preventing a stuck drag state after a broken link.
            let flags = build_authoritative_cg_flags(self.held_modifiers, self.caps_lock_on, None);
            let plans = self.mouse_state.plan_release_all_buttons(flags);
            for plan in &plans {
                let _ = self.execute_mouse_plan(plan);
            }
            Ok(())
        }
    }

    /// Maps the pure plan to the CoreGraphics event type and the physical button needed to create
    /// the event.
    fn mouse_event_type(plan: &MouseEventPlan) -> (u32, u32) {
        let cg_button = match plan.button {
            MouseButton::Left => K_CG_MOUSE_BUTTON_LEFT,
            MouseButton::Right => K_CG_MOUSE_BUTTON_RIGHT,
            MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                K_CG_MOUSE_BUTTON_CENTER
            }
        };
        let event_type = match plan.kind {
            MouseEventKind::Moved => K_CG_EVENT_MOUSE_MOVED,
            MouseEventKind::Dragged => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_DRAGGED
                }
            },
            MouseEventKind::Down => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DOWN,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DOWN,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                }
            },
            MouseEventKind::Up => match plan.button {
                MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_UP,
                MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_UP,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    K_CG_EVENT_OTHER_MOUSE_UP
                }
            },
        };
        (event_type, cg_button)
    }

    /// Queries the Quartz floating-point logical point bounds of every active display live,
    /// avoiding precision errors from deriving non-integer scales.
    fn query_all_display_logical_rects() -> Vec<MacLogicalDisplayRect> {
        let mut ids = [0u32; 32];
        let mut count = 0u32;
        // SAFETY: the capacity of `ids` exactly matches `32`, and `CGGetActiveDisplayList` and
        // `CGDisplayBounds` are both read-only thread-safe APIs.
        let rc = unsafe { cg_get_active_display_list(32, ids.as_mut_ptr(), &mut count) };
        if rc != 0 {
            return Vec::new();
        }
        ids.iter()
            .take((count as usize).min(32))
            .map(|&did| {
                let bounds = unsafe { cg_display_bounds(did) };
                MacLogicalDisplayRect {
                    origin_x: bounds.origin.x,
                    origin_y: bounds.origin.y,
                    logical_width: bounds.size.width.max(1.0),
                    logical_height: bounds.size.height.max(1.0),
                }
            })
            .collect()
    }

    /// Queries the primary display's Quartz logical point bounds live as the fallback topology.
    fn query_main_display_logical_rect() -> MacLogicalDisplayRect {
        // SAFETY: `CGMainDisplayID` and `CGDisplayBounds` are both thread-safe read-only
        // CoreGraphics APIs.
        let bounds = unsafe { cg_display_bounds(cg_main_display_id()) };
        MacLogicalDisplayRect {
            origin_x: bounds.origin.x,
            origin_y: bounds.origin.y,
            logical_width: bounds.size.width.max(1.0),
            logical_height: bounds.size.height.max(1.0),
        }
    }
}

#[cfg(target_os = "macos")]
pub use platform::MacCgEventInjector;
