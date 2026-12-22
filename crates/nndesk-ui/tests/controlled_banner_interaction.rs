//! 「本机被控中」悬浮胶囊手势授权回归测试：按钮动作必须绑定对应本地左键手势代次。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use chrono::Utc;
use gpui_kit::{AppContext as _, MouseButton};
use nndesk_application::ports::storage::{AppSettings, ThemePreference};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, SessionId};
use nndesk_ui::controlled_banner::HostBannerLocalActionGuard;
use nndesk_ui::{
    ActiveThemePreferences, HostControlledBannerView, InMemoryUiBridge, IncomingControllerSession,
    UiAppBridge,
};

struct TestActionGuard {
    active_generation: AtomicU64,
    authorization_generation: AtomicU64,
    take_calls: AtomicUsize,
}

impl TestActionGuard {
    /// 构造指定当前按下代次与一次性授权代次的线程安全测试守卫。
    fn new(active_generation: u64, authorization_generation: u64) -> Self {
        Self {
            active_generation: AtomicU64::new(active_generation),
            authorization_generation: AtomicU64::new(authorization_generation),
            take_calls: AtomicUsize::new(0),
        }
    }

    /// 设置后续按钮按下应读取的本地手势代次，零表示当前没有有效按下。
    fn set_active_generation(&self, generation: u64) {
        self.active_generation.store(generation, Ordering::SeqCst);
    }

    /// 设置待消费的一次性动作授权代次。
    fn set_authorization_generation(&self, generation: u64) {
        self.authorization_generation
            .store(generation, Ordering::SeqCst);
    }
}

impl HostBannerLocalActionGuard for TestActionGuard {
    /// 返回原子保存的当前按下代次，零值代表没有尚未抬起的手势。
    fn active_local_press_generation(&self) -> Option<u64> {
        match self.active_generation.load(Ordering::SeqCst) {
            0 => None,
            generation => Some(generation),
        }
    }

    /// 只在授权代次匹配时成功取用，并统计 UI 实际尝试消费的次数。
    fn take_action_authorization(&self, expected_generation: u64) -> bool {
        self.take_calls.fetch_add(1, Ordering::SeqCst);
        self.authorization_generation.swap(0, Ordering::SeqCst) == expected_generation
    }
}

/// 构造含一台入站控制端会话的内存桥接与胶囊视图，返回窗口句柄、桥接与详情回调计数。
fn install_banner_view(
    cx: &mut gpui_kit::TestAppContext,
    guard: Option<Arc<dyn HostBannerLocalActionGuard>>,
) -> (
    gpui_kit::WindowHandle<HostControlledBannerView>,
    Arc<InMemoryUiBridge>,
    Arc<AtomicUsize>,
) {
    cx.update(gpui_kit::init);
    let local = EndpointIdentity::parse("nnd1localw4001").expect("valid local endpoint");
    let peer = EndpointIdentity::parse("nnd1peerw40001").expect("valid peer endpoint");
    let device =
        nndesk_domain::Device::new("办公主力机", peer.clone(), DeviceOs::Windows, Utc::now())
            .expect("valid device");
    let bridge = InMemoryUiBridge::new(local, vec![device], Vec::new(), AppSettings::default());
    bridge.set_incoming_controllers(vec![IncomingControllerSession {
        session_id: SessionId::new(),
        peer_endpoint: peer,
        client_name: "控制端-PC".to_owned(),
        client_os: DeviceOs::Windows,
        access_mode: AccessMode::FullControl,
        same_account: true,
        connected_secs: 12,
    }]);
    let bridge = Arc::new(bridge);
    let expand_calls = Arc::new(AtomicUsize::new(0));
    let expand_counter = Arc::clone(&expand_calls);
    let on_expand: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        expand_counter.fetch_add(1, Ordering::SeqCst);
    });
    let bridge_trait: Arc<dyn UiAppBridge> = bridge.clone();
    let theme_prefs = ActiveThemePreferences {
        preference: ThemePreference::System,
        reduce_motion: true,
    };
    let handle = cx.add_window(move |window, cx| {
        HostControlledBannerView::new(bridge_trait, on_expand, theme_prefs, guard, window, cx)
    });
    (handle, bridge, expand_calls)
}

/// 验证授权鼠标按下可触发对应「详情」动作，且授权只消费一次。
#[gpui_kit::test]
fn authorized_mouse_click_triggers_details_once_and_consumes_token(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    let guard = Arc::new(TestActionGuard::new(1, 1));
    let (handle, bridge, expand_calls) = install_banner_view(cx, Some(guard.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-banner-expand", cx);
        assert_eq!(expand_calls.load(Ordering::SeqCst), 1);
        window.click("host-banner-expand", cx);
        window.click("host-banner-disconnect", cx);
    })
    .unwrap();

    assert_eq!(expand_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        bridge.incoming_controllers().len(),
        1,
        "授权已被第一次详情点击消费，后续点击不得触发断开"
    );
    assert_eq!(guard.take_calls.load(Ordering::SeqCst), 3);
}

