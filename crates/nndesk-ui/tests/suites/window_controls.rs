//! 窗口控制按钮跨平台可见性与显式点击回归套件：
//! - Linux `Decorations::Server` 隐藏自绘三键且布局计数同步为 0，CSD `Client` 保持三键；
//! - Windows 常规态继续依赖原生 `WindowControlArea`，全屏态改挂显式点击动作；
//! - 全屏点击最大化/还原键必须退出全屏，关闭键仍经过统一关闭拦截链。
//!
//! @author kongweiguang

use super::*;
#[cfg(target_os = "windows")]
use crate::session::input_bridge::current_local_os;
use gpui_kit::WindowControls;
use nndesk_domain::DeviceOs;

/// 构造全能力的窗口控制能力描述，避免依赖测试平台默认值。
fn full_controls() -> WindowControls {
    WindowControls {
        fullscreen: true,
        maximize: true,
        minimize: true,
        window_menu: true,
    }
}

/// Linux server-side decorations 由窗口管理器绘制标题栏与控制按钮，应用侧必须隐藏三键并同步归零布局计数；
/// CSD/无边框 Floater 请求客户端装饰时仍由应用绘制，Windows 不受 decorations 影响保持三键。
#[test]
fn linux_server_decorations_hide_controls_while_csd_floating_keep_them() {
    let csd = Decorations::Client {
        tiling: gpui_kit::Tiling::default(),
    };
    let ssd = Decorations::Server;

    assert!(!renders_native_window_controls(DeviceOs::Linux, ssd));
    assert!(renders_native_window_controls(DeviceOs::Linux, csd));
    assert!(renders_native_window_controls(DeviceOs::Windows, ssd));
    assert!(renders_native_window_controls(DeviceOs::Windows, csd));
    assert!(!renders_native_window_controls(DeviceOs::MacOs, csd));

    assert_eq!(
        visible_window_control_count_for(DeviceOs::Linux, ssd, full_controls()),
        0
    );
    assert_eq!(
        visible_window_control_count_for(DeviceOs::Linux, csd, full_controls()),
        3
    );
    assert_eq!(
        visible_window_control_count_for(DeviceOs::Windows, ssd, full_controls()),
        3
    );
    assert_eq!(
        visible_window_control_count_for(DeviceOs::MacOs, csd, full_controls()),
        0
    );

    let close_only = WindowControls {
        minimize: false,
        maximize: false,
        ..full_controls()
    };
    assert_eq!(
        visible_window_control_count_for(DeviceOs::Linux, csd, close_only),
        1
    );
    assert_eq!(
        visible_window_control_count_for(DeviceOs::Linux, ssd, close_only),
        0
    );
}

/// 显式窗口控制动作门控：Linux 始终显式派发，Windows 仅全屏启用，macOS 永不启用。
#[test]
fn explicit_window_controls_gate_matches_platform_and_fullscreen() {
    for fullscreen in [false, true] {
        assert!(uses_explicit_window_controls(DeviceOs::Linux, fullscreen));
        assert_eq!(
            uses_explicit_window_controls(DeviceOs::Windows, fullscreen),
            fullscreen
        );
        assert_eq!(
            uses_explicit_window_controls(DeviceOs::Unknown, fullscreen),
            fullscreen
        );
        assert!(!uses_explicit_window_controls(DeviceOs::MacOs, fullscreen));
    }
}

/// 全屏状态下渲染测试控件的最小视图；仅非 macOS 显式动作测试使用，避免 macOS 死代码告警。
#[cfg(not(target_os = "macos"))]
struct WindowControlsHarness;

#[cfg(not(target_os = "macos"))]
impl gpui_kit::Render for WindowControlsHarness {
    /// 渲染原生窗口三键组，供真实 GPUI 点击派发验证全屏显式动作。
    fn render(
        &mut self,
        window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        let theme = ThemeTokens::from_dark(false, gpui_kit::px(16.0));
        div().size_full().child(native_window_controls(
            "wc-test",
            gpui_kit::px(44.0),
            window,
            theme,
        ))
    }
}

/// Linux 测试窗口默认处于 Server 装饰；切换为 Client 以保证 CSD 场景仍渲染控制键。
#[cfg(target_os = "linux")]
fn ensure_client_decorations(vcx: &gpui_kit::VisualTestContext) {
    let handle = vcx.windows()[0];
    vcx.cx.simulate_window_decorations_change(
        handle,
        Decorations::Client {
            tiling: gpui_kit::Tiling::default(),
        },
    );
}

/// 全屏下点击“最大化/还原”必须通过显式动作退出全屏，而不是触发无效的系统最大化命令。
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn fullscreen_max_control_exits_fullscreen_via_explicit_click(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| WindowControlsHarness);
    #[cfg(target_os = "linux")]
    ensure_client_decorations(vcx);
    vcx.update(|window, _| window.toggle_fullscreen());
    vcx.run_until_parked();
    assert!(vcx.update(|window, _| window.is_fullscreen()));

    vcx.update(|window, cx| {
        window.render_frame(cx);
        window.click(("wc-test", 2u32), cx);
    });
    assert!(
        !vcx.update(|window, _| window.is_fullscreen()),
        "全屏态点击最大化/还原键必须退出全屏"
    );
}

/// 全屏下点击关闭键必须经过统一关闭拦截链：拒绝时保留窗口并维持登记，允许后才移除窗口。
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn fullscreen_close_control_respects_interception_chain(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;
    use std::cell::Cell;
    use std::rc::Rc;

    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| WindowControlsHarness);
    #[cfg(target_os = "linux")]
    ensure_client_decorations(vcx);
    let attempts = Rc::new(Cell::new(0usize));
    let allow = Rc::new(Cell::new(false));
    let attempts_handler = Rc::clone(&attempts);
    let allow_handler = Rc::clone(&allow);
    vcx.update(|window, cx| {
        register_window_should_close(window, cx, move |_, _| {
            attempts_handler.set(attempts_handler.get() + 1);
            allow_handler.get()
        });
    });
    vcx.update(|window, _| window.toggle_fullscreen());
    vcx.run_until_parked();
    assert!(vcx.update(|window, _| window.is_fullscreen()));

    vcx.update(|window, cx| {
        window.render_frame(cx);
        window.click(("wc-test", 3u32), cx);
    });
    assert_eq!(attempts.get(), 1);
    assert_eq!(vcx.windows().len(), 1, "拦截拒绝时窗口必须保留");

    allow.set(true);
    vcx.update(|window, cx| {
        window.render_frame(cx);
        window.click(("wc-test", 3u32), cx);
    });
    vcx.run_until_parked();
    assert_eq!(attempts.get(), 2);
    assert!(vcx.windows().is_empty(), "拦截允许后窗口必须移除");
}

/// Windows 非全屏必须继续走原生命中测试，不得额外挂载显式回调导致系统命令与客户端动作双重点击；
/// 测试平台 `zoom` 未实现，若错误挂载显式动作点击会直接 panic，从而锁定门控逻辑。
#[cfg(target_os = "windows")]
#[gpui_kit::test]
fn windows_non_fullscreen_controls_do_not_attach_explicit_click(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    assert_eq!(current_local_os(), DeviceOs::Windows);
    cx.update(gpui_kit::init);
    let (_, vcx) = cx.add_window_view(|_, _| WindowControlsHarness);
    assert!(!vcx.update(|window, _| window.is_fullscreen()));

    vcx.update(|window, cx| {
        window.render_frame(cx);
        window.click(("wc-test", 2u32), cx);
    });
    assert!(!vcx.update(|window, _| window.is_fullscreen()));
}
