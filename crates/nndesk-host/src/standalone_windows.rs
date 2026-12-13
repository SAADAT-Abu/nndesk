//! 每条连接的单写者，所有命令和异步回调都经过当前目录复核。
//! @author kongweiguang

use super::*;
use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowKind as Kind, WindowCaptureTarget,
    WindowDiscoveryPort,
    host::standalone_app::{LaunchBook, LaunchPermit, WindowSession},
};
use nndesk_infrastructure::platform::{
    DesktopKind, query_host_session_snapshot, win_window_discovery::WinWindowDiscoveryAdapter,
};
use nndesk_media::{
    input::win_window_input::{InputTarget, WindowInputEngine, acquire_window_input, activate},
    pipeline::win_window_host::{WindowMediaRunner, WindowMediaSpec, WindowMediaStatus as Status},
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowCommand as Command,
};
use nndesk_transport::AbrController;
use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};

#[path = "standalone_discovery.rs"]
mod discovery;
use discovery::Discovery;
#[path = "standalone_streams.rs"]
mod streams;
#[path = "standalone_viewport.rs"]
mod viewport;

/// 锁屏优先于普通失焦，服务隔离桌面不提供窗口权限。
pub(super) fn desktop() -> Result<(), Pause> {
    let snapshot = query_host_session_snapshot();
    if snapshot.session_locked {
        Err(Pause::Locked)
    } else if snapshot.desktop != DesktopKind::InteractiveDefault {
        Err(Pause::UacOrSecureDesktop)
    } else {
        Ok(())
    }
}

enum Event {
    Ready(
        u64,
        String,
        Option<u64>,
        Vec<String>,
        bool,
        Option<(String, String, String)>,
    ),
    Failed(u64, String),
    Media(u64, u16, u64, Status),
    Idr(u16),
}

struct Session {
    start: Start,
    owner: (String, u64),
    discovery: Discovery,
    book: LaunchBook,
    resolving: BTreeMap<u64, u64>,
    launches: BTreeMap<u64, Arc<LaunchPermit>>,
    session: WindowSession,
    input: Option<std::sync::RwLockWriteGuard<'static, WindowInputEngine>>,
    runners: BTreeMap<u16, WindowMediaRunner>,
    events: mpsc::Sender<Event>,
    abr: AbrController,
    since: Instant,
    retry: BTreeMap<u64, Instant>,
    detached_restores: viewport::DetachedRestores,
    viewport: Option<viewport::ViewportQueue>,
    viewport_intents: viewport::PendingIntents,
    cpu: HashSet<u64>,
    attached: bool,
    clean: Arc<AtomicBool>,
    flush: bool,
}

