//! @author kongweiguang

use nndesk_application::{
    ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind,
    DiscoveredWindowRect as Rect, NativeWindowHandle, WindowInstanceToken,
    host::standalone_app::{
        LAUNCH_TIMEOUT_MS, LaunchBook, LaunchPermit, MAX_LIVE_APP_STREAMS, PointerCoalescer,
        ReattachContinuity, WindowSession,
    },
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowState as State,
};

#[path = "suites/standalone_cycles.rs"]
mod cycles;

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

/// 候选对话框仍依赖连接，选择、取消或超时后才能释放等待状态。
#[test]
fn candidate_selection_keeps_connection_until_resolved() {
    let mut book = LaunchBook::default();
    book.begin(1, "app", None, true, 0);
    book.poll("app", &[window(1), window(2)], 1);
    assert!(book.has_waiters());
    book.begin(2, "app", Some(2), true, 2);
    book.poll("app", &[window(1), window(2)], 2);
    assert!(!book.has_waiters());
    book.begin(3, "app", None, true, 3);
    book.poll("app", &[window(1), window(2)], 4);
    assert!(book.cancel(3).is_some());
    assert!(!book.has_waiters());
    book.begin(4, "app", None, true, 5);
    book.poll("app", &[window(1), window(2)], 6);
    book.poll("app", &[], LAUNCH_TIMEOUT_MS + 6);
    assert!(!book.has_waiters());
}

/// 临近启动超时才发现候选时，选择窗口仍需完整的独立等待时间。
#[test]
fn late_candidates_receive_full_selection_timeout() {
    let mut book = LaunchBook::default();
    let discovered = LAUNCH_TIMEOUT_MS - 1;
    book.begin(1, "app", None, true, 0);
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], discovered)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::MultipleCandidates,
            ..
        }]
    ));
    book.poll("app", &[], LAUNCH_TIMEOUT_MS);
    assert!(book.has_waiters());
    book.poll("app", &[], discovered + LAUNCH_TIMEOUT_MS - 1);
    assert!(book.has_waiters());
    book.poll("app", &[], discovered + LAUNCH_TIMEOUT_MS);
    assert!(!book.has_waiters());
}

/// 显式聚焦健康流必须保留槽位与代次，观看端不会被无谓换代清空画面。
#[test]
fn focus_preserves_existing_stream() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.focus(1);
    let messages = session.reconcile([window(1)]);
    assert!(messages.is_empty());
    assert!(session.bound(1, 1, 1).is_some());
    let item = session.catalog().find(|item| item.window_id == 1).unwrap();
    assert_eq!((item.stream_slot, item.generation), (Some(1), 1));
}

/// 旧观看端只在宿主记录软提示后显式请求恢复时才分配新槽。
#[test]
fn legacy_recovery_allocates_new_slot_only_when_explicitly_requested() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.focus(1);
    assert!(session.reconcile([window(1)]).is_empty());
    session.rebind_for_legacy_recovery(1);
    let messages = session.reconcile([window(1)]);
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot: 2,
            generation: 2,
            ..
        }
    )));
    assert!(session.bound(1, 1, 1).is_none());
    assert!(session.bound(1, 2, 2).is_some());
}

/// 10,000 次 A/B 前台切换只更新优先级与目录焦点，不消耗任何额外流槽。
#[test]
fn ten_thousand_foreground_switches_consume_zero_extra_slots() {
    let mut windows = [window(1), window(2)];
    windows[0].app_id = "a".into();
    windows[1].app_id = "b".into();
    let mut session = WindowSession::default();
    let initial = session.reconcile(windows.clone());
    let bound_count = initial
        .iter()
        .filter(|message| matches!(message, Message::AppWindowStreamBound { .. }))
        .count();
    assert_eq!(bound_count, 2);
    for step in 0..10_000u32 {
        let active = (step % 2) as usize;
        windows[0].focused = active == 0;
        windows[1].focused = active == 1;
        let messages = session.reconcile(windows.clone());
        assert!(messages.iter().all(|message| !matches!(
            message,
            Message::AppWindowStreamBound { .. } | Message::AppWindowPauseNotice { .. }
        )));
    }
    let catalog: Vec<_> = session.catalog().collect();
    assert_eq!(catalog.len(), 2);
    for item in catalog {
        let expected = session_binding(&item.window_id);
        assert_eq!((item.stream_slot, item.generation), expected);
        assert_eq!(item.state, State::Streaming);
    }
    fn session_binding(id: &u64) -> (Option<u16>, u64) {
        match id {
            1 => (Some(1), 1),
            2 => (Some(2), 2),
            _ => unreachable!(),
        }
    }
}

