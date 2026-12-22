//! Windows 默认渲染端点音频静音的稳定身份捕获、事务切换与恢复。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::ptr;

use windows::{
    Win32::{
        Media::Audio::{
            ERole, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator,
            eConsole, eMultimedia, eRender,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance},
    },
    core::PCWSTR,
};

use super::win_power_win32::{ComInitGuard, OwnedCoTaskMem, to_wide_null};
use crate::{
    error::InfraError,
    platform::win_power_backend::{
        HostAudioMuteBaseline, apply_host_mute_endpoints, dedup_host_audio_endpoints,
    },
};

struct RenderEndpointTarget {
    endpoint_id: String,
    volume: IAudioEndpointVolume,
    original_muted: bool,
}

/// 读取指定角色默认渲染端点的稳定 ID、音量控制接口与原静音态（纯读操作，不产生写副作用）。
fn resolve_render_role_endpoint(
    enumerator: &IMMDeviceEnumerator,
    role: ERole,
    role_label: &'static str,
) -> Result<RenderEndpointTarget, InfraError> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.map_err(|err| {
        InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Failed to get the {role_label} default audio output device: {err}"),
        }
    })?;
    let id_ptr = unsafe { device.GetId() }.map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("Failed to read the {role_label} default audio output device ID: {err}"),
    })?;
    let id_guard = OwnedCoTaskMem(id_ptr);
    let endpoint_id =
        unsafe { id_guard.0.to_string() }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Failed to parse the {role_label} audio endpoint ID string: {err}"),
        })?;
    if endpoint_id.trim().is_empty() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("The {role_label} default audio output endpoint ID is empty"),
        });
    }
    let volume: IAudioEndpointVolume =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Failed to activate the {role_label} IAudioEndpointVolume: {err}"),
        })?;
    let original_muted = unsafe { volume.GetMute() }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Failed to read the {role_label} speaker mute state: {err}"),
        })?
        .as_bool();
    Ok(RenderEndpointTarget {
        endpoint_id,
        volume,
        original_muted,
    })
}

/// 枚举 `eConsole` 与 `eMultimedia` 默认渲染端点并按端点 ID 去重，读取全部原态后再允许任何写入。
fn collect_render_endpoint_targets(
    enumerator: &IMMDeviceEnumerator,
) -> Result<Vec<RenderEndpointTarget>, InfraError> {
    let mut targets: Vec<RenderEndpointTarget> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (role, label) in [(eConsole, "eConsole"), (eMultimedia, "eMultimedia")] {
        match resolve_render_role_endpoint(enumerator, role, label) {
            Ok(target) => {
                if !targets
                    .iter()
                    .any(|existing| existing.endpoint_id == target.endpoint_id)
                {
                    targets.push(target);
                }
            }
            Err(err) => errors.push(err.to_string()),
        }
    }
    if !errors.is_empty() {
        // 任一角色基线不完整都必须中止，不能只静音成功读取的半个端点集合。
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "The default render audio endpoint baseline is incomplete: {}",
                errors.join("; ")
            ),
        });
    }
    if targets.is_empty() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "No usable default audio output endpoint was found".to_owned(),
        });
    }
    Ok(targets)
}

/// 持有完整端点快照及其 COM 生存期；字段按 targets → enumerator → COM guard 的顺序释放。
struct RenderEndpointSnapshot {
    targets: Vec<RenderEndpointTarget>,
    _enumerator: IMMDeviceEnumerator,
    _com_guard: ComInitGuard,
}

/// 只读枚举并读取全部默认渲染端点，任何角色失败都拒绝返回不完整基线。
fn capture_render_endpoint_snapshot() -> Result<RenderEndpointSnapshot, InfraError> {
    let com_guard = ComInitGuard::init_mta()?;
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("Failed to create IMMDeviceEnumerator: {err}"),
    })?;
    let targets = collect_render_endpoint_targets(&enumerator)?;
    Ok(RenderEndpointSnapshot {
        targets,
        _enumerator: enumerator,
        _com_guard: com_guard,
    })
}

/// 只读捕获稳定端点身份与各自原静音态，供控制器在首次写入前保存恢复责任。
pub(crate) fn capture_default_render_audio_baseline() -> Result<HostAudioMuteBaseline, InfraError> {
    let snapshot = capture_render_endpoint_snapshot()?;
    let originals: Vec<(String, bool)> = snapshot
        .targets
        .iter()
        .map(|target| (target.endpoint_id.clone(), target.original_muted))
        .collect();
    Ok(HostAudioMuteBaseline::Endpoints(
        dedup_host_audio_endpoints(originals),
    ))
}

