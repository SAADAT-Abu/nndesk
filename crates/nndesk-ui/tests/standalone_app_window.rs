//! 独立窗口控制面回归，不需要启动图形事件循环或连接主机。
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_application::{KeyState, MouseButton, NormalizedCoord};
use nndesk_ui::{
    AppWindowInputEvent as Input, AppWindowPauseReason as Pause, AppWindowQualityPreset, ScaleMode,
    StandaloneAppWindowBridge, StandaloneAppWindowSnapshot as Snapshot,
    StandaloneAppWindowStatus as Status, ViewportGeometry,
    app_window::{ResizeSync, WindowInteraction},
};

#[derive(Default)]
struct Recorder {
    inputs: Mutex<Vec<Input>>,
    candidates: Mutex<Vec<u64>>,
    closes: AtomicUsize,
    focus_calls: AtomicUsize,
    keyframe_calls: AtomicUsize,
}

impl Recorder {
    /// 逐阶段消费事件，确保重复释放不会被最终状态掩盖。
    fn take(&self) -> Vec<Input> {
        std::mem::take(&mut *self.inputs.lock().unwrap())
    }
}

impl StandaloneAppWindowBridge for Recorder {
    /// 记录实际出站序列，而非只检查界面布尔值。
    fn send_input(&self, event: Input) {
        self.inputs.lock().unwrap().push(event);
    }
    /// 快照变化本身不应触发本地尺寸意图。
    fn request_resize(&self, _: u32, _: u32, _: bool) {
        panic!("意外调整尺寸");
    }
    /// 仅记录激活请求次数，由用例断言只在显式本地边沿发生。
    fn request_focus(&self) {
        self.focus_calls.fetch_add(1, Ordering::SeqCst);
    }
    /// 首帧重试只请求关键帧，不得触发焦点激活。
    fn request_keyframe(&self) {
        self.keyframe_calls.fetch_add(1, Ordering::SeqCst);
    }
    /// 最小化不得自动还原。
    fn request_restore_window(&self) {
        panic!("自动还原窗口");
    }
    /// 恢复原尺寸必须由菜单确认。
    fn request_restore_original_bounds(&self) {
        panic!("自动恢复原尺寸");
    }
    /// 遥测刷新不能改写编码预设。
    fn set_quality_preset(&self, _: AppWindowQualityPreset) {
        panic!("自动切换画质");
    }
    /// 剪贴板授权必须由用户触发。
    fn set_clipboard_enabled(&self, _: bool) {
        panic!("自动切换剪贴板");
    }
    /// 冲突不允许自动抢占已有连接。
    fn reconnect(&self) {
        panic!("自动重连");
    }
    /// 应用退出不能触发隐式重启。
    fn relaunch(&self) {
        panic!("自动重启");
    }
    /// 多窗口场景不得替用户选择。
    fn select_candidate(&self, window_id: u64) {
        self.candidates.lock().unwrap().push(window_id);
    }
    /// 关闭窗口不等于取消启动。
    fn cancel_launch(&self) {
        panic!("自动取消启动");
    }
    /// 原生关闭与析构可能连续到达，应只解绑一次。
    fn detach_and_close(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

/// 旧候选回调即使编号相同也不得落到新的启动请求。
#[test]
fn stale_candidate_callback_cannot_select_new_bridge() {
    let (mut view, old) = setup();
    let status = Status::SelectCandidate {
        app_name: "应用".into(),
        candidates: vec![nndesk_ui::app_window::AppWindowCandidate {
            window_id: 7,
            title: "窗口".into(),
        }],
    };
    view.apply_snapshot(snapshot(status.clone()));
    let old_bridge: Arc<dyn StandaloneAppWindowBridge> = old.clone();
    let next = Arc::new(Recorder::default());
    let next_bridge: Arc<dyn StandaloneAppWindowBridge> = next.clone();
    assert!(view.replace_bridge(next_bridge.clone()));
    view.apply_snapshot(snapshot(status));
    assert!(!view.select_candidate_from(&old_bridge, 7));
    assert!(old.candidates.lock().unwrap().is_empty());
    assert!(next.candidates.lock().unwrap().is_empty());
    assert!(view.select_candidate_from(&next_bridge, 7));
    assert_eq!(*next.candidates.lock().unwrap(), [7]);
}

/// 使用真实的非空窗口绑定，便于独立变更代次模拟槽位复用。
fn snapshot(status: Status) -> Snapshot {
    let control_state = if status == Status::Streaming {
        nndesk_ui::AppWindowControlState::Ready
    } else {
        nndesk_ui::AppWindowControlState::Background
    };
    Snapshot {
        status,
        window_id: 14,
        stream_slot: Some(3),
        generation: 1,
        control_state,
        ..Snapshot::default()
    }
}

/// 输入统一走桥，便于断言门禁外没有网络意图。
fn input() -> Input {
    Input::Text {
        text: "测试".into(),
    }
}

/// 初始化为已获焦但尚未呈现的本地窗口。
fn setup() -> (WindowInteraction, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let mut interaction = WindowInteraction::new(Snapshot::default(), recorder.clone());
    interaction.set_focused(true);
    (interaction, recorder)
}

/// 重连即使复用相同窗口和槽位，也必须释放旧桥并等待新首帧。
#[test]
fn replacing_bridge_revokes_the_old_presentation() {
    let (mut view, old) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let old_presentation = view.presentation().unwrap();
    old_presentation.mark_painted();
    assert!(view.accepts_input());
    let next = Arc::new(Recorder::default());
    assert!(view.replace_bridge(next.clone()));
    assert_eq!(old.take(), [Input::ReleaseAllModifiers]);
    old_presentation.mark_painted();
    view.send_input(input());
    assert!(next.take().is_empty());
    view.presentation().unwrap().mark_painted();
    view.send_input(input());
    assert_eq!(next.take(), [input()]);
}

/// 首帧前禁止输入，遥测刷新不打断已呈现的流，旧代次迟到绘制无效。
#[test]
fn presentation_is_scoped_to_the_binding() {
    let (mut view, recorder) = setup();
    view.send_input(input());
    assert!(view.presentation().is_none());
    view.apply_snapshot(snapshot(Status::Streaming));
    view.send_input(input());
    assert!(recorder.take().is_empty());
    let old = view.presentation().unwrap();
    old.mark_painted();
    let mut next = snapshot(Status::Streaming);
    next.fps = Some(61);
    assert!(!view.apply_snapshot(next.clone()));
    view.send_input(input());
    assert_eq!(recorder.take(), [input()]);
    next.generation += 1;
    assert!(view.apply_snapshot(next));
    old.mark_painted();
    view.send_input(input());
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
}

/// 每种暂停、重连与终止原因都必须清空旧许可且无自动恢复副作用。
#[test]
fn blocked_states_require_a_fresh_presentation() {
    let (mut view, recorder) = setup();
    let pauses = [
        Pause::Minimized,
        Pause::Occluded,
        Pause::FocusLost,
        Pause::Locked,
        Pause::UacOrSecureDesktop,
        Pause::BudgetSuspended,
        Pause::CaptureError,
    ];
    for status in pauses
        .map(|reason| Status::Paused {
            reason,
            can_restore: true,
        })
        .into_iter()
        .chain([
            Status::Reconnecting {
                attempt: 1,
                max_attempts: 3,
            },
            Status::RemoteClosed {
                app_name: "微信".into(),
            },
            Status::Conflict {
                message: "已有桌面".into(),
            },
            Status::UpgradeRequired {
                message: "版本不支持".into(),
            },
            Status::Failed {
                message: "连接中断".into(),
            },
            Status::LaunchFailed {
                message: "打开失败".into(),
            },
            Status::Launching {
                app_name: "微信".into(),
                can_cancel: true,
            },
            Status::SelectCandidate {
                app_name: "微信".into(),
                candidates: vec![],
            },
        ])
    {
        view.apply_snapshot(snapshot(Status::Streaming));
        assert!(!view.accepts_input());
        view.presentation().unwrap().mark_painted();
        assert!(view.accepts_input());
        view.apply_snapshot(snapshot(status));
        assert!(view.presentation().is_none());
        view.send_input(input());
        assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    }
    assert_eq!(recorder.closes.load(Ordering::SeqCst), 0);
}

/// 常规点击不得请求焦点换代，按下和释放必须落在同一绑定。
#[test]
fn ordinary_click_preserves_binding_without_focus_request() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let pos = NormalizedCoord::from_unit_f32(0.5, 0.5);
    assert!(!view.press_button(pos, MouseButton::Left));
    view.presentation().unwrap().mark_painted();
    assert!(view.press_button(pos, MouseButton::Left));
    view.send_input(Input::Button {
        pos,
        button: MouseButton::Left,
        state: KeyState::Released,
    });
    assert_eq!(
        recorder.take(),
        [
            Input::Button {
                pos,
                button: MouseButton::Left,
                state: KeyState::Pressed
            },
            Input::Button {
                pos,
                button: MouseButton::Left,
                state: KeyState::Released
            },
        ]
    );
}

/// 失焦与菜单覆盖必须释放按键；本地关闭不得重复解绑或重启远端应用。
#[test]
fn blur_overlay_and_close_are_input_barriers() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    view.presentation().unwrap().mark_painted();
    view.set_menu_open(true);
    view.send_input(input());
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    view.set_menu_open(false);
    view.send_input(input());
    view.set_focused(false);
    view.set_focused(false);
    view.send_input(input());
    assert_eq!(recorder.take(), [input(), Input::ReleaseAllModifiers]);
    view.set_focused(true);
    view.close();
    view.close();
    view.send_input(input());
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    assert_eq!(recorder.closes.load(Ordering::SeqCst), 1);
}

