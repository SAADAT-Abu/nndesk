//! 跨平台键鼠输入注入抽象、多显示器虚拟桌面坐标精确映射、扫描码解码与光标状态去重追踪器。
//!
//! @author kongweiguang

#[cfg(target_os = "linux")]
pub mod linux_portal;
#[cfg(target_os = "linux")]
pub mod linux_uinput;
#[cfg(target_os = "linux")]
pub mod linux_xtest;
pub mod mac_cgevent;
pub mod stub;
#[cfg(windows)]
pub(crate) mod win_desktop_attach;
#[cfg(windows)]
pub mod win_sendinput;
#[cfg(windows)]
pub mod win_sendinput_worker;
#[cfg(windows)]
pub mod win_window_input;

/// NNDesk 自注入键鼠事件的 `dwExtraInfo` 魔数标识（`"NNDS"` = `0x4E4E_4453`），
/// 供本地低级键鼠钩子（如 Windows `WH_KEYBOARD_LL`）识别并放行本进程注入事件，防止钩子自环回。
pub use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DisplayInfo, InputInjector},
};
use nndesk_protocol::CursorShapeUpdate;

/// 单个显示器在操作系统虚拟桌面坐标系中的矩形区域（支持负坐标左/上扩展屏）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl DesktopRect {
    /// 由 `DisplayInfo` 构造桌面矩形区域。
    pub const fn from_display(info: &DisplayInfo) -> Self {
        Self {
            left: info.x,
            top: info.y,
            width: info.width,
            height: info.height,
        }
    }
}

/// 操作系统整个虚拟桌面边界（对应 Win32 `SM_XVIRTUALSCREEN` / `SM_YVIRTUALSCREEN` / 宽高）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// 校验输入注入器缓存的多屏拓扑联合外接矩形是否与操作系统实时虚拟桌面边界完全一致。
///
/// 根因修复：当虚拟显示器（如 MttVDD）发生静默分辨率回退（如 3456×2234 回落至 1920×1080）或用户在
/// 系统设置中修改分辨率时，实时 `GetSystemMetrics(SM_CXVIRTUALSCREEN/SM_CYVIRTUALSCREEN)` 会立即变化，
/// 而注入器缓存的 `DisplayInfo` 若未同步则必然触发本函数返回 `false`，驱动按需无感自愈刷新。
pub fn cached_topology_matches_virtual_desktop(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    vdesk: VirtualDesktopBounds,
) -> bool {
    if displays.is_empty() || vdesk.width == 0 || vdesk.height == 0 {
        return false;
    }
    let mut min_left = i64::MAX;
    let mut min_top = i64::MAX;
    let mut max_right = i64::MIN;
    let mut max_bottom = i64::MIN;
    for rect in displays.values() {
        if rect.width == 0 || rect.height == 0 {
            return false;
        }
        let left = i64::from(rect.left);
        let top = i64::from(rect.top);
        let right = left + i64::from(rect.width);
        let bottom = top + i64::from(rect.height);
        min_left = min_left.min(left);
        min_top = min_top.min(top);
        max_right = max_right.max(right);
        max_bottom = max_bottom.max(bottom);
    }
    min_left == i64::from(vdesk.left)
        && min_top == i64::from(vdesk.top)
        && (max_right - min_left) == i64::from(vdesk.width)
        && (max_bottom - min_top) == i64::from(vdesk.height)
}

