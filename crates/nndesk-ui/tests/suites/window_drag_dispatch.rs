//! `WindowDragRegion` 真实 GPUI 派发外置回归套件：
//! - 外层整条标题栏命中遮挡：普通 `div`、`Button`、`app-menu`、原生 Min/Max/Close；
//! - 左边界、按钮间隙保持可拖，控件拖出不得触发过期拖动；
//! - 页签行内图标不嵌套 `BlockMouse`，保留父页签右键菜单冒泡；
//! - 全屏下轻量 `on_press` 仍可收起顶栏弹层/Shell 菜单。
//!
//! @author kongweiguang

use super::*;
use crate::theme::{ThemeTokens, ui_surface::native_window_controls};
use gpui_kit::{
    MouseButton, TestSupportExt,
    component::{Sizable as _, button::Button},
    point, px,
};

/// 真实 GPUI 派发测试夹具：外层整条标题栏是 `WindowDragRegion`，包含空白左边界、
/// 普通 `div().on_click()`、`Button`、模拟 `app-menu`、按钮间隙、页签嵌套图标与真实原生窗口三键。
#[derive(Default)]
struct DragDispatchHarness {
    drag_presses: usize,
    plain_clicks: usize,
    button_clicks: usize,
    app_menu_clicks: usize,
    display_tab_right_clicks: usize,
    split_clicks: usize,
}

impl gpui_kit::Render for DragDispatchHarness {
    /// 固定几何下渲染各控件与间隙，通过 `test_support()` 暴露可观测边界供真实指针事件派发。
    fn render(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        let theme = ThemeTokens::from_dark(false, px(16.0));
        div().size_full().flex().flex_col().child(
            WindowDragRegion::new("test-titlebar")
                .overlay_blocked(false)
                .w_full()
                .h(px(44.0))
                .flex()
                .items_center()
                .px(px(8.0))
                .on_press(cx.listener(|view, _, _, cx| {
                    view.drag_presses += 1;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("test-left-margin")
                        .w(px(24.0))
                        .h(px(44.0))
                        .flex_shrink_0()
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-plain-control")
                        .w(px(48.0))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .titlebar_interactive()
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.plain_clicks += 1;
                            cx.notify();
                        }))
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-gap-1")
                        .w(px(16.0))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-button-host")
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .test_support()
                        .child(
                            Button::new("test-button")
                                .xsmall()
                                .label("Details")
                                .titlebar_interactive()
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.button_clicks += 1;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("test-gap-2")
                        .w(px(16.0))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-app-menu")
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .titlebar_interactive()
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.app_menu_clicks += 1;
                            cx.notify();
                        }))
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-gap-3")
                        .w(px(16.0))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .test_support(),
                )
                .child(
                    div()
                        .id("test-display-tab")
                        .w(px(92.0))
                        .h(px(26.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .titlebar_occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|view, _, _, cx| {
                                view.display_tab_right_clicks += 1;
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .id("test-split-icon")
                                .w(px(18.0))
                                .h(px(18.0))
                                .flex_shrink_0()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.split_clicks += 1;
                                    cx.notify();
                                }))
                                .test_support(),
                        ),
                )
                .child(native_window_controls(
                    "test-win-ctrl",
                    px(44.0),
                    window,
                    theme,
                )),
        )
    }
}

