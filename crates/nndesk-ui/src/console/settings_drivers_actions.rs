//! 设置页「驱动」分页的后台异步驱动运维动作与下拉选择器状态同步子模块。
//!
//! 职责边界：
//! - 全部驱动探测、随包 MttVDD 安装/修复与 Steam WHQL 声卡启用均在后台线程执行，零阻塞 GPUI 主线程；
//! - 同步维护 `display_driver_select` 与 `audio_driver_select` 两个原生 `gpui_kit::component::select::SelectState`
//!   实体，确保刷新、安装、切换偏好或驱动热插拔后，下拉选项与选中态始终闭环一致。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    Context, Entity, Subscription, Window,
    component::{
        IndexPath,
        select::{SelectEvent, SelectState},
    },
    prelude::*,
};

use crate::console::{
    MainConsoleView, NoticeKind,
    settings_drivers::{
        DRIVER_AUTO_VALUE, DriverActionTarget, DriverBusyState, DriverSelectItem,
        build_audio_driver_select_items, build_display_driver_select_items,
    },
};

/// 驱动下拉框实体句柄类型别名，简化视图结构体与初始化签名。
pub(crate) type DriverSelectEntity = Entity<SelectState<Vec<DriverSelectItem>>>;

/// 供 `MainConsoleView::new` 一次性构造虚拟屏与虚拟声卡两个 `SelectState` 并绑定自动保存订阅。
pub(crate) fn init_driver_select_controls(
    snapshot: &crate::bridge::PeripheralDriverSnapshot,
    prefs: &crate::bridge::UiExtraPreferences,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) -> (DriverSelectEntity, DriverSelectEntity, Vec<Subscription>) {
    let (display_items, display_selected) = build_display_driver_select_items(
        &snapshot.virtual_display,
        prefs.preferred_virtual_display_driver.as_deref(),
    );
    let display_ix = find_item_index(&display_items, &display_selected);
    let display_select = cx.new(|cx| SelectState::new(display_items, display_ix, window, cx));

    let (audio_items, audio_selected) = build_audio_driver_select_items(
        &snapshot.virtual_audio,
        prefs.preferred_virtual_audio_driver.as_deref(),
    );
    let audio_ix = find_item_index(&audio_items, &audio_selected);
    let audio_select = cx.new(|cx| SelectState::new(audio_items, audio_ix, window, cx));

    let display_sub = cx.subscribe_in(
        &display_select,
        window,
        |view, _, event: &SelectEvent<Vec<DriverSelectItem>>, window, cx| {
            let SelectEvent::Confirm(Some(chosen)) = event else {
                return;
            };
            let next = normalize_confirmed_choice(chosen);
            if view.ui_prefs.preferred_virtual_display_driver == next {
                return;
            }
            view.driver_snapshot_generation = view.driver_snapshot_generation.wrapping_add(1);
            if view
                .commit_ui_prefs_change(|p| p.preferred_virtual_display_driver = next.clone(), cx)
            {
                view.peripheral_drivers = view.bridge.peripheral_driver_snapshot();
                sync_driver_select_states(view, window, cx);
                let msg = if next.is_none() {
                    "Virtual display driver switched to automatic selection (recommended)"
                } else {
                    "Preferred virtual display driver updated; it takes effect for new virtual displays immediately"
                };
                view.show_notice(NoticeKind::Success, msg, cx);
            } else {
                sync_driver_select_states(view, window, cx);
            }
        },
    );

    let audio_sub = cx.subscribe_in(
        &audio_select,
        window,
        |view, _, event: &SelectEvent<Vec<DriverSelectItem>>, window, cx| {
            let SelectEvent::Confirm(Some(chosen)) = event else {
                return;
            };
            let next = normalize_confirmed_choice(chosen);
            if view.ui_prefs.preferred_virtual_audio_driver == next {
                return;
            }
            view.driver_snapshot_generation = view.driver_snapshot_generation.wrapping_add(1);
            if view.commit_ui_prefs_change(|p| p.preferred_virtual_audio_driver = next.clone(), cx)
            {
                view.peripheral_drivers = view.bridge.peripheral_driver_snapshot();
                sync_driver_select_states(view, window, cx);
                let msg = if next.is_none() {
                    "Virtual microphone sound card switched to automatic selection (recommended)"
                } else {
                    "Preferred virtual microphone sound card updated; it takes effect the next time the virtual microphone is enabled"
                };
                view.show_notice(NoticeKind::Success, msg, cx);
            } else {
                sync_driver_select_states(view, window, cx);
            }
        },
    );

    (display_select, audio_select, vec![display_sub, audio_sub])
}

/// 将最新的 `peripheral_drivers` 与 `ui_prefs` 投影同步至两个原生 `SelectState`。
pub(crate) fn sync_driver_select_states(
    view: &MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let (display_items, display_selected) = build_display_driver_select_items(
        &view.peripheral_drivers.virtual_display,
        view.ui_prefs.preferred_virtual_display_driver.as_deref(),
    );
    let display_ix = find_item_index(&display_items, &display_selected);
    view.display_driver_select.update(cx, |state, cx| {
        state.set_items(display_items, window, cx);
        state.set_selected_index(display_ix, window, cx);
    });

    let (audio_items, audio_selected) = build_audio_driver_select_items(
        &view.peripheral_drivers.virtual_audio,
        view.ui_prefs.preferred_virtual_audio_driver.as_deref(),
    );
    let audio_ix = find_item_index(&audio_items, &audio_selected);
    view.audio_driver_select.update(cx, |state, cx| {
        state.set_items(audio_items, window, cx);
        state.set_selected_index(audio_ix, window, cx);
    });
}

