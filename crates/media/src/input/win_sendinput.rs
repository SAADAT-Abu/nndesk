//! Windows 原生 `SendInput` 键鼠注入器：
//! 支持 USB HID 0x07 优先映射（`Pause/Break` / `PrintScreen` / `ScrollLock` 走虚拟键避免混淆或截屏钩子失效）、
//! `MapVirtualKeyW` 扫描码与虚拟键双填充、UTF-16 代理对不断帧 Unicode 注入、120×120 滚轮微步契约、
//! 多屏虚拟桌面坐标热更新、防弹出开始菜单修饰键全释放，以及专用零窗口线程与双路 UIPI 探测。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_domain::SessionId;
use nndesk_protocol::{
    KeyState, MouseButton, ReliableInputEvent,
    hid::{hid_to_win_scancode, usage as hid_usage},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, VIRTUAL_KEY,
    },
    WindowsAndMessaging::WHEEL_DELTA,
};

use crate::input::{
    DesktopRect, VirtualDesktopBounds, map_normalized_to_virtual_desktop,
    resolve_display_rect_aligned,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, map_normalized_to_screen_pixel,
        query_virtual_desktop_bounds,
    },
};

#[path = "win_sendinput_uipi.rs"]
mod uipi;

pub use crate::input::win_sendinput_worker::{
    DF_ALLOWOTHERACCOUNTHOOK_FLAG, DesktopSyncThrottle, GENERIC_ALL_DESKTOP_ACCESS,
    INPUT_DESKTOP_SYNC_INTERVAL, WIN_INPUT_WORKER_THREAD_NAME, WinSendInputWorker,
    WorkerThreadProbe, build_keyboard_input, build_mouse_input,
    run_input_batch_with_desktop_follow, run_input_slice_with_desktop_follow,
    scancode_to_virtual_key, shared_win_sendinput_worker, sync_current_thread_to_input_desktop,
};
pub use uipi::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID, SECURITY_MANDATORY_UNTRUSTED_RID, TargetPrivilegeProbe,
    UipiTargetProbe, WinProcessPrivilege, check_dual_uipi_targets, current_process_privilege,
    is_dual_uipi_blocked, is_uipi_target_blocked,
};

/// Win32 `VK_PAUSE` 虚拟键码：替代三字节 Set-1 扫描码的 `Pause/Break`，避免被误判为 `NumLock (0x45)`。
pub const VK_PAUSE_CODE: u16 = 0x13;
/// Win32 `VK_SNAPSHOT` 虚拟键码：`PrintScreen` 必须以虚拟键注入才能可靠触发系统截屏与 Snipping Tool 钩子。
pub const VK_SNAPSHOT_CODE: u16 = 0x2C;
/// Win32 `VK_SCROLL` 虚拟键码：`ScrollLock` 走虚拟键切换锁定指示态，避免与 `Ctrl+Break` 扫描码冲突。
pub const VK_SCROLL_CODE: u16 = 0x91;
/// Win32 `VK_LWIN` / `VK_RWIN` 虚拟键码。
const VK_LWIN_CODE: u16 = 0x5B;
const VK_RWIN_CODE: u16 = 0x5C;
/// Win32 未分配无害虚拟键码（`0xFF`），用于在释放 Win 键前轻击以抑制 Windows 开始菜单弹出。
pub const VK_START_MENU_SUPPRESS_MASK: u16 = 0xFF;

/// 解析后的 Windows 物理键注入目标：常规键走硬件扫描码（同步填充 `wVk`），系统特殊键走虚拟键码。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedWinKey {
    /// PS/2 Set-1 硬件扫描码（`KEYEVENTF_SCANCODE`，按需附加 `KEYEVENTF_EXTENDEDKEY` 并填充 `wVk`）。
    Scancode { code: u16, extended: bool },
    /// Win32 虚拟键码（不置 `KEYEVENTF_SCANCODE`，用于 `Pause` / `PrintScreen` / `ScrollLock` 等特殊键）。
    VirtualKey { vk: u16, extended: bool },
}

impl ResolvedWinKey {
    /// 判断该键是否为左右 Windows 徽标键（用于 `release_all_modifiers` 决定是否注入开始菜单抑制掩码）。
    pub const fn is_win_key(self) -> bool {
        matches!(
            self,
            Self::Scancode {
                code: 0x5B | 0x5C,
                extended: true
            } | Self::VirtualKey {
                vk: VK_LWIN_CODE | VK_RWIN_CODE,
                ..
            }
        )
    }
}

