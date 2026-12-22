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

use std::sync::{Arc, atomic::Ordering};

use nndesk_infrastructure::{HostHardwareCodecDto, HostHardwareCodecModeDto};
use nndesk_media::{
    CodecProbeReport, HardwareCodecGuardState, IsolatedCodecProbeOutcome,
    is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
    platform_supports_hardware_codecs,
};

use crate::headless_host::HeadlessHostRuntime;

/// 由 `CodecProbeReport` 及显式平台能力推导护盾运行态，生产路径和测试注入共用同一优先级。
pub(crate) fn guard_state_from_probe_report(
    report: &CodecProbeReport,
    platform_supported: bool,
) -> HardwareCodecGuardState {
    if !platform_supported {
        return HardwareCodecGuardState::PlatformUnsupported;
    }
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
/// 优先级：外部环境/CLI（`DisabledByEnvOrCli`）与启动配置/管理策略（`DisabledByPolicy`）>
/// 用户主动关闭（`DisabledByUser`）> 平台暂不支持 > 驱动故障保护降级 > 临时探测不可用 > 真实硬件能力；
/// 确保配置显式禁用硬编时绝不误报可用，且不把平台能力缺失伪装成 GPU 或驱动故障。
pub(crate) fn host_hardware_codec_dto(
    guard_state: &HardwareCodecGuardState,
    user_enabled: bool,
    configured_prefer_hardware_encoder: bool,
    freshly_tripped_fault: bool,
) -> HostHardwareCodecDto {
    host_hardware_codec_dto_for_platform(
        guard_state,
        user_enabled,
        configured_prefer_hardware_encoder,
        freshly_tripped_fault,
        platform_supports_hardware_codecs(),
    )
}

/// 带显式平台能力的 DTO 映射，供合成报告回归测试复用且不改变既有内部调用接口。
fn host_hardware_codec_dto_for_platform(
    guard_state: &HardwareCodecGuardState,
    user_enabled: bool,
    configured_prefer_hardware_encoder: bool,
    freshly_tripped_fault: bool,
    platform_supported: bool,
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
        platform_unsupported: None,
    };
    if matches!(
        guard_state,
        HardwareCodecGuardState::DisabledByEnv | HardwareCodecGuardState::DisabledByCli
    ) {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByEnvOrCli,
            ..base
        };
    }
    if matches!(guard_state, HardwareCodecGuardState::DisabledByPolicy)
        || !configured_prefer_hardware_encoder
    {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByPolicy,
            ..base
        };
    }
    if !user_enabled || matches!(guard_state, HardwareCodecGuardState::DisabledByUser) {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByUser,
            ..base
        };
    }
    if !platform_supported {
        return HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
            hw_encoder: false,
            platform_unsupported: Some(true),
            ..base
        };
    }
    match guard_state {
        HardwareCodecGuardState::Active { hw_encoder, .. } => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::Active,
            hw_encoder: *hw_encoder,
            ..base
        },
        HardwareCodecGuardState::PlatformUnsupported => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
            hw_encoder: false,
            platform_unsupported: Some(true),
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
        HardwareCodecGuardState::DisabledByPolicy => HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DisabledByPolicy,
            ..base
        },
    }
}

/// 在调用方持有 `runtime_prefs` 锁时发布，偏好、代次、能力矩阵、NVENC 与 DTO 保持同一时序。
fn publish_hardware_codec_outcome_locked(
    host: &HeadlessHostRuntime,
    user_enabled: bool,
    outcome: IsolatedCodecProbeOutcome,
    platform_supported: bool,
) {
    let allow_hardware_encoder = host.configured_prefer_hardware_encoder
        && user_enabled
        && platform_supported
        && !matches!(
            outcome.guard_state,
            HardwareCodecGuardState::PlatformUnsupported
        )
        && (outcome.report.has_hardware_encoder() || host.has_encoder_override());
    host.prefer_hardware_encoder
        .store(allow_hardware_encoder, Ordering::Relaxed);
    host.orchestrator
        .update_host_capabilities(outcome.report.host_capabilities());
    nndesk_media::update_admitted_native_nvenc_codecs_from_report(&outcome.report);
    let dto = host_hardware_codec_dto_for_platform(
        &outcome.guard_state,
        user_enabled,
        host.configured_prefer_hardware_encoder,
        outcome.freshly_tripped_fault,
        platform_supported,
    );
    *host
        .hardware_codec_status
        .write()
        .unwrap_or_else(|p| p.into_inner()) = dto;
}

/// 启动及显式外部报告使用的无条件当前态发布入口。
pub(crate) fn publish_hardware_codec_outcome(
    host: &HeadlessHostRuntime,
    outcome: IsolatedCodecProbeOutcome,
) {
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    publish_hardware_codec_outcome_locked(
        host,
        prefs.hardware_codec_enabled,
        outcome,
        platform_supports_hardware_codecs(),
    );
}

