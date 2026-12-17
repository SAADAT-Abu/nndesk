//! 每条连接的单写者，所有命令和异步回调都经过当前目录复核。
//! @author kongweiguang

use super::*;
use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowKind as Kind, WindowCaptureTarget,
    WindowDiscoveryPort, WindowInstanceToken,
    host::standalone_app::{LaunchBook, LaunchPermit, ReattachContinuity, WindowSession},
};
use nndesk_infrastructure::platform::{
    DesktopKind, query_host_session_snapshot, win_window_discovery::WinWindowDiscoveryAdapter,
};
use nndesk_media::{
    input::win_window_input::{
        InputOwner, InputTarget, WindowInputOutcome, WindowInputRebind, held_window_input,
        inject_window_input, inspect_window_input, rebind_window_input, release_window_input,
    },
    pipeline::win_window_host::{
        MAX_WINDOW_MEDIA_RETRIES, WindowMediaRunner, WindowMediaSpec, WindowMediaStatus as Status,
        window_media_retry_allowed,
    },
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowCommand as Command,
    RemoteAppWindowState as CatalogState,
};
use nndesk_transport::AbrController;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// 目录变空后仍需持续确认的额外宽限，避免首次瞬时遗漏立即拆链。
const SESSION_CLOSE_CONFIRM_GRACE: Duration = Duration::from_millis(750);
/// 待发送控制消息硬上限；目录与同窗暂停通告可合并，只有持续不可写才会触及上限。
const PENDING_CONTROL_LIMIT: usize = 512;

#[path = "standalone_activation.rs"]
mod activation;
#[cfg(test)]
#[path = "../tests/suites/standalone_control_queue.rs"]
mod control_queue_tests;

/// 最近窗口连续性记忆条数，按已验证对端+逻辑会话+应用隔离。
const RESUME_MEMORY_LIMIT: usize = 256;

static RESUME_MEMORY: OnceLock<Mutex<VecDeque<(String, WindowInstanceToken)>>> = OnceLock::new();

/// 连续性键必须包含已验证对端身份与逻辑会话，禁止仅凭设备名或同应用跨对端续接。
fn resume_key(record: &HostSessionRecord, app: &str) -> String {
    format!(
        "{}:{}:{app}",
        record.peer_endpoint, record.logical_session_id
    )
}

/// 记住已验证附着的窗口令牌：同一应用可能同时控制多个顶层窗口，全部留存才能在一扇关闭后
/// 继续保留其余幸存窗口，而不是退回选窗。
fn remember_resume_window(record: &HostSessionRecord, app: &str, token: WindowInstanceToken) {
    let memory = RESUME_MEMORY.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = resume_key(record, app);
    let mut entries = memory.lock().unwrap_or_else(|error| error.into_inner());
    entries.retain(|(existing, remembered)| existing != &key || !remembered.matches(&token));
    entries.push_back((key, token));
    while entries.len() > RESUME_MEMORY_LIMIT {
        entries.pop_front();
    }
}

/// 返回该应用全部记忆令牌（最近附着优先），供重连时恢复所有仍幸存且已验证的窗口。
fn lookup_resume_windows(record: &HostSessionRecord, app: &str) -> Vec<WindowInstanceToken> {
    let memory = RESUME_MEMORY.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = resume_key(record, app);
    memory
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .rev()
        .filter(|(existing, _)| existing == &key)
        .map(|(_, token)| token.clone())
        .collect()
}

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

/// 交互桌面上的普通捕获拒绝归为 CaptureError；仅桌面本身锁定或安全桌面才保留对应硬原因。
fn media_denied_pause(desktop: Result<(), Pause>) -> Pause {
    match desktop {
        Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => reason,
        _ => Pause::CaptureError,
    }
}

/// 同窗几何/DPI 换代或槽位重绑时的持键处理决策，安全/暂停/关闭路径一律释放。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldBindingAction {
    Keep,
    Rebind {
        stream_slot: u16,
        generation: u64,
        handle: u64,
    },
    Release,
}

