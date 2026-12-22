//! Pure policy model and transaction helpers for macOS host mute (testable cross-platform, without
//! CoreAudio FFI).
//!
//! @author kongweiguang

use crate::error::InfraError;

/// Remote mute support mode of the default audio output device.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostMuteSupportMode {
    /// The device exposes a readable and writable native `kAudioDevicePropertyMute`.
    NativeMute,
    /// The device has no native mute property, falling back to the channel or master
    /// `kAudioDevicePropertyVolumeScalar`.
    VolumeScalarFallback,
    /// The device exposes no readable and writable mute/volume control, honestly declaring it
    /// unsupported.
    #[default]
    Unsupported,
}

impl HostMuteSupportMode {
    /// Returns whether this mode really supports remote mute.
    pub const fn supports_host_mute(self) -> bool {
        !matches!(self, Self::Unsupported)
    }
}

/// Pure capability decision: the native mute property first, then the volume scalar fallback; when
/// neither is available it honestly returns `Unsupported`.
pub const fn decide_host_mute_support(
    has_native_mute: bool,
    has_volume_scalar: bool,
) -> HostMuteSupportMode {
    if has_native_mute {
        HostMuteSupportMode::NativeMute
    } else if has_volume_scalar {
        HostMuteSupportMode::VolumeScalarFallback
    } else {
        HostMuteSupportMode::Unsupported
    }
}

/// Read-only mute capability probe result of the default output device (for capability reporting
/// and diagnostic logs).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostMuteProbe {
    pub device_uid: String,
    pub device_name: String,
    pub channel_count: u32,
    pub mode: HostMuteSupportMode,
    pub detail: Option<String>,
}

/// Raw baseline value of a single CoreAudio control element.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MacChannelValue {
    Mute(bool),
    VolumeScalar(f32),
}

/// The full device baseline captured before a mute takeover (identifying the device by stable UID,
/// never relying on a default device that may switch later).
#[derive(Clone, Debug, PartialEq)]
pub struct MacAudioBaseline {
    pub device_uid: String,
    pub device_name: String,
    pub mode: HostMuteSupportMode,
    /// `(element_id, baseline_value)`, covering every real output channel or master element
    /// enumerated from StreamConfiguration.
    pub elements: Vec<(u32, MacChannelValue)>,
}

impl MacAudioBaseline {
    /// Whether after a manual unmute it is back at the baseline so the restore snapshot can be
    /// released (when native mute was originally on it must be kept for restoration on disconnect).
    pub fn can_clear_after_unmute(&self) -> bool {
        match self.mode {
            HostMuteSupportMode::NativeMute => self
                .elements
                .iter()
                .all(|(_, value)| matches!(value, MacChannelValue::Mute(false))),
            HostMuteSupportMode::VolumeScalarFallback => true,
            HostMuteSupportMode::Unsupported => true,
        }
    }
}

/// The stage this CoreAudio transaction reached, for the caller to decide whether to reprobe the
/// default device after failure.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacAudioTransactionStatus {
    pub device_resolved: bool,
    pub write_started: bool,
}

impl MacAudioTransactionStatus {
    /// When the UID has not been resolved yet and no write happened, the saved old UID is not worth
    /// retrying.
    pub const fn should_reprobe_default_device(self) -> bool {
        !self.device_resolved && !self.write_started
    }
}

/// Decides whether to drop the old UID and reprobe the default device after a mute toggle failure.
/// When no mute is held yet, any zero-write failure can safely reprobe; when a mute is held only a
/// UID resolution failure may clear it,
/// and read failures still keep the baseline, so the restore responsibility is not deleted by
/// mistake.
pub const fn should_reprobe_mac_default_after_set_failure(
    status: MacAudioTransactionStatus,
    previous_active: bool,
) -> bool {
    status.should_reprobe_default_device() || (!status.write_started && !previous_active)
}

/// A CoreAudio restore identity must be a non-empty stable UID without control characters, and an
/// empty UID cannot pose as a restorable device.
pub fn is_valid_core_audio_device_uid(uid: &str) -> bool {
    let trimmed = uid.trim();
    !trimmed.is_empty() && trimmed.len() <= 512 && !trimmed.chars().any(|ch| ch.is_control())
}

/// Builds a StreamConfiguration parse error, uniformly using the system control error
/// classification.
fn stream_configuration_error(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "host_audio_mute",
        reason: reason.into(),
    }
}

/// Reads little-endian native integers by the `io_size` CoreAudio actually returned, never reading
/// the zero-filled tail of the buffer.
fn read_stream_u32(bytes: &[u8], start: usize) -> Result<u32, InfraError> {
    let raw: [u8; 4] = bytes
        .get(start..start.saturating_add(4))
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| {
            stream_configuration_error("The CoreAudio StreamConfiguration buffer is truncated")
        })?;
    Ok(u32::from_ne_bytes(raw))
}

