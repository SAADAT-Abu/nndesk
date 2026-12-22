//! Windows native `SendInput` keyboard/mouse injector:
//! supports USB HID 0x07 preferred mapping (`Pause/Break` / `PrintScreen` / `ScrollLock` use
//! virtual keys to avoid confusion or a broken screenshot hook),
//! dual scancode and virtual key filling through `MapVirtualKeyW`, unbroken Unicode injection of
//! UTF-16 surrogate pairs, the 120x120 scroll microstep contract,
//! hot updates of multi-display virtual desktop coordinates, full modifier release that does not
//! pop up the Start menu, and a dedicated windowless thread with two-path UIPI probing.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_domain::SessionId;
use nndesk_protocol::{
    KeyState, MouseButton, ReliableInputEvent,
    hid::{hid_to_win_scancode, usage as hid_usage},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, VIRTUAL_KEY,
    },
    WindowsAndMessaging::WHEEL_DELTA,
};

use crate::input::{
    DesktopRect, VirtualDesktopBounds, map_normalized_to_virtual_desktop,
    resolve_display_rect_aligned,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, map_normalized_to_screen_pixel,
        query_virtual_desktop_bounds,
    },
};

#[path = "win_sendinput_uipi.rs"]
mod uipi;

pub use crate::input::win_sendinput_worker::{
    DF_ALLOWOTHERACCOUNTHOOK_FLAG, DesktopSyncThrottle, GENERIC_ALL_DESKTOP_ACCESS,
    INPUT_DESKTOP_SYNC_INTERVAL, WIN_INPUT_WORKER_THREAD_NAME, WinSendInputWorker,
    WorkerThreadProbe, build_keyboard_input, build_mouse_input,
    run_input_batch_with_desktop_follow, run_input_slice_with_desktop_follow,
    scancode_to_virtual_key, shared_win_sendinput_worker, sync_current_thread_to_input_desktop,
};
pub use uipi::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID, SECURITY_MANDATORY_UNTRUSTED_RID, TargetPrivilegeProbe,
    UipiTargetProbe, WinProcessPrivilege, check_dual_uipi_targets, current_process_privilege,
    is_dual_uipi_blocked, is_uipi_target_blocked,
};

/// Win32 `VK_PAUSE` virtual keycode: replaces the three-byte Set-1 scancode of `Pause/Break`, so it
/// is not mistaken for `NumLock (0x45)`.
pub const VK_PAUSE_CODE: u16 = 0x13;
/// Win32 `VK_SNAPSHOT` virtual keycode: `PrintScreen` must be injected as a virtual key to reliably
/// trigger the system screenshot and Snipping Tool hooks.
pub const VK_SNAPSHOT_CODE: u16 = 0x2C;
/// Win32 `VK_SCROLL` virtual keycode: `ScrollLock` uses a virtual key to toggle the lock indicator
/// state, avoiding a conflict with the `Ctrl+Break` scancode.
pub const VK_SCROLL_CODE: u16 = 0x91;
/// Win32 `VK_LWIN` / `VK_RWIN` virtual keycodes.
const VK_LWIN_CODE: u16 = 0x5B;
const VK_RWIN_CODE: u16 = 0x5C;
/// Win32 unassigned harmless virtual keycode (`0xFF`), tapped before releasing the Win key to
/// suppress the Windows Start menu popping up.
pub const VK_START_MENU_SUPPRESS_MASK: u16 = 0xFF;

/// Resolved Windows physical key injection target: ordinary keys use the hardware scancode (filling
/// `wVk` in sync), while special system keys use the virtual keycode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedWinKey {
    /// PS/2 Set-1 hardware scancode (`KEYEVENTF_SCANCODE`, adding `KEYEVENTF_EXTENDEDKEY` as needed
    /// and filling `wVk`).
    Scancode { code: u16, extended: bool },
    /// Win32 virtual keycode (without `KEYEVENTF_SCANCODE`, for special keys such as `Pause` /
    /// `PrintScreen` / `ScrollLock`).
    VirtualKey { vk: u16, extended: bool },
}

impl ResolvedWinKey {
    /// Returns whether the key is the left/right Windows logo key (for `release_all_modifiers` to
    /// decide whether to inject the Start menu suppression mask).
    pub const fn is_win_key(self) -> bool {
        matches!(
            self,
            Self::Scancode {
                code: 0x5B | 0x5C,
                extended: true
            } | Self::VirtualKey {
                vk: VK_LWIN_CODE | VK_RWIN_CODE,
                ..
            }
        )
    }
}

