//! macOS 原生 `NSWindow` 窗口属性控制后端：
//! - 通过 `RawWindowHandle::AppKit(ns_view)` -> `[ns_view window]` 获取精确 `NSWindow` 句柄，
//!   实现原生窗口置顶（`NSFloatingWindowLevel`）、不透明度（`setAlphaValue:`）、紧凑小窗模式（保存/恢复 `NSRect`）、
//!   主控台关窗隐藏至菜单栏（`orderOut:` / `makeKeyAndOrderFront:`）；
//! - 为「本机被控中」悬浮胶囊窗设置 `NSWindowSharingNone`（防 ScreenCaptureKit 录屏穿帮）+ 浮动置顶 + 跨工作区可见。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{
    collections::HashMap,
    ffi::{c_char, c_void},
    mem, ptr,
    sync::{Mutex, OnceLock},
};

use nndesk_domain::SessionId;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// `NSNormalWindowLevel` 与 `NSFloatingWindowLevel` 原生层级常量。
const NS_NORMAL_WINDOW_LEVEL: isize = 0;
const NS_FLOATING_WINDOW_LEVEL: isize = 3;
/// `NSWindowSharingNone`：禁止 ScreenCaptureKit 与 CGWindowList 采集该窗口画面，杜绝被控浮条镜中镜穿帮。
const NS_WINDOW_SHARING_NONE: usize = 0;
/// `NSWindowCollectionBehaviorCanJoinAllSpaces | Stationary | FullScreenAuxiliary`。
const NS_COLLECTION_BEHAVIOR_OVERLAY: usize = (1 << 0) | (1 << 4) | (1 << 8);

const MINI_WINDOW_WIDTH: f64 = 520.0;
const MINI_WINDOW_HEIGHT: f64 = 340.0;
const MINI_WINDOW_MARGIN: f64 = 24.0;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NsPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NsSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NsRect {
    origin: NsPoint,
    size: NsSize,
}

type WindowRectKey = (SessionId, Option<u16>);

static SAVED_MAC_MINI_RECTS: OnceLock<Mutex<HashMap<WindowRectKey, NsRect>>> = OnceLock::new();

fn saved_mac_mini_rects() -> &'static Mutex<HashMap<WindowRectKey, NsRect>> {
    SAVED_MAC_MINI_RECTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[link(name = "objc")]
unsafe extern "C" {
    #[link_name = "sel_registerName"]
    fn sel_register_name(name: *const c_char) -> *mut c_void;
    #[link_name = "objc_msgSend"]
    fn objc_msg_send();
    #[cfg(target_arch = "x86_64")]
    #[link_name = "objc_msgSend_stret"]
    fn objc_msg_send_stret();
}

