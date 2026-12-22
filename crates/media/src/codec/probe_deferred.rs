//! Delayed publishing wrapper and unified global commit for codec probe results.
//!
//! @author kongweiguang

use std::path::PathBuf;

use super::{
    hw_guard::{clear_driver_fault_record, set_guard_state_snapshot},
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
    probe_isolated::IsolatedCodecProbeOutcome,
};

/// A probe result that has not yet had global runtime side effects; successfully clearing an old
/// circuit breaker is also deferred until explicit publishing.
pub struct DeferredCodecProbeOutcome {
    outcome: IsolatedCodecProbeOutcome,
    clear_fault_record: Option<PathBuf>,
}

impl DeferredCodecProbeOutcome {
    /// Wraps a pure result injected by tests or otherwise already produced, with no disk action
    /// attached.
    pub fn new(outcome: IsolatedCodecProbeOutcome) -> Self {
        Self::with_clear_on_publish(outcome, None)
    }

    /// Builds a result that can carry a "clear the old circuit breaker on publish" action.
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

/// Publishes the delayed result explicitly; a stale caller only needs to drop the value, and it
/// will not modify NVENC, the shield, or the successfully cleared old circuit breaker.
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