/// 按最新目录判断持键绑定：同窗流换代可改绑，关闭、暂停、丢槽或令牌失效必须释放。
fn held_binding_action(
    session: &WindowSession,
    held: (u64, u16, u64),
    current: Option<(&Window, bool)>,
) -> HeldBindingAction {
    let (id, old_slot, old_generation) = held;
    let Some((window, valid)) = current else {
        return HeldBindingAction::Release;
    };
    if !valid {
        return HeldBindingAction::Release;
    }
    if session.bound(id, old_slot, old_generation).is_some() {
        return HeldBindingAction::Keep;
    }
    let Some(item) = session.catalog().find(|item| item.window_id == id) else {
        return HeldBindingAction::Release;
    };
    if item.state != CatalogState::Streaming {
        return HeldBindingAction::Release;
    }
    let Some(stream_slot) = item.stream_slot else {
        return HeldBindingAction::Release;
    };
    if stream_slot == old_slot && item.generation == old_generation {
        return HeldBindingAction::Release;
    }
    HeldBindingAction::Rebind {
        stream_slot,
        generation: item.generation,
        handle: window.token.handle.0,
    }
}

/// 硬暂停原因不可被同代次软提示覆盖，且跨代次通告保持原生命周期顺序。
fn pause_is_hard(reason: Pause) -> bool {
    !matches!(reason, Pause::Occluded | Pause::FocusLost)
}

/// 预算暂停或旧版恢复在激活前需要立即校准目录，让新流槽与新代次先落地。
fn activation_needs_scan(session: &WindowSession, window: &Window, legacy_rebind: bool) -> bool {
    legacy_rebind
        || (!window.minimized
            && session
                .catalog()
                .find(|item| item.window_id == window.window_id)
                .is_some_and(|item| item.stream_slot.is_none()))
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
    runners: BTreeMap<u16, WindowMediaRunner>,
    events: mpsc::Sender<Event>,
    abr: AbrController,
    since: Instant,
    retry: BTreeMap<u64, Instant>,
    detached_restores: viewport::DetachedRestores,
    viewport: Option<viewport::ViewportQueue>,
    viewport_intents: viewport::PendingIntents,
    cpu: HashSet<u64>,
    retry_attempts: BTreeMap<u64, u8>,
    attached: bool,
    empty_since: Option<Instant>,
    pending_control: VecDeque<Message>,
    clean: Arc<AtomicBool>,
    invalidate_input: Option<(u64, u16, u64)>,
    rescan: bool,
    activation: activation::ActivationController,
    peer_supports_live_preview: bool,
    legacy_recovery: HashSet<(u64, u64)>,
}

/// 待发控制队列合并：只替换可覆盖状态，且必须原位保留它们的先后位置。
///
/// 根因：早期实现先 `retain` 掉旧 `AppWindowCatalogUpdate` 再 `push_back` 新目录，于是
/// “队满 + 目录变更”后队列变成 `Bound → Catalog`；查看端 `Router::bind()` 因目录缺失拒绝绑定，
/// 随后宿主又复用同一代次不再重传，窗口就永久黑屏。这里改为原位替换，目录始终在绑定之前。
fn coalesce_pending_control(queue: &mut VecDeque<Message>, message: Message) {
    match &message {
        Message::AppWindowCatalogUpdate { .. } => {
            if let Some(slot) = queue
                .iter_mut()
                .find(|pending| matches!(pending, Message::AppWindowCatalogUpdate { .. }))
            {
                *slot = message;
                return;
            }
        }
        Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        } => {
            if let Some(slot) = queue.iter_mut().find(|pending| {
                matches!(
                    pending,
                    Message::AppWindowPauseNotice {
                        window_id: existing,
                        generation: existing_generation,
                        ..
                    } if existing == window_id && existing_generation == generation
                )
            }) {
                if let Message::AppWindowPauseNotice {
                    reason: existing_reason,
                    ..
                } = slot
                    && pause_is_hard(*existing_reason)
                    && !pause_is_hard(*reason)
                {
                    return;
                }
                *slot = message;
                return;
            }
        }
        _ => {}
    }
    queue.push_back(message);
}

