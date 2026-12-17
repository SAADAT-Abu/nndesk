//! 桌面端组合根硬件编解码能力探测、状态映射、运行期偏好热切换与隔离重测闭环（`runtime` 子模块）。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use nndesk_media::{
    CodecProbeReport, HardwareCodecGuardState, IsolatedCodecProbeOutcome,
    current_guard_state_snapshot, is_hardware_codec_allowed, probe_local_codecs,
    probe_local_codecs_isolated, set_hardware_codec_user_enabled, software_only_codec_probe_report,
};
use nndesk_ui::{HardwareCodecMode, HardwareCodecStatusSnapshot};

use super::DesktopRuntime;
use crate::viewer_session::LiveViewerSession;

/// 将媒体层 `HardwareCodecGuardState` 投影为 UI 侧纯数据快照 `HardwareCodecStatusSnapshot`。
pub(super) fn map_guard_state_to_ui_snapshot(
    state: &HardwareCodecGuardState,
    freshly_tripped_fault: bool,
) -> HardwareCodecStatusSnapshot {
    match state {
        HardwareCodecGuardState::Active {
            hw_encoder,
            hw_decoder,
        } => HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::Active,
            hw_encoder: *hw_encoder,
            hw_decoder: *hw_decoder,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
        },
        HardwareCodecGuardState::SoftwareOnlyNoHardware => HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::NoHardwareDetected,
            hw_encoder: false,
            hw_decoder: false,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
        },
        HardwareCodecGuardState::DisabledByUser => HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::DisabledByUser,
            hw_encoder: false,
            hw_decoder: false,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
        },
        HardwareCodecGuardState::DisabledByEnv | HardwareCodecGuardState::DisabledByCli => {
            HardwareCodecStatusSnapshot {
                mode: HardwareCodecMode::DisabledByEnvOrCli,
                hw_encoder: false,
                hw_decoder: false,
                fault_code_hex: None,
                fault_reason: None,
                freshly_tripped_fault: false,
            }
        }
        HardwareCodecGuardState::TrippedByDriverFault(fault) => HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::DriverFaultFallback,
            hw_encoder: false,
            hw_decoder: false,
            fault_code_hex: fault.exit_code_hex.clone(),
            fault_reason: Some(fault.reason.clone()),
            freshly_tripped_fault,
        },
        HardwareCodecGuardState::ProbeUnavailable { reason, .. } => HardwareCodecStatusSnapshot {
            mode: HardwareCodecMode::ProbeUnavailable,
            hw_encoder: false,
            hw_decoder: false,
            fault_code_hex: None,
            fault_reason: Some(reason.clone()),
            freshly_tripped_fault: false,
        },
    }
}

/// 根据是否隔离测试环境与用户硬件加速偏好执行本机编解码能力探测（生产路径始终走跨进程隔离探针）。
pub(super) fn run_runtime_codec_probe(
    state_dir: &Path,
    isolated_env: bool,
    hw_user_pref: bool,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    if !isolated_env {
        set_hardware_codec_user_enabled(hw_user_pref);
        return probe_local_codecs_isolated(Some(state_dir), force_reprobe);
    }
    if !hw_user_pref || !is_hardware_codec_allowed() {
        return IsolatedCodecProbeOutcome {
            report: software_only_codec_probe_report(),
            guard_state: if !hw_user_pref {
                HardwareCodecGuardState::DisabledByUser
            } else {
                current_guard_state_snapshot()
            },
            freshly_tripped_fault: false,
        };
    }
    let report = probe_local_codecs();
    let guard_state = if report.has_hardware_encoder() || report.has_hardware_decoder() {
        HardwareCodecGuardState::Active {
            hw_encoder: report.has_hardware_encoder(),
            hw_decoder: report.has_hardware_decoder(),
        }
    } else {
        HardwareCodecGuardState::SoftwareOnlyNoHardware
    };
    IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault: false,
    }
}

impl DesktopRuntime {
    /// 0ms 读取当前生效的本机编解码探测报告快照。
    pub fn codec_report(&self) -> CodecProbeReport {
        self.codec_report
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 0ms 读取当前硬件编解码加速状态快照（供「设置 → 常规」与启动轻提示使用）。
    pub fn hardware_codec_status(&self) -> HardwareCodecStatusSnapshot {
        self.hardware_codec_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 将最新硬解偏好同步到全部活跃主控会话，确保其主/副屏解码器随全局开关一起失效或重建。
    fn sync_active_viewer_hardware_preference(&self, pref: bool) {
        let sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect();
        for session in sessions {
            if !session.snapshot().phase.is_terminal() {
                session.propagate_hardware_decode_preference(pref);
            }
        }
    }

    /// 热应用用户「硬件编解码加速」偏好变更：关闭时立即切换软编解能力声明，开启时等待隔离重测更新。
    pub fn apply_hardware_codec_preference(&self, enabled: bool) -> HardwareCodecStatusSnapshot {
        let viewer_pref = enabled && self.codec_report().has_hardware_decoder();
        if !self.isolated_env {
            set_hardware_codec_user_enabled(enabled);
        }
        self.sync_active_viewer_hardware_preference(viewer_pref);
        if !enabled {
            let sw_report = software_only_codec_probe_report();
            let host_caps = sw_report.host_capabilities();
            *self.codec_report.write().unwrap_or_else(|p| p.into_inner()) = sw_report;
            self.host_orchestrator.update_host_capabilities(host_caps);
            let snapshot = map_guard_state_to_ui_snapshot(
                &if nndesk_media::is_hardware_codec_disabled_by_env() {
                    HardwareCodecGuardState::DisabledByEnv
                } else if nndesk_media::is_hardware_codec_disabled_by_cli() {
                    HardwareCodecGuardState::DisabledByCli
                } else {
                    HardwareCodecGuardState::DisabledByUser
                },
                false,
            );
            *self
                .hardware_codec_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = snapshot.clone();
            return snapshot;
        }
        self.hardware_codec_status()
    }

    /// 在阻塞线程执行强制跨进程硬件编解码重新检测，同步更新本机与系统服务能力声明并返回最新 UI 快照。
    pub fn reprobe_hardware_codecs(&self, force_reprobe: bool) -> HardwareCodecStatusSnapshot {
        let user_enabled = self.prefs.ui_preferences().hardware_codec_enabled;
        let outcome = run_runtime_codec_probe(
            self.layout.root(),
            self.isolated_env,
            user_enabled,
            force_reprobe,
        );
        let host_caps = outcome.report.host_capabilities();
        let viewer_pref =
            nndesk_media::is_hardware_codec_allowed() && outcome.report.has_hardware_decoder();
        *self.codec_report.write().unwrap_or_else(|p| p.into_inner()) = outcome.report;
        self.host_orchestrator.update_host_capabilities(host_caps);
        let snapshot =
            map_guard_state_to_ui_snapshot(&outcome.guard_state, outcome.freshly_tripped_fault);
        *self
            .hardware_codec_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = snapshot.clone();
        self.sync_active_viewer_hardware_preference(viewer_pref);
        if force_reprobe && let Some(ref svc) = self.service_host {
            svc.reprobe_hardware_codecs_async();
        }
        snapshot
    }
}