/// 验证获准的同代次「断开」鼠标点击可以断开全部入站会话。
#[gpui_kit::test]
fn authorized_mouse_click_triggers_disconnect(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    let guard = Arc::new(TestActionGuard::new(4, 4));
    let (handle, bridge, expand_calls) = install_banner_view(cx, Some(guard.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-banner-disconnect", cx);
    })
    .unwrap();

    assert_eq!(expand_calls.load(Ordering::SeqCst), 0);
    assert!(
        bridge.incoming_controllers().is_empty(),
        "获准的本地断开手势必须真实断开全部入站远控会话"
    );
    assert_eq!(guard.take_calls.load(Ordering::SeqCst), 1);
}

/// 验证错代次点击与键盘 Enter/Space 均拒绝动作，且键盘不消费鼠标授权。
#[gpui_kit::test]
fn unauthorized_click_and_keyboard_activation_never_trigger_actions(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    let guard = Arc::new(TestActionGuard::new(1, 2));
    let (handle, bridge, expand_calls) = install_banner_view(cx, Some(guard.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-banner-expand", cx);
        window.click("host-banner-disconnect", cx);
        assert_eq!(expand_calls.load(Ordering::SeqCst), 0);
        assert_eq!(bridge.incoming_controllers().len(), 1);
        assert_eq!(guard.take_calls.load(Ordering::SeqCst), 2);

        guard.set_active_generation(3);
        guard.set_authorization_generation(3);
        for _ in 0..2 {
            window.focus_next(cx);
            window.key_down("enter", false, cx);
            window.key_up("enter", cx);
            window.key_down("space", false, cx);
            window.key_up("space", cx);
        }
        assert_eq!(
            guard.authorization_generation.load(Ordering::SeqCst),
            3,
            "Enter/Space 不得消费已存在的鼠标授权"
        );
    })
    .unwrap();

    assert_eq!(expand_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bridge.incoming_controllers().len(), 1);
    assert_eq!(guard.take_calls.load(Ordering::SeqCst), 2);
    assert_eq!(guard.authorization_generation.load(Ordering::SeqCst), 3);

    guard.set_active_generation(3);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-banner-expand", cx);
    })
    .unwrap();
    assert_eq!(expand_calls.load(Ordering::SeqCst), 1);
    assert_eq!(guard.take_calls.load(Ordering::SeqCst), 3);
}

/// 验证无守卫时鼠标点击与键盘 Enter/Space 仍保持既有激活行为。
#[gpui_kit::test]
fn missing_guard_preserves_mouse_and_keyboard_activation(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    let (handle, _bridge, expand_calls) = install_banner_view(cx, None);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-banner-expand", cx);
        assert_eq!(expand_calls.load(Ordering::SeqCst), 1);

        window.focus_next(cx);
        window.key_down("enter", false, cx);
        window.key_up("enter", cx);
        window.key_down("space", false, cx);
        window.key_up("space", cx);
    })
    .unwrap();

    assert!(
        expand_calls.load(Ordering::SeqCst) >= 2,
        "无守卫时键盘激活应保持既有行为"
    );
}

/// 复现取消后的跨按钮交错：详情 Down(gen=2) 后到达断开 Up 时不得消费 gen=2 授权。
#[gpui_kit::test]
fn canceled_disconnect_press_cannot_reuse_details_generation_for_disconnect(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    let guard = Arc::new(TestActionGuard::new(1, 0));
    let (handle, bridge, expand_calls) = install_banner_view(cx, Some(guard.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let disconnect = window.find("host-banner-disconnect").bounds().center();
        let details = window.find("host-banner-expand").bounds().center();

        // Disconnect Down(gen=1) 后模拟取消：故意不投递对应 Up。
        window.pointer_down(disconnect, MouseButton::Left, cx);
        guard.set_active_generation(2);
        guard.set_authorization_generation(2);
        window.pointer_down(details, MouseButton::Left, cx);
        window.pointer_up(disconnect, MouseButton::Left, cx);
    })
    .unwrap();

    assert_eq!(expand_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        bridge.incoming_controllers().len(),
        1,
        "gen=2 授权由详情 Down 绑定时，断开 Up 不得跨按钮误断开"
    );
    assert_eq!(guard.authorization_generation.load(Ordering::SeqCst), 2);

    // 该授权仍能由其对应详情按钮在新匹配的鼠标手势中消费。
    guard.set_active_generation(2);
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("host-banner-expand", cx);
    })
    .unwrap();
    assert_eq!(expand_calls.load(Ordering::SeqCst), 1);
    assert_eq!(guard.authorization_generation.load(Ordering::SeqCst), 0);
}
