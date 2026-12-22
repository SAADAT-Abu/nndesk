//! Windows 被控悬浮胶囊的同线程 Win32 subclass 输入保护实现。
//! 负责消息解码、注入来源判定、消费者效应执行与 WM_NCDESTROY 卸载清理；
//! 纯手势状态机位于 `win_controlled_banner_input.rs`，生命周期/定位位于 `win_controlled_banner_layout.rs`。
//!
//! @author kongweiguang

use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerMouseButton, BannerOutcome, InputOrigin,
    classify_pointer_origin, fallback_outcome_for_missing_state,
};

mod win32 {
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::KeyboardAndMouse::{
                GetCapture, GetKeyState, ReleaseCapture, SetCapture, VK_LBUTTON,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GetMessageExtraInfo, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
                SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR,
                WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
                WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_NCLBUTTONDBLCLK,
                WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMBUTTONDBLCLK, WM_NCMBUTTONDOWN,
                WM_NCMBUTTONUP, WM_NCMOUSEMOVE, WM_NCRBUTTONDBLCLK, WM_NCRBUTTONDOWN,
                WM_NCRBUTTONUP, WM_NCXBUTTONDBLCLK, WM_NCXBUTTONDOWN, WM_NCXBUTTONUP,
                WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSDEADCHAR,
                WM_SYSKEYDOWN, WM_SYSKEYUP, WM_UNICHAR, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN,
                WM_XBUTTONUP,
            },
        },
    };

    use super::{
        BannerInputContext, BannerInputEvent, BannerMouseButton, BannerOutcome, InputOrigin,
        classify_pointer_origin, fallback_outcome_for_missing_state,
    };

    const SUBCLASS_ID: usize = 1;
    const MK_LBUTTON: u32 = 0x0001;

    /// 同 UI 线程安装输入保护 subclass，并在失败时返回 `false` 供调用方回滚状态表。
    pub(crate) fn install_subclass(hwnd: HWND, generation: usize) -> bool {
        // SAFETY: 调用方已核验 HWND 存活且归属当前进程，同线程安装 subclass 不持锁。
        unsafe {
            SetWindowSubclass(
                hwnd,
                Some(controlled_banner_subclass_proc),
                SUBCLASS_ID,
                generation,
            ) != 0
        }
    }

    /// 卸载本模块安装的输入保护 subclass（仅安装竞态回滚使用）。
    pub(crate) fn uninstall_subclass(hwnd: HWND) -> bool {
        // SAFETY: 调用方持有已核验窗口句柄，同线程卸载本模块固定 ID 的 subclass。
        unsafe {
            RemoveWindowSubclass(hwnd, Some(controlled_banner_subclass_proc), SUBCLASS_ID) != 0
        }
    }

    /// 解码 Win32 消息为纯输入事件；仅鼠标/键盘消息读取 extra info，模式消息严禁误读旧值。
    fn decode_message(msg: u32, wparam: WPARAM) -> Option<(BannerInputEvent, bool)> {
        let xbutton = || ((wparam >> 16) & 0xFFFF) as u16;
        let hit_test = (wparam & 0xFFFF) as u32;
        let event = match msg {
            WM_LBUTTONDOWN => BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            WM_LBUTTONDBLCLK => BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Left,
            },
            WM_RBUTTONDOWN => BannerInputEvent::ClientDown {
                button: BannerMouseButton::Right,
            },
            WM_RBUTTONDBLCLK => BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Right,
            },
            WM_MBUTTONDOWN => BannerInputEvent::ClientDown {
                button: BannerMouseButton::Middle,
            },
            WM_MBUTTONDBLCLK => BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Middle,
            },
            WM_XBUTTONDOWN => BannerInputEvent::ClientDown {
                button: BannerMouseButton::X(xbutton()),
            },
            WM_XBUTTONDBLCLK => BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::X(xbutton()),
            },
            WM_LBUTTONUP => BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            WM_RBUTTONUP => BannerInputEvent::ClientUp {
                button: BannerMouseButton::Right,
            },
            WM_MBUTTONUP => BannerInputEvent::ClientUp {
                button: BannerMouseButton::Middle,
            },
            WM_XBUTTONUP => BannerInputEvent::ClientUp {
                button: BannerMouseButton::X(xbutton()),
            },
            WM_MOUSEMOVE => BannerInputEvent::ClientMove,
            WM_MOUSEACTIVATE => BannerInputEvent::MouseActivate,
            WM_MOUSEWHEEL => BannerInputEvent::ClientWheelVertical,
            WM_MOUSEHWHEEL => BannerInputEvent::ClientWheelHorizontal,
            WM_NCLBUTTONDOWN => BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test,
            },
            WM_NCLBUTTONDBLCLK => BannerInputEvent::NonClientDoubleClick {
                button: BannerMouseButton::Left,
                hit_test,
            },
            WM_NCRBUTTONDOWN => BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Right,
                hit_test,
            },
            WM_NCRBUTTONDBLCLK => BannerInputEvent::NonClientDoubleClick {
                button: BannerMouseButton::Right,
                hit_test,
            },
            WM_NCMBUTTONDOWN => BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Middle,
                hit_test,
            },
            WM_NCMBUTTONDBLCLK => BannerInputEvent::NonClientDoubleClick {
                button: BannerMouseButton::Middle,
                hit_test,
            },
            WM_NCXBUTTONDOWN => BannerInputEvent::NonClientDown {
                button: BannerMouseButton::X(xbutton()),
                hit_test,
            },
            WM_NCXBUTTONDBLCLK => BannerInputEvent::NonClientDoubleClick {
                button: BannerMouseButton::X(xbutton()),
                hit_test,
            },
            WM_NCLBUTTONUP => BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Left,
            },
            WM_NCRBUTTONUP => BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Right,
            },
            WM_NCMBUTTONUP => BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Middle,
            },
            WM_NCXBUTTONUP => BannerInputEvent::NonClientUp {
                button: BannerMouseButton::X(xbutton()),
            },
            WM_NCMOUSEMOVE => BannerInputEvent::NonClientMove,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR
            | WM_DEADCHAR | WM_SYSDEADCHAR | WM_UNICHAR => BannerInputEvent::Keyboard,
            WM_CANCELMODE => BannerInputEvent::CancelMode,
            WM_CAPTURECHANGED => BannerInputEvent::CaptureChanged,
            WM_ACTIVATE => BannerInputEvent::Activate {
                active: (wparam & 0xFFFF) as u32 != WA_INACTIVE,
            },
            WM_KILLFOCUS => BannerInputEvent::KillFocus,
            _ => return None,
        };
        let needs_extra_info = !matches!(
            event,
            BannerInputEvent::CancelMode
                | BannerInputEvent::CaptureChanged
                | BannerInputEvent::Activate { .. }
                | BannerInputEvent::KillFocus
        );
        Some((event, needs_extra_info))
    }

    /// 从带符号低/高字提取消息坐标（兼容负多屏坐标）。
    fn signed_coord(value: isize) -> (i32, i32) {
        let low = (value & 0xFFFF) as u16 as i16 as i32;
        let high = ((value >> 16) & 0xFFFF) as u16 as i16 as i32;
        (low, high)
    }

    /// 为拖动开始/移动构造物理屏幕坐标与按钮/捕获状态上下文。
    fn message_context(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> BannerInputContext {
        let (x, y) = signed_coord(lparam);
        let is_nonclient = matches!(msg, WM_NCMOUSEMOVE | WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK);
        let cursor_screen = if is_nonclient {
            (x, y)
        } else {
            let mut point = POINT { x, y };
            // SAFETY: hwnd 有效且 point 为栈上局部坐标，只读换算到屏幕坐标。
            unsafe {
                let _ = ClientToScreen(hwnd, &mut point);
            }
            (point.x, point.y)
        };
        let window_origin = if matches!(msg, WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK) {
            let mut rect: RECT = unsafe { std::mem::zeroed() };
            // SAFETY: hwnd 有效，读取外框左上角计算抓取偏移。
            unsafe {
                if GetWindowRect(hwnd, &mut rect) != 0 {
                    (rect.left, rect.top)
                } else {
                    (0, 0)
                }
            }
        } else {
            (0, 0)
        };
        let left_button_down = match msg {
            WM_MOUSEMOVE => (wparam & (MK_LBUTTON as usize)) != 0,
            WM_NCMOUSEMOVE => {
                // GetKeyState follows the queue state of the received message, including background windows.
                unsafe { GetKeyState(VK_LBUTTON as i32) < 0 }
            }
            _ => false,
        };
        // SAFETY: hwnd 是当前正在处理 subclass 消息的有效窗口。
        let has_capture = unsafe { GetCapture() == hwnd };
        BannerInputContext {
            cursor_screen,
            window_origin,
            left_button_down,
            has_capture,
        }
    }

    /// 判断事件是否需要几何上下文（仅本地拖动起点与移动需要）。
    fn needs_geometry(event: BannerInputEvent) -> bool {
        matches!(
            event,
            BannerInputEvent::NonClientDown { .. }
                | BannerInputEvent::NonClientDoubleClick { .. }
                | BannerInputEvent::ClientMove
                | BannerInputEvent::NonClientMove
        )
    }

    /// 在释放状态锁后执行状态机输出的 Win32 副作用，避免重入消息死锁。
    fn apply_side_effects(hwnd: HWND, generation: usize, outcome: BannerOutcome) {
        // SAFETY: hwnd 为当前被 subclass 的存活窗口，且此处不持有任何状态锁。
        unsafe {
            if outcome.set_capture {
                SetCapture(hwnd);
                if GetCapture() != hwnd {
                    // 捕获失败时只清理仍属于该 subclass 代次的拖动状态。
                    super::super::layout::lock_states().clear_drag(hwnd as isize, generation);
                }
            }
            if let Some((x, y)) = outcome.move_window_to {
                let _ = SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if outcome.release_capture && GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
        }
    }

    /// 同线程 Win32 subclass 主入口：拦截注入输入、管理本地手势/拖动，并在 `WM_NCDESTROY` 安全卸载与清理。
    unsafe extern "system" fn controlled_banner_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        subclass_id: usize,
        ref_data: usize,
    ) -> LRESULT {
        if subclass_id != SUBCLASS_ID {
            // SAFETY: 转发给下层 subclass/WndProc，期间不持有状态锁。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        if msg == WM_NCDESTROY {
            let removed =
                super::super::layout::lock_states().remove_window(hwnd as isize, ref_data);
            if removed {
                // SAFETY: 先卸载本层 subclass，再转发销毁消息完成窗口清理。
                unsafe {
                    RemoveWindowSubclass(hwnd, Some(controlled_banner_subclass_proc), SUBCLASS_ID);
                }
            }
            // SAFETY: 未持有状态锁时转发 WM_NCDESTROY。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        let Some((event, needs_extra_info)) = decode_message(msg, wparam) else {
            // SAFETY: 非本模块关心的消息直接透传给 GPUI/系统。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        };
        let origin = if needs_extra_info {
            // SAFETY: GetMessageExtraInfo 只读当前线程消息附加信息。
            classify_pointer_origin((unsafe { GetMessageExtraInfo() }) as usize)
        } else {
            InputOrigin::Untagged
        };
        let ctx = if origin == InputOrigin::Untagged && needs_geometry(event) {
            message_context(hwnd, msg, wparam, lparam)
        } else {
            BannerInputContext::default()
        };
        let outcome = super::super::layout::lock_states().process_message(
            hwnd as isize,
            ref_data,
            origin,
            event,
            ctx,
        );
        let Some(outcome) = outcome else {
            // 缺失状态也优先保证 MouseActivate 不激活；其他注入事件仍按 XButton 契约 fail-closed。
            if let Some(return_value) = fallback_outcome_for_missing_state(origin, event) {
                return return_value;
            }
            // SAFETY: 无匹配配置状态时，仅普通本地消息透传给下层窗口过程。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        };
        apply_side_effects(hwnd, ref_data, outcome);
        if outcome.consume {
            return outcome.return_value;
        }
        // SAFETY: 未持有状态锁时转发消息，允许 GPUI 同步派发点击回调消费一次性授权。
        let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        if outcome.clear_up_dispatch_state_after_forward {
            super::super::layout::lock_states().finish_forwarded_mouse_up(hwnd as isize, ref_data);
        }
        result
    }
}

#[cfg(windows)]
pub(crate) use win32::{install_subclass, uninstall_subclass};
