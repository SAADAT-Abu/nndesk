//! 会话窗口主线程识别、跨平台本地系统光标引用计数可见性同步与控制回执类型映射（`session_bridge` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
};

use nndesk_application::{ControlMessage, SystemControlKind, ports::system::ClipboardPayload};
use nndesk_ui::PortForwardRuleView;
use uuid::Uuid;

use super::DesktopSessionBridge;

/// Windows `ShowCursor` 幂等归零对齐循环上限，防止极端驱动状态导致无限循环。
#[cfg(windows)]
const MAX_SHOW_CURSOR_ITERS: u32 = 32;

/// 进程级当前要求隐藏本地系统光标的会话持有者计数：多会话并行时仅在 `0 <-> 1` 边缘切换系统光标。
pub(super) static HIDDEN_CURSOR_OWNERS: AtomicUsize = AtomicUsize::new(0);

/// 记录当前进程已向操作系统实际下发的系统光标隐藏态。
static OS_CURSOR_HIDDEN_APPLIED: AtomicBool = AtomicBool::new(false);

/// 记录 GPUI 前台主线程 ID，用于在跨线程 Drop 会话或 UI 桥接调用时精确识别主渲染线程。
static GUI_THREAD_ID: Mutex<Option<ThreadId>> = Mutex::new(None);

/// 记录当前线程为 GPUI 主 UI 线程（在 `run_native_windows` 入口调用）。
pub fn record_gui_thread() {
    *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) = Some(thread::current().id());
}

/// 判断当前线程是否属于已登记的 GPUI 主 UI 线程；若尚未登记（如纯后台单元测试），默认返回 `true` 以兼容光标测试。
pub fn is_gui_thread() -> bool {
    match *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) {
        Some(gui_id) => thread::current().id() == gui_id,
        None => true,
    }
}

/// 严格判断当前线程是否为真实已启动的 GPUI 主窗口渲染线程（未启动窗口系统的无头测试线程返回 `false`）。
pub fn is_real_gui_thread() -> bool {
    (*GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner())) == Some(thread::current().id())
}

/// 返回当前进程级正在隐藏本地系统光标的活跃会话数量。
pub fn hidden_cursor_owner_count() -> usize {
    HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire)
}

/// 在 GPUI 主线程依据进程级 `HIDDEN_CURSOR_OWNERS` 幂等对齐本地系统光标可见性。
pub fn sync_system_cursor_visibility() {
    let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
    let prev_applied = OS_CURSOR_HIDDEN_APPLIED.swap(should_hide, Ordering::AcqRel);
    if prev_applied != should_hide {
        set_system_cursor_visible(!should_hide);
    }
}

/// 原子递减进程级光标隐藏持有者计数并返回递减前数值。
pub(super) fn decrement_hidden_cursor_owners() -> usize {
    HIDDEN_CURSOR_OWNERS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.saturating_sub(1))
        })
        .unwrap_or(0)
}

/// 将需要被控端回执的 `ControlMessage` 映射到对应 `SystemControlKind`（供指令发送失败本地兜底回执使用）。
pub(super) fn control_message_to_system_kind(
    message: &ControlMessage,
) -> Option<SystemControlKind> {
    match message {
        ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
            Some(SystemControlKind::PrivacyScreen)
        }
        ControlMessage::LockRemoteInput { .. } | ControlMessage::TrackedLockRemoteInput { .. } => {
            Some(SystemControlKind::LockRemoteInput)
        }
        ControlMessage::TrackedSetPrivacyMode { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::DetachVirtualDisplay { .. } => {
            Some(SystemControlKind::DetachVirtualDisplay)
        }
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetVoiceIntercom { .. } => Some(SystemControlKind::VoiceIntercom),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        ControlMessage::RequestInputElevation => Some(SystemControlKind::EnableHostService),
        _ => None,
    }
}

/// 切换本地系统光标可见性（Windows 有界 `ShowCursor` 幂等归零对齐 / macOS `CGDisplayHideCursor`）。
fn set_system_cursor_visible(visible: bool) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn ShowCursor(b_show: i32) -> i32;
        }
        unsafe {
            if visible {
                for _ in 0..MAX_SHOW_CURSOR_ITERS {
                    if ShowCursor(1) >= 0 {
                        break;
                    }
                }
            } else {
                for _ in 0..MAX_SHOW_CURSOR_ITERS {
                    if ShowCursor(0) < 0 {
                        break;
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGDisplayHideCursor(display: u32) -> i32;
            fn CGDisplayShowCursor(display: u32) -> i32;
        }
        unsafe {
            if visible {
                let _ = CGDisplayShowCursor(K_CG_NULL_DIRECT_DISPLAY);
            } else {
                let _ = CGDisplayHideCursor(K_CG_NULL_DIRECT_DISPLAY);
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = visible;
    }
}

impl DesktopSessionBridge {
    /// 读取当前远控会话关联设备（或一次性协助会话）的端口映射规则列表。
    pub(super) fn session_port_forward_rules_impl(&self) -> Vec<PortForwardRuleView> {
        self.ui_bridge
            .as_ref()
            .map(|b| b.port_forward_rules_for(self.session.effective_device_id()))
            .unwrap_or_default()
    }

    /// 检查本地监听端口是否空闲可绑定。
    pub(super) fn session_is_local_port_available_impl(&self, local_port: u16) -> bool {
        if let Some(b) = &self.ui_bridge {
            return b.is_local_port_available(local_port);
        }
        local_port >= 1024 && std::net::TcpListener::bind(("127.0.0.1", local_port)).is_ok()
    }

    /// 基于偏好端口推荐一个当前未冲突的非特权本地监听端口。
    pub(super) fn session_recommend_available_local_port_impl(&self, preferred: u16) -> u16 {
        if let Some(b) = &self.ui_bridge {
            return b.recommend_available_local_port(preferred);
        }
        let base = if preferred < 1024 {
            preferred.saturating_add(10_000)
        } else {
            preferred
        };
        for offset in 0..=200u16 {
            let candidate = base.saturating_add(offset);
            if candidate >= 1024 && self.session_is_local_port_available_impl(candidate) {
                return candidate;
            }
        }
        18080
    }

    /// 在远控会话内新增并立即启用一条支持自定义名称的端口映射规则。
    pub(super) fn session_add_port_forward_rule_impl(
        &self,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.add_port_forward_rule_named(
            self.session.effective_device_id(),
            name,
            local_port,
            remote_host,
            remote_port,
        )
    }

    /// 在远控会话内启停指定端口映射规则。
    pub(super) fn session_toggle_port_forward_rule_impl(
        &self,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.toggle_port_forward_rule(self.session.effective_device_id(), rule_id, enabled)
    }

    /// 在远控会话内停止并删除指定端口映射规则。
    pub(super) fn session_remove_port_forward_rule_impl(
        &self,
        rule_id: Uuid,
    ) -> Result<(), String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.remove_port_forward_rule(rule_id)
    }

    /// 在远控会话内将本地端口映射入口地址等文本复制到系统剪贴板。
    pub(super) fn session_copy_to_clipboard_impl(&self, text: &str) -> Result<(), String> {
        if let Some(b) = &self.ui_bridge {
            return b.copy_to_clipboard(text);
        }
        if let Some(clip) = &self.session.clipboard {
            let clip = Arc::clone(clip);
            let payload = ClipboardPayload::Text(text.to_owned());
            self.session.runtime.spawn(async move {
                let _ = clip.write(&payload).await;
            });
        }
        Ok(())
    }
}