#[link(name = "System")]
unsafe extern "C" {
    static mut _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// 投递至下一主队列 RunLoop 周期执行的 `NSWindow` 几何矩形变更任务。
///
/// 设计原因：GPUI 在点击/快捷键回调执行期间持有 `App`/`Window` 借用，若在回调内同步调用
/// `[NSWindow setFrame:display:animate:]`，AppKit 同步触发的 `windowDidResize:` 会因 GPUI 重入保护被丢弃，
/// 导致外框缩至 `520×340` 而 GPUI 视口仍停留在旧尺寸造成右侧与画布裁切。
/// 约束与取舍：仅延迟几何 `setFrame:display:animate:`，`[NSWindow setLevel:]` 绝不触发 `windowDidResize:`，
/// 必须在 `set_mini_mode` 中同步生效，避免后续紧邻的 `set_always_on_top(true)` 在下一 RunLoop 周期被旧层级覆写。
struct DeferredMacWindowFrame {
    ns_win: *mut c_void,
    rect: NsRect,
}

/// 在干净的 AppKit 主队列周期按可见性保护应用 `NSWindow` 矩形，随后始终释放配对的 `retain` 引用。
///
/// 设计原因：若窗口在异步投递到执行的间隙已被用户关闭或隐藏（`[ns_win isVisible] == 0`），
/// 跳过 `setFrame:display:animate:` 防止对已关闭窗口触发无效重排，但仍无条件执行 `release` 避免对象泄漏。
extern "C" fn apply_deferred_mac_window_frame(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` 来自 `set_mini_mode` 中 `Box::into_raw` 且 `ns_win` 已配对 `retain`。
    unsafe {
        let task = Box::from_raw(ctx.cast::<DeferredMacWindowFrame>());
        type MsgBool = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u8;
        type MsgSetFrame = unsafe extern "C" fn(*mut c_void, *mut c_void, NsRect, u8, u8);
        type MsgVoid = unsafe extern "C" fn(*mut c_void, *mut c_void);

        let send_ptr = objc_msg_send as *const ();
        let msg_bool = mem::transmute::<*const (), MsgBool>(send_ptr);
        let msg_set_frame = mem::transmute::<*const (), MsgSetFrame>(send_ptr);
        let msg_void = mem::transmute::<*const (), MsgVoid>(send_ptr);

        let sel_is_visible = sel_register_name(c"isVisible".as_ptr());
        let sel_set_frame = sel_register_name(c"setFrame:display:animate:".as_ptr());
        let sel_release = sel_register_name(c"release".as_ptr());

        if msg_bool(task.ns_win, sel_is_visible) != 0 {
            msg_set_frame(task.ns_win, sel_set_frame, task.rect, 1, 0);
        }
        msg_void(task.ns_win, sel_release);
    }
}

/// 由 `NSView*` 解析所属 `NSWindow*`。
unsafe fn ns_window_from_view(ns_view: *mut c_void) -> Option<*mut c_void> {
    if ns_view.is_null() {
        return None;
    }
    type Msg0Ptr = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    let msg = unsafe { mem::transmute::<*const (), Msg0Ptr>(objc_msg_send as *const ()) };
    let sel_window = unsafe { sel_register_name(c"window".as_ptr()) };
    let win = unsafe { msg(ns_view, sel_window) };
    if win.is_null() { None } else { Some(win) }
}

/// 由 GPUI `Window` 提取所属 `NSWindow*`。
fn resolve_ns_window_from_gpui(window: &gpui_kit::Window) -> Option<*mut c_void> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: `appkit.ns_view` 为 GPUI 窗口当前存活的 AppKit 视图指针。
    unsafe { ns_window_from_view(appkit.ns_view.as_ptr()) }
}

/// 读取 `NSWindow` 或 `NSScreen` 的矩形属性（兼容 arm64 寄存器返回与 x86_64 `objc_msgSend_stret` ABI）。
unsafe fn query_ns_rect(obj: *mut c_void, sel_name: &'static std::ffi::CStr) -> NsRect {
    let sel = unsafe { sel_register_name(sel_name.as_ptr()) };
    #[cfg(target_arch = "aarch64")]
    {
        type MsgRect = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NsRect;
        let msg = unsafe { mem::transmute::<*const (), MsgRect>(objc_msg_send as *const ()) };
        unsafe { msg(obj, sel) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        type MsgRectStret = unsafe extern "C" fn(*mut NsRect, *mut c_void, *mut c_void);
        let msg =
            unsafe { mem::transmute::<*const (), MsgRectStret>(objc_msg_send_stret as *const ()) };
        let mut out = NsRect {
            origin: NsPoint { x: 0.0, y: 0.0 },
            size: NsSize {
                width: 0.0,
                height: 0.0,
            },
        };
        unsafe { msg(&mut out, obj, sel) };
        out
    }
}

/// 设置 `NSWindow` 层级（`NSFloatingWindowLevel` / `NSNormalWindowLevel`）。
pub(crate) fn set_always_on_top(ns_view: Option<usize>, enabled: bool) -> Result<(), String> {
    let Some(view_addr) = ns_view.filter(|&v| v != 0) else {
        return Err(
            "Could not get the macOS session window handle. Please focus that session window first"
                .to_owned(),
        );
    };
    // SAFETY: `view_addr` 为会话打开时从 GPUI `Window` 采集的 AppKit `NSView*`。
    unsafe {
        let Some(ns_win) = ns_window_from_view(view_addr as *mut c_void) else {
            return Err("The current macOS session window is closed".to_owned());
        };
        type MsgSetLevel = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);
        let msg = mem::transmute::<*const (), MsgSetLevel>(objc_msg_send as *const ());
        let sel = sel_register_name(c"setLevel:".as_ptr());
        let level = if enabled {
            NS_FLOATING_WINDOW_LEVEL
        } else {
            NS_NORMAL_WINDOW_LEVEL
        };
        msg(ns_win, sel, level);
    }
    Ok(())
}

/// 设置 `NSWindow` 不透明度（`0.30..=1.0`）。
pub(crate) fn set_opacity(ns_view: Option<usize>, opacity: f32) -> Result<(), String> {
    let Some(view_addr) = ns_view.filter(|&v| v != 0) else {
        return Err(
            "Could not get the macOS session window handle. Please focus that session window first"
                .to_owned(),
        );
    };
    let clamped = f64::from(opacity.clamp(0.30, 1.0));
    // SAFETY: `view_addr` 为有效 AppKit `NSView*`，`setAlphaValue:` 接收 `CGFloat`（64 位下为 `f64`）。
    unsafe {
        let Some(ns_win) = ns_window_from_view(view_addr as *mut c_void) else {
            return Err("The current macOS session window is closed".to_owned());
        };
        type MsgSetAlpha = unsafe extern "C" fn(*mut c_void, *mut c_void, f64);
        let msg = mem::transmute::<*const (), MsgSetAlpha>(objc_msg_send as *const ());
        let sel = sel_register_name(c"setAlphaValue:".as_ptr());
        msg(ns_win, sel, clamped);
    }
    Ok(())
}

/// 在 macOS 上切换会话窗口紧凑小窗模式（520×340 贴屏幕右上角置顶，退出时还原原矩形与层级）。
///
/// 设计原因与约束：
/// - `[ns_win setLevel:]` 同步立即执行（不触发 `windowDidResize:`），保证退出小窗后紧随其后的
///   `set_always_on_top(true)` 绝不会被下一主队列周期的延迟回调覆写回普通层级；
/// - 仅将 `setFrame:display:animate:0` 投递至下一主队列周期，规避 GPUI 回调持锁期间 `windowDidResize:` 重入丢弃。
pub(crate) fn set_mini_mode(
    session_id: SessionId,
    secondary_display_id: Option<u16>,
    ns_view: Option<usize>,
    enabled: bool,
) -> Result<(), String> {
    let Some(view_addr) = ns_view.filter(|&v| v != 0) else {
        return Err(
            "Could not get the macOS session window handle. Please focus that session window first"
                .to_owned(),
        );
    };
    let key = (session_id, secondary_display_id);
    // SAFETY: 仅在主线程经 AppKit 读写窗口 `frame` 与 `level`。
    unsafe {
        let Some(ns_win) = ns_window_from_view(view_addr as *mut c_void) else {
            return Err("The current macOS session window is closed".to_owned());
        };
        type Msg0Ptr = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
        type MsgSetLevel = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);

        let send_ptr = objc_msg_send as *const ();
        let msg_ptr = mem::transmute::<*const (), Msg0Ptr>(send_ptr);
        let msg_set_level = mem::transmute::<*const (), MsgSetLevel>(send_ptr);
        let sel_screen = sel_register_name(c"screen".as_ptr());
        let sel_set_level = sel_register_name(c"setLevel:".as_ptr());
        let sel_retain = sel_register_name(c"retain".as_ptr());

        let (target_level, target_rect) = if enabled {
            let current_frame = query_ns_rect(ns_win, c"frame");
            let mut guard = saved_mac_mini_rects()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.entry(key).or_insert(current_frame);
            drop(guard);

            let screen = msg_ptr(ns_win, sel_screen);
            let rect = if !screen.is_null() {
                let visible = query_ns_rect(screen, c"visibleFrame");
                let x = (visible.origin.x + visible.size.width
                    - MINI_WINDOW_WIDTH
                    - MINI_WINDOW_MARGIN)
                    .max(visible.origin.x + 8.0);
                let y = (visible.origin.y + visible.size.height
                    - MINI_WINDOW_HEIGHT
                    - MINI_WINDOW_MARGIN)
                    .max(visible.origin.y + 8.0);
                NsRect {
                    origin: NsPoint { x, y },
                    size: NsSize {
                        width: MINI_WINDOW_WIDTH,
                        height: MINI_WINDOW_HEIGHT,
                    },
                }
            } else {
                NsRect {
                    origin: current_frame.origin,
                    size: NsSize {
                        width: MINI_WINDOW_WIDTH,
                        height: MINI_WINDOW_HEIGHT,
                    },
                }
            };
            (NS_FLOATING_WINDOW_LEVEL, Some(rect))
        } else {
            let restored = saved_mac_mini_rects()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
            (NS_NORMAL_WINDOW_LEVEL, restored)
        };

        // 窗口层级变更不会触发 `windowDidResize:` 重入，必须同步生效以保证后续置顶还原顺序严格有序。
        msg_set_level(ns_win, sel_set_level, target_level);

        // 仅将窗口矩形变更投递到下一主队列 RunLoop 周期执行，避免在 GPUI 回调持锁期间同步触发 `windowDidResize:` 被重入丢弃。
        if let Some(rect) = target_rect {
            let _ = msg_ptr(ns_win, sel_retain);
            let task = Box::into_raw(Box::new(DeferredMacWindowFrame { ns_win, rect }));
            dispatch_async_f(
                &raw mut _dispatch_main_q,
                task.cast(),
                apply_deferred_mac_window_frame,
            );
        }
    }
    Ok(())
}

/// 关闭主控台窗口时调用 `NSWindow orderOut:` 隐藏到菜单栏常驻，而非退化最小化进 Dock。
pub(crate) fn hide_console_window(window: &gpui_kit::Window) -> bool {
    let Some(ns_win) = resolve_ns_window_from_gpui(window) else {
        return false;
    };
    // SAFETY: `ns_win` 为当前存活的主控制台 `NSWindow*`。
    unsafe {
        type MsgOrder = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
        let msg = mem::transmute::<*const (), MsgOrder>(objc_msg_send as *const ());
        let sel = sel_register_name(c"orderOut:".as_ptr());
        msg(ns_win, sel, ptr::null_mut());
    }
    true
}

/// 点击状态栏/Dock 图标或单实例唤醒时恢复隐藏的主控制台窗口。
pub(crate) fn restore_console_window(window: &gpui_kit::Window) -> bool {
    let Some(ns_win) = resolve_ns_window_from_gpui(window) else {
        return false;
    };
    // SAFETY: `ns_win` 为当前存活的主控制台 `NSWindow*`。
    unsafe {
        type MsgOrder = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
        let msg = mem::transmute::<*const (), MsgOrder>(objc_msg_send as *const ());
        let sel = sel_register_name(c"makeKeyAndOrderFront:".as_ptr());
        msg(ns_win, sel, ptr::null_mut());
    }
    true
}

/// 为 macOS「本机被控中」悬浮胶囊窗启用 `NSWindowSharingNone`（防 ScreenCaptureKit 录制穿帮）+ 浮动置顶 + 跨全屏工作区可见。
pub(crate) fn configure_controlled_banner(window: &gpui_kit::Window) {
    let Some(ns_win) = resolve_ns_window_from_gpui(window) else {
        return;
    };
    // SAFETY: `ns_win` 为被控提示胶囊的 `NSWindow*`，设置共享隔离、浮动层级与跨空间集合行为。
    unsafe {
        type MsgUsize = unsafe extern "C" fn(*mut c_void, *mut c_void, usize);
        type MsgIsize = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);
        let send_ptr = objc_msg_send as *const ();
        let msg_usize = mem::transmute::<*const (), MsgUsize>(send_ptr);
        let msg_isize = mem::transmute::<*const (), MsgIsize>(send_ptr);

        let sel_sharing = sel_register_name(c"setSharingType:".as_ptr());
        let sel_level = sel_register_name(c"setLevel:".as_ptr());
        let sel_behavior = sel_register_name(c"setCollectionBehavior:".as_ptr());

        msg_usize(ns_win, sel_sharing, NS_WINDOW_SHARING_NONE);
        msg_isize(ns_win, sel_level, NS_FLOATING_WINDOW_LEVEL);
        msg_usize(ns_win, sel_behavior, NS_COLLECTION_BEHAVIOR_OVERLAY);
    }
}
