//! 会话窗口主线程识别、跨平台本地系统光标引用计数可见性同步与控制回执类型映射（`session_bridge` 子模块）。
//!
//! 原生光标隐藏采用「确认制」：每次 Hide/Show 调用必须检查操作系统返回值，
//! 将确认结果回写供 UI 层门禁使用——已知隐藏失败时绝不绘制自定义叠加光标，彻底杜绝双光标。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
};

/// Windows/macOS 专用的有符号原子计数（显示计数 delta / 隐藏深度），
/// 仅在这两个平台编译，避免 Linux CI 出现未使用导入告警。
#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::AtomicI32;

use nndesk_application::{ControlMessage, SystemControlKind, ports::system::ClipboardPayload};
use nndesk_ui::PortForwardRuleView;
use uuid::Uuid;

use super::DesktopSessionBridge;

/// Windows `ShowCursor` 隐藏循环上限，防止极端驱动状态导致无限循环。
#[cfg(windows)]
const MAX_SHOW_CURSOR_ITERS: u32 = 64;

/// Windows `ShowCursor` 隐藏/恢复的精确算术状态机（纯函数，生产与测试共用）。
///
/// 通过注入 `show_cursor: impl FnMut(bool) -> i32` 将算法与 Win32 API 解耦：
/// 生产环境传入真实 `ShowCursor`，单元测试传入模拟计数器，两者执行完全相同的代码路径。
///
/// - 隐藏（`visible = false`）：循环 `show_cursor(false)` 直到返回值 `< 0`，
///   累计每一次真实执行的递减次数；达到 `max_iters` 上限仍未隐藏时回滚本次递减并返回失败。
/// - 恢复（`visible = true`）：若 `owned_decrements <= 0` 则**不调用** `show_cursor` 直接返回成功；
///   否则精确执行 `owned_decrements` 次 `show_cursor(true)`，以**最后一次**调用的返回值判定是否可见，
///   绝不再额外调用一次 `ShowCursor(TRUE)` 造成计数漂移。
///
/// 返回 `(本次执行的递减/递增次数, 是否确认成功)`。
pub fn run_show_cursor_visibility_op(
    visible: bool,
    owned_decrements: i32,
    max_iters: u32,
    mut show_cursor: impl FnMut(bool) -> i32,
) -> (i32, bool) {
    if visible {
        // 恢复：owned <= 0 时不做任何 OS 调用，避免无意义的 +1 漂移。
        if owned_decrements <= 0 {
            return (0, true);
        }
        let mut last_count = 0;
        for _ in 0..owned_decrements {
            last_count = show_cursor(true);
        }
        // 以最后一次递增后的计数判定可见性，不再额外调用 ShowCursor(TRUE)。
        (owned_decrements, last_count >= 0)
    } else {
        // 隐藏：循环递减直到计数 < 0，累计每一次真实执行的递减。
        let mut decrements: i32 = 0;
        for _ in 0..max_iters {
            let count = show_cursor(false);
            decrements += 1;
            if count < 0 {
                return (decrements, true);
            }
        }
        // 达到上限仍未隐藏：回滚本次已执行的递减，避免计数泄漏。
        for _ in 0..decrements {
            let _ = show_cursor(true);
        }
        (0, false)
    }
}