/// 在后台线程静默刷新本机虚拟外设驱动快照（切入「驱动」分页时自动调用，去重防重入、代次防旧覆盖且无冗余 Toast）。
pub(crate) fn trigger_silent_refresh_peripheral_drivers(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() || view.driver_silent_refresh_in_flight {
        return;
    }
    view.driver_silent_refresh_in_flight = true;
    let expected_gen = view.driver_snapshot_generation;
    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.refresh_peripheral_drivers() })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.driver_silent_refresh_in_flight = false;
            if view.peripheral_driver_busy.is_some() {
                return;
            }
            if let Ok(snapshot) = result {
                // 若后台探测期间用户已变更驱动偏好，回读基于最新偏好的即时投影，严禁旧快照覆盖新选择。
                view.peripheral_drivers = if view.driver_snapshot_generation == expected_gen {
                    snapshot
                } else {
                    view.bridge.peripheral_driver_snapshot()
                };
                sync_driver_select_states(view, window, cx);
                cx.notify();
            }
        });
    })
    .detach();
}

/// 在后台线程主动刷新本机虚拟外设驱动快照并即时更新视图与下拉列表，失败时展示语义错误条与底部通知。
pub(crate) fn trigger_refresh_peripheral_drivers(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.driver_snapshot_generation = view.driver_snapshot_generation.wrapping_add(1);
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::Refresh,
        "Detecting…",
    ));
    cx.notify();

    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.refresh_peripheral_drivers() })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.peripheral_driver_busy = None;
            match result {
                Ok(snapshot) => {
                    view.peripheral_drivers = snapshot;
                    sync_driver_select_states(view, window, cx);
                    view.show_notice(
                        NoticeKind::Info,
                        "Virtual peripheral driver status refreshed",
                        cx,
                    );
                }
                Err(err) => {
                    view.peripheral_drivers.last_error = Some(err.clone());
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 在后台线程触发随包虚拟显示器驱动一键安装或修复；完成后同步最新快照与下拉列表。
pub(crate) fn trigger_install_virtual_display_driver(
    view: &mut MainConsoleView,
    is_repair: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.driver_snapshot_generation = view.driver_snapshot_generation.wrapping_add(1);
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::VirtualDisplay,
        if is_repair {
            "Repairing…"
        } else {
            "Installing…"
        },
    ));
    view.peripheral_drivers.last_error = None;
    view.show_notice(
        NoticeKind::Info,
        if is_repair {
            "Repairing the virtual display driver…"
        } else {
            "Installing the virtual display driver…"
        },
        cx,
    );

    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let outcome = bridge.install_virtual_display_driver();
                let snapshot = bridge.peripheral_driver_snapshot();
                (outcome, snapshot)
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.peripheral_driver_busy = None;
            let (outcome, mut snapshot) = result;
            match outcome {
                Ok(msg) => {
                    snapshot.last_error = None;
                    view.peripheral_drivers = snapshot;
                    sync_driver_select_states(view, window, cx);
                    view.show_notice(NoticeKind::Success, msg, cx);
                }
                Err(err) => {
                    snapshot.last_error = Some(err.clone());
                    view.peripheral_drivers = snapshot;
                    sync_driver_select_states(view, window, cx);
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 在后台线程启用本机 Steam 官方 WHQL 虚拟音频驱动；完成后同步最新快照与下拉列表。
pub(crate) fn trigger_enable_steam_virtual_audio(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.peripheral_driver_busy.is_some() {
        return;
    }
    view.driver_snapshot_generation = view.driver_snapshot_generation.wrapping_add(1);
    view.peripheral_driver_busy = Some(DriverBusyState::new(
        DriverActionTarget::VirtualAudio,
        "Enabling…",
    ));
    view.peripheral_drivers.last_error = None;
    view.show_notice(
        NoticeKind::Info,
        "Enabling the Steam virtual sound card…",
        cx,
    );

    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let outcome = bridge.enable_steam_virtual_audio();
                let snapshot = bridge.peripheral_driver_snapshot();
                (outcome, snapshot)
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.peripheral_driver_busy = None;
            let (outcome, mut snapshot) = result;
            match outcome {
                Ok(msg) => {
                    snapshot.last_error = None;
                    view.peripheral_drivers = snapshot;
                    sync_driver_select_states(view, window, cx);
                    view.show_notice(NoticeKind::Success, msg, cx);
                }
                Err(err) => {
                    snapshot.last_error = Some(err.clone());
                    view.peripheral_drivers = snapshot;
                    sync_driver_select_states(view, window, cx);
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 通过桥接安全打开外部驱动官方下载页，失败时在错误条与通知栏清晰提示。
pub(crate) fn trigger_open_driver_url(
    view: &mut MainConsoleView,
    url: String,
    success_notice: &'static str,
    cx: &mut Context<MainConsoleView>,
) {
    match view.bridge.open_external_driver_url(&url) {
        Ok(()) => {
            view.peripheral_drivers.last_error = None;
            view.show_notice(NoticeKind::Info, success_notice, cx);
        }
        Err(err) => {
            view.peripheral_drivers.last_error = Some(err.clone());
            view.show_notice(NoticeKind::Error, err, cx);
        }
    }
}

/// 将下拉框确认值映射为持久化驱动偏好（`"auto"` 或空白折叠为 `None`）。
fn normalize_confirmed_choice(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DRIVER_AUTO_VALUE) {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 在有序下拉项列表中查找目标值的 `IndexPath`。
fn find_item_index(items: &[DriverSelectItem], value: &str) -> Option<IndexPath> {
    if value.is_empty() {
        return None;
    }
    items
        .iter()
        .position(|item| item.value.eq_ignore_ascii_case(value))
        .map(|row| IndexPath::default().row(row))
}
