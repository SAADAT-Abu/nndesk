//! Windows 原生 `SendInput` 键鼠注入器：
//! 支持 USB HID 0x07 优先映射（`Pause/Break` / `PrintScreen` / `ScrollLock` 走虚拟键避免混淆或截屏钩子失效）、
//! `MapVirtualKeyW` 扫描码与虚拟键双填充、UTF-16 代理对不断帧 Unicode 注入、120×120 滚轮微步契约、
//! 多屏虚拟桌面坐标热更新、防弹出开始菜单修饰键全释放，以及专用零窗口线程与双路 UIPI 探测。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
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
    scancode_to_virtual_key, sync_current_thread_to_input_desktop,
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

/// 检测到缓存拓扑与实时虚拟桌面边界失配时，触发 DXGI 实时自愈重枚举的最小冷却间隔（250ms）。
const TOPOLOGY_SELF_HEAL_COOLDOWN: Duration = Duration::from_millis(250);

/// Windows `SendInput` 键鼠注入器（底层绑定 `WinSendInputWorker` 纯净零窗口桌面跟随线程）。
pub struct WinSendInputInjector {
    topology: super::DisplayInputTopologyCache,
    last_topology_refresh_at: Option<Instant>,
    pressed_keys: HashSet<ResolvedWinKey>,
    pressed_mouse_buttons: HashSet<MouseButton>,
    uipi_probe: UipiTargetProbe,
    worker: WinSendInputWorker,
}

impl Drop for WinSendInputInjector {
    /// 关闭时释放失败仍需保留账本，交由下个输入所有者补发。
    fn drop(&mut self) {
        if !self.pressed_keys.is_empty() || !self.pressed_mouse_buttons.is_empty() {
            super::win_window_input::retain_desktop_inputs(
                std::mem::take(&mut self.pressed_keys),
                std::mem::take(&mut self.pressed_mouse_buttons),
            );
        }
    }
}