/// 单条待下发至 `SendInput` 的键盘动作描述（便于外部回归测试直接校验释放顺序、双键码与掩码注入）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinKeyAction {
    pub key: ResolvedWinKey,
    pub pressed: bool,
}

/// 构造编译期硬件扫描码键位常量，供标准修饰键全释放表复用。
const fn sc_key(code: u16, extended: bool) -> ResolvedWinKey {
    ResolvedWinKey::Scancode { code, extended }
}

/// 全部标准 Windows 修饰键集合（LShift / RShift / LCtrl / RCtrl / LAlt / RAlt / LWin / RWin）。
const ALL_MODIFIER_KEYS: [ResolvedWinKey; 8] = [
    sc_key(0x2A, false),
    sc_key(0x36, false),
    sc_key(0x1D, false),
    sc_key(0x1D, true),
    sc_key(0x38, false),
    sc_key(0x38, true),
    sc_key(0x5B, true),
    sc_key(0x5C, true),
];

/// 按滚轮协议契约计算 Win32 `MOUSEINPUT.mouseData` 有符号滚动量：
/// - `high_resolution == false`：`delta` 为离散滚轮格数（`±1`），乘以标准 `WHEEL_DELTA (120)`；
/// - `high_resolution == true`：`delta` 已为 `1/120` 精细微步值，直接透传，根治 120×120 倍率错误。
pub fn compute_wheel_mouse_data(delta: i16, high_resolution: bool) -> i32 {
    let scale = if high_resolution {
        1i32
    } else {
        WHEEL_DELTA as i32
    };
    i32::from(delta).saturating_mul(scale)
}

/// 优先经 `nndesk_protocol::hid::hid_to_win_scancode` 解析 Windows 注入键位，缺失或未收录时回退到 `scancode`。
///
/// 设计原因与特殊键约束：
/// - `PAUSE (0x48)` -> `VirtualKey { vk: VK_PAUSE (0x13), extended: false }`，避免单字节 `0x45` 误触 `NumLock`；
/// - `PRINT_SCREEN (0x46)` -> `VirtualKey { vk: VK_SNAPSHOT (0x2C), extended: true }`，因纯 `KEYEVENTF_SCANCODE` 无法触发系统截屏钩子；
/// - `SCROLL_LOCK (0x47)` -> `VirtualKey { vk: VK_SCROLL (0x91), extended: false }`，保证系统滚动锁定状态可靠切换。
pub fn resolve_win_key(scancode: u32, hid_usage_opt: Option<u16>) -> Option<ResolvedWinKey> {
    if let Some(hid) = hid_usage_opt.filter(|usage| *usage != 0)
        && let Some(win_sc) = hid_to_win_scancode(hid)
    {
        let special = match hid {
            hid_usage::PAUSE => Some((win_sc.vk_fallback.unwrap_or(VK_PAUSE_CODE), false)),
            hid_usage::PRINT_SCREEN => Some((win_sc.vk_fallback.unwrap_or(VK_SNAPSHOT_CODE), true)),
            hid_usage::SCROLL_LOCK => Some((win_sc.vk_fallback.unwrap_or(VK_SCROLL_CODE), false)),
            _ => None,
        };
        if let Some((vk, extended)) = special {
            return Some(ResolvedWinKey::VirtualKey { vk, extended });
        }
        if win_sc.code == 0 {
            return win_sc.vk_fallback.map(|vk| ResolvedWinKey::VirtualKey {
                vk,
                extended: win_sc.extended,
            });
        }
        return Some(ResolvedWinKey::Scancode {
            code: win_sc.code,
            extended: win_sc.extended,
        });
    }

    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
            return Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false,
            });
        }
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(ResolvedWinKey::Scancode {
                code: low,
                extended,
            });
        }
    }
    None
}

