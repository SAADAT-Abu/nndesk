//! Linux Wayland XDG Desktop Portal (`org.freedesktop.portal.RemoteDesktop`) keyboard/mouse input
//! injector.
//!
//! Key engineering contracts:
//! - reuses the same `RemoteDesktop` combined session handle set up by `WaylandPortalCapturer`,
//!   avoiding a second authorization;
//! - `NotifyKeyboardKeycode` strictly sends raw Linux `evdev` keycodes (**without adding 8**);
//! - `NotifyPointerMotionAbsolute` converts exactly against the target stream's logical size and
//!   KDE/Niri fractional scaling;
//! - `NotifyPointerButton` uses the standard Linux `BTN_LEFT=272..BTN_EXTRA=276`;
//! - `NotifyPointerAxisDiscrete` adapts to the 10x scroll multiplier difference of KWin `< 6.8.80`;
//! - a self-maintained `ModifierState` (the Portal has no key state query interface) prevents stuck
//!   keys, and pure ASCII keysyms plus non-ASCII `Shift+Insert` give full Unicode support.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    process::{Command, Stdio},
    sync::Arc,
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{
    KeyState, ModifierFlags, MouseButton, ReliableInputEvent,
    hid::{hid_to_linux_evdev, resolve_hid_usage, usage},
};
use tracing::{debug, info, warn};
use zbus::zvariant::Value;

use crate::capture::{
    linux_session::{
        WheelStepAccumulator, compute_wayland_pointer_scale, map_normalized_to_wayland_stream,
        map_relative_wayland_delta, scale_portal_discrete_scroll,
    },
    linux_wayland::{
        WaylandPortalSharedSession, WaylandPortalStreamInfo, active_wayland_portal_session,
    },
};

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";

const PORTAL_KEY_RELEASED: u32 = 0;
const PORTAL_KEY_PRESSED: u32 = 1;

const EVDEV_BTN_LEFT: i32 = 272;
const EVDEV_BTN_RIGHT: i32 = 273;
const EVDEV_BTN_MIDDLE: i32 = 274;
const EVDEV_BTN_SIDE: i32 = 275;
const EVDEV_BTN_EXTRA: i32 = 276;

const PORTAL_AXIS_VERTICAL: u32 = 0;
const PORTAL_AXIS_HORIZONTAL: u32 = 1;

/// Set of raw Linux `evdev` keycodes for all 8 standard modifier keys.
const ALL_MODIFIER_EVDEV_CODES: [u16; 8] = [
    42,  // KEY_LEFTSHIFT
    54,  // KEY_RIGHTSHIFT
    29,  // KEY_LEFTCTRL
    97,  // KEY_RIGHTCTRL
    56,  // KEY_LEFTALT
    100, // KEY_RIGHTALT
    125, // KEY_LEFTMETA
    126, // KEY_RIGHTMETA
];

/// Self-maintained Wayland Portal modifier key state table (the Portal protocol provides no
/// keyboard state query interface).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PortalModifierState {
    shift_left: bool,
    shift_right: bool,
    ctrl_left: bool,
    ctrl_right: bool,
    alt_left: bool,
    alt_right: bool,
    meta_left: bool,
    meta_right: bool,
}

impl PortalModifierState {
    /// Updates the pressed state of left/right modifier keys by raw Linux `evdev` keycode.
    fn update(&mut self, evdev_code: u16, down: bool) {
        match evdev_code {
            42 => self.shift_left = down,
            54 => self.shift_right = down,
            29 => self.ctrl_left = down,
            97 => self.ctrl_right = down,
            56 => self.alt_left = down,
            100 => self.alt_right = down,
            125 => self.meta_left = down,
            126 => self.meta_right = down,
            _ => {}
        }
    }