/// macOS `CGDisplayHideCursor`/`CGDisplayShowCursor` 深度状态机（纯函数，生产与测试共用）。
///
/// 维护单一权威的 `hide_depth`（未完成的成功 hide 次数），通过注入的
/// `hide_fn`/`show_fn`（返回 `CGError`，0 表示成功）驱动：
///
/// - 隐藏：仅当 `hide_fn()` 返回 0 时 `hide_depth += 1` 并返回 `(new_depth, true)`；
///   失败时不修改深度、返回 `(current_depth, false)` 供桥接回滚所有权声明。
/// - 恢复：循环 `while hide_depth > 0` 调用 `show_fn()`；仅当返回 0 时 `hide_depth -= 1`；
///   任一调用失败立即停止，保留剩余深度并返回 `(remaining_depth, false)`，
///   桥接据此知道释放仍挂起、GUI 线程后续重试会精确清偿剩余深度；
///   深度归零时返回 `(0, true)`。
///
/// 返回 `(操作后剩余 hide_depth, 是否完全完成请求)`。
pub fn run_macos_cursor_depth_op(
    visible: bool,
    current_depth: i32,
    mut hide_fn: impl FnMut() -> i32,
    mut show_fn: impl FnMut() -> i32,
) -> (i32, bool) {
    if visible {
        let mut depth = current_depth.max(0);
        while depth > 0 {
            if show_fn() != 0 {
                // 释放失败：保留剩余深度，返回 false 供桥接知晓释放仍挂起。
                return (depth, false);
            }
            depth -= 1;
        }
        (0, true)
    } else if hide_fn() == 0 {
        (current_depth.max(0) + 1, true)
    } else {
        (current_depth.max(0), false)
    }
}

/// 进程级当前要求隐藏本地系统光标的会话持有者计数：多会话并行时仅在 `0 <-> 1` 边缘切换系统光标。
pub(super) static HIDDEN_CURSOR_OWNERS: AtomicUsize = AtomicUsize::new(0);

/// 记录当前进程已向操作系统实际下发的系统光标隐藏态。
static OS_CURSOR_HIDDEN_APPLIED: AtomicBool = AtomicBool::new(false);

/// 记录最近一次原生光标隐藏是否已确认失败；UI 层读取此标志门禁自定义叠加绘制。
static OS_CURSOR_HIDE_FAILED: AtomicBool = AtomicBool::new(false);

/// Windows 下 nnDesk 自己通过 `ShowCursor(FALSE)` 累计执行的递减次数（正整数）。
/// 例如光标初始计数 `+2`：隐藏需执行 3 次 `ShowCursor(0)` 才到 `-1`，
/// 此处记录 `3`；恢复时精确执行 3 次 `ShowCursor(1)` 回到 `+2`，绝不暴力归零。
#[cfg(windows)]
static WIN_OWNED_HIDE_DELTA: AtomicI32 = AtomicI32::new(0);

/// macOS 下 `CGDisplayHideCursor` 成功执行且尚未配对 show 的次数（单一权威深度计数）。
#[cfg(target_os = "macos")]
static MAC_HIDE_DEPTH: AtomicI32 = AtomicI32::new(0);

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

/// 返回最近一次原生光标隐藏是否已确认失败。
pub fn native_hide_failed() -> bool {
    OS_CURSOR_HIDE_FAILED.load(Ordering::Acquire)
}

/// P2-01：GUI 线程执行 `sync_system_cursor_visibility` 后回写的最新原生可见性结果。
///
/// 由于 `WindowCommand::SyncSystemCursorVisibility` 是无载荷单元变体（定义于
/// `runtime_types.rs`，不在本 worker 文件所有权范围内），这里用进程级结果槽承载
/// GUI 线程的真实执行结果，供桥接层的重试任务与 `set_local_cursor_hidden` 查询：
/// - `(should_hide, succeeded, sequence)`：最近一次 GUI 同步的目标状态、真实结果与单调序号。
/// - 桥接层通过比对 `sequence` 判断是否有「新于自己上次派发」的 GUI 完成回报到达。
pub static LAST_NATIVE_CURSOR_VISIBILITY_RESULT: Mutex<Option<(bool, bool, u64)>> =
    Mutex::new(None);

/// P2-01：GUI 线程处理器在执行 `sync_system_cursor_visibility` 后调用，回报真实结果。
///
/// `sequence` 由调用方（GUI 线程）单调递增，桥接层据此识别「本次派发对应的完成回报」。
pub fn record_native_cursor_visibility_result(should_hide: bool, succeeded: bool, sequence: u64) {
    *LAST_NATIVE_CURSOR_VISIBILITY_RESULT
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some((should_hide, succeeded, sequence));
}

