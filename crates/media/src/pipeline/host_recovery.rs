//! Host runtime persistent encoder failure detection and recovery event types.
//!
//! Design: transient encode failures only need a keyframe request and retry, while persistent
//! failures should trigger cross-candidate recovery;
//! modelling recovery events separately keeps recoverable encode faults from being mistaken for
//! fatal capture errors that send `SessionClosing` to the controller.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::VideoCodecKind;

/// Recovery is triggered once consecutive submit encode failures reach this threshold, filtering
/// out occasional single-frame errors.
pub const ENCODER_RUNTIME_FAILURE_THRESHOLD: u32 = 3;
/// Minimum throttle interval of recovery events, preventing repeated broadcasts of the same fault
/// before the replacement executor takes over.
pub const ENCODER_RECOVERY_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Snapshot of a recoverable encode fault the media thread reports to the composition root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostEncoderFailure {
    pub codec: VideoCodecKind,
    pub consecutive_failures: u32,
    /// Fixed classification label, letting logs and the recovery policy tell encode failures from
    /// reconfiguration failures.
    pub kind: EncoderFailureKind,
}

/// Classification of recoverable fault sources.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderFailureKind {
    EncodeFailed,
    ReconfigureFailed,
}

impl EncoderFailureKind {
    /// Returns a fixed English diagnostic label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EncodeFailed => "encode_failed",
            Self::ReconfigureFailed => "reconfigure_failed",
        }
    }
}

/// Encoder runtime consecutive failure tracker: accumulates only on real frame submit failures or
/// hot reconfiguration failures, clearing immediately on successful output.
#[derive(Debug, Default)]
pub struct EncoderFailureTracker {
    streak: u32,
    last_emitted: Option<Instant>,
}

impl EncoderFailureTracker {
    /// Creates a zeroed failure tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one successful encode output, clearing the consecutive failure count immediately.
    pub fn on_encode_success(&mut self) {
        self.streak = 0;
    }

    /// Records one single-frame encode failure; returns a recovery event once the threshold is
    /// reached and the throttle interval has passed.
    pub fn on_encode_failure(
        &mut self,
        codec: VideoCodecKind,
        now: Instant,
    ) -> Option<HostEncoderFailure> {
        self.streak = self.streak.saturating_add(1);
        if self.streak < ENCODER_RUNTIME_FAILURE_THRESHOLD {
            return None;
        }
        self.emit(codec, EncoderFailureKind::EncodeFailed, now)
    }

    /// Records one hot reconfiguration failure; a reconfiguration failure can trigger one throttled
    /// recovery immediately.
    pub fn on_reconfigure_failure(
        &mut self,
        codec: VideoCodecKind,
        now: Instant,
    ) -> Option<HostEncoderFailure> {
        self.emit(codec, EncoderFailureKind::ReconfigureFailed, now)
    }

    /// Unified throttle exit: resets the count, avoiding repeated reports before the replacement
    /// pipeline takes over.
    fn emit(
        &mut self,
        codec: VideoCodecKind,
        kind: EncoderFailureKind,
        now: Instant,
    ) -> Option<HostEncoderFailure> {
        if self
            .last_emitted
            .is_some_and(|last| now.saturating_duration_since(last) < ENCODER_RECOVERY_MIN_INTERVAL)
        {
            return None;
        }
        let failures = self.streak.max(1);
        self.streak = 0;
        self.last_emitted = Some(now);
        Some(HostEncoderFailure {
            codec,
            consecutive_failures: failures,
            kind,
        })
    }
}
