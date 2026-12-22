//! Linux PipeWire/PulseAudio/ALSA host mute baseline and transaction control.
//!
//! @author kongweiguang

#[cfg(target_os = "linux")]
use std::{process::Command, sync::Mutex};

use nndesk_application::AppError;

#[cfg(target_os = "linux")]
use super::linux_dbus::run_command_checked;
use crate::error::InfraError;

/// Parses the `[MUTED]` marker in the output of `wpctl get-volume @DEFAULT_AUDIO_SINK@` (PipeWire
/// WirePlumber).
pub fn parse_wpctl_muted_output(stdout: &str) -> Option<bool> {
    let trimmed = stdout.trim();
    if !trimmed.starts_with("Volume:") {
        return None;
    }
    Some(trimmed.contains("[MUTED]"))
}

/// Strictly extracts the numeric object ID from `wpctl inspect @DEFAULT_AUDIO_SINK@`, for later
/// restoring the same sink.
/// WirePlumber versions output both `id 42, type ...` and `id: 42`, and a colon may appear in the
/// later type field.
pub fn parse_wpctl_inspect_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim().trim_start_matches('*').trim_start();
        let key_end = trimmed
            .find(|ch: char| ch == ':' || ch.is_whitespace())
            .unwrap_or(trimmed.len());
        if &trimmed[..key_end] != "id" {
            continue;
        }
        let value =
            trimmed[key_end..].trim_start_matches(|ch: char| ch == ':' || ch.is_whitespace());
        let id = value
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .next()
            .unwrap_or_default();
        if !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()) {
            return Some(id.to_owned());
        }
        return None;
    }
    None
}

/// Per-channel mute baseline of ALSA `amixer sget`; mixed left/right channels must be rejected
/// explicitly, never overwritten with a single bool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlsaMuteBaseline {
    Uniform(bool),
    Mixed,
    Invalid,
}

/// Parses `[on]` / `[off]` of each Playback channel in `amixer sget Master`, without treating
/// arbitrary substrings as state.
pub fn parse_amixer_mute_baseline(stdout: &str) -> AlsaMuteBaseline {
    let mut states = Vec::new();
    for line in stdout.lines() {
        let Some((channel, _)) = line.split_once(": Playback") else {
            continue;
        };
        if channel.trim().is_empty() {
            return AlsaMuteBaseline::Invalid;
        }
        // Every Playback channel must provide exactly one explicit state; a missing state cannot be
        // masked by readable values of other channels.
        let mut line_states = Vec::new();
        let mut rest = line;
        while let Some(start) = rest.find('[') {
            let Some(end) = rest[start + 1..].find(']') else {
                return AlsaMuteBaseline::Invalid;
            };
            let end = start + 1 + end;
            match &rest[start + 1..end] {
                "on" => line_states.push(false),
                "off" => line_states.push(true),
                _ => {}
            }
            rest = &rest[end + 1..];
        }
        if line_states.len() != 1 {
            return AlsaMuteBaseline::Invalid;
        }
        states.push(line_states[0]);
    }
    let Some(first) = states.first().copied() else {
        return AlsaMuteBaseline::Invalid;
    };
    if states.iter().all(|state| *state == first) {
        AlsaMuteBaseline::Uniform(first)
    } else {
        AlsaMuteBaseline::Mixed
    }
}

/// Parses the mute state in the output of `pactl get-sink-mute @DEFAULT_SINK@` (PulseAudio /
/// PipeWire-Pulse).
pub fn parse_pactl_muted_output(stdout: &str) -> Option<bool> {
    for line in stdout.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("mute") {
            continue;
        }
        return match value.trim().to_ascii_lowercase().as_str() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        };
    }
    None
}

/// Command line backend used for Linux default output mute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxAudioBackend {
    Wpctl,
    Pactl,
    Amixer,
}

/// Linux audio baseline recorded before first taking over: saves the backend, target sink
/// identifier and the exactly parsed original mute state,
/// writing back through the same backend and sink on restore, without relying on a default device
/// that may change later.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxAudioBaseline {
    pub backend: LinuxAudioBackend,
    pub sink: String,
    pub original_muted: bool,
}