/// Description of a single keyboard action to send to `SendInput` (letting external regression
/// tests check the release order, dual keycodes and mask injection directly).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinKeyAction {
    pub key: ResolvedWinKey,
    pub pressed: bool,
}

/// Builds a compile-time hardware scancode key constant, reused by the standard modifier full
/// release table.
const fn sc_key(code: u16, extended: bool) -> ResolvedWinKey {
    ResolvedWinKey::Scancode { code, extended }
}

/// Set of all standard Windows modifier keys (LShift / RShift / LCtrl / RCtrl / LAlt / RAlt / LWin
/// / RWin).
const ALL_MODIFIER_KEYS: [ResolvedWinKey; 8] = [
    sc_key(0x2A, false),
    sc_key(0x36, false),
    sc_key(0x1D, false),
    sc_key(0x1D, true),
    sc_key(0x38, false),
    sc_key(0x38, true),
    sc_key(0x5B, true),
    sc_key(0x5C, true),
];

/// Computes the signed scroll amount of Win32 `MOUSEINPUT.mouseData` per the scroll protocol
/// contract:
/// - `high_resolution == false`: `delta` is the number of discrete scroll notches (`+/-1`),
///   multiplied by the standard `WHEEL_DELTA (120)`;
/// - `high_resolution == true`: `delta` is already a `1/120` fine microstep value and is passed
///   through directly, fixing the 120x120 multiplier error at the root.
pub fn compute_wheel_mouse_data(delta: i16, high_resolution: bool) -> i32 {
    let scale = if high_resolution {
        1i32
    } else {
        WHEEL_DELTA as i32
    };
    i32::from(delta).saturating_mul(scale)
}

/// Resolves the Windows injection key through `nndesk_protocol::hid::hid_to_win_scancode` first,
/// falling back to `scancode` when missing or not listed.
///
/// Design and special key constraints:
/// - `PAUSE (0x48)` -> `VirtualKey { vk: VK_PAUSE (0x13), extended: false }`, so the single byte
///   `0x45` does not trigger `NumLock` by mistake;
/// - `PRINT_SCREEN (0x46)` -> `VirtualKey { vk: VK_SNAPSHOT (0x2C), extended: true }`, since a pure
///   `KEYEVENTF_SCANCODE` cannot trigger the system screenshot hook;
/// - `SCROLL_LOCK (0x47)` -> `VirtualKey { vk: VK_SCROLL (0x91), extended: false }`, ensuring the
///   system scroll lock state toggles reliably.
pub fn resolve_win_key(scancode: u32, hid_usage_opt: Option<u16>) -> Option<ResolvedWinKey> {
    if let Some(hid) = hid_usage_opt.filter(|usage| *usage != 0)
        && let Some(win_sc) = hid_to_win_scancode(hid)
    {
        let special = match hid {
            hid_usage::PAUSE => Some((win_sc.vk_fallback.unwrap_or(VK_PAUSE_CODE), false)),
            hid_usage::PRINT_SCREEN => Some((win_sc.vk_fallback.unwrap_or(VK_SNAPSHOT_CODE), true)),
            hid_usage::SCROLL_LOCK => Some((win_sc.vk_fallback.unwrap_or(VK_SCROLL_CODE), false)),
            _ => None,
        };
        if let Some((vk, extended)) = special {
            return Some(ResolvedWinKey::VirtualKey { vk, extended });
        }
        if win_sc.code == 0 {
            return win_sc.vk_fallback.map(|vk| ResolvedWinKey::VirtualKey {
                vk,
                extended: win_sc.extended,
            });
        }
        return Some(ResolvedWinKey::Scancode {
            code: win_sc.code,
            extended: win_sc.extended,
        });
    }

    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
            return Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false,
            });
        }
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(ResolvedWinKey::Scancode {
                code: low,
                extended,
            });
        }
    }
    None
}

