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
        InputOwner, InputTarget, WindowInputOutcome, WindowInputRebind, claims_input_ownership,
        held_window_input, inject_window_input, inspect_window_input, rebind_window_input,
        release_window_input, release_window_input_for_window,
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
    sync::{Arc, Mutex, OnceLock},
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

/// 一次输入路由复核所需的绑定身份；保持参数聚合，避免身份字段在调用链中散落。
#[derive(Clone, Copy)]
struct InputBindingRef {
    window_id: u64,
    stream_slot: u16,
    generation: u64,
    input_epoch: Option<u64>,
}

/// 旧绑定只允许同一输入连续链的释放事件重路由；过期按下/点击/移动/滚轮/文本不得跨绑定注入。
fn resolve_input_binding(
    session: &mut WindowSession,
    binding: InputBindingRef,
    is_release: bool,
    event: &nndesk_protocol::AppWindowInputEvent,
    target: &Window,
) -> Option<(u16, u64, u64)> {
    let exact_bound = session
        .bound(binding.window_id, binding.stream_slot, binding.generation)
        .is_some();
    if !exact_bound && !is_release {
        return None;
    }
    if let Some(epoch) = binding.input_epoch {
        if exact_bound
            && !is_release
            && claims_input_ownership(event)
            && session.input_epoch(binding.window_id) != Some(epoch)
            && !session.adopt_input_epoch(
                binding.window_id,
                binding.stream_slot,
                binding.generation,
                epoch,
                target,
            )
        {
            return None;
        }
        let route = session.resolve_input_route(
            binding.window_id,
            binding.stream_slot,
            binding.generation,
            epoch,
            target,
        )?;
        Some((route.stream_slot, route.generation, route.input_epoch))
    } else {
        exact_bound.then_some((binding.stream_slot, binding.generation, 0))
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
    /// 真实视频帧成功进入发送队列，只有此事件允许增加捕获成功连续计数。
    Frame(u64, u16, u64),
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
    /// 真实视频发送成功计数，按窗口实例和代次隔离，任何故障立即清零。
    capture_success: streams::CaptureSuccess,
    /// P1-02：会话级桌面阻断原因（锁屏/安全桌面）。当存在时，流排名、槽位分配
    /// 和媒体 Runner 创建全部统一短路，所有未关闭窗口处于桌面阻断态且零新建 Runner。
    desktop_barrier: Option<Pause>,
    attached: bool,
    empty_since: Option<Instant>,
    pending_control: VecDeque<Message>,
    clean: Arc<AtomicBool>,
    invalidate_input: Option<(u64, u16, u64)>,
    rescan: bool,
    /// 等待本轮新鲜发现结果分类的 Closed 窗口。
    closed_pending: HashSet<u64>,
    activation: activation::ActivationController,
    peer_supports_live_preview: bool,
    /// 对端是否协商 `FEAT_STANDALONE_INPUT_EPOCH`；旧版（v0.1.29）无此能力时重绑必须立即释放。
    peer_supports_input_epoch: bool,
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
    let peer_supports_input_epoch = peer_capabilities
        .as_ref()
        .is_some_and(|info| info.supports(nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH));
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
        capture_success: streams::CaptureSuccess::default(),
        desktop_barrier: None,
        attached: false,
        empty_since: None,
        pending_control: VecDeque::new(),
        clean,
        invalidate_input: None,
        rescan: false,
        closed_pending: HashSet::new(),
        activation: activation::ActivationController::default(),
        peer_supports_live_preview,
        peer_supports_input_epoch,
        legacy_recovery: HashSet::new(),
    };
    state.ensure_viewport();
    let mut hook = WinWindowDiscoveryAdapter::default()
        .subscribe()
        .map_err(
            |error| tracing::warn!(%error,"Window subscription failed; calibrating periodically"),
        )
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
                    tracing::warn!(%error,"Window subscription interrupted");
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
                tracing::warn!(%error, "Requesting window calibration failed");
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
                let input = matches!(
                    message,
                    Message::AppWindowInput { .. } | Message::AppWindowInputEpoch { .. }
                );
                state.command(message);
                if input
                    && let Some(source) = &hook
                    && let Err(error) = source.request_rescan()
                {
                    tracing::warn!(%error,"Requesting window calibration failed");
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
        tracing::error!(%error,"Failed to close the window subscription");
    }
    if let Some(viewport) = &mut state.viewport {
        viewport.finish(state.clean.load(Ordering::Acquire));
    }
}