/// 本地主动拖动只提交最后一帧尺寸，预览回执不能吃掉最终提交。
#[test]
fn coalesces_drag_and_commits_once() {
    let mut resize = ResizeSync::default();
    let remote = (1024, 768);
    assert!(!resize.observe(remote, remote));
    for width in 1100..=1300 {
        assert!(resize.observe((width, 800), remote));
    }
    let last = (1300, 800);
    assert_eq!(resize.preview(), Some(last));
    assert!(!resize.observe(last, last));
    assert_eq!(resize.commit(), Some(last));
    assert_eq!(resize.commit(), None);
}

/// 首次布局、零尺寸最小化和远端主动改变尺寸均不应形成反馈环。
#[test]
fn suppresses_remote_echo_and_initial_layout() {
    let mut resize = ResizeSync::default();
    assert!(!resize.observe((960, 540), (1920, 1080)));
    assert!(!resize.observe((0, 0), (1920, 1080)));
    assert!(!resize.observe((1280, 720), (1280, 720)));
    assert!(!resize.observe((1280, 720), (1024, 768)));
    assert_eq!(resize.preview(), None);
    assert_eq!(resize.commit(), None);
}

/// 捕获许可观察者必须随焦点、菜单、首帧呈现与关闭同步，供 RemoteApp 原生键盘钩子精确启用。
#[test]
fn capture_observer_tracks_accepts_input_transitions() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let recorder = Arc::new(Recorder::default());
    let mut view = WindowInteraction::new(Snapshot::default(), recorder);
    let observed = Rc::new(RefCell::new(Vec::<bool>::new()));
    let sink = Rc::clone(&observed);
    view.set_capture_observer(Rc::new(move |allowed| {
        sink.borrow_mut().push(allowed);
    }));
    assert_eq!(&*observed.borrow(), &[false]);

    view.set_focused(true);
    view.apply_snapshot(snapshot(Status::Streaming));
    assert_eq!(
        observed.borrow().last().copied(),
        Some(false),
        "首帧未呈现前禁止捕获"
    );
    view.presentation().unwrap().mark_painted();
    view.sync_capture_observer();
    assert_eq!(observed.borrow().last().copied(), Some(true));

    view.set_menu_open(true);
    assert_eq!(observed.borrow().last().copied(), Some(false));
    view.set_menu_open(false);
    assert_eq!(observed.borrow().last().copied(), Some(true));
    view.set_focused(false);
    assert_eq!(observed.borrow().last().copied(), Some(false));
    view.close();
    assert_eq!(observed.borrow().last().copied(), Some(false));
}

