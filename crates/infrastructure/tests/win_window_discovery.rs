//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowKind as Kind, DiscoveredWindowRect as Rect,
    NativeWindowHandle, WindowInstanceToken,
};
use nndesk_infrastructure::platform::win_window_discovery::classify::*;

/// 固定进程实例，只让各用例改变与判断有关的属性。
fn candidate(handle: u64, class: &str, left: i32) -> (Window, WindowHints) {
    let rect = Rect {
        x: left,
        y: -20,
        width: 400,
        height: 300,
    };
    (
        Window {
            window_id: 0,
            parent_window_id: None,
            token: WindowInstanceToken {
                handle: NativeWindowHandle(handle),
                pid: 42,
                process_create_time_100ns: 123,
                class_name: class.into(),
            },
            app_id: "demo".into(),
            title: "demo".into(),
            kind: Kind::Secondary,
            rect,
            client_rect: rect,
            dpi_scale_percent: 125,
            minimized: false,
            maximized: false,
            focused: false,
            z_order: 0,
        },
        WindowHints::default(),
    )
}

/// 置前不得交换主次身份，模态窗与独立次窗不能混淆。
#[test]
fn stable_main_secondary_and_owned_dialog() {
    let mut index = WindowIndex::default();
    let main = candidate(10, "Chrome", -50);
    let second = candidate(11, "Chrome", 100);
    let mut dialog = candidate(12, "Custom", 0);
    dialog.1.owner = Some(main.0.token.handle);
    dialog.1.owner_disabled = true;
    let first = index.reconcile(vec![main.clone(), second.clone(), dialog], 42);
    assert_eq!(
        first.iter().map(|window| window.kind).collect::<Vec<_>>(),
        [Kind::Main, Kind::Secondary, Kind::ModalDialog]
    );
    assert_eq!(first[2].parent_window_id, Some(first[0].window_id));
    let next = index.reconcile(vec![second, main], 42);
    assert_eq!(next[1].window_id, first[0].window_id);
    assert_eq!(next[1].kind, Kind::Main);
    assert_eq!(
        classify(&candidate(13, "#32770", 0).0, WindowHints::default()),
        Kind::ModalDialog
    );
}

/// 菜单优先使用显式 owner，无 owner 时按实际相交面积而非枚举顺序选择。
#[test]
fn popup_owner_wins_and_overlap_never_crosses_process() {
    let main = candidate(10, "App", -300);
    let second = candidate(11, "App", 50);
    let menu = candidate(12, "#32768", 40);
    let mut dropdown = candidate(13, "Dropdown", 40);
    dropdown.0.title.clear();
    dropdown.1.popup_style = true;
    dropdown.1.owner = Some(main.0.token.handle);
    let mut foreign = candidate(14, "#32768", 40);
    foreign.0.token.pid += 1;
    let list = WindowIndex::default().reconcile(vec![main, second, menu, dropdown, foreign], 42);
    assert_eq!(list[2].parent_window_id, Some(list[1].window_id));
    assert_eq!(list[3].kind, Kind::TransientPopup);
    assert_eq!(list[3].parent_window_id, Some(list[0].window_id));
    assert_eq!(list[4].parent_window_id, None);
}

/// 共享进程里的系统辅助窗也必须从候选集消失。
#[test]
fn filters_noise_and_cloaked_or_empty_windows() {
    let rect = candidate(1, "App", 0).0.rect;
    assert!(eligible("App", true, false, rect));
    for class in [
        "SysShadow",
        "SysDragImage",
        "IME",
        "MSCTFIME UI",
        "tooltips_class32",
        "WorkerW",
        "Progman",
        "Shell_TrayWnd",
    ] {
        assert!(!eligible(class, true, false, rect));
    }
    assert!(!eligible("App", true, true, rect));
    assert!(!eligible("App", false, false, rect));
    assert!(!eligible("App", true, false, Rect { width: 0, ..rect }));
}

