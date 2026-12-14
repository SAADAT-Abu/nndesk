//! 会话级显示器拓扑同步状态机：
//! 跟踪单会话已发送的拓扑代际、输入注入器同步代际与漂移探测节流，
//! 确保多会话并发时任一会话触发的拓扑变更都会完整送达其他会话，发送失败时按 tick 自动重试，
//! 并在异步枚举期间发生关屏/代际推进时拒绝过期快照覆写。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::SessionId;
use nndesk_protocol::DisplayDescriptor;

use crate::{AppError, host::HostSessionOrchestrator, ports::media::DisplayInfo};

/// 单会话的显示器拓扑送达与漂移探测状态。
#[derive(Clone, Debug)]
pub struct SessionTopologySyncState {
    last_delivered_gen: u64,
    last_injector_gen: u64,
    last_probe_at: Option<Instant>,
    pending_resync: bool,
}

impl SessionTopologySyncState {
    /// 切屏入队和本地发送均成功才可确认操作，任一等待点过期都应让新代际接管。
    pub async fn publish_control(
        current: impl Fn() -> bool,
        switch: impl FnOnce() -> Result<(), AppError>,
        broadcast: impl Future<Output = Result<(), AppError>>,
    ) -> Result<(), AppError> {
        let ensure_current = || {
            current()
                .then_some(())
                .ok_or_else(|| AppError::Cancelled("显示器状态已变化".into()))
        };
        ensure_current()?;
        switch()?;
        ensure_current()?;
        broadcast.await?;
        ensure_current()
    }

    /// 优先核对驱动提供的设备名。无名句柄只允许认领唯一新增虚拟屏，尺寸和临时编号都不能排除串槽。
    pub fn attachment_target<'a>(
        displays: &'a [DisplayInfo],
        previous: &std::collections::HashSet<String>,
        expected: Option<&str>,
    ) -> Option<&'a DisplayInfo> {
        let mut candidates = displays.iter().filter(|display| {
            display.is_virtual
                && !display.name.trim().is_empty()
                && match expected {
                    Some(name) => name.eq_ignore_ascii_case(&display.name),
                    None => !previous
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&display.name)),
                }
        });
        let target = candidates.next()?;
        candidates.next().is_none().then_some(target)
    }

    /// 运行期探测保留空结果，让调用方重试，避免握手默认屏被当作真实设备提交。
    pub fn probe_descriptors(displays: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
        displays.iter().map(DisplayInfo::to_descriptor).collect()
    }

    /// 握手未携带已发送代际，首次 tick 从保留值零开始补发，覆盖创建任务之前的变更。
    pub fn for_startup() -> Self {
        Self::new(0)
    }

    /// 会话建立时沿用握手快照，不继承其他会话未完成的探测请求。
    pub fn new(initial_generation: u64) -> Self {
        Self {
            last_delivered_gen: initial_generation,
            last_injector_gen: initial_generation,
            last_probe_at: None,
            pending_resync: false,
        }
    }

    /// 注入器只上报一次请求，先记账再节流，避免冷却期、空枚举或代际冲突吞掉唯一的恢复机会。
    pub fn should_probe_drift(
        &mut self,
        now: Instant,
        cooldown: Duration,
        resync_requested: bool,
        captured_drifted: bool,
    ) -> bool {
        self.pending_resync |= resync_requested;
        if !self.pending_resync && !captured_drifted {
            return false;
        }
        self.last_probe_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
    }

    /// 记录本次异步枚举探测发起时刻。
    pub fn mark_probed(&mut self, now: Instant) {
        self.last_probe_at = Some(now);
    }

    /// 同屏仍按媒体层的像素对齐规则核验。输入请求遇到原屏消失或换号时，旧帧尺寸不能否决新拓扑。
    pub fn accepts_drift_probe(
        &self,
        previous: &DisplayDescriptor,
        refreshed: &[DisplayDescriptor],
        matches_capture: impl FnOnce(&DisplayDescriptor) -> bool,
    ) -> bool {
        let current = refreshed.iter().find(|display| display.id == previous.id);
        if self.pending_resync
            && !refreshed.is_empty()
            && current.is_none_or(|display| !display.name.eq_ignore_ascii_case(&previous.name))
        {
            return true;
        }
        current.is_some_and(matches_capture)
    }

    /// 周期与直接枚举共用同一提交校验，无法定位的快照不能消费唯一一次输入请求。
    pub fn commit_probe(
        &mut self,
        orchestrator: &HostSessionOrchestrator,
        session_id: SessionId,
        base_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        let generation =
            orchestrator.try_commit_drifted_displays(session_id, base_generation, displays)?;
        self.pending_resync = false;
        Some(generation)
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

    /// 发送成功只停止本地重试，不代表对端已应用新拓扑或旧输入已排空。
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