/// Plans the Win32 `KEYEVENTF_UNICODE` code units and press/release sequence
/// `(utf16_unit, pressed)` for UTF-8 text:
/// - a single code unit BMP character outputs `[(u0, true), (u0, false)]`;
/// - a two code unit UTF-16 surrogate pair (such as the Emoji `🚀` or extended CJK characters)
///   outputs `[(high, true), (low, true), (low, false), (high, false)]` in a row,
///   strictly forbidding a `KEYUP` between the high and low surrogates, which would break the Win32
///   `TranslateMessage` / `WM_CHAR` surrogate pair reassembly.
pub fn plan_unicode_text_inputs(text: &str) -> Vec<(u16, bool)> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut plan = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        match *ch.encode_utf16(&mut buf) {
            [u0] => {
                plan.push((u0, true));
                plan.push((u0, false));
            }
            [high, low] => {
                plan.push((high, true));
                plan.push((low, true));
                plan.push((low, false));
                plan.push((high, false));
            }
            _ => {}
        }
    }
    plan
}

/// Generates the deterministic key release plan of `release_all_modifiers`:
/// 1. if `LWin` / `RWin` is detected as pressed, it first injects the harmless `VK=0xFF` (Down +
///    Up) to suppress the Start menu popping up;
/// 2. it then releases every pressed ordinary non-modifier key, preventing leftover shortcut state;
/// 3. finally it releases all 8 standard left/right modifier keys uniformly, fully preventing stuck
///    keys.
pub fn plan_release_all_modifiers(held: &[ResolvedWinKey]) -> Vec<WinKeyAction> {
    let has_win = held.iter().any(|key| key.is_win_key());
    let mut plan = Vec::with_capacity(held.len() + ALL_MODIFIER_KEYS.len() + 2);
    if has_win {
        let mask = ResolvedWinKey::VirtualKey {
            vk: VK_START_MENU_SUPPRESS_MASK,
            extended: false,
        };
        for pressed in [true, false] {
            plan.push(WinKeyAction { key: mask, pressed });
        }
    }
    for &key in held {
        if !ALL_MODIFIER_KEYS.contains(&key) {
            plan.push(WinKeyAction {
                key,
                pressed: false,
            });
        }
    }
    for modifier in ALL_MODIFIER_KEYS {
        plan.push(WinKeyAction {
            key: modifier,
            pressed: false,
        });
    }
    plan
}

/// Encodes a single `WinKeyAction` as a Win32 `INPUT` struct:
/// the scancode path calls `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)` to fill `wVk` in sync while
/// keeping `wScan` and `KEYEVENTF_SCANCODE`,
/// covering both DirectX games reading hardware scancodes and Win32 / UWP / Task Manager / input
/// methods relying on `wVk`.
pub fn win_key_action_to_input(action: WinKeyAction) -> INPUT {
    match action.key {
        ResolvedWinKey::Scancode { code, extended } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let vk = scancode_to_virtual_key(code, extended);
            build_keyboard_input(vk, code, flags)
        }
        ResolvedWinKey::VirtualKey { vk, extended } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            build_keyboard_input(VIRTUAL_KEY(vk), 0, flags)
        }
    }
}

#[path = "win_pointer.rs"]
mod pointer;
pub use pointer::{PointerIntent, PointerPlan};

/// Windows `SendInput` keyboard/mouse injector (bound underneath to the `WinSendInputWorker` clean
/// windowless desktop-following thread).
pub struct WinSendInputInjector {
    topology: super::DisplayInputTopologyCache,
    last_probe: Option<pointer::PointerProbe>,
    pressed_keys: HashSet<ResolvedWinKey>,
    pressed_mouse_buttons: HashSet<MouseButton>,
    uipi_probe: UipiTargetProbe,
    worker: Arc<WinSendInputWorker>,
    owner: super::win_window_input::InputOwner,
}

impl Drop for WinSendInputInjector {
    /// Its held keys are only released while it still holds current ownership; closing the desktop
    /// while a RemoteApp is in the foreground does not affect the RemoteApp's input.
    fn drop(&mut self) {
        super::win_window_input::release_desktop_input(
            &self.owner,
            &self.pressed_keys,
            &self.pressed_mouse_buttons,
        );
    }
}

/// Whether a desktop injection event may claim input ownership: releases, empty text, empty scrolls
/// and `ReleaseAllModifiers` must never
/// evict RemoteApp ownership, so late trailing events cannot steal the held keys of the foreground
/// session.
pub(super) fn desktop_event_claims_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { text } => !text.is_empty(),
        ReliableInputEvent::MouseWheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

