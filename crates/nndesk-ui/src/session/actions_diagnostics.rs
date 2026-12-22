//! 远程会话顶栏「网络与画面详情」浮层底部内聚「白话链路诊断」交互动作。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::Context;
use nndesk_application::LinkDiagReport;
use nndesk_domain::TransportPathKind;

use crate::{
    link_diagnostics_panel::{
        DIAG_COPY_FEEDBACK_DURATION, DiagCopyTarget, LinkDiagPanelModel,
        build_ai_prompt_clipboard_text, build_proxy_rules_clipboard_text,
        synthesize_passive_link_report,
    },
    session::{
        RemoteSessionView, input_bridge::current_local_os,
        network_popover::format_local_os_label_for,
    },
};

impl RemoteSessionView {
    /// 获取当前会话有效的链路诊断报告（优先使用最近一次 1.5s 实测报告，否则以实时遥测与本机环境零等待合成）。
    pub(crate) fn current_link_diag_report(&self) -> LinkDiagReport {
        self.link_diag.last_report.clone().unwrap_or_else(|| {
            synthesize_passive_link_report(
                Some(&self.snapshot.telemetry),
                self.bridge.local_net_env_snapshot(),
            )
        })
    }

    /// 构造会话顶栏浮层底部链路诊断折叠区的只读展示模型（含 1.5s 复制按钮瞬时态）：
    /// 仅在已执行 1.5s 实测诊断时展示双端归因与对端环境；未实测前采用诚实被动就绪态，绝不伪造「对端未知 / 运营商大内网」黄灯结论。
    pub(crate) fn build_session_link_diag_model(&self) -> LinkDiagPanelModel {
        let model = if let Some(report) = &self.link_diag.last_report {
            LinkDiagPanelModel::build(
                report,
                true,
                self.link_diag.running,
                self.link_diag.last_error.as_deref(),
            )
        } else {
            let passive = self.current_link_diag_report();
            LinkDiagPanelModel::build_passive_session(
                &passive,
                self.link_diag.running,
                self.link_diag.last_error.as_deref(),
            )
        };
        model.with_copy_feedback(self.link_diag.active_copied_target())
    }

    /// 展开或收起会话顶栏「网络与画面详情」底部的白话链路诊断折叠区。
    pub(crate) fn toggle_session_link_diag(&mut self, cx: &mut Context<Self>) {
        self.link_diag.toggle_expanded();
        cx.notify();
    }

    /// 在后台线程池单飞执行 1.5s 无感双向突发链路诊断，加载期间零布局抖动、绝不阻塞渲染线程。
    pub(crate) fn trigger_session_link_diag(&mut self, cx: &mut Context<Self>) {
        let Some(req_gen) = self.link_diag.begin_probe() else {
            return;
        };
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.run_link_diagnostics() })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.link_diag.finish_probe(req_gen, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 收集当前会话用于代理直连规则的目标集合（严格剔除中继路径下的中继节点 IP，仅收录服务器/中继域名与真实对端 P2P 地址）。
    fn collect_session_direct_endpoints(&self) -> Vec<String> {
        let mut endpoints = self.bridge.diagnostic_direct_endpoints();
        if !matches!(
            self.snapshot.telemetry.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && let Some(remote_addr) = self.snapshot.telemetry.remote_addr.clone()
        {
            endpoints.push(remote_addr);
        }
        endpoints
    }

    fn record_session_diag_copy_feedback(
        &mut self,
        target: DiagCopyTarget,
        cx: &mut Context<Self>,
    ) {
        let copy_gen = self.link_diag.mark_copied(target);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(DIAG_COPY_FEEDBACK_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.link_diag.clear_copied(copy_gen) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 一键复制当前会话关联服务器与对端 P2P 候选的 Clash/Mihomo/Surge/sing-box `DIRECT` + `fake-ip-filter` 直连规则。
    pub(crate) fn copy_session_proxy_rules(&mut self, cx: &mut Context<Self>) {
        let endpoints = self.collect_session_direct_endpoints();
        let rules = build_proxy_rules_clipboard_text(&endpoints);
        match self.bridge.copy_to_clipboard(&rules) {
            Ok(()) => {
                self.record_session_diag_copy_feedback(DiagCopyTarget::ProxyRules, cx);
                self.show_banner_note(
                    "Copied the proxy software DIRECT + fake-ip-filter direct rules",
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 一键复制附带双端网络环境与 8 分支归因结论的 AI 排障提示词。
    pub(crate) fn copy_session_ai_prompt(&mut self, cx: &mut Context<Self>) {
        let report = self.current_link_diag_report();
        let endpoints = self.collect_session_direct_endpoints();
        let os_label = format_local_os_label_for(current_local_os(), std::env::consts::ARCH);
        let prompt = build_ai_prompt_clipboard_text(&report, &endpoints, &os_label);
        match self.bridge.copy_to_clipboard(&prompt) {
            Ok(()) => {
                self.record_session_diag_copy_feedback(DiagCopyTarget::AiPrompt, cx);
                self.show_banner_note(
                    "Copied the AI troubleshooting prompt; paste it into an AI assistant",
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
