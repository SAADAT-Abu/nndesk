//! UIPI / 安全桌面远程请求高权限控制的在途状态机、被动探测包过滤与 30 秒有界超时自动复位。
//!
//! 设计原因与约束：
//! - 被控端鼠标移动热路径在指针滑过任务管理器等高完整性窗口时，会发出被动阻断探测包
//!   `SystemControlAck { action: InputElevationRequired, accepted: false, detail: Some("SendInput 被系统 UIPI 拦截...") }`；
//! - 当用户点击顶缘横幅「启用高权限控制」等待远端确认 UAC 期间，此类被动探测包绝不能提前消费在途标志或误弹红色失败 Toast；
//! - 同时提供 30 秒有界超时与代次（`generation`）守卫，既留足远端人工确认 UAC 的时间，又防止旧版对端不回包导致按钮永久卡在禁用态。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_application::SystemControlKind;
use nndesk_domain::{AccessMode, SessionPhase};

use crate::{
    bridge::SystemControlAck,
    session::{
        RemoteSessionView,
        ack_tracker::{AckOutcome, BannerTone},
    },
};

/// 主动请求被控端启用后台系统服务的最长在途等待时长（95 秒，与被控端 90 秒 UAC 确认上限及网络往返预算对齐）。
pub const INPUT_ELEVATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(95);

/// 判定一条 `SystemControlAck` 是否属于被控端键鼠注入热路径被动上报的 `SendInput / UIPI` 阻断探测包。
///
/// 设计原因与约束：
/// - 新版协议已将主动提权与服务切换拆分为 `EnableHostService` / `HostServiceTakeover`，
///   因此 `InputElevationRequired` 本身即代表被动 UIPI 状态通知（`accepted == false` 为阻断，`accepted == true` 为恢复）；
/// - 保留对旧版远端主动拒绝文案（含 `"系统服务"` / `"观看模式"`）的兼容兜底；对 `detail: None` 与生产 UIPI 文案统一返回 `true`，
///   与桌面端 `should_activate_uac_warning_for_rejection` 语义 100% 对齐。
pub fn is_passive_uipi_block_probe(ack: &SystemControlAck) -> bool {
    if ack.action != SystemControlKind::InputElevationRequired || ack.accepted {
        return false;
    }
    let detail = ack
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match detail {
        None => true,
        Some(text) => {
            let lower = text.to_ascii_lowercase();
            !text.contains("系统服务")
                && !text.contains("观看模式")
                && !lower.contains("system service")
                && !lower.contains("view-only")
        }
    }
}

/// 判定一条 `SystemControlAck` 是否属于被动 UIPI 恢复通知（如远端焦点移回普通窗口）。
pub fn is_passive_uipi_recovery_probe(ack: &SystemControlAck) -> bool {
    ack.action == SystemControlKind::InputElevationRequired
        && ack.accepted
        && ack
            .detail
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
}

/// 主动请求被控端启用高权限控制的在途追踪器（纯内存确定性状态机，无 GPUI 依赖）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputElevationRequestTracker {
    pending_since: Option<Instant>,
    generation: u64,
}

impl InputElevationRequestTracker {
    /// 登记一次新的主动远程提权请求并返回递增代次号，供 30 秒异步定时器精确匹配。
    pub fn begin(&mut self, now: Instant) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending_since = Some(now);
        self.generation
    }

    /// 返回当前是否有主动发起的高权限控制请求正在等待被控端完成提权。
    pub const fn is_pending(&self) -> bool {
        self.pending_since.is_some()
    }

    /// 返回当前最新请求的代次号。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 显式清空在途等待状态（用于新会话重置、桥接同步报错或 `uac_warning` 边沿恢复）。
    pub fn reset(&mut self) {
        self.pending_since = None;
    }

    /// 消费一条提权相关回执（`InputElevationRequired` / `EnableHostService` / `HostServiceTakeover`）：
    /// - 被动 UIPI 阻断或被动 UIPI 恢复探测包（远端光标移出任务管理器 1px）均绝不消费主动提权在途标志，
    ///   根治等待 UAC 确认期间提前误报“已启用高权限控制”的缺陷；
    /// - 主动 `EnableHostService` / `HostServiceTakeover` 或旧版带明确业务文案的回执才消费在途标志并生成反馈。
    pub fn consume_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        if is_passive_uipi_block_probe(ack) || is_passive_uipi_recovery_probe(ack) {
            return AckOutcome::simple(BannerTone::Info, "");
        }
        let was_requested = self.pending_since.take().is_some();
        evaluate_input_elevation_outcome(ack, was_requested)
    }

    /// 若当前在途请求已超过 `INPUT_ELEVATION_REQUEST_TIMEOUT`（30 秒），自动复位在途态并返回温和引导提示。
    pub fn expire_if_timed_out(&mut self, now: Instant) -> Option<AckOutcome> {
        let sent_at = self.pending_since?;
        if now.saturating_duration_since(sent_at) >= INPUT_ELEVATION_REQUEST_TIMEOUT {
            self.pending_since = None;
            Some(AckOutcome::simple(
                BannerTone::Info,
                "Timed out waiting for the host to confirm the elevated service. Click again to retry or enable it manually in “Settings → General” on the host",
            ))
        } else {
            None
        }
    }

    /// 按定时器捕获的 `expected_generation` 执行有界超时复位，防止旧定时器误清用户重新发起的新请求。
    pub fn expire_generation(
        &mut self,
        expected_generation: u64,
        now: Instant,
    ) -> Option<AckOutcome> {
        if self.generation != expected_generation {
            return None;
        }
        self.expire_if_timed_out(now)
    }
}