/// Tracks the original state before taking over Linux host speaker mute, for automatic restoration
/// on `Drop`.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxMuteState {
    baseline: Option<LinuxAudioBaseline>,
    active: bool,
    /// A command may have partly taken effect; after failure the baseline must be kept and retries
    /// allowed, never short circuiting on the old active state.
    recovery_pending: bool,
}

/// Wraps the Linux audio baseline, command line transactions and Drop restoration in a separate
/// controller, so the power adapter does not pile up audio duties.
#[derive(Default)]
pub(super) struct AudioMuteController {
    #[cfg(target_os = "linux")]
    state: Mutex<LinuxMuteState>,
}

impl AudioMuteController {
    /// First captures and saves the full baseline read-only, then writes the same backend/sink; any
    /// failure keeps the pending restore responsibility.
    pub(super) fn set_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            if muted && state.active && !state.recovery_pending {
                return Ok(());
            }
            if !muted && !state.active && !state.recovery_pending {
                return Ok(());
            }
            let previous_active = state.active;
            if state.baseline.is_none() {
                if !muted {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "The Linux audio restore baseline is missing, so unmuting cannot be done safely".to_owned(),
                    }));
                }
                let baseline = capture_default_sink_baseline().map_err(AppError::from)?;
                state.baseline = Some(baseline);
            }
            let baseline = state.baseline.clone().ok_or_else(|| {
                AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason:
                        "The Linux audio baseline is missing, so retrying cannot be done safely"
                            .to_owned(),
                })
            })?;
            match set_sink_muted(&baseline.backend, &baseline.sink, muted) {
                Ok(()) => {
                    state.active = muted;
                    state.recovery_pending = false;
                    if !muted && !baseline.original_muted {
                        state.baseline = None;
                    }
                    Ok(())
                }
                Err(err) => {
                    state.active = muted || previous_active;
                    state.recovery_pending = true;
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "This is not Linux, so the PulseAudio/PipeWire default output mute cannot be controlled".to_owned(),
            }))
        }
    }

    /// Restores the baseline by the saved identity; on failure the snapshot is kept and marked
    /// pending restore for retries.
    pub(super) fn restore(&self) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            // Shares the same state lock with set_muted/discard, so a concurrent toggle during
            // restore cannot overwrite the baseline.
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            let Some(baseline) = state.baseline.clone() else {
                if state.recovery_pending {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "The Linux audio restore baseline is missing, so the suspend restore cannot finish".to_owned(),
                    }));
                }
                return Ok(());
            };
            match set_sink_muted(&baseline.backend, &baseline.sink, baseline.original_muted) {
                Ok(()) => {
                    state.baseline = None;
                    state.active = false;
                    state.recovery_pending = false;
                    Ok(())
                }
                Err(err) => {
                    state.recovery_pending = true;
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(())
        }
    }

    /// Explicitly releases the baseline when the user chooses not to restore after disconnecting.
    pub(super) fn discard(&self) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            state.baseline = None;
            state.active = false;
            state.recovery_pending = false;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
fn poisoned_error() -> AppError {
    AppError::from(InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "The Linux mute state lock is poisoned".to_owned(),
    })
}

impl Drop for AudioMuteController {
    /// Restores by the saved identity when the controller is destroyed; a discarded baseline does
    /// not reverse-unmute.
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Ok(mut state) = self.state.lock()
                && let Some(baseline) = state.baseline.take()
            {
                let _ = set_sink_muted(&baseline.backend, &baseline.sink, baseline.original_muted);
                state.active = false;
                state.recovery_pending = false;
            }
        }
    }
}

/// Discovers the default output backend and stable sink baseline read-only, preferring `wpctl`,
/// then `pactl`, and finally `amixer`.
/// Every branch returning `Ok(None)` has not run any write yet, so it can fall back cleanly; writes
/// run separately in the controller after the baseline is saved.
#[cfg(target_os = "linux")]
fn capture_default_sink_baseline() -> Result<LinuxAudioBaseline, InfraError> {
    if let Some(baseline) = try_wpctl_baseline()? {
        return Ok(baseline);
    }
    if let Some(baseline) = try_pactl_baseline()? {
        return Ok(baseline);
    }
    try_amixer_baseline()
}

