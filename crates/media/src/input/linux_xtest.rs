//! Linux X11 native keyboard/mouse input injector (based on the pure Rust `x11rb` XTest extension).
//!
//! Key contracts and pitfalls:
//! - keyboard events are resolved through `nndesk_protocol::hid::resolve_hid_usage` +
//!   `hid_to_linux_evdev`,
//!   then injected through `XTestFakeInput` with a strictly uniform `+8` (`evdev_to_x11_keycode`),
//!   with zero wrong keys across layouts;
//! - full support for five-button mice (left `1` / middle `2` / right `3` / side back `8` / side
//!   forward `9`) and four-way scrolling (`4/5/6/7`);
//! - maintains the set of pressed keycodes, supporting dynamic topology refresh through
//!   `update_displays` and full stuck key prevention through `release_all_modifiers`.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    process::{Command, Stdio},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{
    KeyState, MouseButton, ReliableInputEvent,
    hid::{evdev_to_x11_keycode, hid_to_linux_evdev, resolve_hid_usage, usage},
};
use tracing::{debug, info, warn};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, Window},
        xtest::ConnectionExt as XtestConnectionExt,
    },
    rust_connection::RustConnection,
};

use crate::{capture::linux_session::WheelStepAccumulator, input::DesktopRect};

/// All 8 standard USB HID left/right modifier keys, released one by one on disconnect/focus loss to
/// prevent stuck keys.
const ALL_MODIFIER_HID_USAGES: [u16; 8] = [
    usage::SHIFT_LEFT,
    usage::SHIFT_RIGHT,
    usage::CONTROL_LEFT,
    usage::CONTROL_RIGHT,
    usage::ALT_LEFT,
    usage::ALT_RIGHT,
    usage::META_LEFT,
    usage::META_RIGHT,
];

/// Maximum discrete scroll steps dispatched consecutively for a single event, so abnormally large
/// deltas cannot block the X11 event queue.
const MAX_WHEEL_CLICKS_PER_EVENT: u32 = 32;

/// Linux X11 native keyboard/mouse injector based on the `x11rb` XTest extension.
pub struct X11XTestInjector {
    conn: RustConnection,
    root: Window,
    root_width: u32,
    root_height: u32,
    displays: HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    pressed_keycodes: HashSet<u8>,
    pressed_mouse_buttons: HashSet<u8>,
    wheel_acc: WheelStepAccumulator,
}

