//! 系统服务被控端权威硬件编解码状态发布与串行变更模块（`control_ipc` 子模块）：
//!
//! 设计原因与约束：
//! - 系统服务是桌面端委派模式下硬件编解码状态的唯一事实源；启动、`UpdateConfig(hardware_codec_enabled)`
//!   与 `ReprobeHardwareCodecs` 必须走同一发布入口，原子更新运行期偏好、主机能力矩阵、父进程 NVENC 准入
//!   快照以及 `GetSnapshot` 0ms 读取的缓存 DTO，避免状态分裂或旧能力残留；
//! - 探针执行一律放入 `spawn_blocking`，禁止阻塞 Tokio 运行线程；失败必须以 `Err` 上抛由控制面转成
//!   `HostServiceResponse::Error`，绝不静默吞掉造成 UI 假成功；
//! - 本模块不依赖 `nndesk-ui`，仅消费 `nndesk-media` 与基础设施 DTO，严格遵守 DDD 依赖方向。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_infrastructure::{HostHardwareCodecDto, HostHardwareCodecModeDto};
use nndesk_media::{
    CodecProbeReport, HardwareCodecGuardState, IsolatedCodecProbeOutcome,
    is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
};

use crate::headless_host::HeadlessHostRuntime;

/// 由 `CodecProbeReport` 推导护盾运行态（供无隔离循环回退路径与外部报告注入复用）。
pub(crate) fn guard_state_from_probe_report(report: &CodecProbeReport) -> HardwareCodecGuardState {
    let hw_encoder = report.has_hardware_encoder();
    let hw_decoder = report.has_hardware_decoder();
    if hw_encoder || hw_decoder {
        HardwareCodecGuardState::Active {
            hw_encoder,
            hw_decoder,
        }
    } else {
        HardwareCodecGuardState::SoftwareOnlyNoHardware
    }
}

/// 纯函数：将媒体层护盾状态映射为跨进程 DTO，并叠加服务启动配置禁用与用户偏好优先级。
///
/// 优先级：外部环境/CLI 或启动配置禁用（`DisabledByEnvOrCli`）> 用户主动关闭（`DisabledByUser`）>
/// 驱动故障保护降级 > 临时探测不可用 > 真实硬件能力；确保配置显式禁用硬编时绝不误报可用。
pub(crate) fn host_hardware_codec_dto(
    guard_state: &HardwareCodecGuardState,
    user_enabled: bool,
    configured_prefer_hardware_encoder: bool,
    freshly_tripped_fault: bool,
) -> HostHardwareCodecDto {
    let base = HostHardwareCodecDto {
        mode: HostHardwareCodecModeDto::DisabledByEnvOrCli,
        user_enabled,
        hw_encoder: false,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
    };
    if matches!(
        guard_state,
        HardwareCodecGuardState::DisabledByEnv | HardwareCodecGuardState::DisabledByCli
    ) || !configured_prefer_hardware_encoder
    {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByEnvOrCli,
            ..base
        };
    }
    if !user_enabled || matches!(guard_state, HardwareCodecGuardState::DisabledByUser) {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByUser,
            ..base
        };
    }
    match guard_state {
        HardwareCodecGuardState::Active { hw_encoder, .. } => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::Active,
            hw_encoder: *hw_encoder,
            ..base
        },
        HardwareCodecGuardState::SoftwareOnlyNoHardware => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
            ..base
        },
        HardwareCodecGuardState::TrippedByDriverFault(fault) => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DriverFaultFallback,
            fault_code_hex: fault.exit_code_hex.clone(),
            fault_stage: Some(fault.stage.clone()),
            fault_reason: Some(fault.reason.clone()),
            fault_recorded_at_unix: Some(fault.recorded_at_unix),
            freshly_tripped_fault,
            ..base
        },
        HardwareCodecGuardState::ProbeUnavailable { stage, reason } => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::ProbeUnavailable,
            fault_stage: Some(stage.clone()),
            fault_reason: Some(reason.clone()),
            ..base
        },
        HardwareCodecGuardState::DisabledByEnv
        | HardwareCodecGuardState::DisabledByCli
        | HardwareCodecGuardState::DisabledByUser => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByEnvOrCli,
            ..base
        },
    }
}

