//! 远程桌面键鼠捕获与快捷键拦截桥接：`NndeskRemoteCaptured` 作用域、平台自适应本地保留组合键、
//! USB HID Usage Page 0x07 唯一键盘枢纽、`MacKeyMapping` 双向修饰键闭环、
//! macOS `Cmd` 吞 `KeyUp` 补偿、Windows `AltGr` 伪 `LCtrl` 过滤与失焦防卡键守卫。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::{Keystroke, Modifiers};
use nndesk_application::{
    KeyState, MacKeyMapping, ModifierMappingPolicy, MouseButton as ProtocolMouseButton,
    NormalizedCoord, ReliableInputEvent, hid,
};
use nndesk_domain::{AccessMode, DeviceOs};

#[path = "input_gesture.rs"]
mod gesture;
#[path = "input_keymap.rs"]
mod keymap;
pub use gesture::{MAX_PINCH_STEPS_PER_EVENT, PINCH_MICRO_STEPS_PER_UNIT};
pub use keymap::{
    LOCAL_CAPTURE_KEY_CONTEXT, REMOTE_APP_CAPTURED_KEY_CONTEXT, REMOTE_APP_KEY_CONTEXT,
    REMOTE_CANVAS_CAPTURED_KEY_CONTEXT, REMOTE_CANVAS_KEY_CONTEXT, REMOTE_TERMINAL_KEY_CONTEXT,
    bind_remote_passthrough_keys, current_local_os, format_local_shortcut, format_shortcut_for_os,
    hid_to_wire_scancode, is_modifier_hid, key_name_to_scancode, map_mouse_button,
    remote_passthrough_key_bindings, resolve_key_name_to_hid, settings_shortcut_labels_for_os,
    to_modifier_flags,
};

/// 最高优先级本地保留组合键动作，命中后绝不向远端透传按键并强制先释放已按下键与修饰键。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalShortcutAction {
    /// `Ctrl+Alt+F` / `⌃⌥F`：切换独占全屏。
    ToggleFullscreen,
    /// `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`：切换上一个远端显示器。
    PrevDisplay,
    /// `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`：切换下一个远端显示器。
    NextDisplay,
    /// `Ctrl+Alt+M` / `⌃⌥M`：打开或关闭控制中心弹出菜单。
    ToggleControlCenter,
    /// `Ctrl+Alt+Enter` / `⌃⌥↩`：切换锁定游戏鼠标（相对锁鼠模式）。
    ToggleCursorMode,
    /// `Ctrl+Alt+G` / `⌃⌥G`：隐藏/显示全屏顶部提示条。
    ToggleHideFullscreenStrip,
    /// `Ctrl+Alt+H` / `⌃⌥H`：显隐右下角网络状态监控浮窗 (HUD)。
    ToggleTelemetryHud,
    /// `Ctrl+Alt+End/Break` / `⌃⌥⌫/⌦`：向远端安全发送 `Ctrl+Alt+Del`。
    SendCtrlAltDel,
    /// `Ctrl+Alt+U` / `⌃⌥U`：切换小窗悬浮模式。
    ToggleMiniWindow,
    /// `Ctrl+Alt+T` / `⌃⌥T`：打开远程持久化终端窗口。
    OpenRemoteTerminal,
    /// `Alt+Shift+V` / `⌥⇧V`：启用或退出观看模式。
    ToggleViewOnly,
}

/// 按键决策结果：区分本地拦截（带防卡键释放）、远端可靠输入或忽略（如观看模式）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyDispatchOutcome {
    /// 命中本地保留组合键；`pre_events` 包含在执行本地动作前必须发往远端的防卡键事件。
    LocalShortcut {
        action: LocalShortcutAction,
        pre_events: Vec<ReliableInputEvent>,
    },
    /// 允许透传到远端的可靠键盘事件序列。
    RemoteEvents(Vec<ReliableInputEvent>),
    /// 观看模式、未映射按键或无需处理的事件，静默忽略。
    Ignored,
}

/// 已按下按键的线缆编码快照，保证释放时与按下时的 `(scancode, hid_usage)` 严格成对。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TrackedKey {
    pub(super) scancode: u32,
    pub(super) hid_usage: u16,
}

/// 四个修饰键槽位索引常量：用于成对追踪真实发往远端的修饰键 HID。
const MOD_SLOT_CTRL: usize = 0;
const MOD_SLOT_ALT: usize = 1;
const MOD_SLOT_SHIFT: usize = 2;
const MOD_SLOT_META: usize = 3;

