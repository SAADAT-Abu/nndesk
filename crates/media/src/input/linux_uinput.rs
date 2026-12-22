//! Optional prompt-free kernel-level Linux `/dev/uinput` keyboard/mouse input injector (based on
//! `evdev 0.13`).
//!
//! Can be enabled when the process has read/write permission on `/dev/uinput` (such as with a
//! configured udev rule or membership in the `input` group),
//! needing no XDG Portal prompt at all:
//! - the `ABS_X`/`ABS_Y` range of the absolute pointer virtual device covers the combined bounding
//!   box of the whole multi-display desktop exactly, preventing multi-display offsets;
//! - keyboard events are injected directly as raw `evdev` keycodes through
//!   `nndesk_protocol::hid::hid_to_linux_evdev` (**without adding 8**);
//! - supports five-button mice, high-resolution/discrete scrolling, hot topology rebuilds through
//!   `update_displays` and stuck key prevention through `release_all_modifiers`.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Write,
    process::{Command, Stdio},
};

use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode,
    UinputAbsSetup, uinput::VirtualDevice,
};
use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{
    KeyState, MouseButton, ReliableInputEvent,
    hid::{hid_to_linux_evdev, resolve_hid_usage, usage},
};
use tracing::{debug, info, warn};

use crate::{
    capture::linux_session::{WheelStepAccumulator, compute_virtual_desktop_union},
    input::DesktopRect,
};

/// Set of raw Linux `evdev` keycodes for all 8 standard modifier keys.
const ALL_MODIFIER_EVDEV_CODES: [u16; 8] = [42, 54, 29, 97, 56, 100, 125, 126];

/// Detects whether the current process has read/write permission on `/dev/uinput`, deciding whether
/// the prompt-free uinput backend can be enabled.
pub fn is_uinput_accessible() -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

/// Prompt-free keyboard/mouse input injector based on Linux `/dev/uinput` kernel virtual devices.
pub struct LinuxUinputInjector {
    keyboard: VirtualDevice,
    rel_mouse: VirtualDevice,
    abs_mouse: VirtualDevice,
    displays: HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    desktop_union: (i32, i32, u32, u32),
    pressed_keys: HashSet<u16>,
    pressed_mouse_buttons: HashSet<u16>,
    wheel_acc: WheelStepAccumulator,
}

impl LinuxUinputInjector {
    /// Checks `/dev/uinput` permission and creates the virtual keyboard, relative mouse and an
    /// absolute pointer device covering the combined bounding box of the whole desktop.
    pub fn new(displays: Vec<DisplayInfo>) -> Result<Self, AppError> {
        if !is_uinput_accessible() {
            return Err(AppError::PermissionDenied(
                "This process has no read/write permission on `/dev/uinput`, so the no-dialog uinput input backend cannot be enabled".to_owned(),
            ));
        }

        let desktop_union = compute_virtual_desktop_union(&displays).unwrap_or((0, 0, 1920, 1080));
        let keyboard = build_virtual_keyboard()?;
        let rel_mouse = build_virtual_relative_mouse()?;
        let abs_mouse = build_virtual_absolute_mouse(desktop_union)?;

        let mut injector = Self {
            keyboard,
            rel_mouse,
            abs_mouse,
            displays: HashMap::new(),
            primary_display_id: None,
            desktop_union,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            wheel_acc: WheelStepAccumulator::new(),
        };
        injector.apply_display_map(&displays);

        info!(
            union_left = desktop_union.0,
            union_top = desktop_union.1,
            union_width = desktop_union.2,
            union_height = desktop_union.3,
            "Linux /dev/uinput 零弹窗虚拟键鼠注入器已就绪"
        );
        Ok(injector)
    }