/// 异步探测专用发布：代次不匹配时整份丢弃，不触碰任何主机或全局运行态。
fn publish_hardware_codec_outcome_if_generation(
    host: &HeadlessHostRuntime,
    generation: u64,
    deferred: nndesk_media::DeferredCodecProbeOutcome,
) -> bool {
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    if host.codec_pref_generation.load(Ordering::Acquire) != generation {
        return false;
    }
    let outcome = nndesk_media::publish_deferred_codec_probe_outcome(deferred);
    publish_hardware_codec_outcome_locked(
        host,
        prefs.hardware_codec_enabled,
        outcome,
        platform_supports_hardware_codecs(),
    );
    true
}

/// 清除 DTO 中的故障证据，避免用户开关与旧故障阶段组成矛盾状态。
fn clear_fault_fields(status: &mut HostHardwareCodecDto) {
    status.fault_code_hex = None;
    status.fault_stage = None;
    status.fault_reason = None;
    status.fault_recorded_at_unix = None;
    status.freshly_tripped_fault = false;
}

/// 将编码准入与对外能力立即收敛为软件态；调用方须持有偏好锁以排定与探测发布的顺序。
fn converge_software_runtime(host: &HeadlessHostRuntime) {
    let report = nndesk_media::software_only_codec_probe_report();
    host.prefer_hardware_encoder.store(false, Ordering::Relaxed);
    host.orchestrator
        .update_host_capabilities(report.host_capabilities());
    nndesk_media::update_admitted_native_nvenc_codecs_from_report(&report);
}

/// 原子应用一次已落盘的硬编偏好；过期提交直接跳过，关闭方向不启动后台探测。
pub(crate) fn apply_hardware_codec_preference(
    host: &Arc<HeadlessHostRuntime>,
    hw_enabled: bool,
    hw_pref_changed: bool,
    committed_generation: u64,
) {
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    if prefs.hardware_codec_enabled != hw_enabled
        || host.codec_pref_generation.load(Ordering::Acquire) != committed_generation
    {
        tracing::debug!(
            committed_generation,
            "Skipping the expired hardware encoding preference instant publish"
        );
        return;
    }
    let published = host
        .hardware_codec_status
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    // 开启方向在不支持平台上只收敛权威软件状态，绝不派生无意义的探测任务；外部策略仍保持最高优先级。
    if hw_enabled
        && (!platform_supports_hardware_codecs() || published.platform_unsupported == Some(true))
    {
        let externally_disabled = matches!(
            published.mode,
            nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
        );
        {
            let mut status = host
                .hardware_codec_status
                .write()
                .unwrap_or_else(|p| p.into_inner());
            status.user_enabled = true;
            status.hw_encoder = false;
            if !externally_disabled {
                status.mode =
                    nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware;
                status.platform_unsupported = Some(true);
            }
            clear_fault_fields(&mut status);
        }
        converge_software_runtime(host);
        return;
    }
    if !hw_enabled {
        {
            let mut status = host
                .hardware_codec_status
                .write()
                .unwrap_or_else(|p| p.into_inner());
            let externally_disabled = matches!(
                status.mode,
                nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                    | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
            );
            status.user_enabled = false;
            status.hw_encoder = false;
            if !externally_disabled {
                status.mode = nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByUser;
            }
            clear_fault_fields(&mut status);
        }
        converge_software_runtime(host);
        return;
    }

    let unpublished_divergence = published.user_enabled != hw_enabled;
    let probe_unavailable_recovery = matches!(
        published.mode,
        nndesk_infrastructure::HostHardwareCodecModeDto::ProbeUnavailable
    );
    if !hw_pref_changed && !unpublished_divergence && !probe_unavailable_recovery {
        return;
    }
    let transitioning_from_disabled = hw_pref_changed
        || !published.user_enabled
        || published.mode == nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByUser;
    {
        let mut status = host
            .hardware_codec_status
            .write()
            .unwrap_or_else(|p| p.into_inner());
        status.user_enabled = true;
        let externally_disabled = matches!(
            status.mode,
            nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
        );
        if transitioning_from_disabled && !externally_disabled {
            // 正常开启只是“当前软件、等待确认”，不是探测失败，不得触发 ProbeUnavailable 告警。
            status.mode = nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware;
            status.hw_encoder = false;
            clear_fault_fields(&mut status);
        }
    }
    // 开启方向在真实报告发布前始终 fail-closed。
    host.prefer_hardware_encoder.store(false, Ordering::Relaxed);
    if transitioning_from_disabled {
        converge_software_runtime(host);
    }
    struct CodecProbeInflightGuard(Arc<HeadlessHostRuntime>);
    impl Drop for CodecProbeInflightGuard {
        fn drop(&mut self) {
            if self.0.codec_probe_inflight.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.0.codec_probe_settled.notify_waiters();
            }
        }
    }

    host.codec_probe_inflight.fetch_add(1, Ordering::AcqRel);
    let host_bg = Arc::clone(host);
    tokio::spawn(async move {
        let _inflight_guard = CodecProbeInflightGuard(Arc::clone(&host_bg));
        let _codec_guard = host_bg.codec_mutation_lock.lock().await;
        if let Err(err) = reprobe_hardware_codecs_and_refresh(&host_bg, false).await {
            tracing::warn!("Background hardware encoding probe failed: {err}");
        }
    });
}

