//! Windows 防窥保护幕 GUI 线程控制器与跨线程消息泵调度实现。
//!
//! @author kongweiguang

#![cfg(windows)]

#[path = "win_privacy_curtain_hooks.rs"]
mod win_privacy_curtain_hooks;

use std::{
    ffi::c_void,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicIsize, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use nndesk_domain::PrivacyScreenMode;
use win_privacy_curtain_hooks::{
    GuiHooks, handle_physical_emergency_exit, reset_hotkey_tracker, sync_tls_curtains,
};
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, WPARAM},
    Graphics::Gdi::{InvalidateRect, UpdateWindow},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};

use crate::{
    error::InfraError,
    platform::{
        win_privacy_curtain::{
            apply_true_power_off_or_cursor_fallback, release_true_power_off_and_cursor,
        },
        win_privacy_curtain_render::clear_curtain_artwork_cache,
        win_privacy_curtain_wnd::*,
    },
};

const WM_APP_CURTAIN_CMD: u32 = WM_APP + 0x41;
pub(super) const WM_APP_CURTAIN_EMERGENCY: u32 = WM_APP + 0x43;
pub(super) const TOPMOST_PATROL_INTERVAL_MS: u32 = 500;
const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_secs(4);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(800);

static CONTROLLER: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();
pub(super) static ACTIVE_MODE_TAG: AtomicU8 = AtomicU8::new(0);
pub(super) static HOOK_CMD_HWND: AtomicIsize = AtomicIsize::new(0);

/// 构造统一的 `privacy_screen` 系统控制错误对象。
fn gui_err(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: reason.into(),
    }
}

enum CurtainCommand {
    ApplyMode {
        mode: PrivacyScreenMode,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

struct CurtainRuntime {
    cmd_hwnd_raw: isize,
    cmd_tx: mpsc::Sender<CurtainCommand>,
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl CurtainRuntime {
    /// 启动绑定当前活动输入桌面的防窥幕布专用 Win32 GUI 线程并等待命令窗口就绪。
    fn spawn() -> Result<Self, InfraError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CurtainCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, InfraError>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let join = thread::Builder::new()
            .name("nndesk-privacy-curtain".to_owned())
            .spawn(move || {
                let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
                run_curtain_gui_loop(cmd_rx, ready_tx);
                let _ = done_tx.send(());
            })
            .map_err(|e| gui_err(format!("启动 Windows 隐私幕布 GUI 线程失败：{e}")))?;

        let cmd_hwnd_raw = ready_rx
            .recv_timeout(COMMAND_REPLY_TIMEOUT)
            .map_err(|_| gui_err("等待 Windows 隐私幕布 GUI 线程初始化超时"))??;

        Ok(Self {
            cmd_hwnd_raw,
            cmd_tx,
            done_rx,
            join: Some(join),
        })
    }

    /// 向防窥 GUI 线程发送模式切换请求并有界阻塞等待执行结果回执。
    fn apply_mode(&mut self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::ApplyMode {
                mode,
                reply: reply_tx,
            })
            .map_err(|_| gui_err("隐私幕布 GUI 线程命令通道已关闭"))?;
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        unsafe {
            PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0))
                .map_err(|e| gui_err(format!("唤醒隐私幕布 GUI 线程失败：{e}")))?;
        }
        reply_rx
            .recv_timeout(COMMAND_REPLY_TIMEOUT)
            .map_err(|_| gui_err("等待 Windows 隐私幕布模式切换回执超时"))?
    }

    /// 通知防窥 GUI 线程优雅卸载钩子与幕布窗口，并有界等待线程汇合。
    fn teardown(&mut self) {
        let _ = self.cmd_tx.send(CurtainCommand::Shutdown);
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        let _ = unsafe { PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)) };
        if self.done_rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT).is_ok()
            && let Some(handle) = self.join.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for CurtainRuntime {
    /// 控制器销毁时自动触发 GUI 线程优雅关闭。
    fn drop(&mut self) {
        self.teardown();
    }
}

/// 读取当前实时生效的防窥模式。
pub(crate) fn active_mode() -> PrivacyScreenMode {
    match ACTIVE_MODE_TAG.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// 将 `PrivacyScreenMode` 编码为原子无锁模式标志值。
fn encode_mode_tag(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 切换全局防窥保护幕模式。
pub(crate) fn set_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    let slot = CONTROLLER.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| gui_err("Windows 隐私幕布控制器锁已中毒"))?;

    if mode == PrivacyScreenMode::Off {
        if let Some(runtime) = guard.as_mut() {
            let res = runtime.apply_mode(PrivacyScreenMode::Off);
            if res.is_ok() {
                // 只有 GUI 线程成功销毁幕布窗并释放真熄屏接管后才回收运行期，
                // 失败/超时时保留运行时供下一次 Off 重试，避免孤儿 GUI 线程与残留窗口。
                let _ = guard.take();
                ACTIVE_MODE_TAG.store(0, Ordering::Release);
            }
            return res;
        }
        let res = release_true_power_off_and_cursor();
        if res.is_ok() {
            ACTIVE_MODE_TAG.store(0, Ordering::Release);
        }
        return res;
    }

    if guard.is_none() {
        *guard = Some(CurtainRuntime::spawn()?);
    }
    let runtime = guard
        .as_mut()
        .ok_or_else(|| gui_err("隐私幕布运行时初始化异常"))?;
    let res = runtime.apply_mode(mode);
    if res.is_err() && active_mode() == PrivacyScreenMode::Off {
        let _ = guard.take();
    }
    res
}

