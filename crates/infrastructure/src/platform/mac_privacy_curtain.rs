//! Safe wrapper of the macOS two-phase zero-leak privacy curtain (excluding the `CGWindowID` first,
//! then setting `alpha = 1`), physical cursor hiding through `SetsCursorInBackground`,
//! the `Ctrl+Option+P` local emergency exit and real screen-off with an all-black Gamma through
//! `CGSetDisplayTransferByTable`.
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;
pub use crate::platform::privacy_lifecycle::{
    DisplayCoverageBounds, LayoutSyncFailureAction, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
    MacLayoutResyncStateMachine, current_screens_covered_by, decide_layout_sync_failure_action,
};
#[cfg(target_os = "macos")]
use crate::platform::{
    mac_virtual_display::MAC_VIRTUAL_DISPLAY_VENDOR_ID,
    privacy_curtain_artwork::{BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG},
    state_watchdog::{
        WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        is_global_state_watchdog_armed,
    },
};

/// Carbon/CGEvent virtual keycode of the physical keyboard `P` key on macOS (`kVK_ANSI_P`).
pub const MAC_VK_ANSI_P: i64 = 0x23;

/// Dedicated cancel code of the bridge layer when the cancel check before the AppKit main thread
/// reveal returns false (with no OS side effects).
pub const MAC_PRIVACY_REVEAL_CANCELLED: i32 = -5;

/// macOS privacy curtain window exclusion synchronizer: receives the slice of transparent window
/// `CGWindowID`s created in phase one, returning `Ok(())` once the `SCContentFilter` update takes
/// effect.
pub type MacWindowExclusionSyncFn =
    Arc<dyn Fn(&[u32]) -> Result<(), InfraError> + Send + Sync + 'static>;

/// Callback type of the macOS physical keyboard `Ctrl+Option+P` emergency exit.
pub type MacPrivacyEmergencyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// Layout change notification callback when macOS screen plug/rearrange rebuilds the transparent
/// privacy windows (carrying layout_epoch and the union of new generation transparent window IDs).
pub type MacPrivacyLayoutChangedCallback = Arc<dyn Fn(u64, Vec<u32>) + Send + Sync + 'static>;

/// macOS screen topology rollback decision result: tells apart a safe fallback to old windows, the
/// override guard keeping the full-screen curtain, and an expired generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutRollbackOutcome {
    RolledBackToPrevious,
    PreservedFullCoverage,
    StaleEpoch,
}

/// Snapshot of the simulated macOS privacy curtain layout and reveal state observed by
/// deterministic cross-platform tests.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SimulatedMacLayoutSnapshot {
    pub active_displays: Vec<DisplayCoverageBounds>,
    pub active_window_ids: Vec<u32>,
    pub retiring_displays: Vec<DisplayCoverageBounds>,
    pub retiring_window_ids: Vec<u32>,
    pub curtain_revealed: bool,
    pub rollback_shrunk_blocked_count: u64,
    pub rollback_performed_count: u64,
}

static MAC_ACTIVE_PRIVACY_MODE: AtomicU8 = AtomicU8::new(0);
static MAC_LAYOUT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Simulated layout generation switch injected by tests: even on macOS it uses an advanceable
/// non-zero simulated generation,
/// so hot plug regression tests are not wrongly dropped when native AppKit has not entered the
/// event loop and epoch==0.
static MAC_SIMULATED_LAYOUT_EPOCH: AtomicBool = AtomicBool::new(false);
static MAC_EMERGENCY_CB: OnceLock<Mutex<Option<MacPrivacyEmergencyExitCallback>>> = OnceLock::new();
static MAC_LAYOUT_CB: OnceLock<Mutex<Option<MacPrivacyLayoutChangedCallback>>> = OnceLock::new();
static MAC_BOUND_MODE_SLOTS: OnceLock<Mutex<Vec<BoundMacPrivacyState>>> = OnceLock::new();
static MAC_SIMULATED_LAYOUT: OnceLock<Mutex<SimulatedMacLayoutSnapshot>> = OnceLock::new();

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_privacy_is_supported() -> bool;
    fn nndesk_mac_privacy_set_callbacks(
        on_hotkey: Option<unsafe extern "C" fn(i32)>,
        on_layout: Option<unsafe extern "C" fn(u64, *const u32, usize)>,
        on_gamma_downgraded: Option<unsafe extern "C" fn()>,
    );
    fn nndesk_mac_privacy_prepare_hidden(
        show_notice: bool,
        our_virtual_vendor: u32,
        artwork_bytes: *const u8,
        artwork_len: usize,
        brand_bytes: *const u8,
        brand_len: usize,
        out_window_ids: *mut u32,
        max_window_ids: usize,
        out_count: *mut usize,
        out_layout_epoch: *mut u64,
    ) -> i32;
    fn nndesk_mac_privacy_reveal(
        layout_epoch: u64,
        hide_cursor: bool,
        enable_black_gamma: bool,
        should_proceed: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
        context: *mut c_void,
        out_gamma_dark: *mut bool,
        out_cursor_hidden: *mut bool,
    ) -> i32;
    fn nndesk_mac_privacy_hide_checked() -> i32;
    fn nndesk_mac_restore_gamma_and_cursor();
    fn nndesk_mac_privacy_commit_layout(layout_epoch: u64) -> i32;
    fn nndesk_mac_privacy_rollback_layout_guarded(layout_epoch: u64) -> i32;
    fn nndesk_mac_privacy_current_window_ids(
        out_window_ids: *mut u32,
        max_window_ids: usize,
    ) -> usize;
    fn nndesk_mac_privacy_layout_epoch() -> u64;
}

