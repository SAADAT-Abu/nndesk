//! 桌面与无头宿主共用的光标 Feed、耐久出版和命令协调契约。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use nndesk_application::{
    AppError, ControlMessage, CursorBackendCapabilities, CursorBitmap, CursorCaptureMode,
    CursorMode, CursorObservation, CursorPresentationUpdate, CursorStreamScope,
    FEAT_CURSOR_PRESENTATION, HostCursorCoordinator,
};
use nndesk_media::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary, CursorMailbox,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[path = "../../../nndesk-desktop/src/host_cursor.rs"]
pub mod host_cursor;

use self::host_cursor::{
    CursorModeController, CursorPublisher, CursorPumpStep, CursorRunnerSnapshot,
    HostCursorRegistry, PrimaryCursorConfig, peer_supports_cursor_presentation,
};

static NEXT_IDENTITY: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// 为测试 runner 分配 Move 不变身份。
fn next_identity() -> u64 {
    NEXT_IDENTITY.fetch_add(1, Ordering::AcqRel)
}

/// 为测试挂载分配严格递增的 generation。
pub(crate) fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::AcqRel)
}

/// 构造默认主屏注册表。
pub(crate) fn registry(backend_label: &str, peer_supported: bool) -> HostCursorRegistry {
    let registry = HostCursorRegistry::default();
    registry.configure_primary(PrimaryCursorConfig {
        display_id: 1,
        binding_generation: 4,
        requested_mode: CursorMode::DesktopLocal,
        backend_label,
        view_only: false,
        peer_supported,
        privacy_active: false,
    });
    registry
}

/// 构造显式边界值，Copy 类型全程按值传递。
pub(crate) fn boundary(
    revision: u64,
    mode: CursorCaptureMode,
    first_frame: u64,
) -> CursorCaptureBoundary {
    CursorCaptureBoundary {
        revision,
        capture_mode: mode,
        first_runner_frame_seq: first_frame,
    }
}

/// 构造独立邮箱、无损 Feed 和 Move不变测试身份。
pub(crate) fn snapshot(
    mailbox: &Arc<CursorMailbox>,
    mode: CursorCaptureMode,
    revision: u64,
    first_frame: u64,
) -> (CursorRunnerSnapshot, CursorBoundaryFeedSender) {
    let (sender, feed) = CursorBoundaryFeed::new_pair(boundary(revision, mode, first_frame));
    (
        CursorRunnerSnapshot::from_parts(
            Arc::clone(mailbox),
            feed,
            next_identity(),
            revision,
            mode,
        ),
        sender,
    )
}

/// 挂载测试 runner 并返回 generation 和 Feed 写入端。
pub(crate) fn attach(
    registry: &HostCursorRegistry,
    display_id: u16,
    mailbox: &Arc<CursorMailbox>,
    mode: CursorCaptureMode,
) -> (u64, CursorBoundaryFeedSender) {
    let (snapshot, sender) = snapshot(mailbox, mode, 0, 1);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(display_id, generation, snapshot));
    (generation, sender)
}

/// 构造带完整 RGBA 位图的观察。
pub(crate) fn observation(
    shape_id: u64,
    visible: bool,
    mode: CursorCaptureMode,
) -> CursorObservation {
    CursorObservation {
        x_norm: 100,
        y_norm: 200,
        visible,
        shape_id,
        shape: Some(Arc::new(CursorBitmap {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![255, 255, 255, 255],
        })),
        capture_mode: Some(mode),
    }
}

/// 提取呈现消息。
pub(crate) fn presentations(messages: &[ControlMessage]) -> Vec<CursorPresentationUpdate> {
    messages
        .iter()
        .filter_map(|message| match message {
            ControlMessage::CursorPresentationChanged(update) => Some(update.clone()),
            _ => None,
        })
        .collect()
}

/// 驱动完整线缆回调并保留 Outcome。
pub(crate) fn wire_outcome(
    registry: &HostCursorRegistry,
    display_id: u16,
    generation: u64,
    runner_seq: u64,
    wire_seq: u64,
) -> host_cursor::CursorWireOutcome {
    assert!(
        registry.prepare_wire_frame(display_id, generation, runner_seq),
        "wire frame must reserve its presentation FIFO slot before transport"
    );
    registry.on_wire_frame(display_id, generation, runner_seq, wire_seq)
}

