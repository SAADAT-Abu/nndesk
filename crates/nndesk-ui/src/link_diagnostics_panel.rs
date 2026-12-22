//! 会话顶栏「网络与画面详情」浮层与主控台「设置 → 网络」共享的内聚极简「白话链路诊断」只读状态与数据模型。
//!
//! 根因设计约束：
//! - 严格区分 5 档视觉状态（`Neutral` 灰点待检测 / `Probing` 探测中 / `Good` / `Warning` / `Critical`），
//!   未探测时绝不伪造绿色就绪态或红色 UDP 封禁告警；
//! - 主控台未连接远端会话时 100% 复用 `nndesk_application::diagnose_local_env` 与
//!   `build_local_ai_troubleshoot_prompt` 单一真值，隐藏「对端：」行并展示真实本机 STUN 耗时与映射地址；
//! - 复制按钮内置 1.5s `"已复制 ✓"` 瞬时文案反馈代次状态，消除右上角浮层内视线盲区。
//!
//! @author kongweiguang

#[path = "link_diagnostics_panel_build.rs"]
mod build;
#[path = "link_diagnostics_view.rs"]
mod view;

use std::time::Duration;

pub use view::{
    LinkDiagSectionSpec, diag_level_color, diag_tone_color, render_link_diagnostics_section,
};

use nndesk_application::{
    AiPromptRole, DiagHealthLevel, LinkDiagReport, LinkPathMode, LinkRootCause, PeerNetEnvSnapshot,
    ProxyRuleFlavor, build_ai_troubleshoot_prompt, build_local_ai_troubleshoot_prompt,
    build_proxy_direct_rules, diagnose_link, diagnose_local_env,
};
use nndesk_domain::{TelemetrySnapshot, TransportPathKind};

use crate::bridge::{ConsoleLinkDiagOutcome, LocalNetProbeSnapshot};

/// 复制类按钮 `"已复制 ✓"` 瞬时文案保持时长（1.5 秒）。
pub const DIAG_COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1_500);

/// 诊断面板五态圆点与徽章视觉语气（在三态 `DiagHealthLevel` 之上诚实表达「未探测中性态」与「正在探测态」）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagVisualTone {
    /// 尚未运行公网 STUN 探测且未检出本机 TUN（中性灰点「待检测」）。
    Neutral,
    /// 正在后台执行无感探测（主强调色「检测中…」）。
    Probing,
    /// 直连健康就绪（绿色）。
    Good,
    /// 建议优化或退回中继（琥珀色）。
    Warning,
    /// 严重异常需排查（红色）。
    Critical,
}

impl DiagVisualTone {
    /// 从领域三态 `DiagHealthLevel` 映射对应视觉语气。
    pub const fn from_health(level: DiagHealthLevel) -> Self {
        match level {
            DiagHealthLevel::Good => Self::Good,
            DiagHealthLevel::Warning => Self::Warning,
            DiagHealthLevel::Critical => Self::Critical,
        }
    }
}

/// 触发 1.5s `"已复制 ✓"` 按钮级瞬时反馈的目标按钮。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagCopyTarget {
    /// `[复制代理规则]` 按钮。
    ProxyRules,
    /// `[复制 AI 排障提示词]` 按钮。
    AiPrompt,
}

/// 视图持有的链路诊断折叠区交互状态（单会话窗口与主控台设置页各自持有一份）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkDiagViewState {
    /// 是否展开链路诊断折叠区（默认收起，零视觉噪音）。
    pub expanded: bool,
    /// 是否正在后台执行无感诊断（单飞防重入，期间零布局增删）。
    pub running: bool,
    /// 单调递增请求代次，拒绝切换会话或快速重入后的过期异步结果回写。
    pub request_generation: u64,
    /// 最近一次完成的双端会话实测诊断报告。
    pub last_report: Option<LinkDiagReport>,
    /// 主控台最近一次完成的本机单端实测快照（无活跃会话时填充，零伪造对端）。
    pub last_local_probe: Option<LocalNetProbeSnapshot>,
    /// 最近一次探测失败的可读中文错误（不改变行结构，直接展示在说明行）。
    pub last_error: Option<String>,
    /// 当前活跃的按钮级 `"已复制 ✓"` 瞬时态 `(代次, 目标按钮)`。
    pub copy_feedback: Option<(u64, DiagCopyTarget)>,
    copy_generation: u64,
}

