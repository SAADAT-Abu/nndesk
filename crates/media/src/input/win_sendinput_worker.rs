//! Windows module for the dedicated windowless `SendInput` input thread, the 200ms active desktop
//! following throttler and low-level Win32 input struct assembly.
//!
//! Design and constraints:
//! - **Fixing `SetThreadDesktop` `ERROR_BUSY (170)` at the root**: Win32 requires that the current
//!   OS thread has never created any window or installed any hook
//!   (including hidden message windows occasionally created by COM/OLE/WASAPI/clipboard on Tokio
//!   worker threads), otherwise `SetThreadDesktop` always fails;
//!   so every `SendInput` must be routed uniformly to the clean dedicated thread
//!   `nndesk-win-input`, which never creates an `HWND` or initializes COM/GUI.
//! - **Active desktop following + immediate resync on failure**: the dedicated thread actively
//!   calls
//!   `OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, 0, GENERIC_ALL)` + `SetThreadDesktop` on a 200ms
//!   throttle period (calling `CloseDesktop` right after use),
//!   and as soon as `SendInput` returns `0` it ignores the throttle, forcibly resyncs the input
//!   desktop once and retries once.
//! - **Preventing hook loopback**: every constructed keyboard and mouse `INPUT` uniformly writes
//!   `dwExtraInfo = NNDESK_INJECTED_EXTRA_INFO`.
//!
//! @author kongweiguang

use std::{
    mem::size_of,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

use nndesk_application::{AppError, ports::system::PlatformInputLockExecutor};
use nndesk_protocol::{AppWindowPauseReason as Pause, MouseButton};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VSC_TO_VK_EX, MOUSE_EVENT_FLAGS,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
        MapVirtualKeyW, SendInput, VIRTUAL_KEY,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
    },
};

pub(crate) use crate::input::win_desktop_attach::sync_current_thread_to_input_desktop_with_name;
pub use crate::input::win_desktop_attach::{
    DF_ALLOWOTHERACCOUNTHOOK_FLAG, GENERIC_ALL_DESKTOP_ACCESS, sync_current_thread_to_input_desktop,
};
use crate::input::{
    DesktopRect, NNDESK_INJECTED_EXTRA_INFO, VirtualDesktopBounds,
    win_desktop_attach::ThreadDesktopAttachment,
    win_window_input::{InputBlockReason, WindowInputOutcome},
};

/// Standard name of the dedicated windowless input injection OS thread.
pub const WIN_INPUT_WORKER_THREAD_NAME: &str = "nndesk-win-input";
/// Throttle interval (200ms) for the dedicated thread actively following the current active input
/// desktop, balancing desktop switch responsiveness with microsecond-level low cost for 240Hz mice.
pub const INPUT_DESKTOP_SYNC_INTERVAL: Duration = Duration::from_millis(200);
/// Short cooldown window (50ms) when `OpenInputDesktop` keeps failing (such as a non-SYSTEM process
/// facing the UAC secure desktop), so a 240Hz mouse cannot trigger a storm of useless system calls.
const INPUT_DESKTOP_SYNC_FAIL_COOLDOWN: Duration = Duration::from_millis(50);
/// Capacity of the synchronous bounded channel of the dedicated input thread, providing
/// deterministic backpressure and preventing unbounded memory growth.
const WORKER_CHANNEL_CAPACITY: usize = 64;

/// Standard permission error message returned on UIPI or secure desktop blocks, for the upper layer
/// to sync on the edge to the controller and show the elevation guidance bar.
pub(crate) const UIPI_PERMISSION_DENIED_MSG: &str = "SendInput was blocked by system UIPI (possibly on the UAC secure desktop, a system screenshot overlay or an elevated administrator window)";

/// Desktop sync throttle state machine of the dedicated input thread: tracks the last sync and
/// failure cooldown timestamps, supporting purely deterministic time-advance tests.
#[derive(Clone, Debug)]
pub struct DesktopSyncThrottle {
    interval: Duration,
    last_sync_at: Option<Instant>,
    last_failed_sync_at: Option<Instant>,
}