/// 共享事件钩子并定时校准，清理回执与改窗权限都只在本次连接内有效。
pub(super) fn run(
    start: Start,
    receiver: mpsc::Receiver<Message>,
    clean: Arc<AtomicBool>,
    input: InputPumpState,
) {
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
    let peer_capabilities = start
        .orchestrator
        .peer_capabilities_ext(start.record.session_id);
    let peer_supports_live_preview =
        crate::host_net_diag::peer_supports_live_preview(peer_capabilities.as_ref());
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
        runners: BTreeMap::new(),
        events,
        abr,
        since: Instant::now(),
        retry: BTreeMap::new(),
        detached_restores: viewport::DetachedRestores::default(),
        viewport: None,
        viewport_intents: viewport::PendingIntents::default(),
        cpu: HashSet::new(),
        retry_attempts: BTreeMap::new(),
        attached: false,
        empty_since: None,
        pending_control: VecDeque::new(),
        clean,
        invalidate_input: None,
        rescan: false,
        activation: activation::ActivationController::default(),
        peer_supports_live_preview,
        legacy_recovery: HashSet::new(),
    };
    state.ensure_viewport();
    let mut hook = WinWindowDiscoveryAdapter::default()
        .subscribe()
        .map_err(|error| tracing::warn!(%error,"窗口订阅失败，定时校准"))
        .ok();
    let mut next_scan = Instant::now();
    let mut next_abr = Instant::now() + Duration::from_millis(250);
    while !state.start.cancel.is_cancelled() {
        state.reconcile_held_input();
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
        if let Some((id, slot, generation)) = held_window_input(state.start.record.session_id) {
            let target = state
                .session
                .bound(id, slot, generation)
                .and_then(|_| state.discovery.input(id, &state.start.cancel));
            let outcome = inspect_window_input(state.start.record.session_id, target.as_ref());
            state.apply_input_outcome(id, slot, generation, outcome);
        }
        state.flush_control();
        for event in incoming.try_iter().take(32) {
            refresh |= state.event(event);
        }
        state.poll_activation();
        if state.rescan {
            state.rescan = false;
            refresh = true;
            if let Some(source) = &hook
                && let Err(error) = source.request_rescan()
            {
                tracing::warn!(%error, "请求窗口校准失败");
            }
        }
        if refresh {
            state.scan();
            next_scan = Instant::now() + Duration::from_millis(250);
        }
        if Instant::now() >= next_abr {
            state.budget();
            next_abr = Instant::now() + Duration::from_millis(250);
        }
        state.flush_control();
        if let Some(binding) = state.invalidate_input.take() {
            input.remove_pointers_binding(binding.0, binding.1, binding.2);
            for message in receiver.try_iter().take(256) {
                if state.start.cancel.is_cancelled() {
                    break;
                }
                if nndesk_application::host::standalone_app::input_matches_binding(
                    &message, binding.0, binding.1, binding.2,
                ) {
                    continue;
                }
                state.command(message);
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
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for message in input.take_pointers() {
                    if !state.start.cancel.is_cancelled() {
                        state.command(message);
                    }
                }
            }
            _ => break,
        }
    }
    state.cancel_session("SessionLoopEnded", None, "run_loop_exit");
    state.session = WindowSession::default();
    release_window_input(state.start.record.session_id);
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

/// 确认激活后的目录补发判定：校准已发布时不得重复发送目录更新。
fn activation_catalog_fallback(published: bool, cancelled: bool) -> bool {
    !published && !cancelled
}

impl Session {
    /// 统一撤销入口记录结构化原因，诊断可区分瞬时缺失、队列耗尽与远端撤权。
    fn cancel_session(&self, reason: &str, window_id: Option<u64>, observation: &str) {
        if reason == "SessionLoopEnded" {
            tracing::info!(
                logical_session_id = %self.start.record.logical_session_id,
                connection_generation = self.start.record.session_generation,
                session_id = %self.start.record.session_id,
                window_id = ?window_id,
                cancellation_reason = reason,
                discovery_observation = observation,
                queue_depth = self.pending_control.len(),
                "单应用会话结束"
            );
        } else {
            tracing::warn!(
                logical_session_id = %self.start.record.logical_session_id,
                connection_generation = self.start.record.session_generation,
                session_id = %self.start.record.session_id,
                window_id = ?window_id,
                cancellation_reason = reason,
                discovery_observation = observation,
                queue_depth = self.pending_control.len(),
                "取消单应用会话"
            );
        }
        self.start.cancel.cancel();
    }

