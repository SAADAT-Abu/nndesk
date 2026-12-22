//! macOS CoreAudio/CoreFoundation native mute adapter: UID identity, real channel enumeration and
//! read/write transactions.
//!
//! @author kongweiguang

mod ffi;

use ffi::{
    K_AUDIO_DEVICE_PROPERTY_DEVICE_UID, K_AUDIO_DEVICE_PROPERTY_MUTE,
    K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT, K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
    K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, K_AUDIO_OBJECT_PROPERTY_NAME, address,
    default_output_device_id, get_cf_string_property, get_f32, get_u32, output_channel_count,
    property_readable_writable, translate_uid_to_device_id, write_channel,
};

use super::{
    HostMuteProbe, HostMuteSupportMode, MacAudioBaseline, MacAudioTransactionStatus,
    MacChannelValue, apply_mac_mute_transaction, decide_host_mute_support,
    is_valid_core_audio_device_uid, restore_mac_audio_transaction,
};
use crate::error::InfraError;

/// Chooses native mute, the volume scalar fallback or `Unsupported` from the real output channel
/// count and property read/write ability.
fn discover_mute_plan(device_id: u32, channel_count: u32) -> (HostMuteSupportMode, Vec<u32>) {
    let channel_elements: Vec<u32> = (1..=channel_count).collect();
    let per_channel_mute = !channel_elements.is_empty()
        && channel_elements.iter().all(|&element| {
            property_readable_writable(device_id, K_AUDIO_DEVICE_PROPERTY_MUTE, element)
        });
    let main_mute = property_readable_writable(
        device_id,
        K_AUDIO_DEVICE_PROPERTY_MUTE,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let per_channel_volume = !channel_elements.is_empty()
        && channel_elements.iter().all(|&element| {
            property_readable_writable(device_id, K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR, element)
        });
    let main_volume = property_readable_writable(
        device_id,
        K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mode = decide_host_mute_support(
        per_channel_mute || main_mute,
        per_channel_volume || main_volume,
    );
    let elements = match mode {
        HostMuteSupportMode::NativeMute if per_channel_mute => channel_elements.clone(),
        HostMuteSupportMode::NativeMute => vec![K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN],
        HostMuteSupportMode::VolumeScalarFallback if per_channel_volume => channel_elements,
        HostMuteSupportMode::VolumeScalarFallback => vec![K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN],
        HostMuteSupportMode::Unsupported => Vec::new(),
    };
    (mode, elements)
}

/// Reads the current value of a single element, refusing the change when the read fails (never
/// assuming unmuted by default).
fn read_baseline_value(
    device_id: u32,
    mode: HostMuteSupportMode,
    element: u32,
) -> Result<MacChannelValue, InfraError> {
    match mode {
        HostMuteSupportMode::NativeMute => {
            let addr = address(
                K_AUDIO_DEVICE_PROPERTY_MUTE,
                K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            );
            get_u32(device_id, &addr)
                .map(|raw| MacChannelValue::Mute(raw != 0))
                .map_err(|rc| InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "Failed to read the CoreAudio mute baseline (element={element}, OSStatus={rc})"
                    ),
                })
        }
        HostMuteSupportMode::VolumeScalarFallback => {
            let addr = address(
                K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
                K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            );
            get_f32(device_id, &addr)
                .map(MacChannelValue::VolumeScalar)
                .map_err(|rc| InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "Failed to read the CoreAudio volume scalar baseline (element={element}, OSStatus={rc})"
                    ),
                })
        }
        HostMuteSupportMode::Unsupported => Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The default output device does not support mute control".to_owned(),
        }),
    }
}

/// Reads the full current channel values on the same resolved device; any read failure happens
/// before writing.
fn capture_baseline_on_device(
    device_id: u32,
    device_uid: &str,
    device_name: &str,
    mode: HostMuteSupportMode,
    elements: &[u32],
) -> Result<MacAudioBaseline, InfraError> {
    let mut captured = Vec::with_capacity(elements.len());
    for element in elements {
        captured.push((*element, read_baseline_value(device_id, mode, *element)?));
    }
    Ok(MacAudioBaseline {
        device_uid: device_uid.to_owned(),
        device_name: device_name.to_owned(),
        mode,
        elements: captured,
    })
}

/// Builds the honest capability probe result for an invalid identity.
fn invalid_probe(detail: impl Into<String>) -> HostMuteProbe {
    HostMuteProbe {
        mode: HostMuteSupportMode::Unsupported,
        detail: Some(detail.into()),
        ..HostMuteProbe::default()
    }
}