/// 一次桌面锁定对账应暂停所有实时未阻塞窗口并返回原始代次，重复扫描不重复通告；
/// 交互桌面恢复后无需状态边沿就必须无条件清除遗留 Locked/UAC 屏障。
#[test]
fn desktop_lock_pauses_all_live_once_and_recovery_clears_without_edge() {
    let mut windows = [window(1), window(2), window(3)];
    windows[2].minimized = true;
    let mut session = WindowSession::default();
    session.reconcile(windows.clone());
    let paused = session.reconcile_desktop(Err(Pause::Locked));
    assert_eq!(
        paused.len(),
        2,
        "两个实时窗口应在同一轮暂停，最小化窗口不重复处理"
    );
    assert!(paused.iter().all(|(_, _, reason)| *reason == Pause::Locked));
    assert!(session.reconcile_desktop(Err(Pause::Locked)).is_empty());
    let messages = session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .filter(|item| item.window_id != 3)
            .all(|item| item.state == State::PausedBlocked && item.stream_slot.is_none())
    );
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowPauseNotice {
            reason: Pause::Locked,
            ..
        }
    )));

    // 不设置任何“上一轮桌面状态”字段：一次 Ok 对账也必须清除遗留 Locked/UAC。
    assert!(session.reconcile_desktop(Ok(())).is_empty());
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .filter(|item| item.window_id != 3)
            .all(|item| item.state == State::Streaming && item.stream_slot.is_some())
    );

    // 两次扫描之间 UAC 已恢复：先前 UAC 屏障不再依赖 true→false 边沿即可清除。
    session.pause(1, Pause::UacOrSecureDesktop);
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .find(|item| item.window_id == 1)
            .is_some_and(|item| item.state == State::PausedBlocked)
    );
    assert!(session.reconcile_desktop(Ok(())).is_empty());
    session.reconcile(windows);
    assert!(
        session
            .catalog()
            .find(|item| item.window_id == 1)
            .is_some_and(|item| item.state == State::Streaming && item.stream_slot.is_some())
    );
}

/// UAC 暂停后即使中间没有 scan，恢复交互桌面的下一轮 reconcile 也必须换槽换代并下发更新。
#[test]
fn desktop_pause_marks_rebind_without_intermediate_scan() {
    let mut session = WindowSession::default();
    let target = window(1);
    session.reconcile([target.clone()]);
    let before = session.catalog().next().unwrap().clone();
    let paused = session.reconcile_desktop(Err(Pause::UacOrSecureDesktop));
    assert_eq!(paused.len(), 1);
    assert!(session.reconcile_desktop(Ok(())).is_empty());

    let messages = session.reconcile([target]);
    let after = session.catalog().next().unwrap().clone();
    assert_ne!(after.generation, before.generation);
    assert_ne!(after.stream_slot, before.stream_slot);
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowCatalogUpdate { .. }))
    );
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot,
            generation,
            ..
        } if *stream_slot == after.stream_slot.unwrap() && *generation == after.generation
    )));
}

