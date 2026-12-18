//! 先处理本地关闭和菜单导航，其余键盘事件复用会话 HID 与修饰键跟踪。
//! @author kongweiguang

use gpui_kit::{Context, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, Window};
use nndesk_application::ReliableInputEvent;
use nndesk_domain::AccessMode;

use super::{AppWindowInputEvent, StandaloneAppLocalAction, StandaloneAppWindowView, menu::Action};
use crate::{InputBridge, KeyDispatchOutcome, LocalShortcutAction};

/// 方向键与 Tab 共用同一环形选择模型，空动作集和未知按键不改变选择。
pub(super) fn keyboard_selection(
    key: &str,
    shift: bool,
    selection: usize,
    count: usize,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match key {
        "up" | "left" => Some((selection + count - 1) % count),
        "tab" if shift => Some((selection + count - 1) % count),
        "down" | "right" | "tab" => Some((selection + 1) % count),
        _ => None,
    }
}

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
    /// 普通按键走输入门禁；账本产生的抬键和清理释放走独立出口，拒绝桌面显示器输入类型。
    fn send_key(&self, event: ReliableInputEvent) {
        let event = match event {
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
            ReliableInputEvent::ReleaseAllModifiers => {
                self.interaction.release();
                return;
            }
            _ => return,
        };
        if matches!(
            event,
            AppWindowInputEvent::Key {
                state: nndesk_application::KeyState::Released,
                ..
            }
        ) {
            self.interaction.send_paired_release(event);
        } else {
            self.interaction.send_input(event);
        }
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
                if let Some(next) = keyboard_selection(key, mods.shift, self.selection, count) {
                    self.selection = next;
                    self.scroll.scroll_to_item(self.selection);
                    cx.notify();
                }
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

    ///只有账本中真实按下的键才产生抬键；Launching/首帧等待期间也必须完成配对释放。
    pub(super) fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(event) = self
            .keyboard
            .on_key_up(&event.keystroke, AccessMode::FullControl)
        {
            self.send_key(event);
        }
        cx.stop_propagation();
    }

    /// 就绪时正常处理修饰键；阻塞期只消费已有持键的释放，不登记新的远端按下。
    pub(super) fn modifiers(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let events = if self.interaction.accepts_input() {
            self.keyboard
                .on_modifiers_changed(event.modifiers, AccessMode::FullControl)
        } else {
            self.keyboard
                .on_modifiers_changed_release_only(event.modifiers, AccessMode::FullControl)
        };
        for event in events {
            self.send_key(event);
        }
    }
}