impl WinSendInputInjector {
    /// 按初始显示器拓扑构造 `WinSendInputInjector`（专用输入线程按需懒启动并在 `Drop` 时优雅回收）。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        let mut injector = Self {
            topology: super::DisplayInputTopologyCache::default(),
            last_topology_refresh_at: None,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            uipi_probe: UipiTargetProbe::new(),
            worker: WinSendInputWorker::new(),
        };
        injector.apply_display_topology(displays);
        injector
    }

    /// 返回关联的专用零窗口工作线程控制器引用（供外置测试探测线程隔离与生命周期）。
    pub fn worker(&self) -> &WinSendInputWorker {
        &self.worker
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

    /// 内部刷新显示器映射表与主屏编号；若拓扑未显式标记主屏则取最小 `display_id` 兜底。
    fn apply_display_topology(&mut self, displays: Vec<DisplayInfo>) {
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

    /// 当联合虚拟桌面边界失配、目标屏缺失或单屏分辨率在总边界不变下发生改变时，按冷却窗口以稳定设备名核对自愈。
    fn refresh_displays_if_stale(&mut self, display_id: u16, vdesk: VirtualDesktopBounds) {
        let bounds_match = self.topology.matches_virtual_desktop(vdesk);
        let now = Instant::now();
        if self
            .last_topology_refresh_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < TOPOLOGY_SELF_HEAL_COOLDOWN)
        {
            return;
        }
        if !bounds_match || self.topology.display_rect(display_id).is_none() {
            self.last_topology_refresh_at = Some(now);
            if let Ok(live_displays) = crate::capture::win_dxgi_enum::enumerate_dxgi_displays()
                && !live_displays.is_empty()
            {
                self.topology.reconcile_live_displays(&live_displays);
            }
            return;
        }
        // 总边界不变场景（如左主屏 2560x1440 + 右副屏 1920x1080 -> 1920x720）：
        // 按冷却窗口通过单次 `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 核对目标设备真实几何。
        if let Some(device_name) = self.topology.device_name(display_id).map(str::to_owned) {
            self.last_topology_refresh_at = Some(now);
            match query_live_display_rect(&device_name) {
                Some(live_rect) => {
                    let _ = self.topology.update_target_rect(display_id, live_rect);
                }
                None => {
                    if let Ok(live_displays) =
                        crate::capture::win_dxgi_enum::enumerate_dxgi_displays()
                        && !live_displays.is_empty()
                    {
                        self.topology.reconcile_live_displays(&live_displays);
                    }
                }
            }
        }
    }

    /// 将单键事件交由专用零窗口线程执行 `SendInput`。
    fn send_resolved_key(&self, key: ResolvedWinKey, pressed: bool) -> Result<(), AppError> {
        let input = win_key_action_to_input(WinKeyAction { key, pressed });
        self.worker.dispatch_inputs(vec![input])
    }

    /// 执行绝对鼠标移动 `SendInput` 并返回目标虚拟桌面整数像素坐标；
    /// 若目标 `display_id` 已消失或对应设备已被移除，暂停本次定位输入并返回 `Ok(None)`，绝不回退主屏或误点其他屏幕。
    fn dispatch_mouse_move_raw(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<Option<(i32, i32)>, AppError> {
        let vdesk = query_virtual_desktop_bounds();
        self.refresh_displays_if_stale(display_id, vdesk);
        let Some(display_rect) = self.topology.resolve_input_target(display_id, vdesk) else {
            return Ok(None);
        };
        let (dx, dy) = map_normalized_to_virtual_desktop(display_rect, vdesk, x_norm, y_norm);
        let input = build_mouse_input(
            dx,
            dy,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        self.worker.dispatch_inputs(vec![input])?;
        Ok(Some(map_normalized_to_screen_pixel(
            display_rect,
            x_norm,
            y_norm,
        )))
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
    /// 仅记账已送达且通过目标完整性校验的按键，避免失败按下或释放污染重试集合。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::ReleaseAllModifiers) {
            return self.release_all_modifiers();
        }
        let input_guard = super::win_window_input::acquire_desktop_input()?;
        let had_inputs = !self.pressed_keys.is_empty() || !self.pressed_mouse_buttons.is_empty();
        let result = (|| match event {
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
                let result = self
                    .send_resolved_key(resolved, pressed)
                    .and_then(|()| self.uipi_probe.check_foreground());
                held::commit(&mut self.pressed_keys, resolved, pressed, result)
            }
            ReliableInputEvent::UnicodeText { text } => {
                self.send_unicode_text(text)?;
                if text.is_empty() {
                    Ok(())
                } else {
                    self.uipi_probe.check_foreground()
                }
            }
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let pressed = *state == KeyState::Pressed;
                let target_screen_pt = if let Some(coord) = pos {
                    match self.dispatch_mouse_move_raw(*display_id, coord.x, coord.y)? {
                        Some(pt) => Some(pt),
                        None if pressed => return Ok(()),
                        None => None,
                    }
                } else {
                    None
                };
                let (flags, mouse_data) = encode_mouse_button_flags(*button, pressed);
                let input = build_mouse_input(0, 0, mouse_data, flags);
                let result =
                    self.worker.dispatch_inputs(vec![input]).and_then(
                        |()| match target_screen_pt {
                            Some((sx, sy)) => self.uipi_probe.check_point(sx, sy),
                            None => self.uipi_probe.check_cursor_point(),
                        },
                    );
                held::commit(&mut self.pressed_mouse_buttons, *button, pressed, result)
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
                    self.worker.dispatch_inputs(batch)?;
                    self.uipi_probe.check_cursor_point()?;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => unreachable!(),
        })();
        input_guard.update_desktop_ownership(
            had_inputs,
            !self.pressed_keys.is_empty() || !self.pressed_mouse_buttons.is_empty(),
        );
        result
    }

    /// 鼠标数据报同样经过交接门禁，不能在窗口旧代次撤销期间注入。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        let _input_guard = super::win_window_input::acquire_desktop_input()?;
        let Some((screen_x, screen_y)) =
            self.dispatch_mouse_move_raw(display_id, x_norm, y_norm)?
        else {
            return Ok(());
        };
        self.uipi_probe.check_point(screen_x, screen_y)
    }

    /// 相对鼠标与可靠消息共享输入代次，避免绕过窗口交接。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        let _input_guard = super::win_window_input::acquire_desktop_input()?;
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
        self.worker.dispatch_inputs(vec![input])?;
        self.uipi_probe.check_foreground()
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    fn take_topology_resync_requested(&mut self) -> bool {
        self.topology.take_needs_resync()
    }

    /// 批量释放与前台检查共同成功才清空快照，失败时仍能补发。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        let input_guard = super::win_window_input::acquire_desktop_input()?;
        let had_inputs = !self.pressed_keys.is_empty() || !self.pressed_mouse_buttons.is_empty();
        let result = held::release(
            &mut self.pressed_keys,
            &mut self.pressed_mouse_buttons,
            |batch| {
                self.worker.dispatch_inputs(batch)?;
                self.uipi_probe.check_foreground()
            },
        );
        input_guard.update_desktop_ownership(
            had_inputs,
            !self.pressed_keys.is_empty() || !self.pressed_mouse_buttons.is_empty(),
        );
        result
    }
}

/// 通过 `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 低成本查询单个显示设备的实时桌面矩形，
/// 用于在虚拟桌面总边界未变（如副屏高度缩小）时即时感知单屏分辨率变化或设备离线。
fn query_live_display_rect(device_name: &str) -> Option<DesktopRect> {
    use windows::{
        Win32::Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplaySettingsExW,
        },
        core::PCWSTR,
    };

    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide` 为 NUL 结尾 UTF-16 设备名，`mode` 已清零并填充准确 `dmSize`。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !ok || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `dmPosition` 属于 `DEVMODEW` 显示分支成员，调用 `EnumDisplaySettingsExW` 成功后该分支有效。
    let (left, top) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmPosition.x,
            mode.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    Some(DesktopRect {
        left,
        top,
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
    })
}
