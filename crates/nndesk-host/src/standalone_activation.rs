//! 独立应用单路有界激活控制器：每次本地显式操作只发起一次系统前台尝试并等待确认。
//!
//! 设计原因：将 Win32 调用与时钟注入隔离，既避免焦点抢占循环，也能确定性地回归成功、
//! 拒绝、超时、目标覆盖与旧代次失效边界。@author kongweiguang

use nndesk_application::host::standalone_app::WindowSession;
use nndesk_protocol::AppWindowPauseReason as Pause;
use std::time::{Duration, Instant};

/// 单次显式激活的确认截止时间，超时后只发软提示且保持视频流存活。
pub(crate) const ACTIVATION_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

/// 显式窗口操作类型；Restore 需先恢复最小化窗口再尝试前台。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationCommand {
    Focus,
    Restore,
}

/// 一次已通过会话、代次、令牌与桌面校验的激活请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationRequest {
    pub window_id: u64,
    pub generation: u64,
    pub handle: u64,
    pub command: ActivationCommand,
}

/// 激活控制器所需的最小系统观测与动作集合，测试可完全替换。
pub(crate) struct ActivationHooks<'a> {
    pub is_foreground: Box<dyn Fn(u64) -> bool + 'a>,
    pub is_iconic: Box<dyn Fn(u64) -> bool + 'a>,
    pub show_restore: Box<dyn Fn(u64) + 'a>,
    pub set_foreground: Box<dyn Fn(u64) -> bool + 'a>,
    pub occluded: Box<dyn Fn(u64) -> bool + 'a>,
}

/// `WS_POPUP` 样式位，用于纯分类器识别浮层菜单而不依赖平台调用。
const WS_POPUP_STYLE: u32 = 0x8000_0000;
/// `WS_EX_TOOLWINDOW` 与 `WS_EX_NOACTIVATE` 组合标识瞬态浮层，排除普通模态对话框。
const WS_EX_TRANSIENT_POPUP: u32 = 0x0800_0000 | 0x0000_0080;

/// 仅将 `#32768` 菜单或带工具窗/不激活扩展样式的弹出窗视为瞬态浮层。
fn is_transient_owned_popup(class_name: &str, style: u32, ex_style: u32) -> bool {
    if class_name == "#32768" {
        return true;
    }
    style & WS_POPUP_STYLE != 0 && ex_style & WS_EX_TRANSIENT_POPUP != 0
}

/// 将激活结果落回会话目录的当前代次；最小化恢复等合法换代不得丢弃已确认效果。
pub(crate) fn current_generation(session: &WindowSession, window_id: u64) -> Option<u64> {
    session
        .catalog()
        .find(|item| item.window_id == window_id)
        .map(|item| item.generation)
}