/// 结合实时虚拟桌面边界解析目标显示器矩形，防止残留的过大/越界缓存尺寸引发鼠标比例漂移。
///
/// 约束说明：
/// - 诊断快照可能只剩一个已知目标，不能把扩屏后的整个桌面当作该目标；
/// - 若目标屏缓存矩形超出实时 `vdesk` 边界（例如刷新暂未完成时仍持有旧的 3456×2234），
///   按 `vdesk` 交集钳制宽高，杜绝绝对鼠标映射出现 1.8x~2.06x 线性外溢漂移。
pub fn resolve_display_rect_aligned(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    display_id: u16,
    vdesk: VirtualDesktopBounds,
) -> DesktopRect {
    let vdesk_rect = DesktopRect {
        left: vdesk.left,
        top: vdesk.top,
        width: vdesk.width,
        height: vdesk.height,
    };
    let raw = displays
        .get(&display_id)
        .copied()
        .or_else(|| primary_display_id.and_then(|id| displays.get(&id).copied()));
    let Some(rect) = raw else {
        return vdesk_rect;
    };
    let v_left = i64::from(vdesk.left);
    let v_top = i64::from(vdesk.top);
    let v_right = v_left + i64::from(vdesk.width);
    let v_bottom = v_top + i64::from(vdesk.height);
    let r_left = i64::from(rect.left);
    let r_top = i64::from(rect.top);
    let r_right = r_left + i64::from(rect.width);
    let r_bottom = r_top + i64::from(rect.height);
    if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
        return rect;
    }
    let clamped_left = r_left.clamp(v_left, v_right);
    let clamped_top = r_top.clamp(v_top, v_bottom);
    let clamped_right = r_right.clamp(clamped_left, v_right);
    let clamped_bottom = r_bottom.clamp(clamped_top, v_bottom);
    let clamped_w = (clamped_right - clamped_left) as u32;
    let clamped_h = (clamped_bottom - clamped_top) as u32;
    if clamped_w == 0 || clamped_h == 0 {
        return vdesk_rect;
    }
    DesktopRect {
        left: clamped_left as i32,
        top: clamped_top as i32,
        width: clamped_w,
        height: clamped_h,
    }
}

/// 单个已缓存显示器的稳定设备名与桌面几何，用于按稳定设备身份核对延迟到达的定位输入。
#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedDisplayTarget {
    device_name: String,
    rect: Option<DesktopRect>,
}

/// 面向定位输入的安全显示器拓扑缓存：
/// - 广播快照只更新几何和诊断信息。会话内曾指向多个设备的编号没有可用的输入代际，必须隔离至重连；
/// - 自愈核对（`reconcile_live_displays`）严格按稳定 `device_name` 原地更新既有 `display_id` 的矩形，
///   被拔除的屏幕立即清除矩形，保留设备名以便原屏恢复，同时置位 `needs_resync` 通知上层重新广播拓扑；
/// - 单屏尺寸刷新（`update_target_rect`）可在虚拟桌面总边界不变（如副屏高度缩小）时即时校正该屏坐标；
/// - `resolve_input_target` 在编号缺失或对应设备已消失时返回 `None` 并置位 `needs_resync`，暂停本次定位输入绝不回退主屏。
#[derive(Clone, Debug, Default)]
pub struct DisplayInputTopologyCache {
    targets: std::collections::HashMap<u16, CachedDisplayTarget>,
    published_names: std::collections::HashMap<u16, Option<String>>,
    primary_display_id: Option<u16>,
    needs_resync: bool,
}

