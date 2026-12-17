//! 先处理本地关闭和菜单导航，其余键盘事件复用会话 HID 与修饰键跟踪。
//! @author kongweiguang

use gpui_kit::{Context, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, Window};
use nndesk_application::ReliableInputEvent;
use nndesk_domain::AccessMode;

use super::{AppWindowInputEvent, StandaloneAppLocalAction, StandaloneAppWindowView, menu::Action};
use crate::{InputBridge, KeyDispatchOutcome, LocalShortcutAction};

/// 键盘只激活当前可见动作，按住回车或空格不得重复提交。
pub(super) fn keyboard_activation(
    key: &str,
    held: bool,
    actions: &[(Action, String)],
    selection: usize,
) -> Option<Action> {
    if held || !matches!(key, "enter" | "space") || actions.is_empty() {
        return None;
    }
    Some(actions[selection % actions.len()].0)
}

impl StandaloneAppWindowView {
    /// 只提取键盘事件，拒绝所有带桌面显示器标识的输入类型。
    fn send_key(&self, event: ReliableInputEvent) {
        self.interaction.send_input(match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            } => AppWindowInputEvent::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            },
            ReliableInputEvent::UnicodeText { text } => AppWindowInputEvent::Text { text },
            ReliableInputEvent::ReleaseAllModifiers => AppWindowInputEvent::ReleaseAllModifiers,
            _ => return,
        });
    }

    /// 本地快捷键优先，菜单和候选列表复用方向键、Tab 与回车导航。
    pub(super) fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        let key = stroke.key.as_str();
        let mods = stroke.modifiers;
        cx.stop_propagation();
        if mods.alt && key == "f4" && !mods.control && !mods.shift && !mods.platform {
            if !event.is_held {
                self.handle_local_action(StandaloneAppLocalAction::DetachWindow, window, cx);
            }
        } else if let Some(action) = InputBridge::match_remote_app_local_shortcut(stroke) {
            if !event.is_held {
                let pre_events = self.keyboard.release_for_local_shortcut(
                    AccessMode::FullControl,
                    self.interaction.streaming(),
                );
                pre_events
                    .into_iter()
                    .for_each(|event| self.send_key(event));
                let local = match action {
                    LocalShortcutAction::ToggleControlCenter => {
                        StandaloneAppLocalAction::ToggleMenu
                    }
                    LocalShortcutAction::ToggleFullscreen => {
                        StandaloneAppLocalAction::ToggleFullscreen
                    }
                    _ => return,
                };
                self.handle_local_action(local, window, cx);
            }
        } else if self.interaction.menu_open
            || !self.interaction.streaming()
            || self.waiting_for_frame()
            || self.soft_recovery_blocked().is_some()
        {
            let actions = self.actions();
            if key == "escape" && self.interaction.menu_open {
                self.toggle_menu(window, cx);
            } else if !actions.is_empty() {
                let count = actions.len();
                if let Some(action) =
                    keyboard_activation(key, event.is_held, &actions, self.selection)
                {
                    self.activate(action, window, cx);
                    return;
                }
                match key {
                    "up" | "left" => self.selection = (self.selection + count - 1) % count,
                    "tab" if mods.shift => self.selection = (self.selection + count - 1) % count,
                    "down" | "right" | "tab" => self.selection = (self.selection + 1) % count,
                    _ => return,
                }
                self.scroll.scroll_to_item(self.selection);
                cx.notify();
            }
        } else if self.interaction.accepts_input() {
            match self
                .keyboard
                .on_key_down_remote_app(stroke, AccessMode::FullControl, true, false)
            {
                KeyDispatchOutcome::RemoteEvents(events) => {
                    events.into_iter().for_each(|event| self.send_key(event))
                }
                KeyDispatchOutcome::LocalShortcut { pre_events, .. } => pre_events
                    .into_iter()
                    .for_each(|event| self.send_key(event)),
                KeyDispatchOutcome::Ignored => {}
            }
        }
    }

    /// 仅转发配对成功的按键释放，避免把菜单快捷键的尾事件发给远端。
    pub(super) fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.interaction.accepts_input()
            && let Some(event) = self
                .keyboard
                .on_key_up(&event.keystroke, AccessMode::FullControl)
        {
            self.send_key(event);
        }
        cx.stop_propagation();
    }

    /// 遮罩期间不更新远端按键追踪，重获控制时从干净的修饰键集合开始。
    pub(super) fn modifiers(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.interaction.accepts_input() {
            for event in self
                .keyboard
                .on_modifiers_changed(event.modifiers, AccessMode::FullControl)
            {
                self.send_key(event);
            }
        }
    }
}