/// 控制器向外输出的单一确认或失败结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationEffect {
    Confirmed {
        window_id: u64,
        generation: u64,
    },
    Failed {
        window_id: u64,
        generation: u64,
        reason: Pause,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingActivation {
    window_id: u64,
    generation: u64,
    handle: u64,
    restore: bool,
    started_at: Instant,
    foreground_issued: bool,
}

/// 每条连接唯一待确认激活；新显式目标直接取代旧目标且不叠加重试循环。
#[derive(Default)]
pub(crate) struct ActivationController {
    pending: Option<PendingActivation>,
}

impl ActivationController {
    /// 当前待确认目标三元组，供宿主复核会话代次和窗口令牌仍有效。
    pub(crate) fn pending(&self) -> Option<(u64, u64, u64)> {
        self.pending
            .map(|pending| (pending.window_id, pending.generation, pending.handle))
    }

    /// 会话撤权或目标失效时静默取消，不发出误导性暂停通告。
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// 仅为指定窗口取消待确认激活，关闭单窗不影响其他应用。
    pub(crate) fn cancel_window(&mut self, window_id: u64) {
        if self
            .pending
            .is_some_and(|pending| pending.window_id == window_id)
        {
            self.pending = None;
        }
    }

    /// 发起一次有界激活：已在前台立即确认；最小化恢复先 ShowWindow 再观察；否则单次 SetForegroundWindow。
    pub(crate) fn begin(
        &mut self,
        request: ActivationRequest,
        hooks: &ActivationHooks<'_>,
        now: Instant,
    ) -> Vec<ActivationEffect> {
        if let Some(pending) = self.pending {
            if pending.window_id == request.window_id
                && pending.generation == request.generation
                && pending.handle == request.handle
            {
                return Vec::new();
            }
            self.pending = None;
        }
        if (hooks.is_foreground)(request.handle) {
            return vec![ActivationEffect::Confirmed {
                window_id: request.window_id,
                generation: request.generation,
            }];
        }
        let restore = request.command == ActivationCommand::Restore;
        if restore && (hooks.is_iconic)(request.handle) {
            (hooks.show_restore)(request.handle);
            self.pending = Some(PendingActivation {
                window_id: request.window_id,
                generation: request.generation,
                handle: request.handle,
                restore,
                started_at: now,
                foreground_issued: false,
            });
            return Vec::new();
        }
        self.attempt_foreground(
            PendingActivation {
                window_id: request.window_id,
                generation: request.generation,
                handle: request.handle,
                restore,
                started_at: now,
                foreground_issued: false,
            },
            hooks,
        )
    }

    /// 尝试唯一一次前台申请；系统拒绝直接失败，不附加任何重试或输入线程附着技巧。
    fn attempt_foreground(
        &mut self,
        mut pending: PendingActivation,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        if (hooks.set_foreground)(pending.handle) {
            if (hooks.is_foreground)(pending.handle) {
                self.pending = None;
                return vec![ActivationEffect::Confirmed {
                    window_id: pending.window_id,
                    generation: pending.generation,
                }];
            }
            pending.foreground_issued = true;
            self.pending = Some(pending);
            Vec::new()
        } else {
            self.pending = None;
            vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: failure_reason(pending.handle, hooks),
            }]
        }
    }

    /// 由 WinEvent 或周期校准驱动观察结果：确认前台、等待恢复完成或到达截止时限。
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        let Some(pending) = self.pending else {
            return Vec::new();
        };
        let expired =
            now.saturating_duration_since(pending.started_at) >= ACTIVATION_CONFIRM_TIMEOUT;
        if !pending.foreground_issued {
            if (hooks.is_iconic)(pending.handle) {
                if expired {
                    self.pending = None;
                    return vec![ActivationEffect::Failed {
                        window_id: pending.window_id,
                        generation: pending.generation,
                        reason: failure_reason(pending.handle, hooks),
                    }];
                }
                return Vec::new();
            }
            return self.attempt_foreground(pending, hooks);
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        if expired {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: failure_reason(pending.handle, hooks),
            }];
        }
        Vec::new()
    }
}

/// 失败时若命中点确认被外部窗口覆盖则报告遮挡，否则报告失焦。
fn failure_reason(handle: u64, hooks: &ActivationHooks<'_>) -> Pause {
    if (hooks.occluded)(handle) {
        Pause::Occluded
    } else {
        Pause::FocusLost
    }
}

