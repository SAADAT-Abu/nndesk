//! 桌面端硬件编解码状态纯合并模块（组合根 `runtime` 子模块）：
//!
//! 设计原因与约束：
//! - 委派模式下后台系统服务是「被控端硬件编码器」的唯一事实源，桌面端本地探针仅代表「主控端硬件解码器」；
//!   必须把两侧能力/故障诚实合并为单一 UI 快照，绝不拿本机探针绿灯覆盖已掉线的服务或服务侧驱动故障；
//! - 合并函数为纯函数、零 I/O、零锁跨模块调用，供 `DesktopRuntime::hardware_codec_status()` 0ms 内存读取，
//!   并可在 `tests/` 中完全确定性覆盖所有分叉分支；
//! - 服务未连接或旧版服务缺少 `hardware_codec` DTO 时绝不宣称硬编可用，仅保留本机已确认的解码能力。
//!
//! @author kongweiguang

use nndesk_infrastructure::{HostHardwareCodecModeDto, HostServiceSnapshot};
use nndesk_ui::{HardwareCodecMode, HardwareCodecStatusSnapshot, bridge::HardwareCodecSource};

/// 服务未连接/旧版服务缺失 DTO 时的诚实降级快照：保留本机解码能力，但禁止宣称服务硬编就绪。
fn disconnected_delegated_snapshot(
    local: &HardwareCodecStatusSnapshot,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode: local.mode,
        hw_encoder: false,
        hw_decoder: local.hw_decoder,
        fault_code_hex: local.fault_code_hex.clone(),
        fault_reason: local.fault_reason.clone(),
        freshly_tripped_fault: local.freshly_tripped_fault,
        source: local.source,
        service_delegated: true,
        service_connected: false,
        fault_recorded_at_unix: local.fault_recorded_at_unix,
    }
}

/// 策略禁用（外部/CLI 优先于用户主动关闭）合并快照：任一侧被禁用即统一收敛到禁用态。
fn disabled_snapshot(
    mode: HardwareCodecMode,
    source: HardwareCodecSource,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
        source,
        service_delegated: true,
        service_connected: true,
        fault_recorded_at_unix: None,
    }
}

/// 纯函数合并本机探针快照与后台系统服务权威硬件状态。
///
/// 合并优先级（从高到低）：
/// 1. 非委派模式：直接返回本机快照；
/// 2. 服务离线或旧版服务缺失 DTO：诚实标记 `service_connected = false` 且 `hw_encoder = false`；
/// 3. 外部/CLI/配置禁用 `DisabledByEnvOrCli` 高于用户关闭 `DisabledByUser`；
/// 4. 服务侧驱动熔断 / 临时探测失败必须优先透出（并区分 `HostService` 与 `Both` 来源）；
/// 5. 本机解码器故障优先于服务健康编码能力透出（`source = Local`）；
/// 6. 两侧均健康时按真实能力组合 `硬编 / 硬解`、`硬编 / 软解` 或 `软编 / 硬解`。
pub fn merge_hardware_codec_status(
    local: &HardwareCodecStatusSnapshot,
    service_delegated: bool,
    service_online: bool,
    service_snapshot: Option<&HostServiceSnapshot>,
) -> HardwareCodecStatusSnapshot {
    if !service_delegated {
        return HardwareCodecStatusSnapshot {
            source: HardwareCodecSource::Local,
            service_delegated: false,
            service_connected: false,
            ..local.clone()
        };
    }
    let service = if service_online {
        service_snapshot.and_then(|snap| snap.hardware_codec.as_ref())
    } else {
        None
    };
    let Some(service) = service else {
        return disconnected_delegated_snapshot(local);
    };

    if service.mode == HostHardwareCodecModeDto::DisabledByEnvOrCli
        || local.mode == HardwareCodecMode::DisabledByEnvOrCli
    {
        let source = if service.mode == HostHardwareCodecModeDto::DisabledByEnvOrCli {
            HardwareCodecSource::HostService
        } else {
            HardwareCodecSource::Local
        };
        return disabled_snapshot(HardwareCodecMode::DisabledByEnvOrCli, source);
    }
    if service.mode == HostHardwareCodecModeDto::DisabledByUser
        || local.mode == HardwareCodecMode::DisabledByUser
    {
        let source = if service.mode == HostHardwareCodecModeDto::DisabledByUser {
            HardwareCodecSource::HostService
        } else {
            HardwareCodecSource::Local
        };
        return disabled_snapshot(HardwareCodecMode::DisabledByUser, source);
    }

    let service_hw_encoder = service.mode == HostHardwareCodecModeDto::Active && service.hw_encoder;

    if service.mode == HostHardwareCodecModeDto::DriverFaultFallback {
        let source = if local.mode == HardwareCodecMode::DriverFaultFallback {
            HardwareCodecSource::Both
        } else {
            HardwareCodecSource::HostService
        };
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::DriverFaultFallback,
            hw_encoder: false,
            hw_decoder: local.hw_decoder,
            fault_code_hex: service.fault_code_hex.clone(),
            fault_reason: service.fault_reason.clone(),
            freshly_tripped_fault: service.freshly_tripped_fault
                || (local.mode == HardwareCodecMode::DriverFaultFallback
                    && local.freshly_tripped_fault),
            source,
            service_delegated: true,
            service_connected: true,
            fault_recorded_at_unix: service.fault_recorded_at_unix,
        };
    }
    if service.mode == HostHardwareCodecModeDto::ProbeUnavailable {
        let source = if matches!(
            local.mode,
            HardwareCodecMode::DriverFaultFallback | HardwareCodecMode::ProbeUnavailable
        ) {
            HardwareCodecSource::Both
        } else {
            HardwareCodecSource::HostService
        };
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::ProbeUnavailable,
            hw_encoder: false,
            hw_decoder: local.hw_decoder,
            fault_code_hex: service.fault_code_hex.clone(),
            fault_reason: service.fault_reason.clone(),
            freshly_tripped_fault: service.freshly_tripped_fault,
            source,
            service_delegated: true,
            service_connected: true,
            fault_recorded_at_unix: service.fault_recorded_at_unix,
        };
    }

    if matches!(
        local.mode,
        HardwareCodecMode::DriverFaultFallback | HardwareCodecMode::ProbeUnavailable
    ) {
        return HardwareCodecStatusSnapshot {
            mode: local.mode,
            hw_encoder: service_hw_encoder,
            hw_decoder: false,
            fault_code_hex: local.fault_code_hex.clone(),
            fault_reason: local.fault_reason.clone(),
            freshly_tripped_fault: local.freshly_tripped_fault,
            source: HardwareCodecSource::Local,
            service_delegated: true,
            service_connected: true,
            fault_recorded_at_unix: local.fault_recorded_at_unix,
        };
    }

    let local_hw_decoder = local.mode == HardwareCodecMode::Active && local.hw_decoder;
    if service_hw_encoder || local_hw_decoder {
        HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::Active,
            hw_encoder: service_hw_encoder,
            hw_decoder: local_hw_decoder,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source: HardwareCodecSource::Local,
            service_delegated: true,
            service_connected: true,
            fault_recorded_at_unix: None,
        }
    } else {
        HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::NoHardwareDetected,
            hw_encoder: false,
            hw_decoder: false,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source: HardwareCodecSource::Local,
            service_delegated: true,
            service_connected: true,
            fault_recorded_at_unix: None,
        }
    }
}