/// 被动前台发现或显式聚焦都不得清除硬屏障，只有对应原因的显式重试才恢复。
#[test]
fn passive_foreground_discovery_cannot_clear_hard_blocks() {
    for reason in [
        Pause::CaptureError,
        Pause::Locked,
        Pause::UacOrSecureDesktop,
    ] {
        let mut windows = [window(1)];
        let mut session = WindowSession::default();
        session.reconcile(windows.clone());
        session.pause(1, reason);
        session.reconcile(windows.clone());
        assert!(session.bound(1, 1, 1).is_none());
        windows[0].focused = true;
        let messages = session.reconcile(windows.clone());
        assert!(
            messages
                .iter()
                .all(|message| !matches!(message, Message::AppWindowStreamBound { .. }))
        );
        assert!(
            session
                .catalog()
                .any(|item| item.state == State::PausedBlocked && item.stream_slot.is_none())
        );
        session.focus(1);
        session.reconcile(windows.clone());
        assert!(session.bound(1, 1, 1).is_none());
        session.retry(1);
        session.reconcile(windows);
        match reason {
            Pause::CaptureError => assert!(
                session
                    .catalog()
                    .any(|item| item.state == State::Streaming && item.stream_slot.is_some())
            ),
            _ => assert!(
                session
                    .catalog()
                    .any(|item| item.state == State::PausedBlocked)
            ),
        }
    }
}

/// 五个应用仍受四路实时流预算约束，未入选者以预算暂停且不占视频槽。
#[test]
fn five_apps_still_obey_four_stream_budget() {
    let mut windows = (1..=5).map(window).collect::<Vec<_>>();
    for (index, item) in windows.iter_mut().enumerate() {
        item.app_id = format!("app-{index}");
    }
    let mut session = WindowSession::default();
    session.reconcile(windows.clone());
    let active = session
        .catalog()
        .filter(|item| item.stream_slot.is_some())
        .count();
    assert_eq!(active, MAX_LIVE_APP_STREAMS);
    assert_eq!(session.catalog().count(), 5);
}

/// 指针合并队列按绑定失效，绝不清空兄弟窗口的待发移动。
#[test]
fn pointer_invalidation_is_binding_scoped() {
    use nndesk_application::host::standalone_app::PointerCoalescer;
    let mut coalescer = PointerCoalescer::default();
    let pointer = |window_id: u64, generation: u64| Message::AppWindowInput {
        window_id,
        stream_slot: 1,
        generation,
        event: nndesk_protocol::AppWindowInputEvent::Pointer {
            pos: nndesk_protocol::NormalizedCoord::default(),
        },
    };
    assert!(coalescer.push(pointer(1, 1)).is_none());
    assert!(coalescer.push(pointer(2, 2)).is_none());
    assert_eq!(coalescer.remove_binding(1, 1, 1), 1);
    let remaining = coalescer.take();
    assert_eq!(remaining.len(), 1);
    assert!(matches!(
        &remaining[0],
        Message::AppWindowInput { window_id: 2, .. }
    ));
}

/// 明确启动失败后重新允许发起新请求，避免永久卡死同一应用。
#[test]
fn failed_launch_releases_launch_permit() {
    let mut book = LaunchBook::default();
    assert!(book.begin(10, "editor", None, false, 0));
    assert!(matches!(
        book.launch_failed(10),
        Some(Message::AppLaunchResult {
            request_id: 10,
            status: Launch::Failed,
            ..
        })
    ));
    assert!(book.begin(11, "editor", None, false, 10));
}

/// 取消与启动以同一个原子状态竞争，成功取消的工作绝不能再调用系统启动器。
#[test]
fn cancellation_and_launch_claim_are_exclusive() {
    let cancelled = LaunchPermit::default();
    assert!(cancelled.cancel());
    assert!(!cancelled.claim());
    let launched = LaunchPermit::default();
    assert!(launched.claim());
    assert!(!launched.cancel());
    assert!(!launched.claim());
}

