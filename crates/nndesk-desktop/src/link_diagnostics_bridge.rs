//! 会话顶栏与主控制台「设置 → 网络」1.5 秒无感链路诊断与代理直连端点收集桥接实现。
//!
//! 根因设计约束（#86 P0-1 / P0-2 / P1-2）：
//! - `local_net_probe_snapshot` 在 GPUI 主渲染线程调用，0ms 零网络开销读取本机静态网卡预检缓存，绝不隐式发公网 STUN；
//! - 主控制台无活跃远控会话时返回 `ConsoleLinkDiagOutcome::LocalOnly`（含实测 STUN 耗时与公网反射地址），绝不伪造 `remote_env = local_env`；
//! - `diagnostic_direct_endpoints_impl` 提取已配置 `server_url` 与自定义中继**域名**，以及对端真实 P2P 候选 IP，
//!   **严格剔除本机局域网网卡 IP 与中继节点 IP**。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, net::IpAddr, sync::Arc, time::Duration};

use nndesk_application::ports::transport::RelayPolicy;
use nndesk_domain::{LinkDiagReport, PeerNetEnvSnapshot, TransportPathKind};
use nndesk_transport::{LinkDiagExecConfig, run_live_session_diagnostics};
use nndesk_ui::{ConsoleLinkDiagOutcome, LocalNetProbeSnapshot};

use crate::{
    host_net_diag::{
        default_platform_capture_backend_label, read_local_net_env_fast, read_local_net_probe_fast,
        refresh_local_net_probe_full,
    },
    session_bridge::DesktopSessionBridge,
    ui_bridge::{DesktopUiBridge, await_off_gui},
    viewer_session::LiveViewerSession,
};

const DIAG_BRIDGE_TIMEOUT: Duration = Duration::from_millis(2_600);

/// 从服务器或中继 URL 提取纯域名主机（若 URL 指向字面量 IP 则返回 `None`，避免把中继服务器 IP 误加入 `IP-CIDR` 直连白名单）。
pub fn extract_domain_only_from_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']')?.0
    } else if host_port.matches(':').count() > 1 {
        host_port
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.parse::<IpAddr>().is_ok() {
        return None;
    }
    normalized.contains('.').then_some(normalized)
}

/// 提取 `addr`（如 `192.168.1.50:12345` 或 `[240e::1]:12345`）中的纯 IP 部分用于与本机网卡 IP 去重比对。
fn extract_socket_or_ip_literal(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
        return Some(sock.ip());
    }
    trimmed.parse::<IpAddr>().ok()
}

/// 在指定活跃 `LiveViewerSession` 上执行 1.5 秒有界双向链路诊断。
async fn execute_session_diagnostics(
    session: Arc<LiveViewerSession>,
) -> Result<LinkDiagReport, String> {
    let transport = session.active_transport().ok_or_else(|| {
        "The current session has no active transport connection yet. Please retry later".to_owned()
    })?;
    let peer_direct_addrs = session
        .request
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .target
        .direct_addrs
        .clone();
    let cfg = LinkDiagExecConfig {
        peer_direct_addrs,
        ..LinkDiagExecConfig::default()
    };
    run_live_session_diagnostics(transport.as_ref(), &session.diag_router, cfg)
        .await
        .map_err(|err| format!("Seamless link diagnostics failed: {err}"))
}

impl DesktopSessionBridge {
    /// 0ms 零网络开销读取控制端本机网络环境缓存快照。
    pub(crate) fn local_net_env_snapshot_impl(&self) -> PeerNetEnvSnapshot {
        read_local_net_env_fast(None)
    }

