//! macOS screen-off/sleep inhibitor (IOKit `IOPMAssertion`).
//!
//! Design trade-off: `MacSleepInhibitor` forcibly releases the held assertion handle on `Drop`, so
//! after an abnormal process exit
//! the system is not kept from screen-off and sleep for long; `set_inhibited` is strictly
//! idempotent, and repeated calls do not leak assertion IDs.
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{AppError, ports::system::SleepInhibitPort};

use crate::error::InfraError;
#[cfg(target_os = "macos")]
use crate::platform::mac_power::native as mac_impl;

/// macOS `IOPMAssertionCreateWithName` assertion type name preventing display idle sleep.
pub const MAC_ASSERTION_TYPE_DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";

/// macOS `IOPMAssertionCreateWithName` assertion type name preventing system idle sleep.
pub const MAC_ASSERTION_TYPE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

/// Maximum recommended length (bytes) of the assertion description string by Apple IOKit.
const MAC_ASSERTION_REASON_MAX_LEN: usize = 128;

/// Cleans and truncates the reason text passed to IOKit `IOPMAssertionCreateWithName` (removing
/// control characters, defaulting empty values, capped at 128 characters).
pub fn sanitize_mac_assertion_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAC_ASSERTION_REASON_MAX_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "NNDesk remote desktop session active".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Internal assertion state of macOS screen-off/sleep inhibition.
#[derive(Default)]
struct MacSleepState {
    inhibited: bool,
    #[cfg(target_os = "macos")]
    display_assertion_id: Option<u32>,
    #[cfg(target_os = "macos")]
    system_assertion_id: Option<u32>,
    #[cfg(target_os = "macos")]
    user_activity_assertion_id: Option<u32>,
}

/// Sleep inhibitor based on native macOS `IOKit` `IOPMAssertionCreateWithName` /
/// `IOPMAssertionRelease`.
#[derive(Default)]
pub struct MacSleepInhibitor {
    state: Mutex<MacSleepState>,
}

impl MacSleepInhibitor {
    /// Builds the default macOS sleep inhibitor.
    pub fn new() -> Self {
        Self::default()
    }
}

impl SleepInhibitPort for MacSleepInhibitor {
    /// Turns the macOS screen-off and sleep inhibition power assertions on or off (strictly
    /// idempotent, repeated calls do not leak assertion IDs).
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "mac_sleep_inhibit",
                    reason: "The macOS sleep-prevention state lock is poisoned".to_owned(),
                })
            })?;
            if inhibited == state.inhibited {
                return Ok(());
            }
            if inhibited {
                let safe_reason = sanitize_mac_assertion_reason(reason);
                // `PreventUserIdleDisplaySleep` alone does not light up a display that is already
                // off; when an inbound connection enables sleep inhibition it also calls
                // `IOPMAssertionDeclareUserActivity` to actively wake the screen-off macOS display
                // immediately.
                let wake_id = mac_impl::declare_user_activity(&safe_reason).ok();
                let display_id =
                    mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_DISPLAY_SLEEP, &safe_reason)
                        .map_err(|err| {
                        if let Some(id) = wake_id {
                            let _ = mac_impl::release_pm_assertion(id);
                        }
                        AppError::from(err)
                    })?;
                match mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_SYSTEM_SLEEP, &safe_reason) {
                    Ok(system_id) => {
                        state.display_assertion_id = Some(display_id);
                        state.system_assertion_id = Some(system_id);
                        state.user_activity_assertion_id = wake_id;
                        state.inhibited = true;
                        Ok(())
                    }
                    Err(err) => {
                        let _ = mac_impl::release_pm_assertion(display_id);
                        if let Some(id) = wake_id {
                            let _ = mac_impl::release_pm_assertion(id);
                        }
                        Err(AppError::from(err))
                    }
                }
            } else {
                let mut errors = Vec::new();
                if let Some(id) = state.user_activity_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                if let Some(id) = state.display_assertion_id.take()
                    && let Err(err) = mac_impl::release_pm_assertion(id)
                {
                    errors.push(err.to_string());
                }
                if let Some(id) = state.system_assertion_id.take()
                    && let Err(err) = mac_impl::release_pm_assertion(id)
                {
                    errors.push(err.to_string());
                }
                state.inhibited = false;
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(AppError::from(InfraError::SystemControl {
                        action: "mac_sleep_inhibit",
                        reason: errors.join("; "),
                    }))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (
                &self.state,
                inhibited,
                sanitize_mac_assertion_reason(reason),
            );
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_sleep_inhibit",
                reason:
                    "This is not macOS, so IOKit IOPMAssertion sleep prevention is not supported"
                        .to_owned(),
            }))
        }
    }

    /// Returns whether an active macOS sleep inhibition assertion is currently held.
    fn is_inhibited(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.inhibited)
            .unwrap_or(false)
    }
}

impl Drop for MacSleepInhibitor {
    /// Releases every held `IOPMAssertion` handle automatically on destruction, so normal macOS
    /// screen-off and sleep are not prevented.
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.state.lock() {
                if let Some(id) = state.user_activity_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                if let Some(id) = state.display_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                if let Some(id) = state.system_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                state.inhibited = false;
            }
        }
    }
}
