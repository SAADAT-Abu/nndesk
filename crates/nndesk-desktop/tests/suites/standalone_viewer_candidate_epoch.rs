//! 候选窗口回调必须携带其生成时的连接身份。
//! @author kongweiguang

use super::{
    Actor, Snapshot, Status, WindowState,
    bridge::{Bridge, Intent, Ticket},
    request_roots,
    routing::Router,
    take_unattached_siblings,
};
use nndesk_domain::{QuickAppLaunchMode, QuickLaunchApp, SessionId};
use nndesk_ui::StandaloneAppWindowBridge;
use tokio::sync::mpsc;

/// 构造同应用会话壳，复用生产状态转换以覆盖断线和重试流程。
fn window_state(shell: SessionId, app_id: &str) -> WindowState {
    let (sender, _) = mpsc::unbounded_channel();
    WindowState {
        app: QuickLaunchApp {
            id: uuid::Uuid::nil(),
            launch_mode: QuickAppLaunchMode::StandaloneApp,
            app_id: Some(app_id.into()),
            name: app_id.into(),
            executable_path: "C:\\app.exe".into(),
            args: Vec::new(),
            icon_key: None,
        },
        snapshot: Snapshot::default(),
        frames: None,
        ticket: None,
        paused_slot: None,
        request: None,
        request_reattach: true,
        candidate_request: None,
        candidates: Vec::new(),
        bridge: Bridge::new(shell, None, None, sender),
    }
}

/// 创建最小候选描述，候选编号仅作为当前请求的临时引用。
fn candidate(id: u64) -> nndesk_protocol::RemoteAppWindowDescriptor {
    nndesk_protocol::RemoteAppWindowDescriptor {
        window_id: id,
        parent_window_id: None,
        app_id: "a".into(),
        title: "candidate".into(),
        kind: nndesk_protocol::RemoteAppWindowKind::Main,
        x: 0,
        y: 0,
        width: 640,
        height: 480,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: true,
        stream_slot: None,
        generation: 1,
        state: nndesk_protocol::RemoteAppWindowState::PausedMinimized,
    }
}

#[test]
/// 重连后即使远端复用了窗口号，旧界面的选窗回调也不能冒充当前选择。
fn candidate_callbacks_keep_connection_identity() {
    let shell = SessionId::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let ticket = Ticket {
        connection_generation: 1,
        window_id: 0,
        generation: 0,
        stream_slot: None,
    };
    let old_bridge = Bridge::new(shell, Some(ticket), Some(10), sender.clone());
    let new_bridge = Bridge::new(
        shell,
        Some(Ticket {
            connection_generation: 2,
            ..ticket
        }),
        Some(11),
        sender,
    );
    old_bridge.select_candidate(42);
    new_bridge.select_candidate(42);

    let old = receiver.try_recv().expect("旧界面发送选窗回调");
    let new = receiver.try_recv().expect("新界面发送选窗回调");
    let Intent::Select(old_shell, old_request, old_window) = old else {
        panic!("旧回调必须为选窗意图");
    };
    let Intent::Select(new_shell, new_request, new_window) = new else {
        panic!("新回调必须为选窗意图");
    };
    assert_ne!(
        (old_shell, old_request, old_window),
        (new_shell, new_request, new_window),
        "跨连接的候选选择必须能够区分，不能只依靠窗口号"
    );
}

