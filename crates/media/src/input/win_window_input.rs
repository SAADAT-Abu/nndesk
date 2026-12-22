//! Each connection allows only one key-holding target; the final identity check and injection run
//! on the same input thread.
//! @author kongweiguang

use super::{
    VirtualDesktopBounds,
    win_sendinput::*,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, query_virtual_desktop_bounds,
        shared_win_sendinput_worker,
    },
};
use crate::capture::win_wgc_popup::native::{bounds, hwnd};
use nndesk_application::{
    AppError, DiscoveredWindow as Window, DiscoveredWindowRect as Rect, WindowDiscoveryPort,
    WindowInstanceToken, host::standalone_app::WindowSession,
};
use nndesk_domain::SessionId;
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

/// Derives absolute coordinates back from the physical pixel center, forbidding clamping onto an
/// adjacent window on another screen.
pub fn map_point(
    rect: Rect,
    pos: NormalizedCoord,
    desktop: VirtualDesktopBounds,
) -> Option<((i32, i32), (i32, i32))> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let (left, top) = pos.to_pixel(rect.width as u32, rect.height as u32);
    let pixel = (
        rect.x.checked_add(left as i32)?,
        rect.y.checked_add(top as i32)?,
    );
    Some((pixel, absolute_from_pixel(pixel, desktop)?))
}

/// Converts already trusted physical pixels into virtual desktop absolute coordinates, reused by
/// the paired mouse release when geometry degrades.
fn absolute_from_pixel(pixel: (i32, i32), desktop: VirtualDesktopBounds) -> Option<(i32, i32)> {
    let axis = |screen: i32, origin: i32, size: u32| {
        let offset = i64::from(screen) - i64::from(origin);
        (size > 0 && size <= 65536 && (0..i64::from(size)).contains(&offset))
            .then(|| (((offset * 2 + 1) * 32768) / i64::from(size)) as i32)
    };
    Some((
        axis(pixel.0, desktop.left, desktop.width)?,
        axis(pixel.1, desktop.top, desktop.height)?,
    ))
}

/// Decides only by the final scancode, so forged HID or empty modifier bits cannot bypass the
/// system switching restrictions.
pub fn blocked_key(key: ResolvedWinKey, mods: Mods) -> bool {
    if mods.contains(Mods::META) {
        return true;
    }
    let ResolvedWinKey::Scancode { code, .. } = key else {
        return true;
    };
    matches!(code, 0x5b | 0x5c | 0x5e..=u16::MAX)
        || (mods.contains(Mods::ALT) && matches!(code, 0x0f | 0x01 | 0x3e | 0x53))
        || (mods.contains(Mods::CTRL)
            && matches!(code, 0x01 | 0x53)
            && (code == 1 || mods.contains(Mods::ALT)))
}

/// Soft reason window input was blocked, which neither stops the video stream nor destroys the
/// decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBlockReason {
    FocusLost,
    Occluded,
    IntegrityDenied,
}

/// Structured result of a single window input check/injection; distinguishes recoverable soft
/// blocks from hard barriers that must stop the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInputOutcome {
    Injected,
    Ignored,
    GeometryChanged,
    InputBlocked(InputBlockReason),
    HardPause(Pause),
}

impl WindowInputOutcome {
    /// Maps soft blocks by the wire protocol semantics (UIPI is still classed as occlusion,
    /// avoiding a false secure desktop report).
    pub fn wire_pause(self) -> Option<Pause> {
        match self {
            Self::InputBlocked(InputBlockReason::FocusLost) => Some(Pause::FocusLost),
            Self::InputBlocked(InputBlockReason::Occluded | InputBlockReason::IntegrityDenied) => {
                Some(Pause::Occluded)
            }
            Self::HardPause(reason) => Some(reason),
            Self::Injected | Self::Ignored | Self::GeometryChanged => None,
        }
    }

    /// Whether it was really written into the system input queue.
    pub const fn injected(self) -> bool {
        matches!(self, Self::Injected)
    }
}

/// Classifies the old pause enum into soft input blocks or hard video barriers.
fn outcome_from_pause(reason: Pause) -> WindowInputOutcome {
    match reason {
        Pause::FocusLost => WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost),
        Pause::Occluded => WindowInputOutcome::InputBlocked(InputBlockReason::Occluded),
        Pause::Minimized
        | Pause::UacOrSecureDesktop
        | Pause::Locked
        | Pause::BudgetSuspended
        | Pause::CaptureError => WindowInputOutcome::HardPause(reason),
    }
}

/// The release check only exempts geometry changes; window instance, desktop, permission and
/// ownership errors are still returned as-is.
fn release_validation(
    result: Result<(), WindowInputOutcome>,
    is_release: bool,
) -> Result<(), WindowInputOutcome> {
    match result {
        Err(WindowInputOutcome::GeometryChanged) if is_release => Ok(()),
        other => other,
    }
}

/// Returns whether an event may claim input ownership: passive hover, release, empty scroll and
/// forced release never grab ownership.
pub fn claims_input_ownership(event: &Event) -> bool {
    match event {
        Event::Pointer { .. } | Event::ReleaseAll => false,
        Event::Key { state, .. } | Event::Button { state, .. } => *state == KeyState::Pressed,
        Event::Text { text } => !text.is_empty(),
        Event::Wheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
    }
}

/// Converts a native handle value into a Windows HWND, used only in the system adapter layer.
fn raw_hwnd(handle: u64) -> HWND {
    HWND(handle as usize as *mut std::ffi::c_void)
}

/// System query boundary of window input; production uses Win32, while regression tests can inject
/// deterministic facts into the same call chain.
pub trait WindowInputSystem: Send + Sync {
    fn is_iconic(&self, handle: u64) -> bool;
    fn foreground_window(&self) -> u64;
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect>;
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome>;
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome>;
    fn window_root_at(&self, point: (i32, i32)) -> u64;
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds;
}