/// 仅应用连接可以接收重连附着，桌面连接不能借新消息越过用途隔离。
#[test]
fn reattach_is_restricted_to_app_connection() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let request = Message::AppReattach {
        request_id: 5,
        app_id: "editor".into(),
        executable_path: "editor.exe".into(),
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&request));
    assert!(!ConnectionPurpose::Desktop.allows_host_control(&request));
}

/// 桌面连接不得借输入 epoch 位绕过独立应用用途隔离。
#[test]
fn desktop_connection_rejects_standalone_input_epoch() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let input = Message::AppWindowInputEpoch {
        window_id: 7,
        stream_slot: 1,
        generation: 2,
        input_epoch: 3,
        event: nndesk_protocol::AppWindowInputEvent::ReleaseAll,
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&input));
    assert!(!ConnectionPurpose::Desktop.allows_host_control(&input));
}

/// 单应用连接必须放行能力扩展包 `PeerCapabilitiesExt`，确保主机编解码与发现信息正常送达。
#[test]
fn peer_capabilities_ext_is_allowed_by_standalone_app_purpose() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let ext = Message::PeerCapabilitiesExt {
        feature_bits: nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH,
        hw_encode: true,
        capture_backend: "dxgi".into(),
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&ext));
}

/// 无连续性证明的新连接不能隐式选择实例；即使只发现一窗也必须由用户重新选择。
#[test]
fn reconnect_does_not_implicitly_choose_an_instance() {
    let mut book = LaunchBook::default();
    book.begin_reattach(17, "app", 0);
    assert!(matches!(book.poll("app", &[window(1)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }] if windows.len() == 1));
}

/// 已有同级原生令牌证明连续性时直接恢复原窗口，不进入选择器。
#[test]
fn verified_reattach_resumes_previous_window_without_picker() {
    let mut book = LaunchBook::default();
    let target = window(2);
    book.begin_reattach_with_continuity(
        21,
        "app",
        0,
        ReattachContinuity {
            previous_token: Some(target.token.clone()),
            previous_tokens: vec![target.token.clone()],
            single_instance: false,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1), target], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 2
    ));
    assert!(book.take_reattach_attachment(21));
}

/// 唯一已验证实例且无竞争候选时，有连续性标记的重连自动恢复单窗。
#[test]
fn verified_single_instance_reattach_resumes_single_candidate() {
    let mut book = LaunchBook::default();
    book.begin_reattach_with_continuity(
        22,
        "app",
        0,
        ReattachContinuity {
            previous_token: None,
            previous_tokens: Vec::new(),
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 1
    ));
}

/// 多候选存在歧义时即使单实例标记也必须由用户显式选窗。
#[test]
fn ambiguous_reattach_still_requires_picker() {
    let mut book = LaunchBook::default();
    book.begin_reattach_with_continuity(
        23,
        "app",
        0,
        ReattachContinuity {
            previous_token: None,
            previous_tokens: Vec::new(),
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.len() == 2
    ));
}

/// 已记住上次附着令牌但它已失效且只剩一个无关窗口时，绝不能当成“同应用仍在运行”自动接管。
///
/// 这是发布审计 P1-08 的根因场景：A 窗已关闭、无关的 B 窗幸存，单候选数量不足以证明连续性。
#[test]
fn mismatched_remembered_token_requires_explicit_picker() {
    let mut book = LaunchBook::default();
    let closed = window(2);
    book.begin_reattach_with_continuity(
        24,
        "app",
        0,
        ReattachContinuity {
            previous_token: Some(closed.token.clone()),
            previous_tokens: vec![closed.token.clone()],
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(9)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 9
    ));
    assert!(!book.take_reattach_attachment(24));
}