/// P2-01：读取最近一次 GUI 线程回报的原生可见性结果。
pub fn last_native_cursor_visibility_result() -> Option<(bool, bool, u64)> {
    *LAST_NATIVE_CURSOR_VISIBILITY_RESULT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// P2-01：进程级 GUI 同步序号生成器，每次派发 `SyncSystemCursorVisibility` 时递增。
pub static NATIVE_CURSOR_VISIBILITY_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// P2-01：分配下一个 GUI 同步序号。
pub fn next_native_cursor_visibility_sequence() -> u64 {
    NATIVE_CURSOR_VISIBILITY_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1
}

/// 返回当前平台是否支持可靠的原生光标隐藏。
///
/// Linux 下仅 X11 会话支持（通过 XFixes 隐藏指针），Wayland 无全局隐藏 API 诚实返回 `false`。
pub fn native_hide_supported() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// 在 GPUI 主线程依据进程级 `HIDDEN_CURSOR_OWNERS` 幂等对齐本地系统光标可见性。
///
/// 返回操作系统是否确认接受本次可见性请求；失败时置位 `OS_CURSOR_HIDE_FAILED`。
///
/// 关键约束：`OS_CURSOR_HIDDEN_APPLIED` 仅在 native hide/show **成功后**才提交，
/// 绝不在调用前预写，避免失败时留下「已应用」的幻影状态。
///
/// P2-01：每次执行（含幂等 fast-path）均分配新的单调序号，并将真实结果
/// `(should_hide, succeeded, sequence)` 写入 `LAST_NATIVE_CURSOR_VISIBILITY_RESULT`，
/// 使同步 GUI 调用与异步 `WindowCommand::SyncSystemCursorVisibility` 均被序号精确记录。
pub fn sync_system_cursor_visibility() -> bool {
    let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
    let prev_applied = OS_CURSOR_HIDDEN_APPLIED.load(Ordering::Acquire);
    let succeeded = if prev_applied == should_hide {
        !should_hide || !native_hide_failed()
    } else {
        let confirmed = set_system_cursor_visible(!should_hide);
        if confirmed {
            // 仅在 OS 确认后才提交已应用状态。
            OS_CURSOR_HIDDEN_APPLIED.store(should_hide, Ordering::Release);
        }
        OS_CURSOR_HIDE_FAILED.store(should_hide && !confirmed, Ordering::Release);
        confirmed
    };
    let sequence = next_native_cursor_visibility_sequence();
    record_native_cursor_visibility_result(should_hide, succeeded, sequence);
    succeeded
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

/// 切换本地系统光标可见性并返回操作系统确认结果。
///
/// - **Windows**：隐藏时循环 `ShowCursor(0)` 并精确计数每一次递减，恢复时按相同次数执行
///   `ShowCursor(1)`，实现精确算术还原（初始 `+2` → 隐藏 3 次到 `-1` → 恢复 3 次回 `+2`）。
/// - **macOS**：仅在 `CGDisplayHideCursor(0) == 0` 时递增深度，仅在 `CGDisplayShowCursor(0) == 0`
///   时递减；释放失败的 show 次数滞留为待恢复，所有权计数与 OS 状态始终如实。
/// - **Linux X11**：通过持有的常驻 X11 连接调用 XFixes 隐藏/显示指针；
///   Wayland 无全局隐藏 API 时诚实返回 `false`。
fn set_system_cursor_visible(visible: bool) -> bool {
    #[cfg(windows)]
    {
        win32_set_cursor_visible(visible)
    }
    #[cfg(target_os = "macos")]
    {
        macos_set_cursor_visible(visible)
    }
    #[cfg(target_os = "linux")]
    {
        // Wayland 无全局隐藏 API，诚实返回 false。
        if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_none() {
            return false;
        }
        x11_set_cursor_visible(visible)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = visible;
        false
    }
}

/// Windows 下按精确算术隐藏/恢复系统光标。
///
/// 委托给 `run_show_cursor_visibility_op` 纯状态机，生产环境注入真实 `ShowCursor`，
/// 与单元测试执行完全相同的算法路径，彻底消除恢复时多余 `ShowCursor(TRUE)` 的计数漂移。
#[cfg(windows)]
fn win32_set_cursor_visible(visible: bool) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowCursor(b_show: i32) -> i32;
    }
    // SAFETY: `ShowCursor` 为线程安全的用户态 API，返回值即调用后的显示计数。
    let show_cursor = |b_show: bool| unsafe { ShowCursor(i32::from(b_show)) };
    if visible {
        // 原子交换出本进程累计的递减次数，精确执行相同次数的递增。
        let owned = WIN_OWNED_HIDE_DELTA.swap(0, Ordering::AcqRel);
        let (_, confirmed) =
            run_show_cursor_visibility_op(true, owned, MAX_SHOW_CURSOR_ITERS, show_cursor);
        confirmed
    } else {
        let (decrements, confirmed) =
            run_show_cursor_visibility_op(false, 0, MAX_SHOW_CURSOR_ITERS, show_cursor);
        if confirmed {
            WIN_OWNED_HIDE_DELTA.fetch_add(decrements, Ordering::AcqRel);
        }
        confirmed
    }
}

