//! macOS host power and system control adapter entry: sleep inhibition (`sleep`), default output
//! mute (`mute`), lock/logout/reboot/shutdown (`native`),
//! two-phase zero-leak privacy and real screen-off (`mac_privacy_curtain`), virtual display
//! capability reporting and `.app` enumeration.
//!
//! Design trade-offs:
//! - fake switches are strictly forbidden: `capabilities()` reflects at runtime the binding state
//!   of `CGVirtualDisplay` and the two-phase privacy exclusion coordinator, reporting capabilities
//!   honestly;
//! - enabling privacy forces the two-phase closed loop
//!   `prepare_hidden(alpha=0) -> exclusion_sync(&window_ids) -> reveal_curtain(alpha=1)`,
//!   and refuses to enable bare when no capture window exclusion coordinator is injected,
//!   preventing at the root the black curtain window being captured by `ScreenCaptureKit` into the
//!   stream and locking the remote into a black screen.
//!
//! @author kongweiguang

pub mod app_names;
pub mod app_running;
pub mod apps;
pub mod mute;
#[cfg(target_os = "macos")]
mod native;
mod sleep;

use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_application::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};
use nndesk_domain::PrivacyScreenMode;

pub use apps::list_mac_installed_apps_v2;
pub use mute::{
    HostMuteProbe, HostMuteSupportMode, MacAudioBaseline, MacAudioTransactionStatus,
    MacChannelValue, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    parse_stream_configuration_channel_count, probe_default_output_mute_support,
    restore_mac_audio_baseline, restore_mac_audio_transaction,
    should_reprobe_mac_default_after_set_failure,
};
pub use sleep::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacSleepInhibitor,
    sanitize_mac_assertion_reason,
};

use crate::{
    error::InfraError,
    platform::{
        mac_privacy_curtain::{
            LayoutRollbackOutcome, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
            MacLayoutResyncCanceller, MacLayoutResyncStateMachine, MacWindowExclusionSyncFn,
            bind_mac_power_mode_slot, commit_mac_privacy_layout, current_mac_privacy_layout_epoch,
            current_mac_privacy_mode, current_mac_privacy_window_ids, hide_mac_privacy_curtain,
            prepare_mac_privacy_curtain_hidden, register_mac_privacy_layout_change_callback,
            reveal_mac_privacy_curtain_effective, reveal_mac_privacy_curtain_effective_with_ticket,
            rollback_mac_privacy_layout, rollback_mac_privacy_layout_guarded,
            set_global_mac_privacy_mode_tag,
        },
        mac_service::MacPermissionChecker,
        privacy_lifecycle::{
            PrivacyCompletionDecision, PrivacyLifecycleController, PrivacyLifecyclePhase,
            PrivacyResource, notify_privacy_state_push_callbacks,
        },
        viewport_ledger::HostViewportFitController,
        win_apps::validate_launch_path,
    },
};

/// Decides whether a macOS privacy command has been revoked: only looking at the lifecycle
/// generation/target and the cancel token,
/// never using the actual mode slot not yet committed, so a first enable from Off is not misjudged
/// as revoked before reveal.
pub fn mac_privacy_command_revoked(
    lifecycle: &PrivacyLifecycleController,
    token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
) -> bool {
    !(lifecycle.can_apply(token) && lifecycle.target() != PrivacyScreenMode::Off)
}

fn record_mac_privacy_effect_outcome(
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
    active: bool,
) {
    match ticket {
        Some(ticket) => ticket.record_outcome(active),
        None => nndesk_application::record_platform_security_effect_outcome(active),
    }
}

fn mac_privacy_ticket_error(err: nndesk_application::AppError) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: err.to_string(),
    }
}

/// Builds the macOS host static baseline platform capability declaration (runtime dynamic
/// capabilities such as `CGVirtualDisplay` and two-phase privacy are probed and overridden by
/// `MacPowerControl::capabilities`).
pub fn mac_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// Set of privacy sync runtime state handles shared by layout change callbacks and the bounded
/// retry thread.
#[derive(Clone)]
struct MacPrivacySyncRuntime {
    sync_fn: MacWindowExclusionSyncFn,
    mode_slot: Arc<Mutex<PrivacyScreenMode>>,
    lifecycle: Arc<Mutex<PrivacyLifecycleController>>,
    failure: Arc<Mutex<Option<String>>>,
    gamma_dark: Arc<AtomicBool>,
    cursor_hidden: Arc<AtomicBool>,
    layout_lock: Arc<Mutex<()>>,
}

struct MacLayoutResyncWorkerState {
    machine: MacLayoutResyncStateMachine,
    worker_running: bool,
    stopped: bool,
}

/// Bounded retry coordinator after a macOS screen topology exclusion sync fails.
///
/// Design: when hot plugging an extended display, if `SCShareableContent` transiently times out or
/// fails, the full-screen black curtain must be kept
/// while a background thread retries the exclusion list sync with bounded exponential backoff,
/// clearing `RecoveryPending` and proactively pushing to the controller on success.
struct MacLayoutResyncCoordinator {
    state: Mutex<MacLayoutResyncWorkerState>,
    wake: Arc<Condvar>,
}

impl Default for MacLayoutResyncCoordinator {
    fn default() -> Self {
        Self {
            state: Mutex::new(MacLayoutResyncWorkerState {
                machine: MacLayoutResyncStateMachine::new(
                    MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
                    std::time::Duration::from_millis(50),
                    std::time::Duration::from_secs(1),
                ),
                worker_running: false,
                stopped: false,
            }),
            wake: Arc::new(Condvar::new()),
        }
    }
}