/// 真实 GPUI 派发验证：被 `.occlude()` 的控件（普通 `div`、`Button`、`app-menu`、Min/Max/Close）
/// 既不触发外层拖动按压也不丢失自身点击；左边界、按钮间隙等非控件像素仍能触发拖动按压；
/// 从控件开始按住拖动不会启动系统移动或误触拖动周期；页签图标右键保留父页签右键菜单。
#[gpui_kit::test]
fn real_gpui_dispatch_occludes_controls_and_keeps_margins_and_gaps_draggable(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|_, _| DragDispatchHarness::default());
    #[cfg(target_os = "linux")]
    ensure_client_decorations(cx);

    // 1. 左边界空白（无控件）触发外层拖动按压。
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-left-margin", cx);
    });
    assert_eq!(
        view.read_with(cx, |view, _| (
            view.drag_presses,
            view.plain_clicks,
            view.button_clicks,
            view.app_menu_clicks,
            view.display_tab_right_clicks,
            view.split_clicks,
        )),
        (1, 0, 0, 0, 0, 0)
    );

    // 2. 从被遮挡控件按下并拖出远超阈值：不得触发外层拖动，也不得启动系统移动。
    cx.update(|window, cx| {
        window.render_frame(cx);
        let bounds = window.find("test-plain-control").bounds();
        let start = bounds.center();
        let end = point(start.x + px(160.0), start.y);
        window.pointer_down(start, MouseButton::Left, cx);
        window.pointer_move(end, Some(MouseButton::Left), cx);
        window.pointer_up(end, MouseButton::Left, cx);
    });
    assert_eq!(
        view.read_with(cx, |view, _| view.drag_presses),
        1,
        "从控件开始的拖动不能触发外层拖动按压或过期 StartMove"
    );

    // 3. 普通 div、GPUI Button、app-menu 点击各自生效且不增加拖动按压。
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-plain-control", cx);
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-button-host", cx);
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-app-menu", cx);
    });
    assert_eq!(
        view.read_with(cx, |view, _| (
            view.drag_presses,
            view.plain_clicks,
            view.button_clicks,
            view.app_menu_clicks,
        )),
        (1, 1, 1, 1),
        "被遮挡控件必须保留完整点击且不触发拖动"
    );

    // 4. 其余按钮间隙仍可触发拖动按压。
    cx.update(|window, cx| {
        for gap in ["test-gap-1", "test-gap-2", "test-gap-3"] {
            window.render_frame(cx);
            window.click(gap, cx);
        }
    });
    assert_eq!(
        view.read_with(cx, |view, _| view.drag_presses),
        4,
        "按钮间歇与页签间空隙不得形成拖动死区"
    );

    // 5. 页签内嵌分窗/关闭图标不嵌套 BlockMouse：左键自身生效，右键冒泡到父页签菜单。
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-split-icon", cx);
        window.render_frame(cx);
        window.right_click("test-split-icon", cx);
    });
    assert_eq!(
        view.read_with(cx, |view, _| (
            view.drag_presses,
            view.split_clicks,
            view.display_tab_right_clicks,
        )),
        (4, 1, 1),
        "页签图标右键必须保留父页签右键监听且不触发外层拖动"
    );

    // 6. Min/Max/Close 原生控制键同样被遮挡：按下不得触发外层拖动。
    // 使用按下后移出抬起，避免在 Linux 测试平台触发未实现的系统最小化/缩放调用；
    // 三键动作映射与派发由 `linux_native_window_control_actions_map_min_max_close` 锁定。
    #[cfg(not(target_os = "macos"))]
    {
        cx.update(|window, cx| {
            for id in [
                ("test-win-ctrl", 1u32),
                ("test-win-ctrl", 2u32),
                ("test-win-ctrl", 3u32),
            ] {
                window.render_frame(cx);
                assert!(window.try_find(id).is_some(), "原生控制键 {id:?} 应可观测");
                let start = window.find(id).bounds().center();
                let away = point(start.x, start.y + px(160.0));
                window.pointer_down(start, MouseButton::Left, cx);
                window.pointer_up(away, MouseButton::Left, cx);
            }
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.drag_presses),
            4,
            "Min/Max/Close 必须遮挡外层拖动区，不能触发拖动"
        );
    }

    // 7. Linux SSD（Decorations::Server）由窗口管理器绘制标题栏控制键，
    //    应用侧必须隐藏自绘三键、控件计数归零且布局预算收回右侧控制区。
    #[cfg(target_os = "linux")]
    {
        use crate::theme::ui_surface::{session_topbar_budget, visible_window_control_count};
        use nndesk_domain::DeviceOs;

        let handle = cx.windows()[0];
        cx.cx
            .simulate_window_decorations_change(handle, gpui_kit::Decorations::Server);
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(
                visible_window_control_count(window),
                0,
                "Linux SSD 下应用侧自绘控制键计数必须归零"
            );
            for id in [
                ("test-win-ctrl", 1u32),
                ("test-win-ctrl", 2u32),
                ("test-win-ctrl", 3u32),
            ] {
                assert!(
                    window.try_find(id).is_none(),
                    "Linux SSD 下不得渲染重复控制键 {id:?}"
                );
            }
        });
        let budget = session_topbar_budget(DeviceOs::Linux, 42.0, 0);
        assert!(!budget.show_right_window_controls);
        assert_eq!(budget.right_controls_width_px, 0.0);
        assert_eq!(budget.right_edge_padding_px, 10.0);
    }
}