/// macOS 下按单一权威深度计数隐藏/恢复系统光标。
///
/// 委托给 `run_macos_cursor_depth_op` 纯状态机：仅在 `CGError == 0` 时推进深度，
/// 释放失败时保留剩余深度并返回 `false`，供桥接知晓释放仍挂起、后续重试精确清偿。
#[cfg(target_os = "macos")]
fn macos_set_cursor_visible(visible: bool) -> bool {
    const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
    }
    // SAFETY: 返回 `CGError`，0 表示成功。
    let hide_fn = || unsafe { CGDisplayHideCursor(K_CG_NULL_DIRECT_DISPLAY) };
    let show_fn = || unsafe { CGDisplayShowCursor(K_CG_NULL_DIRECT_DISPLAY) };
    let current_depth = MAC_HIDE_DEPTH.load(Ordering::Acquire);
    let (new_depth, confirmed) =
        run_macos_cursor_depth_op(visible, current_depth, hide_fn, show_fn);
    MAC_HIDE_DEPTH.store(new_depth, Ordering::Release);
    confirmed
}

/// Linux X11 持有的常驻光标可见性所有者：隐藏期间保持 X11 连接存活，
/// 避免短生命周期连接关闭导致 `XFixesHideCursor` 的隐藏状态被 X Server 自动撤销。
///
/// 函数指针在构造时从 `libloading::Symbol` 中**解引用复制**为裸指针，
/// 库句柄 `_xlib`/`_xfixes` 作为字段持有以维持符号有效性；
/// Rust 保证 `Drop::drop(&mut self)` 先于字段 drop 执行，因此释放路径可安全调用这些函数指针。
#[cfg(target_os = "linux")]
struct X11CursorHideOwner {
    display: *mut std::ffi::c_void,
    root: std::os::raw::c_ulong,
    /// 是否已执行且尚未撤销的 `XFixesHideCursor`；保证 `XFixesShowCursor` 最多调用一次。
    hidden_active: bool,
    close_display: unsafe extern "C" fn(*mut std::ffi::c_void) -> std::os::raw::c_int,
    sync: unsafe extern "C" fn(*mut std::ffi::c_void, std::os::raw::c_int) -> std::os::raw::c_int,
    show_cursor: unsafe extern "C" fn(*mut std::ffi::c_void, std::os::raw::c_ulong),
    // 库句柄必须晚于函数指针使用而释放：字段声明在最后，Drop::drop 先于字段 drop 执行。
    _xlib: libloading::Library,
    _xfixes: libloading::Library,
}

#[cfg(target_os = "linux")]
unsafe impl Send for X11CursorHideOwner {}