impl Default for DesktopSyncThrottle {
    fn default() -> Self {
        Self::new(INPUT_DESKTOP_SYNC_INTERVAL)
    }
}

impl DesktopSyncThrottle {
    /// Builds the throttler with the given active sync throttle period (starting in the "not yet
    /// synced" state, so the first frame always triggers an active attach).
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sync_at: None,
            last_failed_sync_at: None,
        }
    }

    /// Returns whether the throttle window for actively running
    /// `OpenInputDesktop + SetThreadDesktop` has been reached at the current time `now`.
    pub fn should_proactive_sync(&self, now: Instant) -> bool {
        match self.last_sync_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.interval,
        }
    }

    /// Returns whether `sync_desktop` may run again immediately on the retry path after a
    /// `SendInput == 0` failure:
    /// the normal state allows an immediate resync ignoring the 200ms period; if `OpenInputDesktop`
    /// itself just failed, the 50ms short cooldown is respected to avoid a system call storm.
    fn should_retry_sync(&self, now: Instant) -> bool {
        match self.last_failed_sync_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= INPUT_DESKTOP_SYNC_FAIL_COOLDOWN,
        }
    }

    /// Records the timestamp when the most recent desktop sync attempt finished.
    pub fn mark_synced(&mut self, now: Instant) {
        self.last_sync_at = Some(now);
        self.last_failed_sync_at = None;
    }

    /// Records the desktop sync attempt timestamp and its success, for controlling the failure
    /// short cooldown.
    fn mark_synced_result(&mut self, now: Instant, succeeded: bool) {
        self.last_sync_at = Some(now);
        self.last_failed_sync_at = if succeeded { None } else { Some(now) };
    }
}

/// Runs the closed loop of desktop following, partial injection progress and failure retry for a
/// multi-element slice input batch in the dedicated input thread context:
/// 1. if not yet synced or the throttle window (200ms) has passed since the last sync, it first
///    actively runs `sync_desktop` to follow the latest active input desktop;
/// 2. it loops sending the remaining slice `&inputs[offset..]`, and on a partial injection
///    (`0 < sent < remaining`) only advances `offset += sent`,
///    never re-injecting the prefix and never silently dropping trailing modifier releases or
///    UTF-16 surrogate pairs;
/// 3. if a step returns `0`, it resyncs the desktop per the failure cooldown rule and retries only
///    the remaining slice once; if it still returns `0` it returns `AppError::PermissionDenied`.
pub fn run_input_slice_with_desktop_follow<FSync, FSend>(
    throttle: &mut DesktopSyncThrottle,
    now: Instant,
    total_len: usize,
    mut sync_desktop: FSync,
    mut send_from_offset: FSend,
) -> Result<(), AppError>
where
    FSync: FnMut() -> bool,
    FSend: FnMut(usize) -> u32,
{
    if total_len == 0 {
        return Ok(());
    }
    if throttle.should_proactive_sync(now) {
        let ok = sync_desktop();
        throttle.mark_synced_result(now, ok);
    }
    let mut offset = 0usize;
    while offset < total_len {
        let remaining = total_len - offset;
        let sent = (send_from_offset(offset) as usize).min(remaining);
        if sent > 0 {
            offset += sent;
            continue;
        }
        if throttle.should_retry_sync(now) {
            let ok = sync_desktop();
            throttle.mark_synced_result(now, ok);
            let retry_sent = (send_from_offset(offset) as usize).min(remaining);
            if retry_sent > 0 {
                offset += retry_sent;
                continue;
            }
        }
        return Err(AppError::PermissionDenied(
            UIPI_PERMISSION_DENIED_MSG.to_owned(),
        ));
    }
    Ok(())
}

