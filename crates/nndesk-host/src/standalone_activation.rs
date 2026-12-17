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
        let pending = PendingActivation {
            window_id: request.window_id,
            generation: request.generation,
            handle: request.handle,
            started_at: now,
            foreground_issued: false,
        };
        if restore && (hooks.is_iconic)(request.handle) {
            (hooks.show_restore)(request.handle);
            self.pending = Some(pending);
            return Vec::new();
        }
        self.attempt_foreground(pending, hooks)
    }

    /// 尝试唯一一次前台申请；系统拒绝直接失败，不附加任何重试循环。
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

/// 失败时若多采样点确认被外部窗口覆盖则报告遮挡，否则报告失焦。
fn failure_reason(handle: u64, hooks: &ActivationHooks<'_>) -> Pause {
    if (hooks.occluded)(handle) {
        Pause::Occluded
    } else {
        Pause::FocusLost
    }
}

/// 线程输入队列临时附着守卫，仅在实际附着成功时创建并在离开作用域时配对解绑。
struct ThreadInputAttach {
    current: u32,
    other: u32,
    detach: Option<Box<dyn FnOnce(u32, u32)>>,
}

impl ThreadInputAttach {
    /// 以惰性 `then` 构造守卫；附着失败时不会创建守卫，因此永不触发未配对解绑。
    fn attach_with(
        current: u32,
        other: u32,
        attach: impl FnOnce(u32, u32) -> bool,
        detach: impl FnOnce(u32, u32) + 'static,
    ) -> Option<Self> {
        attach(current, other).then(|| Self {
            current,
            other,
            detach: Some(Box::new(detach)),
        })
    }
}

impl Drop for ThreadInputAttach {
    /// 守卫析构必须释放其独占持有的线程附着关系。
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach(self.current, self.other);
        }
    }
}

/// 普通 Z 序顶/非置顶往返所需的可替换平台操作，测试用假后端验证提升、降级与回滚。
trait ZOrderBackend {
    /// 对目标执行同步或异步置顶/降级并返回系统调用结果。
    fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool;
    /// 查询目标当前是否仍带 `WS_EX_TOPMOST`，用于核对降级是否真正生效。
    fn is_topmost(&self, handle: u64) -> bool;
}

/// 普通 Z 序往返结果；已置顶目标不参与提升，回滚失败必须显式返回失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZOrderOutcome {
    SkippedAlreadyTopmost,
    Restored,
    Failed,
}

/// 已提升目标的 RAII 回滚守卫，正常恢复后解除武装，异常提前离开仍尝试撤销置顶。
struct TopmostRollback<'a, B: ZOrderBackend> {
    handle: u64,
    backend: &'a mut B,
    armed: bool,
}

impl<B: ZOrderBackend> TopmostRollback<'_, B> {
    /// 检查立即降级结果并核对 `WS_EX_TOPMOST`，失败时仅重试一次异步降级。
    fn restore(&mut self) -> bool {
        if !self.armed {
            return true;
        }
        if restore_non_topmost(self.handle, self.backend) {
            self.armed = false;
            return true;
        }
        false
    }
}

impl<B: ZOrderBackend> Drop for TopmostRollback<'_, B> {
    /// 未解除武装的守卫在退出时再执行一次有界回收，避免把残留置顶状态静默留给用户。
    fn drop(&mut self) {
        if self.armed && !restore_non_topmost(self.handle, self.backend) {
            tracing::error!(
                handle = self.handle,
                "窗口 Z 序回滚失败，目标仍残留置顶状态"
            );
        }
    }
}

/// 撤销普通置顶：先同步降级并检查结果与样式，失败后只用一次异步降级再核对。
fn restore_non_topmost<B: ZOrderBackend>(handle: u64, backend: &mut B) -> bool {
    let immediate = backend.set_topmost(handle, false, false);
    if immediate && !backend.is_topmost(handle) {
        return true;
    }
    let retry = backend.set_topmost(handle, false, true);
    retry && !backend.is_topmost(handle)
}