    /// 目录与换代通知必须有序可靠；瞬时拥塞进入有界待发队列并合并可覆盖状态，不立即拆链。
    fn emit(&mut self, message: Message) {
        if self.start.cancel.is_cancelled() {
            return;
        }
        if self.pending_control.is_empty() && self.start.peer.try_enqueue_control(message.clone()) {
            return;
        }
        coalesce_pending_control(&mut self.pending_control, message);
        if self.pending_control.len() > PENDING_CONTROL_LIMIT {
            self.cancel_session("ControlQueueFull", None, "pending_control_overflow");
        }
    }

    /// 逐帧尝试冲刷待发控制队列；只有持续不可写触及硬上限才撤销会话。
    fn flush_control(&mut self) {
        while let Some(front) = self.pending_control.front() {
            if self.start.peer.try_enqueue_control(front.clone()) {
                self.pending_control.pop_front();
            } else {
                break;
            }
        }
    }

    /// 软暂停只失效当前绑定的排队输入并保留流；旧版观看端标记为需显式重建绑定。
    fn notice_soft_binding(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        reason: Pause,
    ) {
        self.invalidate_input = Some((window_id, stream_slot, generation));
        if !self.peer_supports_live_preview {
            self.legacy_recovery.insert((window_id, generation));
        }
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 目录侧软提示按当前槽位失效排队输入。
    fn notice_soft(&mut self, window_id: u64, generation: u64, reason: Pause) {
        let slot = self
            .session
            .catalog()
            .find(|item| item.window_id == window_id)
            .and_then(|item| item.stream_slot);
        if let Some(slot) = slot {
            self.notice_soft_binding(window_id, slot, generation, reason);
        } else {
            if !self.peer_supports_live_preview {
                self.legacy_recovery.insert((window_id, generation));
            }
            self.emit(Message::AppWindowPauseNotice {
                window_id,
                generation,
                reason,
            });
        }
    }

    /// 硬屏障统一停流并先通告确切原因，保证观看端拆流后仍能显示锁屏或捕获错误。
    fn record_hard_pause(&mut self, window_id: u64, generation: u64, reason: Pause) {
        self.activation.cancel_window(window_id);
        self.session.pause(window_id, reason);
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 桌面锁定或安全桌面出现时一轮暂停全部实时未阻塞窗口；交互桌面恢复后无条件清除遗留桌面屏障。
    fn reconcile_desktop_blocks(&mut self, desktop_state: Result<(), Pause>) {
        let paused = self.session.reconcile_desktop(desktop_state);
        for (window_id, generation, reason) in paused {
            self.activation.cancel_window(window_id);
            self.emit(Message::AppWindowPauseNotice {
                window_id,
                generation,
                reason,
            });
        }
    }

    /// 统一路由输入结果：几何变动只触发校准，软阻塞保活，硬屏障立即停流并发布。
    fn apply_input_outcome(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        outcome: WindowInputOutcome,
    ) {
        match outcome {
            WindowInputOutcome::Injected | WindowInputOutcome::Ignored => {}
            WindowInputOutcome::GeometryChanged => self.rescan = true,
            WindowInputOutcome::InputBlocked(_) => {
                if let Some(reason) = outcome.wire_pause() {
                    self.notice_soft_binding(window_id, stream_slot, generation, reason);
                }
            }
            WindowInputOutcome::HardPause(reason) => {
                self.record_hard_pause(window_id, generation, reason);
                self.publish();
            }
        }
    }

    /// 激活结果仅要求窗口仍为当前目录实例与有效令牌，不把合法换代误判为失效。
    fn current_activation_generation(&self, window_id: u64) -> Option<u64> {
        let current = self.session.current_target(window_id)?;
        self.discovery
            .windows
            .get(&window_id)
            .filter(|(discovered, adapter)| {
                discovered.token.handle.0 == current.token.handle.0
                    && adapter.validate(&current.token)
            })?;
        activation::current_generation(&self.session, window_id)
    }

    /// 确认一次显式激活：按当前目录代次更新剪贴板归属与续接记忆，校准后权威推送目录。
    fn activation_confirmed(&mut self, window_id: u64, generation: u64) {
        let Some(current_generation) = self.current_activation_generation(window_id) else {
            return;
        };
        self.start
            .orchestrator
            .set_clipboard_owner(self.start.record.session_id);
        if let Some((window, _)) = self.discovery.windows.get(&window_id) {
            let app = window.app_id.clone();
            let token = window.token.clone();
            remember_resume_window(&self.start.record, &app, token);
        }
        self.session.prioritize(window_id);
        self.legacy_recovery.remove(&(window_id, generation));
        self.legacy_recovery
            .remove(&(window_id, current_generation));
        let published_catalog = self.scan();
        if activation_catalog_fallback(published_catalog, self.start.cancel.is_cancelled()) {
            self.emit(Message::AppWindowCatalogUpdate {
                windows: self.session.catalog().cloned().collect(),
            });
        }
    }

    /// 激活失败只发软提示并保持流存活，绝不改变当前剪贴板归属。
    fn activation_failed(&mut self, window_id: u64, _generation: u64, reason: Pause) {
        let Some(current_generation) = self.current_activation_generation(window_id) else {
            return;
        };
        self.notice_soft(window_id, current_generation, reason);
    }

    /// 对账持键与当前目录：同窗换代/换槽改绑账本，关闭、暂停、丢槽或令牌变化立即释放。
    fn reconcile_held_input(&mut self) {
        let session_id = self.start.record.session_id;
        let Some(held) = held_window_input(session_id) else {
            return;
        };
        let id = held.0;
        let current = self
            .discovery
            .windows
            .get(&id)
            .map(|(window, adapter)| (window, adapter.validate(&window.token)));
        match held_binding_action(&self.session, held, current) {
            HeldBindingAction::Keep => {}
            HeldBindingAction::Rebind {
                stream_slot,
                generation,
                handle,
            } => {
                let rebind = WindowInputRebind {
                    window_id: id,
                    old_slot: held.1,
                    old_generation: held.2,
                    new_slot: stream_slot,
                    new_generation: generation,
                    handle,
                };
                if !rebind_window_input(session_id, rebind) {
                    release_window_input(session_id);
                }
            }
            HeldBindingAction::Release => release_window_input(session_id),
        }
    }

    /// 应用控制器返回的立即确认/拒绝效果。
    fn apply_activation_effects(&mut self, effects: Vec<activation::ActivationEffect>) {
        for effect in effects {
            match effect {
                activation::ActivationEffect::Confirmed {
                    window_id,
                    generation,
                } => self.activation_confirmed(window_id, generation),
                activation::ActivationEffect::Failed {
                    window_id,
                    generation,
                    reason,
                } => self.activation_failed(window_id, generation, reason),
            }
        }
    }

    /// 周期观察唯一待确认激活，复核当前实例令牌与桌面；合法换代不取消仍在进行的激活。
    fn poll_activation(&mut self) {
        let Some((window_id, _generation, handle)) = self.activation.pending() else {
            return;
        };
        let valid = desktop().is_ok()
            && self
                .session
                .current_target(window_id)
                .is_some_and(|window| {
                    window.token.handle.0 == handle
                        && self
                            .discovery
                            .windows
                            .get(&window_id)
                            .is_some_and(|(_, adapter)| adapter.validate(&window.token))
                });
        if !valid {
            self.activation.cancel();
            return;
        }
        let hooks = activation::system_hooks();
        let effects = self.activation.poll(Instant::now(), &hooks);
        self.apply_activation_effects(effects);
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
                // 迟到的释放事件不得抢占输入归属，也不得刷新剪贴板归属与连续性令牌。
                if self
                    .session
                    .bound(window_id, stream_slot, generation)
                    .is_some()
                    && let Some(target) = self.discovery.input(window_id, &self.start.cancel)
                {
                    let owner = InputOwner::AppWindow {
                        session_id: self.start.record.session_id,
                        window_id,
                        generation,
                    };
                    let outcome = inject_window_input(
                        owner,
                        &self.session,
                        target,
                        stream_slot,
                        generation,
                        event.clone(),
                    );
                    if outcome.injected()
                        && event != nndesk_protocol::AppWindowInputEvent::ReleaseAll
                    {
                        // 只有真实交互注入成功后，才转移剪贴板归属并刷新当前活动窗口的连续性令牌。
                        self.start
                            .orchestrator
                            .set_clipboard_owner(self.start.record.session_id);
                        if let Some((window, _)) = self.discovery.windows.get(&window_id) {
                            let app = window.app_id.clone();
                            let token = window.token.clone();
                            remember_resume_window(&self.start.record, &app, token);
                        }
                    }
                    self.apply_input_outcome(window_id, stream_slot, generation, outcome);
                }
            }
            Message::PeerCapabilitiesExt { feature_bits, .. } => {
                self.peer_supports_live_preview =
                    feature_bits & nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW != 0;
                if self.peer_supports_live_preview {
                    self.legacy_recovery.clear();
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
                    let tokens = lookup_resume_windows(&self.start.record, &app);
                    let continuity = ReattachContinuity {
                        previous_token: tokens.first().cloned(),
                        previous_tokens: tokens,
                        single_instance: self.discovery.single_instance(&app),
                    };
                    self.book
                        .begin_reattach_with_continuity(id, &app, started, continuity);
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
                    Status::Denied => media_denied_pause(desktop()),
                    Status::Resized(width, height) => {
                        self.session.surface_changed(id, width, height);
                        return true;
                    }
                    Status::Failed => {
                        self.cpu.insert(id);
                        let attempts = self.retry_attempts.entry(id).or_insert(0);
                        let can_retry = window_media_retry_allowed(&Status::Failed, *attempts);
                        *attempts = attempts.saturating_add(1);
                        let attempts = *attempts;
                        self.record_hard_pause(id, generation, Pause::CaptureError);
                        if can_retry {
                            self.retry
                                .insert(id, Instant::now() + Duration::from_secs(1));
                        } else {
                            tracing::warn!(
                                window_id = id,
                                attempts,
                                max_retries = MAX_WINDOW_MEDIA_RETRIES,
                                "窗口媒体失败重试已达上限，停止无限硬件重建循环"
                            );
                        }
                        return true;
                    }
                    Status::Closed => Pause::CaptureError,
                };
                self.record_hard_pause(id, generation, reason);
                self.retry
                    .insert(id, Instant::now() + Duration::from_secs(1));
            }
        }
        true
    }