/// Probes read-only the current default output device's mute support mode, device UID/name and real
/// channel count.
pub(super) fn probe_default_output_mute_support() -> HostMuteProbe {
    let device_id = match default_output_device_id() {
        Ok(id) => id,
        Err(err) => return invalid_probe(err.to_string()),
    };
    let device_uid = match get_cf_string_property(device_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID) {
        Ok(uid) => uid,
        Err(err) => return invalid_probe(err.to_string()),
    };
    let device_name =
        get_cf_string_property(device_id, K_AUDIO_OBJECT_PROPERTY_NAME).unwrap_or_default();
    if !is_valid_core_audio_device_uid(&device_uid) {
        return HostMuteProbe {
            device_uid,
            device_name,
            mode: HostMuteSupportMode::Unsupported,
            detail: Some(
                "The default output device's CoreAudio UID is empty or invalid, so a restorable mute capability cannot be confirmed".to_owned(),
            ),
            ..HostMuteProbe::default()
        };
    }
    if translate_uid_to_device_id(&device_uid).ok() != Some(device_id) {
        return HostMuteProbe {
            device_uid,
            device_name,
            mode: HostMuteSupportMode::Unsupported,
            detail: Some("The CoreAudio UID does not resolve back to the current device, so a restorable mute capability cannot be confirmed".to_owned()),
            ..HostMuteProbe::default()
        };
    }
    let channel_count = match output_channel_count(device_id) {
        Ok(count) => count,
        Err(err) => {
            return HostMuteProbe {
                device_uid,
                device_name,
                channel_count: 0,
                mode: HostMuteSupportMode::Unsupported,
                detail: Some(err.to_string()),
            };
        }
    };
    let (mode, _) = discover_mute_plan(device_id, channel_count);
    let detail = if mode.supports_host_mute() {
        None
    } else {
        Some(
            "The default output device has no readable and writable mute property or volume scalar"
                .to_owned(),
        )
    };
    HostMuteProbe {
        device_uid,
        device_name,
        channel_count,
        mode,
        detail,
    }
}

/// Captures the full baseline of the current default output device: verifies the stable UID first,
/// then reads every element value before changing anything.
pub(super) fn capture_default_output_baseline() -> Result<MacAudioBaseline, InfraError> {
    let device_id = default_output_device_id()?;
    let device_uid = get_cf_string_property(device_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)?;
    if !is_valid_core_audio_device_uid(&device_uid) {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The default output device's CoreAudio UID is empty or invalid, so a verifiable restore baseline cannot be built".to_owned(),
        });
    }
    if translate_uid_to_device_id(&device_uid)? != device_id {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The CoreAudio UID did not resolve back to the current default device; refusing to build a wrong restore baseline".to_owned(),
        });
    }
    let device_name =
        get_cf_string_property(device_id, K_AUDIO_OBJECT_PROPERTY_NAME).unwrap_or_default();
    let channel_count = output_channel_count(device_id)?;
    let (mode, elements) = discover_mute_plan(device_id, channel_count);
    if !mode.supports_host_mute() || elements.is_empty() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "The default output device ({device_name} / {device_uid}) exposes no readable and writable mute or volume control"
            ),
        });
    }
    capture_baseline_on_device(device_id, &device_uid, &device_name, mode, &elements)
}

/// Resolves the device by the stable UID saved in the baseline, reads the current values before
/// this transaction first, then switches to the mute target.
pub(super) fn apply_baseline_target(
    baseline: &MacAudioBaseline,
    muted: bool,
    status: &mut MacAudioTransactionStatus,
) -> Result<(), InfraError> {
    *status = MacAudioTransactionStatus::default();
    let device_id = translate_uid_to_device_id(&baseline.device_uid)?;
    status.device_resolved = true;
    let element_ids: Vec<u32> = baseline
        .elements
        .iter()
        .map(|(element, _)| *element)
        .collect();
    let current = capture_baseline_on_device(
        device_id,
        &baseline.device_uid,
        &baseline.device_name,
        baseline.mode,
        &element_ids,
    )?;
    apply_mac_mute_transaction(baseline, &current, muted, |element, value| {
        status.write_started = true;
        write_channel(device_id, element, value)
    })
}

/// Resolves the device by the stable UID saved in the baseline, reads the current values first,
/// then restores the original values element by element with transaction rollback support.
pub(super) fn restore_baseline(
    baseline: &MacAudioBaseline,
    status: &mut MacAudioTransactionStatus,
) -> Result<(), InfraError> {
    *status = MacAudioTransactionStatus::default();
    let device_id = translate_uid_to_device_id(&baseline.device_uid)?;
    status.device_resolved = true;
    let element_ids: Vec<u32> = baseline
        .elements
        .iter()
        .map(|(element, _)| *element)
        .collect();
    let current = capture_baseline_on_device(
        device_id,
        &baseline.device_uid,
        &baseline.device_name,
        baseline.mode,
        &element_ids,
    )?;
    restore_mac_audio_transaction(baseline, &current, |element, value| {
        status.write_started = true;
        write_channel(device_id, element, value)
    })
}
