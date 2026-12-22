//! 跨平台轻量系统托盘模块（基于 `tray-icon 0.27`：Windows Shell / macOS NSStatusItem / Linux KSNI）：
//! 提供「显示主控制台」与「退出 nnDesk」菜单项及左键/双击唤起，在无桌面或无托盘服务环境下优雅降级。
//!
//! @author kongweiguang

use image::{ImageFormat, imageops::FilterType};
use tracing::warn;
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
};
#[cfg(not(target_os = "macos"))]
use tray_icon::{MouseButton, MouseButtonState};

const TRAY_MENU_SHOW_ID: &str = "nndesk.tray.show";
const TRAY_MENU_QUIT_ID: &str = "nndesk.tray.quit";

/// 品牌 2B 陶瓷白·苹果蓝 256×256 高清图标编译期内嵌字节（与标题栏、任务栏图标 100% 统一）。
pub const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../resources/icons/nndesk-256.png");

/// 系统托盘标准 RGBA 图标尺寸（32×32，兼顾高 DPI 托盘清晰度与各平台内存开销）。
pub const TRAY_ICON_SIZE: u32 = 32;

/// 系统托盘投递给 GPUI 窗口编排层的用户意图动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ShowConsole,
    Quit,
}

/// 进程级系统托盘句柄：持有底层 `TrayIcon` 与菜单项标识，随主事件循环退出自动释放。
pub struct DesktopTray {
    _tray: TrayIcon,
    show_id: MenuId,
    quit_id: MenuId,
}

impl DesktopTray {
    /// 尝试在当前平台创建轻量系统托盘图标与右键菜单；无托盘服务或无头环境时记录日志并返回 `None`。
    pub fn try_create() -> Option<Self> {
        let icon = match build_brand_tray_icon() {
            Ok(icon) => icon,
            Err(err) => {
                warn!("Failed to build the system tray icon; degraded to no-tray mode: {err}");
                return None;
            }
        };

        let menu = Menu::new();
        let show_item = MenuItem::with_id(TRAY_MENU_SHOW_ID, "Show main console", true, None);
        let separator = PredefinedMenuItem::separator();
        let quit_item = MenuItem::with_id(TRAY_MENU_QUIT_ID, "Quit nnDesk", true, None);
        let show_id = show_item.id().clone();
        let quit_id = quit_item.id().clone();

        if let Err(err) = menu.append_items(&[&show_item, &separator, &quit_item]) {
            warn!("Failed to assemble the system tray menu; degraded to no-tray mode: {err}");
            return None;
        }

        match TrayIconBuilder::new()
            .with_tooltip("nnDesk remote desktop (running in background)")
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .build()
        {
            Ok(tray) => Some(Self {
                _tray: tray,
                show_id,
                quit_id,
            }),
            Err(err) => {
                warn!(
                    "Failed to initialize the system tray (possibly no desktop or no StatusNotifier environment); continuing in degraded mode: {err}"
                );
                None
            }
        }
    }

    /// 非阻塞轮询一次系统托盘菜单或点击事件，并映射为标准 `TrayAction`。
    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.show_id {
                return Some(TrayAction::ShowConsole);
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            match event {
                TrayIconEvent::DoubleClick { .. } => return Some(TrayAction::ShowConsole),
                // macOS 状态栏图标左键由系统原生弹出下拉菜单，避免同时抢焦点与弹菜单冲突；Windows/Linux 保留单击直达主控台。
                #[cfg(not(target_os = "macos"))]
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => return Some(TrayAction::ShowConsole),
                _ => {}
            }
        }
        None
    }
}

/// 解码品牌 PNG 图标并以 `Lanczos3` 高质量滤波缩放到目标边长 RGBA8 字节缓冲。
pub fn decode_tray_icon_rgba(png_bytes: &[u8], target_size: u32) -> Result<Vec<u8>, String> {
    if target_size == 0 {
        return Err("The tray icon target size must be greater than 0".to_owned());
    }
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .map_err(|err| format!("Failed to decode the brand PNG tray icon: {err}"))?;
    let resized = decoded.resize_exact(target_size, target_size, FilterType::Lanczos3);
    Ok(resized.into_rgba8().into_raw())
}

/// 优先使用编译期内嵌的品牌 2B 陶瓷白·苹果蓝高清 PNG 构造 32×32 托盘图标，仅在极端解码异常时回退程序化图标。
pub fn build_brand_tray_icon() -> Result<Icon, String> {
    match decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE).and_then(|rgba| {
        Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE).map_err(|err| err.to_string())
    }) {
        Ok(icon) => Ok(icon),
        Err(err) => {
            warn!(
                "Failed to load the brand 2B high resolution PNG tray icon; fell back to the programmatic icon: {err}"
            );
            build_procedural_tray_icon()
        }
    }
}

/// 极端异常回退：程序化生成 32×32 RGBA 品牌托盘图标（深靛蓝圆角底 + 白色几何 N 字形），零外部图标文件依赖。
fn build_procedural_tray_icon() -> Result<Icon, String> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            let in_corner_cut = !(4..SIZE - 4).contains(&x) && !(4..SIZE - 4).contains(&y) && {
                let cx = if x < 4 {
                    4.0 - x as f32
                } else {
                    (x - (SIZE - 5)) as f32
                };
                let cy = if y < 4 {
                    4.0 - y as f32
                } else {
                    (y - (SIZE - 5)) as f32
                };
                cx * cx + cy * cy > 18.0
            };
            if in_corner_cut {
                continue;
            }

            // 靛蓝渐变背景（#3B5BDB -> #4C6EF5）
            let bg_r = 59u8.saturating_add(((y * 17) / SIZE) as u8);
            let bg_g = 91u8.saturating_add(((y * 19) / SIZE) as u8);
            let bg_b = 219u8.saturating_add(((y * 26) / SIZE) as u8);

            // 居中绘制清晰白色 "N" 笔画（x ∈ [8..23], y ∈ [8..23]）
            let in_n_box = (8..=23).contains(&x) && (8..=23).contains(&y);
            let on_left_bar = in_n_box && (8..=11).contains(&x);
            let on_right_bar = in_n_box && (20..=23).contains(&x);
            let on_diag = in_n_box && {
                let expected_x = 10 + ((y - 8) * 11) / 15;
                x.abs_diff(expected_x) <= 1
            };

            if on_left_bar || on_right_bar || on_diag {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                rgba[idx] = bg_r;
                rgba[idx + 1] = bg_g;
                rgba[idx + 2] = bg_b;
                rgba[idx + 3] = 255;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE, SIZE).map_err(|err| err.to_string())
}