    /// 收集当前会话用于生成代理 `DIRECT` + `fake-ip-filter` 规则的服务器/中继域名与对端真实 P2P 地址
    /// （严格剔除本机局域网网卡 IP 与中继节点字面量 IP）。
    pub(crate) fn diagnostic_direct_endpoints_impl(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        let local_ips: BTreeSet<IpAddr> = self
            .session
            .orchestrator
            .local_direct_addrs()
            .iter()
            .filter_map(|addr| extract_socket_or_ip_literal(addr))
            .collect();

        if let Some(ref ui) = self.ui_bridge {
            let acct = ui.account_snapshot();
            if let Some(domain) = extract_domain_only_from_url(&acct.server_url) {
                set.insert(domain);
            }
            if let Some(ref adv_relay) = acct.advertised_relay_url
                && let Some(domain) = extract_domain_only_from_url(adv_relay)
            {
                set.insert(domain);
            }
            if let RelayPolicy::Custom(ref urls) = ui.settings().relay_policy {
                for url in urls {
                    if let Some(domain) = extract_domain_only_from_url(url) {
                        set.insert(domain);
                    }
                }
            }
        }

        let target = self
            .session
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .clone();
        if let Some(ref relay_url) = target.relay_url
            && let Some(domain) = extract_domain_only_from_url(relay_url)
        {
            set.insert(domain);
        }
        if let Some(home_relay) = self.session.local_home_relay()
            && let Some(domain) = extract_domain_only_from_url(&home_relay)
        {
            set.insert(domain);
        }

        for addr in &target.direct_addrs {
            let trimmed = addr.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(ip) = extract_socket_or_ip_literal(trimmed)
                && local_ips.contains(&ip)
            {
                continue;
            }
            set.insert(trimmed.to_owned());
        }

        let snap = self.session.snapshot();
        if !matches!(
            snap.telemetry.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && let Some(remote) = snap.telemetry.remote_addr
        {
            let trimmed = remote.trim();
            let is_local =
                extract_socket_or_ip_literal(trimmed).is_some_and(|ip| local_ips.contains(&ip));
            if !trimmed.is_empty() && !is_local {
                set.insert(trimmed.to_owned());
            }
        }
        set.into_iter().collect()
    }

    /// 在后台工作线程执行当前活跃会话的 1.5 秒无感双向链路诊断。
    pub(crate) fn run_link_diagnostics_impl(&self) -> Result<LinkDiagReport, String> {
        let session = Arc::clone(&self.session);
        await_off_gui(
            &self.session.runtime,
            DIAG_BRIDGE_TIMEOUT,
            execute_session_diagnostics(session),
        )
    }
}

impl DesktopUiBridge {
    /// 0ms 零网络开销读取本机网络环境缓存快照。
    pub(crate) fn local_net_env_snapshot_impl(&self) -> PeerNetEnvSnapshot {
        read_local_net_env_fast(None)
    }

    /// 0ms 零网络开销读取主控台本机单端预检完整快照（含 `probed` 状态与最近一次探测元数据）。
    pub(crate) fn local_net_probe_snapshot_impl(&self) -> LocalNetProbeSnapshot {
        read_local_net_probe_fast()
    }

    /// 在主控台「设置 → 网络」执行无感链路诊断：有活跃会话时联合探测双端，否则返回零伪造的本机 `LocalOnly`。
    pub(crate) fn run_console_link_diagnostics_impl(
        &self,
    ) -> Result<ConsoleLinkDiagOutcome, String> {
        let active_session = self
            .runtime
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| !s.snapshot().phase.is_terminal() && s.active_transport().is_some())
            .cloned();

        if let Some(session) = active_session {
            return await_off_gui(
                &self.runtime.runtime_handle,
                DIAG_BRIDGE_TIMEOUT,
                async move {
                    execute_session_diagnostics(session)
                        .await
                        .map(ConsoleLinkDiagOutcome::ActiveSession)
                },
            );
        }

        let hw_enc = self.runtime.codec_report().has_hardware_encoder();
        await_off_gui(
            &self.runtime.runtime_handle,
            DIAG_BRIDGE_TIMEOUT,
            async move {
                let mut probe = refresh_local_net_probe_full().await;
                probe.env.hw_encode = hw_enc;
                probe.env.capture_backend = default_platform_capture_backend_label().to_owned();
                Ok(ConsoleLinkDiagOutcome::LocalOnly(probe))
            },
        )
    }

    /// 兼容旧签名的无感链路诊断入口。
    pub(crate) fn run_link_diagnostics_impl(&self) -> Result<(LinkDiagReport, bool), String> {
        match self.run_console_link_diagnostics_impl()? {
            ConsoleLinkDiagOutcome::ActiveSession(report) => Ok((report, true)),
            ConsoleLinkDiagOutcome::LocalOnly(probe) => Ok((
                LinkDiagReport {
                    local_env: probe.env,
                    ..LinkDiagReport::default()
                },
                false,
            )),
        }
    }
}
