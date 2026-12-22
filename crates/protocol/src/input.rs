//! Platform-independent reliable input events and normalized coordinate contract, sent on the Plane
//! 0 highest-priority reliable stream so keys can never get stuck.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// Key and mouse button state, explicitly distinguishing press from release.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum KeyState {
    Pressed,
    Released,
}

/// Physical mouse button enum, covering common five-button mice.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Modifier state bitmap (Shift / Ctrl / Alt / Meta), used to sync modifier context.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ModifierFlags(pub u8);

impl ModifierFlags {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;

    /// Returns whether the given modifier bit is set.
    pub const fn contains(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    /// Combines extra modifier bits and returns the new value.
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | flag)
    }
}

/// Normalized screen coordinates (`0..=65535` maps to `[0.0, 1.0]`), hiding differences in DPI and
/// resolution scaling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NormalizedCoord {
    pub x: u16,
    pub y: u16,
}

impl NormalizedCoord {
    /// Safely clamps and converts from `[0.0, 1.0]` float coordinates; `NaN` becomes zero to avoid
    /// out-of-range drift.
    pub fn from_unit_f32(x: f32, y: f32) -> Self {
        let nx = if x.is_finite() {
            (x.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
        } else {
            0
        };
        let ny = if y.is_finite() {
            (y.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
        } else {
            0
        };
        Self { x: nx, y: ny }
    }

    /// Maps normalized coordinates to integer pixel coordinates on the target display, never going
    /// past `width - 1` / `height - 1`.
    pub fn to_pixel(self, width: u32, height: u32) -> (u32, u32) {
        if width == 0 || height == 0 {
            return (0, 0);
        }
        let max_x = u64::from(width - 1);
        let max_y = u64::from(height - 1);
        let px = ((u64::from(self.x) * max_x) + (u64::from(u16::MAX) / 2)) / u64::from(u16::MAX);
        let py = ((u64::from(self.y) * max_y) + (u64::from(u16::MAX) / 2)) / u64::from(u16::MAX);
        (px as u32, py as u32)
    }
}

/// Plane 0 reliable input events: every key up/down, click, wheel, Unicode text and
/// release-all-modifiers goes over the reliable channel.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReliableInputEvent {
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: KeyState,
        modifiers: ModifierFlags,
    },
    UnicodeText {
        text: String,
    },
    MouseButton {
        button: MouseButton,
        state: KeyState,
        display_id: u16,
        pos: Option<NormalizedCoord>,
    },
    /// Mouse wheel and touchpad scroll events:
    /// - `high_resolution == false`: `delta_x` / `delta_y` are discrete wheel notches (`±1` is one
    ///   standard notch; multiply by `WHEEL_DELTA = 120` when injecting on Windows);
    /// - `high_resolution == true`: `delta_x` / `delta_y` are `1/120` fine steps (`±120` equals one
    ///   standard notch, for high-precision wheels and smooth touchpad scrolling).
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    ReleaseAllModifiers,
}
