//! 远端系统控制 Ack 驱动状态机：零假成功提交、防止连点状态反转与 8 秒超时自动清理。
//!
//! 保持纯内存状态机（无 GPUI 或异步运行时依赖），便于在 `tests/` 确定性验证所有分支与超时恢复。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::DisplayDescriptor;
use nndesk_domain::PrivacyScreenMode;

#[path = "ack_tracker_apply.rs"]
mod apply;

#[cfg(test)]
#[path = "../../tests/session/virtual_attach.rs"]
mod tests;

/// 系统控制回执最长等待超时（8 秒）：若被控端未在期限内返回 Ack，则清理挂起态并提示重试。
pub const SYSTEM_CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(8);

const WAITING_FOR_VIRTUAL_TOPOLOGY: &str =
    "Request confirmed, waiting for the new virtual display…";

/// 轻状态反馈条语义色级别：区分普通等待、成功确认与失败告警。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BannerTone {
    #[default]
    Info,
    Success,
    Error,
}

/// 系统控制指令收到真实 `SystemControlAck` 或超时清理后的状态推进结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AckOutcome {
    pub tone: BannerTone,
    pub message: String,
    pub virtual_display_accepted: bool,
    pub displays_restored: bool,
}

impl AckOutcome {
    /// 构造常规无显示拓扑变化的回执反馈。
    pub(super) fn simple(tone: BannerTone, message: impl Into<String>) -> Self {
        Self {
            tone,
            message: message.into(),
            virtual_display_accepted: false,
            displays_restored: false,
        }
    }
}

/// 挂起中的单次系统控制操作，记录目标态与发出时间用于防止连点反转与 8 秒超时清理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingControlOp<T: Copy = bool> {
    pub target: T,
    pub sent_at: Instant,
    /// 本次请求的单调序号；旧版协议回执不带序号时仅作为本地串行依据。
    pub request_seq: u64,
    /// 发送时对端是否支持带序号回执；为真时拒绝用无序号旧 ACK 提交该请求。
    pub tracked: bool,
    /// 旧版对端上一请求已超时后发出的新请求：任何迟到无序号 ACK 都不可信。
    pub legacy_uncertain_retry: bool,
}

/// 带序号系统控制回执的已校验载荷，供 UI 状态机与桥接层解耦并避免多参数散落。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackedSystemControlAck {
    pub action: nndesk_application::SystemControlKind,
    pub request_seq: u64,
    pub accepted: bool,
    pub effective_privacy_mode: PrivacyScreenMode,
    pub input_locked: bool,
    pub recovery_pending: bool,
    pub detail: Option<String>,
}

/// 挂载复用虚拟屏操作的发送时间，回执和拓扑只共同完成一次请求，不能各自续期。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingVirtualAttach {
    pub(super) slot: u8,
    pub(super) existing: Vec<(u16, String)>,
    pub(super) accepted: bool,
}