/// Convenience wrapper for single-element/whole input batches, delegating to
/// `run_input_slice_with_desktop_follow` to reuse the unified desktop following and retry policy.
pub fn run_input_batch_with_desktop_follow<FSync, FSend>(
    throttle: &mut DesktopSyncThrottle,
    now: Instant,
    sync_desktop: FSync,
    mut send_fn: FSend,
) -> Result<(), AppError>
where
    FSync: FnMut() -> bool,
    FSend: FnMut() -> u32,
{
    run_input_slice_with_desktop_follow(throttle, now, 1, sync_desktop, |_| send_fn())
}

/// Builds a single Win32 keyboard `INPUT` struct carrying the `NNDESK_INJECTED_EXTRA_INFO`
/// self-injection marker.
pub fn build_keyboard_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }
}

/// Builds a single Win32 mouse `INPUT` struct carrying the `NNDESK_INJECTED_EXTRA_INFO`
/// self-injection marker.
pub fn build_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }
}

/// Resolves a hardware scancode (including the `0xE000` extended prefix) to a virtual keycode
/// through `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)`;
/// returns `VIRTUAL_KEY(0)` when the current keyboard layout has no matching mapping.
pub fn scancode_to_virtual_key(code: u16, extended: bool) -> VIRTUAL_KEY {
    let vsc = if extended {
        0xE000 | u32::from(code)
    } else {
        u32::from(code)
    };
    // SAFETY: `MapVirtualKeyW` is a thread-safe read-only query API for the current keyboard
    // layout.
    let mapped = unsafe { MapVirtualKeyW(vsc, MAPVK_VSC_TO_VK_EX) };
    if mapped != 0 && mapped <= u32::from(u16::MAX) {
        VIRTUAL_KEY(mapped as u16)
    } else {
        VIRTUAL_KEY(0)
    }
}

/// Encodes the planned `(utf16_unit, pressed)` Unicode code unit sequence in bulk into a
/// `KEYEVENTF_UNICODE` `INPUT` array.
pub(crate) fn build_unicode_input_batch(plan: &[(u16, bool)]) -> Vec<INPUT> {
    plan.iter()
        .map(|&(unit, pressed)| {
            let flags = if pressed {
                KEYEVENTF_UNICODE
            } else {
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
            };
            build_keyboard_input(VIRTUAL_KEY(0), unit, flags)
        })
        .collect()
}