impl MacLayoutResyncCoordinator {
    /// Schedules or refreshes the bounded SCK exclusion retry of the given generation, starting the
    /// single background recovery thread on demand.
    fn schedule(
        self: &Arc<Self>,
        runtime: &MacPrivacySyncRuntime,
        epoch: u64,
        window_ids: Vec<u32>,
        reason: String,
    ) {
        let should_spawn = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.stopped || epoch == 0 {
                return;
            }
            guard.machine.schedule(epoch, window_ids, Some(reason));
            self.wake.notify_all();
            if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let coordinator = Arc::clone(self);
        let runtime = runtime.clone();
        if std::thread::Builder::new()
            .name("nndesk-mac-privacy-resync".to_owned())
            .spawn(move || run_layout_resync_worker(coordinator, runtime))
            .is_err()
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.worker_running = false;
            tracing::warn!("启动 macOS 防窥拓扑排除有界重试线程失败");
        }
    }

    /// Checks whether the given generation is still the current pending retry task.
    fn is_epoch_active(&self, epoch: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        !guard.stopped && guard.machine.is_pending() && guard.machine.target_epoch() == epoch
    }

    /// Records the successful retry of the given generation and clears the pending resync state.
    fn mark_succeeded(&self, epoch: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.machine.mark_succeeded(epoch) {
            self.wake.notify_all();
        }
    }

    /// Records one failed retry of the given generation, returning whether budget remains to keep
    /// retrying.
    fn mark_failed(&self, epoch: u64, reason: String) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let more = guard.machine.mark_failed(epoch, reason);
        if !more {
            self.wake.notify_all();
        }
        more
    }

    /// Clears the pending retry state only when the target generation matches (for wrap-up after a
    /// newer topology generation takes over).
    fn clear_if_epoch(&self, epoch: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.machine.target_epoch() == epoch {
            guard.machine.cancel();
            self.wake.notify_all();
        }
    }

    /// Cancels the current pending retry task and wakes the sleeping retry thread immediately.
    fn cancel(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.machine.cancel();
        self.wake.notify_all();
    }

    /// Stops the coordinator (for `MacPowerControl::drop`), telling the background retry thread to
    /// exit soon.
    fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.stopped = true;
        guard.machine.cancel();
        self.wake.notify_all();
    }

    /// Returns whether a topology exclusion retry task is still queued.
    fn is_pending(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        !guard.stopped && guard.machine.is_pending()
    }
}

impl MacLayoutResyncCanceller for MacLayoutResyncCoordinator {
    /// Lets the `Ctrl+Option+P` physical emergency exit cancel the topology retry state machine
    /// directly and wake the worker thread.
    fn cancel_resync(&self) {
        self.cancel();
    }
}

/// Bounded retry background worker loop: backs off waiting on a leaf lock + condition variable,
/// without holding `layout_lock`.
fn run_layout_resync_worker(
    coordinator: Arc<MacLayoutResyncCoordinator>,
    runtime: MacPrivacySyncRuntime,
) {
    loop {
        let (epoch, window_ids) = {
            let mut guard = coordinator.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if guard.stopped || !guard.machine.is_pending() {
                    guard.worker_running = false;
                    return;
                }
                let wait = guard.machine.next_backoff();
                let (next_guard, wait_res) = coordinator
                    .wake
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|p| p.into_inner());
                guard = next_guard;
                if guard.stopped || !guard.machine.is_pending() {
                    guard.worker_running = false;
                    return;
                }
                if wait_res.timed_out() {
                    break (
                        guard.machine.target_epoch(),
                        guard.machine.window_ids().to_vec(),
                    );
                }
            }
        };
        attempt_layout_resync_once(&runtime, &coordinator, epoch, &window_ids);
    }
}

/// Runs a single topology exclusion resync attempt; on success it commits the layout, clears
/// `RecoveryPending` and proactively pushes to the controller.
fn attempt_layout_resync_once(
    runtime: &MacPrivacySyncRuntime,
    coordinator: &MacLayoutResyncCoordinator,
    target_epoch: u64,
    fallback_window_ids: &[u32],
) {
    let Ok(_serial) = runtime.layout_lock.lock() else {
        coordinator.cancel();
        return;
    };
    if target_epoch == 0
        || target_epoch != current_mac_privacy_layout_epoch()
        || !coordinator.is_epoch_active(target_epoch)
    {
        coordinator.clear_if_epoch(target_epoch);
        return;
    }
    let before = runtime
        .mode_slot
        .lock()
        .map(|g| *g)
        .unwrap_or(PrivacyScreenMode::Off);
    let commit_allowed = runtime
        .lifecycle
        .lock()
        .map(|g| g.layout_commit_allowed())
        .unwrap_or(false);
    if before == PrivacyScreenMode::Off
        || current_mac_privacy_mode() == PrivacyScreenMode::Off
        || !commit_allowed
    {
        coordinator.cancel();
        return;
    }
    let latest_ids = current_mac_privacy_window_ids(fallback_window_ids);
    if let Err(err) = (runtime.sync_fn)(&latest_ids) {
        if target_epoch != current_mac_privacy_layout_epoch() {
            coordinator.clear_if_epoch(target_epoch);
            return;
        }
        let reason = format!("macOS screen topology exclusion retry sync failed: {err}");
        if let Ok(mut f) = runtime.failure.lock() {
            *f = Some(reason.clone());
        }
        if let Ok(mut lc) = runtime.lifecycle.lock()
            && lc.layout_commit_allowed()
        {
            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
        }
        if !coordinator.mark_failed(target_epoch, reason) {
            tracing::warn!(
                target_epoch,
                "macOS 屏幕拓扑排除有界重试已耗尽预算，继续保留全屏防窥遮罩与待恢复标记"
            );
        }
        return;
    }
    let after = runtime
        .mode_slot
        .lock()
        .map(|g| *g)
        .unwrap_or(PrivacyScreenMode::Off);
    let still_allowed = runtime
        .lifecycle
        .lock()
        .map(|g| g.layout_commit_allowed())
        .unwrap_or(false);
    if after == PrivacyScreenMode::Off
        || current_mac_privacy_mode() == PrivacyScreenMode::Off
        || !still_allowed
    {
        coordinator.cancel();
        return;
    }
    if let Err(err) = commit_mac_privacy_layout(target_epoch) {
        if target_epoch != current_mac_privacy_layout_epoch() {
            return;
        }
        let reason =
            format!("Confirming visibility after the macOS privacy curtain resync failed: {err}");
        if let Ok(mut f) = runtime.failure.lock() {
            *f = Some(reason.clone());
        }
        if let Ok(mut lc) = runtime.lifecycle.lock()
            && lc.layout_commit_allowed()
        {
            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
        }
        let _ = coordinator.mark_failed(target_epoch, reason);
        return;
    }
    let actual = if after == PrivacyScreenMode::MonitorPowerOff
        && !runtime.gamma_dark.load(Ordering::Acquire)
    {
        PrivacyScreenMode::BlackoutCurtain
    } else {
        after
    };
    if actual != after
        && let Ok(mut g) = runtime.mode_slot.lock()
    {
        *g = actual;
    }
    if let Ok(mut f) = runtime.failure.lock() {
        *f = None;
    }
    if let Ok(mut lc) = runtime.lifecycle.lock() {
        lc.note_layout_committed(actual, std::time::Instant::now());
    }
    set_global_mac_privacy_mode_tag(actual);
    coordinator.mark_succeeded(target_epoch);
    drop(_serial);
    // After a retry sync recovers, pushes the latest authoritative state (clearing
    // recovery_pending) to the connected controller immediately.
    notify_privacy_state_push_callbacks();
}