/// 软控制态切换保留绘制许可与纹理，只在离开 Ready 时释放一次输入。
#[test]
fn soft_control_state_preserves_presentation_and_releases_once() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let painted = view.presentation().unwrap();
    painted.mark_painted();
    assert!(view.accepts_input());
    let mut blocked = snapshot(Status::Streaming);
    blocked.control_state =
        nndesk_ui::AppWindowControlState::Blocked(nndesk_ui::AppWindowInputBlock::FocusLost);
    assert!(!view.apply_snapshot(blocked.clone()));
    assert!(!view.accepts_input());
    assert!(
        view.presentation()
            .is_some_and(|current| current.same_generation(&painted))
    );
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    // 同一阻塞态的遥测刷新不能重复释放。
    assert!(!view.apply_snapshot(blocked));
    assert!(recorder.take().is_empty());
    let mut occluded = snapshot(Status::Streaming);
    occluded.control_state =
        nndesk_ui::AppWindowControlState::Blocked(nndesk_ui::AppWindowInputBlock::Occluded);
    assert!(!view.apply_snapshot(occluded));
    assert!(recorder.take().is_empty());
    view.apply_snapshot(snapshot(Status::Streaming));
    assert!(view.accepts_input());
    assert!(
        view.presentation()
            .is_some_and(|current| current.same_generation(&painted))
    );
}