/// 在派发阻塞任务前解析重测短路状态，显式禁用始终优先于平台能力。
fn reprobe_short_circuit_guard_state(
    configured_pref: bool,
    hw_pref: bool,
) -> Option<HardwareCodecGuardState> {
    if is_hardware_codec_disabled_by_env() {
        Some(HardwareCodecGuardState::DisabledByEnv)
    } else if is_hardware_codec_disabled_by_cli() {
        Some(HardwareCodecGuardState::DisabledByCli)
    } else if !configured_pref {
        Some(HardwareCodecGuardState::DisabledByPolicy)
    } else if !hw_pref {
        Some(HardwareCodecGuardState::DisabledByUser)
    } else if !platform_supports_hardware_codecs() {
        Some(HardwareCodecGuardState::PlatformUnsupported)
    } else {
        None
    }
}

/// 按当前偏好与全局护盾执行一次权威探测并发布结果；短路路径不派发阻塞任务。
pub(crate) async fn reprobe_hardware_codecs_and_refresh(
    host: &HeadlessHostRuntime,
    force_reprobe: bool,
) -> Result<(), String> {
    let loopback_only = host.loopback_only;
    let (generation, hw_pref) = {
        let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        let hw_pref = prefs.hardware_codec_enabled;
        if !loopback_only {
            // 全局用户门控与代次在同一把偏好锁内一致读/写，消除锁外 TOCTOU。
            nndesk_media::set_hardware_codec_user_enabled(hw_pref);
        }
        (host.codec_pref_generation.load(Ordering::Acquire), hw_pref)
    };
    let configured_pref = host.configured_prefer_hardware_encoder;
    if let Some(guard_state) = reprobe_short_circuit_guard_state(configured_pref, hw_pref) {
        let deferred = nndesk_media::DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
            report: nndesk_media::software_only_codec_probe_report(),
            guard_state,
            freshly_tripped_fault: false,
        });
        if !publish_hardware_codec_outcome_if_generation(host, generation, deferred) {
            tracing::debug!(
                generation,
                "Discarding the expired hardware encoding short-circuit result"
            );
        }
        return Ok(());
    }

    let root = host.layout.root().to_path_buf();
    let probe_override = host.codec_probe_override.clone();
    let deferred = tokio::task::spawn_blocking(move || {
        if let Some(probe) = probe_override {
            return nndesk_media::DeferredCodecProbeOutcome::new(probe(force_reprobe));
        }
        if loopback_only {
            // 恢复探测忽略旧的临时失败门控，但所有全局副作用仍延后到代次校验后的发布。
            let report = nndesk_media::probe_local_codecs_unpublished();
            let guard_state =
                guard_state_from_probe_report(&report, platform_supports_hardware_codecs());
            return nndesk_media::DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            });
        }
        nndesk_media::probe_local_codecs_isolated_deferred(Some(&root), force_reprobe)
    })
    .await
    .map_err(|err| {
        format!("The background hardware codec probe task terminated abnormally: {err}")
    })?;
    if !publish_hardware_codec_outcome_if_generation(host, generation, deferred) {
        tracing::debug!(
            generation,
            "Discarding the expired hardware encoding probe result"
        );
    }
    Ok(())
}

/// 兼容既有公开注入入口：将外部权威探针报告按编译目标平台能力应用到服务宿主。
pub fn apply_hardware_codec_reprobe_report(host: &HeadlessHostRuntime, report: &CodecProbeReport) {
    apply_hardware_codec_reprobe_report_for_platform(
        host,
        report,
        platform_supports_hardware_codecs(),
    );
}

/// 供跨平台回归测试显式模拟支持硬件的目标平台；真实生产入口始终使用编译期平台能力。
#[doc(hidden)]
pub fn apply_hardware_codec_reprobe_report_for_platform(
    host: &HeadlessHostRuntime,
    report: &CodecProbeReport,
    platform_supported: bool,
) {
    let guard_state = guard_state_from_probe_report(report, platform_supported);
    let outcome = IsolatedCodecProbeOutcome {
        report: report.clone(),
        guard_state,
        freshly_tripped_fault: false,
    };
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    publish_hardware_codec_outcome_locked(
        host,
        prefs.hardware_codec_enabled,
        outcome,
        platform_supported,
    );
}