/// Validates and parses the whole AudioBufferList; `io_size` is the byte count CoreAudio actually
/// returned on the second call.
/// Every buffer's full stride must fall within that actual byte span, and count overflow and short
/// replies are explicitly rejected.
pub fn parse_stream_configuration_channel_count(
    bytes: &[u8],
    io_size: usize,
    buffer_offset: usize,
    buffer_stride: usize,
) -> Result<u32, InfraError> {
    if io_size < 4 || io_size > bytes.len() || buffer_offset < 4 || buffer_stride < 4 {
        return Err(stream_configuration_error(
            "Invalid CoreAudio StreamConfiguration actual byte range",
        ));
    }
    let valid = &bytes[..io_size];
    let buffer_count = usize::try_from(read_stream_u32(valid, 0)?).map_err(|_| {
        stream_configuration_error("CoreAudio StreamConfiguration count overflowed")
    })?;
    let buffers_size = buffer_count.checked_mul(buffer_stride).ok_or_else(|| {
        stream_configuration_error("CoreAudio StreamConfiguration byte count overflowed")
    })?;
    let required_size = buffer_offset.checked_add(buffers_size).ok_or_else(|| {
        stream_configuration_error("CoreAudio StreamConfiguration offset overflowed")
    })?;
    if required_size > io_size {
        return Err(stream_configuration_error(
            "Short CoreAudio StreamConfiguration reply; refusing to read the zero-padded tail",
        ));
    }
    let mut channels = 0u32;
    for index in 0..buffer_count {
        let start = buffer_offset + index * buffer_stride;
        // required_size has already proven the full stride is available; a bounded read is used
        // again here so future layout changes cannot introduce out-of-bounds access.
        let count = read_stream_u32(valid, start)?;
        channels = channels.checked_add(count).ok_or_else(|| {
            stream_configuration_error("CoreAudio total output channel count overflowed")
        })?;
    }
    if channels == 0 {
        return Err(stream_configuration_error(
            "The default audio output device has no usable output channels",
        ));
    }
    Ok(channels)
}

/// Checks that the target and the pre-transaction snapshot describe the same device and the same
/// complete set of channels, rejecting any mismatch before writing.
fn validate_mac_transaction_baselines(
    target: &MacAudioBaseline,
    current: &MacAudioBaseline,
) -> Result<(), InfraError> {
    if target.mode == HostMuteSupportMode::Unsupported
        || current.mode == HostMuteSupportMode::Unsupported
        || target.mode != current.mode
        || target.device_uid != current.device_uid
        || target.elements.is_empty()
        || target.elements.len() != current.elements.len()
        || target
            .elements
            .iter()
            .zip(&current.elements)
            .any(|((target_id, _), (current_id, _))| target_id != current_id)
    {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The macOS audio transaction target does not match the pre-transaction channel baseline; refusing to write".to_owned(),
        });
    }
    Ok(())
}

/// Generic channel transaction: target values are separate from current values before the
/// transaction, and any write failure rolls back to the values **from before this transaction**.
pub fn apply_mac_value_transaction(
    target: &MacAudioBaseline,
    current: &MacAudioBaseline,
    mut write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    validate_mac_transaction_baselines(target, current)?;
    let mut applied: Vec<(u32, MacChannelValue)> = Vec::with_capacity(current.elements.len());
    for ((element, target_value), (_, current_value)) in
        target.elements.iter().zip(&current.elements)
    {
        match write(*element, *target_value) {
            Ok(()) => applied.push((*element, *current_value)),
            Err(write_err) => {
                let mut rollback_errors = Vec::new();
                if target_value != current_value
                    && let Err(err) = write(*element, *current_value)
                {
                    rollback_errors.push(format!("element {element}: {err}"));
                }
                for (applied_element, applied_value) in applied.iter().rev() {
                    if let Err(err) = write(*applied_element, *applied_value) {
                        rollback_errors.push(format!("element {applied_element}: {err}"));
                    }
                }
                let reason = if rollback_errors.is_empty() {
                    format!(
                        "Failed to set the macOS default output mute (element={element}): {write_err} (rolled back to the pre-transaction state)"
                    )
                } else {
                    format!(
                        "Failed to set the macOS default output mute (element={element}): {write_err}; rolling back some channels also failed: {}",
                        rollback_errors.join("; ")
                    )
                };
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason,
                });
            }
        }
    }
    Ok(())
}

/// Runs a mute/unmute transaction: the unmute volume target comes from the session baseline, while
/// a failure rollback uses the current snapshot from before the transaction.
pub fn apply_mac_mute_transaction(
    restore_baseline: &MacAudioBaseline,
    current_baseline: &MacAudioBaseline,
    muted: bool,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let mut target = restore_baseline.clone();
    for (_, value) in &mut target.elements {
        *value = match (restore_baseline.mode, *value, muted) {
            (HostMuteSupportMode::NativeMute, _, muted) => MacChannelValue::Mute(muted),
            (HostMuteSupportMode::VolumeScalarFallback, _, true) => {
                MacChannelValue::VolumeScalar(0.0)
            }
            (HostMuteSupportMode::VolumeScalarFallback, original, false) => original,
            (HostMuteSupportMode::Unsupported, _, _) => {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "The default output device exposes no readable and writable mute or volume control".to_owned(),
                });
            }
        };
    }
    apply_mac_value_transaction(&target, current_baseline, write)
}

/// For old callers; new code should pass separate session baseline and pre-transaction snapshots
/// and call `apply_mac_mute_transaction`.
pub fn apply_mac_mute_targets(
    baseline: &MacAudioBaseline,
    muted: bool,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    apply_mac_mute_transaction(baseline, baseline, muted, write)
}

/// Disconnect restoration also rolls back with the same pre-transaction snapshot, so a partial
/// restore does not leave mixed channel states.
pub fn restore_mac_audio_transaction(
    restore_baseline: &MacAudioBaseline,
    current_baseline: &MacAudioBaseline,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    apply_mac_value_transaction(restore_baseline, current_baseline, write)
}

/// Writes back the full baseline element by element, continuing with the remaining elements when
/// one fails and returning a summary, restoring the device to its original state as far as
/// possible.
/// This is the old interface compatibility implementation; the production restore path uses
/// `restore_mac_audio_transaction`.
pub fn restore_mac_audio_baseline(
    baseline: &MacAudioBaseline,
    mut write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let mut errors = Vec::new();
    for (element, original) in &baseline.elements {
        if let Err(err) = write(*element, *original) {
            errors.push(format!("element {element}: {err}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to restore the macOS output baseline: {}",
                errors.join("; ")
            ),
        })
    }
}