    /// Aggregates the self-maintained left/right modifier state into the protocol layer
    /// `ModifierFlags` bitmap, for diagnostics and release checks.
    fn to_flags(self) -> ModifierFlags {
        let mut bits = 0u8;
        if self.shift_left || self.shift_right {
            bits |= ModifierFlags::SHIFT;
        }
        if self.ctrl_left || self.ctrl_right {
            bits |= ModifierFlags::CTRL;
        }
        if self.alt_left || self.alt_right {
            bits |= ModifierFlags::ALT;
        }
        if self.meta_left || self.meta_right {
            bits |= ModifierFlags::META;
        }
        ModifierFlags(bits)
    }

    /// Clears every modifier key state.
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Wayland `RemoteDesktop` Portal keyboard/mouse injector based on `zbus 5`.
pub struct WaylandPortalInjector {
    rt: tokio::runtime::Runtime,
    session: Arc<WaylandPortalSharedSession>,
    streams_by_id: HashMap<u16, WaylandPortalStreamInfo>,
    display_overrides: HashMap<u16, (u32, u32)>,
    primary_display_id: Option<u16>,
    modifier_state: PortalModifierState,
    pressed_evdev_keys: HashSet<u16>,
    pressed_mouse_buttons: HashSet<i32>,
    wheel_acc: WheelStepAccumulator,
}

impl WaylandPortalInjector {
    /// Builds the injector from the given shared Portal session; returns a clear error if that
    /// session has not enabled `RemoteDesktop`.
    pub fn from_shared_session(
        session: Arc<WaylandPortalSharedSession>,
        displays: Vec<DisplayInfo>,
    ) -> Result<Self, AppError> {
        if !session.remote_desktop_enabled {
            return Err(AppError::PermissionDenied(
                "The current Wayland Portal session did not grant RemoteDesktop input permission (only ScreenCast is enabled)"
                    .to_owned(),
            ));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                AppError::Media(format!("Failed to create the Portal input runtime: {err}"))
            })?;

        let mut streams_by_id = HashMap::new();
        for stream in &session.streams {
            streams_by_id.insert(stream.display_id, stream.clone());
        }
        let primary_display_id = session.streams.first().map(|s| s.display_id);

        let mut injector = Self {
            rt,
            session,
            streams_by_id,
            display_overrides: HashMap::new(),
            primary_display_id,
            modifier_state: PortalModifierState::default(),
            pressed_evdev_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            wheel_acc: WheelStepAccumulator::new(),
        };
        injector.refresh_displays(displays);
        info!(
            stream_count = injector.streams_by_id.len(),
            desktop = ?injector.session.xdg_current_desktop,
            kwin_version = ?injector.session.kwin_version,
            "Linux Wayland RemoteDesktop Portal 键鼠注入器已就绪"
        );
        Ok(injector)
    }

    /// Builds the injector bound to the current process's active shared Wayland Portal session.
    pub fn from_active_session(displays: Vec<DisplayInfo>) -> Result<Self, AppError> {
        let session = active_wayland_portal_session().ok_or_else(|| {
            AppError::Media(
                "No Wayland RemoteDesktop Portal screen capture session has been established yet, so the Portal input injector cannot be initialized"
                    .to_owned(),
            )
        })?;
        Self::from_shared_session(session, displays)
    }

    /// Returns the currently self-maintained modifier state bitmap (the authoritative state view,
    /// since the Portal provides no query interface).
    pub fn modifier_flags(&self) -> ModifierFlags {
        self.modifier_state.to_flags()
    }