#[cfg(target_os = "linux")]
impl X11CursorHideOwner {
    /// 唯一负责调用 `XFixesShowCursor` 的入口：幂等释放隐藏状态。
    ///
    /// `hidden_active` 守卫保证无论显式调用还是 `Drop` 触发，`XFixesShowCursor`
    /// 对同一次隐藏**最多执行一次**，彻底杜绝双重 show 引发的 X11 `BadMatch` 进程终止风险。
    /// 使用 `XSync(dpy, False)` 而非盲 `XFlush`，确保请求已被 X Server 处理。
    fn release_hide(&mut self) -> bool {
        if !self.hidden_active {
            return true;
        }
        self.hidden_active = false;
        // SAFETY: 连接在所有者持有期间保持存活，函数指针由构造时校验的库符号复制而来。
        unsafe {
            (self.show_cursor)(self.display, self.root);
            (self.sync)(self.display, 0);
        }
        true
    }
}

#[cfg(target_os = "linux")]
impl Drop for X11CursorHideOwner {
    /// 连接释放前通过唯一的 `release_hide` 入口撤销隐藏（若尚未撤销），再关闭连接。
    fn drop(&mut self) {
        self.release_hide();
        // SAFETY: `display` 由 `XOpenDisplay` 返回且尚未关闭。
        unsafe {
            (self.close_display)(self.display);
        }
    }
}

/// 进程级持有的 X11 光标隐藏所有者；隐藏期间保持连接存活，恢复时释放。
#[cfg(target_os = "linux")]
static X11_CURSOR_OWNER: Mutex<Option<X11CursorHideOwner>> = Mutex::new(None);

