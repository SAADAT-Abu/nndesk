//! 每台设备一个单应用连接，窗口和请求在连接任务中串行对账。
//! @author kongweiguang

mod actor;
mod bridge;
mod clipboard;
mod connection;
mod intent;
mod policy;
mod routing;
mod video;

use self::{
    bridge::{Bridge, Intent, Ticket, wire_input},
    routing::{Binding, Router},
};
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    windowing::StandaloneCommand,
};
use nndesk_application::{ControlMessage, ports::media::DecodedFrame};
use nndesk_domain::{DeviceId, QuickLaunchApp, SessionId};
use nndesk_media::AtomicLatestFrameSlot;
use nndesk_protocol::{
    AppLaunchStatus, AppWindowPauseReason, RemoteAppWindowDescriptor, RemoteAppWindowState,
};
use nndesk_ui::{
    AppWindowCandidate, StandaloneAppWindowSnapshot as Snapshot,
    StandaloneAppWindowStatus as Status,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

type FrameSlot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

/// 各类控制操作共用写入期限，确保拥塞时仍可进入断线与资源回收流程。
async fn send_control(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    message: &ControlMessage,
) -> Result<(), nndesk_application::AppError> {
    policy::bounded_control_write(
        transport.send_control(message),
        std::time::Duration::from_secs(2),
    )
    .await
}

pub(crate) struct Session {
    sender: UnboundedSender<Intent>,
    cancel: CancellationToken,
    done: tokio::sync::watch::Receiver<bool>,
}

struct WindowState {
    app: QuickLaunchApp,
    snapshot: Snapshot,
    frames: Option<FrameSlot>,
    ticket: Option<Ticket>,
    paused_slot: Option<u16>,
    request: Option<u64>,
    candidates: Vec<u64>,
    bridge: Arc<Bridge>,
}

struct Actor {
    runtime: Arc<DesktopRuntime>,
    device: DeviceId,
    logical_id: SessionId,
    generation: u64,
    sender: UnboundedSender<Intent>,
    receiver: UnboundedReceiver<Intent>,
    router: Router,
    windows: BTreeMap<SessionId, WindowState>,
    requests: HashMap<u64, SessionId>,
    cancelled_requests: std::collections::HashSet<u64>,
    detached_windows: std::collections::HashSet<u64>,
    requested_icons: std::collections::HashSet<String>,
    supports_icons: bool,
    next_request: u64,
    cancel: CancellationToken,
    done: tokio::sync::watch::Sender<bool>,
    profile: nndesk_domain::StreamProfile,
}

impl Session {
    /// 同设备入口共享一个单写者，避免重复拨号和重复鉴权。
    pub(crate) fn start(
        runtime: Arc<DesktopRuntime>,
        device: DeviceId,
        app: QuickLaunchApp,
    ) -> Arc<Self> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let (done, done_rx) = tokio::sync::watch::channel(false);
        let session = Arc::new(Self {
            sender: sender.clone(),
            cancel: cancel.clone(),
            done: done_rx,
        });
        let mut profile = runtime
            .resolve_device_record(device)
            .map(|record| record.default_profile)
            .unwrap_or_else(nndesk_domain::StreamProfile::balanced);
        profile.audio_enabled = false;
        let mut actor = Actor {
            runtime: runtime.clone(),
            device,
            logical_id: SessionId::new(),
            generation: 0,
            sender,
            receiver,
            router: Router::default(),
            windows: BTreeMap::new(),
            requests: HashMap::new(),
            cancelled_requests: Default::default(),
            detached_windows: Default::default(),
            requested_icons: Default::default(),
            supports_icons: false,
            next_request: 0,
            cancel,
            done,
            profile,
        };
        actor.add(app);
        runtime.runtime_handle.spawn(actor.run());
        session
    }

    /// 先通知全部设备退出，避免顺序等待推迟其他会话的撤权。
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 停机先中断所有等待，再按统一截止时间等待资源撤销完成。
    pub(crate) async fn shutdown(&self, deadline: std::time::Instant) {
        self.cancel.cancel();
        let mut done = self.done.clone();
        if !*done.borrow() {
            let _ = tokio::time::timeout_at(deadline.into(), done.changed()).await;
        }
    }
    /// 只向当前连接投递启动意图；应用相同则由运行时聚焦既有壳。
    pub(crate) fn launch(&self, app: QuickLaunchApp) -> Result<(), String> {
        self.sender
            .send(Intent::Launch(app))
            .map_err(|_| "应用会话已关闭，请重试".into())
    }
}