/// 后台首次点击只发一次激活请求并吞掉手势，就绪后点击立即正常投递。
#[test]
fn activating_click_consumes_gesture_and_ready_click_delivers_immediately() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background);
    let _ = recorder.take();
    view.presentation().unwrap().mark_painted();
    let pos = NormalizedCoord::from_unit_f32(0.5, 0.5);
    assert_eq!(
        view.canvas_press(Some(pos), MouseButton::Left, true, true),
        nndesk_ui::app_window::CanvasPressOutcome::Activate
    );
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert!(recorder.take().is_empty());
    assert_eq!(
        view.canvas_press(Some(pos), MouseButton::Left, true, true),
        nndesk_ui::app_window::CanvasPressOutcome::Consumed
    );
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    view.apply_snapshot(snapshot(Status::Streaming));
    assert_eq!(
        view.canvas_press(Some(pos), MouseButton::Left, true, true),
        nndesk_ui::app_window::CanvasPressOutcome::Sent
    );
    assert_eq!(
        recorder.take(),
        [Input::Button {
            pos,
            button: MouseButton::Left,
            state: KeyState::Pressed,
        }]
    );
}

/// 后台悬停既不申请激活也不向远端注入任何移动或释放。
#[test]
fn hover_never_activates_or_injects_from_background() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background);
    let _ = recorder.take();
    view.presentation().unwrap().mark_painted();
    view.send_input(Input::Pointer {
        pos: NormalizedCoord::from_unit_f32(0.5, 0.5),
    });
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 0);
    assert!(recorder.take().is_empty());
}

/// 软阻塞离开 Ready 时观察者立即停止捕获且只释放一次持键。
#[test]
fn soft_block_disables_capture_observer_and_releases_once() {
    use std::cell::RefCell;
    use std::rc::Rc;
    let (mut view, recorder) = setup();
    let observed = Rc::new(RefCell::new(Vec::<bool>::new()));
    let sink = Rc::clone(&observed);
    view.set_capture_observer(Rc::new(move |allowed| {
        sink.borrow_mut().push(allowed);
    }));
    view.apply_snapshot(snapshot(Status::Streaming));
    view.presentation().unwrap().mark_painted();
    view.sync_capture_observer();
    assert_eq!(observed.borrow().last().copied(), Some(true));
    let mut blocked = snapshot(Status::Streaming);
    blocked.control_state =
        nndesk_ui::AppWindowControlState::Blocked(nndesk_ui::AppWindowInputBlock::Occluded);
    view.apply_snapshot(blocked.clone());
    assert_eq!(observed.borrow().last().copied(), Some(false));
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    view.apply_snapshot(blocked);
    assert!(recorder.take().is_empty());
}

/// 自绘标签栏首行必须可点击，黑边和右下开边界不得被夹到图像内。
#[test]
fn fit_preserves_titlebar_and_excludes_padding() {
    let geometry =
        ViewportGeometry::new_with_scale_factor(800.0, 600.0, 1600, 900, ScaleMode::Fit, 1.5);
    assert_eq!(geometry.image_bounds(), (0.0, 75.0, 800.0, 450.0));
    assert_eq!(geometry.map_to_normalized(0.0, 75.0).unwrap().y, 0);
    for (left, top) in [(0.0, 74.9), (0.0, 525.0), (800.0, 100.0)] {
        assert!(geometry.map_to_normalized(left, top).is_none());
    }
}

/// 本地活跃壳刚进入推流但控制态仍为后台时自动申请一次焦点，不靠下一次系统激活边沿。
#[test]
fn locally_active_stream_entry_auto_activates_once() {
    let (mut view, recorder) = setup();
    assert!(!view.streaming());
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background.clone());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );
    assert_eq!(view.soft_recovery_block(false, false), None);
    assert_eq!(view.soft_recovery_block(false, true), Some(None));
    let mut activating = background;
    activating.control_state = nndesk_ui::AppWindowControlState::Activating;
    view.apply_snapshot(activating);
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
}