impl X11XTestInjector {
    /// Connects to the current X11 server, checks that the XTest extension is available and loads
    /// the initial display topology.
    pub fn new(displays: Vec<DisplayInfo>) -> Result<Self, AppError> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(|err| {
            AppError::Media(format!("XTest failed to connect to the X11 server: {err}"))
        })?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| AppError::Media(format!("Invalid X11 screen index {screen_num}")))?;
        let root = screen.root;
        let root_width = u32::from(screen.width_in_pixels).max(1);
        let root_height = u32::from(screen.height_in_pixels).max(1);

        let ver = conn
            .xtest_get_version(2, 2)
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to query the XTest extension version: {err}"
                ))
            })?
            .reply()
            .map_err(|err| {
                AppError::Media(format!(
                    "The X11 server does not support the XTest extension: {err}"
                ))
            })?;

        let mut injector = Self {
            conn,
            root,
            root_width,
            root_height,
            displays: HashMap::new(),
            primary_display_id: None,
            pressed_keycodes: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            wheel_acc: WheelStepAccumulator::new(),
        };
        injector.refresh_displays(displays);
        info!(
            xtest_major = ver.major_version,
            xtest_minor = ver.minor_version,
            display_count = injector.displays.len(),
            "Linux X11 XTest 键鼠注入器已就绪"
        );
        Ok(injector)
    }

    /// Hot updates the display topology, taking effect immediately after multi-display switches or
    /// hot resolution changes.
    pub fn refresh_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.displays.clear();
        self.primary_display_id = None;
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.displays
                .insert(info.id, DesktopRect::from_display(&info));
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.displays.keys().copied().min();
        }
    }

    /// Resolves the target display's desktop rect, falling back to the primary display or the X11
    /// root window bounds when missing.
    fn resolve_display_rect(&self, display_id: u16) -> DesktopRect {
        if let Some(rect) = self.displays.get(&display_id) {
            return *rect;
        }
        if let Some(primary) = self
            .primary_display_id
            .and_then(|id| self.displays.get(&id))
        {
            return *primary;
        }
        DesktopRect {
            left: 0,
            top: 0,
            width: self.root_width,
            height: self.root_height,
        }
    }

    /// Sends a single X11 keycode press or release event through `XTestFakeInput`.
    fn send_x11_key(&self, keycode: u8, pressed: bool) -> Result<(), AppError> {
        let event_type = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(event_type, keycode, 0, self.root, 0, 0, 0)
            .map_err(|err| AppError::Media(format!("XTest failed to send key {keycode}: {err}")))?;
        self.conn
            .flush()
            .map_err(|err| AppError::Media(format!("Failed to flush the XTest key buffer: {err}")))
    }

    /// Sends a single mouse button (1/2/3/4/5/6/7/8/9) press or release event through
    /// `XTestFakeInput`.
    fn send_x11_button(&self, button: u8, pressed: bool) -> Result<(), AppError> {
        let event_type = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(event_type, button, 0, self.root, 0, 0, 0)
            .map_err(|err| {
                AppError::Media(format!("XTest failed to send mouse button {button}: {err}"))
            })?;
        self.conn.flush().map_err(|err| {
            AppError::Media(format!(
                "Failed to flush the XTest mouse button buffer: {err}"
            ))
        })
    }

    /// Dispatches the given number of X11 scroll virtual button clicks in a row (4=up / 5=down /
    /// 6=left / 7=right).
    fn send_wheel_clicks(&self, button: u8, count: u32) -> Result<(), AppError> {
        let capped = count.min(MAX_WHEEL_CLICKS_PER_EVENT);
        for _ in 0..capped {
            self.conn
                .xtest_fake_input(xproto::BUTTON_PRESS_EVENT, button, 0, self.root, 0, 0, 0)
                .map_err(|err| {
                    AppError::Media(format!("XTest failed to send scroll press: {err}"))
                })?;
            self.conn
                .xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, button, 0, self.root, 0, 0, 0)
                .map_err(|err| {
                    AppError::Media(format!("XTest failed to send scroll release: {err}"))
                })?;
        }
        if capped > 0 {
            self.conn.flush().map_err(|err| {
                AppError::Media(format!("Failed to flush the XTest scroll buffer: {err}"))
            })?;
        }
        Ok(())
    }

    /// Injects UTF-8 Unicode text: writes the X11 clipboard and sends a generic `Shift+Insert`
    /// atomic paste (covering both GUIs and terminals).
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        if !write_x11_clipboard_text(text) {
            warn!("X11 剪贴板工具（xclip/xsel）不可用，跳过 Unicode 文本注入");
            return Ok(());
        }
        let Some(shift_kc) = hid_to_x11_u8(usage::SHIFT_LEFT) else {
            return Ok(());
        };
        let Some(insert_kc) = hid_to_x11_u8(usage::INSERT) else {
            return Ok(());
        };
        self.send_x11_key(shift_kc, true)?;
        let press_res = self.send_x11_key(insert_kc, true);
        let release_ins = self.send_x11_key(insert_kc, false);
        let release_shift = self.send_x11_key(shift_kc, false);
        press_res?;
        release_ins?;
        release_shift
    }
}