/// Toggles the mute target state by the recorded exact backend and sink identifier, for restore,
/// unmute and retries after discard.
#[cfg(target_os = "linux")]
pub(super) fn set_sink_muted(
    backend: &LinuxAudioBackend,
    sink: &str,
    muted: bool,
) -> Result<(), InfraError> {
    match backend {
        LinuxAudioBackend::Wpctl => run_command_checked(
            "host_audio_mute",
            "wpctl",
            &["set-mute", sink, if muted { "1" } else { "0" }],
        ),
        LinuxAudioBackend::Pactl => run_command_checked(
            "host_audio_mute",
            "pactl",
            &["set-sink-mute", sink, if muted { "1" } else { "0" }],
        ),
        LinuxAudioBackend::Amixer => run_command_checked(
            "host_audio_mute",
            "amixer",
            &["sset", sink, if muted { "mute" } else { "unmute" }],
        ),
    }
}

/// Uses WirePlumber `wpctl` to first resolve the default alias to a numeric object ID, then reads
/// the same sink's mute state read-only.
#[cfg(target_os = "linux")]
fn try_wpctl_baseline() -> Result<Option<LinuxAudioBaseline>, InfraError> {
    let inspect = match Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let sink = parse_wpctl_inspect_id(&String::from_utf8_lossy(&inspect.stdout));
    let Some(sink) = sink else {
        return Ok(None);
    };
    let query = match Command::new("wpctl").args(["get-volume", &sink]).output() {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let previous = parse_wpctl_muted_output(&String::from_utf8_lossy(&query.stdout));
    let Some(previous) = previous else {
        return Ok(None);
    };
    Ok(Some(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Wpctl,
        sink,
        original_muted: previous,
    }))
}

/// Uses PulseAudio / PipeWire-Pulse `pactl` to resolve the default sink to a stable name, then
/// reads the mute state read-only.
#[cfg(target_os = "linux")]
fn try_pactl_baseline() -> Result<Option<LinuxAudioBaseline>, InfraError> {
    let default_sink = match Command::new("pactl").args(["get-default-sink"]).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(_) | Err(_) => return Ok(None),
    };
    if default_sink.is_empty() {
        return Ok(None);
    }
    let query = match Command::new("pactl")
        .args(["get-sink-mute", &default_sink])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let previous = parse_pactl_muted_output(&String::from_utf8_lossy(&query.stdout));
    let Some(previous) = previous else {
        return Ok(None);
    };
    Ok(Some(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Pactl,
        sink: default_sink,
        original_muted: previous,
    }))
}

/// Final fallback: uses ALSA `amixer` and strictly parses `[off]/[on]`, rejecting mixed or
/// incomplete channel baselines before writing.
#[cfg(target_os = "linux")]
fn try_amixer_baseline() -> Result<LinuxAudioBaseline, InfraError> {
    let sink = "Master";
    let query = Command::new("amixer")
        .args(["sget", sink])
        .output()
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Neither PipeWire/PulseAudio nor amixer is available: {err}"),
        })?;
    if !query.status.success() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "amixer failed to query the default audio output".to_owned(),
        });
    }
    let output = String::from_utf8_lossy(&query.stdout);
    let previous = match parse_amixer_mute_baseline(&output) {
        AlsaMuteBaseline::Uniform(muted) => muted,
        AlsaMuteBaseline::Mixed => {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "amixer left and right channel mute states differ; refusing to overwrite a mixed baseline with a single switch".to_owned(),
            });
        }
        AlsaMuteBaseline::Invalid => {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "The amixer output does not contain complete parseable Playback [on]/[off] channel states".to_owned(),
            });
        }
    };
    Ok(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Amixer,
        sink: sink.to_owned(),
        original_muted: previous,
    })
}
