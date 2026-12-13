//! @author kongweiguang

use nndesk_application::{
    ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind,
    DiscoveredWindowRect as Rect, NativeWindowHandle, WindowInstanceToken,
    host::standalone_app::{LAUNCH_TIMEOUT_MS, LaunchBook, MAX_LIVE_APP_STREAMS, WindowSession},
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowState as State,
};

/// 编号故意不同于原生句柄，锁定会话映射语义。
fn window(id: u64) -> Window {
    let rect = Rect {
        x: -800,
        y: 20,
        width: 701,
        height: 501,
    };
    Window {
        window_id: id,
        parent_window_id: None,
        token: WindowInstanceToken {
            handle: NativeWindowHandle(1000 + id),
            pid: 30,
            process_create_time_100ns: 20,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: id.to_string(),
        kind: Kind::Main,
        rect,
        client_rect: rect,
        dpi_scale_percent: 125,
        minimized: false,
        maximized: false,
        focused: false,
        z_order: 0,
    }
}

/// 快速拖动只允许最终尺寸通过控制队列，不把预览写入宿主账本。
#[test]
fn resize_coalesces_to_commit() {
    let forwarded = (1..=200)
        .map(|width| Message::AppWindowCommand {
            window_id: 7,
            generation: 3,
            command: nndesk_protocol::RemoteAppWindowCommand::Resize {
                width,
                height: 600,
                commit: width == 200,
            },
        })
        .filter(|message| !nndesk_application::host::standalone_app::resize_preview(message))
        .collect::<Vec<_>>();
    assert!(matches!(
        forwarded.as_slice(),
        [Message::AppWindowCommand {
            command: nndesk_protocol::RemoteAppWindowCommand::Resize {
                width: 200,
                commit: true,
                ..
            },
            ..
        }]
    ));
}

/// WGC 与外框不一致时重新分槽，但点击坐标系必须保持不变。
#[test]
fn capture_surface_is_not_the_click_rect() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.surface_changed(1, 720, 510);
    let messages = session.reconcile([window(1)]);
    assert!(matches!(
        messages[1],
        Message::AppWindowStreamBound {
            width: 720,
            height: 510,
            stream_slot: 2,
            ..
        }
    ));
    assert_eq!(session.bound(1, 2, 2).unwrap().rect.width, 701);
    assert!(session.reconcile([window(1)]).is_empty());
}

/// 取消一个等待者不撤销启动许可，不影响另一个等待者。
#[test]
fn launch_once_cancel_one_and_timeout() {
    let mut book = LaunchBook::default();
    assert!(book.begin(1, "app", None, false, 0));
    assert!(!book.begin(1, "app", None, false, 0));
    assert!(!book.begin(2, "app", None, false, 0));
    assert!(matches!(
        book.cancel(1),
        Some(Message::AppLaunchResult {
            status: Launch::Cancelled,
            ..
        })
    ));
    assert!(!book.begin(3, "app", None, false, 100));
    assert!(book.poll("app", &[], LAUNCH_TIMEOUT_MS - 1).is_empty());
    assert!(matches!(
        book.poll("app", &[], LAUNCH_TIMEOUT_MS).as_slice(),
        [Message::AppLaunchResult {
            request_id: 2,
            status: Launch::Failed,
            ..
        }]
    ));
    assert!(matches!(
        book.poll("app", &[window(1)], LAUNCH_TIMEOUT_MS + 1)
            .as_slice(),
        [Message::AppLaunchResult {
            request_id: 3,
            status: Launch::StartedAndAttached,
            ..
        }]
    ));
    assert!(!book.begin(1, "app", None, false, 20000));
}

