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

#[derive(Default)]
pub struct WindowSession {
    windows: BTreeMap<u64, Window>,
    catalog: BTreeMap<u64, Descriptor>,
    priorities: BTreeMap<u64, u64>,
    blocked: BTreeMap<u64, Pause>,
    surfaces: BTreeMap<u64, (u32, u32)>,
    rebind: HashSet<u64>,
    detached: HashSet<u64>,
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
    /// 返回本轮新暂停目标的原目录代次，宿主据此在发布新目录前先发送确切的硬暂停原因；
    /// 重复扫描不会再次返回已暂停窗口，且不依赖上一次桌面状态边沿，避免两次扫描间 UAC 恢复丢失清除。
    pub fn reconcile_desktop(&mut self, desktop: Result<(), Pause>) -> Vec<(u64, u64, Pause)> {
        match desktop {
            Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => {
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
                }
                paused
            }
            Ok(()) => {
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
        self.blocked.insert(id, reason);
    }

    /// 只有显式重新附着才恢复被本地关闭的窗口壳。
    pub fn attach(&mut self, id: u64) {
        self.detached.remove(&id);
        self.prioritize(id);
    }

    /// 保留排除标记，防止下次系统事件把刚摘除的窗口自动加回。
    pub fn detach(&mut self, id: u64) {
        self.detached.insert(id);
    }

    /// 先过滤最小化与阻塞窗口，再按最近聚焦顺序选择预算内的流。
    pub fn reconcile(&mut self, snapshot: impl IntoIterator<Item = Window>) -> Vec<Message> {
        let mut next = BTreeMap::new();
        for window in snapshot {
            let id = window.window_id;
            if window.kind == Kind::TransientPopup
                || self.detached.contains(&id)
                || next.len() >= 256
            {
                continue;
            }
            if window.focused && !self.windows.get(&id).is_some_and(|old| old.focused) {
                self.observe_foreground(id);
            }
            if !window.minimized && self.windows.get(&id).is_some_and(|old| old.minimized) {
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
            catalog.insert(id, item);
        }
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