/// Default Win32 system implementation, keeping the original DWM, foreground, UIPI and hit testing
/// semantics.
pub struct Win32InputSystem;

impl WindowInputSystem for Win32InputSystem {
    /// Reads the real minimized state.
    fn is_iconic(&self, handle: u64) -> bool {
        unsafe { IsIconic(raw_hwnd(handle)) }.as_bool()
    }

    /// Reads the current real foreground window.
    fn foreground_window(&self) -> u64 {
        unsafe { GetForegroundWindow() }.0 as u64
    }

    /// Reads the latest outer frame of the verified instance.
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect> {
        bounds(token, extended_frame)
    }

    /// Runs the UIPI integrity check on the foreground.
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_foreground()
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// Runs the UIPI integrity check at the given pixel.
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_point(point.0, point.1)
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// Returns the root window at the given pixel; an empty hit returns 0, and the original window
    /// is kept when the ancestor query fails.
    fn window_root_at(&self, point: (i32, i32)) -> u64 {
        let raw = unsafe {
            WindowFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        };
        if raw.0.is_null() {
            return 0;
        }
        let root = unsafe { GetAncestor(raw, GA_ROOT) };
        if root.0.is_null() {
            raw.0 as u64
        } else {
            root.0 as u64
        }
    }

    /// Reads the real virtual desktop origin and size, shared by every coordinate mapping.
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
        query_virtual_desktop_bounds()
    }
}

#[derive(Clone)]
pub struct InputTarget {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub window: Window,
    pub owned: Vec<WindowInstanceToken>,
    pub desktop: Arc<dyn Fn() -> Result<(), Pause> + Send + Sync>,
    pub system: Arc<dyn WindowInputSystem>,
}

impl InputTarget {
    /// Only the target itself and live strongly owned transients can inherit input; modals, weak
    /// overlays and unrelated sibling windows are all refused.
    pub fn allows(&self, handle: HWND) -> bool {
        let parent = hwnd(&self.window.token);
        if handle == parent {
            return self.discovery.validate(&self.window.token);
        }
        self.owned.iter().any(|token| {
            hwnd(token) == handle && self.discovery.validate_owned(&self.window.token, token)
        })
    }

    /// Hard barriers such as the secure desktop, instance token and minimized state are verified
    /// first, so security failures take priority over geometry rescans.
    fn check_environment(&self) -> Result<(), WindowInputOutcome> {
        (self.desktop)().map_err(outcome_from_pause)?;
        let token = &self.window.token;
        if !self.discovery.validate(token) {
            return Err(WindowInputOutcome::HardPause(Pause::CaptureError));
        }
        if self.system.is_iconic(token.handle.0) {
            return Err(WindowInputOutcome::HardPause(Pause::Minimized));
        }
        Ok(())
    }

    /// Verifies that the target or its verified owned popup is still in the foreground and not
    /// blocked by UIPI, independent of the geometry cache.
    fn check_foreground(&self) -> Result<(), WindowInputOutcome> {
        if !self.allows(raw_hwnd(self.system.foreground_window())) {
            return Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            ));
        }
        self.system.check_foreground_integrity()?;
        Ok(())
    }

    /// Reads the latest DWM outer frame to decide whether the cached geometry is stale, so drag
    /// inspection only triggers a rescan without releasing held keys.
    fn geometry_changed(&self) -> bool {
        self.system.bounds(&self.window.token, true) != Some(self.window.rect)
    }

    /// Refreshes the mapped rect from the latest verified outer frame before injection; a refresh
    /// failure returns GeometryChanged to keep the held key state.
    fn refresh_geometry(&mut self) -> Result<bool, WindowInputOutcome> {
        self.check_environment()?;
        let Some(actual) = self.system.bounds(&self.window.token, true) else {
            return Err(WindowInputOutcome::GeometryChanged);
        };
        if actual == self.window.rect {
            Ok(false)
        } else {
            self.window.rect = actual;
            Ok(true)
        }
    }

    /// Keyboard/text only verifies the environment, foreground ownership and foreground UIPI, never
    /// refusing the keyboard because the window center is occluded.
    pub(super) fn check_keyboard(&self) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )
    }

    /// Positional events are hit tested at the real target pixel, accepting only the target root
    /// window and its verified child controls/owned popups.
    pub(super) fn check_positional(
        &self,
        pixel: Option<(i32, i32)>,
    ) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        let client = self.window.client_rect;
        let (left, top) = pixel.unwrap_or_else(|| {
            (
                client.x.saturating_add(client.width / 2),
                client.y.saturating_add(client.height / 2),
            )
        });
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )?;
        self.system.check_point_integrity((left, top))?;
        let root = self.system.window_root_at((left, top));
        if root == 0 {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        if !self.allows(raw_hwnd(root)) {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        Ok(())
    }

    /// Inspects held keys/drags: security failures come first, and a geometry change relative to
    /// the last mapped rect only returns a rescan without releasing input.
    fn inspect_held(
        &self,
        point: Option<(i32, i32)>,
        mapped_rect: Option<Rect>,
        keyboard_only: bool,
    ) -> Result<(), WindowInputOutcome> {
        resolve_inspection(
            self.check_environment(),
            self.check_foreground(),
            self.geometry_changed() || mapped_rect.is_some_and(|rect| rect != self.window.rect),
            keyboard_only,
            || self.check_positional(point),
        )
    }
}

/// A mismatch between the geometry and the cached outer frame is only classed as needing
/// rediscovery, never falsely reported as occlusion or a video pause.
fn classify_geometry(actual: Option<Rect>, expected: Rect) -> Result<(), WindowInputOutcome> {
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(WindowInputOutcome::GeometryChanged)
    }
}

/// The kind of target check to run.
#[derive(Clone, Copy)]
enum CheckKind {
    Keyboard,
    Positional(Option<(i32, i32)>),
}