/// Linux 测试窗口默认处于 `Decorations::Server`；为验证 CSD 下自绘控制键与遮挡派发，
/// 初始化后显式切换为客户端装饰，与 `tests/suites/window_controls.rs` 的真实窗口配置一致。
#[cfg(target_os = "linux")]
fn ensure_client_decorations(vcx: &gpui_kit::VisualTestContext) {
    let handle = vcx.windows()[0];
    vcx.cx.simulate_window_decorations_change(
        handle,
        gpui_kit::Decorations::Client {
            tiling: gpui_kit::Tiling::default(),
        },
    );
}

/// 全屏下顶栏拖动被阻断，但轻量 `on_press` 仍必须执行以便收起 Shell 菜单/互斥弹层。
#[gpui_kit::test]
fn fullscreen_titlebar_press_still_runs_on_press(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|_, _| DragDispatchHarness::default());
    cx.update(|window, _| window.toggle_fullscreen());
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_fullscreen()));

    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("test-left-margin", cx);
    });
    assert_eq!(
        view.read_with(cx, |view, _| view.drag_presses),
        1,
        "全屏下 on_press 仍应在点击标题栏非控件区时执行"
    );
}

/// 关闭拦截登记测试视图：空视图仅用于提供真实窗口句柄与关闭生命周期。
struct CloseRegistryHarness;

impl gpui_kit::Render for CloseRegistryHarness {
    /// 空根视图不参与布局，仅承载关闭拦截登记与窗口移除回归。
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        div().size_full()
    }
}

/// 拒绝关闭必须保留窗口与登记回调，后一次允许关闭才移除窗口并清理登记项。
#[gpui_kit::test]
fn close_registry_rejects_then_accepts_requested_close(cx: &mut gpui_kit::TestAppContext) {
    use crate::theme::window_controls::{
        WindowCloseRegistry, register_window_should_close, request_window_close,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| CloseRegistryHarness);
    let handle = vcx.windows()[0];
    let attempts = Rc::new(Cell::new(0usize));
    let allow = Rc::new(Cell::new(false));
    let attempts_handler = Rc::clone(&attempts);
    let allow_handler = Rc::clone(&allow);
    vcx.update(|window, cx| {
        assert_eq!(window.window_handle(), handle);
        register_window_should_close(window, cx, move |_, _| {
            attempts_handler.set(attempts_handler.get() + 1);
            allow_handler.get()
        });
    });

    // 第一次拒绝：窗口仍在、回调仍登记。
    vcx.update(request_window_close);
    assert_eq!(attempts.get(), 1);
    assert_eq!(vcx.windows().len(), 1);
    assert!(vcx.cx.read_global::<WindowCloseRegistry, _>(|registry, _| {
        registry.contains_window(handle.window_id())
    }));

    // 第二次允许：回调再次执行，窗口被移除且登记项清理。
    allow.set(true);
    vcx.update(request_window_close);
    assert_eq!(attempts.get(), 2);
    assert!(vcx.windows().is_empty());
    assert!(
        !vcx.cx.read_global::<WindowCloseRegistry, _>(
            |registry, _| registry.contains_window(handle.window_id())
        )
    );
}