/// 仅对非置顶目标执行 `HWND_TOPMOST → HWND_NOTOPMOST` 往返，并核对每一阶段系统结果。
fn z_order_round_trip<B: ZOrderBackend>(handle: u64, backend: &mut B) -> ZOrderOutcome {
    if backend.is_topmost(handle) {
        return ZOrderOutcome::SkippedAlreadyTopmost;
    }
    if !backend.set_topmost(handle, true, false) {
        if backend.is_topmost(handle) {
            let mut guard = TopmostRollback {
                handle,
                backend,
                armed: true,
            };
            if !guard.restore() {
                tracing::error!(handle, "窗口提升失败后回滚置顶状态失败");
            }
        }
        return ZOrderOutcome::Failed;
    }
    let mut guard = TopmostRollback {
        handle,
        backend,
        armed: true,
    };
    if guard.restore() {
        ZOrderOutcome::Restored
    } else {
        ZOrderOutcome::Failed
    }
}

/// 屏幕物理像素矩形，专门服务遮挡采样的安全交集运算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SampleRect {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// 将窗口 DWM 外框与虚拟桌面求交，极端坐标用宽整数避免溢出翻转。
fn intersect_sample_rect(window: SampleRect, desktop: SampleRect) -> Option<SampleRect> {
    let left = i64::from(window.left).max(i64::from(desktop.left));
    let top = i64::from(window.top).max(i64::from(desktop.top));
    let right = (i64::from(window.left) + i64::from(window.width))
        .min(i64::from(desktop.left) + i64::from(desktop.width));
    let bottom = (i64::from(window.top) + i64::from(window.height))
        .min(i64::from(desktop.top) + i64::from(desktop.height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(SampleRect {
        left: left as i32,
        top: top as i32,
        width: (right - left) as i32,
        height: (bottom - top) as i32,
    })
}

/// 生成中心与四个内缩象限中心点，用多点命中降低单点被临时浮层误判的概率。
fn occlusion_sample_points(rect: SampleRect) -> [(i32, i32); 5] {
    let x0 = i64::from(rect.left) + i64::from(rect.width) / 4;
    let x1 = i64::from(rect.left) + (i64::from(rect.width) * 3) / 4;
    let y0 = i64::from(rect.top) + i64::from(rect.height) / 4;
    let y1 = i64::from(rect.top) + (i64::from(rect.height) * 3) / 4;
    let cx = i64::from(rect.left) + i64::from(rect.width) / 2;
    let cy = i64::from(rect.top) + i64::from(rect.height) / 2;
    [
        (cx as i32, cy as i32),
        (x0 as i32, y0 as i32),
        (x1 as i32, y0 as i32),
        (x0 as i32, y1 as i32),
        (x1 as i32, y1 as i32),
    ]
}

/// 单点遮挡分类：目标自身/归属瞬态浮层不构成遮挡，其它窗口为外部覆盖，缺失命中按歧义处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcclusionHit {
    TargetOrOwned,
    Foreign,
    Ambiguous,
}

/// 只有全部有效采样点均被外部窗口覆盖才判定遮挡；部分可见、无交叠或查询歧义回退失焦。
fn is_occluded_from_hits(hits: &[OcclusionHit]) -> bool {
    !hits.is_empty() && hits.iter().all(|hit| *hit == OcclusionHit::Foreign)
}

#[cfg(windows)]
mod system {
    use super::{
        ActivationHooks, OcclusionHit, SampleRect, ThreadInputAttach, ZOrderBackend, ZOrderOutcome,
        intersect_sample_rect, is_occluded_from_hits, occlusion_sample_points, z_order_round_trip,
    };
    use nndesk_application::{ForegroundFacts, is_owned_effective_foreground, is_transient_popup};
    use std::{ffi::c_void, mem::size_of};
    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::WindowsAndMessaging::{
            BringWindowToTop, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
            GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW,
            GetWindowRect, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsHungAppWindow,
            IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindowAsync, WS_EX_TOPMOST,
            WindowFromPoint,
        },
    };

    /// 扩展 DWM 窗口外框属性编号，避免依赖额外 feature 或手写 ABI 结构。
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        // 读取 DWM 扩展外框，失败时退回普通窗口矩形。
        fn DwmGetWindowAttribute(hwnd: HWND, attribute: u32, value: *mut c_void, len: u32) -> i32;
    }

    /// 将已验证的原生句柄转换为 windows-sys 句柄，仅在系统钩子内部使用。
    fn hwnd(handle: u64) -> HWND {
        handle as usize as HWND
    }

    /// 原始前台观测快照，持有窗口类别字符串以构造不分配共享判定输入。
    struct RawForeground {
        owner: Option<u64>,
        pid: u32,
        visible: bool,
        minimized: bool,
        class_name: String,
        popup_style: bool,
        tool_or_no_activate: bool,
    }

    /// 读取当前前台窗口的原始归属与样式事实，供共享前台策略统一判定。
    fn foreground_facts(fg: HWND) -> Option<RawForeground> {
        if fg.is_null() {
            return None;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(fg, &mut pid);
        }
        let owner = unsafe { GetWindow(fg, GW_OWNER) };
        let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
        let extended = unsafe { GetWindowLongW(fg, GWL_EXSTYLE) } as u32;
        let mut class = [0u16; 256];
        let len = unsafe { GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) };
        let class_name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        Some(RawForeground {
            owner: (!owner.is_null()).then_some(owner as usize as u64),
            pid,
            visible: unsafe { IsWindowVisible(fg) } != 0,
            minimized: unsafe { IsIconic(fg) } != 0,
            class_name,
            popup_style: style & 0x8000_0000 != 0,
            tool_or_no_activate: extended & (0x0800_0000 | 0x0000_0080) != 0,
        })
    }

    /// 目标自身或其同进程可见未最小化的归属瞬态菜单浮层位于前台时，绝不抢走菜单焦点。
    fn is_foreground(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let fg = unsafe { GetForegroundWindow() };
        let Some(raw) = foreground_facts(fg) else {
            return false;
        };
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut target_pid);
        }
        let facts = ForegroundFacts {
            handle: fg as usize as u64,
            owner: raw.owner,
            pid: raw.pid,
            visible: raw.visible,
            minimized: raw.minimized,
            class_name: &raw.class_name,
            popup_style: raw.popup_style,
            tool_or_no_activate: raw.tool_or_no_activate,
        };
        is_owned_effective_foreground(handle, target_pid, &facts)
    }

    /// 查询目标是否处于最小化状态，用于 Restore 的前置观察。
    fn is_iconic(handle: u64) -> bool {
        unsafe { IsIconic(hwnd(handle)) != 0 }
    }

    /// 只异步发出一次最小化恢复，不等待窗口消息循环或阻塞会话泵。
    fn show_restore(handle: u64) {
        unsafe {
            let _ = ShowWindowAsync(hwnd(handle), SW_RESTORE);
        }
    }

    /// 将 `WS_POPUP` 与工具/不激活样式转换为共享瞬态浮层判据所需的布尔位。
    fn transient_popup_style(style: u32, extended: u32) -> (bool, bool) {
        (
            style & 0x8000_0000 != 0,
            extended & (0x0800_0000 | 0x0000_0080) != 0,
        )
    }

    /// 判断命中窗口是否为目标的归属瞬态菜单浮层，供多点遮挡采样将其视为非遮挡。
    fn is_owned_transient_popup(window: HWND, target_pid: u32, candidate: HWND) -> bool {
        if candidate.is_null() || target_pid == 0 {
            return false;
        }
        let owner = unsafe { GetWindow(candidate, GW_OWNER) };
        if owner != window {
            return false;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(candidate, &mut pid);
        }
        if pid != target_pid
            || unsafe { IsWindowVisible(candidate) } == 0
            || unsafe { IsIconic(candidate) } != 0
        {
            return false;
        }
        let style = unsafe { GetWindowLongW(candidate, GWL_STYLE) } as u32;
        let extended = unsafe { GetWindowLongW(candidate, GWL_EXSTYLE) } as u32;
        let mut class = [0u16; 256];
        let len = unsafe { GetClassNameW(candidate, class.as_mut_ptr(), class.len() as i32) };
        let class_name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        let (popup_style, tool_or_no_activate) = transient_popup_style(style, extended);
        is_transient_popup(&class_name, popup_style, tool_or_no_activate)
    }

    /// Windows 实际的 Z 序操作后端，统一检查 `SetWindowPos` 返回值与 `WS_EX_TOPMOST` 样式。
    struct WindowsZOrder;

    impl ZOrderBackend for WindowsZOrder {
        /// 对目标执行置顶或取消置顶，并返回系统调用是否成功。
        fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool {
            const FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let flags = if async_window_pos {
                FLAGS | SWP_ASYNCWINDOWPOS
            } else {
                FLAGS
            };
            let after = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            unsafe { SetWindowPos(hwnd(handle), after, 0, 0, 0, 0, flags) != 0 }
        }

        /// 查询当前扩展样式是否确实置顶，供降级回滚核对而非仅信任系统返回值。
        fn is_topmost(&self, handle: u64) -> bool {
            let extended = unsafe { GetWindowLongW(hwnd(handle), GWL_EXSTYLE) } as u32;
            extended & WS_EX_TOPMOST != 0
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
                let attachment = ThreadInputAttach::attach_with(
                    current,
                    fg_tid,
                    |current, other| unsafe { AttachThreadInput(current, other, 1) } != 0,
                    |current, other| {
                        let _ = unsafe { AttachThreadInput(current, other, 0) };
                    },
                );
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
            let mut backend = WindowsZOrder;
            match z_order_round_trip(handle, &mut backend) {
                ZOrderOutcome::Failed => return false,
                ZOrderOutcome::Restored => {
                    result = unsafe { SetForegroundWindow(window) };
                }
                ZOrderOutcome::SkippedAlreadyTopmost => {}
            }
        }
        is_foreground(handle) || result != 0
    }

    /// 使用 DWM 外框与虚拟桌面交集采样中心及四个内缩象限，归属瞬态浮层不算遮挡。
    fn occluded(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let mut area = RECT::default();
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut area).cast(),
                size_of::<RECT>() as u32,
            )
        } >= 0;
        if !dwm_ok && unsafe { GetWindowRect(window, &mut area) } == 0 {
            return false;
        }
        let Some(width) = area.right.checked_sub(area.left) else {
            return false;
        };
        let Some(height) = area.bottom.checked_sub(area.top) else {
            return false;
        };
        if width <= 0 || height <= 0 {
            return false;
        }
        let window_rect = SampleRect {
            left: area.left,
            top: area.top,
            width,
            height,
        };
        let desktop = SampleRect {
            left: unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
            top: unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
            width: unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) },
            height: unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) },
        };
        let Some(clipped) = intersect_sample_rect(window_rect, desktop) else {
            return false;
        };
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut target_pid);
        }
        let hits: Vec<_> = occlusion_sample_points(clipped)
            .into_iter()
            .map(|(x, y)| {
                let hit = unsafe { WindowFromPoint(POINT { x, y }) };
                if hit.is_null() {
                    return OcclusionHit::Ambiguous;
                }
                let root = unsafe { GetAncestor(hit, GA_ROOT) };
                let root = if root.is_null() { hit } else { root };
                if root == window || is_owned_transient_popup(window, target_pid, root) {
                    OcclusionHit::TargetOrOwned
                } else {
                    OcclusionHit::Foreign
                }
            })
            .collect();
        is_occluded_from_hits(&hits)
    }

    /// 组装生产系统回调用以驱动同一套有界激活控制器。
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
