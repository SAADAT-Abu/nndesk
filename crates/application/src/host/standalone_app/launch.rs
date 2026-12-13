//! 启动许可按应用去重，等待与取消按请求隔离。
//! @author kongweiguang

use super::{Kind, Message, Window, descriptor};
use nndesk_protocol::AppLaunchStatus as Status;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};

pub const LAUNCH_TIMEOUT_MS: u64 = 15000;

struct CandidateSelection {
    app: String,
    deadline: u64,
    windows: HashSet<u64>,
    reattach: bool,
}

#[derive(Default)]
pub struct LaunchPermit(AtomicU8);

impl LaunchPermit {
    /// 请求工作线程开始前必须抢占许可，防止取消成功后仍执行延迟启动。
    pub fn claim(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// 仅在启动线程尚未抢占时确认取消，已执行的程序不被强制终止。
    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Default)]
pub struct LaunchBook {
    waiting: BTreeMap<u64, (String, Option<u64>, u64, Option<u64>)>,
    started: HashSet<String>,
    completed: BTreeMap<u64, Status>,
    reattach: HashSet<u64>,
    candidates: BTreeMap<u64, CandidateSelection>,
    selected_reattach: HashSet<u64>,
    attached_reattach: HashSet<u64>,
}

impl LaunchBook {
    /// 重传不重置超时；显式选窗只能引用已发现的实例，绝不触发启动。
    pub fn begin(
        &mut self,
        id: u64,
        app: &str,
        target: Option<u64>,
        running: bool,
        now: u64,
    ) -> bool {
        if self.completed.contains_key(&id) || self.waiting.contains_key(&id) {
            return false;
        }
        self.candidates
            .retain(|_, candidate| now < candidate.deadline);
        let authorization_deadline = target.and_then(|target| {
            let previous = self
                .candidates
                .iter()
                .find_map(|(request, candidate)| (candidate.app == app).then_some(*request))?;
            let candidate = self.candidates.remove(&previous)?;
            if !candidate.windows.contains(&target) {
                return None;
            }
            if candidate.reattach {
                self.selected_reattach.insert(id);
            }
            Some(candidate.deadline)
        });
        self.waiting.insert(
            id,
            (
                app.to_owned(),
                target,
                now.saturating_add(LAUNCH_TIMEOUT_MS),
                authorization_deadline,
            ),
        );
        target.is_none() && !running && self.started.insert(app.to_owned())
    }

    /// 新连接没有可靠的旧实例标识，候选必须由用户重新确认且绝不启动程序。
    pub fn begin_reattach(&mut self, id: u64, app: &str, now: u64) {
        if !self.known(id) {
            self.begin(id, app, None, true, now);
            self.reattach.insert(id);
        }
    }

    /// 终态只保留轻量墓碑，不缓存标题和失效的绑定。
    pub fn known(&self, id: u64) -> bool {
        self.waiting.contains_key(&id) || self.completed.contains_key(&id)
    }

    /// 不持有进程句柄，取消只能撤销等待者。
    pub fn cancel(&mut self, id: u64) -> Option<Message> {
        if self.waiting.remove(&id).is_none() && self.candidates.remove(&id).is_none() {
            return None;
        }
        Some(self.finish(id, Status::Cancelled, Vec::new()))
    }

    /// 只有确认启动调用失败时释放许可；超时可能仍在后台启动，不能盲目重试。
    pub fn launch_failed(&mut self, id: u64) -> Option<Message> {
        let (app, _, _, _) = self.waiting.remove(&id)?;
        self.started.remove(&app);
        Some(self.finish(id, Status::Failed, Vec::new()))
    }

    /// 即使调用者已取消等待，已开始的启动确认失败后仍可释放该应用许可。
    pub fn forget_failed_app(&mut self, app: &str) {
        self.started.remove(app);
    }

    /// 已确认尚未启动的取消可以释放本次启动许可，下一次用户请求可重试。
    pub fn cancel_unstarted(&mut self, id: u64) -> Option<Message> {
        let (app, _, _, _) = self.waiting.get(&id)?;
        self.started.remove(app);
        self.cancel(id)
    }

    /// 等待中的其他请求仍需连接，不能因最后一个可见窗口摘除而中止。
    pub fn has_waiters(&self) -> bool {
        !self.waiting.is_empty() || !self.candidates.is_empty()
    }

    /// 拒绝和平台失败也必须有明确终态，避免客户端无限等待。
    pub fn fail(&mut self, id: u64, status: Status) -> Message {
        self.waiting.remove(&id);
        self.finish(id, status, Vec::new())
    }

    /// 重连选择只附着所选窗口树，消费标记避免后续请求误用旧授权。
    pub fn take_reattach_attachment(&mut self, id: u64) -> bool {
        self.attached_reattach.remove(&id)
    }

    /// 候选选择独立计时，避免启动耗时挤占用户选窗时间。
    pub fn poll(&mut self, app: &str, windows: &[Window], now: u64) -> Vec<Message> {
        self.candidates
            .retain(|_, candidate| now < candidate.deadline);
        let mut ready = Vec::new();
        self.waiting
            .retain(|&id, (name, target, deadline, authorization_deadline)| {
                if name != app {
                    return true;
                }
                let choices: Vec<_> = windows
                    .iter()
                    .filter(|window| {
                        window.app_id == app
                            && window.kind != Kind::TransientPopup
                            && window.rect.width > 0
                            && window.rect.height > 0
                            && target.map_or(
                                self.reattach.contains(&id) || window.kind == Kind::Main,
                                |selected| {
                                    selected == window.window_id
                                        && authorization_deadline.is_some_and(|until| now < until)
                                },
                            )
                    })
                    .take(256)
                    .map(descriptor)
                    .collect();
                let status = match choices.len() {
                    0 if target.is_some() => Status::Rejected,
                    0 if now < *deadline => return true,
                    0 => Status::Failed,
                    _ if self.reattach.contains(&id) => Status::MultipleCandidates,
                    1 if self.started.contains(app) => Status::StartedAndAttached,
                    1 => Status::Attached,
                    _ => Status::MultipleCandidates,
                };
                if status == Status::MultipleCandidates {
                    self.candidates.insert(
                        id,
                        CandidateSelection {
                            app: name.clone(),
                            deadline: now.saturating_add(LAUNCH_TIMEOUT_MS),
                            windows: choices.iter().map(|window| window.window_id).collect(),
                            reattach: self.reattach.contains(&id),
                        },
                    );
                }
                ready.push((id, status, choices));
                false
            });
        ready
            .into_iter()
            .map(|(id, status, windows)| self.finish(id, status, windows))
            .collect()
    }

    /// 限制历史内存；即使请求墓碑淘汰，启动许可也不随之释放。
    fn finish(
        &mut self,
        request_id: u64,
        status: Status,
        windows: Vec<super::Descriptor>,
    ) -> Message {
        self.reattach.remove(&request_id);
        if self.selected_reattach.remove(&request_id)
            && matches!(status, Status::Attached | Status::StartedAndAttached)
        {
            self.attached_reattach.insert(request_id);
        }
        if self.completed.len() >= 4096 {
            self.completed.pop_first();
        }
        self.completed.insert(request_id, status);
        Message::AppLaunchResult {
            request_id,
            status,
            windows,
            message: None,
        }
    }
}
