//! 桌面端硬件编解码状态纯合并模块（组合根 `runtime` 子模块）：
//!
//! 设计原因与约束：
//! - 委派模式下后台系统服务是「被控端硬件编码器」的唯一事实源，桌面端本地探针仅代表「主控端硬件解码器」；
//!   必须把两侧能力/故障按角色诚实合并为单一 UI 快照，绝不拿本机探针绿灯覆盖已掉线的服务或服务侧驱动故障；
//! - 旧版服务已连通但缺失 `hardware_codec` DTO 时必须与「服务未连接」区分：保持 `service_connected = true`、
//!   `service_legacy_no_codec_dto = true`，仅诚实报告本机解码能力且绝不宣称硬编可用；
//! - 外部禁用（`DisabledByEnvOrCli`）按角色保留健康一侧能力，服务离线时也保留本机外部禁用态；
//! - 混合故障优先保留本机 `DriverFaultFallback` 崩溃证据，绝不被服务侧 `ProbeUnavailable` 覆盖；
//! - 合并函数为纯函数、零 I/O、零锁跨模块调用，供 `DesktopRuntime::hardware_codec_status()` 0ms 内存读取，
//!   并可在 `tests/` 中完全确定性覆盖所有分叉分支。
//!
//! @author kongweiguang

use nndesk_infrastructure::{HostHardwareCodecModeDto, HostServiceSnapshot};
use nndesk_ui::{HardwareCodecMode, HardwareCodecStatusSnapshot, bridge::HardwareCodecSource};

/// 本机解码角色只有在 `Active` 且报告硬解能力时才视为就绪。
fn local_decoder_ready(local: &HardwareCodecStatusSnapshot) -> bool {
    local.mode == HardwareCodecMode::Active && local.hw_decoder
}

/// 服务未连接时的诚实降级快照：保留本机外部禁用/故障态，但禁止宣称服务硬编可用。
fn disconnected_delegated_snapshot(
    local: &HardwareCodecStatusSnapshot,
    local_hw_decoder: bool,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode: local.mode,
        hw_encoder: false,
        hw_decoder: local_hw_decoder,
        fault_code_hex: local.fault_code_hex.clone(),
        fault_reason: local.fault_reason.clone(),
        freshly_tripped_fault: local.freshly_tripped_fault,
        source: local.source,
        service_delegated: true,
        service_connected: false,
        service_legacy_no_codec_dto: false,
        fault_recorded_at_unix: local.fault_recorded_at_unix,
    }
}

/// 旧版服务已连通但缺失 `hardware_codec` DTO：服务在线为真但编码能力未知，保留本机解码与故障状态。
fn legacy_online_delegated_snapshot(
    local: &HardwareCodecStatusSnapshot,
    local_hw_decoder: bool,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode: local.mode,
        hw_encoder: false,
        hw_decoder: local_hw_decoder,
        fault_code_hex: local.fault_code_hex.clone(),
        fault_reason: local.fault_reason.clone(),
        freshly_tripped_fault: local.freshly_tripped_fault,
        source: local.source,
        service_delegated: true,
        service_connected: true,
        service_legacy_no_codec_dto: true,
        fault_recorded_at_unix: local.fault_recorded_at_unix,
    }
}

/// 用户主动关闭合并快照：两侧均收敛到禁用态。
fn disabled_by_user_snapshot(source: HardwareCodecSource) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::DisabledByUser,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
        source,
        service_delegated: true,
        service_connected: true,
        service_legacy_no_codec_dto: false,
        fault_recorded_at_unix: None,
    }
}