/// 远端安全、音频、显示与编解码开关的 Ack 驱动状态机：
/// 发送后仅登记带时间戳的 `pending_*`，只有收到被控端 `accepted == true` 的真实回执才提交新状态；
/// 若超过 8 秒未收到回执，自动清理挂起态并返回告警，彻底消除永久卡在「等待确认」。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAckTracker {
    pub privacy_screen_enabled: bool,
    pub privacy_mode: PrivacyScreenMode,
    pub pending_privacy_screen: Option<PendingControlOp<PrivacyScreenMode>>,
    /// 对端已声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK`，请求与回执按序号严格关联。
    pub tracked_protocol: bool,
    /// 旧版对端防窥回执超时未到：实际模式未知，新操作未对账前不得盲信迟到 ACK。
    pub legacy_privacy_uncertain: bool,
    /// 任意协议防窥请求超时后进入待对账态（允许显式 Off，阻断新的开启盲发）。
    pub privacy_outcome_unknown: bool,
    /// 超时请求的序号，供迟到带序号权威回执精确对账清除未知态。
    pub privacy_reconcile_seq: Option<u64>,
    /// 被控端在最近一次防窥回执中声明仍有未完成的恢复责任。
    pub privacy_recovery_pending: bool,
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<PendingControlOp<bool>>,
    /// 旧版对端锁键鼠回执超时未到：实际锁定状态未知，需对账或重连。
    pub legacy_input_lock_uncertain: bool,
    /// 任意协议键鼠锁定请求超时后进入待对账态（允许显式解锁 false，阻断新的锁定盲发）。
    pub input_lock_outcome_unknown: bool,
    /// 超时键鼠锁定请求序号，供迟到权威回执对账清除未知态。
    pub input_lock_reconcile_seq: Option<u64>,
    /// 被控端在最近一次锁键鼠回执中声明仍有未释放的物理输入锁。
    pub input_lock_recovery_pending: bool,
    pub host_muted: bool,
    pub pending_host_mute: Option<PendingControlOp<bool>>,
    pub mic_passthrough_enabled: bool,
    pub pending_mic_passthrough: Option<PendingControlOp<bool>>,
    pub voice_intercom_enabled: bool,
    pub pending_voice_intercom: Option<PendingControlOp<bool>>,
    pub restore_host_audio: bool,
    pub hardware_codec_enabled: bool,
    pub pending_hardware_codec: Option<PendingControlOp<bool>>,
    pub pending_virtual_display: Option<Instant>,
    pub(super) pending_attach: Option<PendingVirtualAttach>,
    pub pending_restore_displays: Option<Instant>,
    pub pending_display_mode: Option<Instant>,
    pub pending_display_scale: Option<Instant>,
    /// 本地请求序号计数器，跨重连也保持单调，便于识别非常古老的迟到回执。
    pub next_request_seq: u64,
}

impl Default for SystemControlAckTracker {
    /// 构造默认会话控制态：安全开关初始关闭，远控结束后默认恢复被控端声音、默认开启硬件编解码。
    fn default() -> Self {
        Self {
            privacy_screen_enabled: false,
            privacy_mode: PrivacyScreenMode::Off,
            pending_privacy_screen: None,
            tracked_protocol: false,
            legacy_privacy_uncertain: false,
            privacy_outcome_unknown: false,
            privacy_reconcile_seq: None,
            privacy_recovery_pending: false,
            remote_input_locked: false,
            pending_remote_input_lock: None,
            legacy_input_lock_uncertain: false,
            input_lock_outcome_unknown: false,
            input_lock_reconcile_seq: None,
            input_lock_recovery_pending: false,
            host_muted: false,
            pending_host_mute: None,
            mic_passthrough_enabled: false,
            pending_mic_passthrough: None,
            voice_intercom_enabled: false,
            pending_voice_intercom: None,
            restore_host_audio: true,
            hardware_codec_enabled: true,
            pending_hardware_codec: None,
            pending_virtual_display: None,
            pending_attach: None,
            pending_restore_displays: None,
            pending_display_mode: None,
            pending_display_scale: None,
            next_request_seq: 0,
        }
    }
}

impl SystemControlAckTracker {
    /// 登记隐私防窥黑屏开关目标态（默认映射到 `BlackoutCurtain` / `Off`），保持布尔入口兼容。
    pub fn begin_privacy_screen(&mut self, target: bool) -> &'static str {
        let mode = if target {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.begin_privacy_mode_at(mode, Instant::now())
    }