/// 驱动线缆回调并返回测试消息。
pub(crate) fn wire(
    registry: &HostCursorRegistry,
    display_id: u16,
    generation: u64,
    runner_seq: u64,
    wire_seq: u64,
) -> Vec<ControlMessage> {
    wire_outcome(registry, display_id, generation, runner_seq, wire_seq).messages
}

/// 同步排空确定性队列。
pub(crate) fn drain(rx: &mut mpsc::Receiver<ControlMessage>) -> Vec<ControlMessage> {
    let mut messages = Vec::new();
    while let Ok(message) = rx.try_recv() {
        messages.push(message);
    }
    messages
}

#[test]
fn first_frame_before_any_pump_publishes_modern_and_legacy_contracts() {
    let modern = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(8);
    modern.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&modern, 1, &mailbox, CursorCaptureMode::Separate);
    mailbox.publish(observation(11, true, CursorCaptureMode::Separate));
    let _ = wire(&modern, 1, generation, 1, 42);
    let messages = drain(&mut rx);
    let update = presentations(&messages).pop().expect("presentation");
    assert_eq!(update.effective_from_frame_seq, 42);
    assert!(messages.iter().any(|message| matches!(
        message,
        ControlMessage::CursorState(state) if state.shape.is_some() && state.epoch == 1
    )));

    let legacy = registry("DXGI", false);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&legacy, 1, &mailbox, CursorCaptureMode::Separate);
    mailbox.publish(observation(12, true, CursorCaptureMode::Separate));
    let messages = wire(&legacy, 1, generation, 1, 1);
    assert!(matches!(
        messages.as_slice(),
        [ControlMessage::CursorShape(shape)] if shape.shape_id == 12 && shape.visible
    ));
}

#[test]
fn zero_observation_feed_fallback_commits_only_on_eligible_wire_frame() {
    let registry = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(8);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, feed) = attach(&registry, 1, &mailbox, CursorCaptureMode::Separate);
    let _ = wire(&registry, 1, generation, 1, 1);
    drain(&mut rx);
    feed.send_boundary(boundary(1, CursorCaptureMode::Excluded, 3));
    let _ = wire(&registry, 1, generation, 2, 2);
    assert!(drain(&mut rx).is_empty());
    let _ = wire(&registry, 1, generation, 3, 3);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("fallback presentation");
    assert_eq!(update.epoch, 2);
    assert_eq!(update.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(update.effective_from_frame_seq, 3);
}

#[tokio::test]
async fn capacity_wakeup_flushes_presentation_then_forced_snapshot_without_new_input() {
    let registry = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(1);
    registry.attach_publisher(publisher.clone());
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&registry, 1, &mailbox, CursorCaptureMode::Separate);
    mailbox.publish(observation(21, true, CursorCaptureMode::Separate));
    let outcome = wire_outcome(&registry, 1, generation, 1, 1);
    assert!(outcome.backpressured);
    let cancel = CancellationToken::new();
    let pump = registry.spawn_pump(1, cancel.clone()).expect("pump");
    assert_eq!(
        registry.pump_next(1, generation),
        CursorPumpStep::Backpressured
    );

    let first = rx.recv().await.expect("presentation occupies FIFO");
    assert!(matches!(
        first,
        ControlMessage::CursorPresentationChanged(_)
    ));
    publisher.notify_capacity();
    let second = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("capacity wakeup without new frame or mouse move")
        .expect("forced snapshot");
    assert!(matches!(
        second,
        ControlMessage::CursorState(update) if update.shape.is_some() && update.shape_id == 21
    ));
    cancel.cancel();
    pump.await.unwrap();
}

#[derive(Default)]
struct FakeState {
    revision: u64,
    mode: Option<CursorCaptureMode>,
    commands: Vec<CursorCaptureMode>,
    block_next: bool,
    entered: bool,
    release: bool,
}

#[derive(Clone, Default)]
pub(crate) struct FakeMode {
    state: Arc<(Mutex<FakeState>, Condvar)>,
}