/// 根据 `InputElevationRequired` 回执与主动请求标志生成最终 UI 反馈结果。
///
/// 设计原因：被动阻断与无主动请求时的被动恢复均保持空串静默；主动提权回执给出清晰自然的中文确认或失败引导。
pub fn evaluate_input_elevation_outcome(
    ack: &SystemControlAck,
    was_explicitly_requested: bool,
) -> AckOutcome {
    if is_passive_uipi_block_probe(ack) || is_passive_uipi_recovery_probe(ack) {
        return AckOutcome::simple(BannerTone::Info, "");
    }
    let _ = was_explicitly_requested;

    let custom_detail = ack
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if ack.action == SystemControlKind::HostServiceTakeover && ack.accepted {
        return AckOutcome::simple(
            BannerTone::Info,
            custom_detail.unwrap_or("The host's elevated system service is ready; switching to service hosting and reconnecting automatically…"),
        );
    }

    if ack.accepted {
        AckOutcome::simple(
            BannerTone::Success,
            custom_detail.unwrap_or("The host enabled elevated control through the system service"),
        )
    } else {
        let msg = match custom_detail {
            Some(detail)
                if detail.contains("系统服务")
                    || detail.contains("高权限")
                    || detail.contains("提权")
                    || detail.contains("平台")
                    || {
                        let lower = detail.to_ascii_lowercase();
                        lower.contains("system service")
                            || lower.contains("elevat")
                            || lower.contains("platform")
                    } =>
            {
                detail.to_owned()
            }
            Some(detail) => format!("Could not enable elevated control: {detail}"),
            None => "Could not enable elevated control automatically. Please enable the “Background system service” manually in “Settings → General” on the host"
                .to_owned(),
        };
        AckOutcome::simple(BannerTone::Error, msg)
    }
}

/// 判定当前会话阶段与 UIPI 告警标志下是否应展示顶缘高权限提示横幅：
/// 仅在活跃 `SessionPhase::Streaming` 阶段展示，严禁与终态 `Failed` / `Closed` 模态卡片重叠。
pub const fn should_show_uac_warning_bar_for_phase(
    phase: SessionPhase,
    uac_secure_desktop_warning: bool,
    uac_warning_dismissed: bool,
) -> bool {
    matches!(phase, SessionPhase::Streaming) && uac_secure_desktop_warning && !uac_warning_dismissed
}

impl RemoteSessionView {
    /// 更新被控端高权限窗口（UIPI / UAC 安全桌面）权限不足提示开关，并在解除拦截时自动重置手动关闭标记。
    ///
    /// 设计原因与约束：
    /// - 当 `active` 从 `true` 恢复为 `false`（远端切回普通窗口或高权限系统服务已接管）时，必须同步将 `uac_warning_dismissed`
    ///   归零为 `false`，确保下次远端再次进入高权限窗口时提示横幅能重新触发；
    /// - 绝不在被动 `uac_warning = false` 边沿清空 `uipi_elevation` 在途状态或误报“已启用高权限控制”，
    ///   主动提权结果只由结构化 `EnableHostService` / `HostServiceTakeover` 回执驱动。
    pub fn set_uac_secure_desktop_warning(&mut self, active: bool, cx: &mut Context<Self>) {
        let was_active = self.uac_secure_desktop_warning;
        if !active {
            self.uac_warning_dismissed = false;
        }
        if was_active != active {
            self.uac_secure_desktop_warning = active;
            cx.notify();
        }
    }

    /// 判断当前是否应在画布顶缘呈现可操作的 UIPI 高权限提示横幅（仅活跃 `Streaming` 态可见，绝不叠在终态失败弹窗上）。
    pub(crate) const fn should_show_uac_warning_bar(&self) -> bool {
        should_show_uac_warning_bar_for_phase(
            self.snapshot.phase,
            self.uac_secure_desktop_warning,
            self.uac_warning_dismissed,
        )
    }

    /// 响应顶缘 UIPI 横幅右侧 `×` 按钮：在当前触发周期内手动收起横幅并立即归还画布焦点。
    pub(crate) fn dismiss_uac_warning_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.uac_warning_dismissed = true;
        self.restore_canvas_capture_state(window, cx);
    }

    /// 响应顶缘 UIPI 横幅「启用高权限控制」按钮：请求被控端启用后台系统服务，并挂载 30 秒代次超时自动复位。
    pub(crate) fn request_remote_input_elevation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        if self.snapshot.access_mode != AccessMode::FullControl {
            self.show_banner_with_tone(
                BannerTone::Info,
                "View-only mode is active. Switch to control mode before requesting elevated control",
                cx,
            );
            return;
        }
        if self.uipi_elevation.is_pending() {
            return;
        }
        match self.bridge.request_input_elevation() {
            Ok(()) => {
                let req_gen = self.uipi_elevation.begin(Instant::now());
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(INPUT_ELEVATION_REQUEST_TIMEOUT + Duration::from_millis(80))
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        if let Some(outcome) = view
                            .uipi_elevation
                            .expire_generation(req_gen, Instant::now())
                        {
                            view.show_banner_with_tone(outcome.tone, outcome.message, cx);
                        }
                    });
                })
                .detach();
                self.show_banner_with_tone(
                    BannerTone::Info,
                    "Requested enabling the host system service. Please confirm the system elevation prompt on the remote…",
                    cx,
                );
            }
            Err(err) => {
                self.uipi_elevation.reset();
                self.show_error_banner(err, cx);
            }
        }
    }
}