/// Encodes `PrivacyScreenMode` into an atomic byte label.
const fn encode_mac_mode(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// Reads the macOS active privacy mode currently recorded in the global atomic.
pub fn current_mac_privacy_mode() -> PrivacyScreenMode {
    match MAC_ACTIVE_PRIVACY_MODE.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// Updates the global atomic privacy mode label (for `MacPowerControl` and the emergency exit
/// callback to sync state).
pub(crate) fn set_global_mac_privacy_mode_tag(mode: PrivacyScreenMode) {
    MAC_ACTIVE_PRIVACY_MODE.store(encode_mac_mode(mode), Ordering::Release);
}

/// Weak reference to the shared runtime state bound to a `MacPowerControl` instance: on a hotkey
/// emergency exit it revokes the mode, lifecycle and real resource markers in sync and wakes the
/// retry thread.
/// macOS topology exclusion retry cancel interface: used to cancel the backoff state immediately
/// and wake the background thread on a `Ctrl+Option+P` physical emergency exit.
pub(crate) trait MacLayoutResyncCanceller: Send + Sync {
    fn cancel_resync(&self);
}

struct BoundMacPrivacyState {
    mode: Weak<Mutex<PrivacyScreenMode>>,
    lifecycle: Weak<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: Weak<std::sync::atomic::AtomicBool>,
    cursor_hidden: Weak<std::sync::atomic::AtomicBool>,
    resync_canceller: Weak<dyn MacLayoutResyncCanceller>,
}

/// Registers a weak reference to a `MacPowerControl` instance's shared state in the `Ctrl+Option+P`
/// auto reset list, deduplicating by the `mode` weak pointer to avoid repeated triggers.
pub(crate) fn bind_mac_power_mode_slot(
    slot: &Arc<Mutex<PrivacyScreenMode>>,
    lifecycle: &Arc<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: &Arc<std::sync::atomic::AtomicBool>,
    cursor_hidden: &Arc<std::sync::atomic::AtomicBool>,
    resync_canceller: &Arc<dyn MacLayoutResyncCanceller>,
) {
    let list = MAC_BOUND_MODE_SLOTS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        let mode_weak = Arc::downgrade(slot);
        guard.retain(|b| b.mode.strong_count() > 0);
        if guard.iter().any(|b| Weak::ptr_eq(&b.mode, &mode_weak)) {
            return;
        }
        guard.push(BoundMacPrivacyState {
            mode: mode_weak,
            lifecycle: Arc::downgrade(lifecycle),
            gamma_dark: Arc::downgrade(gamma_dark),
            cursor_hidden: Arc::downgrade(cursor_hidden),
            resync_canceller: Arc::downgrade(resync_canceller),
        });
    }
}

/// Handles the physical keyboard `Ctrl+Option+P` emergency exit state reset: clears the global
/// atomic state, revokes the lifecycle of every bound `MacPowerControl` in sync and fires the upper
/// layer callback.
pub fn handle_mac_emergency_hotkey_reset() {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(0);
}

/// Passes through the real result of the Objective-C native cleanup: on failure it keeps the cursor
/// restore responsibility and the watchdog, never falsely reporting the emergency exit as
/// successful.
pub fn handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status: i32) {
    let cleanup_ok = cleanup_status == 0;
    MAC_ACTIVE_PRIVACY_MODE.store(0, Ordering::Release);
    #[cfg(target_os = "macos")]
    {
        if cleanup_ok {
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        } else {
            let _ = arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        }
    }
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Ok(mut mode_guard) = mode_arc.lock() {
                *mode_guard = PrivacyScreenMode::Off;
            }
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            if cleanup_ok
                && let Some(cursor) = bound.cursor_hidden.upgrade()
            {
                cursor.store(false, Ordering::Release);
            }
            if let Some(lifecycle) = bound.lifecycle.upgrade()
                && let Ok(mut lc) = lifecycle.lock()
            {
                let now = std::time::Instant::now();
                lc.force_target_off("macOS physical ⌃⌥P emergency exit from privacy mode", now);
                if cleanup_ok {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::CursorHidden,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                } else {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(
                        Err(format!(
                            "macOS emergency exit cleanup did not finish (status code {cleanup_status}); the physical cursor is still hidden and waiting to be restored"
                        )),
                        now,
                    );
                }
            }
            if let Some(canceller) = bound.resync_canceller.upgrade() {
                canceller.cancel_resync();
            }
            true
        });
    }
    if cleanup_ok && MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    if cleanup_ok
        && let Some(cb) = MAC_EMERGENCY_CB
            .get()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb();
    }
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// When the Objective-C async Gamma timed refresh/topology change detection partly fails and
/// ColorSync was restored, notifies Rust to downgrade the actual mode in sync.
pub fn handle_mac_gamma_downgraded() {
    let mut changed = false;
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            let downgraded = {
                let mut mode_guard = mode_arc.lock().unwrap_or_else(|p| p.into_inner());
                if *mode_guard == PrivacyScreenMode::MonitorPowerOff {
                    *mode_guard = PrivacyScreenMode::BlackoutCurtain;
                    true
                } else {
                    false
                }
            };
            if downgraded {
                changed = true;
                if let Some(lifecycle) = bound.lifecycle.upgrade()
                    && let Ok(mut lc) = lifecycle.lock()
                {
                    lc.note_mode_downgraded(
                        PrivacyScreenMode::BlackoutCurtain,
                        std::time::Instant::now(),
                    );
                }
            }
            true
        });
    }
    if current_mac_privacy_mode() == PrivacyScreenMode::MonitorPowerOff {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::BlackoutCurtain);
        changed = true;
    }
    let _ = changed;
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// Pure function deciding whether a macOS `CGEvent` keyboard event is a real local physical
/// `Ctrl+Option+P` press (strictly filtering remote injections from this process with
/// `source_pid == self_pid`).
pub const fn is_mac_physical_emergency_hotkey(
    keycode: i64,
    ctrl_held: bool,
    alt_held: bool,
    cmd_held: bool,
    autorepeat: i64,
    event_source_pid: i64,
    current_process_pid: i64,
) -> bool {
    if event_source_pid == current_process_pid {
        return false;
    }
    keycode == MAC_VK_ANSI_P && ctrl_held && alt_held && !cmd_held && autorepeat == 0
}