impl InputInjector for X11XTestInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    debug!(scancode, ?hid_usage, "X11 忽略无法映射到 USB HID 的键码");
                    return Ok(());
                };
                let Some(keycode) = hid_to_x11_u8(hid) else {
                    debug!(hid, "X11 忽略无对应 evdev/X11 keycode 的 HID 键");
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.send_x11_key(keycode, true)?;
                    self.pressed_keycodes.insert(keycode);
                } else {
                    self.pressed_keycodes.remove(&keycode);
                    self.send_x11_key(keycode, false)?;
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
                let x11_btn = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 9,
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.pressed_mouse_buttons.insert(x11_btn);
                } else {
                    self.pressed_mouse_buttons.remove(&x11_btn);
                }
                self.send_x11_button(x11_btn, pressed)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let (steps_x, steps_y) =
                    self.wheel_acc.consume(*delta_x, *delta_y, *high_resolution);
                if steps_y > 0 {
                    self.send_wheel_clicks(4, steps_y as u32)?;
                } else if steps_y < 0 {
                    self.send_wheel_clicks(5, steps_y.unsigned_abs())?;
                }
                if steps_x < 0 {
                    self.send_wheel_clicks(6, steps_x.unsigned_abs())?;
                } else if steps_x > 0 {
                    self.send_wheel_clicks(7, steps_x as u32)?;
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
        let rect = self.resolve_display_rect(display_id);
        let max_x = rect.width.saturating_sub(1);
        let max_y = rect.height.saturating_sub(1);
        let rel_x = ((u64::from(x_norm) * u64::from(max_x) + u64::from(u16::MAX) / 2)
            / u64::from(u16::MAX)) as i32;
        let rel_y = ((u64::from(y_norm) * u64::from(max_y) + u64::from(u16::MAX) / 2)
            / u64::from(u16::MAX)) as i32;

        let root_x = rect
            .left
            .saturating_add(rel_x)
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let root_y = rect
            .top
            .saturating_add(rel_y)
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;

        // In XTest MotionNotify, detail = 0 means absolute root window coordinates.
        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                self.root,
                root_x,
                root_y,
                0,
            )
            .map_err(|err| {
                AppError::Media(format!("XTest absolute pointer movement failed: {err}"))
            })?;
        self.conn.flush().map_err(|err| {
            AppError::Media(format!(
                "Failed to flush the XTest pointer movement buffer: {err}"
            ))
        })
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        // In XTest MotionNotify, detail = 1 means a relative motion delta.
        self.conn
            .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, self.root, dx, dy, 0)
            .map_err(|err| {
                AppError::Media(format!("XTest relative pointer movement failed: {err}"))
            })?;
        self.conn.flush().map_err(|err| {
            AppError::Media(format!(
                "Failed to flush the XTest relative pointer buffer: {err}"
            ))
        })
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_acc.reset();
        let held_buttons: Vec<u8> = self.pressed_mouse_buttons.drain().collect();
        for btn in held_buttons {
            let _ = self.conn.xtest_fake_input(
                xproto::BUTTON_RELEASE_EVENT,
                btn,
                0,
                self.root,
                0,
                0,
                0,
            );
        }
        let modifier_keycodes: Vec<u8> = ALL_MODIFIER_HID_USAGES
            .iter()
            .filter_map(|&hid| hid_to_x11_u8(hid))
            .collect();

        let held: Vec<u8> = self.pressed_keycodes.drain().collect();
        for kc in held {
            if !modifier_keycodes.contains(&kc) {
                let _ = self.conn.xtest_fake_input(
                    xproto::KEY_RELEASE_EVENT,
                    kc,
                    0,
                    self.root,
                    0,
                    0,
                    0,
                );
            }
        }
        for kc in modifier_keycodes {
            let _ =
                self.conn
                    .xtest_fake_input(xproto::KEY_RELEASE_EVENT, kc, 0, self.root, 0, 0, 0);
        }
        self.conn.flush().map_err(|err| {
            AppError::Media(format!(
                "XTest failed to flush releasing all modifier keys: {err}"
            ))
        })
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.refresh_displays(displays);
    }
}

/// Converts a USB HID Usage ID into an X11 `u8` keycode (strictly `+8` after `hid_to_linux_evdev`).
fn hid_to_x11_u8(hid: u16) -> Option<u8> {
    let evdev = hid_to_linux_evdev(hid)?;
    let x11 = evdev_to_x11_keycode(evdev);
    u8::try_from(x11).ok()
}

/// Writes text to the X11 clipboard through `xclip` or `xsel`, for an atomic paste with
/// `Shift+Insert`.
fn write_x11_clipboard_text(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("xclip", &["-selection", "clipboard", "-in"]),
        ("xsel", &["--clipboard", "--input"]),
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