    /// Refreshes the display mapping table, rebuilding the absolute pointer virtual device in sync
    /// when the whole desktop's combined bounding box changes, keeping a 1:1 mapping.
    pub fn refresh_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_map(&displays);
        let next_union = compute_virtual_desktop_union(&displays).unwrap_or((0, 0, 1920, 1080));
        if next_union != self.desktop_union {
            match build_virtual_absolute_mouse(next_union) {
                Ok(new_abs) => {
                    self.abs_mouse = new_abs;
                    self.desktop_union = next_union;
                    info!(
                        union_left = next_union.0,
                        union_top = next_union.1,
                        union_width = next_union.2,
                        union_height = next_union.3,
                        "uinput 绝对指针包围盒已随显示器拓扑热更新"
                    );
                }
                Err(err) => {
                    warn!("热重建 uinput 绝对指针设备失败，保留旧范围：{err}");
                }
            }
        }
    }

    /// Internally refreshes the `displays` and `primary_display_id` indexes.
    fn apply_display_map(&mut self, displays: &[DisplayInfo]) {
        self.displays.clear();
        self.primary_display_id = None;
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.displays
                .insert(info.id, DesktopRect::from_display(info));
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.displays.keys().copied().min();
        }
    }

    /// Resolves the target display's desktop rect, falling back to the primary display or the whole
    /// desktop's combined bounding box on a miss.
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
            left: self.desktop_union.0,
            top: self.desktop_union.1,
            width: self.desktop_union.2,
            height: self.desktop_union.3,
        }
    }

    /// Sends a single raw Linux `evdev` key event to the virtual keyboard (`1` press / `0`
    /// release).
    fn emit_key(&mut self, evdev_code: u16, pressed: bool) -> Result<(), AppError> {
        let ev = InputEvent::new(EventType::KEY.0, evdev_code, i32::from(pressed));
        self.keyboard.emit(&[ev]).map_err(|err| {
            AppError::Media(format!("uinput failed to send key {evdev_code}: {err}"))
        })
    }

    /// Injects Unicode text: uses the clipboard + `Shift+Insert` for a paste that works across
    /// Wayland/X11 apps.
    fn send_unicode_text(&mut self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        if !write_linux_clipboard_text(text) {
            warn!("未检测到 wl-copy/xclip/xsel，uinput 跳过 Unicode 文本注入");
            return Ok(());
        }
        let Some(shift_evdev) = hid_to_linux_evdev(usage::SHIFT_LEFT) else {
            return Ok(());
        };
        let Some(insert_evdev) = hid_to_linux_evdev(usage::INSERT) else {
            return Ok(());
        };
        self.emit_key(shift_evdev, true)?;
        let down_ins = self.emit_key(insert_evdev, true);
        let up_ins = self.emit_key(insert_evdev, false);
        let up_shift = self.emit_key(shift_evdev, false);
        down_ins?;
        up_ins?;
        up_shift
    }
}

impl InputInjector for LinuxUinputInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    debug!(scancode, ?hid_usage, "uinput 忽略无法映射到 USB HID 的键码");
                    return Ok(());
                };
                let Some(evdev_code) = hid_to_linux_evdev(hid) else {
                    debug!(hid, "uinput 忽略无对应 evdev 键码的 HID 键");
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.emit_key(evdev_code, true)?;
                    self.pressed_keys.insert(evdev_code);
                } else {
                    self.pressed_keys.remove(&evdev_code);
                    self.emit_key(evdev_code, false)?;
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
                let code = match button {
                    MouseButton::Left => KeyCode::BTN_LEFT.code(),
                    MouseButton::Right => KeyCode::BTN_RIGHT.code(),
                    MouseButton::Middle => KeyCode::BTN_MIDDLE.code(),
                    MouseButton::Back => KeyCode::BTN_SIDE.code(),
                    MouseButton::Forward => KeyCode::BTN_EXTRA.code(),
                };
                let pressed = *state == KeyState::Pressed;
                let ev = InputEvent::new(EventType::KEY.0, code, i32::from(pressed));
                if pressed {
                    self.pressed_mouse_buttons.insert(code);
                } else {
                    self.pressed_mouse_buttons.remove(&code);
                }
                self.rel_mouse.emit(&[ev]).map_err(|err| {
                    AppError::Media(format!("uinput failed to send the mouse button: {err}"))
                })
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut events = Vec::with_capacity(4);
                if *high_resolution {
                    if *delta_y != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE.0,
                            RelativeAxisCode::REL_WHEEL_HI_RES.0,
                            i32::from(*delta_y),
                        ));
                    }
                    if *delta_x != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE.0,
                            RelativeAxisCode::REL_HWHEEL_HI_RES.0,
                            i32::from(*delta_x),
                        ));
                    }
                }
                let (steps_x, steps_y) =
                    self.wheel_acc.consume(*delta_x, *delta_y, *high_resolution);
                if steps_y != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL.0,
                        steps_y,
                    ));
                }
                if steps_x != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_HWHEEL.0,
                        steps_x,
                    ));
                }
                if !events.is_empty() {
                    self.rel_mouse.emit(&events).map_err(|err| {
                        AppError::Media(format!("uinput failed to send the scroll event: {err}"))
                    })?;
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

        let min_x = self.desktop_union.0;
        let min_y = self.desktop_union.1;
        let max_union_x = min_x.saturating_add(self.desktop_union.2.saturating_sub(1) as i32);
        let max_union_y = min_y.saturating_add(self.desktop_union.3.saturating_sub(1) as i32);

        let abs_x = rect.left.saturating_add(rel_x).clamp(min_x, max_union_x);
        let abs_y = rect.top.saturating_add(rel_y).clamp(min_y, max_union_y);

        let events = [
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, abs_x),
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, abs_y),
        ];
        self.abs_mouse.emit(&events).map_err(|err| {
            AppError::Media(format!("uinput absolute pointer movement failed: {err}"))
        })
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let mut events = Vec::with_capacity(2);
        if dx != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_X.0,
                i32::from(dx),
            ));
        }
        if dy != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_Y.0,
                i32::from(dy),
            ));
        }
        self.rel_mouse.emit(&events).map_err(|err| {
            AppError::Media(format!("uinput relative pointer movement failed: {err}"))
        })
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_acc.reset();
        let held_buttons: Vec<u16> = self.pressed_mouse_buttons.drain().collect();
        if !held_buttons.is_empty() {
            let btn_events: Vec<InputEvent> = held_buttons
                .into_iter()
                .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
                .collect();
            let _ = self.rel_mouse.emit(&btn_events);
        }
        let held: Vec<u16> = self.pressed_keys.drain().collect();
        let mut events = Vec::with_capacity(held.len() + ALL_MODIFIER_EVDEV_CODES.len());
        for code in held {
            if !ALL_MODIFIER_EVDEV_CODES.contains(&code) {
                events.push(InputEvent::new(EventType::KEY.0, code, 0));
            }
        }
        for code in ALL_MODIFIER_EVDEV_CODES {
            events.push(InputEvent::new(EventType::KEY.0, code, 0));
        }
        if !events.is_empty() {
            self.keyboard.emit(&events).map_err(|err| {
                AppError::Media(format!("uinput failed to release modifier keys: {err}"))
            })?;
        }
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.refresh_displays(displays);
    }
}