/// Probes whether the current host environment supports creating a macOS AppKit
/// `CGShieldingWindowLevel` privacy curtain.
pub fn is_mac_privacy_curtain_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: read-only check of the AppKit `NSApp` runtime initialization state.
        unsafe { nndesk_mac_privacy_is_supported() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Registers or replaces the upper layer lock screen/state sync callback after the macOS physical
/// `Ctrl+Option+P` emergency exit.
pub fn register_mac_privacy_emergency_exit_callback(cb: Option<MacPrivacyEmergencyExitCallback>) {
    let slot = MAC_EMERGENCY_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// Registers or replaces the callback for new transparent curtain window `CGWindowID`s after macOS
/// display plug/rearrange.
pub fn register_mac_privacy_layout_change_callback(cb: Option<MacPrivacyLayoutChangedCallback>) {
    let slot = MAC_LAYOUT_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// Returns the current macOS monotonic layout generation (for callbacks to check expired events and
/// for deterministic test construction).
pub(crate) fn current_mac_privacy_layout_epoch() -> u64 {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            return MAC_LAYOUT_EPOCH.load(Ordering::Acquire);
        }
        let epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
        MAC_LAYOUT_EPOCH.fetch_max(epoch, Ordering::AcqRel);
        epoch
    }
    #[cfg(not(target_os = "macos"))]
    {
        MAC_LAYOUT_EPOCH.load(Ordering::Acquire)
    }
}

/// Tests inject a non-zero simulated layout generation and enter the advanceable simulation mode,
/// returning the generation in effect.
pub fn inject_mac_privacy_layout_epoch_for_test(initial_epoch: u64) -> u64 {
    let epoch = initial_epoch.max(1);
    MAC_LAYOUT_EPOCH.store(epoch, Ordering::Release);
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    epoch
}

/// Gets the simulated macOS layout state slot (for deterministic cross-platform hot plug regression
/// tests to read and write).
fn simulated_layout_slot() -> &'static Mutex<SimulatedMacLayoutSnapshot> {
    MAC_SIMULATED_LAYOUT.get_or_init(|| Mutex::new(SimulatedMacLayoutSnapshot::default()))
}

