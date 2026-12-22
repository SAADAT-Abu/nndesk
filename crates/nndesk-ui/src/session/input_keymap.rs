//! 跨平台快捷键标注格式化与 USB HID Usage Page `0x07` / XT Set-1 扫描码转换纯函数。
//!
//! 拆离自 `session/input_bridge.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Modifiers, MouseButton as GpuiMouseButton, NavigationDirection};
use nndesk_application::{
    KeyState, ModifierFlags, ModifierMappingPolicy, MouseButton as ProtocolMouseButton,
    ReliableInputEvent, hid,
};
use nndesk_domain::DeviceOs;

use super::{InputBridge, LocalShortcutAction, TrackedKey};

/// 会话画布获焦且处于完全控制态时的按键上下文（见 `design.md` §5）。
pub const LOCAL_CAPTURE_KEY_CONTEXT: &str = "NndeskRemoteCaptured";
/// 可操控画布使用此上下文屏蔽 Root 的焦点导航与复制动作。
pub const REMOTE_CANVAS_KEY_CONTEXT: &str = "NndeskRemoteCanvas";
/// 捕获态同时匹配透传与本地快捷键，静态组合避免渲染时拼接字符串。
pub const REMOTE_CANVAS_CAPTURED_KEY_CONTEXT: &str = "NndeskRemoteCanvas NndeskRemoteCaptured";
/// 独立远程应用画布基础键盘上下文。
pub const REMOTE_APP_KEY_CONTEXT: &str = "NndeskRemoteAppCanvas";
/// 独立远程应用捕获态上下文（包含 `NndeskRemoteCaptured` 标记）。
pub const REMOTE_APP_CAPTURED_KEY_CONTEXT: &str = "NndeskRemoteAppCanvas NndeskRemoteCaptured";
/// 终端仅在正常输入时屏蔽 Root，让重命名和菜单保留本地行为。
pub const REMOTE_TERMINAL_KEY_CONTEXT: &str = "NndeskRemoteTerminal";

/// 两种远程输入上下文共用同一组 NoAction，使按键绕过 Root 动作并到达 on_key_down。
pub fn remote_passthrough_key_bindings() -> Vec<gpui_pre::KeyBinding> {
    use gpui_pre::{KeyBinding, NoAction};
    #[cfg(target_os = "macos")]
    let copy_key = "cmd-c";
    #[cfg(not(target_os = "macos"))]
    let copy_key = "ctrl-c";
    [
        REMOTE_CANVAS_KEY_CONTEXT,
        REMOTE_TERMINAL_KEY_CONTEXT,
        REMOTE_APP_KEY_CONTEXT,
    ]
    .into_iter()
    .flat_map(|context| {
        ["tab", "shift-tab", copy_key].map(|key| KeyBinding::new(key, NoAction, Some(context)))
    })
    .collect()
}

/// 在 gpui-kit 初始化后注册，使远程上下文能覆盖已安装的 Root 默认绑定。
pub fn bind_remote_passthrough_keys(cx: &mut gpui_pre::App) {
    cx.bind_keys(remote_passthrough_key_bindings());
}

/// 返回编译目标对应的本机操作系统，用于驱动默认修饰键策略、AltGr 过滤、Cmd 补偿与快捷键文案。
pub const fn current_local_os() -> DeviceOs {
    #[cfg(target_os = "windows")]
    {
        DeviceOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        DeviceOs::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        DeviceOs::Linux
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        DeviceOs::Unknown
    }
}