/// 复用相同数值的句柄也不能继承旧授权或协议编号；短期遗漏在宽限内保持编号，超限后才换代。
#[test]
fn recycled_handle_gets_new_id_and_transient_omission_keeps_grace_id() {
    let mut index = WindowIndex::default();
    let original = candidate(10, "App", 0);
    let first = index.reconcile(vec![original.clone()], 42);
    let mut reused = original.clone();
    reused.0.token.pid += 1;
    assert!(!original.0.token.matches(&reused.0.token));
    reused.0.token.pid -= 1;
    reused.0.token.process_create_time_100ns += 1;
    assert!(!original.0.token.matches(&reused.0.token));
    let next = index.reconcile(vec![reused.clone()], 42);
    assert_ne!(next[0].window_id, first[0].window_id);

    let mut grace = WindowIndex::default();
    let kept = grace.reconcile_with_grace(vec![candidate(10, "App", 0)], 42, 2);
    assert!(grace.reconcile_with_grace(Vec::new(), 42, 2).is_empty());
    let returned = grace.reconcile_with_grace(vec![candidate(10, "App", 0)], 42, 2);
    assert_eq!(returned[0].window_id, kept[0].window_id);
    assert!(grace.reconcile_with_grace(Vec::new(), 42, 2).is_empty());
    assert!(grace.reconcile_with_grace(Vec::new(), 42, 2).is_empty());
    assert_eq!(grace.reconcile_with_grace(Vec::new(), 42, 2).len(), 0);
    let fresh = grace.reconcile_with_grace(vec![candidate(10, "App", 0)], 42, 2);
    assert_ne!(fresh[0].window_id, kept[0].window_id);
}

/// 在独立消息线程验证真实注册、主动唤醒与幂等退出，不需要创建可见窗口。
#[cfg(windows)]
#[test]
fn hooks_start_rescan_and_join() {
    use nndesk_application::{WindowDiscoveryPort, WindowLifecycleEvent};
    use nndesk_infrastructure::platform::WinWindowDiscoveryAdapter;
    let discovery = WinWindowDiscoveryAdapter::default();
    let mut subscription = discovery.subscribe().unwrap();
    subscription.request_rescan().unwrap();
    assert_eq!(
        subscription.recv_timeout(2000).unwrap(),
        Some(WindowLifecycleEvent::Changed)
    );
    subscription.shutdown().unwrap();
    subscription.shutdown().unwrap();
    assert!(subscription.request_rescan().is_err());
    discovery.subscribe().unwrap().shutdown().unwrap();
    discovery.enumerate("self", std::process::id()).unwrap();
}

/// 归属瞬态菜单命中父窗前台，模态、跨进程、隐藏/最小化及普通浮层都不得误抬父窗焦点。
#[test]
fn shared_foreground_policy_marks_parent_only_for_owned_transient_popup() {
    use nndesk_application::{ForegroundFacts, is_owned_effective_foreground};
    let facts = |handle, owner, pid, visible, minimized, class, popup, tool| ForegroundFacts {
        handle,
        owner,
        pid,
        visible,
        minimized,
        class_name: class,
        popup_style: popup,
        tool_or_no_activate: tool,
    };
    assert!(is_owned_effective_foreground(
        10,
        42,
        &facts(100, Some(10), 42, true, false, "#32768", false, false)
    ));
    assert!(is_owned_effective_foreground(
        10,
        42,
        &facts(101, Some(10), 42, true, false, "Popup", true, true)
    ));
    assert!(is_owned_effective_foreground(
        10,
        42,
        &facts(10, None, 42, true, false, "App", false, false)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(102, Some(10), 42, true, false, "#32770", true, true)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(103, Some(10), 43, true, false, "#32768", false, false)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(104, Some(10), 42, false, false, "#32768", false, false)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(105, Some(10), 42, true, true, "#32768", false, false)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(106, Some(11), 42, true, false, "#32768", false, false)
    ));
    assert!(!is_owned_effective_foreground(
        10,
        42,
        &facts(107, Some(10), 42, true, false, "Popup", true, false)
    ));
}

/// 进程快照必须区分系统枚举失败与真实空集，成功时包含当前进程供宿主校验真实快照格式。
#[cfg(windows)]
#[test]
fn running_snapshot_reports_process_enumeration_result() {
    let snapshot =
        nndesk_infrastructure::platform::win_apps::running::try_collect_windows_running_snapshot()
            .expect("EnumProcesses 快照应成功");
    assert!(
        snapshot
            .processes
            .iter()
            .any(|process| process.pid == std::process::id())
    );
}