/// Reads the current simulated macOS privacy curtain layout and coverage state snapshot.
pub fn simulated_mac_layout_snapshot() -> SimulatedMacLayoutSnapshot {
    simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Initializes or resets the covered screens, window IDs and reveal state of the test-simulated
/// macOS privacy curtain.
pub fn set_simulated_mac_layout_screens_for_test(
    displays: Vec<DisplayCoverageBounds>,
    window_ids: Vec<u32>,
    revealed: bool,
) {
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    MAC_LAYOUT_EPOCH.fetch_max(1, Ordering::AcqRel);
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *sim = SimulatedMacLayoutSnapshot {
        active_displays: displays,
        active_window_ids: window_ids,
        retiring_displays: Vec::new(),
        retiring_window_ids: Vec::new(),
        curtain_revealed: revealed,
        rollback_shrunk_blocked_count: 0,
        rollback_performed_count: 0,
    };
}

/// Lets deterministic cross-platform unit tests simulate a macOS display hot plug transparent
/// window rebuild event with a real change in the physical screen set.
///
/// Design intent: reproduces the full generation change topology context of "an existing curtain on
/// screen A -> after hot plugging extended screen B, new `alpha=0` windows [A', B'] are rebuilt and
/// [A] is marked for retirement",
/// so tests can strictly verify on Windows/Linux that the override guard forbids shrinking back to
/// single-screen coverage.
pub fn notify_mac_layout_topology_changed_for_test(
    new_displays: Vec<DisplayCoverageBounds>,
    new_window_ids: Vec<u32>,
) {
    let combined_ids = {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.retiring_displays = std::mem::take(&mut sim.active_displays);
        sim.retiring_window_ids = std::mem::take(&mut sim.active_window_ids);
        sim.active_displays = new_displays;
        sim.active_window_ids = new_window_ids;
        sim.curtain_revealed = false;
        let mut combined = sim.active_window_ids.clone();
        combined.extend(sim.retiring_window_ids.iter().copied());
        combined
    };
    notify_mac_layout_changed_for_test(combined_ids);
}

/// Lets deterministic cross-platform unit tests simulate a macOS display hot plug transparent
/// window rebuild event.
pub fn notify_mac_layout_changed_for_test(window_ids: Vec<u32>) {
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        let current = current_mac_privacy_layout_epoch();
        MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
        MAC_LAYOUT_EPOCH.fetch_max(current.max(1), Ordering::AcqRel);
        // Each simulated hot plug advances to a new non-zero generation, isolating the real
        // coverage callback expiry decision from the lifecycle generation change.
        let epoch = MAC_LAYOUT_EPOCH
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        cb(epoch, window_ids);
    }
}