impl LinkDiagViewState {
    /// 切换折叠区展开/收起状态。
    pub fn toggle_expanded(&mut self) {
        self.expanded = !self.expanded;
    }

    /// 尝试开始一次单飞无感诊断：已在运行中返回 `None`，否则递增并返回本次代次号。
    pub fn begin_probe(&mut self) -> Option<u64> {
        if self.running {
            return None;
        }
        self.running = true;
        self.last_error = None;
        self.request_generation = self.request_generation.saturating_add(1);
        Some(self.request_generation)
    }

    /// 按代次提交双端会话异步诊断结果；代次不匹配时静默丢弃迟到结果。
    pub fn finish_probe(
        &mut self,
        generation: u64,
        result: Result<LinkDiagReport, String>,
    ) -> bool {
        if self.request_generation != generation {
            return false;
        }
        self.running = false;
        match result {
            Ok(report) => {
                self.last_report = Some(report);
                self.last_local_probe = None;
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
        true
    }

    /// 按代次提交主控台异步诊断结果（支持活跃双端会话或本机单端预检）。
    pub fn finish_console_probe(
        &mut self,
        generation: u64,
        result: Result<ConsoleLinkDiagOutcome, String>,
    ) -> bool {
        if self.request_generation != generation {
            return false;
        }
        self.running = false;
        match result {
            Ok(ConsoleLinkDiagOutcome::ActiveSession(report)) => {
                self.last_report = Some(report);
                self.last_local_probe = None;
                self.last_error = None;
            }
            Ok(ConsoleLinkDiagOutcome::LocalOnly(local_probe)) => {
                self.last_local_probe = Some(local_probe);
                self.last_report = None;
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
        true
    }

    /// 登记复制按钮成功瞬时反馈并返回本次代次号（供 1.5s 定时器安全清理）。
    pub fn mark_copied(&mut self, target: DiagCopyTarget) -> u64 {
        self.copy_generation = self.copy_generation.saturating_add(1);
        let generation = self.copy_generation;
        self.copy_feedback = Some((generation, target));
        generation
    }

    /// 若当前瞬时反馈仍属于 `generation`，清空并返回 `true` 以触发重绘。
    pub fn clear_copied(&mut self, generation: u64) -> bool {
        if self
            .copy_feedback
            .is_some_and(|(active_gen, _)| active_gen == generation)
        {
            self.copy_feedback = None;
            return true;
        }
        false
    }

    /// 读取当前处于 `"已复制 ✓"` 瞬时反馈期的目标按钮。
    pub fn active_copied_target(&self) -> Option<DiagCopyTarget> {
        self.copy_feedback.map(|(_, target)| target)
    }

    /// 会话代次切换或重连时清空旧会话残留的实测报告。
    pub fn reset_report(&mut self) {
        self.running = false;
        self.request_generation = self.request_generation.saturating_add(1);
        self.last_report = None;
        self.last_local_probe = None;
        self.last_error = None;
    }
}

/// 由实时会话遥测与本机网络环境快照合成零等待静态基线报告（供点击 `[无感诊断]` 前无抖动占位与初步归因）。
pub fn synthesize_passive_link_report(
    telemetry: Option<&TelemetrySnapshot>,
    local_env: PeerNetEnvSnapshot,
) -> LinkDiagReport {
    let Some(t) = telemetry else {
        return LinkDiagReport {
            path_mode: LinkPathMode::Unknown,
            local_env,
            ..LinkDiagReport::default()
        };
    };
    let path_mode = match t.path_kind {
        TransportPathKind::DirectLan => LinkPathMode::Lan,
        TransportPathKind::DirectWan => {
            if t.remote_addr
                .as_deref()
                .is_some_and(|addr| addr.matches(':').count() > 1)
            {
                LinkPathMode::DirectIpv6
            } else {
                LinkPathMode::DirectIpv4
            }
        }
        TransportPathKind::Relay => LinkPathMode::Relay,
        TransportPathKind::Connecting => LinkPathMode::Unknown,
    };
    let remote_env = PeerNetEnvSnapshot {
        hw_encode: t.host_hw_encode.unwrap_or(false),
        capture_backend: t.capture_backend.clone().unwrap_or_default(),
        ..PeerNetEnvSnapshot::default()
    };
    LinkDiagReport {
        path_mode,
        rtt_avg_ms: t.rtt_ms,
        rtt_min_ms: t.rtt_ms,
        rtt_max_ms: t.rtt_ms,
        jitter_ms: t.jitter_ms,
        uplink_mbps: t.tx_bitrate_kbps as f32 / 1000.0,
        downlink_mbps: t.bitrate_kbps as f32 / 1000.0,
        loss_percent: t.packet_loss_pct.max(0.0),
        local_env,
        remote_env,
        same_lan_mdns_missed: false,
    }
}

/// 格式化双端会话中的单端（本机或被控端）NAT 类型 / 公网 IPv6 / TUN 三要素摘要。
pub fn format_peer_net_env_line(env: &PeerNetEnvSnapshot) -> String {
    format_net_env_line_inner(env, env.nat_kind.label_zh())
}

/// 格式化单机预检中的本机环境摘要（未探测时 NAT 显示为「待检测」，已探测离线/受限时显示为「未检出（离线或 DNS 受限）」）。
pub fn format_local_probe_env_line(env: &PeerNetEnvSnapshot, probed: bool) -> String {
    format_net_env_line_inner(env, env.nat_kind.local_label_zh(probed))
}

fn format_net_env_line_inner(env: &PeerNetEnvSnapshot, nat_label: &str) -> String {
    let ipv6 = if env.has_global_ipv6 { "Yes" } else { "No" };
    let tun = env
        .tun_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("No");
    format!("{nat_label} · IPv6 {ipv6} · TUN {tun}")
}

/// 生成可直接粘贴至 Clash/Mihomo（含 `fake-ip-filter`）、Surge 与 sing-box 的直连规则合集。
pub fn build_proxy_rules_clipboard_text(endpoints: &[String]) -> String {
    let clash = build_proxy_direct_rules(ProxyRuleFlavor::ClashMihomo, endpoints);
    let surge = build_proxy_direct_rules(ProxyRuleFlavor::Surge, endpoints);
    let sing_box = build_proxy_direct_rules(ProxyRuleFlavor::SingBox, endpoints);
    format!("{clash}\n\n{surge}\n\n{sing_box}")
}

/// 生成已连接双端会话的 AI 排障提示词（本机代理/TUN 走 `Agent`，路由器/NAT 走 `Chat`）。
pub fn build_ai_prompt_clipboard_text(
    report: &LinkDiagReport,
    endpoints: &[String],
    local_os_label: &str,
) -> String {
    let diagnosis = diagnose_link(report);
    let preferred_role = match diagnosis.cause {
        LinkRootCause::LocalTunHijack
        | LinkRootCause::SameLanMissed
        | LinkRootCause::DirectHealthy
            if report.local_env.has_tun() || report.local_env.proxy_detected =>
        {
            AiPromptRole::Agent
        }
        _ => AiPromptRole::Chat,
    };
    build_ai_troubleshoot_prompt(
        preferred_role,
        report,
        &diagnosis,
        endpoints,
        local_os_label,
    )
}

/// 生成主控台未连接远端会话时的单机预检 AI 排障提示词（与 `diagnose_local_env` 100% 同源，零虚假对端结论）。
pub fn build_local_ai_prompt_clipboard_text(
    probe: &LocalNetProbeSnapshot,
    endpoints: &[String],
    local_os_label: &str,
) -> String {
    let local_diag = diagnose_local_env(&probe.env, probe.probed);
    build_local_ai_troubleshoot_prompt(
        local_diag.preferred_ai_role,
        &probe.env,
        &local_diag,
        endpoints,
        local_os_label,
    )
}

/// 面向 UI 与外置单测的纯只读链路诊断面板展示模型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkDiagPanelModel {
    pub level: DiagHealthLevel,
    pub tone: DiagVisualTone,
    pub collapsed_badge: &'static str,
    pub headline: String,
    pub detail: String,
    pub local_env_line: String,
    /// `Some(...)` 时渲染「对端：」行；主控台无远端会话（`None`）时彻底隐藏「对端：」行。
    pub remote_env_line: Option<String>,
    pub metrics_line: String,
    pub probe_button_label: &'static str,
    pub probe_button_disabled: bool,
    pub rules_button_label: &'static str,
    pub ai_button_label: &'static str,
}
