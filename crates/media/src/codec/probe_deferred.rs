//! 编解码探测结果的延迟发布包装与统一全局提交。
//!
//! @author kongweiguang

use std::path::PathBuf;

use super::{
    hw_guard::{clear_driver_fault_record, set_guard_state_snapshot},
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
    probe_isolated::IsolatedCodecProbeOutcome,
};

/// 尚未产生全局运行态副作用的探测结果；成功清除旧熔断也延后到显式发布。
pub struct DeferredCodecProbeOutcome {
    outcome: IsolatedCodecProbeOutcome,
    clear_fault_record: Option<PathBuf>,
}

impl DeferredCodecProbeOutcome {
    /// 包装测试注入或其他已产生的纯结果，不附带磁盘动作。
    pub fn new(outcome: IsolatedCodecProbeOutcome) -> Self {
        Self::with_clear_on_publish(outcome, None)
    }

    /// 构造可附带“发布时清除旧熔断”动作的结果。
    pub(crate) fn with_clear_on_publish(
        outcome: IsolatedCodecProbeOutcome,
        clear_fault_record: Option<PathBuf>,
    ) -> Self {
        Self {
            outcome,
            clear_fault_record,
        }
    }
}

/// 显式发布延迟结果；过期调用方只需丢弃该值，不会修改 NVENC、护盾或成功清除的旧熔断。
pub fn publish_deferred_codec_probe_outcome(
    deferred: DeferredCodecProbeOutcome,
) -> IsolatedCodecProbeOutcome {
    if let Some(dir) = deferred.clear_fault_record {
        clear_driver_fault_record(&dir);
    }
    update_admitted_native_nvenc_codecs_from_report(&deferred.outcome.report);
    set_guard_state_snapshot(deferred.outcome.guard_state.clone());
    deferred.outcome
}