/// 纯状态输入桥接器：维护跨平台修饰键映射、已按下按键表、macOS Cmd 吞键补偿与失焦防卡键守卫。
#[derive(Clone, Debug)]
pub struct InputBridge {
    pub(super) capturing: bool,
    pub(super) local_os: DeviceOs,
    pub(super) remote_os: DeviceOs,
    pub(super) mac_key_mapping: MacKeyMapping,
    pub(super) modifiers: Modifiers,
    pub(super) pressed_modifier_hids: [Option<TrackedKey>; 4],
    pub(super) pressed_keys: HashMap<u16, TrackedKey>,
    pub(super) cmd_held_keys: Vec<u16>,
    pub(super) pressed_mouse_buttons: HashMap<ProtocolMouseButton, u16>,
    pub(super) last_pointer: Option<NormalizedCoord>,
    pub(super) last_window_cursor: Option<(f32, f32)>,
    pub(super) pinch_accumulator: f32,
    pub(super) synthetic_pinch_modifier: Option<TrackedKey>,
}

impl Default for InputBridge {
    /// 以当前运行平台为 `local_os`、未知远端系统与默认 `MacKeyMapping` 构造未捕获桥接器。
    fn default() -> Self {
        Self::with_local_os(current_local_os())
    }
}

impl InputBridge {
    /// 创建处于未捕获初始态的输入桥接器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以显式本机操作系统构造输入桥接器，便于在任意宿主机上确定性测试 macOS / Linux / Windows 逻辑。
    pub fn with_local_os(local_os: DeviceOs) -> Self {
        Self {
            capturing: false,
            local_os,
            remote_os: DeviceOs::Unknown,
            mac_key_mapping: MacKeyMapping::default(),
            modifiers: Modifiers::none(),
            pressed_modifier_hids: [None; 4],
            pressed_keys: HashMap::new(),
            cmd_held_keys: Vec::new(),
            pressed_mouse_buttons: HashMap::new(),
            last_pointer: None,
            last_window_cursor: None,
            pinch_accumulator: 0.0,
            synthetic_pinch_modifier: None,
        }
    }

    /// 设置当前是否处于远端键鼠捕获状态。
    pub fn set_capturing(&mut self, capturing: bool) {
        self.capturing = capturing;
    }

    /// 返回当前是否正在捕获远端键鼠输入。
    pub const fn is_capturing(&self) -> bool {
        self.capturing
    }

    /// 返回当前是否应将系统级组合键（如 Win / Alt+Tab）透传给被控端。
    pub const fn should_forward_system_shortcuts(&self) -> bool {
        self.capturing
    }

    /// 返回桥接器当前的本机操作系统。
    pub const fn local_os(&self) -> DeviceOs {
        self.local_os
    }

    /// 更新远端被控主机操作系统（由 `ViewerSessionSnapshot.remote_os` 驱动）。
    pub fn set_remote_os(&mut self, remote_os: Option<DeviceOs>) {
        self.remote_os = remote_os.unwrap_or(DeviceOs::Unknown);
    }

    /// 返回当前已知的远端操作系统。
    pub const fn remote_os(&self) -> DeviceOs {
        self.remote_os
    }

    /// 更新用户配置的 `MacKeyMapping`（Win/Alt/Ctrl ↔ Command/Option/Control）。
    pub fn set_mac_key_mapping(&mut self, mapping: MacKeyMapping) {
        self.mac_key_mapping = mapping;
    }

    /// 返回当前生效的 `MacKeyMapping`。
    pub const fn mac_key_mapping(&self) -> MacKeyMapping {
        self.mac_key_mapping
    }

    /// 根据本机与远端操作系统组合及用户映射配置推导当前修饰键转换策略。
    pub const fn modifier_policy(&self) -> ModifierMappingPolicy {
        ModifierMappingPolicy::for_os_pair(self.local_os, self.remote_os, self.mac_key_mapping)
    }

    /// 返回当前已记录的本地修饰键状态。
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// 返回当前仍被追踪为按下状态的远端普通键数量，用于验证非推流态及失焦后零幽灵按键。
    pub fn tracked_key_count(&self) -> usize {
        self.pressed_keys.len()
    }

    /// 返回最近一次有效的画布归一化指针位置。
    pub const fn last_pointer(&self) -> Option<NormalizedCoord> {
        self.last_pointer
    }