    /// 摘除先撤销本窗的用户命令，再独立安排清理；没有视口控制器时不积压无法执行的请求。
    fn window(&mut self, id: u64, generation: u64, command: Command) {
        if command == Command::Detach {
            self.activation.cancel_window(id);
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
                self.cancel_session(
                    "ExplicitLastWindowDetached",
                    Some(id),
                    "user_detached_last_window",
                );
            }
            return;
        }
        let Some(window) = self.session.target(id, generation).cloned() else {
            return;
        };
        let valid = self
            .discovery
            .windows
            .get(&id)
            .is_some_and(|(_, adapter)| adapter.validate(&window.token));
        if !valid {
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
            self.session.prioritize(id);
            let legacy_rebind = command == Command::Focus
                && !self.peer_supports_live_preview
                && self.legacy_recovery.remove(&(id, generation));
            if legacy_rebind {
                self.session.rebind_for_legacy_recovery(id);
            }
            if activation_needs_scan(&self.session, &window, legacy_rebind) {
                self.scan();
                if self.start.cancel.is_cancelled() {
                    return;
                }
            }
            let Some(current) = self.session.current_target(id) else {
                return;
            };
            let valid = current.token.handle.0 == window.token.handle.0
                && self
                    .discovery
                    .windows
                    .get(&id)
                    .is_some_and(|(_, adapter)| adapter.validate(&current.token));
            if !valid {
                return;
            }
            let generation =
                activation::current_generation(&self.session, id).unwrap_or(generation);
            let request = activation::ActivationRequest {
                window_id: id,
                generation,
                handle: window.token.handle.0,
                command: if command == Command::Restore {
                    activation::ActivationCommand::Restore
                } else {
                    activation::ActivationCommand::Focus
                },
            };
            let hooks = activation::system_hooks();
            let effects = self.activation.begin(request, &hooks, Instant::now());
            self.apply_activation_effects(effects);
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
            self.cancel_session(
                "ViewportIntentQueueFull",
                Some(id),
                "viewport_intent_queue_full",
            );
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
                    self.cancel_session(
                        "ViewportWorkerUnavailable",
                        None,
                        "viewport_worker_start_failed",
                    );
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

    /// 先刷新发现结果再通过发布流程提交改窗，返回本轮是否已发布目录更新。
    fn scan(&mut self) -> bool {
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
                        // 恢复同一应用其余仍幸存且已验证的窗口：重连不能丢失原有多顶层窗口控制范围。
                        for token in lookup_resume_windows(&self.start.record, &app) {
                            let survivor =
                                self.discovery.windows.values().find_map(|(window, _)| {
                                    (window.app_id == app && token.matches(&window.token))
                                        .then_some(window.window_id)
                                });
                            if let Some(survivor) = survivor
                                && survivor != id
                            {
                                self.discovery.attach_window_tree(survivor);
                            }
                        }
                    } else {
                        self.discovery.attach(id);
                    }
                    if let Some((window, _)) = self.discovery.windows.get(&id) {
                        remember_resume_window(&self.start.record, &app, window.token.clone());
                    }
                    self.session.attach(id);
                    self.attached = true;
                }
                self.emit(reply);
            }
        }
        // 桌面锁定/安全桌面主动暂停全部实时窗口；交互桌面恢复时无条件清除遗留桌面屏障。
        let desktop_state = desktop();
        self.reconcile_desktop_blocks(desktop_state);
        if desktop_state.is_ok() {
            self.retry.retain(|id, when| {
                if *when <= Instant::now() {
                    self.session.retry(*id);
                    false
                } else {
                    true
                }
            });
        }
        let published_catalog = self.publish();
        let awaiting_files = self.attached
            && self.session.catalog().next().is_none()
            && self.resolving.is_empty()
            && !self.book.has_waiters();
        if awaiting_files {
            let since = *self.empty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SESSION_CLOSE_CONFIRM_GRACE {
                self.clean.store(true, Ordering::Release);
                self.cancel_session(
                    "LastWindowConfirmedClosed",
                    None,
                    "window_catalog_empty_past_grace",
                );
            } else {
                tracing::info!(
                    logical_session_id = %self.start.record.logical_session_id,
                    connection_generation = self.start.record.session_generation,
                    window_id = ?None::<u64>,
                    cancellation_reason = "Pending",
                    discovery_observation = "last_window_temporarily_missing",
                    queue_depth = self.pending_control.len(),
                    "等待最后窗口关闭确认"
                );
            }
        } else {
            self.empty_since = None;
        }
        published_catalog
    }

    /// 目录校准后立即撤销关闭或换代的权限，待提交命令与工作者共用同一轮目录，返回是否已发布目录。
    fn publish(&mut self) -> bool {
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
        let published_catalog = changes
            .iter()
            .any(|message| matches!(message, Message::AppWindowCatalogUpdate { .. }));
        self.reconcile_held_input();
        for message in changes {
            self.emit(message);
        }
        if self.session.exhausted() {
            self.cancel_session("AppVideoSlotExhausted", None, "stream_slot_exhausted");
        }
        if !self.start.cancel.is_cancelled() {
            self.restore_detached();
        }
        self.sync();
        published_catalog && !self.start.cancel.is_cancelled()
    }
}
