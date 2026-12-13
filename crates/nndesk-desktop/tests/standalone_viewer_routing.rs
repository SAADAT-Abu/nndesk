//! 独立窗口路由以完整目录和连接代次为准。
//! @author kongweiguang

#[path = "../src/standalone_viewer/routing.rs"]
mod routing;

use nndesk_protocol::{RemoteAppWindowDescriptor, RemoteAppWindowKind, RemoteAppWindowState};
use routing::{Binding, Router};

/// 构造一条最小可用目录记录，其他视觉元数据不参与路由判定。
fn window(id: u64, app: &str) -> RemoteAppWindowDescriptor {
    RemoteAppWindowDescriptor {
        window_id: id,
        parent_window_id: None,
        app_id: app.into(),
        title: String::new(),
        kind: RemoteAppWindowKind::Main,
        x: 0,
        y: 0,
        width: 640,
        height: 480,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: true,
        stream_slot: Some(3),
        generation: 1,
        state: RemoteAppWindowState::Streaming,
    }
}

#[test]
/// 同一个远端编号重连后必须重新选窗，旧帧和旧绑定不能恢复输入。
fn reconnect_invalidates_old_bindings_but_keeps_shell() {
    let mut router = Router::default();
    let shell = router.create_shell("app".into());
    assert!(router.begin_connection(1));
    assert!(router.attach(shell, 10));
    router.reconcile(&[window(10, "app")]);
    let old = Binding {
        connection_generation: 1,
        window_id: 10,
        stream_slot: 3,
        generation: 1,
    };
    assert_eq!(router.bind(old), Some(shell));
    assert!(router.begin_connection(2));
    assert_eq!(router.find_app("app"), Some(shell));
    assert_eq!(router.frame_binding(1, 3), None);
    assert_eq!(router.bind(old), None);
    assert!(router.shell(shell).unwrap().remote_id.is_none());
    assert!(router.attach(shell, 10));
}

#[test]
/// 快照移除只回收对应壳，其余窗口及槽位保持有效。
fn full_catalog_removes_only_missing_shells() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let (created, _) = router.reconcile(&[window(1, "a"), window(2, "b")]);
    assert_eq!(created.len(), 2);
    let binding = Binding {
        connection_generation: 1,
        window_id: 2,
        stream_slot: 3,
        generation: 1,
    };
    let second = router.bind(binding).unwrap();
    assert_eq!(router.shell_for_window(2), Some(second));
    let (_, removed) = router.reconcile(&[window(2, "b")]);
    assert_eq!(removed.len(), 1);
    assert_eq!(router.frame_binding(1, 3), Some((second, binding)));
    router.remove(second);
    assert!(router.is_empty());
}

#[test]
/// 暂停和换代要撤销已发布的槽映射，槽号冲突不能偷取其他窗口。
fn slot_revocation_and_conflict_are_isolated() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let mut second_window = window(2, "b");
    second_window.generation = 2;
    router.reconcile(&[window(1, "a"), second_window]);
    let binding = Binding {
        connection_generation: 1,
        window_id: 1,
        stream_slot: 3,
        generation: 1,
    };
    assert!(router.bind(binding).is_some());
    assert!(
        router
            .bind(Binding {
                window_id: 2,
                ..binding
            })
            .is_none()
    );
    router.unbind(1);
    assert_eq!(router.frame_binding(1, 3), None);
    assert!(
        router
            .bind(Binding {
                window_id: 2,
                generation: 2,
                ..binding
            })
            .is_none()
    );
}

#[test]
/// 重连只能按应用重用仍存在的窗口壳，远端编号必须来自新会话的目录。
fn reconnect_reuses_surviving_app_shells() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let (shells, _) = router.reconcile(&[window(1, "a"), window(2, "a")]);
    assert_eq!(shells.len(), 2);
    router.remove(shells[0]);
    assert!(router.begin_connection(2));
    assert_eq!(router.find_app("a"), Some(shells[1]));
    assert!(router.attach(shells[1], 30));
    let (created, removed) = router.reconcile(&[window(30, "a"), window(31, "a")]);
    assert_eq!(created.len(), 1);
    assert!(removed.is_empty());
    assert_eq!(router.shell_for_window(30), Some(shells[1]));
}

#[test]
/// 同连接停用过的槽号不能再承接不同代次，否则迟到的视频帧可能串窗。
fn retired_slot_is_reusable_only_after_reconnect() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    router.reconcile(&[window(1, "a")]);
    let first = Binding {
        connection_generation: 1,
        window_id: 1,
        stream_slot: 3,
        generation: 1,
    };
    assert!(router.bind(first).is_some());
    router.unbind(1);
    assert!(router.bind(first).is_none());
    assert!(router.begin_connection(2));
    let shell = router.find_app("a").unwrap();
    assert!(router.attach(shell, 1));
    router.reconcile(&[window(1, "a")]);
    assert!(
        router
            .bind(Binding {
                connection_generation: 2,
                ..first
            })
            .is_some()
    );
}

#[test]
/// 远端关闭后重新打开沿用本地壳，但不能继续使用旧窗口编号。
fn relaunch_keeps_shell_and_revokes_old_window() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let (shells, _) = router.reconcile(&[window(1, "a")]);
    let shell = shells[0];
    assert_eq!(router.detach(shell), Some(1));
    assert_eq!(router.shell_for_window(1), None);
    assert!(router.attach(shell, 2));
    assert_eq!(router.shell_for_window(2), Some(shell));
}

#[test]
/// 相同应用重复点击找到既有壳；关闭最后一个壳后会话才可回收。
fn repeated_app_focus_and_last_window_cleanup() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let first = router.create_shell("same-app".into());
    assert_eq!(router.find_app("same-app"), Some(first));
    let second = router.create_shell("another-app".into());
    router.remove(first);
    assert!(!router.is_empty());
    router.remove(second);
    assert!(router.is_empty());
}

#[test]
/// 重附着根请求失败或取消只回收同应用未绑定的旧壳，其他应用继续运行。
fn failed_root_identifies_only_unattached_siblings() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    let (shells, _) = router.reconcile(&[window(1, "a"), window(2, "a"), window(3, "b")]);
    let root = router.shell_for_window(1).unwrap();
    let sibling = router.shell_for_window(2).unwrap();
    let other = router.shell_for_window(3).unwrap();
    assert_eq!(shells.len(), 3);
    assert!(router.begin_connection(2));
    assert_eq!(router.unattached_siblings(root), vec![sibling]);
    for shell in router.unattached_siblings(root) {
        router.remove(shell);
    }
    assert!(router.shell(root).is_some());
    assert!(router.shell(other).is_some());
    router.remove(root);
    assert!(!router.is_empty());
}

#[test]
/// 目录出现旧窗口号时，未获选择的旧壳不能按编号或顺序被新窗口复用。
fn reconnect_never_reuses_an_unselected_old_shell() {
    let mut router = Router::default();
    assert!(router.begin_connection(1));
    router.reconcile(&[window(1, "a"), window(2, "a"), window(3, "b")]);
    let root = router.shell_for_window(1).unwrap();
    let old_child = router.shell_for_window(2).unwrap();
    let other = router.shell_for_window(3).unwrap();
    assert!(router.begin_connection(2));
    assert!(router.attach(root, 1));
    let (created, removed) = router.reconcile(&[window(1, "a"), window(2, "a")]);
    assert!(removed.contains(&old_child));
    assert!(created.contains(&router.shell_for_window(2).unwrap()));
    assert_ne!(router.shell_for_window(2), Some(old_child));
    assert!(router.shell(other).is_some());
}