/// Linux X11 下通过持有的常驻连接隐藏/显示光标指针。
///
/// 隐藏：打开连接，校验 `XFixesQueryExtension` 与 `XFixesQueryVersion >= 4.0`，
/// 调用 `XFixesHideCursor` 后 `XSync` 确认，**保持连接存活**；
/// 恢复：通过所有者唯一的 `release_hide` 入口在同一条连接上执行 `XFixesShowCursor`
/// + `XSync` 后释放连接，保证 show 最多调用一次。
#[cfg(target_os = "linux")]
fn x11_set_cursor_visible(visible: bool) -> bool {
    use std::ffi::{c_char, c_int, c_ulong, c_void};

    type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type XSyncFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type XQueryExtensionFn = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *mut c_int,
        *mut c_int,
        *mut c_int,
    ) -> c_int;
    type XFixesQueryExtensionFn =
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
    type XFixesQueryVersionFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
    type XFixesHideCursorFn = unsafe extern "C" fn(*mut c_void, c_ulong);
    type XFixesShowCursorFn = unsafe extern "C" fn(*mut c_void, c_ulong);

    let mut guard = X11_CURSOR_OWNER.lock().unwrap_or_else(|p| p.into_inner());

    if visible {
        // 恢复：通过唯一入口释放隐藏（幂等，show 最多一次），随后 Drop 关闭连接。
        let Some(mut owner) = guard.take() else {
            return true;
        };
        let released = owner.release_hide();
        drop(owner);
        return released;
    }

    // 隐藏：已持有存活连接则直接复用。
    if guard.is_some() {
        return true;
    }

    let Ok(xlib) = (unsafe { libloading::Library::new("libX11.so.6") }) else {
        return false;
    };
    let Ok(xfixes) = (unsafe { libloading::Library::new("libXfixes.so.3") }) else {
        return false;
    };

    // 在独立作用域内从 Symbol 中解引用复制裸函数指针，避免 Symbol 借用库句柄的生命周期
    // 与移动库句柄进 X11CursorHideOwner 冲突（P0-01 编译修复）。
    let (open_display, close_display, default_root, sync_fn, query_ext) = {
        let (Ok(open_display), Ok(close_display), Ok(default_root), Ok(sync_fn), Ok(query_ext)) = (
            unsafe { xlib.get::<XOpenDisplayFn>(b"XOpenDisplay\0") },
            unsafe { xlib.get::<XCloseDisplayFn>(b"XCloseDisplay\0") },
            unsafe { xlib.get::<XDefaultRootWindowFn>(b"XDefaultRootWindow\0") },
            unsafe { xlib.get::<XSyncFn>(b"XSync\0") },
            unsafe { xlib.get::<XQueryExtensionFn>(b"XQueryExtension\0") },
        ) else {
            return false;
        };
        (
            *open_display,
            *close_display,
            *default_root,
            *sync_fn,
            *query_ext,
        )
    };
    let (fixes_query_ext, fixes_query_version, hide_cursor, show_cursor) = {
        let (Ok(fixes_query_ext), Ok(fixes_query_version), Ok(hide_cursor), Ok(show_cursor)) = (
            unsafe { xfixes.get::<XFixesQueryExtensionFn>(b"XFixesQueryExtension\0") },
            unsafe { xfixes.get::<XFixesQueryVersionFn>(b"XFixesQueryVersion\0") },
            unsafe { xfixes.get::<XFixesHideCursorFn>(b"XFixesHideCursor\0") },
            unsafe { xfixes.get::<XFixesShowCursorFn>(b"XFixesShowCursor\0") },
        ) else {
            return false;
        };
        (
            *fixes_query_ext,
            *fixes_query_version,
            *hide_cursor,
            *show_cursor,
        )
    };

    // SAFETY: 以下 FFI 调用均在动态库加载成功后进行，指针由 XOpenDisplay 返回。
    let dpy = unsafe { open_display(std::ptr::null()) };
    if dpy.is_null() {
        return false;
    }
    let mut opcode: c_int = 0;
    let mut event_base: c_int = 0;
    let mut error_base: c_int = 0;
    let has_fixes = unsafe {
        query_ext(
            dpy,
            c"XFIXES".as_ptr(),
            &mut opcode,
            &mut event_base,
            &mut error_base,
        )
    } != 0
        && unsafe { fixes_query_ext(dpy, &mut event_base, &mut error_base) } != 0;
    if !has_fixes {
        unsafe { close_display(dpy) };
        return false;
    }
    // 校验 XFixes 版本 >= 4.0（XFixesHideCursor 自 4.0 引入），避免向旧服务器发送未知请求。
    let mut major: c_int = 0;
    let mut minor: c_int = 0;
    if unsafe { fixes_query_version(dpy, &mut major, &mut minor) } == 0 || major < 4 {
        unsafe { close_display(dpy) };
        return false;
    }
    let root = unsafe { default_root(dpy) };
    if root == 0 {
        unsafe { close_display(dpy) };
        return false;
    }
    unsafe {
        hide_cursor(dpy, root);
        // XSync 而非盲 XFlush：确保 hide 请求已被 X Server 处理再确认成功。
        sync_fn(dpy, 0);
    }
    *guard = Some(X11CursorHideOwner {
        display: dpy,
        root,
        hidden_active: true,
        close_display,
        sync: sync_fn,
        show_cursor,
        _xlib: xlib,
        _xfixes: xfixes,
    });
    true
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
        let ui = self.ui_bridge.as_ref().ok_or_else(|| {
            "This session does not have the embedded port forwarding management service yet"
                .to_owned()
        })?;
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
        let ui = self.ui_bridge.as_ref().ok_or_else(|| {
            "This session does not have the embedded port forwarding management service yet"
                .to_owned()
        })?;
        ui.toggle_port_forward_rule(self.session.effective_device_id(), rule_id, enabled)
    }

    /// 在远控会话内停止并删除指定端口映射规则。
    pub(super) fn session_remove_port_forward_rule_impl(
        &self,
        rule_id: Uuid,
    ) -> Result<(), String> {
        let ui = self.ui_bridge.as_ref().ok_or_else(|| {
            "This session does not have the embedded port forwarding management service yet"
                .to_owned()
        })?;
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