/// 本地未激活窗口进入后台实时预览不得自动抢焦点，也不显示任何恢复胶囊。
#[test]
fn inactive_local_stream_entry_stays_silent_background_preview() {
    let (mut view, recorder) = setup();
    view.set_focused(false);
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background);
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Background
    );
    assert_eq!(view.soft_recovery_block(false, false), None);
    assert_eq!(view.soft_recovery_block(false, true), None);
}

/// 本地已乐观进入激活态后，迟到的旧 Background 快照不得倒退状态或重复请求激活。
#[test]
fn stale_background_snapshot_does_not_clear_optimistic_activating() {
    let (mut view, recorder) = setup();
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background.clone());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );
    assert!(!view.apply_snapshot(background));
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
}

/// 主导端确认 Activating 或本地失焦后，权威 Background 必须生效并允许窗口重新激活。
#[test]
fn acknowledged_or_unfocused_optimistic_activation_accepts_authoritative_background() {
    let (mut view, recorder) = setup();
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background.clone());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );

    let mut acknowledged = background.clone();
    acknowledged.control_state = nndesk_ui::AppWindowControlState::Activating;
    view.apply_snapshot(acknowledged);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );
    view.apply_snapshot(background.clone());
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Background
    );
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert!(view.begin_activation());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 2);

    let (mut view, recorder) = setup();
    view.apply_snapshot(background.clone());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Activating
    );
    view.set_focused(false);
    view.apply_snapshot(background);
    assert_eq!(
        view.control_state(),
        nndesk_ui::AppWindowControlState::Background
    );
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    view.set_focused(true);
    assert!(view.begin_activation());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 2);
}

/// 首次推流自动激活只消费一次，常规 Launching → Streaming 重绑不得再次抢回焦点。
#[test]
fn routine_stream_rebind_never_rearms_auto_activation() {
    let (mut view, recorder) = setup();
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    view.apply_snapshot(background.clone());
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
    view.apply_snapshot(snapshot(Status::Streaming));
    let launching = snapshot(Status::Launching {
        app_name: "应用".into(),
        can_cancel: false,
    });
    view.apply_snapshot(launching);
    view.apply_snapshot(background);
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
}

/// 显式恢复动作重新武装后，下一次进入推流才允许再自动激活一次。
#[test]
fn explicit_recovery_rearms_auto_activation_for_next_stream() {
    let (mut view, recorder) = setup();
    view.apply_snapshot(snapshot(Status::Streaming));
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 0);
    view.apply_snapshot(snapshot(Status::Paused {
        reason: Pause::BudgetSuspended,
        can_restore: true,
    }));
    view.arm_auto_activation();
    view.apply_snapshot(background);
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 1);
}

/// 已推流窗口因远端切换失焦时绝不反抢焦点，只释放一次输入并显示紧凑继续控制胶囊。
#[test]
fn streaming_remote_focus_loss_preserves_payload_and_offers_pill() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (mut view, recorder) = setup();
    let observed = Rc::new(RefCell::new(Vec::<bool>::new()));
    let sink = Rc::clone(&observed);
    view.set_capture_observer(Rc::new(move |allowed| {
        sink.borrow_mut().push(allowed);
    }));
    view.apply_snapshot(snapshot(Status::Streaming));
    let painted = view.presentation().unwrap();
    painted.mark_painted();
    view.sync_capture_observer();
    assert_eq!(observed.borrow().last().copied(), Some(true));
    let _ = recorder.take();
    let mut background = snapshot(Status::Streaming);
    background.control_state = nndesk_ui::AppWindowControlState::Background;
    assert!(!view.apply_snapshot(background.clone()));
    assert_eq!(recorder.focus_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recorder.take(), [Input::ReleaseAllModifiers]);
    assert_eq!(observed.borrow().last().copied(), Some(false));
    assert_eq!(
        view.soft_recovery_block(false, false),
        Some(Some(nndesk_ui::AppWindowInputBlock::FocusLost))
    );
    assert!(
        view.presentation()
            .is_some_and(|current| current.same_generation(&painted))
    );
    assert!(!view.apply_snapshot(background));
    assert!(recorder.take().is_empty());
}