/// Handles one macOS screen topology hot plug notification: runs the exclusion sync, and on failure
/// an override guard forbids shrinking back to the old set,
/// entering `RecoveryPending`, pushing `recovery_pending = true` immediately and scheduling bounded
/// retry self-healing.
fn handle_layout_change_event(
    runtime: &MacPrivacySyncRuntime,
    coordinator: &Arc<MacLayoutResyncCoordinator>,
    layout_epoch: u64,
    combined_ids: Vec<u32>,
) {
    let mut should_push = false;
    {
        let Ok(_serial) = runtime.layout_lock.lock() else {
            return;
        };
        if layout_epoch == 0 || layout_epoch != current_mac_privacy_layout_epoch() {
            return;
        }
        let before = runtime
            .mode_slot
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off);
        if before == PrivacyScreenMode::Off
            || !runtime
                .lifecycle
                .lock()
                .map(|g| g.layout_commit_allowed())
                .unwrap_or(false)
        {
            rollback_mac_privacy_layout(layout_epoch);
            if hide_mac_privacy_curtain().is_ok() {
                runtime.gamma_dark.store(false, Ordering::Release);
                runtime.cursor_hidden.store(false, Ordering::Release);
            }
            coordinator.cancel();
            return;
        }
        if let Err(err) = (runtime.sync_fn)(&combined_ids) {
            // If the topology generation advanced while waiting on the async exclusion, the old
            // callback must not roll back or pollute the new generation's lifecycle.
            if layout_epoch != current_mac_privacy_layout_epoch() {
                return;
            }
            let rollback_outcome = rollback_mac_privacy_layout_guarded(layout_epoch);
            if rollback_outcome == LayoutRollbackOutcome::StaleEpoch {
                return;
            }
            let resync_epoch = current_mac_privacy_layout_epoch();
            let resync_ids = current_mac_privacy_window_ids(&combined_ids);
            let reason = match rollback_outcome {
                LayoutRollbackOutcome::PreservedFullCoverage => {
                    format!(
                        "Refreshing the capture exclusion after a display was added to the macOS screen topology failed; the full-screen privacy mask is kept while waiting to retry: {err}"
                    )
                }
                LayoutRollbackOutcome::RolledBackToPrevious | LayoutRollbackOutcome::StaleEpoch => {
                    format!(
                        "Refreshing the capture exclusion after the macOS screen topology changed failed: {err}"
                    )
                }
            };
            if let Ok(mut f) = runtime.failure.lock() {
                *f = Some(reason.clone());
            }
            let active_target = runtime
                .lifecycle
                .lock()
                .map(|mut lc| {
                    if lc.layout_commit_allowed() {
                        lc.note_layout_failure(reason.clone(), std::time::Instant::now());
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if active_target {
                coordinator.schedule(runtime, resync_epoch, resync_ids, reason);
                should_push = true;
            }
        } else {
            let after = runtime
                .mode_slot
                .lock()
                .map(|g| *g)
                .unwrap_or(PrivacyScreenMode::Off);
            if after == PrivacyScreenMode::Off
                || current_mac_privacy_mode() == PrivacyScreenMode::Off
            {
                rollback_mac_privacy_layout(layout_epoch);
                if hide_mac_privacy_curtain().is_ok() {
                    runtime.gamma_dark.store(false, Ordering::Release);
                    runtime.cursor_hidden.store(false, Ordering::Release);
                }
                coordinator.cancel();
                return;
            }
            if let Err(err) = commit_mac_privacy_layout(layout_epoch) {
                if layout_epoch != current_mac_privacy_layout_epoch() {
                    return;
                }
                if rollback_mac_privacy_layout_guarded(layout_epoch)
                    == LayoutRollbackOutcome::StaleEpoch
                {
                    return;
                }
                let resync_epoch = current_mac_privacy_layout_epoch();
                let resync_ids = current_mac_privacy_window_ids(&combined_ids);
                let reason = format!("Keeping the macOS privacy curtain covering failed: {err}");
                if let Ok(mut f) = runtime.failure.lock() {
                    *f = Some(reason.clone());
                }
                let active_target = runtime
                    .lifecycle
                    .lock()
                    .map(|mut lc| {
                        if lc.layout_commit_allowed() {
                            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if active_target {
                    coordinator.schedule(runtime, resync_epoch, resync_ids, reason);
                    should_push = true;
                }
            } else {
                let actual = if after == PrivacyScreenMode::MonitorPowerOff
                    && !runtime.gamma_dark.load(Ordering::Acquire)
                {
                    PrivacyScreenMode::BlackoutCurtain
                } else {
                    after
                };
                if actual != after
                    && let Ok(mut g) = runtime.mode_slot.lock()
                {
                    *g = actual;
                }
                if let Ok(mut f) = runtime.failure.lock() {
                    *f = None;
                }
                let was_recovery_pending = runtime
                    .lifecycle
                    .lock()
                    .map(|mut lc| {
                        let pending = lc.recovery_pending();
                        lc.note_layout_committed(actual, std::time::Instant::now());
                        pending
                    })
                    .unwrap_or(false);
                set_global_mac_privacy_mode_tag(actual);
                coordinator.cancel();
                should_push = was_recovery_pending || actual != after;
            }
        }
    }
    if should_push {
        notify_privacy_state_push_callbacks();
    }
}

/// macOS host power, two-phase zero-leak privacy with real screen-off and speaker mute control
/// adapter.
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    mute: mute::MacHostMute,
    viewport_fit: Arc<HostViewportFitController>,
    privacy_exclusion_sync: Option<MacWindowExclusionSyncFn>,
    privacy_hide_cursor: bool,
    active_privacy_mode: Arc<Mutex<PrivacyScreenMode>>,
    privacy_lifecycle: Arc<Mutex<PrivacyLifecycleController>>,
    privacy_failure: Arc<Mutex<Option<String>>>,
    actual_gamma_dark: Arc<AtomicBool>,
    actual_cursor_hidden: Arc<AtomicBool>,
    layout_lock: Arc<Mutex<()>>,
    resync_coordinator: Arc<MacLayoutResyncCoordinator>,
}

impl MacPowerControl {
    /// Builds the default macOS power and system control adapter (automatically binding the
    /// `Ctrl+Option+P` emergency exit state reset hook).
    pub fn new() -> Self {
        let active_privacy_mode = Arc::new(Mutex::new(PrivacyScreenMode::Off));
        let privacy_lifecycle = Arc::new(Mutex::new(PrivacyLifecycleController::new()));
        let actual_gamma_dark = Arc::new(AtomicBool::new(false));
        let actual_cursor_hidden = Arc::new(AtomicBool::new(false));
        let resync_coordinator = Arc::new(MacLayoutResyncCoordinator::default());
        let resync_canceller: Arc<dyn MacLayoutResyncCanceller> =
            Arc::clone(&resync_coordinator) as Arc<MacLayoutResyncCoordinator>;
        bind_mac_power_mode_slot(
            &active_privacy_mode,
            &privacy_lifecycle,
            &actual_gamma_dark,
            &actual_cursor_hidden,
            &resync_canceller,
        );
        Self {
            permission_checker: MacPermissionChecker::new(),
            mute: mute::MacHostMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            privacy_exclusion_sync: None,
            privacy_hide_cursor: true,
            active_privacy_mode,
            privacy_lifecycle,
            privacy_failure: Arc::new(Mutex::new(None)),
            actual_gamma_dark,
            actual_cursor_hidden,
            layout_lock: Arc::new(Mutex::new(())),
            resync_coordinator,
        }
    }

    /// Binds an explicitly constructed active window adaptation controller.
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// Binds the two-phase privacy window exclusion synchronizer (including async re-exclusion on
    /// screen hot plug, the override guard and the bounded retry self-healing loop).
    pub fn with_privacy_exclusion_synchronizer(
        mut self,
        sync_fn: MacWindowExclusionSyncFn,
        hide_local_cursor: bool,
    ) -> Self {
        let resync_canceller: Arc<dyn MacLayoutResyncCanceller> =
            Arc::clone(&self.resync_coordinator) as Arc<MacLayoutResyncCoordinator>;
        bind_mac_power_mode_slot(
            &self.active_privacy_mode,
            &self.privacy_lifecycle,
            &self.actual_gamma_dark,
            &self.actual_cursor_hidden,
            &resync_canceller,
        );
        let runtime = MacPrivacySyncRuntime {
            sync_fn: Arc::clone(&sync_fn),
            mode_slot: Arc::clone(&self.active_privacy_mode),
            lifecycle: Arc::clone(&self.privacy_lifecycle),
            failure: Arc::clone(&self.privacy_failure),
            gamma_dark: Arc::clone(&self.actual_gamma_dark),
            cursor_hidden: Arc::clone(&self.actual_cursor_hidden),
            layout_lock: Arc::clone(&self.layout_lock),
        };
        let coordinator = Arc::clone(&self.resync_coordinator);
        register_mac_privacy_layout_change_callback(Some(Arc::new(
            move |layout_epoch, combined_ids| {
                handle_layout_change_event(&runtime, &coordinator, layout_epoch, combined_ids);
            },
        )));
        self.privacy_exclusion_sync = Some(sync_fn);
        self.privacy_hide_cursor = hide_local_cursor;
        self
    }

    /// Queries whether a bounded screen topology exclusion retry task is still queued (for
    /// diagnostics and regression tests).
    pub fn has_pending_layout_resync(&self) -> bool {
        self.resync_coordinator.is_pending()
    }

    /// Returns a reference to the internal active window adaptation controller.
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// Queries the currently active macOS privacy mode (returning `Off` in sync if it was lifted by
    /// the physical `Ctrl+Option+P` emergency exit).
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        self.active_privacy_mode
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off)
    }

    /// Lets cross-platform unit tests inject an in-memory active privacy mode label and lifecycle
    /// target (verifying the `Ctrl+Option+P` emergency reset and the hot plug second check against
    /// races).
    pub fn set_simulated_privacy_mode_for_test(&self, mode: PrivacyScreenMode) {
        if let Ok(mut g) = self.active_privacy_mode.lock() {
            *g = mode;
        }
        self.actual_gamma_dark.store(
            mode == PrivacyScreenMode::MonitorPowerOff,
            Ordering::Release,
        );
        self.actual_cursor_hidden
            .store(mode != PrivacyScreenMode::Off, Ordering::Release);
        if let Ok(mut lc) = self.lifecycle().lock() {
            let now = std::time::Instant::now();
            let token = lc.begin(mode, now);
            if mode == PrivacyScreenMode::Off {
                let _ = lc.complete(token, Ok(mode), now);
            } else {
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                if mode == PrivacyScreenMode::MonitorPowerOff {
                    lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                    lc.activate_resource(PrivacyResource::CcdWatchdog);
                }
                let _ = lc.complete(token, Ok(mode), now);
            }
        }
        set_global_mac_privacy_mode_tag(mode);
    }

    /// Runs the two-phase zero-leak privacy or real screen-off switch:
    /// `prepare_hidden(alpha=0) -> sync_exclude(&window_ids) -> reveal_curtain(alpha=1)`.
    pub fn apply_two_phase_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, None)
    }

    /// Two-phase privacy switch with an explicit security command ticket, rechecked at prepare,
    /// after sync completes and before the actual reveal/curtain removal.
    pub fn apply_two_phase_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, Some(ticket))
    }

    fn apply_two_phase_privacy_mode_inner(
        &self,
        mode: PrivacyScreenMode,
        ticket: Option<&nndesk_application::SecurityCommandTicket>,
    ) -> Result<(), InfraError> {
        match ticket {
            Some(ticket) => ticket.check().map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: err.to_string(),
            })?,
            None => {
                nndesk_application::ensure_platform_security_effect_allowed().map_err(|err| {
                    InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: err.to_string(),
                    }
                })?
            }
        }
        if mode == PrivacyScreenMode::Off {
            self.resync_coordinator.cancel();
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "The macOS privacy layout transaction lock is poisoned".to_owned(),
            });
        };
        // After taking the layout serial lock, the ticket is checked before deciding whether to
        // begin: an expired ticket must not create/pollute the global lifecycle transaction.
        if let Some(ticket) = ticket
            && let Err(err) = ticket.check()
        {
            return Err(mac_privacy_ticket_error(err));
        }
        let now = std::time::Instant::now();
        let token = self
            .lifecycle()
            .lock()
            .map(|mut c| c.begin(mode, now))
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "The macOS privacy lifecycle lock is poisoned".to_owned(),
            })?;
        if mode == PrivacyScreenMode::Off {
            self.resync_coordinator.cancel();
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = PrivacyScreenMode::Off;
            }
            let _ = self.lifecycle().lock().map(|mut c| c.begin_all_recovery());
            let hide_res = hide_mac_privacy_curtain();
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            match hide_res {
                Ok(()) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    self.actual_cursor_hidden.store(false, Ordering::Release);
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.complete(token, Ok(PrivacyScreenMode::Off), now);
                    lc.note_recovery_attempt(Ok(()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = None;
                    }
                    record_mac_privacy_effect_outcome(ticket, false);
                    Ok(())
                }
                Err(err) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    let _ = lc.complete(token, Err(err.to_string()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = Some(err.to_string());
                    }
                    Err(err)
                }
            }
        } else {
            self.resync_coordinator.cancel();
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            let Some(ref sync_fn) = self.privacy_exclusion_sync else {
                let err = InfraError::Unsupported {
                    feature: "privacy_screen",
                    reason: "macOS privacy mode must be bound to the ScreenCapturer window exclusion coordinator so the black curtain is not captured into the stream"
                        .to_owned(),
                };
                // No native OS resource has been touched yet, so the uncommitted transaction must
                // be rolled back directly without lingering in RecoveryPending.
                if let Ok(mut f) = self.privacy_failure.lock() {
                    *f = Some(err.to_string());
                }
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(err);
            };
            let prior_slot_mode = self.privacy_screen_mode();
            let prior_mode = if prior_slot_mode != PrivacyScreenMode::Off {
                prior_slot_mode
            } else {
                self.lifecycle()
                    .lock()
                    .map(|c| c.effective_mode())
                    .unwrap_or(PrivacyScreenMode::Off)
            };
            let had_prior_active = prior_mode != PrivacyScreenMode::Off;
            let (window_ids, layout_epoch) = match prepare_mac_privacy_curtain_hidden(mode) {
                Ok(prepared) => prepared,
                Err(err) => {
                    if let Some(ticket) = ticket
                        && let Err(ticket_err) = ticket.check()
                    {
                        if let Ok(mut lifecycle) = self.lifecycle().lock() {
                            lifecycle.abort_uncommitted(token);
                        }
                        return Err(mac_privacy_ticket_error(ticket_err));
                    }
                    // A failed `prepare` has not created a valid transparent window, so the
                    // uncommitted transaction is likewise cancelled directly, avoiding a false
                    // RecoveryPending.
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = Some(err.to_string());
                    }
                    if let Ok(mut lifecycle) = self.lifecycle().lock() {
                        lifecycle.abort_uncommitted(token);
                    }
                    return Err(err);
                }
            };
            {
                let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            }
            if let Err(err) = sync_fn(&window_ids) {
                if let Some(ticket) = ticket
                    && let Err(ticket_err) = ticket.check()
                {
                    // The hidden curtain/hotkey has been created: on ticket invalidation this
                    // round's native resources must be rolled back and destroyed first, keeping
                    // RecoveryPending on failure.
                    self.rollback_stale_enable_after_prepare(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                    );
                    return Err(mac_privacy_ticket_error(ticket_err));
                }
                // If a newer topology generation took over while waiting for capture exclusion: the
                // old transaction is rolled back and the lifecycle wrapped up, never leaving
                // Enabling behind.
                if layout_epoch != current_mac_privacy_layout_epoch() {
                    let reason = "The layout generation advanced while macOS privacy mode was first being enabled; the old generation transaction was rolled back";
                    self.rollback_or_cleanup_enable_failure(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                        reason,
                    );
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("{reason}: {err}"),
                    });
                }
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    &err.to_string(),
                );
                return Err(err);
            }
            // The exclusion sync is an async wait window: after it returns the token and target
            // generation must be rechecked, and an expired ticket rolls back resources created this
            // round first.
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                let reason = "The layout generation was updated while macOS privacy mode was first being enabled; the old generation enable transaction was rolled back";
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    reason,
                );
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            let actual = match reveal_mac_privacy_curtain_effective_with_ticket(
                layout_epoch,
                mode,
                self.privacy_hide_cursor,
                ticket,
            ) {
                Ok(actual) => actual,
                Err(err) => {
                    let reveal_cancelled = matches!(
                        &err,
                        InfraError::SystemControl { action, .. }
                            if *action == "mac_privacy_reveal_cancelled"
                    );
                    let ticket_stale = ticket.is_some_and(|ticket| ticket.check().is_err());
                    if reveal_cancelled || ticket_stale {
                        // The ticket was found expired before the AppKit main thread reveal: the
                        // hidden curtain/hotkey is rolled back first, then the ticket error
                        // returned.
                        self.rollback_stale_enable_after_prepare(
                            layout_epoch,
                            token,
                            now,
                            had_prior_active,
                            prior_mode,
                        );
                        return Err(err);
                    }
                    if layout_epoch != current_mac_privacy_layout_epoch() {
                        let reason = "The layout generation advanced while macOS privacy mode was first being enabled; the failed reveal transaction was rolled back";
                        self.rollback_or_cleanup_enable_failure(
                            layout_epoch,
                            token,
                            now,
                            had_prior_active,
                            prior_mode,
                            reason,
                        );
                        return Err(InfraError::SystemControl {
                            action: "privacy_screen",
                            reason: format!("{reason}: {err}"),
                        });
                    }
                    self.rollback_or_cleanup_enable_failure(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                        &err.to_string(),
                    );
                    return Err(err);
                }
            };
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                // Ticket invalidated after reveal: the original active mode is restored or new
                // resources rolled back first; this ticket committed no global state, so the outer
                // Off compensation is not triggered.
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                let reason = "The layout generation was updated during the macOS privacy reveal; the old generation reveal transaction was rolled back";
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    reason,
                );
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            // If an emergency exit/target revocation happens during reveal, the layout is rolled
            // back and the curtain removed as compensation immediately, never committing a late
            // mode.
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            if let Some(ticket) = ticket
                && !ticket.is_compensating()
                && !ticket.try_commit_effect(actual != PrivacyScreenMode::Off)
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(
                    nndesk_application::AppError::InvalidState(
                        "The ticket expired before the security command was committed; the original macOS privacy mode was rolled back locally".to_owned(),
                    ),
                ));
            }
            let gamma_dark = actual == PrivacyScreenMode::MonitorPowerOff;
            self.actual_gamma_dark.store(gamma_dark, Ordering::Release);
            self.actual_cursor_hidden.store(
                self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                Ordering::Release,
            );
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = actual;
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            lc.activate_resource(PrivacyResource::CurtainWindows);
            if self.privacy_hide_cursor {
                lc.activate_resource(PrivacyResource::CursorHidden);
            }
            if actual == PrivacyScreenMode::MonitorPowerOff {
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            } else {
                lc.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
                lc.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
            }
            match lc.complete(token, Ok(actual), now) {
                PrivacyCompletionDecision::Applied {
                    phase: PrivacyLifecyclePhase::Active,
                    effective,
                } if effective != PrivacyScreenMode::Off => {
                    drop(lc);
                    if ticket.is_none() {
                        record_mac_privacy_effect_outcome(None, true);
                    }
                    Ok(())
                }
                _ => Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "The macOS privacy state after the reveal is unconfirmed".to_owned(),
                }),
            }
        }
    }

    fn lifecycle(&self) -> &Arc<Mutex<PrivacyLifecycleController>> {
        &self.privacy_lifecycle
    }

    /// When the ticket is invalidated after prepare/sync/reveal, the windows and hotkeys created
    /// this round are destroyed first; if rollback fails complete keeps RecoveryPending.
    fn rollback_stale_enable_after_prepare(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
        had_prior_active: bool,
        prior_mode: PrivacyScreenMode,
    ) {
        rollback_mac_privacy_layout(layout_epoch);
        if had_prior_active {
            match reveal_mac_privacy_curtain_effective(
                current_mac_privacy_layout_epoch(),
                prior_mode,
                self.privacy_hide_cursor,
            ) {
                Ok(actual) => {
                    self.actual_gamma_dark.store(
                        actual == PrivacyScreenMode::MonitorPowerOff,
                        Ordering::Release,
                    );
                    self.actual_cursor_hidden.store(
                        self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                        Ordering::Release,
                    );
                    if let Ok(mut mode) = self.active_privacy_mode.lock() {
                        *mode = actual;
                    }
                    if let Ok(mut failure) = self.privacy_failure.lock() {
                        *failure = None;
                    }
                    if let Ok(mut lifecycle) = self.lifecycle().lock() {
                        lifecycle.abort_uncommitted(token);
                    }
                }
                Err(err) => {
                    let reason = format!(
                        "Rolling back to the original macOS privacy mode after the ticket expired failed; restore responsibility is kept for the patrol: {err}"
                    );
                    self.mark_apply_failed(token, &reason, now);
                }
            }
            return;
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut failure) = self.privacy_failure.lock() {
                    *failure = None;
                }
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    lc.abort_uncommitted(token);
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                let reason = format!(
                    "The ticket expired and rolling back the newly created macOS privacy resources failed; restore responsibility is kept for the patrol: {err}"
                );
                self.mark_apply_failed(token, &reason, now);
            }
        }
    }

    /// Unified wrap-up after an enable/switch failure:
    /// when a privacy curtain was already active, `prior_mode` is restored first so the physical
    /// screen is never exposed even briefly, falling back to removing the curtain and resetting
    /// `active_privacy_mode` in sync;
    /// when a first enable fails and the curtain removal fully succeeds, resource recovery is
    /// confirmed immediately and `RecoveryPending` left, never locking the recovery state for no
    /// reason.
    fn rollback_or_cleanup_enable_failure(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
        had_prior_active: bool,
        prior_mode: PrivacyScreenMode,
        reason: &str,
    ) {
        rollback_mac_privacy_layout(layout_epoch);
        if had_prior_active {
            match reveal_mac_privacy_curtain_effective(
                current_mac_privacy_layout_epoch(),
                prior_mode,
                self.privacy_hide_cursor,
            ) {
                Ok(actual) => {
                    self.actual_gamma_dark.store(
                        actual == PrivacyScreenMode::MonitorPowerOff,
                        Ordering::Release,
                    );
                    self.actual_cursor_hidden.store(
                        self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                        Ordering::Release,
                    );
                    if let Ok(mut mode) = self.active_privacy_mode.lock() {
                        *mode = actual;
                    }
                    if let Ok(mut failure) = self.privacy_failure.lock() {
                        *failure = Some(reason.to_owned());
                    }
                    if let Ok(mut lc) = self.lifecycle().lock() {
                        if actual != PrivacyScreenMode::MonitorPowerOff {
                            lc.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
                            lc.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
                        }
                        lc.abort_uncommitted(token);
                    }
                    return;
                }
                Err(restore_err) => {
                    tracing::warn!(
                        "macOS 模式切换失败后回滚原防窥模式失败，转入全量撤幕：{restore_err}"
                    );
                }
            }
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut mode) = self.active_privacy_mode.lock() {
                    *mode = PrivacyScreenMode::Off;
                }
                if let Ok(mut f) = self.privacy_failure.lock() {
                    *f = Some(reason.to_owned());
                }
                let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::CcdWatchdog,
                ] {
                    lc.confirm_resource_recovered(resource);
                }
                let _ = lc.complete(token, Err(reason.to_owned()), now);
                if !lc.ledger().needs_cleanup_on_exit() {
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                let combined = format!("{reason}; removing the leftover curtain failed: {err}");
                self.mark_apply_failed(token, &combined, now);
                if let Ok(mut lc) = self.lifecycle().lock() {
                    lc.note_layout_failure(err.to_string(), now);
                }
            }
        }
    }

    fn mark_apply_failed(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        reason: &str,
        now: std::time::Instant,
    ) {
        let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
        let _ = lc.complete(token, Err(reason.to_owned()), now);
        if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some(reason.to_owned());
        }
    }

    /// Returns whether a two-phase enable generation is still the current valid command (the target
    /// is still not Off and the mode was not emergency reset).
    fn privacy_command_revoked(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
    ) -> bool {
        let lifecycle_ok = self
            .lifecycle()
            .lock()
            .map(|c| !mac_privacy_command_revoked(&c, token))
            .unwrap_or(false);
        !lifecycle_ok
    }

    /// Runs layout rollback, curtain removal and Gamma/cursor compensating restoration for a
    /// revoked enable transaction that already entered prepare/reveal.
    fn compensate_revoked_privacy_enable(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
    ) -> InfraError {
        rollback_mac_privacy_layout(layout_epoch);
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut mode) = self.active_privacy_mode.lock() {
                    *mode = PrivacyScreenMode::Off;
                }
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                }
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "The privacy command was revoked; the layout was rolled back and the late reveal was closed as compensation".to_owned(),
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                let reason = format!(
                    "The privacy command was revoked and the compensating curtain removal failed: {err}"
                );
                self.mark_apply_failed(token, &reason, now);
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason,
                }
            }
        }
    }

    /// The most recent privacy screen invalidation reason (for host ACKs and diagnostics to report
    /// faithfully).
    pub fn last_privacy_failure(&self) -> Option<String> {
        self.privacy_failure.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for MacPowerControl {
    /// When the instance is released it stops the topology retry thread, and if privacy is still
    /// active it automatically removes the curtain and restores Gamma/the cursor.
    fn drop(&mut self) {
        self.resync_coordinator.stop();
        if (self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit())
                .unwrap_or(true))
            && let Err(err) = hide_mac_privacy_curtain()
        {
            tracing::warn!("macOS 防窥控制器释放时撤除幕布失败，保留恢复责任：{err}");
        } else {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
        }
    }
}