    /// 识别严格 `Ctrl+Alt+<Key>`（macOS 即 `⌃⌥<Key>`）与 `Alt+Shift+V` 本地保留组合键；
    /// 存在无关额外修饰键时不误拦。
    ///
    /// 设计原因：直接经 `resolve_key_name_to_hid`（USB HID Usage Page 0x07 唯一真值源）判定物理按键，
    /// 彻底消灭平行字符串别名表，自动覆盖 `【`/`「`/`『`/`〔`/`［` 与全角字母等所有输入法变体：
    /// - 兼容 MacBook 无物理 `End`/`Break`：额外支持 `Backspace` / `Delete` 发送 `Ctrl+Alt+Del`；
    /// - 兼容 Linux 桌面占用 `Ctrl+Alt+←/→` 切工作区：额外支持 `[` / `]` 切换上一个 / 下一个屏幕；
    /// - 截图工具占用 `Ctrl+Alt+F` 时可用 `Ctrl+Alt+F11` 切换全屏，单独的 F11 仍走远端输入。
    /// - 支持 `Ctrl+Alt+U` 切换紧凑小窗模式、`Alt+Shift+V` 切换只读观看模式。
    pub fn match_local_shortcut(keystroke: &Keystroke) -> Option<LocalShortcutAction> {
        let m = keystroke.modifiers;
        let raw_hid = resolve_key_name_to_hid(&keystroke.key)?;
        if !m.control && m.alt && m.shift && !m.platform && !m.function {
            return (raw_hid == 0x19).then_some(LocalShortcutAction::ToggleViewOnly);
        }
        if !(m.control && m.alt && !m.shift && !m.platform && !m.function) {
            return None;
        }
        Self::ctrl_alt_action_for_hid(raw_hid)
    }

    /// UI 与 Windows 低级钩子共享保留动作表，平台适配只需转换物理键码。
    pub const fn ctrl_alt_action_for_hid(raw_hid: u16) -> Option<LocalShortcutAction> {
        match raw_hid {
            0x09 | 0x44 => Some(LocalShortcutAction::ToggleFullscreen), // F / F11
            0x50 | 0x2F => Some(LocalShortcutAction::PrevDisplay),      // Left / [
            0x4F | 0x30 => Some(LocalShortcutAction::NextDisplay),      // Right / ]
            0x10 => Some(LocalShortcutAction::ToggleControlCenter),     // M
            0x28 | 0x58 => Some(LocalShortcutAction::ToggleCursorMode), // Enter / NumpadEnter
            0x0A => Some(LocalShortcutAction::ToggleHideFullscreenStrip), // G
            0x0B => Some(LocalShortcutAction::ToggleTelemetryHud),      // H
            0x18 => Some(LocalShortcutAction::ToggleMiniWindow),        // U
            0x17 => Some(LocalShortcutAction::OpenRemoteTerminal),      // T
            0x4D | 0x48 | 0x2A | 0x4C => Some(LocalShortcutAction::SendCtrlAltDel), // End / Pause / Backspace / Delete
            _ => None,
        }
    }

    /// 识别 RemoteApp 模式保留的本地组合键（菜单 `Ctrl+Alt+M` 与全屏 `Ctrl+Alt+F/F11`）。
    /// 桌面专属保留键（如 `Ctrl+Alt+T`）不属于 RemoteApp 本地动作，必须发往远端应用。
    pub fn match_remote_app_local_shortcut(keystroke: &Keystroke) -> Option<LocalShortcutAction> {
        let m = keystroke.modifiers;
        if !(m.control && m.alt && !m.shift && !m.platform && !m.function) {
            return None;
        }
        let raw_hid = resolve_key_name_to_hid(&keystroke.key)?;
        match raw_hid {
            0x10 => Some(LocalShortcutAction::ToggleControlCenter),
            0x09 | 0x44 => Some(LocalShortcutAction::ToggleFullscreen),
            _ => None,
        }
    }

    /// 在 GPUI 回退路径手动执行本地保留快捷键前，生成与正式本地动作路径一致的远端防卡键释放序列。
    pub fn release_for_local_shortcut(
        &mut self,
        access_mode: AccessMode,
        streaming: bool,
    ) -> Vec<ReliableInputEvent> {
        if streaming && access_mode == AccessMode::FullControl {
            self.release_all_for_guard()
        } else {
            self.clear_local_tracking();
            Vec::new()
        }
    }

    /// 处理按键按下事件：
    /// 1. 最高优先级检查本地保留组合键（**严格先于 `MacKeyMapping` 映射**）；
    /// 2. 非推流或观看模式绝不污染 `pressed_keys`；
    /// 3. 统一经 USB HID Usage Page 0x07 解析键码并按 `ModifierMappingPolicy` 映射后发送。
    pub fn on_key_down(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
        streaming: bool,
        prefer_character_input: bool,
    ) -> KeyDispatchOutcome {
        self.on_key_down_inner(
            keystroke,
            access_mode,
            streaming,
            prefer_character_input,
            true,
        )
    }