impl Actor {
    /// 每个显式启动入口分配稳定壳，多个远端窗口仍共用设备连接。
    fn add(&mut self, app: QuickLaunchApp) -> SessionId {
        let app_id = app.app_id.clone().unwrap_or_default();
        if let Some(shell) = self.router.find_app(&app_id) {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::Standalone(Box::new(
                    StandaloneCommand::Focus { shell_id: shell },
                )));
            return shell;
        }
        let shell = self.router.create_shell(app_id);
        let snapshot = Snapshot {
            app_name: app.name.clone(),
            device_name: self.runtime.resolve_device_display_name(self.device),
            status: Status::Connecting {
                stage: "正在连接设备".into(),
            },
            clipboard_enabled: self.profile.clipboard_sync,
            ..Default::default()
        };
        self.windows.insert(
            shell,
            WindowState {
                app,
                snapshot,
                frames: None,
                ticket: None,
                paused_slot: None,
                request: None,
                candidates: Vec::new(),
                bridge: Bridge::new(shell, None, self.sender.clone()),
            },
        );
        self.publish(shell);
        shell
    }

    /// 快照和帧槽一起交给 UI，旧代次的桥接器只持有旧票据。
    fn publish(&mut self, shell: SessionId) {
        let Some(state) = self.windows.get_mut(&shell) else {
            return;
        };
        if state.bridge.ticket != state.ticket {
            state.bridge = Bridge::new(shell, state.ticket, self.sender.clone());
        }
        let bridge = state.bridge.clone();
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::Standalone(Box::new(
                StandaloneCommand::Upsert {
                    shell_id: shell,
                    snapshot: Box::new(state.snapshot.clone()),
                    bridge,
                    frames: state.frames.clone(),
                },
            )));
    }

    /// 重连期间撤销全部输入与帧槽，不清理用户仍可看到的窗口。
    fn disconnected(&mut self, attempt: u32) {
        for state in self.windows.values_mut() {
            state.ticket = None;
            state.frames = None;
            state.paused_slot = None;
            state.request = None;
            state.candidates.clear();
            state.snapshot.window_id = 0;
            state.snapshot.stream_slot = None;
            state.snapshot.generation = 0;
            state.snapshot.status = Status::Reconnecting {
                attempt,
                max_attempts: 3,
            };
        }
        self.requests.clear();
        self.cancelled_requests.clear();
        self.detached_windows.clear();
        self.requested_icons.clear();
        self.supports_icons = false;
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }

    /// 关闭连接前立即撤销帧与输入票据，避免异步清理期间继续操作旧窗口。
    fn revoke_bindings(&mut self) {
        for state in self.windows.values_mut() {
            state.ticket = None;
            state.frames = None;
            state.snapshot.stream_slot = None;
        }
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }

    /// 显式启动与重连查找使用不同消息，断线后绝不盲目重启进程。
    async fn request(
        &mut self,
        shell: SessionId,
        target: Option<u64>,
        reattach: bool,
        transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    ) -> Result<(), nndesk_application::AppError> {
        let Some(state) = self.windows.get_mut(&shell) else {
            return Ok(());
        };
        self.next_request = self.next_request.saturating_add(1);
        let id = self.next_request;
        state.request = Some(id);
        state.candidates.clear();
        state.snapshot.status = Status::Launching {
            app_name: state.app.name.clone(),
            can_cancel: true,
        };
        let message = policy::request(id, &state.app, target, reattach);
        self.requests.insert(id, shell);
        self.publish(shell);
        send_control(transport, &message).await
    }

    /// 会话只处理当前请求的结果；取消后的迟到结果不创建窗口。
    fn launch_result(
        &mut self,
        request_id: u64,
        status: AppLaunchStatus,
        list: Vec<RemoteAppWindowDescriptor>,
        message: Option<String>,
    ) {
        let Some(shell) = self.requests.remove(&request_id) else {
            return;
        };
        let Some(state) = self.windows.get_mut(&shell) else {
            return;
        };
        if state.request != Some(request_id) {
            return;
        }
        state.request = None;
        match status {
            AppLaunchStatus::Attached | AppLaunchStatus::StartedAndAttached if list.len() == 1 => {
                if self.router.attach(shell, list[0].window_id) {
                    state.snapshot.window_id = list[0].window_id;
                    state.snapshot.generation = list[0].generation;
                    state.snapshot.status = Status::Launching {
                        app_name: state.app.name.clone(),
                        can_cancel: false,
                    };
                } else {
                    state.snapshot.status = Status::Failed {
                        message: "远端窗口绑定冲突".into(),
                    };
                }
            }
            AppLaunchStatus::MultipleCandidates if !list.is_empty() => {
                state.candidates = list.iter().map(|item| item.window_id).collect();
                state.snapshot.status = Status::SelectCandidate {
                    app_name: state.app.name.clone(),
                    candidates: list
                        .into_iter()
                        .map(|item| AppWindowCandidate {
                            window_id: item.window_id,
                            title: item.title,
                        })
                        .collect(),
                };
            }
            _ => {
                state.snapshot.status = Status::Failed {
                    message: message.unwrap_or_else(|| "远端应用无法打开或已取消".into()),
                }
            }
        }
        self.publish(shell);
    }

    /// 目录是全量快照，换代先禁输入并撤销旧帧，再等待新绑定。
    fn catalog(&mut self, mut list: Vec<RemoteAppWindowDescriptor>, video: &mut video::Video) {
        self.detached_windows
            .retain(|id| list.iter().any(|item| item.window_id == *id));
        list.retain(|item| !self.detached_windows.contains(&item.window_id));
        for state in self.windows.values() {
            if let Some(ticket) = state.ticket
                && !list.iter().any(|item| item.window_id == ticket.window_id)
            {
                video.unbind(ticket.window_id);
            }
        }
        for item in &list {
            if let Some(shell) = self.router.shell_for_window(item.window_id)
                && let Some(state) = self.windows.get_mut(&shell)
                && !(item.state == RemoteAppWindowState::Streaming
                    && state.snapshot.generation == item.generation
                    && policy::paused_slot_is_stale(state.paused_slot, item.stream_slot))
                && state.ticket.is_some_and(|ticket| {
                    ticket.window_id != item.window_id
                        || ticket.generation != item.generation
                        || ticket.stream_slot != item.stream_slot
                })
            {
                video.unbind(item.window_id);
                state.frames = None;
                state.ticket = None;
            }
        }
        let (created, removed) = self.router.reconcile(&list);
        for shell in removed {
            self.windows.remove(&shell);
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::Standalone(Box::new(
                    StandaloneCommand::Close { shell_id: shell },
                )));
        }
        for shell in created {
            let Some(item) = list
                .iter()
                .find(|item| self.router.shell_for_window(item.window_id) == Some(shell))
            else {
                continue;
            };
            let Some((template, icon_png)) = self
                .windows
                .values()
                .find(|state| state.app.app_id.as_deref() == Some(&item.app_id))
                .map(|state| (state.app.clone(), state.snapshot.icon_png.clone()))
            else {
                self.router.remove(shell);
                continue;
            };
            let snapshot = Snapshot {
                app_name: template.name.clone(),
                device_name: self.runtime.resolve_device_display_name(self.device),
                clipboard_enabled: self.profile.clipboard_sync,
                icon_png,
                ..Default::default()
            };
            self.windows.insert(
                shell,
                WindowState {
                    app: template,
                    snapshot,
                    frames: None,
                    ticket: None,
                    paused_slot: None,
                    request: None,
                    candidates: Vec::new(),
                    bridge: Bridge::new(shell, None, self.sender.clone()),
                },
            );
        }
        for item in list {
            let Some(shell) = self.router.shell_for_window(item.window_id) else {
                continue;
            };
            let Some(state) = self.windows.get_mut(&shell) else {
                continue;
            };
            if item.state == RemoteAppWindowState::Streaming
                && state.snapshot.generation == item.generation
                && policy::paused_slot_is_stale(state.paused_slot, item.stream_slot)
            {
                continue;
            }
            state.snapshot.window_id = item.window_id;
            state.snapshot.generation = item.generation;
            state.snapshot.stream_slot = item.stream_slot;
            state.snapshot.window_title = item.title;
            state.snapshot.remote_width = item.width;
            state.snapshot.remote_height = item.height;
            state.snapshot.dpi_scale_percent = item.dpi_scale_percent;
            state.snapshot.status = match item.state {
                RemoteAppWindowState::Streaming if state.ticket.is_some() => Status::Streaming,
                RemoteAppWindowState::Streaming => Status::Launching {
                    app_name: state.app.name.clone(),
                    can_cancel: false,
                },
                RemoteAppWindowState::PausedMinimized => Status::Paused {
                    reason: nndesk_ui::AppWindowPauseReason::Minimized,
                    can_restore: true,
                },
                RemoteAppWindowState::PausedBudget => Status::Paused {
                    reason: nndesk_ui::AppWindowPauseReason::BudgetSuspended,
                    can_restore: true,
                },
                RemoteAppWindowState::PausedBlocked => Status::Paused {
                    reason: nndesk_ui::AppWindowPauseReason::CaptureError,
                    can_restore: true,
                },
                RemoteAppWindowState::Closed => Status::RemoteClosed {
                    app_name: state.app.name.clone(),
                },
            };
            if item.state != RemoteAppWindowState::Streaming {
                video.unbind(item.window_id);
                self.router.unbind(item.window_id);
                state.frames = None;
                state.ticket = Some(Ticket {
                    connection_generation: self.generation,
                    window_id: item.window_id,
                    generation: item.generation,
                    stream_slot: None,
                });
            }
            self.publish(shell);
        }
    }

    /// 仅在目录和绑定消息完全一致时创建解码器；任何旧回调都不能恢复输入。
    async fn bound(
        &mut self,
        binding: Binding,
        dimensions: (u32, u32, u16),
        video: &mut video::Video,
    ) {
        let Binding {
            window_id: id,
            stream_slot: slot,
            generation,
            ..
        } = binding;
        let (width, height, dpi) = dimensions;
        if self
            .router
            .shell_for_window(id)
            .and_then(|shell| self.windows.get(&shell))
            .is_some_and(|state| policy::paused_slot_is_stale(state.paused_slot, Some(slot)))
        {
            return;
        }
        let Some(shell) = self.router.bind(binding) else {
            return;
        };
        if self.router.frame_binding(self.generation, slot) != Some((shell, binding)) {
            return;
        }
        match video.bind(id, slot, generation, width, height).await {
            Ok(frames) => {
                if let Some(state) = self.windows.get_mut(&shell) {
                    state.frames = Some(frames);
                    state.paused_slot = None;
                    state.ticket = Some(Ticket {
                        connection_generation: self.generation,
                        window_id: id,
                        generation,
                        stream_slot: Some(slot),
                    });
                    state.snapshot.remote_width = width;
                    state.snapshot.remote_height = height;
                    state.snapshot.dpi_scale_percent = dpi;
                    state.snapshot.status = Status::Streaming;
                }
            }
            Err(error) => {
                self.router.unbind(id);
                if let Some(state) = self.windows.get_mut(&shell) {
                    state.snapshot.status = Status::Failed {
                        message: error.to_string(),
                    };
                }
            }
        }
        self.publish(shell);
    }
    /// 能力通告可能晚于协商；按协议上限分批并去重，避免重复请求放大。
    async fn request_icons(
        &mut self,
        transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    ) -> Result<(), nndesk_application::AppError> {
        if !self.supports_icons {
            return Ok(());
        }
        let mut paths = Vec::new();
        for state in self.windows.values() {
            let path = state.app.executable_path.clone();
            if !path.is_empty() && self.requested_icons.insert(path.clone()) {
                paths.push(path);
            }
        }
        for batch in paths.chunks(nndesk_protocol::MAX_APP_ICONS) {
            send_control(
                transport,
                &ControlMessage::GetAppIcons {
                    paths: batch.to_vec(),
                },
            )
            .await?;
        }
        Ok(())
    }
}
