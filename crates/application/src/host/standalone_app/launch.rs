//! 启动许可按应用去重，等待与取消按请求隔离。
//! @author kongweiguang

use super::{Kind, Message, Window, descriptor};
use crate::WindowInstanceToken;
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

/// 重连时宿主可证明的窗口连续性；无连续性证明时仍须用户显式选窗，不能仅凭候选数量静默授权。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReattachContinuity {
    /// 上次已附着的原生窗口实例令牌；同一令牌仍在候选集中即可无缝恢复原窗口。
    pub previous_token: Option<WindowInstanceToken>,
    /// 同一应用全部已验证附着的窗口令牌（最近活动优先），用于恢复幸存的多顶层窗口。
    pub previous_tokens: Vec<WindowInstanceToken>,
    /// 宿主已确认当前仅存在唯一进程实例且无竞争实例时，才允许单候选自动恢复。
    pub single_instance: bool,
}

#[derive(Default)]
pub struct LaunchBook {
    waiting: BTreeMap<u64, (String, Option<u64>, u64, Option<u64>)>,
    started: HashSet<String>,
    completed: BTreeMap<u64, Status>,
    reattach: HashSet<u64>,
    reattach_continuity: BTreeMap<u64, ReattachContinuity>,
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
        self.begin_reattach_with_continuity(id, app, now, ReattachContinuity::default());
    }

    /// 携带宿主已验证的窗口连续性发起重连；仅连续性命中时跳过选窗，歧义候选仍走显式选择。
    pub fn begin_reattach_with_continuity(
        &mut self,
        id: u64,
        app: &str,
        now: u64,
        continuity: ReattachContinuity,
    ) {
        if !self.known(id) {
            self.begin(id, app, None, true, now);
            self.reattach.insert(id);
            self.reattach_continuity.insert(id, continuity);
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
                let eligible: Vec<_> = windows
                    .iter()
                    .filter(|window| {
                        window.app_id == app
                            && !matches!(
                                window.kind,
                                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
                            )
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
                    .collect();
                let mut choices: Vec<_> =
                    eligible.iter().map(|window| descriptor(window)).collect();
                let reattach = self.reattach.contains(&id);
                let mut resumed = false;
                if reattach && target.is_none() {
                    let continuity = self.reattach_continuity.get(&id);
                    let remembered: Vec<&WindowInstanceToken> = continuity
                        .map(|continuity| {
                            continuity
                                .previous_tokens
                                .iter()
                                .chain(continuity.previous_token.iter())
                                .collect()
                        })
                        .unwrap_or_default();
                    let exact = remembered.iter().find_map(|previous| {
                        eligible
                            .iter()
                            .position(|window| previous.matches(&window.token))
                    });
                    if let Some(index) = exact {
                        // 同一原生实例令牌证明即原先附着窗口，只恢复该窗口树，不再让用户重复挑选。
                        choices = vec![descriptor(eligible[index])];
                        resumed = true;
                    } else if remembered.is_empty()
                        && eligible.len() == 1
                        && continuity.is_some_and(|continuity| continuity.single_instance)
                    {
                        // 关键修正：一旦记住了上次附着的实例却已对不上（例如 A 已关闭、只剩无关的 B），
                        // 单候选数量不能当作“同一应用仍在运行”的证据，必须让用户显式选窗。
                        resumed = true;
                    }
                }
                let status = match choices.len() {
                    0 if target.is_some() => Status::Rejected,
                    0 if now < *deadline => return true,
                    0 => Status::Failed,
                    _ if reattach && !resumed => Status::MultipleCandidates,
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
                            reattach,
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
        let reattach = self.reattach.remove(&request_id);
        self.reattach_continuity.remove(&request_id);
        let selected = self.selected_reattach.remove(&request_id);
        if (selected || reattach) && matches!(status, Status::Attached | Status::StartedAndAttached)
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
