//! 启动许可按应用去重，等待与取消按请求隔离。
//! @author kongweiguang

use super::{Kind, Message, Window, descriptor};
use nndesk_protocol::AppLaunchStatus as Status;
use std::collections::{BTreeMap, HashSet};

pub const LAUNCH_TIMEOUT_MS: u64 = 15000;

#[derive(Default)]
pub struct LaunchBook {
    waiting: BTreeMap<u64, (String, Option<u64>, u64)>,
    started: HashSet<String>,
    completed: BTreeMap<u64, Status>,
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
        self.waiting.insert(
            id,
            (
                app.to_owned(),
                target,
                now.saturating_add(LAUNCH_TIMEOUT_MS),
            ),
        );
        target.is_none() && !running && self.started.insert(app.to_owned())
    }

    /// 终态只保留轻量墓碑，不缓存标题和失效的绑定。
    pub fn known(&self, id: u64) -> bool {
        self.waiting.contains_key(&id) || self.completed.contains_key(&id)
    }

    /// 不持有进程句柄，取消只能撤销等待者。
    pub fn cancel(&mut self, id: u64) -> Option<Message> {
        self.waiting.remove(&id)?;
        Some(self.finish(id, Status::Cancelled, Vec::new()))
    }

    /// 拒绝和平台失败也必须有明确终态，避免客户端无限等待。
    pub fn fail(&mut self, id: u64, status: Status) -> Message {
        self.waiting.remove(&id);
        self.finish(id, status, Vec::new())
    }

    /// 单次扫描结算所有等待者；多个主窗口必须由调用方重新提交选窗请求。
    pub fn poll(&mut self, app: &str, windows: &[Window], now: u64) -> Vec<Message> {
        let mut ready = Vec::new();
        self.waiting.retain(|&id, (name, target, deadline)| {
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
                        && target.map_or(window.kind == Kind::Main, |selected| {
                            selected == window.window_id
                        })
                })
                .take(256)
                .map(descriptor)
                .collect();
            let status = match choices.len() {
                0 if target.is_some() => Status::Rejected,
                0 if now < *deadline => return true,
                0 => Status::Failed,
                1 if self.started.contains(app) => Status::StartedAndAttached,
                1 => Status::Attached,
                _ => Status::MultipleCandidates,
            };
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