/// 按给定本机平台返回控制中心菜单与提示所需的优雅快捷键标注（macOS 显示 `⌃⌥`，其余显示 `Ctrl+Alt`）。
pub const fn format_shortcut_for_os(action: LocalShortcutAction, os: DeviceOs) -> &'static str {
    match (os, action) {
        (DeviceOs::MacOs, LocalShortcutAction::ToggleFullscreen) => "⌃⌥F",
        (DeviceOs::MacOs, LocalShortcutAction::PrevDisplay) => "⌃⌥←",
        (DeviceOs::MacOs, LocalShortcutAction::NextDisplay) => "⌃⌥→",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleControlCenter) => "⌃⌥M",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleCursorMode) => "⌃⌥↩",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleHideFullscreenStrip) => "⌃⌥G",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleTelemetryHud) => "⌃⌥H",
        (DeviceOs::MacOs, LocalShortcutAction::SendCtrlAltDel) => "⌃⌥⌫",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleMiniWindow) => "⌃⌥U",
        (DeviceOs::MacOs, LocalShortcutAction::OpenRemoteTerminal) => "⌃⌥T",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleViewOnly) => "⌥⇧V",
        (DeviceOs::Linux, LocalShortcutAction::PrevDisplay) => "Ctrl+Alt+← / [",
        (DeviceOs::Linux, LocalShortcutAction::NextDisplay) => "Ctrl+Alt+→ / ]",
        (_, LocalShortcutAction::ToggleFullscreen) => "Ctrl+Alt+F",
        (_, LocalShortcutAction::PrevDisplay) => "Ctrl+Alt+←",
        (_, LocalShortcutAction::NextDisplay) => "Ctrl+Alt+→",
        (_, LocalShortcutAction::ToggleControlCenter) => "Ctrl+Alt+M",
        (_, LocalShortcutAction::ToggleCursorMode) => "Ctrl+Alt+Enter",
        (_, LocalShortcutAction::ToggleHideFullscreenStrip) => "Ctrl+Alt+G",
        (_, LocalShortcutAction::ToggleTelemetryHud) => "Ctrl+Alt+H",
        (_, LocalShortcutAction::SendCtrlAltDel) => "Ctrl+Alt+End",
        (_, LocalShortcutAction::ToggleMiniWindow) => "Ctrl+Alt+U",
        (_, LocalShortcutAction::OpenRemoteTerminal) => "Ctrl+Alt+T",
        (_, LocalShortcutAction::ToggleViewOnly) => "Alt+Shift+V",
    }
}

/// 返回当前运行平台对应的本地保留快捷键标注。
pub const fn format_local_shortcut(action: LocalShortcutAction) -> &'static str {
    format_shortcut_for_os(action, current_local_os())
}

/// 设置页同时展示全屏主键和备用键，便于与截图工具共用，紧凑的主快捷键标签独立保留。
pub const fn settings_shortcut_labels_for_os(os: DeviceOs) -> [(&'static str, &'static str); 10] {
    match os {
        DeviceOs::MacOs => [
            ("Open / close control center", "⌃⌥M"),
            ("Lock / unlock game mouse", "⌃⌥↩"),
            ("Switch to previous / next screen", "⌃⌥← / →"),
            ("Compact mini window mode", "⌃⌥U"),
            ("Open remote terminal", "⌃⌥T"),
            ("Read-only view mode", "⌥⇧V"),
            ("Show / hide performance overlay", "⌃⌥H"),
            ("Hide the full-screen top bar", "⌃⌥G"),
            ("Send Ctrl+Alt+Del", "⌃⌥⌫"),
            ("Toggle exclusive full screen", "⌃⌥F / F11"),
        ],
        DeviceOs::Linux => [
            ("Open / close control center", "Ctrl + Alt + M"),
            ("Lock / unlock game mouse", "Ctrl + Alt + Enter"),
            (
                "Switch to previous / next screen",
                "Ctrl + Alt + ← / → or [ / ]",
            ),
            ("Compact mini window mode", "Ctrl + Alt + U"),
            ("Open remote terminal", "Ctrl + Alt + T"),
            ("Read-only view mode", "Alt + Shift + V"),
            ("Show / hide performance overlay", "Ctrl + Alt + H"),
            ("Hide the full-screen top bar", "Ctrl + Alt + G"),
            ("Send Ctrl+Alt+Del", "Ctrl + Alt + End"),
            ("Toggle exclusive full screen", "Ctrl + Alt + F / F11"),
        ],
        DeviceOs::Windows | DeviceOs::Unknown => [
            ("Open / close control center", "Ctrl + Alt + M"),
            ("Lock / unlock game mouse", "Ctrl + Alt + Enter"),
            ("Switch to previous / next screen", "Ctrl + Alt + ← / →"),
            ("Compact mini window mode", "Ctrl + Alt + U"),
            ("Open remote terminal", "Ctrl + Alt + T"),
            ("Read-only view mode", "Alt + Shift + V"),
            ("Show / hide performance overlay", "Ctrl + Alt + H"),
            ("Hide the full-screen top bar", "Ctrl + Alt + G"),
            ("Send Ctrl+Alt+Del", "Ctrl + Alt + End"),
            ("Toggle exclusive full screen", "Ctrl + Alt + F / F11"),
        ],
    }
}