impl WinSendInputInjector {
    /// Each session holds its own number history, and after reconnect bindings are rebuilt from the
    /// new handshake topology without inheriting the old session's conflicts;
    /// by default it binds the process-wide shared input thread, ensuring SendInput and BlockInput
    /// run on the same thread.
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        Self::with_shared_worker(displays)
    }

    /// Builds the production injector with the process-wide shared WinSendInputWorker.
    pub fn with_shared_worker(displays: Vec<DisplayInfo>) -> Self {
        Self::with_worker(displays, shared_win_sendinput_worker())
    }

    /// Explicitly injects the given input thread worker (for the composition root and isolated
    /// tests to share the same OS thread).
    pub fn with_worker(displays: Vec<DisplayInfo>, worker: Arc<WinSendInputWorker>) -> Self {
        let mut injector = Self {
            topology: super::DisplayInputTopologyCache::default(),
            last_probe: None,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            uipi_probe: UipiTargetProbe::new(),
            worker,
            owner: super::win_window_input::desktop_input_owner(),
        };
        injector.apply_display_topology(displays);
        injector
    }

    /// A single desktop injection completes ownership confirmation, execution and ledger sync
    /// inside the coordinator lock, never holding the lock for the session lifetime.
    fn with_owner<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut guard = super::win_window_input::enter_desktop_input(&self.owner)?;
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// Decides by event semantics whether to claim ownership: key up/mouse up/empty moves/empty
    /// scrolls never evict RemoteApp ownership.
    ///
    /// Root cause: the desktop injector used to call `with_owner` for every event, so while a
    /// RemoteApp was in the foreground a single late
    /// key-up or `(0,0)` relative move could grab ownership back and release the keys the RemoteApp
    /// was holding.
    fn run_as_owner(
        &mut self,
        acquire: bool,
        operation: impl FnOnce(&mut Self) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if acquire {
            return self.with_owner(operation);
        }
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// Returns a reference to the associated dedicated windowless worker thread controller (for
    /// external tests to probe thread isolation and lifecycle).
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// Hot updates the display topology (taking effect immediately after display switches, DPI
    /// changes or virtual displays being added/removed).
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    /// Looks up the cached rect of the given display, for unit tests to verify the
    /// `InputInjector::update_displays` hot topology update took effect.
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.topology.display_rect(display_id)
    }

    /// Returns the currently resolved primary display number.
    pub fn primary_display_id(&self) -> Option<u16> {
        self.topology.primary_display_id()
    }

    /// A broadcast snapshot replaces geometry, so the cooldown window from the last verification of
    /// an old rect cannot be reused.
    fn apply_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.last_probe = None;
        self.topology.update_displays(displays);
    }

    /// Resolves the target display's desktop rect, aligning/clamping automatically on a miss or a
    /// mismatch with the live virtual desktop to prevent ratio drift (kept for read-only
    /// diagnostics and old tests).
    pub fn resolve_display_rect(
        &self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> DesktopRect {
        let rects = self.topology.rects_map();
        resolve_display_rect_aligned(
            &rects,
            self.topology.primary_display_id(),
            display_id,
            vdesk,
        )
    }

    /// Hands a single key event to the dedicated windowless thread to run `SendInput`.
    fn send_resolved_key(&self, key: ResolvedWinKey, pressed: bool) -> Result<(), AppError> {
        let input = win_key_action_to_input(WinKeyAction { key, pressed });
        self.worker.dispatch_inputs(vec![input])
    }

    /// Injects any UTF-8 string through `KEYEVENTF_UNICODE` (keeping surrogate pairs pressed
    /// consecutively through `plan_unicode_text_inputs`).
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        let plan = plan_unicode_text_inputs(text);
        if plan.is_empty() {
            return Ok(());
        }
        self.worker
            .dispatch_inputs(build_unicode_input_batch(&plan))
    }
}

#[path = "win_held_inputs.rs"]
pub(super) mod held;

