//! 选择器输入、异步目录与写事务；弹窗代次阻断迟到的回调。@author kongweiguang

use gpui_kit::{Context, Focusable as _, KeyDownEvent, ScrollStrategy, Window};
use nndesk_domain::{Device, DeviceId, QuickAppLaunchMode, QuickLaunchApp};
use uuid::Uuid;

use super::{
    MainConsoleView, NoticeKind,
    modals::{ConsoleModal, ModalInputScope, modal_focus_policy, modal_input_scope},
};
use crate::bridge::UiAppBridge;

impl MainConsoleView {
    /// 明确转移焦点且保留原查询，返回目录不重建选中集合。
    pub(super) fn set_manual(&mut self, manual: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.saving || (manual && self.picker.mode != QuickAppLaunchMode::DesktopQuick) {
            return;
        }
        self.picker.manual = manual;
        self.picker.save_error = None;
        if !manual
            && (self.picker.quota == 0
                || matches!(self.active_modal, Some(ConsoleModal::QuickAppPicker { device_id }) if !self.apps_online(device_id)))
        {
            window.focus(&self.app_modal_focus, cx);
            cx.notify();
            return;
        }
        let input = if manual {
            &self.quick_app_name_input
        } else {
            &self.quick_app_search
        };
        window.focus(&input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// 仅当前弹窗可消费结果，快速关闭重开同一设备也不串目录。
    pub(super) fn refresh_catalog(&mut self, id: DeviceId, cx: &mut Context<Self>) {
        if self.picker.loading
            || self.picker.saving
            || self.picker.quota == 0
            || !self.apps_online(id)
        {
            return;
        }
        self.picker.loading = true;
        self.picker.load_error = None;
        self.app_icons.retry(id);
        let generation = self.app_generation;
        let mode = self.picker.mode;
        let bridge = self.bridge.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if mode == QuickAppLaunchMode::StandaloneApp {
                        bridge.list_remote_standalone_apps(id)
                    } else {
                        bridge.list_remote_apps_v2(id)
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if generation == view.app_generation
                    && view.active_modal == Some(ConsoleModal::QuickAppPicker { device_id: id })
                {
                    view.picker
                        .loaded(result, &view.quick_app_search.read(cx).value());
                    view.picker_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 对所有模态弹层统一执行 Tab/Shift+Tab 焦点围栏、IME 组字守卫与 Esc 关闭并归还焦点，
    /// 同时将 Up/Down/Space/Enter 列表选择快捷键严格限定在快速启动选择器弹层内。
    pub(super) fn app_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (scope, policy, picker_device_id) = {
            let Some(modal) = self.active_modal.as_ref() else {
                return;
            };
            let picker_device_id = match modal {
                ConsoleModal::QuickAppPicker { device_id } => Some(*device_id),
                _ => None,
            };
            (
                modal_input_scope(modal),
                modal_focus_policy(modal),
                picker_device_id,
            )
        };
        let active_input = match scope {
            ModalInputScope::QuickApps => [
                &self.quick_app_search,
                &self.quick_app_name_input,
                &self.quick_app_path_input,
            ]
            .into_iter()
            .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::Rename => [&self.rename_device_input]
                .into_iter()
                .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::PortForward => [
                &self.pf_rule_name_input,
                &self.pf_local_port_input,
                &self.pf_remote_host_input,
                &self.pf_remote_port_input,
            ]
            .into_iter()
            .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::LanConnect => [&self.lan_connect_credential_input]
                .into_iter()
                .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::None => None,
        };
        if policy.guards_escape_ime()
            && active_input.is_some_and(|input| crate::is_ime_composing(input, window, cx))
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "tab" && policy.contains_tab_focus() {
            let advance = if event.keystroke.modifiers.shift {
                Window::focus_prev
            } else {
                Window::focus_next
            };
            advance(window, cx);
            if !self.app_modal_focus.contains_focused(window, cx) {
                if event.keystroke.modifiers.shift {
                    window.focus(&self.app_modal_end, cx);
                    window.focus_prev(cx);
                } else {
                    window.focus(&self.app_modal_focus, cx);
                    window.focus_next(cx);
                }
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if matches!(key, "escape" | "esc") && policy.closes_on_escape() {
            self.close_modal_and_clear_lan_credential(window, cx);
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if !policy.uses_picker_shortcuts() {
            return;
        }
        let Some(device_id) = picker_device_id else {
            return;
        };
        let list = !self.picker.manual
            && !self.picker.loading
            && self.picker.load_error.is_none()
            && self.apps_online(device_id);
        let count = self.picker.visible.len();
        match key {
            _ if self.picker.saving
                || (active_input.is_none() && !self.app_modal_focus.is_focused(window)) =>
            {
                return;
            }
            "up" | "down" if list && count > 0 => {
                self.picker.cursor = if key == "up" {
                    self.picker.cursor.saturating_sub(1)
                } else {
                    (self.picker.cursor + 1).min(count - 1)
                };
                self.picker_scroll
                    .scroll_to_item(self.picker.cursor, ScrollStrategy::Nearest);
            }
            "space" | " " if list && count > 0 => self.picker.toggle(self.picker.cursor),
            "enter" | "return"
                if self.picker.manual || (list && !self.picker.selected.is_empty()) =>
            {
                self.submit_apps(device_id, cx)
            }
            "enter" | "return" if list => self.picker.toggle(self.picker.cursor),
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    /// 手动路径仅供桌面快速启动，独立模式必须携带远端目录标识。
    pub(super) fn submit_apps(&mut self, id: DeviceId, cx: &mut Context<Self>) {
        let mode = self.picker.mode;
        let apps = if self.picker.manual && mode == QuickAppLaunchMode::DesktopQuick {
            let app = QuickLaunchApp {
                id: Uuid::new_v4(),
                launch_mode: mode,
                app_id: None,
                name: self.quick_app_name_input.read(cx).value().trim().to_owned(),
                executable_path: self.quick_app_path_input.read(cx).value().trim().to_owned(),
                args: Vec::new(),
                icon_key: None,
            };
            if let Err(error) = app.validate() {
                self.picker.save_error = Some(error.to_string());
                cx.notify();
                return;
            }
            vec![app]
        } else {
            if self.picker.loading || !self.apps_online(id) || self.picker.load_error.is_some() {
                return;
            }
            self.picker.batch()
        };
        if apps.is_empty() || apps.len() > self.picker.quota {
            return;
        }
        self.edit_apps(
            move |bridge| bridge.batch_add_quick_apps(id, mode, apps),
            cx,
        );
    }

    /// 一次只提交一个写事务，关闭后仍更新设备快照，但不得关闭后来打开的弹窗。
    pub(super) fn edit_apps(
        &mut self,
        edit: impl FnOnce(&dyn UiAppBridge) -> Result<Device, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.picker.saving {
            return;
        }
        self.picker.saving = true;
        self.picker.save_error = None;
        let generation = self.app_generation;
        let modal = self.active_modal.clone();
        let bridge = self.bridge.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { edit(bridge.as_ref()) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if result.is_ok() {
                    view.refresh_snapshots(cx);
                }
                if generation == view.app_generation && view.active_modal == modal {
                    if view.picker.finish(result)
                        && matches!(modal, Some(ConsoleModal::QuickAppPicker { .. }))
                    {
                        view.close_modal(cx);
                    }
                } else if let Err(error) = result {
                    view.show_notice(NoticeKind::Error, error, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}