/// 规划 UTF-8 文本对应的 Win32 `KEYEVENTF_UNICODE` 码元与按下/抬起序列 `(utf16_unit, pressed)`：
/// - 单码元 BMP 字符输出 `[(u0, true), (u0, false)]`；
/// - 双码元 UTF-16 代理对（如 Emoji `🚀` 或扩展汉字）连续输出 `[(high, true), (low, true), (low, false), (high, false)]`，
///   严禁在高低代理之间插入 `KEYUP`，防止破坏 Win32 `TranslateMessage` / `WM_CHAR` 代理对重组。
pub fn plan_unicode_text_inputs(text: &str) -> Vec<(u16, bool)> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut plan = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        match *ch.encode_utf16(&mut buf) {
            [u0] => {
                plan.push((u0, true));
                plan.push((u0, false));
            }
            [high, low] => {
                plan.push((high, true));
                plan.push((low, true));
                plan.push((low, false));
                plan.push((high, false));
            }
            _ => {}
        }
    }
    plan
}

/// 生成 `release_all_modifiers` 的确定性键位释放计划：
/// 1. 若检测到 `LWin` / `RWin` 处于按下态，先注入无害 `VK=0xFF`（Down + Up）抑制开始菜单弹出；
/// 2. 先释放所有已按下的非修饰普通键，防止快捷键状态残留；
/// 3. 最后统一释放全部 8 个标准左右修饰键，彻底杜绝卡键。
pub fn plan_release_all_modifiers(held: &[ResolvedWinKey]) -> Vec<WinKeyAction> {
    let has_win = held.iter().any(|key| key.is_win_key());
    let mut plan = Vec::with_capacity(held.len() + ALL_MODIFIER_KEYS.len() + 2);
    if has_win {
        let mask = ResolvedWinKey::VirtualKey {
            vk: VK_START_MENU_SUPPRESS_MASK,
            extended: false,
        };
        for pressed in [true, false] {
            plan.push(WinKeyAction { key: mask, pressed });
        }
    }
    for &key in held {
        if !ALL_MODIFIER_KEYS.contains(&key) {
            plan.push(WinKeyAction {
                key,
                pressed: false,
            });
        }
    }
    for modifier in ALL_MODIFIER_KEYS {
        plan.push(WinKeyAction {
            key: modifier,
            pressed: false,
        });
    }
    plan
}

/// 将单条 `WinKeyAction` 编码为 Win32 `INPUT` 结构体：
/// 扫描码路径调用 `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)` 同步填充 `wVk`，同时保留 `wScan` 与 `KEYEVENTF_SCANCODE`，
/// 兼顾 DirectX 游戏硬件扫描码读取与 Win32 / UWP / 任务管理器 / 输入法对 `wVk` 的依赖。
pub fn win_key_action_to_input(action: WinKeyAction) -> INPUT {
    match action.key {
        ResolvedWinKey::Scancode { code, extended } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let vk = scancode_to_virtual_key(code, extended);
            build_keyboard_input(vk, code, flags)
        }
        ResolvedWinKey::VirtualKey { vk, extended } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            build_keyboard_input(VIRTUAL_KEY(vk), 0, flags)
        }
    }
}

#[path = "win_pointer.rs"]
mod pointer;
pub use pointer::{PointerIntent, PointerPlan};

/// Windows `SendInput` 键鼠注入器（底层绑定 `WinSendInputWorker` 纯净零窗口桌面跟随线程）。
pub struct WinSendInputInjector {
    topology: super::DisplayInputTopologyCache,
    last_probe: Option<pointer::PointerProbe>,
    pressed_keys: HashSet<ResolvedWinKey>,
    pressed_mouse_buttons: HashSet<MouseButton>,
    uipi_probe: UipiTargetProbe,
    worker: Arc<WinSendInputWorker>,
    owner: super::win_window_input::InputOwner,
}

impl Drop for WinSendInputInjector {
    /// 仅在仍持有当前归属时释放其持键；RemoteApp 前台时关闭桌面不影响其输入。
    fn drop(&mut self) {
        super::win_window_input::release_desktop_input(
            &self.owner,
            &self.pressed_keys,
            &self.pressed_mouse_buttons,
        );
    }
}

/// 桌面注入事件是否允许申请输入归属：抬起、空文本、空滚轮与 `ReleaseAllModifiers` 一律不得
/// 驱逐 RemoteApp 归属，避免延迟到达的尾部事件抢走前台会话的持键。
pub(super) fn desktop_event_claims_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { text } => !text.is_empty(),
        ReliableInputEvent::MouseWheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

