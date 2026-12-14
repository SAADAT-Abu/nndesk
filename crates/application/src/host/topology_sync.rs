//! 会话级显示器拓扑同步状态机：
//! 跟踪单会话已送达的拓扑代际、输入注入器同步代际与漂移探测节流，
//! 确保多会话并发时任一会话触发的拓扑变更都会完整送达其他会话，发送失败时按 tick 自动重试，
//! 并在异步枚举期间发生关屏/代际推进时拒绝过期快照覆写。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::SessionId;
use nndesk_protocol::DisplayDescriptor;

use crate::host::HostSessionOrchestrator;

/// 单会话的显示器拓扑送达与漂移探测状态。
#[derive(Clone, Debug)]
pub struct SessionTopologySyncState {
    last_delivered_gen: u64,
    last_injector_gen: u64,
    last_probe_at: Option<Instant>,
}

impl SessionTopologySyncState {
    /// 以会话建立时已知的初始拓扑代际构造同步状态机。
    pub fn new(initial_generation: u64) -> Self {
        Self {
            last_delivered_gen: initial_generation,
            last_injector_gen: initial_generation,
            last_probe_at: None,
        }
    }

    /// 判断当前 tick 是否应发起一次异步系统显示器枚举探测（受冷却窗口节流）。
    pub fn should_probe_drift(
        &self,
        now: Instant,
        cooldown: Duration,
        resync_requested: bool,
        captured_drifted: bool,
    ) -> bool {
        if !resync_requested && !captured_drifted {
            return false;
        }
        self.last_probe_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
    }

    /// 记录本次异步枚举探测发起时刻。
    pub fn mark_probed(&mut self, now: Instant) {
        self.last_probe_at = Some(now);
    }

    /// 检查该会话是否有尚未成功送达对端的更新拓扑代际：
    /// - 若会话已失效或已送达最新代际，返回 `None`；
    /// - 否则返回 `Some((cur_gen, need_injector_sync, displays))`，其中 `need_injector_sync` 表示注入器尚需刷新。
    pub fn pending_delivery(
        &self,
        orchestrator: &HostSessionOrchestrator,
        session_id: SessionId,
    ) -> Option<(u64, bool, Vec<DisplayDescriptor>)> {
        if !orchestrator.is_session_active(session_id) {
            return None;
        }
        let (cur_gen, displays) = orchestrator.displays_with_generation();
        if cur_gen <= self.last_delivered_gen {
            return None;
        }
        let need_injector_sync = cur_gen > self.last_injector_gen;
        Some((cur_gen, need_injector_sync, displays))
    }

    /// 标记本会话的输入注入器已同步至指定拓扑代际。
    pub fn mark_injector_synced(&mut self, generation: u64) {
        if generation > self.last_injector_gen {
            self.last_injector_gen = generation;
        }
    }

    /// 仅在 `DisplayTopology` 控制消息成功发送至对端后推进已送达代际；发送失败时不调用以便下次 tick 自动重试。
    pub fn mark_delivered(&mut self, generation: u64) {
        if generation > self.last_delivered_gen {
            self.last_delivered_gen = generation;
        }
    }

    /// 返回当前已成功送达对端的拓扑代际（供外置测试断言）。
    pub fn last_delivered_generation(&self) -> u64 {
        self.last_delivered_gen
    }
}
