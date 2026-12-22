//! 主控端「使用安全中转连接」（`SetForceRelay`）目标寻址决策。
//!
//! 设计原因：旧实现仅在目标票据显式携带 `relay_url` 时才切换中继，账号同步 / mDNS 发现的设备
//! 通常不带中继提示，开关被静默跳过、界面却显示已开启，违反「状态真实且可逆」。
//! 本模块把决策收敛为纯函数：目标无 `relay_url` 时回退本机活跃 Home Relay（与 `@transport-net`
//! `force_relay` 连接选项的回退策略一致），两者都没有时返回明确的不可用原因交给 UI 提示。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, ShutdownDeadline, ports::transport::PeerAddress};
use nndesk_domain::TransportPathKind;

use crate::viewer_session::LiveViewerSession;

/// 读取本机 Endpoint 当前活跃 Home Relay URL 的回调（由组合根注入，单测可替换）。
pub type HomeRelayProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// 强制中转寻址决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForceRelayResolution {
    /// 未开启强制中转：目标地址保持原样（直连优先）。
    NotRequested,
    /// 使用目标票据自带的中继地址。
    TargetRelay(String),
    /// 目标未携带中继，回退本机活跃 Home Relay。
    LocalHomeRelay(String),
    /// 目标与本机都没有可用中继：无法强制中转。
    Unavailable,
}

impl ForceRelayResolution {
    /// 是否已经确定一条可用的中继路径。
    pub const fn has_relay(&self) -> bool {
        matches!(self, Self::TargetRelay(_) | Self::LocalHomeRelay(_))
    }
}

/// 不可用时展示给用户的中文原因（不暴露底层错误码）。
pub const FORCE_RELAY_UNAVAILABLE_REASON: &str = "This computer is not connected to a relay server yet, so the secure relay cannot be switched. Please check the relay policy in “Settings → Network” and retry";

/// 把可能为空白的 URL 规整为 `None`，避免空字符串被当作有效中继。
fn normalize_relay(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// 仅做判定、不修改目标：返回本次强制中转应使用的中继来源。
pub fn resolve_force_relay(
    force: bool,
    target_relay: Option<&str>,
    local_home_relay: Option<&str>,
) -> ForceRelayResolution {
    if !force {
        return ForceRelayResolution::NotRequested;
    }
    if let Some(url) = normalize_relay(target_relay) {
        return ForceRelayResolution::TargetRelay(url);
    }
    match normalize_relay(local_home_relay) {
        Some(url) => ForceRelayResolution::LocalHomeRelay(url),
        None => ForceRelayResolution::Unavailable,
    }
}

/// 按决策改写建链目标：确定中继后清空直连地址并补齐 `relay_url`，从寻址层阻止打洞切回直连；
/// 不可用时保持目标原样（会话仍可直连建立，由调用方向用户提示）。
pub fn apply_force_relay_to_target(
    target: &mut PeerAddress,
    force: bool,
    local_home_relay: Option<&str>,
) -> ForceRelayResolution {
    let resolution = resolve_force_relay(force, target.relay_url.as_deref(), local_home_relay);
    match &resolution {
        ForceRelayResolution::TargetRelay(url) | ForceRelayResolution::LocalHomeRelay(url) => {
            target.relay_url = Some(url.clone());
            target.direct_addrs.clear();
        }
        ForceRelayResolution::NotRequested | ForceRelayResolution::Unavailable => {}
    }
    resolution
}

impl LiveViewerSession {
    /// 失败仅交付给同一代会话一次，避免下一次重连重复弹窗。
    pub fn take_force_relay_error(&self) -> Option<String> {
        self.force_relay_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .filter(|(generation, _)| *generation == self.orchestrator.snapshot().generation)
            .map(|(_, message)| message)
    }
    /// 同步预检强制中转是否可用：目标与本机均无中继时返回中文原因，
    /// 供会话桥在派发异步任务前直接向 UI 报错，绝不出现「开关显示已开启、实际仍直连」。
    pub fn precheck_force_relay(&self, enabled: bool) -> Result<(), String> {
        if !enabled {
            return Ok(());
        }
        let target_relay = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .relay_url
            .clone();
        let resolution = resolve_force_relay(
            true,
            target_relay.as_deref(),
            self.local_home_relay().as_deref(),
        );
        if resolution.has_relay() {
            Ok(())
        } else {
            Err(FORCE_RELAY_UNAVAILABLE_REASON.to_owned())
        }
    }

    /// 仅针对本次会话开启或关闭强制安全中转（Relay）路径：下发 `SetForceRelay` 并在需要切换底层传输路径时平滑重连。
    ///
    /// 目标票据未携带 `relay_url` 时回退本机活跃 Home Relay（不再静默跳过）；两者都不可用时
    /// 不修改开关并返回明确中文原因，确保界面开关状态与真实路径一致。
    pub async fn apply_force_relay(self: &Arc<Self>, enabled: bool) -> Result<(), AppError> {
        let _guard = self.force_relay_lock.lock().await;
        let previous = self.force_relay.swap(enabled, Ordering::AcqRel);
        let result = async {
            self.orchestrator.set_force_relay(enabled).await?;
            self.precheck_force_relay(enabled)
                .map_err(AppError::InvalidState)?;
            if let Some(peer) = self.active_transport()
                && force_relay_requires_rebind(
                    enabled,
                    self.active_transport_forced_relay.load(Ordering::Acquire),
                    peer.stats().path_kind,
                )
            {
                self.reconnect_and_restart(
                    if enabled {
                        "Switch to the forced secure relay path"
                    } else {
                        "Restore the P2P direct-first path"
                    },
                    ShutdownDeadline::from_timeout(Duration::from_secs(10)),
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(err) = &result {
            self.force_relay.store(previous, Ordering::Release);
            if let Err(rollback) = self.orchestrator.set_force_relay(previous).await {
                tracing::warn!(%rollback, "Failed to restore the relay policy");
            }
            *self
                .force_relay_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some((
                self.orchestrator.snapshot().generation,
                format!("Failed to switch the secure relay: {err}"),
            ));
        }
        // 无论成功或失败均立即唤醒会话窗口刷新开关状态与错误横幅，不依赖 240ms 轮询延迟。
        self.notify_all_session_windows();
        result
    }
}

/// 中继路径本身不能证明原生升级被禁用，必须依据成功拨号的约束决定是否重绑。
pub fn force_relay_requires_rebind(
    enabled: bool,
    dial_forced: bool,
    path: TransportPathKind,
) -> bool {
    if enabled {
        !dial_forced
    } else {
        path == TransportPathKind::Relay
    }
}