impl WinSendInputInjector {
    /// 会话独立持有编号历史，重连后从新握手拓扑重新建立绑定，不继承旧会话的冲突；
    /// 默认绑定进程级共享输入线程，确保 SendInput 与 BlockInput 同线程。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        Self::with_shared_worker(displays)
    }

    /// 使用进程级共享 WinSendInputWorker 构造生产注入器。
    pub fn with_shared_worker(displays: Vec<DisplayInfo>) -> Self {
        Self::with_worker(displays, shared_win_sendinput_worker())
    }

    /// 显式注入指定输入线程工作器（供组合根与隔离测试共享同一 OS 线程）。
    pub fn with_worker(displays: Vec<DisplayInfo>, worker: Arc<WinSendInputWorker>) -> Self {
        let mut injector = Self {
            topology: super::DisplayInputTopologyCache::default(),
            last_probe: None,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            uipi_probe: UipiTargetProbe::new(),
            worker,
            owner: super::win_window_input::desktop_input_owner(),
        };
        injector.apply_display_topology(displays);
        injector
    }

    /// 单次桌面注入在协调器锁内完成归属确认、执行与账本同步，绝不在会话寿命期间占锁。
    fn with_owner<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut guard = super::win_window_input::enter_desktop_input(&self.owner)?;
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// 按事件语义决定是否申请归属：抬键/抬鼠标/空移动/空滚轮绝不驱逐 RemoteApp 归属。
    ///
    /// 根因：桌面注入器原来对每条事件都调用 `with_owner`，于是 RemoteApp 前台时一条迟到的
    /// key-up 或 `(0,0)` 相对移动就能把归属抢回来并释放 RemoteApp 按住的键。
    fn run_as_owner(
        &mut self,
        acquire: bool,
        operation: impl FnOnce(&mut Self) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if acquire {
            return self.with_owner(operation);
        }
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// 返回关联的专用零窗口工作线程控制器引用（供外置测试探测线程隔离与生命周期）。
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// 热更新显示器拓扑（切屏、DPI 变更或虚拟屏增删后即时生效）。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    /// 查询已缓存的指定显示器矩形，供单测验证 `InputInjector::update_displays` 拓扑热更新生效。
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.topology.display_rect(display_id)
    }

    /// 返回当前解析出的主显示器编号。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.topology.primary_display_id()
    }

    /// 广播快照会替换几何，不能继续复用上次验证旧矩形时的冷却窗口。
    fn apply_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.last_probe = None;
        self.topology.update_displays(displays);
    }

    /// 解析目标显示器桌面矩形，未命中或与实时虚拟桌面失配时自动对齐/钳制以杜绝比例漂移（保留供只读诊断与旧测试复用）。
    pub fn resolve_display_rect(
        &self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> DesktopRect {
        let rects = self.topology.rects_map();
        resolve_display_rect_aligned(
            &rects,
            self.topology.primary_display_id(),
            display_id,
            vdesk,
        )
    }

    /// 将单键事件交由专用零窗口线程执行 `SendInput`。
    fn send_resolved_key(&self, key: ResolvedWinKey, pressed: bool) -> Result<(), AppError> {
        let input = win_key_action_to_input(WinKeyAction { key, pressed });
        self.worker.dispatch_inputs(vec![input])
    }

    /// 通过 `KEYEVENTF_UNICODE` 注入任意 UTF-8 字符串（经 `plan_unicode_text_inputs` 保持代理对连续按下）。
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        let plan = plan_unicode_text_inputs(text);
        if plan.is_empty() {
            return Ok(());
        }
        self.worker
            .dispatch_inputs(build_unicode_input_batch(&plan))
    }
}

#[path = "win_held_inputs.rs"]
pub(super) mod held;