/// 单一发布入口：原子刷新运行期硬编偏好、主机能力矩阵、NVENC 准入快照与 `GetSnapshot` 缓存 DTO。
///
/// 所有路径（启动、配置热更新、强制重测、测试注入报告）都必须经过本函数，任何一路遗漏都会导致
/// 桌面端读取到过期状态或下一路会话错误尝试未准入的硬件编码器。
pub(crate) fn publish_hardware_codec_outcome(
    host: &HeadlessHostRuntime,
    outcome: IsolatedCodecProbeOutcome,
) {
    let user_enabled = host
        .runtime_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hardware_codec_enabled;
    let allow_hardware_encoder = host.configured_prefer_hardware_encoder
        && user_enabled
        && (outcome.report.has_hardware_encoder() || host.has_encoder_override());
    host.prefer_hardware_encoder
        .store(allow_hardware_encoder, Ordering::Relaxed);
    host.orchestrator
        .update_host_capabilities(outcome.report.host_capabilities());
    nndesk_media::update_admitted_native_nvenc_codecs_from_report(&outcome.report);
    let dto = host_hardware_codec_dto(
        &outcome.guard_state,
        user_enabled,
        host.configured_prefer_hardware_encoder,
        outcome.freshly_tripped_fault,
    );
    *host
        .hardware_codec_status
        .write()
        .unwrap_or_else(|p| p.into_inner()) = dto;
}

/// 按当前偏好与全局护盾在阻塞线程执行一次权威探测并发布结果；返回执行错误以便控制面诚实回执。
pub(crate) async fn reprobe_hardware_codecs_and_refresh(
    host: &HeadlessHostRuntime,
    force_reprobe: bool,
) -> Result<(), String> {
    let hw_pref = host
        .runtime_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hardware_codec_enabled;
    let configured_pref = host.configured_prefer_hardware_encoder;
    let loopback_only = host.loopback_only;
    let root = host.layout.root().to_path_buf();
    if !loopback_only {
        nndesk_media::set_hardware_codec_user_enabled(hw_pref);
    }
    let outcome = tokio::task::spawn_blocking(move || {
        if !hw_pref || !configured_pref {
            let guard_state = if is_hardware_codec_disabled_by_env() {
                HardwareCodecGuardState::DisabledByEnv
            } else if is_hardware_codec_disabled_by_cli() {
                HardwareCodecGuardState::DisabledByCli
            } else if !configured_pref {
                // 启动配置显式禁用硬编等价于外部/CLI 锁定，不允许后续重测绕过。
                HardwareCodecGuardState::DisabledByCli
            } else {
                HardwareCodecGuardState::DisabledByUser
            };
            return IsolatedCodecProbeOutcome {
                report: nndesk_media::software_only_codec_probe_report(),
                guard_state,
                freshly_tripped_fault: false,
            };
        }
        if loopback_only {
            // 显式重测前清除旧临时探测不可用门控，使本轮重测真正尝试探测；若仍失败会重新置位。
            nndesk_media::clear_hardware_codec_probe_unavailable();
            let report = nndesk_media::probe_local_codecs();
            let guard_state = guard_state_from_probe_report(&report);
            return IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            };
        }
        nndesk_media::probe_local_codecs_isolated(Some(&root), force_reprobe)
    })
    .await
    .map_err(|err| format!("后台硬件编解码探测任务异常终止：{err}"))?;
    publish_hardware_codec_outcome(host, outcome);
    Ok(())
}

/// 兼容既有公开注入入口：将外部权威探针报告按统一发布规则应用到服务宿主。
pub fn apply_hardware_codec_reprobe_report(host: &HeadlessHostRuntime, report: &CodecProbeReport) {
    let guard_state = guard_state_from_probe_report(report);
    publish_hardware_codec_outcome(
        host,
        IsolatedCodecProbeOutcome {
            report: report.clone(),
            guard_state,
            freshly_tripped_fault: false,
        },
    );
}