/// 指针移动按绑定合并为最新位置，点击与键盘事件保留有序可靠通道语义。
#[test]
fn pointer_flood_coalesces_per_binding_without_dropping_clicks() {
    let mut coalescer = PointerCoalescer::default();
    for step in 0..500u16 {
        let pointer = Message::AppWindowInput {
            window_id: 7,
            stream_slot: 2,
            generation: 3,
            event: nndesk_protocol::AppWindowInputEvent::Pointer {
                pos: nndesk_protocol::NormalizedCoord::from_unit_f32(f32::from(step) / 500.0, 0.5),
            },
        };
        assert!(coalescer.push(pointer).is_none());
        assert_eq!(coalescer.len(), 1);
    }
    let click = Message::AppWindowInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        event: nndesk_protocol::AppWindowInputEvent::Button {
            pos: nndesk_protocol::NormalizedCoord::default(),
            button: nndesk_protocol::MouseButton::Left,
            state: nndesk_protocol::KeyState::Pressed,
        },
    };
    assert!(matches!(
        coalescer.push(click),
        Some(Message::AppWindowInput { .. })
    ));
    let drained = coalescer.take();
    assert_eq!(drained.len(), 1);
    assert!(matches!(
        &drained[0],
        Message::AppWindowInput {
            event: nndesk_protocol::AppWindowInputEvent::Pointer { .. },
            ..
        }
    ));
    assert!(coalescer.is_empty());
}

/// 重连候选覆盖次窗和模态框，但选择只能引用本次经过验证的快照。
#[test]
fn reconnect_selects_verified_secondary_or_dialog_only() {
    let mut book = LaunchBook::default();
    let main = window(1);
    let mut secondary = window(2);
    secondary.kind = Kind::Secondary;
    secondary.parent_window_id = Some(1);
    let mut dialog = window(3);
    dialog.kind = Kind::ModalDialog;
    dialog.parent_window_id = Some(2);
    let mut popup = window(4);
    popup.kind = Kind::TransientPopup;
    let windows = [main, secondary, dialog, popup];
    book.begin_reattach(10, "app", 0);
    assert!(matches!(book.poll("app", &windows, 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.iter().map(|item| item.window_id).collect::<Vec<_>>() == [1, 2, 3]));
    book.begin(11, "app", Some(2), true, 2);
    assert!(matches!(book.poll("app", &windows, 3).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }] if windows[0].window_id == 2));
    assert!(book.take_reattach_attachment(11));
    assert!(!book.take_reattach_attachment(11));

    book.begin_reattach(12, "app", 4);
    book.poll("app", &windows[..2], 5);
    book.begin(13, "app", Some(3), true, 6);
    assert!(matches!(
        book.poll("app", &windows, 7).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(13));

    book.begin_reattach(14, "app", 8);
    book.poll("app", &windows, 9);
    book.begin(15, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 9);
    assert!(matches!(
        book.poll("app", &windows, LAUNCH_TIMEOUT_MS + 10)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(15));

    book.begin(16, "app", None, true, LAUNCH_TIMEOUT_MS + 11);
    assert!(
        matches!(book.poll("app", &windows, LAUNCH_TIMEOUT_MS + 12).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }] if windows[0].window_id == 1)
    );
}

/// 过期候选不能因次窗被重新识别为主窗而重新获得实例授权。
#[test]
fn expired_candidate_cannot_attach_promoted_secondary() {
    let mut book = LaunchBook::default();
    let mut secondary = window(2);
    secondary.kind = Kind::Secondary;
    book.begin_reattach(1, "app", 0);
    book.poll("app", &[window(1), secondary.clone()], 1);
    secondary.kind = Kind::Main;
    book.begin(2, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 1);
    assert!(matches!(
        book.poll("app", &[secondary], LAUNCH_TIMEOUT_MS + 1)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(2));
}

/// 普通选窗也必须引用当前候选快照，新增窗口不能借已有会话绕过授权。
#[test]
fn ordinary_selection_requires_unexpired_candidate_membership() {
    let mut book = LaunchBook::default();
    book.begin(1, "app", None, true, 0);
    book.poll("app", &[window(1), window(2)], 1);
    book.begin(2, "app", Some(3), true, 2);
    assert!(matches!(
        book.poll("app", &[window(1), window(2), window(3)], 3)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    book.begin(3, "app", None, true, 4);
    book.poll("app", &[window(1), window(2)], 5);
    book.begin(4, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 4);
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], LAUNCH_TIMEOUT_MS + 5)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
}

/// 同一连接不回收槽位，直到耗尽关闭，旧视频帧不能命中新窗口。
#[test]
fn stream_slots_never_wrap_in_a_connection() {
    let mut session = WindowSession::default();
    for id in 1..=65534 {
        session.reconcile([window(id)]);
    }
    assert!(!session.exhausted());
    let messages = session.reconcile([window(65535)]);
    assert!(session.exhausted());
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::SessionClosing { .. }))
    );
    assert!(session.catalog().all(|item| item.stream_slot != Some(1)));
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
    assert!(session.current_target(1).is_some());
    session.detach(1);
    session.reconcile(windows.clone());
    assert!(session.current_target(1).is_none());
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