impl DisplayInputTopologyCache {
    /// 两条广播路径都在发送前调用。失败、重发和本地发送成功均不能排除旧输入，故冲突记为不可逆的 None。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.targets.clear();
        self.primary_display_id = None;
        self.needs_resync |= displays.is_empty();
        for info in &displays {
            let binding = self
                .published_names
                .entry(info.id)
                .or_insert_with(|| Some(info.name.clone()));
            if binding.as_ref().is_some_and(|name| {
                !name.eq_ignore_ascii_case(&info.name) || !unique_display(&displays, info)
            }) {
                *binding = None;
                self.needs_resync = true;
            }
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.targets.insert(
                info.id,
                CachedDisplayTarget {
                    device_name: info.name.clone(),
                    rect: Some(DesktopRect::from_display(info)),
                },
            );
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.targets.keys().copied().min();
        }
    }

    /// 实时枚举只能改变已发布设备的可用性，不能增删绑定。短暂漏枚举后仅同名且唯一的原屏可恢复。
    pub fn reconcile_live_displays(&mut self, live_displays: &[DisplayInfo]) {
        self.needs_resync |= live_displays.len() != self.targets.len();
        let mut primary = None;
        for (&old_id, cached) in &mut self.targets {
            let matched = live_displays
                .iter()
                .find(|display| display.name.eq_ignore_ascii_case(&cached.device_name))
                .filter(|display| unique_display(live_displays, display));
            let rect = matched.map(DesktopRect::from_display);
            self.needs_resync |=
                cached.rect != rect || matched.is_none_or(|live| live.id != old_id);
            cached.rect = rect;
            if matched.is_some_and(|live| live.is_primary) {
                primary = Some(old_id);
            }
        }
        self.primary_display_id = primary.or_else(|| {
            self.targets
                .iter()
                .filter_map(|(&id, entry)| entry.rect.map(|_| id))
                .min()
        });
    }

    /// 单屏几何只允许更新在线目标，离线绑定必须经完整的唯一身份核验后才能重新启用。
    pub fn update_target_rect(&mut self, display_id: u16, live_rect: DesktopRect) -> bool {
        let Some(rect) = self
            .targets
            .get_mut(&display_id)
            .and_then(|entry| entry.rect.as_mut())
        else {
            return false;
        };
        if live_rect.width == 0 || live_rect.height == 0 || *rect == live_rect {
            return false;
        }
        *rect = live_rect;
        self.needs_resync = true;
        true
    }

    /// 查询指定 `display_id` 对应的稳定设备名（供单屏快速 `EnumDisplaySettingsExW` 核验使用）。
    pub fn device_name(&self, display_id: u16) -> Option<&str> {
        self.targets
            .get(&display_id)
            .map(|entry| entry.device_name.as_str())
            .filter(|name| !name.trim().is_empty())
    }

    /// 已经发生身份冲突的编号无法通过重复探测恢复，避免每次移动反复发起重同步。
    fn ambiguous(&self, display_id: u16) -> bool {
        self.published_names
            .get(&display_id)
            .is_some_and(Option::is_none)
    }

    /// 只返回在线矩形，避免调用方将离线身份记录误作有效几何。
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.targets.get(&display_id).and_then(|entry| entry.rect)
    }

    /// 返回当前解析出的主显示器编号。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.primary_display_id
    }

    /// 返回当前是否已标记需要由上层重新枚举并广播最新 `DisplayTopology`。
    pub fn needs_resync(&self) -> bool {
        self.needs_resync
    }

    /// 消费并重置 `needs_resync` 标志。
    pub fn take_needs_resync(&mut self) -> bool {
        std::mem::replace(&mut self.needs_resync, false)
    }

    /// 离线设备仍保留身份，但不能参与联合桌面边界计算。
    pub fn rects_map(&self) -> std::collections::HashMap<u16, DesktopRect> {
        self.targets
            .iter()
            .filter_map(|(&id, entry)| entry.rect.map(|rect| (id, rect)))
            .collect()
    }

    /// 判断当前缓存联合边界是否与实时虚拟桌面一致。
    pub fn matches_virtual_desktop(&self, vdesk: VirtualDesktopBounds) -> bool {
        cached_topology_matches_virtual_desktop(&self.rects_map(), vdesk)
    }

    /// 缓存可能只含在线设备的子集，不能据此推断单屏。矩形越界时等待重新核验，避免裁切改变坐标比例。
    pub fn resolve_input_target(
        &mut self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> Option<DesktopRect> {
        if self.ambiguous(display_id) {
            return None;
        }
        let Some(rect) = self.display_rect(display_id) else {
            self.needs_resync = true;
            return None;
        };
        if rect.width <= 1 || rect.height <= 1 {
            self.needs_resync = true;
            return None;
        }
        let v_left = i64::from(vdesk.left);
        let v_top = i64::from(vdesk.top);
        let v_right = v_left + i64::from(vdesk.width);
        let v_bottom = v_top + i64::from(vdesk.height);
        let r_left = i64::from(rect.left);
        let r_top = i64::from(rect.top);
        let r_right = r_left + i64::from(rect.width);
        let r_bottom = r_top + i64::from(rect.height);
        if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
            return Some(rect);
        }
        self.needs_resync = true;
        None
    }
}