/// 关闭并释放全局防窥幕布线程与任何防窥接管状态。
pub(crate) fn shutdown() {
    if let Some(slot) = CONTROLLER.get()
        && let Ok(mut guard) = slot.lock()
    {
        let _ = guard.take();
    }
    if release_true_power_off_and_cursor().is_ok() {
        ACTIVE_MODE_TAG.store(0, Ordering::Release);
    }
}

/// 运行防窥 GUI 专用消息循环：处理模式命令、显示器热重排、定时置顶巡检及物理紧急退出。
fn run_curtain_gui_loop(
    cmd_rx: mpsc::Receiver<CurtainCommand>,
    ready_tx: mpsc::Sender<Result<isize, InfraError>>,
) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (hinstance, cmd_hwnd) = match init_window_classes_and_cmd_hwnd() {
        Ok(pair) => {
            HOOK_CMD_HWND.store(pair.1.0 as isize, Ordering::Release);
            let _ = ready_tx.send(Ok(pair.1.0 as isize));
            pair
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let mut hooks = GuiHooks::install(hinstance);
    let mut curtain_hwnds: Vec<HWND> = Vec::new();
    let mut msg = MSG::default();

    loop {
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            break;
        }
        if msg.message == WM_TIMER && hooks.timer != 0 && msg.wParam.0 == hooks.timer {
            if active_mode() != PrivacyScreenMode::Off && !curtain_hwnds.is_empty() {
                raise_curtain_windows_topmost(&curtain_hwnds);
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_EMERGENCY {
            handle_physical_emergency_exit(&mut curtain_hwnds);
            continue;
        }
        if msg.message == WM_APP_CURTAIN_CMD {
            let mut should_quit = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    CurtainCommand::ApplyMode { mode, reply } => {
                        let _ = reply.send(apply_mode_on_gui_thread(
                            hinstance,
                            &mut curtain_hwnds,
                            mode,
                        ));
                    }
                    CurtainCommand::Shutdown => {
                        let _ = apply_mode_on_gui_thread(
                            hinstance,
                            &mut curtain_hwnds,
                            PrivacyScreenMode::Off,
                        );
                        should_quit = true;
                        break;
                    }
                }
            }
            if should_quit {
                hooks.teardown(Some(cmd_hwnd), &mut curtain_hwnds);
                unsafe { PostQuitMessage(0) };
                return;
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_DISPLAY_CHANGE {
            let (mut pending, ch) = (MSG::default(), Some(cmd_hwnd));
            while unsafe {
                PeekMessageW(
                    &mut pending,
                    ch,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    PM_REMOVE,
                )
                .as_bool()
            } {}
            if active_mode() != PrivacyScreenMode::Off
                && !curtain_hwnds.is_empty()
                && let Ok(new_hwnds) = spawn_curtain_windows_for_all_monitors(hinstance)
            {
                let _ = destroy_curtain_windows(&mut curtain_hwnds);
                curtain_hwnds = new_hwnds;
                sync_tls_curtains(&curtain_hwnds);
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    hooks.teardown(Some(cmd_hwnd), &mut curtain_hwnds);
}

/// 在防窥 GUI 线程上落地创建/刷新 `WDA_EXCLUDEFROMCAPTURE` 遮罩窗并同步真熄屏或物理光标隐藏。
fn apply_mode_on_gui_thread(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    target: PrivacyScreenMode,
) -> Result<(), InfraError> {
    reset_hotkey_tracker();
    let previous_mode = active_mode();
    if target == PrivacyScreenMode::Off {
        return teardown_curtain_on_gui_thread(previous_mode, curtain_hwnds);
    }
    ACTIVE_MODE_TAG.store(encode_mode_tag(target), Ordering::Release);
    if curtain_hwnds.is_empty() {
        match spawn_curtain_windows_for_all_monitors(hinstance) {
            Ok(hwnds) => {
                *curtain_hwnds = hwnds;
                sync_tls_curtains(curtain_hwnds);
            }
            Err(err) => {
                ACTIVE_MODE_TAG.store(encode_mode_tag(previous_mode), Ordering::Release);
                return Err(err);
            }
        }
    } else {
        for &hwnd in curtain_hwnds.iter() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
            }
        }
    }
    if let Err(err) = apply_true_power_off_or_cursor_fallback(target) {
        // 释放旧真熄屏接管失败时保留接管标志并恢复先前模式标签，如实向上层报错供重试。
        ACTIVE_MODE_TAG.store(encode_mode_tag(previous_mode), Ordering::Release);
        return Err(err);
    }
    Ok(())
}

/// 在 GUI 线程执行 `Off` 拆卸：先停掉置顶/重建活动，销毁幕布窗并释放真熄屏接管，
/// 任一步失败都保留剩余窗口句柄并恢复先前模式标签，确保后续 Off 重试可真正完成清理。
fn teardown_curtain_on_gui_thread(
    previous_mode: PrivacyScreenMode,
    curtain_hwnds: &mut Vec<HWND>,
) -> Result<(), InfraError> {
    ACTIVE_MODE_TAG.store(0, Ordering::Release);
    reset_hotkey_tracker();
    let destroy_res = destroy_curtain_windows(curtain_hwnds);
    let release_res = release_true_power_off_and_cursor();
    sync_tls_curtains(curtain_hwnds);
    let result = match (release_res, destroy_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err),
    };
    if result.is_ok() {
        clear_curtain_artwork_cache();
    } else {
        ACTIVE_MODE_TAG.store(encode_mode_tag(previous_mode), Ordering::Release);
    }
    result
}
