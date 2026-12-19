//! macOS CoreAudio/CoreFoundation 原生静音适配：UID 身份、真实通道枚举与读写事务。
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

/// 根据真实输出通道数与属性可读写性选择原生静音、音量标量回退或 `Unsupported`。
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

/// 读取单个元素当前值，读取失败即拒绝修改（绝不默认假设未静音）。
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
                        "读取 CoreAudio 静音基线失败（element={element}, OSStatus={rc}）"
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
                        "读取 CoreAudio 音量标量基线失败（element={element}, OSStatus={rc}）"
                    ),
                })
        }
        HostMuteSupportMode::Unsupported => Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "默认输出设备不支持静音控制".to_owned(),
        }),
    }
}

/// 在已解析的同一设备上完整读取当前通道值；任何读取失败都发生在写入之前。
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

/// 构造身份无效时的诚实能力探测结果。
fn invalid_probe(detail: impl Into<String>) -> HostMuteProbe {
    HostMuteProbe {
        mode: HostMuteSupportMode::Unsupported,
        detail: Some(detail.into()),
        ..HostMuteProbe::default()
    }
}

/// 只读探测当前默认输出设备静音支持模式、设备 UID/名称与真实通道数。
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
                "默认输出设备的 CoreAudio UID 为空或无效，无法确认可恢复静音能力".to_owned(),
            ),
            ..HostMuteProbe::default()
        };
    }
    if translate_uid_to_device_id(&device_uid).ok() != Some(device_id) {
        return HostMuteProbe {
            device_uid,
            device_name,
            mode: HostMuteSupportMode::Unsupported,
            detail: Some("CoreAudio UID 无法解析回当前设备，无法确认可恢复静音能力".to_owned()),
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
        Some("默认输出设备无可读可写的静音属性或音量标量".to_owned())
    };
    HostMuteProbe {
        device_uid,
        device_name,
        channel_count,
        mode,
        detail,
    }
}

/// 捕获当前默认输出设备的完整基线：先验证稳定 UID，再在修改前读取全部元素值。
pub(super) fn capture_default_output_baseline() -> Result<MacAudioBaseline, InfraError> {
    let device_id = default_output_device_id()?;
    let device_uid = get_cf_string_property(device_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)?;
    if !is_valid_core_audio_device_uid(&device_uid) {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "默认输出设备的 CoreAudio UID 为空或无效，无法建立可验证恢复基线".to_owned(),
        });
    }
    if translate_uid_to_device_id(&device_uid)? != device_id {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "CoreAudio UID 未解析回当前默认设备，拒绝建立错误恢复基线".to_owned(),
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
                "默认输出设备（{device_name} / {device_uid}）未暴露可读可写的静音或音量控制"
            ),
        });
    }
    capture_baseline_on_device(device_id, &device_uid, &device_name, mode, &elements)
}

/// 按基线保存的稳定 UID 解析设备，先读取本次事务前当前值，再执行静音目标切换。
pub(super) fn apply_baseline_target(
    baseline: &MacAudioBaseline,
    muted: bool,
    status: &mut MacAudioTransactionStatus,
) -> Result<(), InfraError> {
    *status = MacAudioTransactionStatus::default();
    let device_id = match translate_uid_to_device_id(&baseline.device_uid) {
        Ok(id) => {
            status.device_resolved = true;
            id
        }
        Err(err) => return Err(err),
    };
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

/// 按基线保存的稳定 UID 解析设备，先读取当前值，再逐元素恢复原值并支持事务回滚。
pub(super) fn restore_baseline(
    baseline: &MacAudioBaseline,
    status: &mut MacAudioTransactionStatus,
) -> Result<(), InfraError> {
    *status = MacAudioTransactionStatus::default();
    let device_id = match translate_uid_to_device_id(&baseline.device_uid) {
        Ok(id) => {
            status.device_resolved = true;
            id
        }
        Err(err) => return Err(err),
    };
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