    /// RemoteApp 按键按下：跳过桌面专属本地保留动作，仅由窗口层自行处理菜单/全屏/关闭，其余完整发往远端。
    pub fn on_key_down_remote_app(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
        streaming: bool,
        prefer_character_input: bool,
    ) -> KeyDispatchOutcome {
        self.on_key_down_inner(
            keystroke,
            access_mode,
            streaming,
            prefer_character_input,
            false,
        )
    }

    fn on_key_down_inner(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
        streaming: bool,
        prefer_character_input: bool,
        allow_desktop_local_shortcuts: bool,
    ) -> KeyDispatchOutcome {
        if allow_desktop_local_shortcuts && let Some(action) = Self::match_local_shortcut(keystroke)
        {
            let pre_events = self.release_for_local_shortcut(access_mode, streaming);
            return KeyDispatchOutcome::LocalShortcut { action, pre_events };
        }

        if !streaming || access_mode == AccessMode::ViewOnly {
            return KeyDispatchOutcome::Ignored;
        }

        if prefer_character_input
            && let Some(text) = keystroke.key_char.as_deref()
            && !text.is_empty()
        {
            let mut events = self.drain_synthetic_pinch_modifier();
            events.push(ReliableInputEvent::UnicodeText {
                text: text.to_owned(),
            });
            return KeyDispatchOutcome::RemoteEvents(events);
        }

        let Some(raw_hid) = resolve_key_name_to_hid(&keystroke.key) else {
            // 对未命中物理 HID 键表、且未按住功能修饰键的非 ASCII 可打印字符（如欧语重音字母或小众输入法字符）
            // 回退至 `UnicodeText` 注入，避免静默吞键；纯 ASCII 字符已全量覆盖于物理 HID 表，
            // 因此未知功能键名（即便误带 ASCII `key_char`）仍严格保持忽略，杜绝误注入。
            let m = keystroke.modifiers;
            if !m.control && !m.alt && !m.platform && !m.function {
                let fallback_text = keystroke
                    .key_char
                    .as_deref()
                    .filter(|s| {
                        !s.is_empty() && !s.is_ascii() && s.chars().all(|ch| !ch.is_control())
                    })
                    .or_else(|| {
                        let mut chars = keystroke.key.chars();
                        match (chars.next(), chars.next()) {
                            (Some(ch), None) if !ch.is_ascii() && !ch.is_control() => {
                                Some(keystroke.key.as_str())
                            }
                            _ => None,
                        }
                    });
                if let Some(text) = fallback_text {
                    let mut events = self.drain_synthetic_pinch_modifier();
                    events.push(ReliableInputEvent::UnicodeText {
                        text: text.to_owned(),
                    });
                    return KeyDispatchOutcome::RemoteEvents(events);
                }
            }
            return KeyDispatchOutcome::Ignored;
        };
        let mut events = self.drain_synthetic_pinch_modifier();
        let policy = self.modifier_policy();
        let mapped_hid = policy.remap_hid_usage(raw_hid);
        let scancode = hid_to_wire_scancode(mapped_hid);
        let mapped_flags = self.effective_mapped_flags(keystroke.modifiers, policy);

        // 以物理 `raw_hid` 为键追踪按下态，确保 Shift 或输入法在按下与抬起之间切换（如 `>` 按下、`.` 抬起，或 `。` 按下、`.` 抬起）仍严格成对释放。
        self.pressed_keys.insert(
            raw_hid,
            TrackedKey {
                scancode,
                hid_usage: mapped_hid,
            },
        );

        // macOS 控制端在按住 Command 期间常吞掉普通键的 KeyUp，预先登记以便松开 Command 时自动补发释放。
        if self.local_os == DeviceOs::MacOs
            && (keystroke.modifiers.platform || self.modifiers.platform)
            && !is_modifier_hid(raw_hid)
            && !self.cmd_held_keys.contains(&raw_hid)
        {
            self.cmd_held_keys.push(raw_hid);
        }

        events.push(ReliableInputEvent::Key {
            scancode,
            hid_usage: Some(mapped_hid),
            state: KeyState::Pressed,
            modifiers: mapped_flags,
        });
        KeyDispatchOutcome::RemoteEvents(events)
    }

