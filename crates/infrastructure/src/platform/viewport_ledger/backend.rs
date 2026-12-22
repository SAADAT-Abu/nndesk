//! 活动窗口就地自适应的平台后端抽象，以及非 Windows/macOS 平台的空实现。
//!
//! 账本只依赖此 trait，因此纯逻辑测试可用内存 fake 完整覆盖，且绝不触碰真实窗口焦点。
//!
//! @author kongweiguang

use std::sync::Arc;

use super::model::{WindowRect, WindowState};
use crate::error::InfraError;

/// 窗口操作后端：`window_id` 是平台自定义的不透明句柄（Windows 为 HWND 数值，macOS 为 `pid<<32|CGWindowID`）。
///
/// 约束：所有方法必须是短时、非阻塞重试的；窗口已不存在时 `window_state` 返回 `Ok(None)`，
/// 其余写操作对不存在的窗口应返回错误，由账本按「窗口已消失」或失败分类处理。
pub trait WindowFitBackend: Send + Sync {
    /// 返回当前前台窗口句柄；无前台窗口或不可读时返回 `Ok(None)`。
    fn foreground_window(&self) -> Result<Option<u64>, InfraError>;

    /// 读取窗口即时状态；窗口不存在返回 `Ok(None)`。
    fn window_state(&self, window_id: u64) -> Result<Option<WindowState>, InfraError>;

    /// 设置窗口矩形（不抢焦点、不改 Z 序）。
    fn set_rect(&self, window_id: u64, rect: WindowRect) -> Result<(), InfraError>;

    /// 将窗口恢复为普通态（取消最大化/最小化），用于改动前与还原前。
    fn restore_normal(&self, window_id: u64) -> Result<(), InfraError>;

    /// 将窗口最大化，用于还原改动前就处于最大化的窗口。
    fn set_maximized(&self, window_id: u64) -> Result<(), InfraError>;

    /// 将窗口最小化，用于还原改动前就处于最小化的窗口。
    fn set_minimized(&self, window_id: u64) -> Result<(), InfraError>;

    /// 向窗口注入字号步数（正数 Ctrl/Cmd+「+」，负数 Ctrl/Cmd+「-」）；该操作会短暂激活目标窗口。
    fn send_zoom_steps(&self, window_id: u64, steps: i32) -> Result<(), InfraError>;
}

/// 不支持原地适配的平台使用的空后端：读操作返回「无窗口」，写操作返回 `Unsupported`。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedWindowFitBackend;

impl UnsupportedWindowFitBackend {
    /// 统一构造「当前平台不支持」错误。
    fn unsupported() -> InfraError {
        InfraError::Unsupported {
            feature: "window_fit",
            reason: "This platform does not support in-place active window fitting".to_owned(),
        }
    }
}

impl WindowFitBackend for UnsupportedWindowFitBackend {
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(None)
    }

    fn window_state(&self, _window_id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(None)
    }

    fn set_rect(&self, _window_id: u64, _rect: WindowRect) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    fn restore_normal(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    fn set_maximized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    fn set_minimized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    fn send_zoom_steps(&self, _window_id: u64, _steps: i32) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }
}

/// 按编译目标构造系统窗口后端：Windows → Win32，macOS → AXUIElement，其余 → 空实现。
pub fn create_window_fit_backend() -> Arc<dyn WindowFitBackend> {
    #[cfg(windows)]
    {
        Arc::new(crate::platform::win_window_fit::WindowsWindowFitBackend::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::platform::mac_window_fit::MacWindowFitBackend::new())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Arc::new(UnsupportedWindowFitBackend)
    }
}
