//! macOS default audio output mute control (CoreAudio) and Process Tap runtime capability probing.
//!
//! Design trade-offs:
//! - capability reporting must only probe read-only whether the current default output device has a
//!   readable and writable native mute property or volume scalar fallback,
//!   no longer blindly reporting `supports_host_mute = true`;
//! - before taking over, the full baseline is read by the stable device UID and the real
//!   StreamConfiguration channel list, and any read failure refuses the change;
//! - restoration re-resolves the `AudioDeviceID` by the saved device UID, never blindly changing
//!   the current default device;
//! - a multichannel write failure rolls back the written channels immediately; after
//!   `discard_saved_audio_state()` releases the snapshot, `Drop` no longer reverse-unmutes.
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
mod core_audio;
mod mute_policy;

pub use mute_policy::{
    HostMuteProbe, HostMuteSupportMode, MacAudioBaseline, MacAudioTransactionStatus,
    MacChannelValue, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    parse_stream_configuration_channel_count, restore_mac_audio_baseline,
    restore_mac_audio_transaction, should_reprobe_mac_default_after_set_failure,
};

use nndesk_application::AppError;

use crate::error::InfraError;

/// Tracks the full baseline before taking over macOS host speaker mute, for restoration and
/// automatic `Drop` restore.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMuteState {
    baseline: Option<MacAudioBaseline>,
    active: bool,
    /// The last transaction may have written partially, so the baseline must be kept and retries
    /// allowed, never short circuiting on the ordinary idempotent state.
    recovery_pending: bool,
}

/// macOS host default output mute controller (with full device baseline memory from before
/// takeover).
#[derive(Default)]
pub(super) struct MacHostMute {
    #[cfg(target_os = "macos")]
    state: Mutex<MacMuteState>,
}

impl MacHostMute {
    /// Toggles the default output device mute through CoreAudio, recording the full UID/channel
    /// baseline before the first mute for restoration.
    pub(super) fn set_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            if muted && state.active && !state.recovery_pending {
                return Ok(());
            }
            if !muted && !state.active && !state.recovery_pending {
                return Ok(());
            }
            let previous_active = state.active;
            if muted && state.baseline.is_none() {
                let baseline =
                    core_audio::capture_default_output_baseline().map_err(AppError::from)?;
                state.baseline = Some(baseline);
            }
            let Some(baseline) = state.baseline.clone() else {
                return Err(AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "The macOS default output mute baseline is missing, so retrying cannot be done safely".to_owned(),
                }));
            };
            let mut status = MacAudioTransactionStatus::default();
            match core_audio::apply_baseline_target(&baseline, muted, &mut status) {
                Ok(()) => {
                    state.active = muted;
                    state.recovery_pending = false;
                    if !muted && baseline.can_clear_after_unmute() {
                        state.baseline = None;
                    }
                    Ok(())
                }
                Err(err) => {
                    if should_reprobe_mac_default_after_set_failure(status, previous_active) {
                        // With zero writes and no mute currently held it may reprobe; when held,
                        // only a UID resolution failure clears the old baseline.
                        state.baseline = None;
                        state.active = false;
                        state.recovery_pending = false;
                    } else {
                        // Read failures or writes already started both conservatively keep the
                        // restore responsibility, never treating a partial transaction as success.
                        state.recovery_pending = true;
                        if status.write_started {
                            state.active = muted || previous_active;
                        }
                    }
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "This is not macOS, so the CoreAudio default output mute cannot be used"
                    .to_owned(),
            }))
        }
    }

    /// On disconnect, restores the original mute state by the saved device UID and channel baseline
    /// (succeeding idempotently when not taken over);
    /// a restore failure keeps the baseline for retries, never falsely reporting success.
    pub(super) fn restore(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            // Shares the state lock with set_muted/discard, so a concurrent toggle during restore
            // cannot overwrite the baseline.
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            let previous_active = state.active;
            let Some(baseline) = state.baseline.clone() else {
                if state.recovery_pending {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "The macOS audio restore baseline is missing, so the suspend restore cannot finish".to_owned(),
                    }));
                }
                return Ok(());
            };
            let mut status = MacAudioTransactionStatus::default();
            match core_audio::restore_baseline(&baseline, &mut status) {
                Ok(()) => {
                    state.baseline = None;
                    state.active = false;
                    state.recovery_pending = false;
                    Ok(())
                }
                Err(err) => {
                    if status.should_reprobe_default_device() {
                        state.baseline = None;
                        state.active = false;
                        state.recovery_pending = false;
                    } else {
                        state.active = previous_active;
                        state.recovery_pending = true;
                    }
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }

    /// When the user chooses "do not restore remote sound settings after disconnect" the baseline
    /// snapshot is released, making sure `Drop` does not reverse-unmute a deliberately kept mute.
    pub(super) fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            state.baseline = None;
            state.active = false;
            state.recovery_pending = false;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }
}

impl Drop for MacHostMute {
    /// On destruction restores the mute state by the saved device UID and full channel baseline, so
    /// the host is not muted forever and another default device is not changed by mistake.
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.state.lock()
                && let Some(baseline) = state.baseline.take()
            {
                let mut status = MacAudioTransactionStatus::default();
                if let Err(err) = core_audio::restore_baseline(&baseline, &mut status) {
                    tracing::warn!("macOS 宿主机静音退出兜底恢复失败：{err}");
                }
                state.active = false;
                state.recovery_pending = false;
            }
        }
    }
}

/// Probes read-only whether the current default output device supports native mute or a volume
/// scalar fallback (with no write side effects).
pub fn probe_default_output_mute_support() -> HostMuteProbe {
    #[cfg(target_os = "macos")]
    {
        core_audio::probe_default_output_mute_support()
    }
    #[cfg(not(target_os = "macos"))]
    {
        HostMuteProbe {
            device_uid: String::new(),
            device_name: String::new(),
            channel_count: 0,
            mode: HostMuteSupportMode::Unsupported,
            detail: Some(
                "This is not macOS, so CoreAudio output devices cannot be probed".to_owned(),
            ),
        }
    }
}

/// Builds the mute state lock poisoning error.
#[cfg(target_os = "macos")]
fn poisoned_error() -> AppError {
    AppError::from(InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "The macOS mute state lock is poisoned".to_owned(),
    })
}

/// Detects whether the running macOS version supports CoreAudio Process Tap (macOS 14.2+).
#[cfg(target_os = "macos")]
pub(super) fn supports_process_tap_runtime() -> bool {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `sysctlbyname("kern.osproductversion")` is a read-only system version query.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    let end = buf[..len.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(len.min(buf.len()));
    let Ok(text) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    let mut parts = text.trim().split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok());
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    matches!(major, Some(m) if m > 14 || (m == 14 && minor >= 2))
}