#[cfg(windows)]
mod system {
    use super::{ActivationHooks, is_transient_owned_popup};
    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::WindowsAndMessaging::{
            BringWindowToTop, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
            GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
            GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsHungAppWindow, IsIconic,
            IsWindowVisible, SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SetForegroundWindow, SetWindowPos, ShowWindowAsync, WS_EX_TOPMOST, WindowFromPoint,
        },
    };

    fn hwnd(handle: u64) -> HWND {
        handle as usize as HWND
    }

    /// 线程输入队列临时附着守卫，离开作用域或早退都必须配对解绑。
    struct ThreadInputAttach {
        current: u32,
        other: u32,
    }

    impl ThreadInputAttach {
        fn attach(current: u32, other: u32) -> Option<Self> {
            (unsafe { AttachThreadInput(current, other, 1) } != 0)
                .then_some(Self { current, other })
        }
    }

    impl Drop for ThreadInputAttach {
        fn drop(&mut self) {
            // SAFETY: 与构造时成功的 AttachThreadInput(..., 1) 严格配对。
            let _ = unsafe { AttachThreadInput(self.current, self.other, 0) };
        }
    }

    /// 目标自身或其仍可见的归属菜单浮层位于前台时，绝不抢走用户正在操作的上下文菜单。
    fn is_foreground(handle: u64) -> bool {
        let window = hwnd(handle);
        let fg = unsafe { GetForegroundWindow() };
        if fg == window {
            return true;
        }
        if fg.is_null() || unsafe { GetWindow(fg, GW_OWNER) } != window {
            return false;
        }
        if unsafe { IsWindowVisible(fg) } == 0 || unsafe { IsIconic(fg) } != 0 {
            return false;
        }
        let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
        let ex_style = unsafe { GetWindowLongW(fg, GWL_EXSTYLE) } as u32;
        let mut class = [0u16; 64];
        let len = unsafe { GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) };
        let class_name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        is_transient_owned_popup(&class_name, style, ex_style)
    }

    fn is_iconic(handle: u64) -> bool {
        unsafe { IsIconic(hwnd(handle)) != 0 }
    }

    fn show_restore(handle: u64) {
        unsafe {
            let _ = ShowWindowAsync(hwnd(handle), SW_RESTORE);
        }
    }

    /// 单次有界前台提升：直接尝试、线程输入附着、最后普通 Z 序顶/非置顶往返；不残留置顶样式。
    fn set_foreground(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let mut result = unsafe {
            let _ = BringWindowToTop(window);
            SetForegroundWindow(window)
        };
        if is_foreground(handle) {
            return true;
        }
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() && unsafe { IsHungAppWindow(fg) } == 0 {
            let current = unsafe { GetCurrentThreadId() };
            let fg_tid = unsafe { GetWindowThreadProcessId(fg, std::ptr::null_mut()) };
            if fg_tid != 0 && fg_tid != current {
                let attachment = ThreadInputAttach::attach(current, fg_tid);
                result = unsafe {
                    let _ = BringWindowToTop(window);
                    SetForegroundWindow(window)
                };
                drop(attachment);
                if is_foreground(handle) {
                    return true;
                }
            }
        }
        if !is_foreground(handle) {
            let ex_style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
            if ex_style & WS_EX_TOPMOST == 0 {
                const FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                unsafe {
                    let _ = SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
                    let _ = SetWindowPos(window, HWND_NOTOPMOST, 0, 0, 0, 0, FLAGS);
                    result = SetForegroundWindow(window);
                }
            }
        }
        is_foreground(handle) || result != 0
    }

    fn occluded(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(window, &mut rect) } == 0 {
            return false;
        }
        let center = POINT {
            x: rect.left.saturating_add((rect.right - rect.left) / 2),
            y: rect.top.saturating_add((rect.bottom - rect.top) / 2),
        };
        let hit = unsafe { WindowFromPoint(center) };
        if hit.is_null() {
            return true;
        }
        let root = unsafe { GetAncestor(hit, GA_ROOT) };
        let root = if root.is_null() { hit } else { root };
        root != window
    }

    pub(super) fn hooks<'a>() -> ActivationHooks<'a> {
        ActivationHooks {
            is_foreground: Box::new(is_foreground),
            is_iconic: Box::new(is_iconic),
            show_restore: Box::new(show_restore),
            set_foreground: Box::new(set_foreground),
            occluded: Box::new(occluded),
        }
    }
}

/// 生产系统钩子；仅 Windows 独立应用会话使用。
#[cfg(windows)]
pub(crate) fn system_hooks<'a>() -> ActivationHooks<'a> {
    system::hooks()
}

#[cfg(test)]
#[path = "../tests/suites/standalone_activation.rs"]
mod tests;