/// Maps the protocol layer `MouseButton` and press/release state to Win32
/// `(MOUSE_EVENT_FLAGS, mouseData)`.
pub(crate) fn encode_mouse_button_flags(
    button: MouseButton,
    pressed: bool,
) -> (MOUSE_EVENT_FLAGS, u32) {
    match button {
        MouseButton::Left => (
            if pressed {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
            0,
        ),
        MouseButton::Right => (
            if pressed {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
            0,
        ),
        MouseButton::Middle => (
            if pressed {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
            0,
        ),
        MouseButton::Back => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            u32::from(XBUTTON1),
        ),
        MouseButton::Forward => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            u32::from(XBUTTON2),
        ),
    }
}

/// Converts normalized coordinates within the given display (`0..=65535`) into integer Windows
/// virtual desktop pixel coordinates, for `WindowFromPoint` to locate the window.
pub(crate) fn map_normalized_to_screen_pixel(
    display: DesktopRect,
    x_norm: u16,
    y_norm: u16,
) -> (i32, i32) {
    let px = display.left
        + ((u64::from(x_norm) * u64::from(display.width.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    let py = display.top
        + ((u64::from(y_norm) * u64::from(display.height.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    (px, py)
}

/// Reads the current Windows multi-display virtual desktop bounds.
pub(crate) fn query_virtual_desktop_bounds() -> VirtualDesktopBounds {
    // SAFETY: `GetSystemMetrics` is a thread-safe read-only Win32 API.
    unsafe {
        VirtualDesktopBounds {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        }
    }
}

/// Runtime identity snapshot of the dedicated input thread (for external regression tests to verify
/// windowless thread isolation and desktop attach capability without side effects).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerThreadProbe {
    pub thread_id: ThreadId,
    pub thread_name: Option<String>,
    pub desktop_sync_attempted_ok: bool,
}

enum WorkerCommand {
    Guarded {
        inputs: Vec<INPUT>,
        guard: Box<dyn FnOnce() -> Result<(), WindowInputOutcome> + Send>,
        reply_tx: SyncSender<Result<(), WindowInputOutcome>>,
    },
    Dispatch {
        inputs: Vec<INPUT>,
        reply_tx: SyncSender<Result<(), AppError>>,
    },
    Probe {
        reply_tx: SyncSender<WorkerThreadProbe>,
    },
    Execute {
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
        reply_tx: SyncSender<Result<(), AppError>>,
    },
}

struct RunningWorker {
    tx: Option<SyncSender<WorkerCommand>>,
    join_handle: Option<JoinHandle<()>>,
}

/// Manager of the dedicated windowless Windows `SendInput` worker thread:
/// lazily starts the clean OS thread `nndesk-win-input` on demand, runs `SendInput` serially
/// through a synchronous bounded channel and reaps the thread gracefully on `Drop`.
#[derive(Default)]
pub struct WinSendInputWorker {
    state: Mutex<Option<RunningWorker>>,
}

/// Process-wide shared WinSendInputWorker singleton: the composition root's physical input lock
/// executor and the desktop/single-app SendInput injectors
/// all bind the same windowless OS thread, closing the thread affinity contract between BlockInput
/// and SendInput.
pub fn shared_win_sendinput_worker() -> Arc<WinSendInputWorker> {
    static SHARED: OnceLock<Arc<WinSendInputWorker>> = OnceLock::new();
    Arc::clone(SHARED.get_or_init(|| Arc::new(WinSendInputWorker::new())))
}

impl WinSendInputWorker {
    /// Window sessions must recheck permission on the final injection thread, and following onto
    /// the secure desktop to retry is forbidden.
    pub(super) fn guarded(
        &self,
        inputs: Vec<INPUT>,
        guard: impl FnOnce() -> Result<(), WindowInputOutcome> + Send + 'static,
    ) -> Result<(), WindowInputOutcome> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sender = self
            .ensure_worker_sender()
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?;
        sender
            .send(WorkerCommand::Guarded {
                inputs,
                guard: Box::new(guard),
                reply_tx,
            })
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?;
        reply_rx
            .recv()
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?
    }
    /// Creates a lightweight manager that has not spawned the background OS thread yet (zero thread
    /// cost for pure topology query scenarios).
    pub fn new() -> Self {
        Self::default()
    }

    /// Queries whether the dedicated background OS thread has been lazily started yet.
    pub fn is_spawned(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.is_some()
    }

    /// Delivers a batch of `INPUT` events through the synchronous bounded channel to the dedicated
    /// `nndesk-win-input` thread and waits for the result; empty batches pass straight through at
    /// zero cost.
    pub fn dispatch_inputs(&self, inputs: Vec<INPUT>) -> Result<(), AppError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Dispatch { inputs, reply_tx })
            .map_err(|_| {
                AppError::Media(
                    "The Windows dedicated input injection thread channel is closed".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            AppError::Media(
                "The Windows dedicated input injection thread returned no result".to_owned(),
            )
        })?
    }

    /// Delivers any synchronous task to the same windowless input thread and waits for the result
    /// (for the same-thread contract of physical `BlockInput` and `SendInput`).
    pub fn execute_on_worker(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError> {
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Execute { task, reply_tx })
            .map_err(|_| {
                AppError::Media(
                    "The Windows dedicated input injection thread channel is closed".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            AppError::Media(
                "The Windows dedicated input injection thread returned no result".to_owned(),
            )
        })?
    }

    /// Probes the dedicated input thread's real `ThreadId`, thread name and one desktop attach
    /// result (without injecting any keyboard/mouse events).
    pub fn probe_worker_thread(&self) -> Result<WorkerThreadProbe, AppError> {
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Probe { reply_tx }).map_err(|_| {
            AppError::Media(
                "The Windows dedicated input injection thread channel is closed".to_owned(),
            )
        })?;
        reply_rx.recv().map_err(|_| {
            AppError::Media(
                "The Windows dedicated input injection thread returned no probe result".to_owned(),
            )
        })
    }

    /// Ensures the clean background thread has started and returns a clone of the bounded request
    /// channel sender (the lock covers only the state check and handle clone, never held across
    /// blocking calls).
    fn ensure_worker_sender(&self) -> Result<SyncSender<WorkerCommand>, AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.as_ref().and_then(|w| w.tx.as_ref()) {
            return Ok(existing.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<WorkerCommand>(WORKER_CHANNEL_CAPACITY);
        let join_handle = thread::Builder::new()
            .name(WIN_INPUT_WORKER_THREAD_NAME.to_owned())
            .spawn(move || win_input_worker_loop(rx))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to start the Windows dedicated windowless input thread: {err}"
                ))
            })?;
        let cloned = tx.clone();
        *guard = Some(RunningWorker {
            tx: Some(tx),
            join_handle: Some(join_handle),
        });
        Ok(cloned)
    }
}

impl Drop for WinSendInputWorker {
    fn drop(&mut self) {
        let slot = match self.state.get_mut() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(mut running) = slot.take() {
            drop(running.tx.take());
            if let Some(handle) = running.join_handle.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Only desktop control may follow the desktop; window batches refuse crossing desktops or partial
/// replay.
fn win_input_worker_loop(rx: Receiver<WorkerCommand>) {
    let mut throttle = DesktopSyncThrottle::default();
    let mut desktop_attachment = ThreadDesktopAttachment::capture_current();
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCommand::Guarded {
                inputs,
                guard,
                reply_tx,
            } => {
                let result = match guard() {
                    Err(outcome) => Err(outcome),
                    Ok(())
                        if inputs.is_empty()
                            || unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) }
                                as usize
                                == inputs.len() =>
                    {
                        Ok(())
                    }
                    Ok(()) => Err(WindowInputOutcome::InputBlocked(
                        InputBlockReason::IntegrityDenied,
                    )),
                };
                let _ = reply_tx.send(result);
            }
            WorkerCommand::Dispatch { inputs, reply_tx } => {
                let now = Instant::now();
                let res = run_input_slice_with_desktop_follow(
                    &mut throttle,
                    now,
                    inputs.len(),
                    || {
                        desktop_attachment
                            .sync_with_flags(DF_ALLOWOTHERACCOUNTHOOK_FLAG)
                            .0
                    },
                    |offset| {
                        // SAFETY: the loop invariant guarantees `offset < inputs.len()`, so
                        // `&inputs[offset..]` is non-empty and `cbSize` matches exactly.
                        unsafe { SendInput(&inputs[offset..], size_of::<INPUT>() as i32) }
                    },
                );
                let _ = reply_tx.send(res);
            }
            WorkerCommand::Probe { reply_tx } => {
                let cur = thread::current();
                let sync_ok = desktop_attachment
                    .sync_with_flags(DF_ALLOWOTHERACCOUNTHOOK_FLAG)
                    .0;
                throttle.mark_synced_result(Instant::now(), sync_ok);
                let _ = reply_tx.send(WorkerThreadProbe {
                    thread_id: cur.id(),
                    thread_name: cur.name().map(str::to_owned),
                    desktop_sync_attempted_ok: sync_ok,
                });
            }
            WorkerCommand::Execute { task, reply_tx } => {
                let _ = reply_tx.send(task());
            }
        }
    }
}

impl PlatformInputLockExecutor for WinSendInputWorker {
    /// Runs the physical input lock call directly on this dedicated OS thread, keeping thread
    /// affinity consistent with `SendInput`.
    fn execute_on_input_thread(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError> {
        self.execute_on_worker(task)
    }
}