/// 空名、重复名或重复编号均不能用于唯一寻址，禁止依赖枚举顺序选中第一块屏。
fn unique_display(displays: &[DisplayInfo], target: &DisplayInfo) -> bool {
    !target.name.trim().is_empty()
        && displays
            .iter()
            .filter(|display| {
                display.id == target.id || display.name.eq_ignore_ascii_case(&target.name)
            })
            .count()
            == 1
}

/// 将目标显示器内的归一化绝对坐标（`0..=65535`）精确映射到全虚拟桌面绝对坐标（`0..=65535`），
/// 彻底兼容任意多屏排列（包含位于主屏左侧或上方的负坐标显示器）。
pub fn map_normalized_to_virtual_desktop(
    display: DesktopRect,
    virtual_desktop: VirtualDesktopBounds,
    x_norm: u16,
    y_norm: u16,
) -> (i32, i32) {
    if display.width <= 1
        || display.height <= 1
        || virtual_desktop.width <= 1
        || virtual_desktop.height <= 1
    {
        return (i32::from(x_norm), i32::from(y_norm));
    }
    let px = f64::from(display.left)
        + (f64::from(x_norm) / f64::from(u16::MAX)) * f64::from(display.width - 1);
    let py = f64::from(display.top)
        + (f64::from(y_norm) / f64::from(u16::MAX)) * f64::from(display.height - 1);

    let vx = (((px - f64::from(virtual_desktop.left)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.width - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    let vy = (((py - f64::from(virtual_desktop.top)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.height - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    (vx, vy)
}

/// 解析后的硬件扫描码与扩展键标志（供 `SendInput` `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY` 使用）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HardwareScancode {
    pub code: u16,
    pub extended: bool,
}

/// 解析协议层传入的 `scancode`（兼容 `0xE0xx` / `0xE1xx` 扩展前缀及常见 USB HID Usage 兜底）。
pub fn decode_hardware_scancode(scancode: u32, hid_usage: Option<u16>) -> Option<HardwareScancode> {
    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(HardwareScancode {
                code: low,
                extended,
            });
        }
    }
    hid_usage.and_then(hid_usage_to_ps2_scancode)
}

/// 将常用 USB HID Keyboard Usage ID（Usage Page 0x07）映射为 Windows PS/2 Set-1 扫描码。
pub const fn hid_usage_to_ps2_scancode(usage: u16) -> Option<HardwareScancode> {
    let (code, extended) = match usage {
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // -
        0x2E => (0x0D, false), // =
        0x2F => (0x1A, false), // [
        0x30 => (0x1B, false), // ]
        0x31 => (0x2B, false), // \
        0x33 => (0x27, false), // ;
        0x34 => (0x28, false), // '
        0x35 => (0x29, false), // `
        0x36 => (0x33, false), // ,
        0x37 => (0x34, false), // .
        0x38 => (0x35, false), // /
        0x39 => (0x3A, false), // CapsLock
        0x3A => (0x3B, false), // F1
        0x3B => (0x3C, false), // F2
        0x3C => (0x3D, false), // F3
        0x3D => (0x3E, false), // F4
        0x3E => (0x3F, false), // F5
        0x3F => (0x40, false), // F6
        0x40 => (0x41, false), // F7
        0x41 => (0x42, false), // F8
        0x42 => (0x43, false), // F9
        0x43 => (0x44, false), // F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12
        0x46 => (0x37, true),  // PrintScreen
        0x47 => (0x46, false), // ScrollLock
        0x48 => (0x45, false), // Pause
        0x49 => (0x52, true),  // Insert
        0x4A => (0x47, true),  // Home
        0x4B => (0x49, true),  // PageUp
        0x4C => (0x53, true),  // Delete
        0x4D => (0x4F, true),  // End
        0x4E => (0x51, true),  // PageDown
        0x4F => (0x4D, true),  // Right
        0x50 => (0x4B, true),  // Left
        0x51 => (0x50, true),  // Down
        0x52 => (0x48, true),  // Up
        0x53 => (0x45, true),  // NumLock
        0x54 => (0x35, true),  // NumpadDivide
        0x55 => (0x37, false), // NumpadMultiply
        0x56 => (0x4A, false), // NumpadSubtract
        0x57 => (0x4E, false), // NumpadAdd
        0x58 => (0x1C, true),  // NumpadEnter
        0x59 => (0x4F, false), // Numpad1
        0x5A => (0x50, false), // Numpad2
        0x5B => (0x51, false), // Numpad3
        0x5C => (0x4B, false), // Numpad4
        0x5D => (0x4C, false), // Numpad5
        0x5E => (0x4D, false), // Numpad6
        0x5F => (0x47, false), // Numpad7
        0x60 => (0x48, false), // Numpad8
        0x61 => (0x49, false), // Numpad9
        0x62 => (0x52, false), // Numpad0
        0x63 => (0x53, false), // NumpadDecimal
        0x64 => (0x56, false), // IntlBackslash
        0x65 => (0x5D, true),  // ContextMenu
        0x67 => (0x59, false), // NumpadEqual
        0x68 => (0x64, false), // F13
        0x69 => (0x65, false), // F14
        0x6A => (0x66, false), // F15
        0x6B => (0x67, false), // F16
        0x6C => (0x68, false), // F17
        0x6D => (0x69, false), // F18
        0x6E => (0x6A, false), // F19
        0x6F => (0x6B, false), // F20
        0x70 => (0x6C, false), // F21
        0x71 => (0x6D, false), // F22
        0x72 => (0x6E, false), // F23
        0x73 => (0x76, false), // F24
        0x7F => (0x20, true),  // AudioVolumeMute
        0x80 => (0x30, true),  // AudioVolumeUp
        0x81 => (0x2E, true),  // AudioVolumeDown
        0x85 => (0x7E, false), // NumpadComma
        0x87 => (0x73, false), // IntlRo
        0x89 => (0x7D, false), // IntlYen
        0xE0 => (0x1D, false), // Left Control
        0xE1 => (0x2A, false), // Left Shift
        0xE2 => (0x38, false), // Left Alt
        0xE3 => (0x5B, true),  // Left Win/Meta
        0xE4 => (0x1D, true),  // Right Control
        0xE5 => (0x36, false), // Right Shift
        0xE6 => (0x38, true),  // Right Alt
        0xE7 => (0x5C, true),  // Right Win/Meta
        _ => return None,
    };
    Some(HardwareScancode { code, extended })
}

/// 光标状态追踪去重器：过滤完全重复的位置/可见性/形状上报，减少无意义的 Plane 0 广播。
#[derive(Clone, Debug, Default)]
pub struct CursorStateTracker {
    last_pos: Option<(i32, i32)>,
    last_visible: Option<bool>,
    last_shape_id: Option<u64>,
    last_shape: Option<CursorShapeUpdate>,
}

impl CursorStateTracker {
    /// 创建空白光标追踪去重器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 过滤完全重复状态，但可见性变化独立于形状去重；同形状隐藏/恢复时补回缓存位图与正确可见标志。
    pub fn filter_delta(&mut self, mut info: CursorInfo) -> Option<CursorInfo> {
        let pos_changed = self.last_pos != Some((info.x, info.y));
        let vis_changed = self.last_visible != Some(info.visible);
        let shape_changed = info
            .shape_update
            .as_ref()
            .is_some_and(|shape| self.last_shape_id != Some(shape.shape_id));

        if !pos_changed && !vis_changed && !shape_changed {
            return None;
        }
        if vis_changed {
            if info.shape_update.is_none() {
                info.shape_update = self.last_shape.clone();
            }
            if let Some(shape) = &mut info.shape_update {
                shape.visible = info.visible;
            }
        } else if !shape_changed {
            // 纯位置更新不重复传输已经交付的位图。
            info.shape_update = None;
        }
        if let Some(shape) = &info.shape_update {
            self.last_shape_id = Some(shape.shape_id);
            self.last_shape = Some(shape.clone());
        }
        self.last_pos = Some((info.x, info.y));
        self.last_visible = Some(info.visible);
        Some(info)
    }

    /// 重置历史缓存，用于新会话或切屏时强制同步当前光标。
    pub fn reset(&mut self) {
        self.last_pos = None;
        self.last_visible = None;
        self.last_shape_id = None;
        self.last_shape = None;
    }
}

/// 输入注入器工厂：按当前平台构造原生 `InputInjector`（Windows `SendInput` / macOS `CGEvent` / Linux Wayland Portal 或 uinput / X11 XTest）。
pub struct InputInjectorFactory;

impl InputInjectorFactory {
    /// 按给定显示器拓扑构造键鼠输入注入器。
    pub fn create(displays: Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(
                win_sendinput::WinSendInputInjector::with_shared_worker(displays),
            ))
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(mac_cgevent::MacCgEventInjector::new(displays)))
        }
        #[cfg(target_os = "linux")]
        {
            use crate::capture::linux_session::{
                LinuxDisplayBackend, detect_current_linux_display_backend,
            };

            match detect_current_linux_display_backend().map_err(AppError::Media)? {
                LinuxDisplayBackend::Wayland => {
                    if linux_uinput::is_uinput_accessible() {
                        match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                            Ok(injector) => return Ok(Box::new(injector)),
                            Err(err) => {
                                tracing::warn!(
                                    "Linux /dev/uinput 初始化失败，自动回退 Wayland RemoteDesktop Portal：{err}"
                                );
                            }
                        }
                    }
                    let injector =
                        linux_portal::WaylandPortalInjector::from_active_session(displays)?;
                    Ok(Box::new(injector))
                }
                LinuxDisplayBackend::X11 => {
                    let injector = linux_xtest::X11XTestInjector::new(displays)?;
                    Ok(Box::new(injector))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = displays;
            Ok(Box::new(stub::StubInputInjector::new(
                "当前平台尚未实现原生键鼠输入注入器",
            )))
        }
    }

    /// 生产 Windows 路径的具体注入器构造入口：固定绑定进程共享 WinSendInputWorker，
    /// 供组合根与回归测试验证 SendInput 与 BlockInput 同线程。
    #[cfg(windows)]
    pub fn create_windows_sendinput_injector(
        displays: Vec<DisplayInfo>,
    ) -> Result<win_sendinput::WinSendInputInjector, AppError> {
        Ok(win_sendinput::WinSendInputInjector::with_shared_worker(
            displays,
        ))
    }

    /// 绑定已建立的 Wayland Portal 联合会话构造输入注入器：
    /// 若当前进程具备 `/dev/uinput` 权限则优先启用零弹窗内核注入，否则复用同一 `RemoteDesktop` 会话句柄。
    #[cfg(target_os = "linux")]
    pub fn create_for_wayland_session(
        session: std::sync::Arc<crate::capture::linux_wayland::WaylandPortalSharedSession>,
        displays: Vec<DisplayInfo>,
    ) -> Result<Box<dyn InputInjector>, AppError> {
        if linux_uinput::is_uinput_accessible() {
            match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                Ok(injector) => return Ok(Box::new(injector)),
                Err(err) => {
                    tracing::warn!(
                        "Linux /dev/uinput 初始化失败，自动复用 Wayland Portal 联合会话：{err}"
                    );
                }
            }
        }
        let injector = linux_portal::WaylandPortalInjector::from_shared_session(session, displays)?;
        Ok(Box::new(injector))
    }
}