/// 捕获线程先退出报 Minimized，同尺寸快速恢复也必须退休旧绑定并分配新 Runner 槽位。
#[test]
fn minimized_terminal_event_forces_fresh_runner_binding_on_same_size_restore() {
    let mut session = WindowSession::default();
    let restored = window(1);
    session.reconcile([restored.clone()]);
    let old = session.catalog().next().unwrap().clone();
    assert_eq!((old.stream_slot, old.generation), (Some(1), 1));

    // 媒体事件先于发现扫描到达；下一轮快照已经是恢复后的 minimized=false。
    session.pause(1, Pause::Minimized);
    let messages = session.reconcile([restored.clone()]);
    let current = session.catalog().next().unwrap().clone();
    assert_eq!(current.state, State::Streaming);
    assert_ne!(current.stream_slot, old.stream_slot);
    assert_ne!(current.generation, old.generation);
    assert!(
        session
            .bound(1, old.stream_slot.unwrap(), old.generation)
            .is_none()
    );
    let slot = current.stream_slot.unwrap();
    assert!(session.bound(1, slot, current.generation).is_some());
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot,
            generation,
            ..
        } if *stream_slot == slot && *generation == current.generation
    )));
}

/// 同连续链的旧视频别名可路由释放；软暂停、硬暂停和跨连接旧 epoch 一律失效。
#[test]
fn input_epoch_aliases_never_cross_termination_or_connection_boundaries() {
    let mut session = WindowSession::default();
    let original = window(1);
    session.reconcile([original.clone()]);
    let first = session.catalog().next().unwrap().clone();
    assert!(session.adopt_input_epoch(
        1,
        first.stream_slot.unwrap(),
        first.generation,
        41,
        &original,
    ));

    let mut resized = original.clone();
    resized.rect.width += 200;
    session.reconcile([resized.clone()]);
    let second = session.catalog().next().unwrap().clone();
    let route = session
        .resolve_input_route(
            1,
            first.stream_slot.unwrap(),
            first.generation,
            41,
            &resized,
        )
        .expect("普通 resize 必须保留同一输入连续链");
    assert_eq!(route.stream_slot, second.stream_slot.unwrap());
    assert_eq!(route.generation, second.generation);
    assert_eq!(route.input_epoch, 41);

    // 软暂停保留视频绑定，但旧 epoch 立即退休；新普通按下才能建立新 epoch。
    session.retire_input(1);
    assert!(
        session
            .resolve_input_route(
                1,
                first.stream_slot.unwrap(),
                first.generation,
                41,
                &resized,
            )
            .is_none()
    );
    session.reconcile([resized.clone()]);
    let current = session.catalog().next().unwrap().clone();
    assert!(session.adopt_input_epoch(
        1,
        current.stream_slot.unwrap(),
        current.generation,
        42,
        &resized,
    ));
    assert!(
        session
            .resolve_input_route(
                1,
                current.stream_slot.unwrap(),
                current.generation,
                41,
                &resized,
            )
            .is_none()
    );
    assert!(
        session
            .resolve_input_route(
                1,
                current.stream_slot.unwrap(),
                current.generation,
                42,
                &resized,
            )
            .is_some()
    );

    // 重连即使复用 window_id/slot/generation，旧连接 epoch 也不能释放新持键。
    let mut reconnected = WindowSession::default();
    reconnected.reconcile([resized.clone()]);
    let reused = reconnected.catalog().next().unwrap().clone();
    assert!(reconnected.adopt_input_epoch(
        1,
        reused.stream_slot.unwrap(),
        reused.generation,
        42,
        &resized,
    ));
    assert!(
        reconnected
            .resolve_input_route(
                1,
                reused.stream_slot.unwrap(),
                reused.generation,
                41,
                &resized,
            )
            .is_none()
    );
}