#[test]
/// 候选断线后旧副壳不能接替请求；根壳保留到用户显式重试。
fn expired_candidates_keep_root_without_automatic_retry() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let root = router.create_shell("a".into());
    let child = router.create_shell("a".into());
    let other = router.create_shell("b".into());
    let mut windows = std::collections::BTreeMap::from([
        (root, window_state(root, "a")),
        (child, window_state(child, "a")),
        (other, window_state(other, "b")),
    ]);
    windows
        .get_mut(&root)
        .unwrap()
        .set_candidates(10, vec![candidate(42)]);
    assert_eq!(
        take_unattached_siblings(&mut router, &mut windows, root),
        vec![child]
    );
    assert!(windows.get_mut(&root).unwrap().expire_candidates());
    assert!(matches!(
        windows[&root].snapshot.status,
        Status::LaunchFailed { .. }
    ));
    assert_eq!(request_roots(&windows), vec![(other, true)]);
    assert!(router.shell(root).is_some());
    assert!(router.shell(other).is_some());

    windows.remove(&other);
    assert!(request_roots(&windows).is_empty());
    assert_eq!(windows.get_mut(&root).unwrap().prepare_retry(), Some(true));
    assert_eq!(request_roots(&windows), vec![(root, true)]);
    assert_eq!(windows.get_mut(&root).unwrap().prepare_retry(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// 手动重连必须清掉旧连接编号，避免新连接复用时误过滤。
async fn revoke_clears_connection_scoped_state_for_manual_reconnect() {
    use super::Actor;
    use nndesk_infrastructure::DataDirLayout;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use tokio_util::sync::CancellationToken;

    let temp = tempfile::tempdir().unwrap();
    let layout = DataDirLayout::from_root(temp.path()).unwrap();
    let runtime =
        crate::runtime::DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
            .await
            .unwrap();
    let (sender, receiver) = mpsc::unbounded_channel();
    let (done, _) = tokio::sync::watch::channel(false);
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let shell = router.create_shell("a".into());
    assert!(router.attach(shell, 42));
    let mut state = window_state(shell, "a");
    state.snapshot.window_id = 42;
    state.snapshot.generation = 3;
    state.snapshot.quality_preset = nndesk_ui::AppWindowQualityPreset::High;
    state.paused_slot = Some(7);
    state.request = Some(9);
    state.request_reattach = false;
    let mut actor = Actor {
        runtime,
        device: nndesk_domain::DeviceId::new(),
        logical_id: SessionId::new(),
        generation: 1,
        sender,
        accepting: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        receiver,
        router,
        windows: BTreeMap::from([(shell, state)]),
        requests: HashMap::from([(9, shell)]),
        cancelled_requests: HashSet::from([10]),
        detached_windows: HashSet::from([42]),
        requested_icons: HashSet::from(["C:\\app.exe".into()]),
        supports_icons: true,
        next_request: 10,
        cancel: CancellationToken::new(),
        done,
        profile: nndesk_domain::StreamProfile::balanced(),
        hard_pauses: BTreeMap::new(),
        pending_activation: None,
    };

    actor.revoke_bindings();
    assert!(actor.detached_windows.is_empty());
    assert!(actor.cancelled_requests.is_empty());
    assert!(actor.requested_icons.is_empty());
    assert!(!actor.supports_icons);
    let state = &actor.windows[&shell];
    assert_eq!(state.paused_slot, None);
    assert_eq!(state.snapshot.window_id, 0);
    assert_eq!(state.snapshot.generation, 0);
    assert!(state.request_reattach);
    let mut another = window_state(SessionId::new(), "b").app;
    another.name = "another".into();
    let second_shell = actor.add(another);
    assert_eq!(
        actor.windows[&second_shell].snapshot.quality_preset,
        nndesk_ui::AppWindowQualityPreset::High
    );

    let queued = window_state(SessionId::new(), "c").app;
    actor.sender.send(Intent::Launch(queued.clone())).unwrap();
    actor.end_revoked("远端已撤权".into());
    assert!(!actor.accepting.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(actor.windows.len(), 3);
    assert!(actor.windows.values().all(|state| matches!(
        &state.snapshot.status,
        Status::SessionEnded { message } if message.contains("远端已撤权")
    )));
    let session = super::Session {
        sender: actor.sender.clone(),
        accepting: actor.accepting.clone(),
        cancel: CancellationToken::new(),
        done: tokio::sync::watch::channel(false).1,
    };
    assert!(session.launch(queued).is_err());
}

/// 构造带多个已绑定流壳的测试 Actor，供激活替换、回滚和代次退休回归复用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_activation_supersedes_reverts_and_retires_on_generation() {
    use nndesk_infrastructure::DataDirLayout;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use tokio_util::sync::CancellationToken;

    let temp = tempfile::tempdir().unwrap();
    let layout = DataDirLayout::from_root(temp.path()).unwrap();
    let runtime =
        crate::runtime::DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
            .await
            .unwrap();
    let (sender, receiver) = mpsc::unbounded_channel();
    let (done, _) = tokio::sync::watch::channel(false);
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    // 直接创建并绑定两个独立壳，固定窗口号与代次，避免依赖随机壳编号。
    let shell_a = router.create_shell("a".into());
    let shell_b = router.create_shell("b".into());
    assert!(router.attach(shell_a, 7));
    assert!(router.attach(shell_b, 8));
    let make_state = |shell: SessionId, window_id: u64, sender: &mpsc::UnboundedSender<Intent>| {
        let mut state = window_state(shell, "app");
        state.snapshot.status = Status::Streaming;
        state.snapshot.window_id = window_id;
        state.snapshot.stream_slot = Some(window_id as u16);
        state.snapshot.generation = 1;
        state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
        state.bridge = Bridge::new(shell, None, None, sender.clone());
        state
    };
    let state_a = make_state(shell_a, 7, &sender);
    let state_b = make_state(shell_b, 8, &sender);
    let mut actor = Actor {
        runtime,
        device: nndesk_domain::DeviceId::new(),
        logical_id: SessionId::new(),
        generation: 1,
        sender,
        accepting: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        receiver,
        router,
        windows: BTreeMap::from([(shell_a, state_a), (shell_b, state_b)]),
        requests: HashMap::new(),
        cancelled_requests: HashSet::new(),
        detached_windows: HashSet::new(),
        requested_icons: HashSet::new(),
        supports_icons: false,
        next_request: 0,
        cancel: CancellationToken::new(),
        done,
        profile: nndesk_domain::StreamProfile::balanced(),
        hard_pauses: BTreeMap::new(),
        pending_activation: None,
    };

    actor.begin_pending_activation(shell_a, 7, 1);
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Activating
    );
    assert!(actor.pending_activation.is_some_and(|p| p.shell == shell_a));

    let transition = actor.begin_pending_activation(shell_b, 8, 1);
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Background,
        "B 覆盖 A 时旧壳必须退出激活态"
    );
    assert_eq!(
        actor.windows[&shell_b].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Activating
    );
    assert!(actor.pending_activation.is_some_and(|p| p.shell == shell_b));

    // 写入失败回滚必须恢复旧待确认目标及两个壳的原控制态。
    actor.rollback_pending_activation(transition);
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Activating
    );
    assert_eq!(
        actor.windows[&shell_b].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Background
    );
    assert!(actor.pending_activation.is_some_and(|p| p.shell == shell_a));

    // A 待确认 → B 待确认 → B 被拒绝 → 再次选择 A 必须重新激活 A。
    actor.begin_pending_activation(shell_b, 8, 1);
    {
        let state = actor.windows.get_mut(&shell_b).unwrap();
        assert!(super::state::apply_soft_pause(
            &mut state.snapshot,
            1,
            nndesk_protocol::AppWindowPauseReason::Occluded,
            true,
        ));
        assert_eq!(
            state.snapshot.control_state,
            nndesk_ui::AppWindowControlState::Blocked(
                nndesk_ui::AppWindowInputBlock::ObstructionPersistent
            )
        );
    }
    actor.clear_pending_target(shell_b, 8, 1);
    assert!(actor.pending_activation.is_none());
    actor.begin_pending_activation(shell_a, 7, 1);
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Activating
    );
    assert!(actor.pending_activation.is_some_and(|p| p.shell == shell_a));

    // 激活命令写入失败必须回滚本次待确认目标与乐观 Activating 控制态。
    let ticket = Ticket {
        connection_generation: 1,
        window_id: 7,
        generation: 1,
        stream_slot: Some(7),
    };
    actor.windows.get_mut(&shell_a).unwrap().ticket = Some(ticket);
    {
        let state = actor.windows.get_mut(&shell_a).unwrap();
        state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
    }
    actor.pending_activation = None;
    assert!(
        !actor
            .write_activation_command(
                shell_a,
                ticket,
                nndesk_protocol::RemoteAppWindowCommand::Focus,
                std::future::ready(Err(nndesk_application::AppError::Transport(
                    "write failed".into()
                ))),
            )
            .await
    );
    assert!(actor.pending_activation.is_none());
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Background,
        "写入失败不得残留乐观激活态"
    );

    actor.begin_pending_activation(shell_a, 7, 1);
    // Restore G1 → G2 干净换代时退休旧待确认目标，旧超时不得再影响新代次。
    actor.windows.get_mut(&shell_a).unwrap().snapshot.generation = 2;
    actor
        .windows
        .get_mut(&shell_a)
        .unwrap()
        .snapshot
        .control_state = nndesk_ui::AppWindowControlState::Activating;
    actor.retire_pending_generation(shell_a, 7, 2);
    assert!(actor.pending_activation.is_none());
    assert_eq!(
        actor.windows[&shell_a].snapshot.control_state,
        nndesk_ui::AppWindowControlState::Background
    );
}