/// Check closure on the final input thread, the same type shared by the test guard and the
/// production worker.
type WindowGuard = Box<dyn FnOnce() -> Result<(), WindowInputOutcome> + Send + 'static>;

/// The complete route and event of one window input, keeping the parameter list from growing with
/// more identity fields.
pub struct InputDispatch {
    pub target: InputTarget,
    pub slot: u16,
    pub generation: u64,
    pub input_epoch: u64,
    pub event: Event,
}

impl InputTarget {
    /// Runs the matching check for the event type and returns the actual target pixel.
    fn check_event(
        &self,
        event: &Event,
    ) -> Result<(CheckKind, Option<(i32, i32)>), WindowInputOutcome> {
        match event {
            Event::Key { .. } | Event::Text { .. } => {
                self.check_keyboard()?;
                Ok((CheckKind::Keyboard, None))
            }
            Event::Pointer { pos } | Event::Button { pos, .. } | Event::Wheel { pos, .. } => {
                let point = map_point(self.window.rect, *pos, self.system.virtual_desktop_bounds())
                    .map(|(pixel, _)| pixel);
                if point.is_none() {
                    return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
                }
                self.check_positional(point)?;
                Ok((CheckKind::Positional(point), point))
            }
            Event::ReleaseAll => Ok((CheckKind::Keyboard, None)),
        }
    }

    /// Used by the closure the final injection thread rechecks with, keeping same-kind checks
    /// consistent with the real target pixel.
    fn verify_kind(&self, kind: CheckKind) -> Result<(), WindowInputOutcome> {
        match kind {
            CheckKind::Keyboard => self.check_keyboard(),
            CheckKind::Positional(point) => self.check_positional(point),
        }
    }
}

/// Complete rebind description passed to the input ledger on a same-window geometry/DPI generation
/// change or slot rebind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInputRebind {
    /// The logical window number, which stays unchanged.
    pub window_id: u64,
    /// The stream slot before the rebind.
    pub old_slot: u16,
    /// The directory generation before the rebind.
    pub old_generation: u64,
    /// The new stream slot after the rebind.
    pub new_slot: u16,
    /// The new directory generation after the rebind.
    pub new_generation: u64,
    /// The latest native HWND handle, which must match; any identity change refuses the rebind.
    pub handle: u64,
    /// Must be the same before and after consecutive rebinds; a terminal boundary may not keep held
    /// keys through a rebind.
    pub input_epoch: u64,
}

/// The complete ledger of current held keys/drags, additionally carrying the native HWND identity
/// so a rebind across instances cannot smuggle old pressed state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldInput {
    window_id: u64,
    stream_slot: u16,
    generation: u64,
    handle: u64,
    input_epoch: u64,
    point: Option<(i32, i32)>,
    mapped_rect: Rect,
}

impl HeldInput {
    /// Returns the protocol binding triple, for matching the host against input ownership.
    fn binding(&self) -> (u64, u16, u64) {
        (self.window_id, self.stream_slot, self.generation)
    }
}

/// Returns whether an injection result requires releasing held keys immediately; geometry rescans
/// and passive ignores must not synthesize releases.
pub(super) fn outcome_requires_release(outcome: WindowInputOutcome) -> bool {
    matches!(
        outcome,
        WindowInputOutcome::InputBlocked(_) | WindowInputOutcome::HardPause(_)
    )
}

/// Combined inspection result: security/foreground failures return the release reason immediately,
/// and only a geometry change returns a rescan first without hit testing.
fn resolve_inspection(
    environment: Result<(), WindowInputOutcome>,
    foreground: Result<(), WindowInputOutcome>,
    geometry_changed: bool,
    keyboard_only: bool,
    positional: impl FnOnce() -> Result<(), WindowInputOutcome>,
) -> Result<(), WindowInputOutcome> {
    environment?;
    foreground?;
    if geometry_changed {
        return Err(WindowInputOutcome::GeometryChanged);
    }
    if keyboard_only { Ok(()) } else { positional() }
}

/// The single current foreground input ownership; at any moment only that owner may inject and hold
/// the key/mouse press ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputOwner {
    None,
    Desktop {
        session_id: SessionId,
        generation: u64,
    },
    AppWindow {
        session_id: SessionId,
        window_id: u64,
        generation: u64,
    },
}

impl InputOwner {
    /// Single-app session teardown and inspection only affect window ownership belonging to that
    /// connection, without disturbing a coexisting desktop.
    pub fn is_app_window_of(&self, session_id: SessionId) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                ..
            } if *owner == session_id
        )
    }

    /// Only matches the given window within the same session, so pausing one window cannot wrongly
    /// clear held keys of other windows in the same session.
    pub fn is_app_window_of_window(&self, session_id: SessionId, window_id: u64) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                window_id: owner_window,
                ..
            } if *owner == session_id && *owner_window == window_id
        )
    }
}

pub struct WindowInputEngine {
    worker: Arc<WinSendInputWorker>,
    keys: HashSet<ResolvedWinKey>,
    buttons: HashSet<MouseButton>,
    held: Option<HeldInput>,
    retry: bool,
    /// After a same-window rebind and before new pointer move or key events arrive, the old
    /// `mapped_rect` comparison is suppressed, avoiding an 83 Hz storm of fake geometry rescans.
    rebound_pending_pointer: bool,
}

impl Default for WindowInputEngine {
    /// The single-app window input engine binds the process-shared input thread by default, keeping
    /// the same-thread contract with desktop injection and the physical input lock.
    fn default() -> Self {
        Self::with_worker(shared_win_sendinput_worker())
    }
}

impl WindowInputEngine {
    /// Returns a reference to the bound shared input thread worker (for contract tests to check it
    /// is the same thread as desktop injection/BlockInput).
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// Explicitly binds an input thread worker, for isolated tests to verify held key release logic
    /// without triggering real system input.
    pub fn with_worker(worker: Arc<WinSendInputWorker>) -> Self {
        Self {
            worker,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            held: None,
            retry: false,
            rebound_pending_pointer: false,
        }
    }
}