/// Phase one (zero-leak preparation): creates the curtain windows fully transparent with
/// `alphaValue = 0.0` and returns `(list of CGWindowIDs, layout_epoch)`.
pub fn prepare_mac_privacy_curtain_hidden(
    mode: PrivacyScreenMode,
) -> Result<(Vec<u32>, u64), InfraError> {
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok((Vec::new(), current_mac_privacy_layout_epoch()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "This is not macOS, so the macOS CGShieldingWindowLevel privacy curtain is not supported".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        ensure_objc_callbacks_installed();
        let show_notice = mode == PrivacyScreenMode::BlackoutCurtain;
        let mut raw_ids = [0u32; 32];
        let mut count = 0usize;
        let mut layout_epoch = 0u64;
        // SAFETY: `raw_ids` has capacity 32, and the bridge layer strictly limits writes to at most
        // `max_window_ids`.
        let rc = unsafe {
            nndesk_mac_privacy_prepare_hidden(
                show_notice,
                MAC_VIRTUAL_DISPLAY_VENDOR_ID,
                CURTAIN_ARTWORK_PNG.as_ptr(),
                CURTAIN_ARTWORK_PNG.len(),
                BRAND_ICON_PNG.as_ptr(),
                BRAND_ICON_PNG.len(),
                raw_ids.as_mut_ptr(),
                raw_ids.len(),
                &mut count,
                &mut layout_epoch,
            )
        };
        if rc != 0 {
            return Err(InfraError::Unsupported {
                feature: "mac_privacy_screen",
                reason: format!(
                    "This macOS process has not activated the AppKit GUI main loop (error code {rc})"
                ),
            });
        }
        if layout_epoch == 0 {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "The macOS privacy layout did not get a valid generation".to_owned(),
            });
        }
        MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
        Ok((raw_ids[..count.min(raw_ids.len())].to_vec(), layout_epoch))
    }
}

/// Phase two (reveal and real screen-off): after confirming the `SCContentFilter` generation took
/// effect it starts the watchdog, sets `alpha = 1.0`, hides the local cursor and applies the
/// all-black Gamma LUT as needed.
/// Returns the mode actually in effect (for example, with zero real displays the all-black Gamma
/// does not take effect and it degrades to `BlackoutCurtain`).
pub fn reveal_mac_privacy_curtain_effective(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<PrivacyScreenMode, InfraError> {
    reveal_mac_privacy_curtain_effective_with_ticket(layout_epoch, mode, hide_cursor, None)
}

#[cfg(target_os = "macos")]
struct MacRevealCancelContext<'a> {
    ticket: &'a nndesk_application::SecurityCommandTicket,
}

/// Cancel callback before the AppKit main thread really reveals/hides the cursor/changes Gamma:
/// explicit parameters atomically recheck the ticket/ownership.
#[cfg(target_os = "macos")]
unsafe extern "C" fn mac_reveal_should_proceed(context: *mut c_void) -> bool {
    if context.is_null() {
        return false;
    }
    // SAFETY: the caller keeps the context stack frame alive until `nndesk_mac_privacy_reveal`
    // returns synchronously.
    let context = unsafe { &*(context as *const MacRevealCancelContext<'_>) };
    context.ticket.check().is_ok()
}

/// Reveal entry with an explicit ticket: the AppKit main thread calls back to recheck the ticket
/// before producing any reveal/cursor hiding/Gamma side effect.
pub fn reveal_mac_privacy_curtain_effective_with_ticket(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<PrivacyScreenMode, InfraError> {
    if let Some(ticket) = ticket
        && let Err(err) = ticket.check()
    {
        return Err(InfraError::SystemControl {
            action: "mac_privacy_ticket",
            reason: err.to_string(),
        });
    }
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok(PrivacyScreenMode::Off);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (layout_epoch, hide_cursor, ticket);
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "This is not macOS, so revealing the macOS privacy protection curtain is not supported".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let enable_black_gamma = mode == PrivacyScreenMode::MonitorPowerOff;
        let cancel_context = ticket.map(|ticket| MacRevealCancelContext { ticket });
        let (should_proceed, context_ptr) = match &cancel_context {
            Some(context) => (
                Some(mac_reveal_should_proceed as unsafe extern "C" fn(*mut c_void) -> bool),
                (context as *const MacRevealCancelContext<'_>) as *mut c_void,
            ),
            None => (None, std::ptr::null_mut()),
        };
        let mut gamma_dark = false;
        let mut cursor_hidden = false;
        let had_prior_watchdog_resources =
            is_global_state_watchdog_armed(WatchdogGuardReason::MacGammaOrCursorHidden)
                || current_mac_privacy_mode() != PrivacyScreenMode::Off;
        // Must be armed before actually entering the AppKit reveal/cursor hiding/Gamma change: even
        // if the process crashes right after the FFI returns there is external self-healing.
        arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        // SAFETY: only switches window alpha, the cursor and the Gamma table on the main thread
        // after `prepare_hidden` finishes creating windows;
        // the cancel context keeps its stack frame valid until the synchronous FFI returns.
        let rc = unsafe {
            nndesk_mac_privacy_reveal(
                layout_epoch,
                hide_cursor,
                enable_black_gamma,
                should_proceed,
                context_ptr,
                &mut gamma_dark,
                &mut cursor_hidden,
            )
        };
        if !had_prior_watchdog_resources && !cursor_hidden && !gamma_dark {
            disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        }
        if rc == MAC_PRIVACY_REVEAL_CANCELLED {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal_cancelled",
                reason: "The ticket was revoked or replaced before the reveal; cancelled on the AppKit main thread with no side effects".to_owned(),
            });
        }
        if rc != 0 {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: format!(
                    "Revealing the macOS privacy protection curtain failed (status code {rc})"
                ),
            });
        }
        if hide_cursor && !cursor_hidden {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: "macOS privacy mode failed to hide the physical cursor; the watchdog and restore responsibility are kept".to_owned(),
            });
        }
        let actual = if enable_black_gamma && gamma_dark {
            PrivacyScreenMode::MonitorPowerOff
        } else {
            PrivacyScreenMode::BlackoutCurtain
        };
        set_global_mac_privacy_mode_tag(actual);
        Ok(actual)
    }
}