impl FakeMode {
    /// 以指定的平台初始形态创建控制器。
    pub(crate) fn new(mode: CursorCaptureMode) -> Self {
        let fake = Self::default();
        let (lock, _) = &*fake.state;
        lock.lock().unwrap().mode = Some(mode);
        fake
    }

    /// 返回当前模拟平台状态。
    fn state(&self) -> (u64, CursorCaptureMode) {
        let (lock, _) = &*self.state;
        let state = lock.lock().unwrap();
        (
            state.revision,
            state.mode.unwrap_or(CursorCaptureMode::Separate),
        )
    }

    /// 阻塞下一次命令回复，模拟已应用但首帧尚未到达。
    fn block_next(&self) {
        let (lock, _) = &*self.state;
        lock.lock().unwrap().block_next = true;
    }

    /// 等待命令进入并返回是否超时。
    fn wait_entered(&self) -> bool {
        let (lock, cv) = &*self.state;
        let state = lock.lock().unwrap();
        let (state, waited) = cv
            .wait_timeout_while(state, Duration::from_secs(2), |state| !state.entered)
            .unwrap();
        state.entered && !waited.timed_out()
    }

    /// 放行阻塞的命令回复。
    fn release(&self) {
        let (lock, cv) = &*self.state;
        lock.lock().unwrap().release = true;
        cv.notify_all();
    }

    /// 返回已発行命令序列。
    pub(crate) fn commands(&self) -> Vec<CursorCaptureMode> {
        let (lock, _) = &*self.state;
        lock.lock().unwrap().commands.clone()
    }
}

impl CursorModeController for FakeMode {
    /// 更新平台应用态并可选阻塞回复，命令序列用于验证纠正命令。
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError> {
        let (lock, cv) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.commands.push(mode);
        state.revision += 1;
        state.mode = Some(mode);
        if state.block_next {
            state.block_next = false;
            state.entered = true;
            state.release = false;
            cv.notify_all();
            while !state.release {
                state = cv.wait(state).unwrap();
            }
            state.entered = false;
        }
        Ok(mode)
    }

    /// 读取模拟平台已应用态。
    fn applied_state(&self) -> (u64, CursorCaptureMode) {
        self.state()
    }
}

#[test]
fn rapid_reversal_issues_corrective_command_and_skips_stale_boundary() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, feed) = attach(&registry, 1, &mailbox, CursorCaptureMode::Excluded);
    let _ = wire(&registry, 1, generation, 1, 1);
    drain(&mut rx);
    let fake = FakeMode::new(CursorCaptureMode::Excluded);
    fake.block_next();
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let first_registry = registry.clone();
    let first_fake = fake.clone();
    let first = std::thread::spawn(move || {
        first_registry.apply_runner_cursor_mode(1, generation, &first_fake)
    });
    assert!(fake.wait_entered());
    registry.set_requested_mode(CursorMode::DesktopLocal);
    let _ = registry.apply_runner_cursor_mode(1, generation, &fake);
    assert_eq!(fake.commands(), vec![CursorCaptureMode::Embedded]);
    fake.release();
    first.join().unwrap();
    assert_eq!(
        fake.commands(),
        vec![CursorCaptureMode::Embedded, CursorCaptureMode::Excluded]
    );
    feed.send_boundary(boundary(2, CursorCaptureMode::Excluded, 2));
    let _ = wire(&registry, 1, generation, 2, 2);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("settled presentation");
    assert_eq!(update.requested_mode, CursorMode::DesktopLocal);
    assert_eq!(update.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(update.effective_from_frame_seq, 2);
}

#[test]
fn pre_first_frame_reversal_still_issues_both_commands() {
    let registry = registry("SCK", true);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&registry, 1, &mailbox, CursorCaptureMode::Excluded);
    let fake = FakeMode::new(CursorCaptureMode::Excluded);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let _ = registry.apply_runner_cursor_mode(1, generation, &fake);
    registry.set_requested_mode(CursorMode::DesktopLocal);
    let _ = registry.apply_runner_cursor_mode(1, generation, &fake);
    assert_eq!(
        fake.commands(),
        vec![CursorCaptureMode::Embedded, CursorCaptureMode::Excluded]
    );
}