/// Builds a uinput virtual keyboard device supporting every standard Linux `evdev` key (`1..=248`).
fn build_virtual_keyboard() -> Result<VirtualDevice, AppError> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in 1u16..=248u16 {
        keys.insert(KeyCode::new(code));
    }
    VirtualDevice::builder()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to initialize the uinput virtual keyboard builder: {err}"
            ))
        })?
        .name("NNDesk Virtual Keyboard")
        .with_keys(&keys)
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to register the uinput keyboard key set: {err}"
            ))
        })?
        .build()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to create the uinput virtual keyboard device: {err}"
            ))
        })
}

/// Builds a uinput virtual mouse device supporting relative motion, five-button clicks and
/// high-resolution/discrete scrolling.
fn build_virtual_relative_mouse() -> Result<VirtualDevice, AppError> {
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);
    keys.insert(KeyCode::BTN_RIGHT);
    keys.insert(KeyCode::BTN_MIDDLE);
    keys.insert(KeyCode::BTN_SIDE);
    keys.insert(KeyCode::BTN_EXTRA);

    let mut rel_axes = AttributeSet::<RelativeAxisCode>::new();
    rel_axes.insert(RelativeAxisCode::REL_X);
    rel_axes.insert(RelativeAxisCode::REL_Y);
    rel_axes.insert(RelativeAxisCode::REL_WHEEL);
    rel_axes.insert(RelativeAxisCode::REL_HWHEEL);
    rel_axes.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
    rel_axes.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);

    VirtualDevice::builder()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to initialize the uinput relative mouse builder: {err}"
            ))
        })?
        .name("NNDesk Virtual Relative Mouse")
        .with_keys(&keys)
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to register the uinput mouse buttons: {err}"
            ))
        })?
        .with_relative_axes(&rel_axes)
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to register the uinput relative axes: {err}"
            ))
        })?
        .build()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to create the uinput relative mouse device: {err}"
            ))
        })
}

/// Builds an absolute pointer device whose `ABS_X`/`ABS_Y` strictly cover the whole multi-display
/// desktop's combined bounding box `(left, top, width, height)`.
fn build_virtual_absolute_mouse(union: (i32, i32, u32, u32)) -> Result<VirtualDevice, AppError> {
    let (left, top, width, height) = union;
    let max_x = left.saturating_add(width.max(1).saturating_sub(1) as i32);
    let max_y = top.saturating_add(height.max(1).saturating_sub(1) as i32);

    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);

    let abs_x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_X,
        AbsInfo::new(left, left, max_x, 0, 0, 1),
    );
    let abs_y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_Y,
        AbsInfo::new(top, top, max_y, 0, 0, 1),
    );

    VirtualDevice::builder()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to initialize the uinput absolute pointer builder: {err}"
            ))
        })?
        .name("NNDesk Virtual Absolute Pointer")
        .with_keys(&keys)
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to register the uinput absolute pointer buttons: {err}"
            ))
        })?
        .with_absolute_axis(&abs_x)
        .map_err(|err| {
            AppError::Media(format!("Failed to register the uinput ABS_X range: {err}"))
        })?
        .with_absolute_axis(&abs_y)
        .map_err(|err| {
            AppError::Media(format!("Failed to register the uinput ABS_Y range: {err}"))
        })?
        .build()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to create the uinput absolute pointer device: {err}"
            ))
        })
}

/// Writes UTF-8 text to the current session clipboard through `wl-copy` / `xclip` / `xsel`.
fn write_linux_clipboard_text(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "text/plain;charset=utf-8"]),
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
