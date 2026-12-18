//! 独立应用连接只消费经宿主验证的实例快照，不持有任何平台资源。
//! @author kongweiguang

mod launch;
mod pending_input;
pub use launch::{LAUNCH_TIMEOUT_MS, LaunchBook, LaunchPermit, ReattachContinuity};
pub use pending_input::{PointerCoalescer, input_matches_binding, is_coalescible_pointer};

use crate::{ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind};
use nndesk_protocol::{
    AppWindowPauseReason as Pause, RemoteAppWindowDescriptor as Descriptor, RemoteAppWindowKind,
    RemoteAppWindowState as State,
};
use std::collections::{BTreeMap, HashSet};

pub const MAX_LIVE_APP_STREAMS: usize = 4;

/// 拖动时最后一条提交自带完整尺寸，预览不排队也不产生账本写入。
pub fn resize_preview(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowCommand {
            command: nndesk_protocol::RemoteAppWindowCommand::Resize { commit: false, .. },
            ..
        }
    )
}

/// 按请求上限截断而不是按成功数截断，防止大量缺失图标放大磁盘访问。
pub fn app_icons(paths: Vec<String>, mut extract: impl FnMut(&str) -> Option<Vec<u8>>) -> Message {
    use nndesk_protocol::{AppIconPayload, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES};
    let icons = paths
        .into_iter()
        .take(MAX_APP_ICONS)
        .filter(|path| path.len() <= MAX_APP_PATH_BYTES)
        .filter_map(|path| {
            let png_bytes = extract(&path)?;
            (1..=MAX_APP_ICON_BYTES)
                .contains(&png_bytes.len())
                .then_some(AppIconPayload { path, png_bytes })
        })
        .collect();
    Message::AppIconsResponse { icons }
}

/// 发现尺寸是物理像素，编码补边不能改变窗口坐标系。
pub fn descriptor(window: &Window) -> Descriptor {
    Descriptor {
        window_id: window.window_id,
        parent_window_id: window.parent_window_id,
        app_id: window.app_id.clone(),
        title: window.title.chars().take(512).collect(),
        kind: match window.kind {
            Kind::Main => RemoteAppWindowKind::Main,
            Kind::ModalDialog => RemoteAppWindowKind::ModalDialog,
            _ => RemoteAppWindowKind::Secondary,
        },
        x: window.rect.x,
        y: window.rect.y,
        width: window.rect.width.max(0) as u32,
        height: window.rect.height.max(0) as u32,
        dpi_scale_percent: window.dpi_scale_percent,
        minimized: window.minimized,
        maximized: window.maximized,
        focused: window.focused,
        stream_slot: None,
        generation: 0,
        state: State::PausedBudget,
    }
}

/// 同一输入连续链内，旧视频绑定允许路由到的当前持键所有者。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRoute {
    pub stream_slot: u16,
    pub generation: u64,
    pub input_epoch: u64,
}

#[derive(Clone, Debug)]
struct InputContinuity {
    epoch: u64,
    token: crate::WindowInstanceToken,
    aliases: BTreeMap<u64, u16>,
}

#[derive(Default)]
pub struct WindowSession {
    windows: BTreeMap<u64, Window>,
    catalog: BTreeMap<u64, Descriptor>,
    priorities: BTreeMap<u64, u64>,
    blocked: BTreeMap<u64, Pause>,
    surfaces: BTreeMap<u64, (u32, u32)>,
    rebind: HashSet<u64>,
    detached: HashSet<u64>,
    /// P1-02：会话级桌面阻断原因（锁屏/安全桌面）。存在时 reconcile() 对全部窗口
    /// 短路流排名与槽位分配，防止 PausedBudget 窗口在锁屏期间被重新分配槽位。
    desktop_blocked: Option<Pause>,
    input: BTreeMap<u64, InputContinuity>,
    retired_input_epochs: BTreeMap<u64, u64>,
    clock: u64,
    generation: u64,
    slot: u16,
    exhausted: bool,
}