#[test]
fn subordinate_attach_preserves_pending_primary_display_switch() {
    let registry = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let primary_mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, _) = snapshot(&primary_mailbox, CursorCaptureMode::Separate, 0, 1);
    let primary_generation = 100;
    assert!(registry.attach_runner_with_generation(
        1,
        primary_generation,
        primary_snapshot.clone()
    ));
    let _ = wire(&registry, 1, primary_generation, 1, 1);
    drain(&mut rx);
    assert!(registry.prepare_primary_display_switch(
        2,
        "DXGI",
        primary_generation,
        primary_snapshot,
    ));

    let _ = registry.prepare_display(3, CursorMode::DesktopLocal, "DXGI");
    let subordinate_mailbox = Arc::new(CursorMailbox::new());
    let (subordinate_snapshot, _) =
        snapshot(&subordinate_mailbox, CursorCaptureMode::Separate, 0, 1);
    assert!(registry.attach_runner_with_generation(3, 101, subordinate_snapshot));
    assert!(registry.accepts_video_frame(2, primary_generation));
    let outcome = wire_outcome(&registry, 2, primary_generation, 7, 1);
    assert!(outcome.display_switched);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("target display presentation");
    assert!(matches!(
        update.stream,
        CursorStreamScope::Display { display_id: 2, .. }
    ));
    assert_eq!(update.effective_from_frame_seq, 1);
}

#[test]
fn rollback_and_non_separate_prepare_keep_retained_contracts() {
    let registry = registry("DXGI", true);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&registry, 1, &mailbox, CursorCaptureMode::Separate);
    let _ = wire(&registry, 1, generation, 1, 1);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    registry.set_requested_mode(CursorMode::DesktopLocal);
    let update = presentations(&registry.reannounce_all())
        .pop()
        .expect("rollback presentation");
    assert_eq!(update.epoch, 2);
    assert_eq!(update.requested_mode, CursorMode::DesktopLocal);
    assert_eq!(update.capture_mode, CursorCaptureMode::Separate);

    let mut coordinator = HostCursorCoordinator::new(
        CursorStreamScope::Display {
            display_id: 1,
            binding_generation: 4,
        },
        CursorMode::DesktopLocal,
        CursorBackendCapabilities::for_backend_label("DXGI"),
        false,
    );
    coordinator.set_peer_supports_cursor_presentation(true);
    coordinator.commit_capture_mode(
        CursorMode::DesktopLocal,
        CursorCaptureMode::Separate,
        1,
        false,
    );
    let obs = observation(31, true, CursorCaptureMode::Separate);
    let first = coordinator.prepare_state_update(&obs, false).unwrap();
    let second = coordinator.prepare_state_update(&obs, false).unwrap();
    assert!(coordinator.commit_state_update(&second));
    assert!(!coordinator.commit_state_update(&first));
    coordinator.commit_capture_mode(
        CursorMode::GameRelativeLocked,
        CursorCaptureMode::Excluded,
        2,
        false,
    );
    assert!(coordinator.prepare_state_update(&obs, true).is_none());
}

#[test]
fn profile_capability_and_privacy_accessors_reconcile() {
    assert!(peer_supports_cursor_presentation(FEAT_CURSOR_PRESENTATION));
    let registry = registry("DXGI", false);
    assert!(registry.requested_mode_changed(CursorMode::RemoteRendered));
    let planned = registry.plan_capture_mode_for(1, CursorMode::RemoteRendered);
    assert_eq!(planned, CursorCaptureMode::Separate);
    let (_, changed) = registry.prepare_display(2, CursorMode::RemoteRendered, "DXGI");
    assert!(changed);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&registry, 2, &mailbox, CursorCaptureMode::Separate);
    assert_eq!(registry.actual_capture_mode(2), CursorCaptureMode::Separate);
    assert_eq!(registry.runner_generation(2), Some(generation));
    assert!(registry.set_privacy_active(true));
    let _ = registry.set_peer_supports_cursor_presentation(true);
    registry.remove_display(2);
}