/// 纯函数合并本机探针快照与后台系统服务权威硬件状态。
///
/// 合并优先级（从高到低）：
/// 1. 非委派模式：直接返回本机快照并清空服务标志；
/// 2. 服务离线：诚实标记 `service_connected = false`，保留本机外部禁用/故障态且不宣称硬编；
/// 3. 旧版服务在线但缺失 DTO：标记 `service_connected = true` 与 `service_legacy_no_codec_dto = true`；
/// 4. 外部禁用按角色保留健康侧能力并用 `source` 标明禁用侧（服务离线时仍保留本机外部禁用）；
/// 5. 用户关闭收敛到禁用态；
/// 6. 平台不支持优先于驱动/探测故障，并按角色保留另一侧真实硬件能力；
/// 7. 驱动崩溃优先于临时探测失败：保留本机 `DriverFaultFallback` 证据与 `freshly_tripped_fault`；
/// 8. 其余两侧能力按角色组合 `硬编 / 硬解`、`硬编 / 软解` 或 `软编 / 硬解`。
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
            service_legacy_no_codec_dto: false,
            ..local.clone()
        };
    }
    let local_hw_decoder = local_decoder_ready(local);
    let service = if service_online {
        service_snapshot.and_then(|snap| snap.hardware_codec.as_ref())
    } else {
        None
    };
    let Some(service) = service else {
        if service_online && service_snapshot.is_some() {
            return legacy_online_delegated_snapshot(local, local_hw_decoder);
        }
        return disconnected_delegated_snapshot(local, local_hw_decoder);
    };

    let service_policy = service.mode == HostHardwareCodecModeDto::DisabledByPolicy;
    let local_policy = local.mode == HardwareCodecMode::DisabledByPolicy;
    let service_external =
        service_policy || service.mode == HostHardwareCodecModeDto::DisabledByEnvOrCli;
    let local_external = local_policy || local.mode == HardwareCodecMode::DisabledByEnvOrCli;
    if service_external || local_external {
        let source = match (service_external, local_external) {
            (true, true) => HardwareCodecSource::Both,
            (true, false) => HardwareCodecSource::HostService,
            (false, true) => HardwareCodecSource::Local,
            (false, false) => unreachable!(
                "The outer condition guarantees at least one side is disabled externally"
            ),
        };
        let service_hw_encoder =
            service.mode == HostHardwareCodecModeDto::Active && service.hw_encoder;
        let mode = if service_policy || local_policy {
            HardwareCodecMode::DisabledByPolicy
        } else {
            HardwareCodecMode::DisabledByEnvOrCli
        };
        return HardwareCodecStatusSnapshot {
            mode,
            hw_encoder: if service_external {
                false
            } else {
                service_hw_encoder
            },
            hw_decoder: if local_external {
                false
            } else {
                local_hw_decoder
            },
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: None,
        };
    }

    let service_user_disabled = service.mode == HostHardwareCodecModeDto::DisabledByUser;
    let local_user_disabled = local.mode == HardwareCodecMode::DisabledByUser;
    if service_user_disabled || local_user_disabled {
        let source = if service_user_disabled && local_user_disabled {
            HardwareCodecSource::Both
        } else if service_user_disabled {
            HardwareCodecSource::HostService
        } else {
            HardwareCodecSource::Local
        };
        return disabled_by_user_snapshot(source);
    }

    // 只有新版 DTO 的显式可选标记才能表示服务平台不支持；缺失或 Some(false) 永远按旧版/已支持处理。
    let service_platform_unsupported = service.platform_unsupported == Some(true);
    let local_platform_unsupported = local.mode == HardwareCodecMode::PlatformUnsupported;
    if service_platform_unsupported || local_platform_unsupported {
        let source = match (service_platform_unsupported, local_platform_unsupported) {
            (true, true) => HardwareCodecSource::Both,
            (true, false) => HardwareCodecSource::HostService,
            (false, true) => HardwareCodecSource::Local,
            (false, false) => unreachable!(
                "The outer condition guarantees at least one side's platform is unsupported"
            ),
        };
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::PlatformUnsupported,
            // 服务侧不支持只影响编码角色；本机侧不支持只影响解码角色，健康一侧能力必须保留。
            hw_encoder: !service_platform_unsupported
                && service.mode == HostHardwareCodecModeDto::Active
                && service.hw_encoder,
            hw_decoder: !local_platform_unsupported && local_decoder_ready(local),
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: None,
        };
    }

    let service_hw_encoder = service.mode == HostHardwareCodecModeDto::Active && service.hw_encoder;
    let service_driver_fault = service.mode == HostHardwareCodecModeDto::DriverFaultFallback;
    let local_driver_fault = local.mode == HardwareCodecMode::DriverFaultFallback;

    if service_driver_fault {
        let source = if local_driver_fault {
            HardwareCodecSource::Both
        } else {
            HardwareCodecSource::HostService
        };
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::DriverFaultFallback,
            hw_encoder: false,
            hw_decoder: local_hw_decoder,
            fault_code_hex: service.fault_code_hex.clone(),
            fault_reason: service.fault_reason.clone(),
            freshly_tripped_fault: service.freshly_tripped_fault
                || (local_driver_fault && local.freshly_tripped_fault),
            source,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: service.fault_recorded_at_unix,
        };
    }
    if local_driver_fault {
        // P2-01 角色分离：本机驱动崩溃（DriverFaultFallback）与服务侧临时探测不可用
        // （ProbeUnavailable）是不同性质的状态，绝不能压缩误报为 source=Both
        // （"本机与后台系统服务均检测到显卡驱动异常"）。ProbeUnavailable 仅表示服务侧
        // 本次探测未完成（超时/子进程启动失败等临时因素），不是驱动崩溃证据。
        // 因此 source 始终为 Local（故障证据仅来自本机），服务侧状态通过 hw_encoder=false
        // 诚实反映「后台编码暂不可用」，由 UI 层组合出准确文案。
        let service_probe_unavailable = service.mode == HostHardwareCodecModeDto::ProbeUnavailable;
        let source = HardwareCodecSource::Local;
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::DriverFaultFallback,
            hw_encoder: if service_probe_unavailable {
                false
            } else {
                service_hw_encoder
            },
            hw_decoder: false,
            fault_code_hex: local.fault_code_hex.clone(),
            fault_reason: local.fault_reason.clone(),
            freshly_tripped_fault: local.freshly_tripped_fault,
            source,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: local.fault_recorded_at_unix,
        };
    }
    if service.mode == HostHardwareCodecModeDto::ProbeUnavailable {
        let source = if local.mode == HardwareCodecMode::ProbeUnavailable {
            HardwareCodecSource::Both
        } else {
            HardwareCodecSource::HostService
        };
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::ProbeUnavailable,
            hw_encoder: false,
            hw_decoder: local_hw_decoder,
            fault_code_hex: service.fault_code_hex.clone(),
            fault_reason: service.fault_reason.clone(),
            freshly_tripped_fault: service.freshly_tripped_fault,
            source,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: service.fault_recorded_at_unix,
        };
    }
    if local.mode == HardwareCodecMode::ProbeUnavailable {
        return HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::ProbeUnavailable,
            hw_encoder: service_hw_encoder,
            hw_decoder: false,
            fault_code_hex: local.fault_code_hex.clone(),
            fault_reason: local.fault_reason.clone(),
            freshly_tripped_fault: local.freshly_tripped_fault,
            source: HardwareCodecSource::Local,
            service_delegated: true,
            service_connected: true,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: local.fault_recorded_at_unix,
        };
    }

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
            service_legacy_no_codec_dto: false,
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
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: None,
        }
    }
}