impl InputInjector for WinSendInputInjector {
    /// The mouse verifies the device first, then posts moves and buttons in a batch; only events
    /// delivered successfully and passing the integrity check change the ledger.
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::ReleaseAllModifiers) {
            return self.release_all_modifiers();
        }
        self.run_as_owner(desktop_event_claims_ownership(event), |this| match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(resolved) = resolve_win_key(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                let result = this
                    .send_resolved_key(resolved, pressed)
                    .and_then(|()| this.uipi_probe.check_foreground());
                held::commit(&mut this.pressed_keys, resolved, pressed, result)
            }
            ReliableInputEvent::UnicodeText { text } => {
                this.send_unicode_text(text)?;
                if text.is_empty() {
                    Ok(())
                } else {
                    this.uipi_probe.check_foreground()
                }
            }
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let pressed = *state == KeyState::Pressed;
                let intent = if pressed {
                    PointerIntent::Press
                } else {
                    PointerIntent::Release {
                        held: this.pressed_mouse_buttons.contains(button),
                    }
                };
                let mut batch = Vec::with_capacity(2);
                let target_screen_pt = match this.checked_pointer(*display_id, intent) {
                    (PointerPlan::Skip, _) => return Ok(()),
                    (PointerPlan::ReleaseOnly, _) => None,
                    (PointerPlan::Target(rect), vdesk) => match pos {
                        Some(coord) => {
                            batch.push(pointer::absolute_move(rect, vdesk, coord.x, coord.y));
                            Some(map_normalized_to_screen_pixel(rect, coord.x, coord.y))
                        }
                        None if pressed && !pointer::cursor_inside(rect) => return Ok(()),
                        None => None,
                    },
                };
                let (flags, mouse_data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, mouse_data, flags));
                let result =
                    this.worker
                        .dispatch_inputs(batch)
                        .and_then(|()| match target_screen_pt {
                            Some((sx, sy)) => this.uipi_probe.check_point(sx, sy),
                            None => this.uipi_probe.check_cursor_point(),
                        });
                held::commit(&mut this.pressed_mouse_buttons, *button, pressed, result)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut batch = Vec::with_capacity(2);
                if *delta_y != 0 {
                    let amount = compute_wheel_mouse_data(*delta_y, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_WHEEL));
                }
                if *delta_x != 0 {
                    let amount = compute_wheel_mouse_data(*delta_x, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_HWHEEL));
                }
                if !batch.is_empty() {
                    this.worker.dispatch_inputs(batch)?;
                    this.uipi_probe.check_cursor_point()?;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => unreachable!(),
        })
    }

    /// Ordinary moves and drags with a held button both go through live target device verification,
    /// so the first drag within the cooldown cannot land on a replacement display.
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        self.with_owner(|this| {
            let (PointerPlan::Target(rect), vdesk) =
                this.checked_pointer(display_id, PointerIntent::Move)
            else {
                return Ok(());
            };
            this.worker
                .dispatch_inputs(vec![pointer::absolute_move(rect, vdesk, x_norm, y_norm)])?;
            let (screen_x, screen_y) = map_normalized_to_screen_pixel(rect, x_norm, y_norm);
            this.uipi_probe.check_point(screen_x, screen_y)
        })
    }

    /// Relative mouse and reliable messages share the input generation, so window handoff cannot be
    /// bypassed.
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        self.run_as_owner(dx != 0 || dy != 0, |this| {
            if dx == 0 && dy == 0 {
                return Ok(());
            }
            let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
            this.worker.dispatch_inputs(vec![input])?;
            this.uipi_probe.check_foreground()
        })
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    fn take_topology_resync_requested(&mut self) -> bool {
        self.topology.take_needs_resync()
    }

    /// The injector binds the real session identity right after creation, so all desktop
    /// connections do not share a placeholder ownership.
    fn set_input_owner_session(&mut self, session_id: SessionId, generation: u64) {
        self.owner = super::win_window_input::InputOwner::Desktop {
            session_id,
            generation,
        };
    }

    /// The snapshot is cleared only when both the batch release and the foreground check succeed,
    /// so it can still be resent on failure; without current ownership only the old local ledger is
    /// cleared, without grabbing RemoteApp input.
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        let worker = &self.worker;
        let probe = &mut self.uipi_probe;
        let result = held::release(
            &mut self.pressed_keys,
            &mut self.pressed_mouse_buttons,
            |batch| {
                worker.dispatch_inputs(batch)?;
                probe.check_foreground()
            },
        );
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }
}

/// Queries the actually mounted monitor by the top-left pixel of the cached rect. The
/// nearest-display fallback is disabled, and both the device name and the full rect are checked.
fn live_target_matches(device_name: &str, rect: DesktopRect) -> bool {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromPoint},
    };
    let point = POINT {
        x: rect.left,
        y: rect.top,
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if monitor.is_invalid() || !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool()
    {
        return false;
    }
    let live = info.monitorInfo.rcMonitor;
    live.left == rect.left
        && live.top == rect.top
        && live.right.abs_diff(live.left) == rect.width
        && live.bottom.abs_diff(live.top) == rect.height
        && info
            .szDevice
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .eq(device_name.encode_utf16())
}