/// OS 关闭入口共享同一回调：拒绝时保留登记，允许时同步清理登记项，避免窗口销毁后条目泄漏。
#[gpui_kit::test]
fn os_close_callback_cleans_registry_only_when_allowed(cx: &mut gpui_kit::TestAppContext) {
    use crate::theme::window_controls::{WindowCloseRegistry, register_window_should_close};
    use std::cell::Cell;
    use std::rc::Rc;

    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| CloseRegistryHarness);
    let handle = vcx.windows()[0];
    let allow = Rc::new(Cell::new(false));
    let attempts = Rc::new(Cell::new(0usize));
    let allow_handler = Rc::clone(&allow);
    let attempts_handler = Rc::clone(&attempts);
    vcx.update(|window, cx| {
        register_window_should_close(window, cx, move |_, _| {
            attempts_handler.set(attempts_handler.get() + 1);
            allow_handler.get()
        });
    });

    assert!(!vcx.simulate_close());
    assert_eq!(attempts.get(), 1);
    assert!(vcx.cx.read_global::<WindowCloseRegistry, _>(|registry, _| {
        registry.contains_window(handle.window_id())
    }));

    allow.set(true);
    assert!(vcx.simulate_close());
    assert_eq!(attempts.get(), 2);
    assert!(
        !vcx.cx.read_global::<WindowCloseRegistry, _>(
            |registry, _| registry.contains_window(handle.window_id())
        )
    );
}

/// 直接调用 `window.remove_window()` 绕过关闭拦截链时，应用级 `on_window_closed` 订阅
/// 仍必须自动清理登记项，避免回调及其捕获资源随程序化窗口销毁永久泄漏。
#[gpui_kit::test]
fn direct_remove_window_cleans_registry_entry(cx: &mut gpui_kit::TestAppContext) {
    use crate::theme::window_controls::{WindowCloseRegistry, register_window_should_close};

    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| CloseRegistryHarness);
    let handle = vcx.windows()[0];
    vcx.update(|window, cx| {
        register_window_should_close(window, cx, |_, _| true);
    });
    assert!(vcx.cx.read_global::<WindowCloseRegistry, _>(|registry, _| {
        registry.contains_window(handle.window_id())
    }));

    // 绕过 request_window_close / OS should_close 直接从应用侧移除窗口。
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    assert!(vcx.windows().is_empty());
    assert!(
        !vcx.cx.read_global::<WindowCloseRegistry, _>(
            |registry, _| registry.contains_window(handle.window_id())
        )
    );
}

/// 轻量 `on_press` 在回调里调用 `window.prevent_default()` 时，重查后的状态机不得进入 `Pressed` 或启动移动。
#[gpui_kit::test]
fn on_press_prevent_default_cancels_explicit_drag_press(cx: &mut gpui_kit::TestAppContext) {
    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| CloseRegistryHarness);
    let origin = point(px(10.0), px(10.0));
    let far = point(px(60.0), px(10.0));
    vcx.update(|window, cx| {
        let event = gpui_kit::MouseDownEvent {
            button: MouseButton::Left,
            position: origin,
            modifiers: gpui_kit::Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        };
        let handler: super::DragPressHandler = Box::new(|_, window, _| {
            window.prevent_default();
        });
        let mut state = WindowDragState::default();
        super::handle_explicit_drag_press(
            &mut state,
            origin,
            &event,
            false,
            window,
            cx,
            Some(&handler),
        );
        assert_eq!(state.phase, DragPhase::Idle);
        assert_eq!(
            state.capture_move(far, Some(MouseButton::Left), true, false),
            (DragAction::None, false)
        );
    });
}
