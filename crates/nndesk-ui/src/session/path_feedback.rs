//! 会话窗口本地的路径反馈，不写入协商结果。
//!
//! 遥测采样可能在 Relay 与 Direct 之间插入短暂的 `Connecting` 中间态；本模块以持久化
//! `PathFeedbackState` 记录上一个已建立（非 `Connecting`）路径与延迟，确保经过中间态后
//! 仍能一次性提示真实的链路跃迁，同时在周期/会话切换时显式清理避免旧状态误弹。
//!
//! @author kongweiguang

use nndesk_domain::{
    P2pUpgradePhase, TelemetrySnapshot,
    TransportPathKind::{Connecting, DirectLan, DirectWan, Relay},
};
use std::time::{Duration, Instant};

/// 手动 P2P 探测未见 `Probing` 阶段时的兜底超时阈值。
const MANUAL_P2P_TIMEOUT: Duration = Duration::from_secs(12);

/// 会话级路径反馈状态：保存上一个稳定路径、延迟以及手动 P2P 升级上下文。
///
/// 设计取舍：
/// - `Connecting` 是建链中间态，不覆盖 `last_settled_path`/`last_settled_rtt_ms`，
///   这样 `Relay -> Connecting -> Direct` 与 `Direct -> Connecting -> Relay` 都能按真实
///   前后稳定路径触发一次横幅；
/// - 每次稳定路径落点后立即更新 `last_settled_path`，连续相同路径采样不会重复弹出；
/// - `reset()` 清空全部状态，供换代或离开推流阶段时调用；`seed()` 仅重建稳定路径基线，
///   供新一代首个快照记录起点而不产生跨代误报。
#[derive(Clone, Copy, Debug, Default)]
pub struct PathFeedbackState {
    last_settled_path: Option<nndesk_domain::TransportPathKind>,
    last_settled_rtt_ms: u32,
    pending: Option<Instant>,
    saw_probing: bool,
}

impl PathFeedbackState {
    /// 以初始遥测快照建立稳定路径基线，避免首帧把“已有路径”误判为一次切换。
    pub fn from_telemetry(telemetry: &TelemetrySnapshot) -> Self {
        let mut state = Self::default();
        state.seed(telemetry);
        state
    }

    /// 清理周期/会话切换遗留的全部路径反馈状态，防止旧代次路径或手动探测标记污染新周期。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 仅以当前快照重建稳定路径基线并清空手动探测上下文；`Connecting` 不产生基线。
    pub fn seed(&mut self, telemetry: &TelemetrySnapshot) {
        self.pending = None;
        self.saw_probing = false;
        self.last_settled_path = settled_path(telemetry.path_kind);
        self.last_settled_rtt_ms = if self.last_settled_path.is_some() {
            telemetry.rtt_ms
        } else {
            0
        };
    }

    /// 受理一次手动 P2P 升级请求并记录起点；由调用方保证在途请求不重复发起。
    pub fn begin_manual_p2p_upgrade(&mut self, now: Instant) {
        self.pending = Some(now);
        self.saw_probing = false;
    }

    /// 是否存在尚未结算的手动 P2P 升级请求，供浮层按钮即时禁用与状态文案使用。
    pub fn manual_p2p_upgrade_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// 观察下一次推流遥测采样并返回需要展示的一次性路径反馈文案。
    ///
    /// 设计约束：
    /// - 强制中继已生效时立即清空在途手动探测上下文，避免策略切换后残留超时失败提示；
    /// - 在 `Connecting` 早退前记录 `Probing` 阶段，确保手动探测经过建链中间态回落 Relay/Cooldown
    ///   时无需等满 12 秒兜底超时就立即结算失败；
    /// - 再跳过 `Connecting` 保留上一个稳定路径，按稳定路径跃迁产出自动/手动直连成功、
    ///   直连回落中继或手动探测超时提示，并更新稳定路径基线防止重复弹出。
    pub fn observe(
        &mut self,
        next: &TelemetrySnapshot,
        forced: bool,
        now: Instant,
    ) -> Option<String> {
        if forced && self.pending.is_some() {
            self.pending = None;
            self.saw_probing = false;
        }
        // 探测阶段可能先以 `Connecting/Probing` 到达，必须在中间态早退前记录，
        // 否则随后 `Relay/Cooldown` 回落会丢失探测期观察并被迫等待 12 秒兜底超时。
        if self.pending.is_some() && next.p2p_upgrade_phase == P2pUpgradePhase::Probing {
            self.saw_probing = true;
        }
        if next.path_kind == Connecting {
            return None;
        }
        let previous_path = self.last_settled_path;
        let previous_rtt = self.last_settled_rtt_ms;
        let banner = match (previous_path, next.path_kind) {
            (Some(Relay), DirectLan | DirectWan) => {
                let prefix = if self.pending.take().is_some() {
                    "Switched to a P2P direct connection"
                } else {
                    "Switched to a P2P direct connection automatically"
                };
                self.saw_probing = false;
                Some(match (previous_rtt, next.rtt_ms) {
                    (0, _) | (_, 0) => prefix.into(),
                    (before, after) => format!("{prefix} (latency {before}ms → {after}ms)"),
                })
            }
            (Some(DirectLan | DirectWan), Relay) if !forced => {
                // 已经稳定回落中继后清除残留手动探测上下文，防止后续再补弹超时提示。
                self.pending = None;
                self.saw_probing = false;
                Some(
                    "The direct link fluctuated; switched back to the encrypted relay seamlessly"
                        .into(),
                )
            }
            (_, Relay) if self.pending.is_some() => {
                let mut banner = None;
                if let Some(started) = self.pending {
                    if next.p2p_upgrade_phase == P2pUpgradePhase::Probing {
                        self.saw_probing = true;
                    } else if self.saw_probing
                        || now.saturating_duration_since(started) >= MANUAL_P2P_TIMEOUT
                    {
                        self.pending = None;
                        self.saw_probing = false;
                        banner = Some("This direct traversal attempt did not succeed; continuing with the encrypted relay".into());
                    }
                }
                banner
            }
            _ => None,
        };
        self.last_settled_path = Some(next.path_kind);
        self.last_settled_rtt_ms = next.rtt_ms;
        if next.path_kind != Relay {
            self.saw_probing = false;
        }
        banner
    }
}

/// 仅将已建立路径归一化为可比较基线，`Connecting` 中间态返回 `None`。
const fn settled_path(
    kind: nndesk_domain::TransportPathKind,
) -> Option<nndesk_domain::TransportPathKind> {
    match kind {
        Connecting => None,
        other => Some(other),
    }
}

/// 兼容既有单步调用方的无状态封装：用 `previous` 构造一次性基线后观察 `next`，
/// 保留原有 `pending`/`saw_probing` 外部可变状态语义；会话窗口应优先持有 `PathFeedbackState`。
pub fn path_banner(
    previous: &TelemetrySnapshot,
    next: &TelemetrySnapshot,
    forced: bool,
    pending: &mut Option<Instant>,
    saw_probing: &mut bool,
    now: Instant,
) -> Option<String> {
    let mut state = PathFeedbackState {
        last_settled_path: settled_path(previous.path_kind),
        last_settled_rtt_ms: previous.rtt_ms,
        pending: *pending,
        saw_probing: *saw_probing,
    };
    let banner = state.observe(next, forced, now);
    *pending = state.pending;
    *saw_probing = state.saw_probing;
    banner
}