/// 选择必须来自已验证快照，线缆传入真实 HWND 也不能直接附着。
#[test]
fn single_multiple_and_explicit_attach() {
    let mut book = LaunchBook::default();
    let windows = [window(1), window(2)];
    assert!(!book.begin(1, "app", None, true, 0));
    assert!(matches!(
        book.poll("app", &windows[..1], 1).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Attached,
            ..
        }]
    ));
    assert!(!book.begin(2, "app", None, true, 0));
    assert!(
        matches!(book.poll("app",&windows,1).as_slice(),[Message::AppLaunchResult{status:Launch::MultipleCandidates,windows,..}] if windows.len()==2)
    );
    assert!(!book.begin(3, "app", Some(2), true, 0));
    assert!(
        matches!(book.poll("app",&windows,1).as_slice(),[Message::AppLaunchResult{status:Launch::Attached,windows,..}] if windows[0].window_id==2)
    );
    assert!(!book.begin(4, "app", Some(1002), false, 0));
    assert!(matches!(
        book.poll("app", &windows, 1).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
}

/// 代次只因有效绑定变化更新，标题变化不干扰解码器。
#[test]
fn resize_invalidates_input_and_detach_excludes_rediscovery() {
    let mut session = WindowSession::default();
    let mut windows = [window(1), window(2)];
    let initial = session.reconcile(windows.clone());
    assert!(matches!(
        initial[1],
        Message::AppWindowStreamBound {
            stream_slot: 1,
            generation: 1,
            width: 702,
            height: 502,
            ..
        }
    ));
    assert!(session.bound(1, 1, 1).is_some());
    assert!(session.bound(2, 1, 1).is_none());
    assert!(session.bound(1, 2, 1).is_none());
    assert!(session.bound(1, 1, 2).is_none());
    windows[0].title = "changed".into();
    assert_eq!(session.reconcile(windows.clone()).len(), 1);
    windows[0].rect.width = 900;
    session.reconcile(windows.clone());
    assert!(session.bound(1, 1, 1).is_none());
    assert!(session.bound(1, 3, 3).is_some());
    session.detach(1);
    session.reconcile(windows.clone());
    assert!(session.bound(2, 2, 2).is_some());
    assert!(session.reconcile(windows).is_empty());
    assert_eq!(session.catalog().count(), 1);
}

/// 最小化让出名额，聚焦唤醒时淘汰最久未用而非任意后台窗口。
#[test]
fn lru_budget_minimize_resume_and_fair_share() {
    let mut windows = (1..=5).map(window).collect::<Vec<_>>();
    windows[0].focused = true;
    let mut session = WindowSession::default();
    for id in 1..=4 {
        session.focus(id);
    }
    let messages = session.reconcile(windows.clone());
    assert_eq!(
        session
            .catalog()
            .filter(|item| item.stream_slot.is_some())
            .count(),
        MAX_LIVE_APP_STREAMS
    );
    assert!(messages.iter().any(|msg| matches!(
        msg,
        Message::AppWindowPauseNotice {
            window_id: 5,
            reason: Pause::BudgetSuspended,
            ..
        }
    )));
    assert_eq!(session.budget(1, 12000, 60), (3000, 60));
    assert_eq!(session.budget(3, 12000, 60), (3000, 15));
    session.focus(5);
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 2 && item.state == State::PausedBudget)
    );
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 5 && item.stream_slot == Some(5))
    );
    windows[4].minimized = true;
    let messages = session.reconcile(windows);
    assert!(messages.iter().any(|msg| matches!(
        msg,
        Message::AppWindowPauseNotice {
            window_id: 5,
            reason: Pause::Minimized,
            ..
        }
    )));
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 2 && item.stream_slot == Some(6))
    );
}

/// 弹出菜单只参与合成，模态框和副窗各有独立流，单路故障不重置兄弟窗口。
#[test]
fn lifecycle_and_isolated_failure() {
    let mut session = WindowSession::default();
    let mut windows = [window(1), window(2), window(3), window(4)];
    windows[1].kind = Kind::ModalDialog;
    windows[2].kind = Kind::Secondary;
    windows[3].kind = Kind::TransientPopup;
    session.reconcile(windows.clone());
    assert_eq!(session.catalog().count(), 3);
    session.pause(2, Pause::CaptureError);
    session.reconcile(windows.clone());
    assert!(session.bound(1, 1, 1).is_some());
    assert!(session.bound(3, 3, 3).is_some());
    assert!(session.bound(2, 2, 2).is_none());
    session.reconcile([windows[0].clone()]);
    assert_eq!(session.budget(1, 12000, 60).0, 12000);
}
