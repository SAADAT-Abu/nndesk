//! 原生 GPUI 远程终端窗口 `38px` 无框顶栏与多会话页签栏：
//! 支持最多 5 个命名持久化终端会话切换、双击/图标行内重命名、`×` 销毁、
//! `+` 新建 PowerShell 与 `▾` 选择 CMD / Bash 或附着远端后台持久会话。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, SharedString, Window,
    anchored,
    assets::IconName,
    component::{Icon, input::Input, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_application::MAX_PERSISTENT_TERMINAL_SESSIONS;

use crate::{
    session::input_bridge::current_local_os,
    terminal::TerminalView,
    theme::{
        ThemeTokens,
        ui_popup::{popup_divider, popup_surface, submenu_group_title, submenu_option_row},
        ui_surface::{native_window_controls, session_topbar_budget, visible_window_control_count},
    },
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 渲染远程终端窗口顶部 `38px` 页签栏与窗口控制簇：
/// 整条顶栏作为外层 `WindowDragRegion`，页签间隙、标题空白区与左右边距均可拖；
/// 页签、行内重命名/关闭、新建/Shell 菜单与粘贴按钮各自精确 `.occlude()` 防拖动抢占，
/// Shell 菜单展开时按下外层拖动区先收起菜单并允许继续拖动。
pub(super) fn render_topbar(
    view: &TerminalView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<TerminalView>,
) -> AnyElement {
    let budget = session_topbar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );
    let can_open_more = view.tabs.len() < MAX_PERSISTENT_TERMINAL_SESSIONS;
    let menu_open = view.shell_menu_open;

    let mut tabs_row = div()
        .id("terminal-tabs-row")
        .flex()
        .items_end()
        .h_full()
        .min_w_0()
        .flex_shrink(1.0)
        .gap(px(4.0))
        .pt(px(6.0));

    for (idx, tab) in view.tabs.iter().enumerate() {
        let is_active = idx == view.active_tab;
        let is_renaming = view.renaming_session_id.as_deref() == Some(tab.info.session_id.as_str());
        let session_id = tab.info.session_id.clone();
        let rename_sid = session_id.clone();
        let close_sid = session_id.clone();
        let tab_el_id = SharedString::from(format!("term-tab-{idx}"));
        let edit_btn_id = SharedString::from(format!("term-tab-rename-{idx}"));
        let close_btn_id = SharedString::from(format!("term-tab-close-{idx}"));
        let label = tab.info.name.clone();
        let alive = tab.info.alive;

        tabs_row = tabs_row.child(
            div()
                .id(tab_el_id)
                .titlebar_occlude()
                .h(px(31.0))
                .min_w(px(96.0))
                .max_w(px(210.0))
                .px(px(9.0))
                .rounded_t(px(7.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(theme.text_xs)
                .when(is_active, |el| {
                    el.border_1()
                        .border_b_0()
                        .border_color(theme.border)
                        .bg(theme.term_bg)
                        .text_color(theme.term_fg)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!is_active, |el| {
                    el.text_color(theme.muted)
                        .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.select_tab(idx, window, cx);
                }))
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .size(px(13.0))
                        .text_color(if !alive {
                            theme.subtle
                        } else if is_active {
                            theme.accent
                        } else {
                            theme.muted
                        }),
                )
                .child(if is_renaming {
                    div()
                        .id("term-rename-input-host")
                        .titlebar_occlude()
                        .w(px(108.0))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(&view.rename_input).appearance(false))
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(if alive {
                            label
                        } else {
                            format!("{label} (exited)")
                        })
                        .into_any_element()
                })
                .when(!is_renaming && is_active, |el| {
                    el.child(
                        div()
                            .id(edit_btn_id)
                            .titlebar_occlude()
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded(px(4.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(theme.muted)
                            .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                            .tooltip(|window, cx| Tooltip::new("Rename session").build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.begin_rename_session(&rename_sid, window, cx);
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::SquarePen).size(px(11.0))),
                    )
                })
                .child(
                    div()
                        .id(close_btn_id)
                        .titlebar_occlude()
                        .w(px(16.0))
                        .h(px(16.0))
                        .rounded(px(4.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted)
                        .hover(move |s| s.bg(theme.hover).text_color(theme.danger))
                        .tooltip(|window, cx| {
                            Tooltip::new("Terminate and close this session").build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.kill_session_tab(&close_sid, window, cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::X).size(px(11.0))),
                ),
        );
    }

    tabs_row = tabs_row.child(
        div()
            .relative()
            .mb(px(3.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .id("term-new-default-btn")
                    .titlebar_occlude()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(theme.radius_ctrl)
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(can_open_more, |b| {
                        b.cursor_pointer()
                            .text_color(theme.muted)
                            .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                    })
                    .when(!can_open_more, |b| {
                        b.opacity(0.45)
                            .cursor_not_allowed()
                            .text_color(theme.subtle)
                    })
                    .tooltip(move |window, cx| {
                        Tooltip::new(if can_open_more {
                            "New system default persistent terminal session"
                        } else {
                            "Reached the limit of 5 persistent terminals"
                        })
                        .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.open_new_session(None, Some(window), cx);
                        cx.stop_propagation();
                    }))
                    .child(Icon::new(IconName::Plus).size(px(14.0))),
            )
            .child(
                div()
                    .id("term-shell-menu-btn")
                    .titlebar_occlude()
                    .w(px(18.0))
                    .h(px(26.0))
                    .rounded(theme.radius_sm)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(if menu_open {
                        theme.accent
                    } else {
                        theme.subtle
                    })
                    .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                    .when(!menu_open, |b| {
                        b.tooltip(|window, cx| {
                            Tooltip::new(
                                "Choose a shell type or attach to a background persistent session",
                            )
                            .build(window, cx)
                        })
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.toggle_shell_menu(cx);
                        cx.stop_propagation();
                    }))
                    .child(Icon::new(IconName::ChevronDown).size(px(11.0))),
            )
            .when(menu_open, |host| {
                host.child(
                    div().absolute().top_full().left_0().child(
                        deferred(
                            anchored()
                                .anchor(Anchor::TopLeft)
                                .snap_to_window_with_margin(px(8.0))
                                .child(render_shell_and_attach_popover(view, theme, cx)),
                        )
                        .with_priority(2),
                    ),
                )
            }),
    );

    WindowDragRegion::new("nndesk-terminal-topbar")
        .w_full()
        .h(px(38.0))
        .flex_shrink_0()
        .bg(theme.surface)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .justify_between()
        .pl(px(budget.left_inset_px))
        .when(!budget.show_right_window_controls, |bar| bar.pr(px(10.0)))
        .when(menu_open, |drag| {
            drag.on_press(cx.listener(
                |view: &mut TerminalView, _: &MouseDownEvent, _window, cx| {
                    view.shell_menu_open = false;
                    cx.notify();
                },
            ))
        })
        .child(tabs_row)
        .child(
            div()
                .id("nndesk-terminal-topbar-drag")
                .h_full()
                .flex_1()
                .min_w(px(28.0))
                .flex()
                .items_center()
                .justify_end()
                .px(px(10.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(format!(
                            "{} · Persistent terminals ({}/{})",
                            view.device_name,
                            view.tabs.len(),
                            MAX_PERSISTENT_TERMINAL_SESSIONS
                        )),
                ),
        )
        .child(
            div()
                .h_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .id("term-paste-btn")
                        .titlebar_occlude()
                        .h(px(24.0))
                        .px(px(8.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.paste_from_clipboard(cx);
                        }))
                        .child(Icon::new(IconName::ClipboardPaste).size(px(12.0)))
                        .child("Paste"),
                )
                .when(budget.show_right_window_controls, |right| {
                    right.child(native_window_controls("terminal", px(38.0), window, theme))
                }),
        )
        .into_any_element()
}

/// 渲染新建不同类型 Shell 及重新附着远端后台持久化会话的下拉菜单。
fn render_shell_and_attach_popover(
    view: &TerminalView,
    theme: ThemeTokens,
    cx: &mut Context<TerminalView>,
) -> AnyElement {
    let mut panel = popup_surface(theme, px(236.0)).p(px(8.0));
    let shells = [
        (
            "term-open-default",
            "New system default shell (recommended)",
            None,
        ),
        ("term-open-zsh", "New zsh (macOS / Linux)", Some("zsh")),
        ("term-open-bash", "New bash (macOS / Linux)", Some("bash")),
        ("term-open-pwsh", "New PowerShell (Windows)", Some("pwsh")),
        (
            "term-open-cmd",
            "New CMD command prompt (Windows)",
            Some("cmd"),
        ),
    ];

    panel = panel.child(submenu_group_title(theme, "New persistent session"));
    for (id, label, shell_opt) in shells {
        panel = panel.child(
            submenu_option_row(id, theme, label, false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.shell_menu_open = false;
                    view.open_new_session(shell_opt.map(str::to_owned), Some(window), cx);
                })),
        );
    }

    let open_ids: Vec<&str> = view
        .tabs
        .iter()
        .map(|t| t.info.session_id.as_str())
        .collect();
    let detached: Vec<_> = view
        .remote_sessions_cache
        .iter()
        .filter(|s| !open_ids.contains(&s.session_id.as_str()))
        .cloned()
        .collect();

    if !detached.is_empty() {
        panel = panel
            .child(popup_divider(theme))
            .child(submenu_group_title(theme, "Attach to a background session"));
        for (idx, info) in detached.into_iter().enumerate() {
            let sid = info.session_id.clone();
            let row_id = SharedString::from(format!("term-attach-hist-{idx}"));
            let label = format!("{} ({})", info.name, info.shell);
            panel = panel.child(
                submenu_option_row(row_id, theme, label, false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.shell_menu_open = false;
                        view.attach_existing_session(&sid, Some(window), cx);
                    })),
            );
        }
    }

    div()
        .id("term-shell-menu-popover")
        .occlude()
        .pt(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(panel)
        .into_any_element()
}