impl InputInjector for WinSendInputInjector {
    /// 鼠标先核验设备，再成批投递移动和按键；仅成功投递且通过完整性校验的事件改变账本。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::ReleaseAllModifiers) {
            return self.release_all_modifiers();
        }
        self.run_as_owner(desktop_event_claims_ownership(event), |this| match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(resolved) = resolve_win_key(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                let result = this
                    .send_resolved_key(resolved, pressed)
                    .and_then(|()| this.uipi_probe.check_foreground());
                held::commit(&mut this.pressed_keys, resolved, pressed, result)
            }
            ReliableInputEvent::UnicodeText { text } => {
                this.send_unicode_text(text)?;
                if text.is_empty() {
                    Ok(())
                } else {
                    this.uipi_probe.check_foreground()
                }
            }
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let pressed = *state == KeyState::Pressed;
                let intent = if pressed {
                    PointerIntent::Press
                } else {
                    PointerIntent::Release {
                        held: this.pressed_mouse_buttons.contains(button),
                    }
                };
                let mut batch = Vec::with_capacity(2);
                let target_screen_pt = match this.checked_pointer(*display_id, intent) {
                    (PointerPlan::Skip, _) => return Ok(()),
                    (PointerPlan::ReleaseOnly, _) => None,
                    (PointerPlan::Target(rect), vdesk) => match pos {
                        Some(coord) => {
                            batch.push(pointer::absolute_move(rect, vdesk, coord.x, coord.y));
                            Some(map_normalized_to_screen_pixel(rect, coord.x, coord.y))
                        }
                        None if pressed && !pointer::cursor_inside(rect) => return Ok(()),
                        None => None,
                    },
                };
                let (flags, mouse_data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, mouse_data, flags));
                let result =
                    this.worker
                        .dispatch_inputs(batch)
                        .and_then(|()| match target_screen_pt {
                            Some((sx, sy)) => this.uipi_probe.check_point(sx, sy),
                            None => this.uipi_probe.check_cursor_point(),
                        });
                held::commit(&mut this.pressed_mouse_buttons, *button, pressed, result)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut batch = Vec::with_capacity(2);
                if *delta_y != 0 {
                    let amount = compute_wheel_mouse_data(*delta_y, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_WHEEL));
                }
                if *delta_x != 0 {
                    let amount = compute_wheel_mouse_data(*delta_x, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_HWHEEL));
                }
                if !batch.is_empty() {
                    this.worker.dispatch_inputs(batch)?;
                    this.uipi_probe.check_cursor_point()?;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => unreachable!(),
        })
    }

    /// 普通移动与按住按钮的拖动都走目标设备实时核验，避免冷却期内首条拖动落到替换屏。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        self.with_owner(|this| {
            let (PointerPlan::Target(rect), vdesk) =
                this.checked_pointer(display_id, PointerIntent::Move)
            else {
                return Ok(());
            };
            this.worker
                .dispatch_inputs(vec![pointer::absolute_move(rect, vdesk, x_norm, y_norm)])?;
            let (screen_x, screen_y) = map_normalized_to_screen_pixel(rect, x_norm, y_norm);
            this.uipi_probe.check_point(screen_x, screen_y)
        })
    }

    /// 相对鼠标与可靠消息共享输入代次，避免绕过窗口交接。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        self.run_as_owner(dx != 0 || dy != 0, |this| {
            if dx == 0 && dy == 0 {
                return Ok(());
            }
            let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
            this.worker.dispatch_inputs(vec![input])?;
            this.uipi_probe.check_foreground()
        })
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    fn take_topology_resync_requested(&mut self) -> bool {
        self.topology.take_needs_resync()
    }

    /// 注入器创建后立即绑定真实会话身份，避免所有桌面连接共享占位归属。
    fn set_input_owner_session(&mut self, session_id: SessionId, generation: u64) {
        self.owner = super::win_window_input::InputOwner::Desktop {
            session_id,
            generation,
        };
    }

    /// 批量释放与前台检查共同成功才清空快照，失败时仍能补发；非当前归属只清旧本地账本，不抢 RemoteApp 输入。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        let worker = &self.worker;
        let probe = &mut self.uipi_probe;
        let result = held::release(
            &mut self.pressed_keys,
            &mut self.pressed_mouse_buttons,
            |batch| {
                worker.dispatch_inputs(batch)?;
                probe.check_foreground()
            },
        );
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }
}

/// 按缓存矩形的左上像素查询实际挂载的监视器。禁用最近屏回退，并同时核对设备名与完整矩形。
fn live_target_matches(device_name: &str, rect: DesktopRect) -> bool {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromPoint},
    };
    let point = POINT {
        x: rect.left,
        y: rect.top,
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if monitor.is_invalid() || !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool()
    {
        return false;
    }
    let live = info.monitorInfo.rcMonitor;
    live.left == rect.left
        && live.top == rect.top
        && live.right.abs_diff(live.left) == rect.width
        && live.bottom.abs_diff(live.top) == rect.height
        && info
            .szDevice
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .eq(device_name.encode_utf16())
}