    /// Refreshes the display logical size override table (to correct coordinate scaling after hot
    /// multi-display resolution changes).
    pub fn refresh_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.display_overrides.clear();
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.display_overrides
                .insert(info.id, (info.width, info.height));
        }
    }

    /// Resolves the Portal stream metadata for the target display, falling back to the primary
    /// display stream on a miss.
    fn resolve_stream(&self, display_id: u16) -> Option<&WaylandPortalStreamInfo> {
        self.streams_by_id.get(&display_id).or_else(|| {
            self.primary_display_id
                .and_then(|id| self.streams_by_id.get(&id))
                .or_else(|| self.session.streams.first())
        })
    }

    /// Computes the pointer scale factor of the current target stream (only KDE / Niri scale when
    /// physical and logical sizes differ).
    fn active_pointer_scale(&self, stream: &WaylandPortalStreamInfo) -> f64 {
        let physical_w = self
            .display_overrides
            .get(&stream.display_id)
            .map_or(stream.logical_width, |(w, _)| *w);
        compute_wayland_pointer_scale(
            physical_w,
            stream.logical_width,
            self.session.xdg_current_desktop.as_deref(),
        )
    }

    /// Calls `RemoteDesktop.NotifyKeyboardKeycode` to send a raw Linux `evdev` keycode (**never
    /// +8**).
    fn notify_keycode(&self, evdev_code: u16, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyKeyboardKeycode",
                &(&path, opts, i32::from(evdev_code), state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyKeyboardKeycode(evdev={evdev_code}, pressed={pressed}) failed: {err}"
                ))
            })?;
            Ok(())
        })
    }

    /// Calls `RemoteDesktop.NotifyKeyboardKeysym` to send a single printable ASCII XKB keysym.
    fn notify_keysym(&self, keysym: i32, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyKeyboardKeysym",
                &(&path, opts, keysym, state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyKeyboardKeysym(keysym={keysym:#x}) failed: {err}"
                ))
            })?;
            Ok(())
        })
    }

    /// Calls `RemoteDesktop.NotifyPointerButton` to send a standard `evdev` mouse button event.
    fn notify_pointer_button(&self, btn_code: i32, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerButton",
                &(&path, opts, btn_code, state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerButton(btn={btn_code}) failed: {err}"
                ))
            })?;
            Ok(())
        })
    }

    /// Calls `RemoteDesktop.NotifyPointerAxisDiscrete` to send a discrete scroll event (adapted to
    /// the KWin `< 6.8.80` multiplier).
    fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> Result<(), AppError> {
        if steps == 0 {
            return Ok(());
        }
        let scaled = scale_portal_discrete_scroll(
            steps,
            self.session.xdg_current_desktop.as_deref(),
            self.session.kwin_version.as_deref(),
        );
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerAxisDiscrete",
                &(&path, opts, axis, scaled),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerAxisDiscrete(axis={axis}, steps={scaled}) failed: {err}"
                ))
            })?;
            Ok(())
        })
    }

    /// Injects Unicode text: pure printable ASCII goes through `NotifyKeyboardKeysym`, and
    /// non-ASCII such as CJK/Emoji through the clipboard + `Shift+Insert`.
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        let all_printable_ascii = text.bytes().all(|b| (0x20..=0x7E).contains(&b));
        if all_printable_ascii {
            for b in text.bytes() {
                let keysym = i32::from(b);
                self.notify_keysym(keysym, true)?;
                self.notify_keysym(keysym, false)?;
            }
            return Ok(());
        }

        if !write_wayland_clipboard_text(text) {
            warn!("Wayland 剪贴板工具（wl-copy/xclip）不可用，跳过非 ASCII Unicode 注入");
            return Ok(());
        }
        let Some(shift_evdev) = hid_to_linux_evdev(usage::SHIFT_LEFT) else {
            return Ok(());
        };
        let Some(insert_evdev) = hid_to_linux_evdev(usage::INSERT) else {
            return Ok(());
        };

        // Strictly guarantees LeftShift is released even if Insert fails, preventing stuck keys.
        self.notify_keycode(shift_evdev, true)?;
        let down_ins = self.notify_keycode(insert_evdev, true);
        let up_ins = self.notify_keycode(insert_evdev, false);
        let up_shift = self.notify_keycode(shift_evdev, false);
        down_ins?;
        up_ins?;
        up_shift
    }
}