    /// 处理按键抬起事件；严格按物理 `raw_hid` 匹配按下时记录的 `(scancode, hid_usage)` 成对释放，观看模式直接忽略。
    pub fn on_key_up(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        let raw_hid = resolve_key_name_to_hid(&keystroke.key)?;
        self.cmd_held_keys.retain(|&h| h != raw_hid);
        let tracked = self.pressed_keys.remove(&raw_hid)?;
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        let policy = self.modifier_policy();
        let mapped_flags = self.effective_mapped_flags(keystroke.modifiers, policy);
        Some(ReliableInputEvent::Key {
            scancode: tracked.scancode,
            hid_usage: Some(tracked.hid_usage),
            state: KeyState::Released,
            modifiers: mapped_flags,
        })
    }

    /// 按修饰键位图差分输出释放与按下序列：
    /// - macOS 松开 `Command` 时先补发期间被吞 `KeyUp` 的非修饰键释放，再释放 `Command`；
    /// - Windows 上快速同时按下 `Ctrl+Alt` 属于高频组合键，绝不凭单一 `ModifiersChangedEvent` 误判为 `AltGr` 而吞掉 `LCtrl`；
    /// - 严格遵循「先释放非修饰键、再释放修饰键、最后按下新修饰键」顺序，彻底杜绝粘滞与误触发。
    pub fn on_modifiers_changed(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, access_mode, true)
    }

    /// 阻塞期只释放已经登记的修饰键和补偿键，绝不把新物理按下登记成远端持键。
    pub fn on_modifiers_changed_release_only(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, access_mode, false)
    }

    /// 修饰键差分的共同内核；`allow_press` 由调用方的实时输入资格显式决定。
    fn on_modifiers_changed_inner(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
        allow_press: bool,
    ) -> Vec<ReliableInputEvent> {
        let old = self.modifiers;
        self.modifiers = next;

        if access_mode == AccessMode::ViewOnly {
            if !next.platform {
                self.cmd_held_keys.clear();
            }
            self.pinch_accumulator = 0.0;
            self.synthetic_pinch_modifier = None;
            return Vec::new();
        }

        let policy = self.modifier_policy();
        let mut events = Vec::new();

        // 若触摸板捏合手势曾合成过 `LCtrl`，当物理修饰键发生切换时优先释放合成态，避免与真实 Ctrl 交错卡键。
        if self.synthetic_pinch_modifier.is_some() && next.control != old.control {
            if next.control {
                // 物理 Ctrl 已接管，仅清掉合成标记，后续由物理 Ctrl 松开统一释放。
                self.synthetic_pinch_modifier = None;
            } else {
                events.extend(self.release_synthetic_pinch_modifier());
            }
        }

        // 1. macOS Command 吞 KeyUp 补偿：必须先释放所有受影响的非修饰键，再释放 Command 本身。
        if self.local_os == DeviceOs::MacOs
            && old.platform
            && !next.platform
            && !self.cmd_held_keys.is_empty()
        {
            let release_flags = self.effective_mapped_flags(next, policy);
            let pending: Vec<u16> = self.cmd_held_keys.drain(..).rev().collect();
            for raw_hid in pending {
                if let Some(tracked) = self.pressed_keys.remove(&raw_hid) {
                    events.push(ReliableInputEvent::Key {
                        scancode: tracked.scancode,
                        hid_usage: Some(tracked.hid_usage),
                        state: KeyState::Released,
                        modifiers: release_flags,
                    });
                }
            }
        }

        let mapped_flags = self.effective_mapped_flags(next, policy);

        // 2. 先按逆序释放已松开的修饰键（Meta -> Shift -> Alt -> Ctrl）
        let release_slots = [
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
        ];
        for (slot, was, is, raw_hid) in release_slots {
            if was && !is {
                self.push_modifier_release(slot, raw_hid, policy, mapped_flags, &mut events);
            }
        }

        // 3. 再按正序按下新按下的修饰键（Ctrl -> Alt -> Shift -> Meta）
        let press_slots = [
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
        ];
        if allow_press {
            for (slot, was, is, raw_hid) in press_slots {
                if !was && is {
                    self.push_modifier_press(slot, raw_hid, policy, mapped_flags, &mut events);
                }
            }
        }

        events
    }

    /// 窗口失焦、弹出本地菜单、进入断线/重连或代次变化时调用：对称释放所有已按下鼠标键与键盘键并附加 `ReleaseAllModifiers`。
    pub fn on_focus_lost(&mut self, access_mode: AccessMode) -> Vec<ReliableInputEvent> {
        self.capturing = false;
        self.last_window_cursor = None;
        if access_mode == AccessMode::ViewOnly {
            self.clear_local_tracking();
            return Vec::new();
        }
        self.release_all_for_guard()
    }
}
