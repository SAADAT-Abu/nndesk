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

const WAITING_FOR_VIRTUAL_TOPOLOGY: &str = "请求已确认，等待新增虚拟屏…";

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
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<PendingControlOp<bool>>,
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
}

impl Default for SystemControlAckTracker {
    /// 构造默认会话控制态：安全开关初始关闭，远控结束后默认恢复被控端声音、默认开启硬件编解码。
    fn default() -> Self {
        Self {
            privacy_screen_enabled: false,
            privacy_mode: PrivacyScreenMode::Off,
            pending_privacy_screen: None,
            remote_input_locked: false,
            pending_remote_input_lock: None,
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
        self.pending_privacy_screen = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        match target {
            PrivacyScreenMode::Off => "正在请求关闭防窥模式…",
            PrivacyScreenMode::BlackoutCurtain => "正在请求开启隐私黑屏…",
            PrivacyScreenMode::MonitorPowerOff => "正在请求关闭物理屏…",
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.begin_lock_remote_input_at(target, Instant::now())
    }

    /// 在指定时间戳登记锁定远端键鼠目标态。
    pub fn begin_lock_remote_input_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_remote_input_lock = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求锁定远端键鼠…"
        } else {
            "正在请求解锁远端键鼠…"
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
        });
        if target {
            "正在请求静音被控端外放…"
        } else {
            "正在请求取消被控端静音…"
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
        });
        if target {
            "正在请求开启虚拟麦克风…"
        } else {
            "正在请求关闭虚拟麦克风…"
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
        });
        if target {
            "正在请求开启语音对讲…"
        } else {
            "正在请求关闭语音对讲…"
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
        });
        if target {
            "正在请求启用硬件编解码…"
        } else {
            "正在请求切换为软件编解码…"
        }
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
            Some("正在恢复显示器，请稍候…")
        } else if self.pending_attach.as_ref().is_some_and(|op| op.accepted) {
            Some(WAITING_FOR_VIRTUAL_TOPOLOGY)
        } else {
            self.pending_virtual_display
                .map(|_| "正在等待虚拟屏操作确认…")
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
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端防窥模式确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_remote_input_lock
            && is_expired(op.sent_at)
        {
            self.pending_remote_input_lock = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "锁定远端键鼠确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_host_mute
            && is_expired(op.sent_at)
        {
            self.pending_host_mute = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端静音确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_mic_passthrough
            && is_expired(op.sent_at)
        {
            self.pending_mic_passthrough = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "虚拟麦克风确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_voice_intercom
            && is_expired(op.sent_at)
        {
            self.pending_voice_intercom = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "语音对讲确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_hardware_codec
            && is_expired(op.sent_at)
        {
            self.pending_hardware_codec = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "硬件编解码切换确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_virtual_display
            && is_expired(sent_at)
        {
            let message = match &self.pending_attach {
                Some(attach) if attach.accepted => "等待新增虚拟屏超时，请重试",
                Some(_) => "新建虚拟屏确认超时，请重试",
                None => "虚拟屏操作确认超时，请重试",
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
                "恢复物理显示器确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_display_mode
            && is_expired(sent_at)
        {
            self.pending_display_mode = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "切换远端分辨率确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_display_scale
            && is_expired(sent_at)
        {
            self.pending_display_scale = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "修改远端缩放比例确认超时（超过 8 秒未响应），请重试",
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
        self.host_muted = false;
        self.remote_input_locked = false;
        self.mic_passthrough_enabled = false;
        self.voice_intercom_enabled = false;
        self.hardware_codec_enabled = true;
        self.restore_host_audio = true;
        self.reset_pending();
    }
}