impl HostPowerControlPort for MacPowerControl {
    /// Faithfully returns the privacy mode actually in effect (after degrading to a black curtain
    /// with zero displays it no longer falsely reports the physical screen as off).
    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        self.privacy_screen_mode()
    }

    /// Faithfully returns whether a topology generation change/recovery is in a pending
    /// invalidation state.
    fn privacy_recovery_pending(&self) -> bool {
        self.lifecycle()
            .lock()
            .map(|c| c.recovery_pending())
            .unwrap_or(true)
    }

    /// Closes leftover macOS privacy curtains, Gamma and cursors as a fallback by the real resource
    /// ledger (ignoring session boolean flags).
    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        self.resync_coordinator.cancel();
        let needs_cleanup = self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit() || c.recovery_pending())
                .unwrap_or(true);
        if !needs_cleanup {
            return Ok(());
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(AppError::from(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "The macOS privacy layout transaction lock is poisoned".to_owned(),
            }));
        };
        let now = std::time::Instant::now();
        if let Ok(mut guard) = self.active_privacy_mode.lock() {
            *guard = PrivacyScreenMode::Off;
        }
        let _ = self.lifecycle().lock().map(|mut c| {
            c.begin_all_recovery();
            let _ = c.force_target_off(
                "Fallback restore of macOS privacy resources on host exit",
                now,
            );
        });
        let hide_res = hide_mac_privacy_curtain();
        if hide_res.is_ok() {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
            if let Ok(mut lc) = self.lifecycle().lock() {
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::CcdWatchdog,
                ] {
                    lc.confirm_resource_recovered(resource);
                }
                let _ = lc.note_recovery_attempt(Ok(()), now);
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
        } else if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some("Fallback restore of the macOS privacy curtain on exit failed".to_owned());
        }
        hide_res.map_err(AppError::from)
    }

    /// Honestly reports the macOS host's supported capabilities and the live list of missing TCC
    /// permissions.
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        #[cfg(target_os = "macos")]
        {
            let mut caps = mac_host_capabilities(permissions.missing_permissions);
            caps.supports_system_audio = mute::supports_process_tap_runtime();
            caps.supports_virtual_display =
                crate::platform::mac_virtual_display::is_mac_virtual_display_supported();
            caps.supports_privacy_screen = self.privacy_exclusion_sync.is_some()
                && crate::platform::mac_privacy_curtain::is_mac_privacy_curtain_supported();
            let mute_probe = mute::probe_default_output_mute_support();
            caps.supports_host_mute = mute_probe.mode.supports_host_mute();
            tracing::info!(
                device_uid = %mute_probe.device_uid,
                device_name = %mute_probe.device_name,
                channel_count = mute_probe.channel_count,
                support_mode = ?mute_probe.mode,
                detail = ?mute_probe.detail,
                "macOS CoreAudio 默认输出静音能力探测"
            );
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            mac_host_capabilities(permissions.missing_permissions)
        }
    }

    /// Locks the screen, logs out, reboots or shuts down; for `SendCtrlAltDel`, which does not
    /// exist on macOS, it explicitly returns an unsupported error.
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "macOS does not support the Windows Ctrl+Alt+Del secure attention sequence"
                    .to_owned(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match action {
                RemotePowerAction::LockScreen => native::lock_screen(),
                RemotePowerAction::SignOut => native::sign_out(),
                RemotePowerAction::Restart => native::restart(),
                RemotePowerAction::Shutdown => native::shutdown(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_power_action",
                reason: format!(
                    "This is not macOS, so the macOS power action {action:?} cannot run"
                ),
            }))
        }
    }

    /// Toggles the macOS host privacy curtain (mapped to `BlackoutCurtain` / `Off` by default).
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// Fine-grained switching of the macOS host privacy mode (`Off` / `BlackoutCurtain` /
    /// `MonitorPowerOff` all-black Gamma real screen-off).
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// macOS has no safe physical input lock interface equivalent to Win32 `BlockInput`, so it
    /// honestly refuses instead of faking success.
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason:
                "macOS does not support system-level physical keyboard and mouse input locking yet"
                    .to_owned(),
        }))
    }

    /// Toggles the default output device mute through CoreAudio, recording the original state
    /// before the first mute for automatic restoration.
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute.set_muted(muted)
    }

    /// On disconnect, restores the macOS default audio output mute state from before the
    /// connection.
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.mute.restore()
    }

    /// Gives up the captured CoreAudio baseline when the user chooses not to restore remote sound
    /// settings after disconnecting, so `Drop` does not reverse-unmute.
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.mute.discard_saved_audio_state()
    }

    /// Enumerates the installed `.app` list under `/Applications` and `~/Applications`.
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(apps::list_mac_installed_apps())
    }

    /// Launches the target `.app` or executable non-blockingly through macOS `open`.
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(trimmed);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            cmd.spawn().map(|_| ()).map_err(|err| {
                AppError::from(InfraError::SystemControl {
                    action: "launch_remote_app",
                    reason: format!("macOS failed to launch app {name} ({trimmed}): {err}"),
                })
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "This is not macOS, so macOS open cannot be used to launch apps".to_owned(),
            }))
        }
    }

    /// Enumerates the macOS enhanced app directory V2.
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = apps::list_mac_installed_apps_v2().map_err(AppError::from)?;
        Ok(entries
            .into_iter()
            .map(|entry| AppCatalogEntryV2 {
                name: entry.name,
                english_name: entry.english_name,
                executable_path: entry.executable_path,
                icon_key: entry.icon_key,
                is_running: entry.is_running,
                window_titles: entry.window_titles,
            })
            .collect())
    }

    /// Runs macOS active window in-place adaptation or a full restore.
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