/// 共享事件钩子并定时校准，清理回执与改窗权限都只在本次连接内有效。
pub(super) fn run(start: Start, receiver: mpsc::Receiver<Message>, clean: Arc<AtomicBool>) {
    let input = match acquire_window_input() {
        Ok(input) => input,
        Err(error) => {
            tracing::error!(%error, "窗口输入交接失败");
            start.cancel.cancel();
            (start.withdraw)();
            return;
        }
    };
    let (events, incoming) = mpsc::channel();
    let requests = events.clone();
    start.peer.set_on_display_idr_needed(Arc::new(move |slot| {
        let _ = requests.send(Event::Idr(slot));
    }));
    let owner = (
        format!(
            "{}:{}",
            start.record.peer_endpoint, start.record.logical_session_id
        ),
        start.record.session_generation,
    );
    let abr = AbrController::new(start.abr.clone());
    start
        .peer
        .set_video_target_bitrate_kbps(start.config.bitrate_kbps);
    let mut state = Session {
        start,
        owner,
        discovery: Discovery::default(),
        book: LaunchBook::default(),
        resolving: BTreeMap::new(),
        launches: BTreeMap::new(),
        session: WindowSession::default(),
        input: Some(input),
        runners: BTreeMap::new(),
        events,
        abr,
        since: Instant::now(),
        retry: BTreeMap::new(),
        detached_restores: viewport::DetachedRestores::default(),
        viewport: None,
        viewport_intents: viewport::PendingIntents::default(),
        cpu: HashSet::new(),
        attached: false,
        clean,
        flush: false,
    };
    state.ensure_viewport();
    let mut hook = WinWindowDiscoveryAdapter::default()
        .subscribe()
        .map_err(|error| tracing::warn!(%error,"窗口订阅失败，定时校准"))
        .ok();
    let mut next_scan = Instant::now();
    let mut next_abr = Instant::now() + Duration::from_millis(250);
    while !state.start.cancel.is_cancelled() {
        let mut refresh = Instant::now() >= next_scan;
        if let Some(source) = &hook {
            match source.recv_timeout(0) {
                Ok(event) => refresh |= event.is_some(),
                Err(error) => {
                    tracing::warn!(%error,"窗口订阅中断");
                    hook = None;
                }
            }
        }
        if let Some((id, slot, generation)) = state.input.as_ref().unwrap().held_target() {
            let target = state
                .session
                .bound(id, slot, generation)
                .and_then(|_| state.discovery.input(id, &state.start.cancel));
            if let Err(reason) = state.input.as_mut().unwrap().inspect(target.as_ref()) {
                state.notice(id, generation, reason);
            }
        }
        for event in incoming.try_iter().take(32) {
            refresh |= state.event(event);
        }
        if refresh {
            state.scan();
            next_scan = Instant::now() + Duration::from_millis(250);
        }
        if Instant::now() >= next_abr {
            state.budget();
            next_abr = Instant::now() + Duration::from_millis(250);
        }
        if state.flush {
            state.flush = false;
            for message in receiver.try_iter().take(256) {
                if state.start.cancel.is_cancelled() {
                    break;
                }
                if !matches!(message, Message::AppWindowInput { .. }) {
                    state.command(message);
                }
            }
        }
        match receiver.recv_timeout(Duration::from_millis(12)) {
            Ok(message) if !state.start.cancel.is_cancelled() => {
                let input = matches!(message, Message::AppWindowInput { .. });
                state.command(message);
                if input
                    && let Some(source) = &hook
                    && let Err(error) = source.request_rescan()
                {
                    tracing::warn!(%error,"请求窗口校准失败");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break,
        }
    }
    state.start.cancel.cancel();
    state.session = WindowSession::default();
    if let Some(mut input) = state.input.take()
        && let Err(error) = input.release_all_modifiers()
    {
        tracing::error!(%error,"窗口持键释放失败");
    }
    (state.start.withdraw)();
    state.sync();
    if let Some(mut source) = hook
        && let Err(error) = source.shutdown()
    {
        tracing::error!(%error,"关闭窗口订阅失败");
    }
    if let Some(viewport) = &mut state.viewport {
        viewport.finish(state.clean.load(Ordering::Acquire));
    }
}

impl Session {
    /// 目录与换代通知必须有序可靠；拥塞时失败关闭，不能保留不可见的输入授权。
    fn emit(&self, message: Message) {
        if !self.start.peer.try_enqueue_control(message) {
            self.start.cancel.cancel();
        }
    }

    /// 失焦后清除积压输入而不吞掉窗口管理命令。
    fn notice(&mut self, window_id: u64, generation: u64, reason: Pause) {
        self.flush = true;
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 系统目录和启动在独立任务执行；取消只撤销等待，不操作远程进程。
    fn command(&mut self, message: Message) {
        if self.start.cancel.is_cancelled() {
            return;
        }
        match message {
            Message::AppLaunchOrAttach {
                request_id,
                app_id,
                executable_path,
                args,
                target_window_id,
            } => {
                self.resolve(
                    request_id,
                    app_id,
                    executable_path,
                    args,
                    target_window_id,
                    false,
                );
            }
            Message::AppReattach {
                request_id,
                app_id,
                executable_path,
            } => {
                self.resolve(request_id, app_id, executable_path, Vec::new(), None, true);
            }
            Message::AppCancelLaunch { request_id } => {
                let unstarted = self
                    .launches
                    .remove(&request_id)
                    .is_some_and(|permit| permit.cancel());
                let reply = if self.resolving.remove(&request_id).is_some() {
                    Some(self.book.fail(request_id, Launch::Cancelled))
                } else if unstarted {
                    self.book.cancel_unstarted(request_id)
                } else {
                    self.book.cancel(request_id)
                };
                if let Some(reply) = reply {
                    self.emit(reply);
                }
            }
            Message::AppWindowInput {
                window_id,
                stream_slot,
                generation,
                event,
            } => {
                if self
                    .session
                    .bound(window_id, stream_slot, generation)
                    .is_some()
                    && let Some(target) = self.discovery.input(window_id, &self.start.cancel)
                    && let Err(reason) = self.input.as_mut().unwrap().inject(
                        &self.session,
                        target,
                        stream_slot,
                        generation,
                        event,
                    )
                {
                    self.notice(window_id, generation, reason);
                }
            }
            Message::AppWindowCommand {
                window_id,
                generation,
                command,
            } => self.window(window_id, generation, command),
            Message::RequestIdr { display_id, .. } => {
                self.event(Event::Idr(display_id));
            }
            Message::UpdateProfile(profile) => self.abr.reconfigure_from_profile(&profile),
            _ => {}
        }
    }

    /// 两种请求共用目录校验，重连的仅附着标志贯穿异步回调，不能产生启动副作用。
    fn resolve(
        &mut self,
        request_id: u64,
        app_id: String,
        executable_path: String,
        args: Vec<String>,
        target_window_id: Option<u64>,
        reattach: bool,
    ) {
        if self.book.known(request_id) || self.resolving.contains_key(&request_id) {
            return;
        }
        if self.resolving.len() >= 8 || self.discovery.apps.len() >= 32 || desktop().is_err() {
            let reply = self.book.fail(request_id, Launch::Rejected);
            self.emit(reply);
            return;
        }
        self.resolving
            .insert(request_id, self.since.elapsed().as_millis() as u64);
        let system = self.start.system.clone();
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || {
            let result = discovery::resolve(&app_id, &executable_path, system.as_ref());
            let _ = events.send(Event::Ready(
                request_id,
                app_id,
                target_window_id,
                args,
                reattach,
                result,
            ));
        });
    }

    /// 异步回调必须复核原请求或绑定，旧代次的失败不能暂停已恢复的窗口。
    fn event(&mut self, event: Event) -> bool {
        match event {
            Event::Ready(id, app, target, args, reattach, result) => {
                let Some(started) = self.resolving.remove(&id) else {
                    return false;
                };
                if self.since.elapsed().as_millis() as u64
                    >= started + nndesk_application::host::standalone_app::LAUNCH_TIMEOUT_MS
                {
                    let reply = self.book.fail(id, Launch::Failed);
                    self.emit(reply);
                    return false;
                }
                let Some((name, path, image)) = result else {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return false;
                };
                if discovery::duplicate_image(&self.discovery.apps, &app, &image) {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return false;
                }
                self.discovery.apps.insert(app.clone(), image);
                self.discovery.scan();
                let decision = discovery::launch_discovery_decision(
                    self.discovery.running(&app, reattach),
                    self.discovery.discovery_failed(&app),
                    reattach,
                );
                if decision == discovery::LaunchDiscoveryDecision::Reject {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return false;
                }
                if reattach {
                    self.book.begin_reattach(id, &app, started);
                    return true;
                }
                if self.book.begin(
                    id,
                    &app,
                    target,
                    decision == discovery::LaunchDiscoveryDecision::Attach,
                    started,
                ) {
                    let system = self.start.system.clone();
                    let events = self.events.clone();
                    let cancel = self.start.cancel.clone();
                    let permit = Arc::new(LaunchPermit::default());
                    self.launches.insert(id, permit.clone());
                    tokio::task::spawn_blocking(move || {
                        if !cancel.is_cancelled()
                            && permit.claim()
                            && (desktop().is_err()
                                || system.launch_remote_app(&name, &path, &args).is_err())
                        {
                            let _ = events.send(Event::Failed(id, app));
                        }
                    });
                }
            }
            Event::Failed(id, app) => {
                self.launches.remove(&id);
                if let Some(reply) = self.book.launch_failed(id) {
                    self.emit(reply);
                } else {
                    self.book.forget_failed_app(&app);
                }
            }
            Event::Idr(slot) => {
                if let Some(runner) = self.runners.get(&slot) {
                    runner.request_idr();
                }
                return false;
            }
            Event::Media(id, slot, generation, status) => {
                if self.session.bound(id, slot, generation).is_none() {
                    return false;
                }
                let reason = match status {
                    Status::Minimized => Pause::Minimized,
                    Status::Denied => desktop().err().unwrap_or(Pause::UacOrSecureDesktop),
                    Status::Resized(width, height) => {
                        self.session.surface_changed(id, width, height);
                        return true;
                    }
                    Status::Failed => {
                        self.cpu.insert(id);
                        Pause::CaptureError
                    }
                    Status::Closed => Pause::CaptureError,
                };
                self.session.pause(id, reason);
                self.retry
                    .insert(id, Instant::now() + Duration::from_secs(1));
            }
        }
        true
    }

    /// 摘除先撤销本窗的用户命令，再独立安排清理；没有视口控制器时不积压无法执行的请求。
    fn window(&mut self, id: u64, generation: u64, command: Command) {
        if command == Command::Detach {
            let Some(token) = self
                .session
                .current_target(id)
                .map(|window| window.token.clone())
            else {
                return;
            };
            if let Some(viewport) = &mut self.viewport {
                viewport.revoke(id);
            }
            self.session.detach(id);
            if self.start.viewport.is_some() {
                self.detached_restores.defer(token);
            }
            self.publish();
            if self.session.catalog().next().is_none()
                && self.resolving.is_empty()
                && !self.book.has_waiters()
            {
                self.clean.store(true, Ordering::Release);
                self.start.cancel.cancel();
            }
            return;
        }
        let Some(window) = self.session.target(id, generation) else {
            return;
        };
        let Some((_, adapter)) = self.discovery.windows.get(&id) else {
            return;
        };
        if !adapter.validate(&window.token) {
            return;
        }
        if command == Command::RequestIdr {
            if let Some(slot) = self
                .session
                .catalog()
                .find(|item| item.window_id == id)
                .and_then(|item| item.stream_slot)
                && let Some(runner) = self.runners.get(&slot)
            {
                runner.request_idr();
            }
            return;
        }
        if desktop().is_err() {
            return;
        }
        if matches!(command, Command::Focus | Command::Restore) {
            activate(&window.token, command == Command::Restore);
            self.session.focus(id);
            self.scan();
            if self
                .session
                .catalog()
                .any(|item| item.window_id == id && item.focused && item.stream_slot.is_some())
            {
                self.emit(Message::AppWindowCatalogUpdate {
                    windows: self.session.catalog().cloned().collect(),
                });
            }
            return;
        }
        if self.start.viewport.is_none() {
            return;
        }
        let kind = match command {
            Command::Resize {
                width,
                height,
                commit: true,
            } if width > 0 && height > 0 => viewport::IntentKind::Resize(width, height),
            Command::RestoreOriginalBounds => viewport::IntentKind::Restore,
            _ => return,
        };
        if !self.viewport_intents.push(viewport::Intent {
            id,
            generation,
            token: window.token.clone(),
            kind,
        }) {
            self.start.cancel.cancel();
            return;
        }
        self.scan();
    }

    /// 忙碌的旧工作者释放后重试，不在会话泵等待账本锁。
    fn ensure_viewport(&mut self) {
        if self.viewport.is_some() || self.start.cancel.is_cancelled() {
            return;
        }
        if let Some(viewport) = &self.start.viewport {
            match viewport::ViewportQueue::start(
                viewport.clone(),
                self.owner.clone(),
                self.start.cancel.clone(),
            ) {
                Ok(queue) => self.viewport = queue,
                Err(error) => {
                    tracing::error!(%error, "启动窗口账本工作者失败");
                    self.start.cancel.cancel();
                }
            }
        }
    }

    /// 先按最新目录淘汰失效意图，再排旧清理和新命令，锁屏或租约繁忙也不保留旧代次。
    fn restore_detached(&mut self) {
        self.viewport_intents.reconcile(&self.session);
        self.ensure_viewport();
        let Some(viewport) = &mut self.viewport else {
            return;
        };
        for (token, settled) in viewport.take_results() {
            self.detached_restores.complete(token, settled);
        }
        if desktop().is_err() {
            return;
        }
        self.detached_restores
            .dispatch(|token| viewport.restore_detached(token));
        while let Some(intent) = self.viewport_intents.pop() {
            if !self
                .discovery
                .windows
                .get(&intent.id)
                .is_some_and(|(_, adapter)| adapter.validate(&intent.token))
            {
                continue;
            }
            self.detached_restores.supersede(&intent.token);
            if !viewport.command(intent) {
                break;
            }
        }
    }

    /// 先刷新发现结果再通过发布流程提交改窗，避免租约恢复时沿用上一轮目录。
    fn scan(&mut self) {
        self.discovery.scan();
        let now = self.since.elapsed().as_millis() as u64;
        for (id, _) in self
            .resolving
            .extract_if(.., |_, started| {
                now >= *started + nndesk_application::host::standalone_app::LAUNCH_TIMEOUT_MS
            })
            .collect::<Vec<_>>()
        {
            let reply = self.book.fail(id, Launch::Failed);
            self.emit(reply);
        }
        for app in self.discovery.apps.keys().cloned().collect::<Vec<_>>() {
            let windows = self
                .discovery
                .windows
                .values()
                .filter(|(window, _)| window.app_id == app)
                .map(|(window, _)| window.clone())
                .collect::<Vec<_>>();
            for reply in self.book.poll(&app, &windows, now) {
                if let Message::AppLaunchResult { request_id, .. } = &reply
                    && let Some(permit) = self.launches.remove(request_id)
                {
                    permit.cancel();
                }
                if let Message::AppLaunchResult {
                    request_id,
                    status: Launch::Attached | Launch::StartedAndAttached,
                    windows,
                    ..
                } = &reply
                {
                    let id = windows[0].window_id;
                    if self.book.take_reattach_attachment(*request_id) {
                        self.discovery.attach_window_tree(id);
                    } else {
                        self.discovery.attach(id);
                    }
                    self.session.attach(id);
                    self.attached = true;
                }
                self.emit(reply);
            }
        }
        if desktop().is_ok() {
            self.retry.retain(|id, when| {
                if *when <= Instant::now() {
                    self.session.retry(*id);
                    false
                } else {
                    true
                }
            });
        }
        self.publish();
        if self.attached
            && self.session.catalog().next().is_none()
            && self.resolving.is_empty()
            && !self.book.has_waiters()
        {
            self.clean.store(true, Ordering::Release);
            self.start.cancel.cancel();
        }
    }

    /// 目录校准后立即撤销关闭或换代的权限，待提交命令与工作者共用同一轮目录。
    fn publish(&mut self) {
        let windows = self.discovery.selected.iter().filter_map(|id| {
            self.discovery
                .windows
                .get(id)
                .map(|(window, _)| window.clone())
        });
        let changes = self.session.reconcile(windows);
        if let Some(viewport) = &mut self.viewport {
            viewport.reconcile(&self.session);
        }
        if let Some((id, slot, generation)) = self.input.as_ref().unwrap().held_target()
            && self.session.bound(id, slot, generation).is_none()
            && let Err(error) = self.input.as_mut().unwrap().release_all_modifiers()
        {
            tracing::error!(%error,"旧代次持键释放失败");
        }
        for message in changes {
            self.emit(message);
        }
        if self.session.exhausted() {
            self.start.cancel.cancel();
        }
        if !self.start.cancel.is_cancelled() {
            self.restore_detached();
        }
        self.sync();
    }
}
