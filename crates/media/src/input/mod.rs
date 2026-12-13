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
}

impl CursorStateTracker {
    /// 创建空白光标追踪去重器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 过滤输入 `CursorInfo`：仅在位置、可见性或形状 ID 确有变化时返回精简增量；完全一致返回 `None`。
    pub fn filter_delta(&mut self, mut info: CursorInfo) -> Option<CursorInfo> {
        let pos_changed = self.last_pos != Some((info.x, info.y));
        let vis_changed = self.last_visible != Some(info.visible);
        let shape_changed = match &info.shape_update {
            Some(shape) if self.last_shape_id == Some(shape.shape_id) => {
                info.shape_update = None;
                false
            }
            Some(shape) => {
                self.last_shape_id = Some(shape.shape_id);
                true
            }
            None => false,
        };

        if !pos_changed && !vis_changed && !shape_changed {
            return None;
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
    }
}

/// 输入注入器工厂：按当前平台构造原生 `InputInjector`（Windows `SendInput` / macOS `CGEvent` / Linux Wayland Portal 或 uinput / X11 XTest）。
pub struct InputInjectorFactory;

impl InputInjectorFactory {
    /// 按给定显示器拓扑构造键鼠输入注入器。
    pub fn create(displays: Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(win_sendinput::WinSendInputInjector::new(displays)))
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