    /// 登记精细防窥模式目标态（不提前翻转已确认态），返回等待提示文案。
    pub fn begin_privacy_mode(&mut self, target: PrivacyScreenMode) -> &'static str {
        self.begin_privacy_mode_at(target, Instant::now())
    }

    /// 在指定时间戳登记防窥模式目标态，便于单元测试确定性校验 8 秒超时。
    pub fn begin_privacy_mode_at(
        &mut self,
        target: PrivacyScreenMode,
        now: Instant,
    ) -> &'static str {
        let request_seq = self.allocate_request_seq();
        let tracked = self.tracked_protocol;
        let legacy_uncertain_retry = !tracked && self.legacy_privacy_uncertain;
        self.pending_privacy_screen = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq,
            tracked,
            legacy_uncertain_retry,
        });
        match target {
            PrivacyScreenMode::Off => "Requesting to turn off privacy mode…",
            PrivacyScreenMode::BlackoutCurtain => "Requesting to turn on the privacy black screen…",
            PrivacyScreenMode::MonitorPowerOff => "Requesting to turn off the physical screen…",
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.begin_lock_remote_input_at(target, Instant::now())
    }

    /// 在指定时间戳登记锁定远端键鼠目标态。
    pub fn begin_lock_remote_input_at(&mut self, target: bool, now: Instant) -> &'static str {
        let request_seq = self.allocate_request_seq();
        let tracked = self.tracked_protocol;
        let legacy_uncertain_retry = !tracked && self.legacy_input_lock_uncertain;
        self.pending_remote_input_lock = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq,
            tracked,
            legacy_uncertain_retry,
        });
        if target {
            "Requesting to lock the remote keyboard & mouse…"
        } else {
            "Requesting to unlock the remote keyboard & mouse…"
        }
    }

    /// 登记被控端外放静音目标态（不提前翻转 `host_muted`），返回等待提示文案。
    pub fn begin_host_mute(&mut self, target: bool) -> &'static str {
        self.begin_host_mute_at(target, Instant::now())
    }

    /// 在指定时间戳登记被控端外放静音目标态。
    pub fn begin_host_mute_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_host_mute = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            "Requesting to mute the host speakers…"
        } else {
            "Requesting to unmute the host…"
        }
    }

    /// 登记虚拟麦克风透传目标态（不提前翻转 `mic_passthrough_enabled`），开启时清理冲突的语音对讲挂起项。
    pub fn begin_mic_passthrough(&mut self, target: bool) -> &'static str {
        self.begin_mic_passthrough_at(target, Instant::now())
    }

    /// 在指定时间戳登记虚拟麦克风透传目标态。
    pub fn begin_mic_passthrough_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_voice_intercom = None;
        }
        self.pending_mic_passthrough = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            "Requesting to turn on the virtual microphone…"
        } else {
            "Requesting to turn off the virtual microphone…"
        }
    }

    /// 登记扬声器语音对讲目标态（不提前翻转 `voice_intercom_enabled`），开启时清理冲突的虚拟麦克风挂起项。
    pub fn begin_voice_intercom(&mut self, target: bool) -> &'static str {
        self.begin_voice_intercom_at(target, Instant::now())
    }

    /// 在指定时间戳登记扬声器语音对讲目标态。
    pub fn begin_voice_intercom_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_mic_passthrough = None;
        }
        self.pending_voice_intercom = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            "Requesting to turn on voice chat…"
        } else {
            "Requesting to turn off voice chat…"
        }
    }

    /// 登记本次会话硬件编解码偏好切换目标态，返回等待提示文案。
    pub fn begin_hardware_codec(&mut self, target: bool) -> &'static str {
        self.begin_hardware_codec_at(target, Instant::now())
    }

    /// 在指定时间戳登记硬件编解码偏好目标态。
    pub fn begin_hardware_codec_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_hardware_codec = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            "Requesting to enable hardware encoding…"
        } else {
            "Requesting to switch to software encoding…"
        }
    }

    /// 分配全局单调请求序号，供新协议带序号请求与回执关联，防止旧 ACK 跨请求误提交。
    fn allocate_request_seq(&mut self) -> u64 {
        self.next_request_seq = self.next_request_seq.saturating_add(1);
        self.next_request_seq
    }

    /// 同步对端是否支持带序号系统控制回执；切回旧端时保留旧版串行与超时不确定语义。
    pub fn set_tracked_protocol(&mut self, tracked: bool) {
        self.tracked_protocol = tracked;
    }

    /// 本地发送失败时按原请求序号原子撤销防窥 pending；序号不匹配（已有新请求/回执）时绝不误清。
    pub fn withdraw_pending_privacy_request(&mut self, request_seq: Option<u64>) -> bool {
        let matches = self
            .pending_privacy_screen
            .as_ref()
            .is_some_and(|op| match request_seq {
                Some(seq) => op.tracked && op.request_seq == seq,
                None => !op.tracked,
            });
        if matches {
            self.pending_privacy_screen = None;
        }
        matches
    }

    /// 本地发送失败时按原请求序号原子撤销物理输入锁 pending。
    pub fn withdraw_pending_input_lock_request(&mut self, request_seq: Option<u64>) -> bool {
        let matches = self
            .pending_remote_input_lock
            .as_ref()
            .is_some_and(|op| match request_seq {
                Some(seq) => op.tracked && op.request_seq == seq,
                None => !op.tracked,
            });
        if matches {
            self.pending_remote_input_lock = None;
        }
        matches
    }

    /// 返回当前挂起的防窥请求序号，供桥接层发送带序号请求消息。
    pub fn pending_privacy_request_seq(&self) -> Option<u64> {
        self.pending_privacy_screen.map(|op| op.request_seq)
    }

    /// 返回当前挂起的锁键鼠请求序号，供桥接层发送带序号请求消息。
    pub fn pending_input_lock_request_seq(&self) -> Option<u64> {
        self.pending_remote_input_lock.map(|op| op.request_seq)
    }

    /// 防窥状态是否因超时而未知；此时仅允许显式 Off 恢复，阻断新的开启盲发。
    pub const fn privacy_reconcile_required(&self) -> bool {
        self.legacy_privacy_uncertain || self.privacy_outcome_unknown
    }

    /// 键鼠锁定状态是否因超时而未知；此时仅允许显式解锁 false，阻断新的锁定盲发。
    pub const fn input_lock_reconcile_required(&self) -> bool {
        self.legacy_input_lock_uncertain || self.input_lock_outcome_unknown
    }

    /// 登记虚拟显示器请求进入等待回执状态。
    pub fn begin_virtual_display(&mut self) {
        self.pending_virtual_display = Some(Instant::now());
    }

    /// 在指定时间戳登记虚拟显示器请求。
    pub fn begin_virtual_display_at(&mut self, now: Instant) {
        self.pending_virtual_display = Some(now);
    }

    /// DXGI 会重排编号，保留发出前的设备名和编号，兼顾无头主屏及缺少唯一名称的宿主。
    pub(super) fn begin_virtual_attach_at(
        &mut self,
        slot: u8,
        displays: &[DisplayDescriptor],
        now: Instant,
    ) {
        self.begin_virtual_display_at(now);
        self.pending_attach = Some(PendingVirtualAttach {
            slot,
            existing: displays
                .iter()
                .filter(|display| display.is_virtual)
                .map(|display| (display.id, display.name.trim().to_owned()))
                .collect(),
            accepted: false,
        });
    }

    /// 重复点击与回执到达时共享同一等待阶段，避免已确认后仍提示用户等待回执。
    pub(super) fn virtual_display_wait_message(&self) -> Option<&'static str> {
        if self.pending_restore_displays.is_some() {
            Some("Restoring displays, please wait…")
        } else if self.pending_attach.as_ref().is_some_and(|op| op.accepted) {
            Some(WAITING_FOR_VIRTUAL_TOPOLOGY)
        } else {
            self.pending_virtual_display
                .map(|_| "Waiting for the virtual display operation to be confirmed…")
        }
    }

    /// 操作结束或会话失效时一并释放计时和槽位，防止下一次操作继承旧拓扑基线。
    pub(super) fn clear_virtual_display(&mut self) {
        self.pending_virtual_display = None;
        self.pending_attach = None;
    }

    /// 两个恢复入口共用取消逻辑，防止在途挂载在恢复期间误认新拓扑。
    pub fn begin_restore_displays(&mut self) {
        self.begin_restore_displays_at(Instant::now());
    }

    /// 恢复请求取代挂载，重复登记不能覆盖首次发送时间，否则连点会无限延长期限。
    pub fn begin_restore_displays_at(&mut self, now: Instant) {
        if self.pending_restore_displays.is_some() {
            return;
        }
        self.clear_virtual_display();
        self.pending_restore_displays = Some(now);
    }

    /// 登记远端分辨率切换请求进入等待回执状态。
    pub fn begin_display_mode(&mut self) {
        self.pending_display_mode = Some(Instant::now());
    }

    /// 在指定时间戳登记远端分辨率切换请求。
    pub fn begin_display_mode_at(&mut self, now: Instant) {
        self.pending_display_mode = Some(now);
    }

    /// 登记远端缩放比例切换请求进入等待回执状态。
    pub fn begin_display_scale(&mut self) {
        self.pending_display_scale = Some(Instant::now());
    }

    /// 在指定时间戳登记远端缩放比例切换请求。
    pub fn begin_display_scale_at(&mut self, now: Instant) {
        self.pending_display_scale = Some(now);
    }

    /// 挂载收到回执后仍用原计时等待拓扑，静态画面也必须继续巡检。
    pub const fn has_any_pending(&self) -> bool {
        self.pending_privacy_screen.is_some()
            || self.pending_remote_input_lock.is_some()
            || self.pending_host_mute.is_some()
            || self.pending_mic_passthrough.is_some()
            || self.pending_voice_intercom.is_some()
            || self.pending_hardware_codec.is_some()
            || self.pending_virtual_display.is_some()
            || self.pending_restore_displays.is_some()
            || self.pending_display_mode.is_some()
            || self.pending_display_scale.is_some()
    }

    /// 只按各自的发送时间回收请求，旧定时器和无关操作超时都不能提前释放新槽位。
    pub fn expire_stale_pending(&mut self, now: Instant) -> Vec<AckOutcome> {
        let mut outcomes = Vec::new();
        let is_expired =
            |sent_at: Instant| now.saturating_duration_since(sent_at) >= SYSTEM_CONTROL_ACK_TIMEOUT;

        if let Some(op) = self.pending_privacy_screen
            && is_expired(op.sent_at)
        {
            self.pending_privacy_screen = None;
            self.privacy_outcome_unknown = true;
            self.privacy_reconcile_seq = op.tracked.then_some(op.request_seq);
            if op.tracked {
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    "The host's privacy mode confirmation timed out and the state needs reconciling; an explicit turn off (Off) is still allowed to recover",
                ));
            } else {
                self.legacy_privacy_uncertain = true;
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    "The host's privacy mode confirmation timed out and the older host sent no sequenced receipt, so the actual state is uncertain; an explicit turn off (Off) or reconnecting to reconcile is still allowed",
                ));
            }
        }
        if let Some(op) = self.pending_remote_input_lock
            && is_expired(op.sent_at)
        {
            self.pending_remote_input_lock = None;
            self.input_lock_outcome_unknown = true;
            self.input_lock_reconcile_seq = op.tracked.then_some(op.request_seq);
            if op.tracked {
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    "The remote keyboard & mouse lock confirmation timed out and the state needs reconciling; an explicit unlock (false) is still allowed to recover",
                ));
            } else {
                self.legacy_input_lock_uncertain = true;
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    "The remote keyboard & mouse lock confirmation timed out and the older host sent no sequenced receipt, so the actual state is uncertain; an explicit unlock (false) or reconnecting to reconcile is still allowed",
                ));
            }
        }
        if let Some(op) = self.pending_host_mute
            && is_expired(op.sent_at)
        {
            self.pending_host_mute = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The host mute confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(op) = self.pending_mic_passthrough
            && is_expired(op.sent_at)
        {
            self.pending_mic_passthrough = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The virtual microphone confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(op) = self.pending_voice_intercom
            && is_expired(op.sent_at)
        {
            self.pending_voice_intercom = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The voice chat confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(op) = self.pending_hardware_codec
            && is_expired(op.sent_at)
        {
            self.pending_hardware_codec = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The hardware encoding switch confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(sent_at) = self.pending_virtual_display
            && is_expired(sent_at)
        {
            let message = match &self.pending_attach {
                Some(attach) if attach.accepted => {
                    "Timed out waiting for the new virtual display. Please retry"
                }
                Some(_) => "The new virtual display confirmation timed out. Please retry",
                None => "The virtual display operation confirmation timed out. Please retry",
            };
            self.clear_virtual_display();
            outcomes.push(AckOutcome::simple(BannerTone::Error, message));
        }
        if let Some(sent_at) = self.pending_restore_displays
            && is_expired(sent_at)
        {
            self.pending_restore_displays = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The physical display restore confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(sent_at) = self.pending_display_mode
            && is_expired(sent_at)
        {
            self.pending_display_mode = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The remote resolution switch confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }
        if let Some(sent_at) = self.pending_display_scale
            && is_expired(sent_at)
        {
            self.pending_display_scale = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "The remote scaling change confirmation timed out (no response for more than 8 seconds). Please retry",
            ));
        }

        outcomes
    }

    /// 断线或换代时连同已收到回执、仍在等拓扑的槽位一起释放，避免跨会话误绑。
    pub fn reset_pending(&mut self) {
        self.pending_privacy_screen = None;
        self.pending_remote_input_lock = None;
        self.pending_host_mute = None;
        self.pending_mic_passthrough = None;
        self.pending_voice_intercom = None;
        self.pending_hardware_codec = None;
        self.clear_virtual_display();
        self.pending_restore_displays = None;
        self.pending_display_mode = None;
        self.pending_display_scale = None;
    }

    /// 以单一入口提交已确认的防窥模式，集中维护 `privacy_screen_enabled == (mode != Off)` 不变量。
    pub(crate) fn commit_privacy_mode(&mut self, mode: PrivacyScreenMode) {
        self.privacy_mode = mode;
        self.privacy_screen_enabled = mode != PrivacyScreenMode::Off;
    }

    /// 返回快捷防窥开关下一次应请求的目标模式；显式恢复关闭由独立入口保证不被抑制。
    pub const fn next_privacy_toggle_target(&self) -> PrivacyScreenMode {
        if self.privacy_screen_enabled {
            PrivacyScreenMode::Off
        } else {
            PrivacyScreenMode::BlackoutCurtain
        }
    }

    /// 判定当前模式下是否应放行一次防窥请求：显式 `Off` 永远允许发送作为恢复路径，
    /// 仅抑制与当前已确认态重复的非 `Off` 请求。
    pub fn should_send_privacy_mode(&self, target: PrivacyScreenMode) -> bool {
        target == PrivacyScreenMode::Off || self.privacy_mode != target
    }

    /// 在重连或新会话代次建立时重置全部主机作用域的已提交开关态并清空挂起队列，
    /// 彻底杜绝旧会话的防窥/静音/锁键鼠/麦克风/硬解状态残留到新会话。
    pub fn reset_for_new_session(&mut self) {
        self.commit_privacy_mode(PrivacyScreenMode::Off);
        self.legacy_privacy_uncertain = false;
        self.privacy_outcome_unknown = false;
        self.privacy_reconcile_seq = None;
        self.privacy_recovery_pending = false;
        self.host_muted = false;
        self.remote_input_locked = false;
        self.legacy_input_lock_uncertain = false;
        self.input_lock_outcome_unknown = false;
        self.input_lock_reconcile_seq = None;
        self.input_lock_recovery_pending = false;
        self.mic_passthrough_enabled = false;
        self.voice_intercom_enabled = false;
        self.hardware_codec_enabled = true;
        self.restore_host_audio = true;
        self.reset_pending();
    }
}