/// 软暂停退休的 epoch 下界必须拒绝在途旧按下复活；窗口消失后才允许编号复用。
#[test]
fn retired_input_epoch_blocks_stale_readoption_until_window_disappears() {
    let mut session = WindowSession::default();
    let target = window(1);
    session.reconcile([target.clone()]);
    let first = session.catalog().next().unwrap().clone();
    let slot = first.stream_slot.unwrap();
    assert!(session.adopt_input_epoch(1, slot, first.generation, 1, &target));
    session.retire_input(1);
    assert!(
        !session.adopt_input_epoch(1, slot, first.generation, 1, &target),
        "已退休 epoch 不得被在途旧按下重新采纳"
    );
    assert!(
        session.adopt_input_epoch(1, slot, first.generation, 2, &target),
        "更高 epoch 必须能够建立新连续链"
    );

    session.reconcile([]);
    session.reconcile([target.clone()]);
    let reborn = session.catalog().next().unwrap().clone();
    assert!(
        session.adopt_input_epoch(
            1,
            reborn.stream_slot.unwrap(),
            reborn.generation,
            1,
            &target,
        ),
        "窗口消失后退休下界必须清理，避免新实例被旧编号锁死"
    );
}

/// 锁屏早于扫描、锁屏期间新增子窗都零建流；恢复后恰好重建四路预算。
#[test]
fn early_lock_and_new_child_create_zero_runners_then_restore_exact_budget() {
    let mut windows: Vec<_> = (1..=8).map(window).collect();
    let mut session = WindowSession::default();

    // Denied/锁屏事实早于首次目录扫描到达。
    session.reconcile_desktop(Err(Pause::Locked));
    let messages = session.reconcile(windows.clone());
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowStreamBound { .. }))
    );
    assert!(session.catalog().all(|item| item.stream_slot.is_none()));
    assert!(
        session
            .catalog()
            .all(|item| item.state == State::PausedBlocked)
    );

    let mut child = window(9);
    child.parent_window_id = Some(1);
    child.kind = Kind::ModalDialog;
    windows.push(child);
    let messages = session.reconcile(windows.clone());
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowStreamBound { .. })),
        "锁屏期间新增子窗也不得创建 Runner"
    );
    assert_eq!(session.catalog().count(), 9);
    assert!(session.catalog().all(|item| item.stream_slot.is_none()));

    session.reconcile_desktop(Ok(()));
    let messages = session.reconcile(windows);
    let bound: Vec<_> = messages
        .iter()
        .filter(|message| matches!(message, Message::AppWindowStreamBound { .. }))
        .collect();
    assert_eq!(bound.len(), MAX_LIVE_APP_STREAMS);
    let streaming: Vec<_> = session
        .catalog()
        .filter(|item| item.state == State::Streaming)
        .collect();
    assert_eq!(streaming.len(), MAX_LIVE_APP_STREAMS);
    assert!(streaming.iter().all(|item| item.stream_slot.is_some()));
    assert_eq!(
        session
            .catalog()
            .filter(|item| item.state == State::PausedBudget)
            .count(),
        9 - MAX_LIVE_APP_STREAMS
    );
}
