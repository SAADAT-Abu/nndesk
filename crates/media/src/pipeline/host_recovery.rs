//! 被控端运行期编码器持续失败检测与恢复事件类型。
//!
//! 设计原因：瞬时编码失败只需请求关键帧重试，持续失败才应触发跨候选恢复；
//! 单独建模恢复事件可避免把可恢复编码故障误当成采集致命错误而向主控端发送 `SessionClosing`。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::VideoCodecKind;

/// 连续提交编码失败达到该阈值后触发恢复，过滤单帧偶发错误。
pub const ENCODER_RUNTIME_FAILURE_THRESHOLD: u32 = 3;
/// 恢复事件最小节流间隔，防止在替换执行器尚未接管时重复广播同一故障。
pub const ENCODER_RECOVERY_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// 媒体线程上报给组合根的可恢复编码故障快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostEncoderFailure {
    pub codec: VideoCodecKind,
    pub consecutive_failures: u32,
    /// 固定归类标签，供日志与恢复策略区分编码失败与重配失败。
    pub kind: EncoderFailureKind,
}

/// 可恢复故障来源分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderFailureKind {
    EncodeFailed,
    ReconfigureFailed,
}

impl EncoderFailureKind {
    /// 返回固定英文诊断标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EncodeFailed => "encode_failed",
            Self::ReconfigureFailed => "reconfigure_failed",
        }
    }
}

/// 编码器运行期连续失败追踪器：只在确有帧提交失败或热重配失败时累计，成功出帧立即清零。
#[derive(Debug, Default)]
pub struct EncoderFailureTracker {
    streak: u32,
    last_emitted: Option<Instant>,
}

impl EncoderFailureTracker {
    /// 创建清零的失败追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次成功编码输出，立即清除连续失败计数。
    pub fn on_encode_success(&mut self) {
        self.streak = 0;
    }

    /// 记录一次单帧编码失败；达到阈值且超过节流间隔时返回一次恢复事件。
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

    /// 记录一次热重配失败；重配失败可立即触发一次有节流的恢复。
    pub fn on_reconfigure_failure(
        &mut self,
        codec: VideoCodecKind,
        now: Instant,
    ) -> Option<HostEncoderFailure> {
        self.emit(codec, EncoderFailureKind::ReconfigureFailed, now)
    }

    /// 统一节流出口：重置计数，避免替换管线接管前重复上报。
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