/// Global serial input ownership and injection coordinator; the lock only spans a single
/// synchronous state transition/injection, never held across `.await` or a session lifetime.
pub struct InputCoordinator {
    owner: InputOwner,
    app: WindowInputEngine,
    desktop_held: Option<(InputOwner, HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    epoch: u64,
}

impl Default for InputCoordinator {
    /// Creates a separate isolated input ownership coordinator instance, for tests or isolated
    /// contexts to verify state transitions.
    fn default() -> Self {
        Self {
            owner: InputOwner::None,
            app: WindowInputEngine::with_worker(Arc::new(WinSendInputWorker::new())),
            desktop_held: None,
            epoch: 0,
        }
    }
}

static SHARED_INPUT: OnceLock<Mutex<InputCoordinator>> = OnceLock::new();

/// Takes the global input ownership coordinator lock, which only covers a single synchronous state
/// transition or injection, never crossing async boundaries.
fn coordinator() -> MutexGuard<'static, InputCoordinator> {
    SHARED_INPUT
        .get_or_init(|| {
            Mutex::new(InputCoordinator {
                owner: InputOwner::None,
                app: WindowInputEngine::default(),
                desktop_held: None,
                epoch: 0,
            })
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Allocates a unique session ownership for the desktop injector; multiple desktop connections in
/// the same process never impersonate each other.
pub(super) fn desktop_input_owner() -> InputOwner {
    InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    }
}

impl InputCoordinator {
    /// Before switching ownership it fully releases the previous owner's held keys/buttons; on
    /// failure it keeps the original ownership and blocks new injection, preventing leftover keys
    /// from getting stuck across sessions.
    fn transition_locked(&mut self, next: &InputOwner) -> Result<bool, AppError> {
        self.transition_with(
            next,
            |app| app.release_all_modifiers(),
            |app, keys, buttons| app.release_snapshot(keys, buttons),
        )
    }

    /// Ownership switch core with injectable release operations, for regression tests to verify
    /// failure retention and release order without touching real system input.
    fn transition_with(
        &mut self,
        next: &InputOwner,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if self.owner == *next {
            return Ok(false);
        }
        match &self.owner {
            InputOwner::None => {}
            InputOwner::AppWindow { .. } => release_app(&mut self.app)?,
            InputOwner::Desktop { .. } => {
                if let Some((held_owner, mut keys, mut buttons)) = self.desktop_held.take()
                    && held_owner == self.owner
                    && let Err(error) = release_desktop(&mut self.app, &mut keys, &mut buttons)
                {
                    self.desktop_held = Some((held_owner, keys, buttons));
                    return Err(error);
                }
            }
        }
        self.owner = next.clone();
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// Ownership decision and injection core for app window events (with injectable release and
    /// injection closures, for regression tests to reproduce late events).
    ///
    /// The decision order is the root-cause fix: first whether the event may take over (release
    /// kinds never may), then whether the target passes the foreground precheck,
    /// and only last evicting the existing ownership.
    fn dispatch_app_event_with(
        &mut self,
        owner: &InputOwner,
        event: &Event,
        eligible: bool,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
        inject: impl FnOnce(&mut WindowInputEngine) -> WindowInputOutcome,
    ) -> WindowInputOutcome {
        if self.owner != *owner {
            if *event == Event::ReleaseAll || !eligible {
                return WindowInputOutcome::Ignored;
            }
            if self
                .transition_with(owner, &mut release_app, &mut release_desktop)
                .is_err()
            {
                return WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied);
            }
        }
        inject(&mut self.app)
    }

    /// Only releases the current ownership belonging to the given app session; the injectable
    /// release operation makes it easy for tests to confirm desktop ownership is unaffected.
    fn release_app_session_with(
        &mut self,
        session_id: SessionId,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of(session_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// Only releases the current ownership belonging to the given app session and window; sibling
    /// windows of the same session and desktop held keys are unaffected.
    fn release_app_window_with(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of_window(session_id, window_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// Returns the held key binding triple currently belonging to that app session, for
    /// multi-window isolation and rebind verification.
    pub fn held_window_input(&self, session_id: SessionId) -> Option<(u64, u16, u64)> {
        self.owner
            .is_app_window_of(session_id)
            .then(|| self.app.held_target())
            .flatten()
    }

    /// Returns a reference to the currently active input ownership, for multi-window and
    /// cross-session isolation tests to check.
    pub fn owner(&self) -> &InputOwner {
        &self.owner
    }

    /// Isolated context injection entry: runs the full production route checks and ledger updates,
    /// replacing only the final system batch injection with a callback.
    pub fn inject_app_with_sink(
        &mut self,
        owner: InputOwner,
        session: &WindowSession,
        dispatch: InputDispatch,
        dispatch_batch: impl FnMut(usize) -> Result<(), WindowInputOutcome>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        if self.owner != owner
            && let Err(outcome) =
                precheck_takeover_target(session, &target, slot, generation, &event)
        {
            return outcome;
        }
        let inject_event = event.clone();
        let dispatch_cell = std::cell::RefCell::new(dispatch_batch);
        self.dispatch_app_event_with(
            &owner,
            &event,
            true,
            |app| {
                app.release_with(|_, batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app, keys, buttons| {
                app.release_snapshot_with(keys, buttons, |batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app| {
                app.inject_with_hooks(
                    session,
                    InputDispatch {
                        target,
                        slot,
                        generation,
                        input_epoch,
                        event: inject_event,
                    },
                    |batch, verify| {
                        verify()?;
                        (dispatch_cell.borrow_mut())(batch.len())
                    },
                    |_, batch| {
                        (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                    },
                )
            },
        )
    }

    /// Isolated context targeted release of held keys by `(session_id, window_id)`, with the
    /// callback returning the number of `INPUT` entries actually released.
    pub fn release_app_window_with_sink(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_window_with(session_id, window_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// Isolated context session-level release of held keys by `session_id`, for lock screen/secure
    /// desktop and session close checks.
    pub fn release_app_session_with_sink(
        &mut self,
        session_id: SessionId,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_session_with(session_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// When the same native window rebinds due to a size/DPI generation or slot rebind, the held
    /// key ledger is rebound within the ownership without triggering any synthetic release.
    pub fn rebind_app_window(&mut self, session_id: SessionId, rebind: WindowInputRebind) -> bool {
        let InputOwner::AppWindow {
            session_id: owner_session,
            window_id: owner_window,
            generation: owner_generation,
        } = &mut self.owner
        else {
            return false;
        };
        if *owner_session != session_id
            || *owner_window != rebind.window_id
            || *owner_generation != rebind.old_generation
        {
            return false;
        }
        if !self.app.rebind_binding(rebind) {
            return false;
        }
        *owner_generation = rebind.new_generation;
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// Syncs the desktop held key snapshot only while the current ownership is still the caller,
    /// for release at the next switch.
    fn sync_desktop_held(
        &mut self,
        owner: &InputOwner,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        if self.owner != *owner {
            return;
        }
        if keys.is_empty() && buttons.is_empty() {
            self.desktop_held = None;
        } else {
            self.desktop_held = Some((owner.clone(), keys.clone(), buttons.clone()));
        }
    }
}

/// Desktop injection guard: ensures current ownership on entry and returns whether the local stale
/// ledger needs cleaning.
pub(super) struct DesktopInputGuard {
    inner: MutexGuard<'static, InputCoordinator>,
    reset: bool,
}

impl DesktopInputGuard {
    /// When another ownership has stepped in and released the old held keys, the injector must
    /// clear its local stale pressed set before handling new events.
    pub(super) fn reset_local(&self) -> bool {
        self.reset
    }

    /// Commits the current held key snapshot after a single synchronous injection, for release on
    /// an ownership switch.
    pub(super) fn sync_held(
        &mut self,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        let owner = self.inner.owner.clone();
        self.inner.sync_desktop_held(&owner, keys, buttons);
    }
}

/// The desktop injection operation enters current ownership; on release failure it refuses
/// injection and keeps the original ownership to wait for a retry.
pub(super) fn enter_desktop_input(owner: &InputOwner) -> Result<DesktopInputGuard, AppError> {
    let mut inner = coordinator();
    let reset = inner.transition_locked(owner)?;
    Ok(DesktopInputGuard { inner, reset })
}

/// Takes the release guard only when the caller is already the current owner, so disconnecting a
/// non-foreground desktop cannot grab RemoteApp input.
pub(super) fn enter_desktop_input_if_owner(owner: &InputOwner) -> Option<DesktopInputGuard> {
    let inner = coordinator();
    (inner.owner == *owner).then_some(DesktopInputGuard {
        inner,
        reset: false,
    })
}

/// When the desktop injector is destroyed it only releases the ownership it holds, never affecting
/// a RemoteApp ownership in use.
pub(super) fn release_desktop_input(
    owner: &InputOwner,
    keys: &HashSet<ResolvedWinKey>,
    buttons: &HashSet<MouseButton>,
) {
    let mut inner = coordinator();
    if inner.owner != *owner {
        return;
    }
    if !keys.is_empty() || !buttons.is_empty() {
        let mut keys = keys.clone();
        let mut buttons = buttons.clone();
        if let Err(error) = inner.app.release_snapshot(&mut keys, &mut buttons) {
            tracing::warn!(%error, "释放桌面持键失败，保留归属等待下次交接重试");
            inner.desktop_held = Some((owner.clone(), keys, buttons));
            return;
        }
    }
    inner.desktop_held = None;
    inner.owner = InputOwner::None;
    inner.epoch = inner.epoch.wrapping_add(1);
}

/// Before taking over across ownerships, the target is prechecked by binding, takeover event
/// semantics and live geometry, so an old outer frame after a move cannot falsely report
/// `GeometryChanged` during the precheck,
/// while keeping the unrewritten original `target` for the later exact `session.bound` binding
/// check.
fn precheck_takeover_target(
    session: &WindowSession,
    target: &InputTarget,
    slot: u16,
    generation: u64,
    event: &Event,
) -> Result<(), WindowInputOutcome> {
    let window_id = target.window.window_id;
    if session.bound(window_id, slot, generation) != Some(&target.window) {
        return Err(WindowInputOutcome::Ignored);
    }
    if !claims_input_ownership(event) {
        return Err(WindowInputOutcome::Ignored);
    }
    let mut refreshed = target.clone();
    refreshed.refresh_geometry()?;
    refreshed.check_event(event)?;
    Ok(())
}

/// App window input enters ownership atomically by the current event's window; a late release must
/// never grab the current foreground ownership.
///
/// Design constraint (root cause): the early implementation called `transition_locked` before
/// checking the event semantics and the target's foreground state,
/// so a late `ReleaseAll` / key up / mouse up arriving after an old RemoteApp session lost focus
/// would make it the
/// input owner again and release the Ctrl the current desktop session was holding, degrading a
/// later `Ctrl+V` into a plain `V`. Here "taking ownership"
/// and "handling the event" are fully separated.
pub fn inject_window_input(
    owner: InputOwner,
    session: &WindowSession,
    target: InputTarget,
    slot: u16,
    generation: u64,
    input_epoch: u64,
    event: Event,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if inner.owner != owner
        && let Err(outcome) = precheck_takeover_target(session, &target, slot, generation, &event)
    {
        return outcome;
    }
    let inject_event = event.clone();
    inner.dispatch_app_event_with(
        &owner,
        &event,
        true,
        |app| app.release_all_modifiers(),
        |app, keys, buttons| app.release_snapshot(keys, buttons),
        |app| app.inject(session, target, slot, generation, input_epoch, inject_event),
    )
}

/// Inspects held keys only when the current ownership belongs to that single-app session; it does
/// not disturb the remote desktop during desktop control.
pub fn inspect_window_input(
    session_id: SessionId,
    target: Option<&InputTarget>,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if !inner.owner.is_app_window_of(session_id) {
        return WindowInputOutcome::Ignored;
    }
    inner.app.inspect(target)
}

/// Converts worker barrier errors back into ordinary AppErrors, keeping the release retry path
/// compatible.
fn outcome_to_app_error(outcome: WindowInputOutcome) -> AppError {
    match outcome {
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied) => {
            AppError::PermissionDenied(
                "Window input was blocked by system integrity isolation".into(),
            )
        }
        other => AppError::Media(format!("Window input did not finish: {other:?}")),
    }
}

/// A release failure is only escalated to a hard barrier when the old ownership cannot be returned,
/// never falsely reporting the secure desktop.
fn release_error_outcome(error: AppError) -> WindowInputOutcome {
    match error {
        AppError::PermissionDenied(_) => {
            WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
        }
        _ => WindowInputOutcome::HardPause(Pause::CaptureError),
    }
}

/// Rebinds the held key binding on a same-window geometry/DPI generation change or slot rebind; an
/// HWND identity change or non-current ownership returns no, letting the host release.
pub fn rebind_window_input(session_id: SessionId, rebind: WindowInputRebind) -> bool {
    let mut inner = coordinator();
    inner.rebind_app_window(session_id, rebind)
}

/// Returns the held key binding triple currently belonging to that single-app session; held keys of
/// other ownerships never leak to this session.
pub fn held_window_input(session_id: SessionId) -> Option<(u64, u16, u64)> {
    let inner = coordinator();
    inner
        .owner
        .is_app_window_of(session_id)
        .then(|| inner.app.held_target())
        .flatten()
}

/// Closing a single app only revokes and releases its own held key ownership; if the desktop
/// currently holds it, it stays untouched.
pub fn release_window_input(session_id: SessionId) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_session_with(session_id, |app| app.release_all_modifiers())
    {
        tracing::error!(%error, %session_id, "窗口持键释放失败，保留归属等待下次切换重试");
    }
}

/// When a single window pauses or an old protocol generation change fails,
/// `(session_id, window_id)` is checked atomically before releasing only that window's held keys,
/// never wrongly clearing held keys of other active windows in the same session or a coexisting
/// desktop.
pub fn release_window_input_for_window(session_id: SessionId, window_id: u64) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_window_with(session_id, window_id, |app| app.release_all_modifiers())
    {
        tracing::error!(
            %error,
            %session_id,
            window_id,
            "单窗口持键释放失败，保留归属等待下次切换重试"
        );
    }
}

impl WindowInputEngine {
    /// Releases the old ownership's held keys from a separate snapshot batch, still retryable
    /// idempotently after a partial delivery.
    fn release_snapshot(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
    ) -> Result<(), AppError> {
        let worker = self.worker.clone();
        self.release_snapshot_with(keys, buttons, |batch| worker.dispatch_inputs(batch))
    }

    /// Snapshot release core with an injectable send closure, sharing the same retry logic between
    /// the coordinator and isolated tests.
    fn release_snapshot_with(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
        mut send: impl FnMut(Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if keys.is_empty() && buttons.is_empty() {
            return Ok(());
        }
        for attempt in 1..=3 {
            match held::release(keys, buttons, &mut send) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error, "重试释放交接前输入"),
            }
        }
        unreachable!()
    }
    /// When the same native window changes generation/slot only the internal ledger is rebound; an
    /// old protocol zero epoch (`input_epoch == 0`),
    /// an HWND identity change or a mismatched old binding all refuse the rebind, so release
    /// packets that cannot be routed do not leave keys stuck on the remote forever.
    pub fn rebind_binding(&mut self, rebind: WindowInputRebind) -> bool {
        let Some(held) = self.held.as_mut() else {
            return false;
        };
        if rebind.input_epoch == 0
            || held.input_epoch == 0
            || held.window_id != rebind.window_id
            || held.stream_slot != rebind.old_slot
            || held.generation != rebind.old_generation
            || held.handle != rebind.handle
            || held.input_epoch != rebind.input_epoch
        {
            return false;
        }
        held.stream_slot = rebind.new_slot;
        held.generation = rebind.new_generation;
        self.rebound_pending_pointer = true;
        true
    }

    /// Even without further input, drags and long presses must be inspected for focus loss.
    pub fn held_target(&self) -> Option<(u64, u16, u64)> {
        self.held.map(|held| held.binding())
    }

    /// Verifies the binding first, then checks the desktop and occlusion; geometry changes only
    /// keep held keys pending a rescan, while security failures release immediately.
    pub fn inspect(&mut self, target: Option<&InputTarget>) -> WindowInputOutcome {
        let Some(held) = self.held else {
            return WindowInputOutcome::Ignored;
        };
        let status = match target {
            None => Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            )),
            Some(target) => target.inspect_held(
                held.point,
                (!self.buttons.is_empty() && !self.rebound_pending_pointer)
                    .then_some(held.mapped_rect),
                self.buttons.is_empty(),
            ),
        };
        if status == Err(WindowInputOutcome::GeometryChanged) {
            return WindowInputOutcome::GeometryChanged;
        }
        if status.is_ok() && !self.retry {
            return WindowInputOutcome::Ignored;
        }
        let released = self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        });
        match (status, released) {
            (Ok(()), Ok(())) => WindowInputOutcome::Ignored,
            (Ok(()), Err(error)) => release_error_outcome(error),
            (Err(outcome), Ok(())) => outcome,
            (Err(outcome), Err(error)) => {
                if matches!(outcome, WindowInputOutcome::HardPause(_)) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// On failure the original set is kept and further injection locked, with a limited retry count
    /// so shutdown cannot hang.
    pub fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        })
    }

    /// Lets tests replace system calls, with production and regression sharing the same atomic held
    /// key bookkeeping.
    fn release_with(
        &mut self,
        mut send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if self.keys.is_empty() && self.buttons.is_empty() {
            self.held = None;
            self.retry = false;
            self.rebound_pending_pointer = false;
            return Ok(());
        }
        self.retry = true;
        for attempt in 1..=3 {
            match held::release(&mut self.keys, &mut self.buttons, |batch| {
                send(&self.worker, batch)
            }) {
                Ok(()) => {
                    self.retry = false;
                    self.held = None;
                    self.rebound_pending_pointer = false;
                    return Ok(());
                }
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error,"重试释放窗口输入"),
            }
        }
        unreachable!()
    }

    /// Deterministic compensation after the worker finally fails; failure keeps the pending release
    /// ledger, and only success clears it and reports release completion.
    fn compensate_release_with(
        &mut self,
        outcome: WindowInputOutcome,
        send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        match self.release_with(send) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(error) => {
                tracing::warn!(%error, "窗口释放补偿失败，保留账本等待确定性重试");
                if outcome_requires_release(outcome) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// A binding mismatch is dropped directly, so an old event cannot release a new window's held
    /// keys.
    ///
    /// Only an exact binding or a consecutive alias with the same input_epoch can release; old
    /// events across connections, pauses and revocations are all refused.
    pub fn inject(
        &mut self,
        session: &WindowSession,
        target: InputTarget,
        slot: u16,
        generation: u64,
        input_epoch: u64,
        event: Event,
    ) -> WindowInputOutcome {
        let worker = self.worker.clone();
        let release_worker = self.worker.clone();
        self.inject_with_hooks(
            session,
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            move |batch, guard| worker.guarded(batch, guard),
            move |_, batch| {
                release_worker
                    .guarded(batch, || Ok(()))
                    .map_err(outcome_to_app_error)
            },
        )
    }

    /// Shares the injection check and ledger core, letting isolated tests replace the final
    /// `SendInput` dispatch and release compensation.
    fn inject_with_hooks(
        &mut self,
        session: &WindowSession,
        dispatch: InputDispatch,
        guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        mut compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let exact_bound = session.bound(id, slot, generation) == Some(&target.window);
        let release_route = (is_release && input_epoch != 0)
            .then(|| session.resolve_input_route(id, slot, generation, input_epoch, &target.window))
            .flatten();
        let epoch_valid = input_epoch == 0 || session.input_epoch(id) == Some(input_epoch);
        if !epoch_valid || (!exact_bound && release_route.is_none()) {
            return WindowInputOutcome::Ignored;
        }
        if is_release
            && self.held.is_some_and(|held| {
                held.window_id != id || held.handle != handle || held.input_epoch != input_epoch
            })
        {
            return WindowInputOutcome::Ignored;
        }
        let (slot, generation, input_epoch) = release_route
            .map_or((slot, generation, input_epoch), |route| {
                (route.stream_slot, route.generation, route.input_epoch)
            });
        // A legal consecutive rebind only rewrites the ledger binding, and paired key releases
        // still go through the dedicated release path instead of release-all.
        if is_release
            && let Some(held) = &mut self.held
            && held.window_id == id
            && held.handle == handle
            && held.input_epoch == input_epoch
        {
            held.stream_slot = slot;
            held.generation = generation;
        }
        if event == Event::ReleaseAll {
            // ReleaseAll does not read geometry, but still runs the instance, desktop, permission
            // and ownership checks, and guarantees the ledger is zeroed.
            let validation = target
                .check_environment()
                .and_then(|()| target.check_foreground());
            return match (
                validation,
                self.release_with(|worker, batch| compensate(worker, batch)),
            ) {
                (Ok(()), Ok(())) => WindowInputOutcome::Injected,
                (Err(outcome), Ok(())) => outcome,
                (_, Err(error)) => release_error_outcome(error),
            };
        }
        let held_epoch_changed = self
            .held
            .is_some_and(|held| held.input_epoch != input_epoch);
        if self.retry
            || held_epoch_changed
            || self
                .held_target()
                .is_some_and(|old| old != (id, slot, generation))
        {
            if let Err(error) = self.release_with(|worker, batch| compensate(worker, batch)) {
                return release_error_outcome(error);
            }
            if is_release && self.keys.is_empty() && self.buttons.is_empty() {
                return WindowInputOutcome::Injected;
            }
        }
        let outcome = self.send_with_hooks(
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            guard,
            |worker, batch| compensate(worker, batch),
        );
        if outcome_requires_release(outcome)
            && let Err(error) = self.release_with(|worker, batch| compensate(worker, batch))
        {
            tracing::warn!(%error, "窗口输入受阻后释放持键失败");
        }
        outcome
    }

    /// Mouse release prefers the latest outer frame; when geometry is untrustworthy it falls back
    /// to the held key ledger point, never refusing just because it just changed.
    fn mapped_release_point(
        &self,
        target: &InputTarget,
        pos: NormalizedCoord,
        geometry_degraded: bool,
    ) -> Option<((i32, i32), (i32, i32))> {
        let desktop = target.system.virtual_desktop_bounds();
        if geometry_degraded && let Some(held) = self.held {
            if let Some(point) = held.point {
                return absolute_from_pixel(point, desktop).map(|absolute| (point, absolute));
            }
            return map_point(held.mapped_rect, pos, desktop);
        }
        map_point(target.window.rect, pos, desktop)
    }

    /// The same injection body allows replacing the system guard and compensation send, and the
    /// production wrapper changes no check order.
    fn send_with_hooks(
        &mut self,
        dispatch: InputDispatch,
        mut guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            mut target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        // P0-01: release events are not dropped when refresh_geometry fails during a geometry
        // change.
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let mut geometry_degraded = false;
        match target.refresh_geometry() {
            Ok(_) => {}
            Err(WindowInputOutcome::GeometryChanged) if is_release => {
                geometry_degraded = true;
                // Geometry refresh failed but the event is a release: the keyboard is let through
                // directly, and the mouse uses the held key ledger's degraded position.
                if matches!(event, Event::Button { .. }) {
                    if let Some(held) = self.held {
                        target.window.rect = held.mapped_rect;
                    } else {
                        // A mouse release without a held key record needs no handling anyway.
                        return WindowInputOutcome::Ignored;
                    }
                }
            }
            Err(outcome) => return outcome,
        }
        let mut batch = Vec::new();
        let mut point = None;
        let kind;
        let mut key_change = None;
        let mut button_change = None;

        match &event {
            Event::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            } => {
                let Some(key) = resolve_win_key(*scancode, *hid_usage) else {
                    return WindowInputOutcome::Ignored;
                };
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.keys.contains(&key) {
                    return WindowInputOutcome::Ignored;
                }
                let mut modifiers = *modifiers;
                for (code, flag, vk) in [
                    (0x38, Mods::ALT, VK_MENU),
                    (0x1d, Mods::CTRL, VK_CONTROL),
                    (0x5b, Mods::META, VK_LWIN),
                    (0x5c, Mods::META, VK_RWIN),
                ] {
                    if self.keys.iter().any(
                        |held| matches!(held,ResolvedWinKey::Scancode{code:scan,..} if *scan==code),
                    ) || unsafe { GetAsyncKeyState(vk.0 as i32) } < 0
                    {
                        modifiers = modifiers.with(flag);
                    }
                }
                if pressed && blocked_key(key, modifiers) {
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = release_validation(target.check_keyboard(), is_release) {
                    return outcome;
                }
                batch.push(win_key_action_to_input(WinKeyAction { key, pressed }));
                key_change = Some((key, pressed));
                kind = CheckKind::Keyboard;
            }
            Event::Text { text } => {
                if text.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = target.check_keyboard() {
                    return outcome;
                }
                batch = build_unicode_input_batch(&plan_unicode_text_inputs(text));
                if batch.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                kind = CheckKind::Keyboard;
            }
            Event::Pointer { pos } => {
                let passive_pointer = self.buttons.is_empty();
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
                    return if passive_pointer {
                        WindowInputOutcome::Ignored
                    } else {
                        WindowInputOutcome::InputBlocked(InputBlockReason::Occluded)
                    };
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return if passive_pointer {
                        match outcome {
                            WindowInputOutcome::InputBlocked(_) => WindowInputOutcome::Ignored,
                            other => other,
                        }
                    } else {
                        outcome
                    };
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Button { pos, button, state } => {
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.buttons.contains(button) {
                    return WindowInputOutcome::Ignored;
                }
                let mapped = if is_release {
                    self.mapped_release_point(&target, *pos, geometry_degraded)
                } else {
                    map_point(
                        target.window.rect,
                        *pos,
                        target.system.virtual_desktop_bounds(),
                    )
                };
                let Some((mut pixel, (mut left, mut top))) = mapped else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                match target.check_positional(Some(pixel)) {
                    Err(WindowInputOutcome::GeometryChanged) if is_release => {
                        let Some((fallback_pixel, (fallback_left, fallback_top))) =
                            self.mapped_release_point(&target, *pos, true)
                        else {
                            return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                        };
                        pixel = fallback_pixel;
                        left = fallback_left;
                        top = fallback_top;
                    }
                    other => {
                        if let Err(outcome) = release_validation(other, is_release) {
                            return outcome;
                        }
                    }
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                let (flags, data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, data, flags));
                button_change = Some((*button, pressed));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Wheel {
                pos,
                delta_x,
                delta_y,
                high_resolution,
            } => {
                if *delta_x == 0 && *delta_y == 0 {
                    return WindowInputOutcome::Ignored;
                }
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return outcome;
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                for (delta, flags) in [
                    (*delta_x, MOUSEEVENTF_HWHEEL),
                    (*delta_y, MOUSEEVENTF_WHEEL),
                ] {
                    if delta != 0 {
                        batch.push(build_mouse_input(
                            0,
                            0,
                            compute_wheel_mouse_data(delta, *high_resolution) as u32,
                            flags,
                        ));
                    }
                }
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::ReleaseAll => unreachable!("ReleaseAll 已在 inject 中处理"),
        }

        let mapped_rect = target.window.rect;
        let guard_target = target;
        let outcome = match guard(
            batch,
            Box::new(move || release_validation(guard_target.verify_kind(kind), is_release)),
        ) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(outcome) => outcome,
        };
        if outcome != WindowInputOutcome::Injected {
            return if is_release {
                self.compensate_release_with(outcome, compensate)
            } else {
                outcome
            };
        }
        if let Some((key, pressed)) = key_change
            && let Err(error) = held::commit(&mut self.keys, key, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口按键记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        if let Some((button, pressed)) = button_change
            && let Err(error) = held::commit(&mut self.buttons, button, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口鼠标记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        let drag = if self.buttons.is_empty() {
            None
        } else {
            point.or(self.held.and_then(|old| old.point))
        };
        self.rebound_pending_pointer = false;
        self.held = (!self.keys.is_empty() || !self.buttons.is_empty()).then_some(HeldInput {
            window_id: id,
            stream_slot: slot,
            generation,
            handle,
            input_epoch,
            point: drag,
            mapped_rect,
        });
        WindowInputOutcome::Injected
    }
}

#[cfg(test)]
#[path = "../../tests/unit/window_input_release.rs"]
mod tests;