/// Old compatible entry: reveals the privacy curtain and ignores the returned actual mode.
pub fn reveal_mac_privacy_curtain(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<(), InfraError> {
    reveal_mac_privacy_curtain_effective(layout_epoch, mode, hide_cursor).map(|_| ())
}

/// Commits a macOS screen topology generation change transaction (it must match the current
/// layout_epoch and confirm the SCK exclusion union synced successfully).
pub(crate) fn commit_mac_privacy_layout(layout_epoch: u64) -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch != 0 && layout_epoch == MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                let mut sim = simulated_layout_slot()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                    sim.curtain_revealed = true;
                    sim.retiring_displays.clear();
                    sim.retiring_window_ids.clear();
                }
                return Ok(());
            }
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "The macOS privacy simulated layout generation has expired".to_owned(),
            });
        }
        let rc = unsafe { nndesk_mac_privacy_commit_layout(layout_epoch) };
        if rc == 0 {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!(
                    "Committing the macOS privacy curtain generation swap failed (status code {rc})"
                ),
            })
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch == 0 || layout_epoch != MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "The macOS privacy simulated layout generation has expired".to_owned(),
                });
            }
            let mut sim = simulated_layout_slot()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                sim.curtain_revealed = true;
                sim.retiring_displays.clear();
                sim.retiring_window_ids.clear();
            }
        }
        Ok(())
    }
}

/// Runs a rollback decision on the simulated layout state equivalent to the Objective-C override
/// guard.
fn rollback_simulated_mac_privacy_layout(layout_epoch: u64) -> LayoutRollbackOutcome {
    let advanced = MAC_LAYOUT_EPOCH
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (layout_epoch != 0 && layout_epoch == cur).then_some(cur.saturating_add(1))
        })
        .is_ok();
    if !advanced {
        return LayoutRollbackOutcome::StaleEpoch;
    }
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if sim.retiring_displays.is_empty() && sim.retiring_window_ids.is_empty() {
        return LayoutRollbackOutcome::RolledBackToPrevious;
    }
    match decide_layout_sync_failure_action(&sim.retiring_displays, &sim.active_displays) {
        LayoutSyncFailureAction::RollbackToPreviousWindows => {
            sim.active_displays = std::mem::take(&mut sim.retiring_displays);
            sim.active_window_ids = std::mem::take(&mut sim.retiring_window_ids);
            sim.curtain_revealed = true;
            sim.rollback_performed_count = sim.rollback_performed_count.saturating_add(1);
            LayoutRollbackOutcome::RolledBackToPrevious
        }
        LayoutSyncFailureAction::PreserveFullCoverageAndResync => {
            // Forbids rolling back to a smaller old set: keeps the new windows and screen set
            // covering every screen now,
            // revealing them immediately (alpha=1.0) so bystanders cannot peek at newly added
            // screens, and cleans up old window records.
            sim.retiring_displays.clear();
            sim.retiring_window_ids.clear();
            sim.curtain_revealed = true;
            sim.rollback_shrunk_blocked_count = sim.rollback_shrunk_blocked_count.saturating_add(1);
            LayoutRollbackOutcome::PreservedFullCoverage
        }
    }
}