/// 将 GPUI `Modifiers` 转换为协议层 `ModifierFlags` 位图。
pub fn to_modifier_flags(modifiers: Modifiers) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if modifiers.shift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if modifiers.control {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if modifiers.alt {
        flags = flags.with(ModifierFlags::ALT);
    }
    if modifiers.platform {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 将 GPUI 鼠标按钮（含前进/后退侧键）映射到协议层 `MouseButton`。
pub const fn map_mouse_button(button: GpuiMouseButton) -> ProtocolMouseButton {
    match button {
        GpuiMouseButton::Left => ProtocolMouseButton::Left,
        GpuiMouseButton::Right => ProtocolMouseButton::Right,
        GpuiMouseButton::Middle => ProtocolMouseButton::Middle,
        GpuiMouseButton::Navigate(NavigationDirection::Back) => ProtocolMouseButton::Back,
        GpuiMouseButton::Navigate(NavigationDirection::Forward) => ProtocolMouseButton::Forward,
    }
}

/// 判断 USB HID Usage ID 是否属于左右 8 个修饰键区间（`0xE0..=0xE7`）。
pub const fn is_modifier_hid(hid_usage: u16) -> bool {
    hid_usage >= hid::usage::CONTROL_LEFT && hid_usage <= hid::usage::META_RIGHT
}

/// 将 USB HID Usage ID 解析为协议兼容 Windows PS/2 Set-1 线缆扫描码（无单字节映射时安全归零，由 `hid_usage` 主导）。
pub fn hid_to_wire_scancode(hid_usage: u16) -> u32 {
    hid::hid_to_win_scancode(hid_usage)
        .map(|sc| sc.to_wire_scancode())
        .unwrap_or(0)
}

/// 将 GPUI / W3C 逻辑键名解析为 USB HID Usage Page 0x07 键码，补齐 Numpad、右修饰键、ContextMenu 与 Pause/Break 别名。
pub fn resolve_key_name_to_hid(key_name: &str) -> Option<u16> {
    if let Some(code) = hid::key_name_to_hid(key_name) {
        return Some(code);
    }
    let compact: String = key_name
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-' && !ch.is_ascii_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if let Some(code) = hid::key_name_to_hid(&compact) {
        return Some(code);
    }
    let extra = match compact.as_str() {
        "leftcontrol" | "leftctrl" => hid::usage::CONTROL_LEFT,
        "rightcontrol" | "rightctrl" => hid::usage::CONTROL_RIGHT,
        "leftshift" => hid::usage::SHIFT_LEFT,
        "rightshift" => hid::usage::SHIFT_RIGHT,
        "leftalt" | "leftoption" => hid::usage::ALT_LEFT,
        "rightalt" | "rightoption" => hid::usage::ALT_RIGHT,
        "leftmeta" | "leftwin" | "leftsuper" | "leftcommand" | "leftcmd" => hid::usage::META_LEFT,
        "rightmeta" | "rightwin" | "rightsuper" | "rightcommand" | "rightcmd" => {
            hid::usage::META_RIGHT
        }
        "pausebreak" => hid::usage::PAUSE,
        "numpaddot" => 0x63,
        "numpadplus" => 0x57,
        "numpadminus" => 0x56,
        "numpadstar" => 0x55,
        "numpadslash" => 0x54,
        _ => return None,
    };
    Some(extra)
}

/// 将 GPUI 逻辑键名经由 USB HID 0x07 枢纽映射为 XT Set 1 扫描码（扩展键高字节为 `0xE0`），屏蔽平台差异。
pub fn key_name_to_scancode(key_name: &str) -> Option<u32> {
    let hid_usage = resolve_key_name_to_hid(key_name)?;
    hid::hid_to_win_scancode(hid_usage).map(|sc| sc.to_wire_scancode())
}

impl InputBridge {
    /// 计算应用 `ModifierMappingPolicy` 后的有效协议修饰键位图。
    pub(super) fn effective_mapped_flags(
        &self,
        modifiers: Modifiers,
        policy: ModifierMappingPolicy,
    ) -> ModifierFlags {
        policy.remap_modifier_flags(to_modifier_flags(modifiers))
    }

    /// 向输出序列追加一个修饰键按下事件，并记录其真实映射后的 `(scancode, hid_usage)` 以保证释放严格成对。
    pub(super) fn push_modifier_press(
        &mut self,
        slot: usize,
        raw_hid: u16,
        policy: ModifierMappingPolicy,
        mapped_flags: ModifierFlags,
        events: &mut Vec<ReliableInputEvent>,
    ) {
        let mapped_hid = policy.remap_hid_usage(raw_hid);
        let scancode = hid_to_wire_scancode(mapped_hid);
        self.pressed_modifier_hids[slot] = Some(TrackedKey {
            scancode,
            hid_usage: mapped_hid,
        });
        events.push(ReliableInputEvent::Key {
            scancode,
            hid_usage: Some(mapped_hid),
            state: KeyState::Pressed,
            modifiers: mapped_flags,
        });
    }

    /// 向输出序列追加一个修饰键释放事件，优先采用按下时记录的映射快照，防止中途改配置导致卡键。
    pub(super) fn push_modifier_release(
        &mut self,
        slot: usize,
        fallback_raw_hid: u16,
        policy: ModifierMappingPolicy,
        mapped_flags: ModifierFlags,
        events: &mut Vec<ReliableInputEvent>,
    ) {
        let tracked = self.pressed_modifier_hids[slot].take().unwrap_or_else(|| {
            let mapped_hid = policy.remap_hid_usage(fallback_raw_hid);
            TrackedKey {
                scancode: hid_to_wire_scancode(mapped_hid),
                hid_usage: mapped_hid,
            }
        });
        events.push(ReliableInputEvent::Key {
            scancode: tracked.scancode,
            hid_usage: Some(tracked.hid_usage),
            state: KeyState::Released,
            modifiers: mapped_flags,
        });
    }

    /// 清空本地键鼠追踪态而不生成远端事件（用于非推流与观看模式）。
    pub(super) fn clear_local_tracking(&mut self) {
        self.pressed_keys.clear();
        self.pressed_mouse_buttons.clear();
        self.cmd_held_keys.clear();
        self.pressed_modifier_hids = [None; 4];
        self.modifiers = Modifiers::none();
        self.pinch_accumulator = 0.0;
        self.synthetic_pinch_modifier = None;
    }

    /// 构造释放全部已按下鼠标键与键盘键（先鼠标键与非修饰键、后修饰键）+ `ReleaseAllModifiers` 的防卡键/防卡拖拽序列并清空本地态。
    pub(super) fn release_all_for_guard(&mut self) -> Vec<ReliableInputEvent> {
        let mut mouse_held: Vec<(ProtocolMouseButton, u16)> =
            self.pressed_mouse_buttons.drain().collect();
        mouse_held.sort_by_key(|(btn, _)| *btn as u8);
        let mut tracked: Vec<(u16, TrackedKey)> = self.pressed_keys.drain().collect();
        tracked.sort_by(|(hid_a, key_a), (hid_b, key_b)| {
            is_modifier_hid(key_a.hid_usage)
                .cmp(&is_modifier_hid(key_b.hid_usage))
                .then_with(|| hid_a.cmp(hid_b))
        });
        let mut events = Vec::with_capacity(mouse_held.len() + tracked.len() + 1);
        for (button, display_id) in mouse_held {
            events.push(ReliableInputEvent::MouseButton {
                button,
                state: KeyState::Released,
                display_id,
                pos: self.last_pointer,
            });
        }
        for (_, key) in tracked {
            events.push(ReliableInputEvent::Key {
                scancode: key.scancode,
                hid_usage: Some(key.hid_usage),
                state: KeyState::Released,
                modifiers: ModifierFlags::default(),
            });
        }
        self.cmd_held_keys.clear();
        self.pressed_modifier_hids = [None; 4];
        self.modifiers = Modifiers::none();
        self.pinch_accumulator = 0.0;
        self.synthetic_pinch_modifier = None;
        events.push(ReliableInputEvent::ReleaseAllModifiers);
        events
    }
}