/// 捕获 `eConsole` / `eMultimedia` 去重端点的各自原始静音基线并原子切换目标静音态；
/// 第二端点写入失败时回滚第一端点，杜绝主机停留于半静音状态。
pub(crate) fn capture_and_mute_default_render_audio(
    muted: bool,
) -> Result<HostAudioMuteBaseline, InfraError> {
    let snapshot = capture_render_endpoint_snapshot()?;
    let originals: Vec<(String, bool)> = snapshot
        .targets
        .iter()
        .map(|target| (target.endpoint_id.clone(), target.original_muted))
        .collect();
    apply_host_mute_endpoints(&originals, muted, |endpoint_id, target_muted| {
        let Some(target) = snapshot
            .targets
            .iter()
            .find(|target| target.endpoint_id == endpoint_id)
        else {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("Endpoint {endpoint_id} is not in this takeover set"),
            });
        };
        unsafe { target.volume.SetMute(target_muted, ptr::null()) }.map_err(|err| {
            InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("Failed to mute endpoint {endpoint_id}: {err}"),
            }
        })
    })
}

/// 按稳定端点 ID 重新解析设备、激活音量接口并读取当前静音态；任何一步失败都中止，不回落默认设备。
fn resolve_saved_render_endpoint(
    enumerator: &IMMDeviceEnumerator,
    endpoint_id: &str,
) -> Result<RenderEndpointTarget, InfraError> {
    let wide = to_wide_null(endpoint_id);
    let device = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(|err| {
        InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("Failed to resolve device {endpoint_id} by endpoint identifier: {err}"),
        }
    })?;
    let volume: IAudioEndpointVolume =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to activate IAudioEndpointVolume for endpoint {endpoint_id}: {err}"
            ),
        })?;
    let original_muted = unsafe { volume.GetMute() }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to read the current mute state of endpoint {endpoint_id}: {err}"
            ),
        })?
        .as_bool();
    Ok(RenderEndpointTarget {
        endpoint_id: endpoint_id.to_owned(),
        volume,
        original_muted,
    })
}

/// 对首次基线保存的端点再次应用静音/取消静音；先完整读取所有当前值，再事务写入并回滚。
pub(crate) fn apply_saved_render_audio_endpoints(
    endpoints: &[(String, bool)],
    muted: bool,
) -> Result<bool, InfraError> {
    if endpoints.is_empty() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The saved Windows audio endpoint baseline is empty".to_owned(),
        });
    }
    let _com_guard = ComInitGuard::init_mta()?;
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("Failed to create IMMDeviceEnumerator: {err}"),
    })?;
    // 所有端点必须先成功解析并读取当前值，任何缺失都拒绝写入，避免半个基线被修改。
    let targets = endpoints
        .iter()
        .map(|(endpoint_id, _)| resolve_saved_render_endpoint(&enumerator, endpoint_id))
        .collect::<Result<Vec<_>, _>>()?;
    let current: Vec<(String, bool)> = targets
        .iter()
        .map(|target| (target.endpoint_id.clone(), target.original_muted))
        .collect();
    let previous = current.first().map(|(_, muted)| *muted).unwrap_or(false);
    apply_host_mute_endpoints(&current, muted, |endpoint_id, target_muted| {
        let Some(target) = targets
            .iter()
            .find(|target| target.endpoint_id == endpoint_id)
        else {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("Endpoint {endpoint_id} is not in this takeover set"),
            });
        };
        unsafe { target.volume.SetMute(target_muted, ptr::null()) }.map_err(|err| {
            InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("Failed to mute endpoint {endpoint_id}: {err}"),
            }
        })
    })?;
    Ok(previous)
}

/// 按保存的端点标识逐个恢复各自原始静音态（不再盲取当前默认设备），单个失败不阻断其余端点。
pub(crate) fn restore_default_render_audio_endpoints(
    endpoints: &[(String, bool)],
) -> Result<(), InfraError> {
    if endpoints.is_empty() {
        return Ok(());
    }
    let _com_guard = ComInitGuard::init_mta()?;
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("Failed to create IMMDeviceEnumerator: {err}"),
    })?;
    let mut failures = Vec::new();
    for (endpoint_id, original_muted) in endpoints {
        let result = (|| -> Result<(), InfraError> {
            let target = resolve_saved_render_endpoint(&enumerator, endpoint_id)?;
            unsafe { target.volume.SetMute(*original_muted, ptr::null()) }.map_err(|err| {
                InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "Restoring the original mute state {original_muted} of endpoint {endpoint_id} failed: {err}"
                    ),
                }
            })
        })();
        if let Err(err) = result {
            failures.push(err.to_string());
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Restoring the Windows output endpoint mute baseline failed: {}",
                failures.join("; ")
            ),
        })
    }
}

/// 兼容旧接口：返回首个接管端点的原静音态。
pub(crate) fn set_default_render_audio_muted(muted: bool) -> Result<bool, InfraError> {
    let baseline = capture_and_mute_default_render_audio(muted)?;
    Ok(baseline.primary_muted().unwrap_or(false))
}