/// 确认激活后的目录补发判定：校准已发布时不得重复发送目录更新。
fn activation_catalog_fallback(published: bool, cancelled: bool) -> bool {
    !published && !cancelled
}

/// 先释放输入持键再执行置顶清理：确保停流、摘窗与退出路径立即松开按住的键位与修饰键，
/// 避免被窗口置顶恢复或系统调用延迟阻塞。
fn release_input_then_cleanup(release_input: impl FnOnce(), cleanup_topmost: impl FnOnce()) {
    release_input();
    cleanup_topmost();
}

impl Session {
    /// 统一撤销入口记录结构化原因，诊断可区分瞬时缺失、队列耗尽与远端撤权。
    fn cancel_session(&self, reason: &str, window_id: Option<u64>, observation: &str) {
        release_input_then_cleanup(
            || release_window_input(self.start.record.session_id),
            || {
                for item in self.session.catalog() {
                    if let Some(window) = self.session.current_target(item.window_id) {
                        activation::cancel_activation_window(window.token.handle.0);
                        activation::cleanup_activation_window(&window.token);
                    }
                }
                for (window, _) in self.discovery.windows.values() {
                    activation::cleanup_activation_window(&window.token);
                }
            },
        );
        if reason == "SessionLoopEnded" {
            tracing::info!(
                logical_session_id = %self.start.record.logical_session_id,
                connection_generation = self.start.record.session_generation,
                session_id = %self.start.record.session_id,
                window_id = ?window_id,
                cancellation_reason = reason,
                discovery_observation = observation,
                queue_depth = self.pending_control.len(),
                "The single app session ended"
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
                "Cancel the single app session"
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

    /// 软暂停只失效当前绑定窗口的排队输入并释放该窗口持键，不误伤同会话其他窗口。
    fn notice_soft_binding(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        reason: Pause,
    ) {
        self.session.retire_input(window_id);
        release_window_input_for_window(self.start.record.session_id, window_id);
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

    /// 目录侧软提示按当前槽位失效排队输入，仅定向释放指定窗口持键。
    fn notice_soft(&mut self, window_id: u64, generation: u64, reason: Pause) {
        let slot = self
            .session
            .catalog()
            .find(|item| item.window_id == window_id)
            .and_then(|item| item.stream_slot);
        if let Some(slot) = slot {
            self.notice_soft_binding(window_id, slot, generation, reason);
        } else {
            self.session.retire_input(window_id);
            release_window_input_for_window(self.start.record.session_id, window_id);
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

    /// 硬屏障统一停流；锁屏/安全桌面触发会话级释放与全部 Runner 回收，单窗硬暂停仅释放对应窗口。
    ///
    /// 设计原因：所有停流路径都必须先于 `cleanup_activation_window` 与 Runner 回收释放按住的键位，
    /// 防止修饰键/按键卡死直到置顶清理返回。
    fn record_hard_pause(&mut self, window_id: u64, generation: u64, reason: Pause) {
        if matches!(reason, Pause::Locked | Pause::UacOrSecureDesktop) {
            release_window_input(self.start.record.session_id);
            self.desktop_barrier = Some(reason);
            let paused = self.session.reconcile_desktop(Err(reason));
            for (id, paused_generation, paused_reason) in paused {
                self.activation.cancel_window(id);
                if id != window_id || paused_generation != generation {
                    self.emit(Message::AppWindowPauseNotice {
                        window_id: id,
                        generation: paused_generation,
                        reason: paused_reason,
                    });
                }
            }
            self.retire_all_runners();
            self.activation.cancel_window(window_id);
            if let Some(window) = self.session.current_target(window_id) {
                activation::cancel_activation_window(window.token.handle.0);
                activation::cleanup_activation_window(&window.token);
            }
        } else {
            self.activation.cancel_window(window_id);
            let token = self
                .session
                .current_target(window_id)
                .map(|window| window.token.clone());
            release_input_then_cleanup(
                || release_window_input_for_window(self.start.record.session_id, window_id),
                || {
                    if let Some(token) = token.as_ref() {
                        activation::cancel_activation_window(token.handle.0);
                        activation::cleanup_activation_window(token);
                    }
                },
            );
        }
        self.session.pause(window_id, reason);
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 桌面锁定或安全桌面出现时一轮暂停全部实时未阻塞窗口；交互桌面恢复后无条件清除遗留桌面屏障。
    ///
    /// P1-02 根因修复：维护显式的会话级 `desktop_barrier`。旧实现仅依靠 `reconcile_desktop()`
    /// 给上一轮 Streaming 窗口登记暂停屏障，导致第 5+ 个处于 PausedBudget 的窗口在随后的
    /// reconcile() 中反而被分配新视频槽位并创建无用媒体 Runner。这里将桌面阻断提升为会话级事实，
    /// 流排名、槽位分配和 Runner 创建全部据此短路。
    fn reconcile_desktop_blocks(&mut self, desktop_state: Result<(), Pause>) {
        match desktop_state {
            Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => {
                self.desktop_barrier = Some(reason);
                release_window_input(self.start.record.session_id);
            }
            Ok(()) => {
                self.desktop_barrier = None;
            }
            Err(_) => {}
        }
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
                self.retire_media_runner(window_id, stream_slot, generation);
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

    /// 对账持键与当前目录：仅当对端协商 `FEAT_STANDALONE_INPUT_EPOCH` 且存在非零连续 epoch 时
    /// 允许同窗改绑账本；旧协议（`input_epoch == 0`）或失效/暂停/关闭立即定向释放该窗口持键。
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
                let Some(input_epoch) = self
                    .peer_supports_input_epoch
                    .then(|| self.session.input_epoch(id))
                    .flatten()
                    .filter(|epoch| *epoch != 0)
                else {
                    release_window_input_for_window(session_id, id);
                    return;
                };
                let rebind = WindowInputRebind {
                    window_id: id,
                    old_slot: held.1,
                    old_generation: held.2,
                    new_slot: stream_slot,
                    new_generation: generation,
                    handle,
                    input_epoch,
                };
                if !rebind_window_input(session_id, rebind) {
                    release_window_input_for_window(session_id, id);
                }
            }
            HeldBindingAction::Release => release_window_input_for_window(session_id, id),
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

    /// 构造 worker 执行前复验闭包；取消、桌面或原生实例任一失效都禁止后续阶段。
    fn activation_hooks(&self, window: &Window) -> activation::ActivationHooks<'static> {
        let token = window.token.clone();
        let adapter = self
            .discovery
            .windows
            .get(&window.window_id)
            .map(|(_, adapter)| adapter.clone());
        let cancel = self.start.cancel.clone();
        activation::system_hooks(Arc::new(move || {
            !cancel.is_cancelled()
                && desktop().is_ok()
                && adapter
                    .as_ref()
                    .is_some_and(|adapter| adapter.validate(&token))
        }))
    }

    /// 分配带进程级单调请求序号和完整实例身份的激活任务，绝不只携带可复用的裸 HWND。
    fn make_activation_request(
        &self,
        window: &Window,
        generation: u64,
        command: activation::ActivationCommand,
    ) -> Option<activation::ActivationRequest> {
        let window_instance = activation::ActivationWindowInstance::from_token(&window.token)?;
        Some(activation::ActivationRequest {
            request_id: activation::next_request_id(),
            window_id: window.window_id,
            generation,
            handle: window.token.handle.0,
            window_instance,
            command,
        })
    }

    /// 周期观察唯一待确认激活；结果消费和超时取消均非阻塞，合法换代不取消激活。
    fn poll_activation(&mut self) {
        let Some(pending) = self.activation.pending_request() else {
            return;
        };
        let window_id = pending.window_id;
        let handle = pending.handle;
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
            activation::cancel_activation(pending.request_id);
            return;
        }
        let Some(window) = self.session.current_target(window_id).cloned() else {
            self.activation.cancel();
            activation::cancel_activation(pending.request_id);
            return;
        };
        let hooks = self.activation_hooks(&window);
        if self.activation.awaiting_restore() && !(hooks.is_iconic)(handle) {
            // 只有实时观察到还原完成才重扫；发出 Restore 命令本身不改变发现事实。
            self.scan();
            if self.start.cancel.is_cancelled() {
                return;
            }
        }
        let Some(current) = self.activation.pending_request() else {
            activation::cancel_activation(pending.request_id);
            return;
        };
        let result = activation::take_activation_result(current.request_id);
        let now = Instant::now();
        let deadline = self.activation.pending_deadline();
        let effects = self.activation.poll_async(now, &hooks, result);
        let settled = !effects.is_empty() || deadline.is_some_and(|deadline| now >= deadline);
        self.apply_activation_effects(effects);
        if settled {
            activation::cancel_activation(current.request_id);
        }
    }

    /// 统一校验普通输入与释放路由；旧协议不回退，新协议必须证明同一输入连续 epoch；
    /// 非精确绑定的普通事件直接拒绝，只有同 epoch 释放可经旧别名重路由。
    fn input_event(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        input_epoch: Option<u64>,
        event: nndesk_protocol::AppWindowInputEvent,
    ) {
        self.reconcile_held_input();
        let Some(target) = self.discovery.input(window_id, &self.start.cancel) else {
            return;
        };
        let is_release = matches!(
            event,
            nndesk_protocol::AppWindowInputEvent::ReleaseAll
                | nndesk_protocol::AppWindowInputEvent::Key {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                }
                | nndesk_protocol::AppWindowInputEvent::Button {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                }
        );
        let binding = InputBindingRef {
            window_id,
            stream_slot,
            generation,
            input_epoch,
        };
        let Some((effective_slot, effective_generation, effective_epoch)) = resolve_input_binding(
            &mut self.session,
            binding,
            is_release,
            &event,
            &target.window,
        ) else {
            return;
        };
        let owner = InputOwner::AppWindow {
            session_id: self.start.record.session_id,
            window_id,
            generation: effective_generation,
        };
        let outcome = inject_window_input(
            owner,
            &self.session,
            target,
            effective_slot,
            effective_generation,
            effective_epoch,
            event.clone(),
        );
        if outcome.injected() && !is_release {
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
        self.apply_input_outcome(window_id, effective_slot, effective_generation, outcome);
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
            } => self.input_event(window_id, stream_slot, generation, None, event),
            Message::AppWindowInputEpoch {
                window_id,
                stream_slot,
                generation,
                input_epoch,
                event,
            } => self.input_event(window_id, stream_slot, generation, Some(input_epoch), event),
            Message::PeerCapabilitiesExt { feature_bits, .. } => {
                self.peer_supports_live_preview =
                    feature_bits & nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW != 0;
                self.peer_supports_input_epoch =
                    feature_bits & nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH != 0;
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
                    return true;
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
            Event::Frame(id, slot, generation) => {
                self.capture_frame_success(id, slot, generation);
                return false;
            }
            Event::Media(id, slot, generation, status) => {
                if self.session.bound(id, slot, generation).is_none() {
                    return false;
                }
                // 任何媒体路径先观察实时桌面；恢复交互桌面时同步清除陈旧全局屏障。
                let desktop_state = desktop();
                if let Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) = desktop_state {
                    self.desktop_barrier = Some(reason);
                } else if desktop_state.is_ok() && self.desktop_barrier.is_some() {
                    self.reconcile_desktop_blocks(desktop_state);
                }
                self.retire_media_runner(id, slot, generation);
                match status {
                    Status::Minimized => {
                        self.record_hard_pause(id, generation, Pause::Minimized);
                        return true;
                    }
                    Status::Denied => {
                        let pause = media_denied_pause(desktop_state);
                        self.record_hard_pause(id, generation, pause);
                        if !matches!(pause, Pause::Locked | Pause::UacOrSecureDesktop) {
                            self.schedule_media_retry(id);
                        }
                        return true;
                    }
                    Status::Resized(width, height) => {
                        self.session.surface_changed(id, width, height);
                        return true;
                    }
                    Status::Failed => {
                        self.cpu.insert(id);
                        self.record_hard_pause(id, generation, Pause::CaptureError);
                        self.schedule_media_retry(id);
                        return true;
                    }
                    Status::Closed => {
                        // 先退休旧 Runner，重扫后再区分窗口消失与仍存活的有界重建。
                        self.closed_pending.insert(id);
                        self.rescan = true;
                        self.record_hard_pause(id, generation, Pause::CaptureError);
                        return true;
                    }
                }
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
                release_window_input_for_window(self.start.record.session_id, id);
                return;
            };
            release_input_then_cleanup(
                || release_window_input_for_window(self.start.record.session_id, id),
                || {
                    activation::cancel_activation_window(token.handle.0);
                    activation::cleanup_activation_window(&token);
                },
            );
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
            // Restore 不在尚未执行还原前重扫；实时恢复确认后由 poll_activation 统一校准。
            if command == Command::Focus
                && activation_needs_scan(&self.session, &window, legacy_rebind)
            {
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
            let activation_command = if command == Command::Restore {
                activation::ActivationCommand::Restore
            } else {
                activation::ActivationCommand::Focus
            };
            let Some(request) =
                self.make_activation_request(&window, generation, activation_command)
            else {
                return;
            };
            let previous = self.activation.pending_request();
            let hooks = self.activation_hooks(&window);
            let effects = self.activation.begin_async(request, &hooks, Instant::now());
            let current = self.activation.pending_request();
            if let Some(previous) = previous.filter(|previous| {
                previous.request_id != request.request_id
                    && current.is_none_or(|current| current.request_id != previous.request_id)
            }) {
                activation::cancel_activation(previous.request_id);
            }
            let settled = !effects.is_empty();
            self.apply_activation_effects(effects);
            if settled {
                activation::cancel_activation(request.request_id);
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
                    tracing::error!(%error, "Failed to start the window ledger worker");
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
        // 最小化恢复必须使用本轮实时状态，不能让宽限期内保留的旧快照决定是否重建。
        for (window, adapter) in self.discovery.windows.values_mut() {
            if let Some(minimized) = adapter.is_minimized(&window.token) {
                window.minimized = minimized;
            }
        }
        // Closed 重扫后，已消失窗口不得留下重试、CPU 降级或成功计数任务。
        let live: HashSet<u64> = self.discovery.windows.keys().copied().collect();
        self.apply_closed_recovery(&live);
        self.retry.retain(|id, _| live.contains(id));
        self.retry_attempts.retain(|id, _| live.contains(id));
        self.cpu.retain(|id| live.contains(id));
        for id in self
            .session
            .catalog()
            .map(|item| item.window_id)
            .collect::<Vec<_>>()
        {
            if !live.contains(&id) {
                self.capture_success.on_fault(id);
                let token = self
                    .session
                    .current_target(id)
                    .map(|window| window.token.clone());
                release_input_then_cleanup(
                    || release_window_input_for_window(self.start.record.session_id, id),
                    || {
                        if let Some(token) = token.as_ref() {
                            activation::cleanup_activation_window(token);
                        }
                    },
                );
            }
        }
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
                    "Waiting for the last window close confirmation"
                );
            }
        } else {
            self.empty_since = None;
        }
        published_catalog
    }

    /// 目录校准后立即撤销关闭或换代的权限，待提交命令与工作者共用同一轮目录，返回是否已发布目录。
    fn publish(&mut self) -> bool {
        // 所有 publish 入口统一尊重实时桌面屏障，避免输入硬暂停绕过定时扫描。
        self.reconcile_desktop_blocks(desktop());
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