impl WindowSession {
    /// 槽位耗尽必须结束连接，不能让迟到视频进入新的窗口绑定。
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }
    /// 实际纹理可能包含额外边框，不能以纹理大小覆盖输入用的物理外框。
    pub fn surface_changed(&mut self, id: u64, width: u32, height: u32) {
        self.surfaces.insert(id, (width, height));
        self.rebind.insert(id);
    }

    /// 目录与编码器共用同一尺寸来源，首次捕获前用外框向偶数补齐。
    pub fn surface(&self, item: &Descriptor) -> (u32, u32) {
        self.surfaces
            .get(&item.window_id)
            .copied()
            .unwrap_or_else(|| {
                (
                    item.width.next_multiple_of(2),
                    item.height.next_multiple_of(2),
                )
            })
    }

    /// 任意暂停/撤权边界立即退休旧 epoch，并记录下界防止在途旧按下复活。
    pub fn retire_input(&mut self, id: u64) {
        if let Some(current) = self.input.remove(&id) {
            let retired = self.retired_input_epochs.entry(id).or_default();
            *retired = (*retired).max(current.epoch);
        }
    }

    /// 只有当前精确流绑定上的普通归属事件才能采纳 epoch，释放事件没有此入口；
    /// 已退休 epoch 下界直接拒绝，防止软暂停期间的在途旧按下复活旧连续链。
    pub fn adopt_input_epoch(
        &mut self,
        id: u64,
        slot: u16,
        generation: u64,
        epoch: u64,
        target: &Window,
    ) -> bool {
        if epoch == 0
            || self
                .retired_input_epochs
                .get(&id)
                .is_some_and(|retired| epoch <= *retired)
            || self.bound(id, slot, generation) != Some(target)
        {
            return false;
        }
        if let Some(current) = self.input.get_mut(&id) {
            if current.epoch != epoch || !current.token.matches(&target.token) {
                return false;
            }
            current.aliases.insert(generation, slot);
            return true;
        }
        self.input.insert(
            id,
            InputContinuity {
                epoch,
                token: target.token.clone(),
                aliases: BTreeMap::from([(generation, slot)]),
            },
        );
        true
    }

    /// 返回当前已建立的输入连续 epoch；尚未有普通按下建立归属时返回 `None`。
    pub fn input_epoch(&self, id: u64) -> Option<u64> {
        self.input.get(&id).map(|current| current.epoch)
    }

    /// 旧视频绑定只有在同一 epoch、同一原生实例且未跨终止边界时才可路由到当前所有者。
    pub fn resolve_input_route(
        &self,
        id: u64,
        slot: u16,
        generation: u64,
        epoch: u64,
        target: &Window,
    ) -> Option<InputRoute> {
        let item = self.catalog.get(&id)?;
        if item.state != State::Streaming {
            return None;
        }
        let current_slot = item.stream_slot?;
        let current = self.input.get(&id)?;
        if current.epoch != epoch
            || !current.token.matches(&target.token)
            || !self
                .windows
                .get(&id)
                .is_some_and(|window| window.token.matches(&target.token))
            || current.aliases.get(&generation) != Some(&slot)
        {
            return None;
        }
        Some(InputRoute {
            stream_slot: current_slot,
            generation: item.generation,
            input_epoch: epoch,
        })
    }

    /// 设备自动重试只清除媒体捕获失败，不能借此解除锁屏或安全桌面等硬阻塞。
    pub fn retry(&mut self, id: u64) {
        self.clear_block_if(id, |reason| *reason == Pause::CaptureError);
    }

    /// 仅清除指定原因的硬阻塞，保留其他安全或资源屏障。
    pub fn clear_block_if(&mut self, id: u64, predicate: impl FnOnce(&Pause) -> bool) {
        if self.blocked.get(&id).is_some_and(predicate) {
            self.blocked.remove(&id);
        }
    }

    /// 按当前桌面状态在一轮内暂停全部实时未阻塞窗口，或在交互桌面恢复后无条件清除遗留桌面屏障。
    ///
    /// P1-02 根因修复：同时维护会话级 `desktop_blocked` 事实。旧实现仅给上一轮 Streaming
    /// 窗口登记暂停屏障，导致第 5+ 个处于 PausedBudget 的窗口在随后的 reconcile() 中
    /// 反而被分配新视频槽位并创建无用媒体 Runner。这里将桌面阻断提升为会话级事实，
    /// reconcile() 据此对全部窗口短路流排名与槽位分配。
    ///
    /// 返回本轮新暂停目标的原目录代次，宿主据此在发布新目录前先发送确切的硬暂停原因；
    /// 重复扫描不会再次返回已暂停窗口，且不依赖上一次桌面状态边沿，避免两次扫描间 UAC 恢复丢失清除。
    /// 新暂停窗口同步登记 rebind，确保未经过 scan 的桌面恢复也会换槽换代并下发目录。
    pub fn reconcile_desktop(&mut self, desktop: Result<(), Pause>) -> Vec<(u64, u64, Pause)> {
        match desktop {
            Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => {
                self.desktop_blocked = Some(reason);
                for id in self.catalog.keys().copied().collect::<Vec<_>>() {
                    self.retire_input(id);
                }
                let paused: Vec<_> = self
                    .catalog
                    .values()
                    .filter(|item| {
                        item.state == State::Streaming
                            && !self.blocked.contains_key(&item.window_id)
                    })
                    .map(|item| (item.window_id, item.generation, reason))
                    .collect();
                for (id, _, reason) in &paused {
                    self.blocked.insert(*id, *reason);
                    self.rebind.insert(*id);
                }
                paused
            }
            Ok(()) => {
                self.desktop_blocked = None;
                let ids: Vec<u64> = self.catalog.keys().copied().collect();
                for id in ids {
                    self.clear_block_if(id, |reason| {
                        matches!(reason, Pause::Locked | Pause::UacOrSecureDesktop)
                    });
                }
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }
    /// 只有本次校准中仍存在且代次一致的窗口才能接受命令，包括暂停窗口。
    pub fn target(&self, id: u64, generation: u64) -> Option<&Window> {
        (self.catalog.get(&id)?.generation == generation).then(|| self.windows.get(&id))?
    }

    /// 摘除只依赖连接内不复用的窗口编号，不受正常尺寸变化造成的流换代影响。
    pub fn current_target(&self, id: u64) -> Option<&Window> {
        self.catalog
            .contains_key(&id)
            .then(|| self.windows.get(&id))?
    }

    /// 输入和异步媒体回调共用三元组，防止迟到事件影响新流。
    pub fn bound(&self, id: u64, slot: u16, generation: u64) -> Option<&Window> {
        (self.catalog.get(&id)?.stream_slot == Some(slot)).then(|| self.target(id, generation))?
    }

    /// 快照按会话编号排序，方便组合根对账并回收消失的实例。
    pub fn catalog(&self) -> impl Iterator<Item = &Descriptor> {
        self.catalog.values()
    }

    /// 同一个连接只拆分一次码率，无前台窗口时不虚构全速流。
    pub fn budget(&self, id: u64, total: u32, fps: u16) -> (u32, u16) {
        let count = self
            .catalog()
            .filter(|item| item.stream_slot.is_some())
            .count();
        (
            nndesk_domain::stream::display_bitrate_kbps(total, count),
            if self.catalog.get(&id).is_some_and(|item| item.focused) {
                fps
            } else {
                fps.min(15)
            },
        )
    }

    /// 只调整流预算优先级，不重建健康流也不解除任何硬阻塞。
    pub fn prioritize(&mut self, id: u64) {
        self.clock += 1;
        self.priorities.insert(id, self.clock);
    }

    /// 被动发现的前台变化只提升预算顺序，绝不清理锁屏/捕获失败等硬阻塞。
    pub fn observe_foreground(&mut self, id: u64) {
        self.prioritize(id);
    }

    /// 兼容旧调用名：显式聚焦只提升优先级，健康流保留槽位与代次。
    pub fn focus(&mut self, id: u64) {
        self.prioritize(id);
    }

    /// 仅旧版观看端明确需要恢复时，显式为本窗分配全新流槽并换代。
    pub fn rebind_for_legacy_recovery(&mut self, id: u64) {
        if self
            .catalog
            .get(&id)
            .is_some_and(|item| item.stream_slot.is_some())
        {
            self.rebind.insert(id);
        }
    }

    /// 失败窗口退出预算，兄弟流不参与重建。
    pub fn pause(&mut self, id: u64, reason: Pause) {
        self.retire_input(id);
        // 终止型媒体事件不得在恢复后复用已退出 Runner 的旧槽位和代次。
        self.rebind.insert(id);
        self.blocked.insert(id, reason);
    }

    /// 只有显式重新附着才恢复被本地关闭的窗口壳。
    pub fn attach(&mut self, id: u64) {
        self.detached.remove(&id);
        self.prioritize(id);
    }

    /// 保留排除标记，防止下次系统事件把刚摘除的窗口自动加回。
    pub fn detach(&mut self, id: u64) {
        self.retire_input(id);
        self.detached.insert(id);
    }

    /// 先过滤最小化与阻塞窗口，再按最近聚焦顺序选择预算内的流；
    /// 窗口消失时同时清理输入连续链与已退休 epoch 下界，避免新实例被旧编号锁死。
    pub fn reconcile(&mut self, snapshot: impl IntoIterator<Item = Window>) -> Vec<Message> {
        let mut next = BTreeMap::new();
        for window in snapshot {
            let id = window.window_id;
            if matches!(
                window.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            ) || self.detached.contains(&id)
                || next.len() >= 256
            {
                continue;
            }
            if window.focused && !self.windows.get(&id).is_some_and(|old| old.focused) {
                self.observe_foreground(id);
            }
            // P1-01 根因修复：最小化建模为实时环境状态事实而非边沿触发。
            // 旧实现仅在 old.minimized==true → new.minimized==false 边沿时清除 Pause::Minimized，
            // 导致捕获线程先报 Minimized、发现线程下一轮扫描前用户已还原时，
            // 前后快照均为 minimized==false，缺少 true→false 边沿而永久停在暂停态。
            // 这里只要最新可信快照明确报告 minimized==false 就无条件清除该屏障。
            if !window.minimized {
                self.clear_block_if(id, |reason| *reason == Pause::Minimized);
            }
            next.insert(id, window);
        }
        self.priorities.retain(|id, _| next.contains_key(id));
        self.blocked.retain(|id, _| next.contains_key(id));
        self.surfaces.retain(|id, _| {
            self.windows
                .get(id)
                .zip(next.get(id))
                .is_some_and(|(old, new)| {
                    old.rect.width == new.rect.width
                        && old.rect.height == new.rect.height
                        && old.token == new.token
                })
        });
        let mut ranked: Vec<_> = next
            .values()
            .filter(|window| !window.minimized && !self.blocked.contains_key(&window.window_id))
            .map(|window| window.window_id)
            .collect();
        // P1-02：会话级桌面阻断存在时，流排名整体短路——所有窗口统一处于桌面阻断态，
        // 防止 PausedBudget 窗口在锁屏/安全桌面期间被重新分配槽位并创建无用 Runner。
        if self.desktop_blocked.is_some() {
            ranked.clear();
        }
        ranked.sort_by_key(|id| {
            std::cmp::Reverse(self.priorities.get(id).copied().unwrap_or_default())
        });
        ranked.truncate(MAX_LIVE_APP_STREAMS);
        let mut messages = Vec::new();
        let mut catalog = BTreeMap::new();
        for (&id, window) in &next {
            let mut item = descriptor(window);
            let pause = if window.minimized {
                Some(Pause::Minimized)
            } else if let Some(reason) = self.blocked.get(&id) {
                Some(*reason)
            } else if let Some(reason) = self.desktop_blocked {
                // P1-02：桌面阻断期间，未显式阻塞的窗口也统一归入桌面阻断原因，
                // 而非 BudgetSuspended，确保观看端显示正确的锁屏/安全桌面提示。
                Some(reason)
            } else if !ranked.contains(&id) {
                Some(Pause::BudgetSuspended)
            } else {
                None
            };
            item.state = match pause {
                Some(Pause::Minimized) => State::PausedMinimized,
                Some(Pause::BudgetSuspended) => State::PausedBudget,
                Some(_) => State::PausedBlocked,
                None => State::Streaming,
            };
            if let Some(old) = self.catalog.get(&id).filter(|old| {
                old.state == item.state
                    && !self.rebind.contains(&id)
                    && old.width == item.width
                    && old.height == item.height
                    && old.dpi_scale_percent == item.dpi_scale_percent
                    && self.windows[&id].token.matches(&window.token)
            }) {
                item.stream_slot = old.stream_slot;
                item.generation = old.generation;
            } else {
                self.generation += 1;
                item.generation = self.generation;
                if let Some(reason) = pause {
                    messages.push(Message::AppWindowPauseNotice {
                        window_id: id,
                        generation: item.generation,
                        reason,
                    });
                } else {
                    if self.slot == 65534 {
                        self.exhausted = true;
                        item.state = State::PausedBlocked;
                        messages.push(Message::SessionClosing {
                            reason: "应用视频槽位耗尽，请重新连接".into(),
                        });
                        catalog.insert(id, item);
                        break;
                    }
                    self.slot += 1;
                    item.stream_slot = Some(self.slot);
                    let (width, height) = self.surface(&item);
                    messages.push(Message::AppWindowStreamBound {
                        window_id: id,
                        stream_slot: self.slot,
                        generation: item.generation,
                        width,
                        height,
                        dpi_scale_percent: item.dpi_scale_percent,
                    });
                }
            }
            let continuous = item.state == State::Streaming
                && self.catalog.get(&id).is_some_and(|old| {
                    old.state == State::Streaming
                        && self
                            .windows
                            .get(&id)
                            .is_some_and(|previous| previous.token.matches(&window.token))
                });
            if continuous {
                if let Some(current) = self.input.get_mut(&id)
                    && current.token.matches(&window.token)
                    && let Some(slot) = item.stream_slot
                {
                    current.aliases.insert(item.generation, slot);
                }
            } else {
                // 新实例、暂停恢复和任何非 Streaming 状态都不得继承旧 aliases。
                self.retire_input(id);
            }
            catalog.insert(id, item);
        }
        for id in self.input.keys().copied().collect::<Vec<_>>() {
            if !next.contains_key(&id) {
                self.retire_input(id);
            }
        }
        self.retired_input_epochs
            .retain(|id, _| next.contains_key(id));
        self.windows = next;
        self.rebind.clear();
        if catalog != self.catalog {
            self.catalog = catalog;
            messages.insert(
                0,
                Message::AppWindowCatalogUpdate {
                    windows: self.catalog().cloned().collect(),
                },
            );
        }
        messages
    }
}