/// macOS topology rollback with a screen coverage guard: if the old curtain cannot cover every
/// current physical screen, shrinking back to the old set is forbidden,
/// keeping and revealing the full-screen curtain instead, and returning the result for the upper
/// layer to schedule a bounded SCK exclusion retry sync.
pub(crate) fn rollback_mac_privacy_layout_guarded(layout_epoch: u64) -> LayoutRollbackOutcome {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let rc = unsafe { nndesk_mac_privacy_rollback_layout_guarded(layout_epoch) };
            let latest_epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
            MAC_LAYOUT_EPOCH.fetch_max(latest_epoch, Ordering::AcqRel);
            return match rc {
                0 => LayoutRollbackOutcome::RolledBackToPrevious,
                -3 => LayoutRollbackOutcome::StaleEpoch,
                _ => LayoutRollbackOutcome::PreservedFullCoverage,
            };
        }
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
    #[cfg(not(target_os = "macos"))]
    {
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
}

/// Rolls back a macOS screen topology generation change transaction (taking effect only when it
/// matches the current layout_epoch, and likewise bound by the override guard).
pub(crate) fn rollback_mac_privacy_layout(layout_epoch: u64) {
    let _ = rollback_mac_privacy_layout_guarded(layout_epoch);
}

/// Reads the list of currently active privacy window `CGWindowID`s; falls back to the given slice
/// under cross-platform simulation or before any windows exist.
pub(crate) fn current_mac_privacy_window_ids(fallback: &[u32]) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let mut buf = [0u32; 32];
            let count =
                unsafe { nndesk_mac_privacy_current_window_ids(buf.as_mut_ptr(), buf.len()) };
            if count > 0 {
                return buf[..count.min(buf.len())].to_vec();
            }
            return fallback.to_vec();
        }
    }
    let sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !sim.active_window_ids.is_empty() {
        sim.active_window_ids.clone()
    } else {
        fallback.to_vec()
    }
}

/// Idempotently closes the macOS privacy curtain, restores the all-black Gamma LUT and the physical
/// cursor, and only clears the `--state-watchdog` protection bit after confirming the close
/// succeeded.
pub fn hide_mac_privacy_curtain() -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        let rc = unsafe { nndesk_mac_privacy_hide_checked() };
        if rc != 0 {
            restore_mac_cursor_and_gamma_idempotent();
            return Err(InfraError::SystemControl {
                action: "mac_privacy_hide",
                reason: format!(
                    "Closing the macOS privacy protection curtain failed (status code {rc}); restore responsibility is kept for retry"
                ),
            });
        }
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
        disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
    }
    if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    Ok(())
}

/// Lets the `--state-watchdog` kill self-healing and cold start restore macOS ColorSync Gamma and
/// the system mouse cursor unconditionally and idempotently.
pub fn restore_mac_cursor_and_gamma_idempotent() {
    #[cfg(target_os = "macos")]
    unsafe {
        nndesk_mac_restore_gamma_and_cursor();
    }
}

/// Makes sure the hotkey and screen rearrange function pointers of the Objective-C bridge layer are
/// initialized and registered only once.
#[cfg(target_os = "macos")]
fn ensure_objc_callbacks_installed() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| unsafe {
        nndesk_mac_privacy_set_callbacks(
            Some(on_objc_emergency_hotkey),
            Some(on_objc_layout_changed),
            Some(on_objc_gamma_downgraded),
        );
    });
}

/// C ABI callback bridge entry after the Objective-C `CGEventTap` captures a physical
/// `Ctrl+Option+P` (passing through the real cleanup status code).
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_emergency_hotkey(cleanup_status: i32) {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status);
}

/// C ABI callback bridge entry after Objective-C async Gamma partly fails and restores ColorSync.
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_gamma_downgraded() {
    handle_mac_gamma_downgraded();
}

/// C ABI callback bridge entry after Objective-C
/// `NSApplicationDidChangeScreenParametersNotification` rebuilds the transparent windows.
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_layout_changed(layout_epoch: u64, ptr: *const u32, count: usize) {
    if ptr.is_null() || count == 0 {
        return;
    }
    MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
    // SAFETY: `ptr` points to a valid `uint32_t` array of length `count` in a heap buffer, copied
    // immediately into an owned `Vec<u32>`.
    let ids = unsafe { std::slice::from_raw_parts(ptr, count) }.to_vec();
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb(layout_epoch, ids);
    }
}