impl InputInjector for WaylandPortalInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    debug!(scancode, ?hid_usage, "Portal 忽略无法映射到 USB HID 的键码");
                    return Ok(());
                };
                let Some(evdev_code) = hid_to_linux_evdev(hid) else {
                    debug!(hid, "Portal 忽略无对应 evdev 键码的 HID 键");
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.notify_keycode(evdev_code, true)?;
                    self.modifier_state.update(evdev_code, true);
                    self.pressed_evdev_keys.insert(evdev_code);
                } else {
                    // On key up it clears the local state before sending D-Bus, so an occasional
                    // failure cannot leave a self-maintained modifier stuck forever.
                    self.modifier_state.update(evdev_code, false);
                    self.pressed_evdev_keys.remove(&evdev_code);
                    self.notify_keycode(evdev_code, false)?;
                }
                Ok(())
            }
            ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                if let Some(coord) = pos {
                    self.inject_mouse_move(*display_id, coord.x, coord.y)?;
                }
                let btn_code = match button {
                    MouseButton::Left => EVDEV_BTN_LEFT,
                    MouseButton::Right => EVDEV_BTN_RIGHT,
                    MouseButton::Middle => EVDEV_BTN_MIDDLE,
                    MouseButton::Back => EVDEV_BTN_SIDE,
                    MouseButton::Forward => EVDEV_BTN_EXTRA,
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.pressed_mouse_buttons.insert(btn_code);
                } else {
                    self.pressed_mouse_buttons.remove(&btn_code);
                }
                self.notify_pointer_button(btn_code, pressed)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let (steps_x, steps_y) =
                    self.wheel_acc.consume(*delta_x, *delta_y, *high_resolution);
                // Positive values on the Wayland vertical axis point down while positive protocol
                // values point up, so the Y axis is negated.
                if steps_y != 0 {
                    self.notify_pointer_axis_discrete(PORTAL_AXIS_VERTICAL, -steps_y)?;
                }
                if steps_x != 0 {
                    self.notify_pointer_axis_discrete(PORTAL_AXIS_HORIZONTAL, steps_x)?;
                }
                Ok(())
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
        let Some(stream) = self.resolve_stream(display_id) else {
            return Ok(());
        };
        let (x, y) = map_normalized_to_wayland_stream(
            x_norm,
            y_norm,
            stream.logical_width,
            stream.logical_height,
        );
        let node_id = stream.pipewire_node_id;
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();

        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerMotionAbsolute",
                &(&path, opts, node_id, x, y),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerMotionAbsolute(node={node_id}, x={x:.1}, y={y:.1}) failed: {err}"
                ))
            })?;
            Ok(())
        })
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let scale = self
            .primary_display_id
            .and_then(|id| self.resolve_stream(id))
            .map_or(1.0, |stream| self.active_pointer_scale(stream));
        let (fx, fy) = map_relative_wayland_delta(dx, dy, scale);
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();

        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerMotion",
                &(&path, opts, fx, fy),
            )
            .await
            .map_err(|err| AppError::Media(format!("Portal NotifyPointerMotion failed: {err}")))?;
            Ok(())
        })
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_acc.reset();
        self.modifier_state.clear();

        let held_buttons: Vec<i32> = self.pressed_mouse_buttons.drain().collect();
        for btn_code in held_buttons {
            let _ = self.notify_pointer_button(btn_code, false);
        }
        let held: Vec<u16> = self.pressed_evdev_keys.drain().collect();
        for code in held {
            if !ALL_MODIFIER_EVDEV_CODES.contains(&code) {
                let _ = self.notify_keycode(code, false);
            }
        }
        for code in ALL_MODIFIER_EVDEV_CODES {
            let _ = self.notify_keycode(code, false);
        }
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.refresh_displays(displays);
    }
}

/// Writes text to the clipboard through `wl-copy` (Wayland first) or `xclip`, for an atomic paste
/// with `Shift+Insert`.
fn write_wayland_clipboard_text(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "text/plain;charset=utf-8"]),
        ("xclip", &["-selection", "clipboard", "-in"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}
